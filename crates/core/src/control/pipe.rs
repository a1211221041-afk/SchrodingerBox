//! Named Pipe / Unix socket local control bridge & per-session bearer credential registry (`M4-04`).
//!
//! Security & protocol guarantees:
//! - Named Pipe DACL is locked via SDDL `D:P(A;;GA;;;<CURRENT_USER_SID>)` (protected DACL granting
//!   access exclusively to the current Windows user SID) combined with `PIPE_REJECT_REMOTE_CLIENTS`.
//! - Unix sockets live in an owner-only directory (0700) under XDG_RUNTIME_DIR or /tmp.
//! - Per-session credentials use 256-bit OS CSPRNG random bearer tokens bound
//!   in memory to `(local_thread_id, harness, caller_principal, issued_at_ms, expires_at_ms, revoked)`.
//! - Caller identity is resolved strictly from the verified token — any `caller_thread_id`,
//!   `caller_principal`, or `parent_thread_id` smuggled inside CLI request arguments is ignored.
//! - Requests are forwarded over the dedicated [`ControlClient`] `oneshot` channel to `CoreWorker`.

use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::control::{
    ControlClient, ControlRequest, ControlResponse, DEFAULT_CONTROL_CALL_TIMEOUT,
    SessionControlCommand,
};
use crate::model::HarnessKind;
use crate::process::discovery::executable_file;

/// Primary environment variable providing the local control endpoint path to Pi / agy / CLI processes.
pub const ENV_SB_CONTROL_PIPE: &str = "SB_CONTROL_PIPE";
/// Primary environment variable providing the 256-bit single-session bearer token.
pub const ENV_SB_SESSION_TOKEN: &str = "SB_SESSION_TOKEN";
/// Primary environment variable providing the resolved `sb-cli` binary path when available.
pub const ENV_SB_CLI_PATH: &str = "SB_CLI_PATH";

/// Legacy alias for [`ENV_SB_CONTROL_PIPE`] retained for backwards compatibility.
pub const ENV_WORKBENCH_CONTROL_PIPE: &str = "WORKBENCH_CONTROL_PIPE";
/// Legacy alias for [`ENV_SB_SESSION_TOKEN`] retained for backwards compatibility.
pub const ENV_WORKBENCH_SESSION_TOKEN: &str = "WORKBENCH_SESSION_TOKEN";
/// Legacy alias for [`ENV_SB_CLI_PATH`] retained for backwards compatibility.
pub const ENV_WORKBENCH_CLI_PATH: &str = "WORKBENCH_CLI_PATH";

/// Maximum newline-delimited JSON request frame accepted over the local Named Pipe (256 KiB).
const MAX_PIPE_REQUEST_BYTES: usize = 256 * 1024;
/// Maximum concurrent in-flight Named Pipe client handler threads.
const MAX_CONCURRENT_PIPE_HANDLERS: usize = 16;

static PIPE_NAME_SEQ: AtomicU64 = AtomicU64::new(1);

fn unix_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// Error returned by Named Pipe server/client or CSPRNG credential operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PipeControlError {
    pub message: String,
}

impl PipeControlError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for PipeControlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for PipeControlError {}

/// Authentication error returned when verifying a Named Pipe bearer token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenAuthError {
    Missing,
    Invalid,
    Revoked,
    Expired,
}

impl TokenAuthError {
    pub const fn status_code(self) -> u16 {
        401
    }

    pub const fn code(self) -> &'static str {
        match self {
            Self::Missing => "missing_token",
            Self::Invalid => "invalid_token",
            Self::Revoked => "revoked_token",
            Self::Expired => "expired_token",
        }
    }
}

impl fmt::Display for TokenAuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => f.write_str("missing session bearer token"),
            Self::Invalid => f.write_str("invalid or unknown session bearer token"),
            Self::Revoked => f.write_str("session bearer token has been revoked"),
            Self::Expired => f.write_str("session bearer token has expired"),
        }
    }
}

/// Per-session bearer credential bound to a single Pi or agy subprocess.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionCredential {
    pub token: String,
    pub local_thread_id: String,
    pub harness: HarnessKind,
    pub caller_principal: String,
    pub issued_at_ms: i64,
    pub expires_at_ms: Option<i64>,
    pub revoked: bool,
}

#[derive(Default)]
struct CredentialStoreInner {
    by_token: HashMap<String, SessionCredential>,
    active_by_session: HashMap<(String, &'static str), String>,
}

/// Thread-safe in-memory registry mapping 256-bit bearer tokens to verified Harness sessions.
#[derive(Clone, Default)]
pub struct SessionCredentialRegistry {
    inner: Arc<Mutex<CredentialStoreInner>>,
}

impl fmt::Debug for SessionCredentialRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionCredentialRegistry")
            .field("active_count", &self.active_count())
            .finish()
    }
}

impl SessionCredentialRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Generates a fresh 256-bit OS CSPRNG bearer token bound to `(local_thread_id, harness)`.
    /// Any previously active token for the same `(local_thread_id, harness)` is immediately revoked.
    pub fn issue(
        &self,
        local_thread_id: impl Into<String>,
        harness: HarnessKind,
        ttl: Option<Duration>,
    ) -> Result<SessionCredential, PipeControlError> {
        let local_thread_id = local_thread_id.into();
        if local_thread_id.trim().is_empty() {
            return Err(PipeControlError::new(
                "cannot issue session credential for empty local_thread_id",
            ));
        }

        let token = generate_random_bearer_token_hex()?;
        let issued_at_ms = unix_epoch_ms();
        let expires_at_ms = ttl.map(|d| {
            issued_at_ms.saturating_add(i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        });
        let caller_principal = format!("{}:{local_thread_id}", harness.code());

        let cred = SessionCredential {
            token: token.clone(),
            local_thread_id: local_thread_id.clone(),
            harness,
            caller_principal,
            issued_at_ms,
            expires_at_ms,
            revoked: false,
        };

        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let key = (local_thread_id, harness.code());
        if let Some(old_token) = guard.active_by_session.insert(key, token.clone())
            && let Some(old_entry) = guard.by_token.get_mut(&old_token)
        {
            old_entry.revoked = true;
        }
        guard.by_token.insert(token, cred.clone());
        Ok(cred)
    }

    /// Validates `token` at `now_ms` and returns its immutable session identity binding.
    pub fn verify(&self, token: &str, now_ms: i64) -> Result<SessionCredential, TokenAuthError> {
        let trimmed = token.trim();
        if trimmed.is_empty() {
            return Err(TokenAuthError::Missing);
        }
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(entry) = guard.by_token.get(trimmed) else {
            return Err(TokenAuthError::Invalid);
        };
        if !constant_time_eq(entry.token.as_bytes(), trimmed.as_bytes()) {
            return Err(TokenAuthError::Invalid);
        }
        if entry.revoked {
            return Err(TokenAuthError::Revoked);
        }
        if let Some(exp) = entry.expires_at_ms
            && now_ms >= exp
        {
            return Err(TokenAuthError::Expired);
        }
        Ok(entry.clone())
    }

    /// Immediately revokes a specific bearer token. Returns `true` if it was previously active.
    pub fn revoke_token(&self, token: &str) -> bool {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (was_active, key, entry_token) = {
            let Some(entry) = guard.by_token.get_mut(token.trim()) else {
                return false;
            };
            let was_active = !entry.revoked;
            entry.revoked = true;
            (
                was_active,
                (entry.local_thread_id.clone(), entry.harness.code()),
                entry.token.clone(),
            )
        };
        if guard
            .active_by_session
            .get(&key)
            .is_some_and(|t| *t == entry_token)
        {
            guard.active_by_session.remove(&key);
        }
        was_active
    }

    /// Immediately revokes any active token(s) bound to `local_thread_id` (optionally scoped to `harness`).
    pub fn revoke_for_thread(&self, local_thread_id: &str, harness: Option<HarnessKind>) -> usize {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut revoked_count = 0usize;
        for entry in guard.by_token.values_mut() {
            if !entry.revoked
                && entry.local_thread_id == local_thread_id
                && harness.is_none_or(|h| entry.harness == h)
            {
                entry.revoked = true;
                revoked_count += 1;
            }
        }
        let target_code = harness.map(HarnessKind::code);
        guard.active_by_session.retain(|(tid, h), _| {
            !(tid == local_thread_id && target_code.is_none_or(|kh| *h == kh))
        });
        revoked_count
    }

    /// Immediately revokes all active tokens issued for `harness`.
    pub fn revoke_for_harness(&self, harness: HarnessKind) -> usize {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut revoked_count = 0usize;
        for entry in guard.by_token.values_mut() {
            if !entry.revoked && entry.harness == harness {
                entry.revoked = true;
                revoked_count += 1;
            }
        }
        let harness_code = harness.code();
        guard.active_by_session.retain(|(_, h), _| *h != harness_code);
        revoked_count
    }

    /// Revokes every issued token in the registry (e.g., on `CoreRuntime` shutdown).
    pub fn revoke_all(&self) -> usize {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut revoked_count = 0usize;
        for entry in guard.by_token.values_mut() {
            if !entry.revoked {
                entry.revoked = true;
                revoked_count += 1;
            }
        }
        guard.active_by_session.clear();
        revoked_count
    }

    /// Returns the currently active token for `(local_thread_id, harness)`, if any.
    pub fn active_token_for(&self, local_thread_id: &str, harness: HarnessKind) -> Option<String> {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let token = guard
            .active_by_session
            .get(&(local_thread_id.to_string(), harness.code()))?;
        guard
            .by_token
            .get(token)
            .filter(|cred| !cred.revoked)
            .map(|cred| cred.token.clone())
    }

    /// Returns the count of currently non-revoked tokens.
    pub fn active_count(&self) -> usize {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.by_token.values().filter(|c| !c.revoked).count()
    }
}

/// Wire request frame sent by `sb-cli` over the local control endpoint.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PipeControlRequest {
    pub token: String,
    pub command: SessionControlCommand,
    #[serde(default)]
    pub request_id: Option<String>,
    #[serde(default = "default_empty_object")]
    pub args: Value,
}

fn default_empty_object() -> Value {
    json!({})
}

/// Wire response frame returned by [`NamedPipeControlServer`] as a single newline-delimited JSON line.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PipeControlResponse {
    pub ok: bool,
    pub status_code: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl PipeControlResponse {
    pub fn ok(data: Value) -> Self {
        Self {
            ok: true,
            status_code: 200,
            error: None,
            message: None,
            data: Some(data),
        }
    }

    pub fn err(
        status_code: u16,
        error: impl Into<String>,
        message: impl Into<String>,
        data: Option<Value>,
    ) -> Self {
        Self {
            ok: false,
            status_code,
            error: Some(error.into()),
            message: Some(message.into()),
            data,
        }
    }
}

/// Generates a 256-bit cryptographically secure random bearer token encoded as 64 hex chars.
pub fn generate_random_bearer_token_hex() -> Result<String, PipeControlError> {
    let mut bytes = [0u8; 32];
    fill_os_csprng(&mut bytes)?;
    Ok(encode_hex_lower(&bytes))
}

fn fill_os_csprng(buf: &mut [u8]) -> Result<(), PipeControlError> {
    #[cfg(windows)]
    {
        windows_impl::fill_bcrypt_random(buf)
    }
    #[cfg(not(windows))]
    {
        use std::io::Read as _;
        let mut f = std::fs::File::open("/dev/urandom")
            .map_err(|err| PipeControlError::new(format!("failed to open /dev/urandom: {err}")))?;
        f.read_exact(buf)
            .map_err(|err| PipeControlError::new(format!("failed to read /dev/urandom: {err}")))
    }
}

fn encode_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn discover_cli_binary_with_env_and_dirs(
    sb_env: Option<&std::ffi::OsStr>,
    legacy_env: Option<&std::ffi::OsStr>,
    search_dirs: &[PathBuf],
) -> Option<PathBuf> {
    for raw in [sb_env, legacy_env].into_iter().flatten() {
        if raw.is_empty() {
            continue;
        }
        let p = PathBuf::from(raw);
        if executable_file(&p) {
            return Some(p);
        }
    }
    let primary_name = if cfg!(windows) {
        "sb-cli.exe"
    } else {
        "sb-cli"
    };
    let legacy_name = if cfg!(windows) {
        "workbench-cli.exe"
    } else {
        "workbench-cli"
    };
    for exe_name in [primary_name, legacy_name] {
        for dir in search_dirs {
            let candidate = dir.join(exe_name);
            if executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

/// Attempts to locate the sibling `sb-cli` binary (with fallback to legacy `workbench-cli`)
/// for environment injection.
pub fn discover_workbench_cli_binary() -> Option<PathBuf> {
    let sb_env = std::env::var_os(ENV_SB_CLI_PATH);
    let legacy_env = std::env::var_os(ENV_WORKBENCH_CLI_PATH);
    let mut search_dirs = Vec::new();
    if let Ok(current) = std::env::current_exe() {
        let mut ancestor = current.parent();
        for _ in 0..5 {
            let Some(dir) = ancestor else {
                break;
            };
            search_dirs.push(dir.to_path_buf());
            ancestor = dir.parent();
        }
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        search_dirs.extend(std::env::split_paths(&path_var));
    }
    discover_cli_binary_with_env_and_dirs(sb_env.as_deref(), legacy_env.as_deref(), &search_dirs)
}

/// Generates a unique local control endpoint for a `CoreRuntime` instance.
pub fn next_control_pipe_name() -> Result<String, PipeControlError> {
    let mut rand_bytes = [0u8; 8];
    fill_os_csprng(&mut rand_bytes)?;
    let seq = PIPE_NAME_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let suffix = encode_hex_lower(&rand_bytes);
    #[cfg(windows)]
    {
        Ok(format!(
            r"\\.\pipe\gpui-workbench-ctrl-{pid}-{seq}-{suffix}"
        ))
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt};
        // SAFETY: geteuid takes no arguments and cannot fail.
        let uid = unsafe { libc::geteuid() };
        let filename = format!("{pid}-{seq}-{suffix}.sock");
        let dir = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|root| root.is_absolute() && root.is_dir())
            .map(|root| root.join("gpui-harness-workbench"))
            .filter(|dir| {
                std::os::unix::net::SocketAddr::from_pathname(dir.join(&filename)).is_ok()
            })
            .unwrap_or_else(|| PathBuf::from(format!("/tmp/gpui-harness-workbench-{uid}")));
        if let Err(err) = std::fs::DirBuilder::new().mode(0o700).create(&dir)
            && err.kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(PipeControlError::new(format!(
                "create {}: {err}",
                dir.display()
            )));
        }
        let meta = dir.symlink_metadata().map_err(socket_error)?;
        if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o077 != 0 {
            return Err(PipeControlError::new(format!(
                "unsafe socket directory: {}",
                dir.display()
            )));
        }
        dir.join(filename)
            .into_os_string()
            .into_string()
            .map_err(|_| PipeControlError::new("socket path must be UTF-8"))
    }
}

/// Returns the current Windows user SID string (e.g. `S-1-5-21-...`) used to build the
/// Named Pipe's protected current-user-only DACL.
#[cfg(windows)]
pub fn current_windows_user_sid_string() -> Result<String, PipeControlError> {
    windows_impl::current_user_sid_string()
}

/// Returns the SDDL DACL string enforcing exclusive current-user access (`D:P(A;;GA;;;<SID>)`).
#[cfg(windows)]
pub fn current_user_exclusive_sddl() -> Result<String, PipeControlError> {
    let sid = current_windows_user_sid_string()?;
    Ok(format!("D:P(A;;GA;;;{sid})"))
}

/// Named Pipe / Unix socket local control server hosted by `CoreRuntime` (`M4-04`).
pub struct NamedPipeControlServer {
    pipe_name: String,
    shutdown: Arc<AtomicBool>,
    listener: Option<JoinHandle<()>>,
    #[cfg(unix)]
    wake: std::os::unix::net::UnixStream,
}

impl fmt::Debug for NamedPipeControlServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NamedPipeControlServer")
            .field("pipe_name", &self.pipe_name)
            .finish_non_exhaustive()
    }
}

impl NamedPipeControlServer {
    /// Creates a private local endpoint and starts accepting newline-delimited
    /// JSON control requests, forwarding verified calls to `control` via `oneshot` channels.
    pub fn start(
        control: ControlClient,
        credentials: SessionCredentialRegistry,
    ) -> Result<Self, PipeControlError> {
        let pipe_name = next_control_pipe_name()?;
        Self::start_with_name(pipe_name, control, credentials)
    }

    /// Starts the Named Pipe server bound to an explicit `pipe_name`.
    pub fn start_with_name(
        pipe_name: String,
        control: ControlClient,
        credentials: SessionCredentialRegistry,
    ) -> Result<Self, PipeControlError> {
        #[cfg(windows)]
        {
            let sd = Arc::new(windows_impl::OwnedSecurityDescriptor::current_user_only()?);
            // Synchronously create the FIRST pipe instance with `FILE_FLAG_FIRST_PIPE_INSTANCE`
            // before returning so clients can connect immediately with zero startup race.
            let first_instance = windows_impl::create_pipe_instance(&pipe_name, &sd, true)?;
            let shutdown = Arc::new(AtomicBool::new(false));
            let shutdown_worker = Arc::clone(&shutdown);
            let pipe_name_worker = pipe_name.clone();
            let active_handlers = Arc::new(AtomicUsize::new(0));

            let listener = thread::Builder::new()
                .name("workbench-pipe-ctrl".to_string())
                .spawn(move || {
                    run_windows_pipe_listener(
                        pipe_name_worker,
                        sd,
                        first_instance,
                        control,
                        credentials,
                        shutdown_worker,
                        active_handlers,
                    );
                })
                .map_err(|err| {
                    PipeControlError::new(format!("failed to spawn Named Pipe listener: {err}"))
                })?;

            Ok(Self {
                pipe_name,
                shutdown,
                listener: Some(listener),
            })
        }
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            use std::os::unix::net::{UnixListener, UnixStream};
            // An independent wakeup still works if the socket pathname is unlinked.
            let (wake, cancel) = UnixStream::pair().map_err(socket_error)?;
            let socket = UnixListener::bind(&pipe_name).map_err(socket_error)?;
            let shutdown = Arc::new(AtomicBool::new(false));
            let stop = shutdown.clone();
            let listener = thread::Builder::new()
                .name("workbench-socket-ctrl".into())
                .spawn(move || {
                    let active = Arc::new(AtomicUsize::new(0));
                    let mut fds = [socket.as_raw_fd(), cancel.as_raw_fd()].map(|fd| libc::pollfd {
                        fd,
                        events: libc::POLLIN,
                        revents: 0,
                    });
                    while !stop.load(Ordering::Acquire) {
                        // SAFETY: the two owned descriptors and both pollfd entries remain live.
                        if unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } < 0 {
                            if std::io::Error::last_os_error().kind()
                                == std::io::ErrorKind::Interrupted
                            {
                                continue;
                            }
                            break;
                        }
                        if fds[1].revents != 0 || fds[0].revents & libc::POLLIN == 0 {
                            break;
                        }
                        let Ok((stream, _)) = socket.accept() else {
                            thread::sleep(Duration::from_millis(25));
                            continue;
                        };
                        if active.load(Ordering::Acquire) >= MAX_CONCURRENT_PIPE_HANDLERS {
                            continue;
                        }
                        let (creds, ctrl, count) =
                            (credentials.clone(), control.clone(), active.clone());
                        active.fetch_add(1, Ordering::AcqRel);
                        if thread::Builder::new()
                            .name("workbench-socket-conn".into())
                            .spawn(move || {
                                let _ = serve_unix_stream(stream, &creds, &ctrl);
                                count.fetch_sub(1, Ordering::AcqRel);
                            })
                            .is_err()
                        {
                            active.fetch_sub(1, Ordering::AcqRel);
                        }
                    }
                })
                .map_err(|err| {
                    let _ = std::fs::remove_file(&pipe_name);
                    socket_error(err)
                })?;
            Ok(Self {
                pipe_name,
                shutdown,
                listener: Some(listener),
                wake,
            })
        }
    }

    pub fn pipe_name(&self) -> &str {
        &self.pipe_name
    }

    /// Wake the platform listener and join it before releasing the endpoint.
    pub fn shutdown(&mut self) {
        if self.shutdown.swap(true, Ordering::AcqRel) {
            return;
        }
        #[cfg(windows)]
        {
            windows_impl::wake_pipe_listener(&self.pipe_name);
        }
        #[cfg(unix)]
        {
            let _ = self.wake.shutdown(std::net::Shutdown::Both);
            let _ = std::fs::remove_file(&self.pipe_name);
        }
        if let Some(handle) = self.listener.take()
            && handle.thread().id() != thread::current().id()
        {
            let _ = handle.join();
        }
    }
}

impl Drop for NamedPipeControlServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Sends one newline-delimited JSON [`PipeControlRequest`] over `pipe_name` and parses the reply.
pub fn send_pipe_control_request(
    pipe_name: &str,
    request: &PipeControlRequest,
    connect_timeout: Duration,
) -> Result<PipeControlResponse, PipeControlError> {
    let payload = serde_json::to_string(request)
        .map_err(|err| PipeControlError::new(format!("serialize pipe request: {err}")))?;
    let raw_reply = send_raw_pipe_line(pipe_name, &payload, connect_timeout)?;
    serde_json::from_str::<PipeControlResponse>(raw_reply.trim())
        .map_err(|err| PipeControlError::new(format!("parse pipe response JSON: {err}")))
}

/// Sends a raw JSON line to the Named Pipe and returns the server's raw newline-delimited response.
pub fn send_raw_pipe_line(
    pipe_name: &str,
    line: &str,
    connect_timeout: Duration,
) -> Result<String, PipeControlError> {
    #[cfg(windows)]
    {
        windows_impl::client_roundtrip_line(pipe_name, line, connect_timeout)
    }
    #[cfg(unix)]
    {
        use std::io::{BufRead, BufReader, Read, Write};
        let mut stream =
            std::os::unix::net::UnixStream::connect(pipe_name).map_err(socket_error)?;
        stream
            .set_write_timeout(Some(connect_timeout))
            .map_err(socket_error)?;
        stream
            .set_read_timeout(Some(
                connect_timeout.saturating_add(DEFAULT_CONTROL_CALL_TIMEOUT),
            ))
            .map_err(socket_error)?;
        writeln!(stream, "{line}").map_err(socket_error)?;
        let mut reply = String::new();
        BufReader::new(stream)
            .take(1024 * 1024 + 1)
            .read_line(&mut reply)
            .map_err(socket_error)?;
        if reply.len() > 1024 * 1024 && !reply.ends_with('\n') {
            return Err(PipeControlError::new("control response exceeds 1 MiB"));
        }
        Ok(reply.trim_end_matches('\n').to_owned())
    }
}

#[cfg(unix)]
fn socket_error(err: std::io::Error) -> PipeControlError {
    PipeControlError::new(format!("control socket: {err}"))
}

#[cfg(unix)]
fn serve_unix_stream(
    mut stream: std::os::unix::net::UnixStream,
    credentials: &SessionCredentialRegistry,
    control: &ControlClient,
) -> std::io::Result<()> {
    use std::io::{BufRead, BufReader, Read, Write};
    stream.set_read_timeout(Some(DEFAULT_CONTROL_CALL_TIMEOUT))?;
    stream.set_write_timeout(Some(DEFAULT_CONTROL_CALL_TIMEOUT))?;
    let mut line = String::new();
    let mut reader = BufReader::new(&stream).take(MAX_PIPE_REQUEST_BYTES as u64 + 1);
    let reply = match reader.read_line(&mut line) {
        Ok(n) if n > MAX_PIPE_REQUEST_BYTES && !line.ends_with('\n') => {
            PipeControlResponse::err(413, "payload_too_large", "request frame too large", None)
        }
        Ok(_) => handle_pipe_request_line(&line, credentials, control),
        Err(err) => PipeControlResponse::err(400, "read_error", err.to_string(), None),
    };
    let mut encoded = serde_json::to_vec(&reply)?;
    encoded.push(b'\n');
    stream.write_all(&encoded)
}

/// Processes a single JSON request line against `credentials` and `control` (used by both the
/// Named Pipe listener and direct unit tests).
pub fn handle_pipe_request_line(
    raw_line: &str,
    credentials: &SessionCredentialRegistry,
    control: &ControlClient,
) -> PipeControlResponse {
    let trimmed = raw_line.trim();
    if trimmed.is_empty() {
        return PipeControlResponse::err(400, "empty_request", "empty control request frame", None);
    }
    if trimmed.len() > MAX_PIPE_REQUEST_BYTES {
        return PipeControlResponse::err(
            413,
            "payload_too_large",
            format!("request frame exceeds {MAX_PIPE_REQUEST_BYTES} bytes"),
            None,
        );
    }

    let req: PipeControlRequest = match serde_json::from_str(trimmed) {
        Ok(r) => r,
        Err(err) => {
            return PipeControlResponse::err(
                400,
                "invalid_json",
                format!("failed to parse control request JSON: {err}"),
                None,
            );
        }
    };

    let now_ms = unix_epoch_ms();
    let cred = match credentials.verify(&req.token, now_ms) {
        Ok(c) => c,
        Err(auth_err) => {
            return PipeControlResponse::err(
                auth_err.status_code(),
                auth_err.code(),
                auth_err.to_string(),
                None,
            );
        }
    };

    // Build arguments while explicitly preserving optional top-level `request_id` if absent in `args`,
    // and strictly stripping any client-spoofed `caller_thread_id` / `caller_principal` / `parent_thread_id`.
    let mut sanitized_args = match req.args {
        Value::Object(map) => map,
        Value::Null => serde_json::Map::new(),
        _ => {
            return PipeControlResponse::err(
                400,
                "invalid_arguments",
                "request 'args' must be a JSON object",
                None,
            );
        }
    };
    sanitized_args.remove("caller_thread_id");
    sanitized_args.remove("caller_principal");
    sanitized_args.remove("parent_thread_id");
    if let Some(req_id) = req.request_id.as_deref().map(str::trim).filter(|s| !s.is_empty())
        && !sanitized_args.contains_key("request_id")
    {
        sanitized_args.insert("request_id".to_string(), Value::String(req_id.to_string()));
    }

    let control_req = ControlRequest::ExecuteSessionTool {
        caller_thread_id: cred.local_thread_id,
        harness: cred.harness,
        caller_principal: cred.caller_principal,
        command: req.command,
        arguments: Value::Object(sanitized_args),
    };

    match control.call(control_req, DEFAULT_CONTROL_CALL_TIMEOUT) {
        Ok(ControlResponse::SessionToolResult(reply)) => {
            if reply.ok {
                PipeControlResponse::ok(reply.body)
            } else {
                let err_code = reply
                    .body
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("control_error")
                    .to_string();
                let msg = reply
                    .body
                    .get("message")
                    .and_then(Value::as_str)
                    .or_else(|| reply.body.get("error").and_then(Value::as_str))
                    .unwrap_or("control request rejected")
                    .to_string();
                PipeControlResponse::err(reply.status_code, err_code, msg, Some(reply.body))
            }
        }
        Ok(_) => PipeControlResponse::err(
            500,
            "unexpected_response",
            "core worker returned unexpected response variant",
            None,
        ),
        Err(err) => PipeControlResponse::err(err.status_code(), "control_error", err.to_string(), None),
    }
}

#[cfg(windows)]
fn run_windows_pipe_listener(
    pipe_name: String,
    sd: Arc<windows_impl::OwnedSecurityDescriptor>,
    first_instance: windows_impl::OwnedPipeHandle,
    control: ControlClient,
    credentials: SessionCredentialRegistry,
    shutdown: Arc<AtomicBool>,
    active_handlers: Arc<AtomicUsize>,
) {
    let mut current_pipe = Some(first_instance);

    while !shutdown.load(Ordering::Acquire) {
        let pipe = match current_pipe.take() {
            Some(p) => p,
            None => match windows_impl::create_pipe_instance(&pipe_name, &sd, false) {
                Ok(p) => p,
                Err(_) => {
                    if shutdown.load(Ordering::Acquire) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(25));
                    continue;
                }
            },
        };

        if windows_impl::connect_named_pipe(&pipe).is_err() {
            continue;
        }

        if shutdown.load(Ordering::Acquire) {
            windows_impl::disconnect_named_pipe(&pipe);
            break;
        }

        // Pre-create the next pipe instance immediately so concurrent clients never hit FILE_NOT_FOUND.
        if !shutdown.load(Ordering::Acquire) {
            current_pipe = windows_impl::create_pipe_instance(&pipe_name, &sd, false).ok();
        }

        if active_handlers.load(Ordering::Acquire) >= MAX_CONCURRENT_PIPE_HANDLERS {
            // Handle inline when concurrency cap is reached instead of spawning unbounded threads.
            serve_connected_pipe(pipe, &credentials, &control);
        } else {
            let creds = credentials.clone();
            let ctrl = control.clone();
            let active = Arc::clone(&active_handlers);
            active.fetch_add(1, Ordering::AcqRel);
            let spawn_res = thread::Builder::new()
                .name("workbench-pipe-conn".to_string())
                .spawn(move || {
                    serve_connected_pipe(pipe, &creds, &ctrl);
                    active.fetch_sub(1, Ordering::AcqRel);
                });
            if spawn_res.is_err() {
                active_handlers.fetch_sub(1, Ordering::AcqRel);
            }
        }
    }
}

#[cfg(windows)]
fn serve_connected_pipe(
    pipe: windows_impl::OwnedPipeHandle,
    credentials: &SessionCredentialRegistry,
    control: &ControlClient,
) {
    let response = match windows_impl::read_pipe_line(&pipe, MAX_PIPE_REQUEST_BYTES) {
        Ok(line) => handle_pipe_request_line(&line, credentials, control),
        Err(err) => PipeControlResponse::err(400, "read_error", err.message, None),
    };
    let mut encoded = serde_json::to_string(&response).unwrap_or_else(|_| {
        "{\"ok\":false,\"status_code\":500,\"error\":\"encode_error\",\"message\":\"failed to encode response\"}"
            .to_string()
    });
    encoded.push('\n');
    let _ = windows_impl::write_pipe_all(&pipe, encoded.as_bytes());
    windows_impl::flush_and_disconnect(&pipe);
}

#[cfg(windows)]
mod windows_impl {
    use std::ffi::{OsString, c_void};
    use std::mem::size_of;
    use std::os::windows::ffi::OsStringExt as _;
    use std::ptr::{null, null_mut};
    use std::time::{Duration, Instant};

    use super::PipeControlError;

    const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;
    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_USER_CLASS: u32 = 1;
    const SDDL_REVISION_1: u32 = 1;
    const ERROR_INSUFFICIENT_BUFFER: u32 = 122;

    const PIPE_ACCESS_DUPLEX: u32 = 0x0000_0003;
    const FILE_FLAG_FIRST_PIPE_INSTANCE: u32 = 0x0008_0000;
    const PIPE_TYPE_BYTE: u32 = 0x0000_0000;
    const PIPE_READMODE_BYTE: u32 = 0x0000_0000;
    const PIPE_WAIT: u32 = 0x0000_0000;
    const PIPE_REJECT_REMOTE_CLIENTS: u32 = 0x0000_0008;
    const PIPE_UNLIMITED_INSTANCES: u32 = 255;

    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const OPEN_EXISTING: u32 = 3;
    const SECURITY_SQOS_PRESENT: u32 = 0x0010_0000;
    const SECURITY_ANONYMOUS: u32 = 0;

    const ERROR_PIPE_CONNECTED: u32 = 535;
    const ERROR_PIPE_BUSY: u32 = 231;
    const ERROR_BROKEN_PIPE: u32 = 109;
    const ERROR_FILE_NOT_FOUND: u32 = 2;

    const INVALID_HANDLE_VALUE: *mut c_void = (-1isize) as *mut c_void;

    #[repr(C)]
    struct SecurityAttributes {
        n_length: u32,
        lp_security_descriptor: *mut c_void,
        b_inherit_handle: i32,
    }

    #[repr(C)]
    struct SidAndAttributes {
        sid: *mut c_void,
        attributes: u32,
    }

    #[link(name = "bcrypt")]
    unsafe extern "system" {
        fn BCryptGenRandom(
            h_algorithm: *mut c_void,
            pb_buffer: *mut u8,
            cb_buffer: u32,
            dw_flags: u32,
        ) -> i32;
    }

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn OpenProcessToken(
            process_handle: *mut c_void,
            desired_access: u32,
            token_handle: *mut *mut c_void,
        ) -> i32;
        fn GetTokenInformation(
            token_handle: *mut c_void,
            token_information_class: u32,
            token_information: *mut c_void,
            token_information_length: u32,
            return_length: *mut u32,
        ) -> i32;
        fn ConvertSidToStringSidW(sid: *const c_void, string_sid: *mut *mut u16) -> i32;
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
            string_security_descriptor: *const u16,
            string_sd_revision: u32,
            security_descriptor: *mut *mut c_void,
            security_descriptor_size: *mut u32,
        ) -> i32;
        #[cfg(test)]
        fn GetSecurityInfo(
            handle: *mut c_void,
            object_type: u32,
            security_info: u32,
            ppsid_owner: *mut *mut c_void,
            ppsid_group: *mut *mut c_void,
            pp_dacl: *mut *mut c_void,
            pp_sacl: *mut *mut c_void,
            pp_security_descriptor: *mut *mut c_void,
        ) -> u32;
        #[cfg(test)]
        fn ConvertSecurityDescriptorToStringSecurityDescriptorW(
            security_descriptor: *const c_void,
            requested_string_sd_revision: u32,
            security_information: u32,
            string_security_descriptor: *mut *mut u16,
            string_security_descriptor_len: *mut u32,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn LocalFree(h_mem: *mut c_void) -> *mut c_void;
        fn CreateNamedPipeW(
            lp_name: *const u16,
            dw_open_mode: u32,
            dw_pipe_mode: u32,
            n_max_instances: u32,
            n_out_buffer_size: u32,
            n_in_buffer_size: u32,
            n_default_time_out: u32,
            lp_security_attributes: *const SecurityAttributes,
        ) -> *mut c_void;
        fn ConnectNamedPipe(h_named_pipe: *mut c_void, lp_overlapped: *mut c_void) -> i32;
        fn DisconnectNamedPipe(h_named_pipe: *mut c_void) -> i32;
        fn FlushFileBuffers(h_file: *mut c_void) -> i32;
        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *const c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: *mut c_void,
        ) -> *mut c_void;
        fn WaitNamedPipeW(lp_named_pipe_name: *const u16, n_time_out: u32) -> i32;
        fn ReadFile(
            h_file: *mut c_void,
            lp_buffer: *mut c_void,
            n_number_of_bytes_to_read: u32,
            lp_number_of_bytes_read: *mut u32,
            lp_overlapped: *mut c_void,
        ) -> i32;
        fn WriteFile(
            h_file: *mut c_void,
            lp_buffer: *const c_void,
            n_number_of_bytes_to_write: u32,
            lp_number_of_bytes_written: *mut u32,
            lp_overlapped: *mut c_void,
        ) -> i32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
        fn GetLastError() -> u32;
    }

    pub(super) fn fill_bcrypt_random(buf: &mut [u8]) -> Result<(), PipeControlError> {
        let len = u32::try_from(buf.len())
            .map_err(|_| PipeControlError::new("random buffer length exceeds u32::MAX"))?;
        let status = unsafe {
            BCryptGenRandom(
                null_mut(),
                buf.as_mut_ptr(),
                len,
                BCRYPT_USE_SYSTEM_PREFERRED_RNG,
            )
        };
        if status != 0 {
            return Err(PipeControlError::new(format!(
                "BCryptGenRandom failed with NTSTATUS {status:#x}"
            )));
        }
        Ok(())
    }

    fn to_wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    unsafe fn wide_ptr_to_string(ptr: *const u16) -> String {
        let mut len = 0usize;
        unsafe {
            while *ptr.add(len) != 0 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(ptr, len);
            OsString::from_wide(slice).to_string_lossy().into_owned()
        }
    }

    pub(super) fn current_user_sid_string() -> Result<String, PipeControlError> {
        let mut token: *mut c_void = null_mut();
        let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
        if ok == 0 || token.is_null() {
            let err = unsafe { GetLastError() };
            return Err(PipeControlError::new(format!(
                "OpenProcessToken(TOKEN_QUERY) failed with Win32 error {err}"
            )));
        }

        let mut needed: u32 = 0;
        let _ = unsafe { GetTokenInformation(token, TOKEN_USER_CLASS, null_mut(), 0, &mut needed) };
        let err = unsafe { GetLastError() };
        if err != ERROR_INSUFFICIENT_BUFFER || needed == 0 {
            unsafe {
                let _ = CloseHandle(token);
            }
            return Err(PipeControlError::new(format!(
                "GetTokenInformation(TokenUser, size) failed with Win32 error {err}"
            )));
        }

        let mut buf = vec![0u8; needed as usize];
        let ok = unsafe {
            GetTokenInformation(
                token,
                TOKEN_USER_CLASS,
                buf.as_mut_ptr().cast(),
                needed,
                &mut needed,
            )
        };
        unsafe {
            let _ = CloseHandle(token);
        }
        if ok == 0 {
            let err = unsafe { GetLastError() };
            return Err(PipeControlError::new(format!(
                "GetTokenInformation(TokenUser) failed with Win32 error {err}"
            )));
        }

        let user = unsafe { &*(buf.as_ptr().cast::<SidAndAttributes>()) };
        let mut sid_wide: *mut u16 = null_mut();
        let ok = unsafe { ConvertSidToStringSidW(user.sid, &mut sid_wide) };
        if ok == 0 || sid_wide.is_null() {
            let err = unsafe { GetLastError() };
            return Err(PipeControlError::new(format!(
                "ConvertSidToStringSidW failed with Win32 error {err}"
            )));
        }
        let sid_str = unsafe { wide_ptr_to_string(sid_wide) };
        unsafe {
            let _ = LocalFree(sid_wide.cast());
        }
        Ok(sid_str)
    }

    pub(super) struct OwnedSecurityDescriptor {
        raw: *mut c_void,
    }

    // SAFETY: Win32 self-relative security descriptor returned by
    // `ConvertStringSecurityDescriptorToSecurityDescriptorW` is immutable and read-only across
    // threads once allocated, and freed once via `LocalFree` on drop.
    unsafe impl Send for OwnedSecurityDescriptor {}
    unsafe impl Sync for OwnedSecurityDescriptor {}

    impl OwnedSecurityDescriptor {
        pub(super) fn current_user_only() -> Result<Self, PipeControlError> {
            let sid = current_user_sid_string()?;
            // Protected DACL (`D:P`) disables inherited permissions and grants GENERIC_ALL (`GA`)
            // exclusively to the current Windows user's SID.
            let sddl = format!("D:P(A;;GA;;;{sid})");
            let sddl_wide = to_wide_null(&sddl);
            let mut raw: *mut c_void = null_mut();
            let ok = unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl_wide.as_ptr(),
                    SDDL_REVISION_1,
                    &mut raw,
                    null_mut(),
                )
            };
            if ok == 0 || raw.is_null() {
                let err = unsafe { GetLastError() };
                return Err(PipeControlError::new(format!(
                    "ConvertStringSecurityDescriptorToSecurityDescriptorW failed with Win32 error {err}"
                )));
            }
            Ok(Self { raw })
        }
    }

    impl Drop for OwnedSecurityDescriptor {
        fn drop(&mut self) {
            if !self.raw.is_null() {
                unsafe {
                    let _ = LocalFree(self.raw);
                }
                self.raw = null_mut();
            }
        }
    }

    pub(super) struct OwnedPipeHandle {
        raw: *mut c_void,
    }

    unsafe impl Send for OwnedPipeHandle {}

    impl Drop for OwnedPipeHandle {
        fn drop(&mut self) {
            if !self.raw.is_null() && self.raw != INVALID_HANDLE_VALUE {
                unsafe {
                    let _ = CloseHandle(self.raw);
                }
                self.raw = null_mut();
            }
        }
    }

    pub(super) fn create_pipe_instance(
        pipe_name: &str,
        sd: &OwnedSecurityDescriptor,
        first_instance: bool,
    ) -> Result<OwnedPipeHandle, PipeControlError> {
        let name_wide = to_wide_null(pipe_name);
        let mut open_mode = PIPE_ACCESS_DUPLEX;
        if first_instance {
            open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
        }
        let pipe_mode = PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;
        let sa = SecurityAttributes {
            n_length: size_of::<SecurityAttributes>() as u32,
            lp_security_descriptor: sd.raw,
            b_inherit_handle: 0,
        };
        let raw = unsafe {
            CreateNamedPipeW(
                name_wide.as_ptr(),
                open_mode,
                pipe_mode,
                PIPE_UNLIMITED_INSTANCES,
                64 * 1024,
                64 * 1024,
                0,
                &sa,
            )
        };
        if raw.is_null() || raw == INVALID_HANDLE_VALUE {
            let err = unsafe { GetLastError() };
            return Err(PipeControlError::new(format!(
                "CreateNamedPipeW('{pipe_name}') failed with Win32 error {err}"
            )));
        }
        Ok(OwnedPipeHandle { raw })
    }

    pub(super) fn connect_named_pipe(pipe: &OwnedPipeHandle) -> Result<(), PipeControlError> {
        let ok = unsafe { ConnectNamedPipe(pipe.raw, null_mut()) };
        if ok != 0 {
            return Ok(());
        }
        let err = unsafe { GetLastError() };
        if err == ERROR_PIPE_CONNECTED {
            return Ok(());
        }
        Err(PipeControlError::new(format!(
            "ConnectNamedPipe failed with Win32 error {err}"
        )))
    }

    pub(super) fn disconnect_named_pipe(pipe: &OwnedPipeHandle) {
        unsafe {
            let _ = DisconnectNamedPipe(pipe.raw);
        }
    }

    pub(super) fn flush_and_disconnect(pipe: &OwnedPipeHandle) {
        unsafe {
            let _ = FlushFileBuffers(pipe.raw);
            let _ = DisconnectNamedPipe(pipe.raw);
        }
    }

    pub(super) fn wake_pipe_listener(pipe_name: &str) {
        let name_wide = to_wide_null(pipe_name);
        let raw = unsafe {
            CreateFileW(
                name_wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                null(),
                OPEN_EXISTING,
                SECURITY_SQOS_PRESENT | SECURITY_ANONYMOUS,
                null_mut(),
            )
        };
        if !raw.is_null() && raw != INVALID_HANDLE_VALUE {
            unsafe {
                let _ = CloseHandle(raw);
            }
        }
    }

    pub(super) fn read_pipe_line(
        pipe: &OwnedPipeHandle,
        max_bytes: usize,
    ) -> Result<String, PipeControlError> {
        let mut data = Vec::with_capacity(512);
        let mut chunk = [0u8; 4096];
        loop {
            let mut bytes_read: u32 = 0;
            let ok = unsafe {
                ReadFile(
                    pipe.raw,
                    chunk.as_mut_ptr().cast(),
                    chunk.len() as u32,
                    &mut bytes_read,
                    null_mut(),
                )
            };
            if ok == 0 {
                let err = unsafe { GetLastError() };
                if err == ERROR_BROKEN_PIPE {
                    break;
                }
                return Err(PipeControlError::new(format!(
                    "ReadFile(pipe) failed with Win32 error {err}"
                )));
            }
            if bytes_read == 0 {
                break;
            }
            let slice = &chunk[..bytes_read as usize];
            if let Some(nl_pos) = slice.iter().position(|&b| b == b'\n') {
                data.extend_from_slice(&slice[..nl_pos]);
                break;
            }
            data.extend_from_slice(slice);
            if data.len() > max_bytes {
                return Err(PipeControlError::new(format!(
                    "pipe frame exceeded {max_bytes} bytes"
                )));
            }
        }
        String::from_utf8(data)
            .map_err(|err| PipeControlError::new(format!("pipe frame is not valid UTF-8: {err}")))
    }

    pub(super) fn write_pipe_all(
        pipe: &OwnedPipeHandle,
        mut bytes: &[u8],
    ) -> Result<(), PipeControlError> {
        while !bytes.is_empty() {
            let mut written: u32 = 0;
            let chunk_len = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
            let ok = unsafe {
                WriteFile(
                    pipe.raw,
                    bytes.as_ptr().cast(),
                    chunk_len,
                    &mut written,
                    null_mut(),
                )
            };
            if ok == 0 {
                let err = unsafe { GetLastError() };
                return Err(PipeControlError::new(format!(
                    "WriteFile(pipe) failed with Win32 error {err}"
                )));
            }
            if written == 0 {
                return Err(PipeControlError::new("WriteFile(pipe) wrote 0 bytes"));
            }
            bytes = &bytes[written as usize..];
        }
        Ok(())
    }

    pub(super) fn client_roundtrip_line(
        pipe_name: &str,
        line: &str,
        connect_timeout: Duration,
    ) -> Result<String, PipeControlError> {
        let name_wide = to_wide_null(pipe_name);
        let deadline = Instant::now() + connect_timeout;

        let handle = loop {
            let raw = unsafe {
                CreateFileW(
                    name_wide.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    0,
                    null(),
                    OPEN_EXISTING,
                    SECURITY_SQOS_PRESENT | SECURITY_ANONYMOUS,
                    null_mut(),
                )
            };
            if !raw.is_null() && raw != INVALID_HANDLE_VALUE {
                break OwnedPipeHandle { raw };
            }
            let err = unsafe { GetLastError() };
            let now = Instant::now();
            if now >= deadline {
                return Err(PipeControlError::new(format!(
                    "failed to connect to Named Pipe '{pipe_name}' (Win32 error {err})"
                )));
            }
            if err == ERROR_PIPE_BUSY {
                let remaining_ms =
                    u32::try_from((deadline - now).as_millis()).unwrap_or(1000).clamp(1, 500);
                unsafe {
                    let _ = WaitNamedPipeW(name_wide.as_ptr(), remaining_ms);
                }
            } else if err == ERROR_FILE_NOT_FOUND {
                std::thread::sleep(Duration::from_millis(15));
            } else {
                return Err(PipeControlError::new(format!(
                    "CreateFileW('{pipe_name}') failed with Win32 error {err}"
                )));
            }
        };

        let mut payload = line.as_bytes().to_vec();
        if !payload.ends_with(b"\n") {
            payload.push(b'\n');
        }
        write_pipe_all(&handle, &payload)?;
        read_pipe_line(&handle, 1024 * 1024)
    }

    #[cfg(test)]
    pub(super) fn query_pipe_dacl_sddl(pipe_name: &str) -> Result<String, PipeControlError> {
        const SE_KERNEL_OBJECT: u32 = 6;
        const DACL_SECURITY_INFORMATION: u32 = 0x0000_0004;
        const READ_CONTROL: u32 = 0x0002_0000;

        let name_wide = to_wide_null(pipe_name);
        let raw = unsafe {
            CreateFileW(
                name_wide.as_ptr(),
                READ_CONTROL,
                0,
                null(),
                OPEN_EXISTING,
                0,
                null_mut(),
            )
        };
        if raw.is_null() || raw == INVALID_HANDLE_VALUE {
            let err = unsafe { GetLastError() };
            return Err(PipeControlError::new(format!(
                "CreateFileW(READ_CONTROL) failed with Win32 error {err}"
            )));
        }
        let handle = OwnedPipeHandle { raw };

        let mut sd_ptr: *mut c_void = null_mut();
        let rc = unsafe {
            GetSecurityInfo(
                handle.raw,
                SE_KERNEL_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                null_mut(),
                null_mut(),
                &mut sd_ptr,
            )
        };
        if rc != 0 || sd_ptr.is_null() {
            return Err(PipeControlError::new(format!(
                "GetSecurityInfo failed with Win32 error {rc}"
            )));
        }

        let mut sddl_ptr: *mut u16 = null_mut();
        let ok = unsafe {
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                sd_ptr,
                SDDL_REVISION_1,
                DACL_SECURITY_INFORMATION,
                &mut sddl_ptr,
                null_mut(),
            )
        };
        unsafe {
            let _ = LocalFree(sd_ptr);
        }
        if ok == 0 || sddl_ptr.is_null() {
            let err = unsafe { GetLastError() };
            return Err(PipeControlError::new(format!(
                "ConvertSecurityDescriptorToStringSecurityDescriptorW failed with Win32 error {err}"
            )));
        }
        let sddl = unsafe { wide_ptr_to_string(sddl_ptr) };
        unsafe {
            let _ = LocalFree(sddl_ptr.cast());
        }
        Ok(sddl)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_credential_registry_issues_256bit_tokens_and_enforces_revocation_and_expiry() {
        let registry = SessionCredentialRegistry::new();
        let cred_a = registry
            .issue("thr-pi-1", HarnessKind::Pi, None)
            .expect("issue token a");
        assert_eq!(cred_a.token.len(), 64, "256-bit token must be 64 hex chars");
        assert!(cred_a.token.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(cred_a.caller_principal, "pi:thr-pi-1");
        assert_eq!(registry.active_count(), 1);

        let verified = registry
            .verify(&cred_a.token, cred_a.issued_at_ms + 10)
            .expect("active token verifies");
        assert_eq!(verified.local_thread_id, "thr-pi-1");
        assert_eq!(verified.harness, HarnessKind::Pi);

        // Missing & forged tokens are rejected with 401.
        assert_eq!(
            registry.verify("", cred_a.issued_at_ms),
            Err(TokenAuthError::Missing)
        );
        assert_eq!(
            registry.verify("deadbeef".repeat(8).as_str(), cred_a.issued_at_ms),
            Err(TokenAuthError::Invalid)
        );

        // Re-issuing for the same (thread, harness) rotates token and revokes the previous one.
        let cred_b = registry
            .issue("thr-pi-1", HarnessKind::Pi, Some(Duration::from_millis(500)))
            .expect("reissue token b");
        assert_ne!(cred_a.token, cred_b.token);
        assert_eq!(
            registry.verify(&cred_a.token, cred_b.issued_at_ms),
            Err(TokenAuthError::Revoked)
        );
        assert!(registry.verify(&cred_b.token, cred_b.issued_at_ms + 100).is_ok());
        assert_eq!(
            registry.verify(&cred_b.token, cred_b.issued_at_ms + 600),
            Err(TokenAuthError::Expired)
        );

        // Explicit revocation by thread clears active count.
        assert_eq!(
            registry.revoke_for_thread("thr-pi-1", Some(HarnessKind::Pi)),
            1
        );
        assert_eq!(
            registry.verify(&cred_b.token, cred_b.issued_at_ms + 10),
            Err(TokenAuthError::Revoked)
        );
        assert_eq!(registry.active_count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn unix_socket_authenticates_and_removes_its_endpoint() {
        use crate::control::SessionToolReply;
        use std::os::unix::fs::MetadataExt;

        let (tx, rx) = flume::bounded(1);
        let credentials = SessionCredentialRegistry::new();
        let token = credentials
            .issue("owner", HarnessKind::Pi, None)
            .unwrap()
            .token;
        let mut server = NamedPipeControlServer::start(ControlClient::new(tx), credentials.clone())
            .expect("bind private socket");
        let path = PathBuf::from(server.pipe_name());
        assert_eq!(path.parent().unwrap().metadata().unwrap().mode() & 0o077, 0);
        let request = PipeControlRequest {
            token,
            command: SessionControlCommand::ThreadStatus,
            request_id: None,
            args: json!({"caller_thread_id": "spoof"}),
        };
        let worker = thread::spawn(move || {
            let call = rx.recv_timeout(Duration::from_secs(3)).unwrap();
            let ControlRequest::ExecuteSessionTool {
                caller_thread_id,
                arguments,
                ..
            } = &call.request
            else {
                panic!("expected session tool")
            };
            assert_eq!(caller_thread_id, "owner");
            assert!(arguments.get("caller_thread_id").is_none());
            call.respond(Ok(ControlResponse::SessionToolResult(
                SessionToolReply::ok(json!({})),
            )))
            .unwrap();
        });
        let timeout = Duration::from_secs(3);
        assert!(
            send_pipe_control_request(server.pipe_name(), &request, timeout)
                .unwrap()
                .ok
        );
        worker.join().unwrap();
        assert!(credentials.revoke_token(&request.token));
        let reply = send_pipe_control_request(server.pipe_name(), &request, timeout).unwrap();
        assert_eq!(reply.error.as_deref(), Some("revoked_token"));
        server.shutdown();
        assert!(!path.exists());
    }

    #[cfg(windows)]
    #[test]
    fn named_pipe_server_applies_protected_current_user_sid_dacl() {
        use crate::control::DEFAULT_CONTROL_CHANNEL_CAPACITY;

        let (tx, _rx) = flume::bounded(DEFAULT_CONTROL_CHANNEL_CAPACITY);
        let control = ControlClient::new(tx);
        let credentials = SessionCredentialRegistry::new();
        let mut server = NamedPipeControlServer::start(control, credentials)
            .expect("start Named Pipe server with SID-only DACL");

        let user_sid = current_windows_user_sid_string().expect("resolve current Windows user SID");
        assert!(
            user_sid.starts_with("S-1-5-"),
            "unexpected Windows user SID: {user_sid}"
        );

        let dacl_sddl = windows_impl::query_pipe_dacl_sddl(server.pipe_name())
            .expect("query kernel DACL SDDL of created Named Pipe");
        assert!(
            dacl_sddl.contains(&user_sid),
            "pipe DACL must include current user SID {user_sid}, got: {dacl_sddl}"
        );
        assert!(
            !dacl_sddl.contains(";WD)") && !dacl_sddl.contains(";AU)") && !dacl_sddl.contains(";BU)"),
            "pipe DACL must NOT grant Everyone/AuthenticatedUsers/BuiltinUsers access, got: {dacl_sddl}"
        );

        server.shutdown();
    }

    #[test]
    fn wo_111_discover_cli_binary_prefers_sb_env_and_bin_with_workbench_fallback() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "sb-cli-discover-test-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp discover dir");

        let make_exec = |name: &str| -> PathBuf {
            let p = dir.join(name);
            std::fs::write(&p, b"#!/bin/sh\n").expect("write dummy cli");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let mut perms = std::fs::metadata(&p).unwrap().permissions();
                perms.set_mode(0o755);
                std::fs::set_permissions(&p, perms).unwrap();
            }
            p
        };

        let env_sb = make_exec("custom-sb-cli.exe");
        let env_legacy = make_exec("custom-workbench-cli.exe");
        let bin_legacy = make_exec(if cfg!(windows) {
            "workbench-cli.exe"
        } else {
            "workbench-cli"
        });
        let dirs = vec![dir.clone()];

        // 1. SB_CLI_PATH wins over WORKBENCH_CLI_PATH and search directories.
        assert_eq!(
            discover_cli_binary_with_env_and_dirs(
                Some(env_sb.as_os_str()),
                Some(env_legacy.as_os_str()),
                &dirs,
            ),
            Some(env_sb)
        );

        // 2. WORKBENCH_CLI_PATH fallback works when SB_CLI_PATH is unset or blank.
        assert_eq!(
            discover_cli_binary_with_env_and_dirs(
                Some(std::ffi::OsStr::new("")),
                Some(env_legacy.as_os_str()),
                &dirs,
            ),
            Some(env_legacy)
        );

        // 3. Directory search falls back to legacy workbench-cli when sb-cli is absent.
        assert_eq!(
            discover_cli_binary_with_env_and_dirs(None, None, &dirs),
            Some(bin_legacy)
        );

        // 4. Once sb-cli exists in search dirs, it takes priority over legacy workbench-cli.
        let bin_sb = make_exec(if cfg!(windows) {
            "sb-cli.exe"
        } else {
            "sb-cli"
        });
        assert_eq!(
            discover_cli_binary_with_env_and_dirs(None, None, &dirs),
            Some(bin_sb)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
