//! Bidirectional process lifecycle coupling for default desktop mode (`M4-05`).
//!
//! Enforces zero-orphan mutual fate in [`LifecycleMode::DesktopCoupled`]:
//! - Forward (parent -> children): every managed Harness or companion process runs inside a
//!   Windows Job Object configured with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
//! - Reverse (child -> parent & parent -> child):
//!   - [`spawn_parent_exit_watchdog`] opens the parent's Windows kernel handle with
//!     `OpenProcess(SYNCHRONIZE, ...)` (or takes an inherited raw handle) and waits in
//!     `WaitForSingleObject(INFINITE)`, exiting the child immediately on any parent death
//!     (including Task Manager `TerminateProcess`).
//!   - [`BidirectionalProcessLink`] couples a companion process in [`LifecycleMode::DesktopCoupled`]
//!     so that killing the companion unexpectedly tears down the parent (and all of the parent's
//!     `KILL_ON_JOB_CLOSE` Job Object trees) immediately, while [`LifecycleMode::BackgroundHost`]
//!     reserves the decoupled M5 background-host boundary.

use std::fmt;
use std::process::{ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::process::{JobError, ManagedProcessTree, ProcessJob};

/// Primary environment variable carrying the owning parent PID for child-side exit watchdogs (`M4-05`).
pub const ENV_SB_PARENT_PID: &str = "SB_PARENT_PID";
/// Legacy alias for [`ENV_SB_PARENT_PID`] retained for backwards compatibility.
pub const ENV_WORKBENCH_PARENT_PID: &str = "WORKBENCH_PARENT_PID";

/// Process lifecycle policy distinguishing default desktop mutual-fate coupling from the
/// M5 background-host mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LifecycleMode {
    /// Default desktop mode: parent and companion/managed processes are bidirectionally coupled.
    /// Hard-terminating either side terminates the counterpart and entire process tree immediately.
    #[default]
    DesktopCoupled,
    /// Reserved for M5: background-host mode where closing the GUI does not tear down the host.
    BackgroundHost,
}

impl LifecycleMode {
    pub const fn code(self) -> &'static str {
        match self {
            Self::DesktopCoupled => "desktop_coupled",
            Self::BackgroundHost => "background_host",
        }
    }

    pub const fn from_background_host_mode(enabled: bool) -> Self {
        if enabled {
            Self::BackgroundHost
        } else {
            Self::DesktopCoupled
        }
    }

    pub const fn is_background_host(self) -> bool {
        matches!(self, Self::BackgroundHost)
    }

    pub fn from_cli_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "desktop" | "desktop_coupled" | "coupled" => Some(Self::DesktopCoupled),
            "background" | "background_host" => Some(Self::BackgroundHost),
            _ => None,
        }
    }
}

/// Source of a close / exit request evaluated by [`WindowClosePolicy`] (`M5-04`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseRequest {
    /// User closed the main GUI window (titlebar close button, Alt+F4, `WM_CLOSE`).
    WindowClose,
    /// User requested a full application exit (system tray "彻底退出" or explicit quit button).
    ExplicitExit,
}

/// Authoritative lifecycle decision returned by [`WindowClosePolicy::decide`] (`M5-04`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseDecision {
    /// Close the window, withdraw any tray icon, run `CoreHandle::shutdown()` to terminate all
    /// managed Job Object child process trees & Named Pipe server, and quit the process (`0` orphans).
    ShutdownAndExit,
    /// Close/hide only the GUI window while keeping `CoreRuntime`, durable watches, Named Pipe
    /// server, and background sessions alive behind the Windows system tray icon.
    HideToTray,
}

/// Pure, deterministic window-close and background-host policy state machine (`M5-04`).
///
/// Strictly isolates default [`LifecycleMode::DesktopCoupled`] (M4-05 mutual-fate zero-orphan exit)
/// from explicit opt-in [`LifecycleMode::BackgroundHost`] (close-to-tray persistence until explicit exit).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WindowClosePolicy {
    mode: LifecycleMode,
}

impl WindowClosePolicy {
    pub const fn new(mode: LifecycleMode) -> Self {
        Self { mode }
    }

    pub const fn from_background_host_mode(enabled: bool) -> Self {
        Self {
            mode: LifecycleMode::from_background_host_mode(enabled),
        }
    }

    pub const fn mode(&self) -> LifecycleMode {
        self.mode
    }

    pub const fn is_background_host_mode(&self) -> bool {
        self.mode.is_background_host()
    }

    /// Updates the active lifecycle mode, returning `true` when the mode actually changed.
    pub fn set_mode(&mut self, mode: LifecycleMode) -> bool {
        if self.mode == mode {
            return false;
        }
        self.mode = mode;
        true
    }

    /// Updates the mode from the persisted `background_host_mode` boolean toggle.
    pub fn set_background_host_mode(&mut self, enabled: bool) -> bool {
        self.set_mode(LifecycleMode::from_background_host_mode(enabled))
    }

    /// Evaluates what the desktop shell MUST do when handling `request`.
    pub const fn decide(&self, request: CloseRequest) -> CloseDecision {
        match (self.mode, request) {
            (_, CloseRequest::ExplicitExit) => CloseDecision::ShutdownAndExit,
            (LifecycleMode::DesktopCoupled, CloseRequest::WindowClose) => {
                CloseDecision::ShutdownAndExit
            }
            (LifecycleMode::BackgroundHost, CloseRequest::WindowClose) => CloseDecision::HideToTray,
        }
    }

    /// System tray icon is ONLY registered while `BackgroundHost` mode is explicitly enabled.
    pub const fn should_show_tray_icon(&self) -> bool {
        self.mode.is_background_host()
    }

    /// When disabling `BackgroundHost` mode while no main window is visible, the shell must
    /// reopen the main window so the process never becomes an unreachable headless process without
    /// a tray icon.
    pub const fn should_reopen_window_on_disable(
        prev_mode: LifecycleMode,
        next_mode: LifecycleMode,
        has_visible_window: bool,
    ) -> bool {
        prev_mode.is_background_host() && !next_mode.is_background_host() && !has_visible_window
    }
}

/// Error returned by process lifecycle coupling or native handle operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LifecycleError {
    pub message: String,
}

impl LifecycleError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for LifecycleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for LifecycleError {}

impl From<JobError> for LifecycleError {
    fn from(value: JobError) -> Self {
        Self::new(value.message)
    }
}

/// Target parent process identity observed by [`spawn_parent_exit_watchdog`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParentWatchTarget {
    /// Parent OS process ID opened via `OpenProcess(SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, ...)`.
    Pid(u32),
    /// Inherited Win32 process kernel handle (transferred directly from parent).
    #[cfg(windows)]
    InheritedHandle(usize),
}

/// Owned, thread-safe Win32 process kernel handle wrapper for wait/liveness/termination checks.
pub struct ProcessKernelHandle {
    #[cfg(windows)]
    raw: *mut std::ffi::c_void,
    #[cfg(unix)]
    pid: libc::pid_t,
}

#[cfg(windows)]
unsafe impl Send for ProcessKernelHandle {}
#[cfg(windows)]
unsafe impl Sync for ProcessKernelHandle {}

impl fmt::Debug for ProcessKernelHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProcessKernelHandle")
            .finish_non_exhaustive()
    }
}

impl ProcessKernelHandle {
    /// Opens an existing process by PID with `SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION`.
    pub fn open_for_wait(pid: u32) -> Result<Self, LifecycleError> {
        if pid == 0 {
            return Err(LifecycleError::new("cannot watch parent pid 0"));
        }
        #[cfg(windows)]
        {
            let raw = windows_impl::open_process(
                windows_impl::SYNCHRONIZE | windows_impl::PROCESS_QUERY_LIMITED_INFORMATION,
                pid,
            )?;
            Ok(Self { raw })
        }
        #[cfg(unix)]
        {
            let pid = libc::pid_t::try_from(pid)
                .map_err(|_| LifecycleError::new("PID exceeds pid_t range"))?;
            Ok(Self { pid })
        }
    }

    /// Opens an existing process by PID with `PROCESS_TERMINATE | SYNCHRONIZE`.
    pub fn open_for_terminate(pid: u32) -> Result<Self, LifecycleError> {
        if pid == 0 {
            return Err(LifecycleError::new("cannot terminate pid 0"));
        }
        #[cfg(windows)]
        {
            let raw = windows_impl::open_process(
                windows_impl::PROCESS_TERMINATE | windows_impl::SYNCHRONIZE,
                pid,
            )?;
            Ok(Self { raw })
        }
        #[cfg(unix)]
        {
            Self::open_for_wait(pid)
        }
    }

    /// Wraps an already-owned Win32 process kernel handle (will be closed on drop).
    ///
    /// # Safety
    /// Caller must transfer exclusive ownership of a valid Win32 process `HANDLE` with at least
    /// `SYNCHRONIZE` access.
    #[cfg(windows)]
    pub unsafe fn from_owned_raw(raw: *mut std::ffi::c_void) -> Result<Self, LifecycleError> {
        if raw.is_null() || raw as isize == -1 {
            return Err(LifecycleError::new("invalid raw Windows process handle"));
        }
        Ok(Self { raw })
    }

    /// Blocks indefinitely in `WaitForSingleObject(INFINITE)` until the target process exits.
    pub fn wait_exit(&self) -> Result<(), LifecycleError> {
        #[cfg(windows)]
        {
            windows_impl::wait_for_single_object_infinite(self.raw)
        }
        #[cfg(unix)]
        {
            while self.is_alive() {
                thread::sleep(Duration::from_millis(250));
            }
            Ok(())
        }
    }

    /// Waits up to `timeout` for the target process to exit. Returns `Ok(true)` if exited.
    pub fn wait_exit_timeout(&self, timeout: Duration) -> Result<bool, LifecycleError> {
        #[cfg(windows)]
        {
            windows_impl::wait_for_single_object_timeout(self.raw, timeout)
        }
        #[cfg(unix)]
        {
            let start = Instant::now();
            while self.is_alive() {
                let remaining = timeout.saturating_sub(start.elapsed());
                if remaining.is_zero() {
                    return Ok(false);
                }
                thread::sleep(remaining.min(Duration::from_millis(50)));
            }
            Ok(true)
        }
    }

    /// Returns `true` if the referenced process is still running.
    pub fn is_alive(&self) -> bool {
        #[cfg(windows)]
        {
            windows_impl::is_handle_process_alive(self.raw)
        }
        #[cfg(unix)]
        {
            is_process_alive(self.pid as u32)
        }
    }

    /// Hard-terminates the process via Win32 `TerminateProcess` (identical to Task Manager End Task).
    pub fn terminate(&self, exit_code: u32) -> Result<(), LifecycleError> {
        #[cfg(windows)]
        {
            windows_impl::terminate_process(self.raw, exit_code)
        }
        #[cfg(unix)]
        {
            let _ = exit_code;
            // SAFETY: open_for_terminate rejects zero and out-of-range PIDs.
            if unsafe { libc::kill(self.pid, libc::SIGKILL) } == -1 {
                return Err(LifecycleError::new(
                    std::io::Error::last_os_error().to_string(),
                ));
            }
            Ok(())
        }
    }

    #[cfg(windows)]
    fn wait_or_cancel(&self, cancel_event: &windows_impl::WinEventHandle) -> bool {
        windows_impl::wait_process_or_cancel(self.raw, cancel_event.raw)
    }
}

#[cfg(windows)]
impl Drop for ProcessKernelHandle {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            windows_impl::close_handle(self.raw);
            self.raw = std::ptr::null_mut();
        }
    }
}

/// Checks whether OS process `pid` is currently alive (returns `false` once exited).
pub fn is_process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(windows)]
    {
        match ProcessKernelHandle::open_for_wait(pid) {
            Ok(handle) => handle.is_alive(),
            Err(_) => false,
        }
    }
    #[cfg(unix)]
    {
        let Ok(pid) = libc::pid_t::try_from(pid) else {
            return false;
        };
        // SAFETY: signal zero probes a single positive PID without sending a signal.
        if unsafe { libc::kill(pid, 0) } != 0 {
            let denied =
                std::io::Error::last_os_error().kind() == std::io::ErrorKind::PermissionDenied;
            if !cfg!(target_os = "macos") || !denied {
                return denied;
            }
        }
        #[cfg(target_os = "macos")]
        if let Ok(output) = Command::new("ps")
            .args(["-o", "stat=", "-p"])
            .arg(pid.to_string())
            .output()
            && output.status.success()
            && output.stdout.contains(&b'Z')
        {
            return false;
        }
        #[cfg(target_os = "linux")]
        if let Some((state, _)) = super::job::linux_process_state(pid as u32) {
            return !matches!(state, 'Z' | 'X');
        }
        true
    }
}

/// Polls until every PID in `pids` has exited, returning any surviving PIDs if `timeout` elapses.
pub fn wait_pids_exited(pids: &[u32], timeout: Duration) -> Result<(), Vec<u32>> {
    let deadline = Instant::now() + timeout;
    loop {
        let alive: Vec<u32> = pids
            .iter()
            .copied()
            .filter(|&pid| is_process_alive(pid))
            .collect();
        if alive.is_empty() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(alive);
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// Hard-terminates process `pid` via Win32 `TerminateProcess` (no graceful destructors run).
pub fn terminate_process_by_pid(pid: u32, exit_code: u32) -> Result<(), LifecycleError> {
    let handle = ProcessKernelHandle::open_for_terminate(pid)?;
    handle.terminate(exit_code)
}

/// Guard for a background parent-exit watchdog thread.
pub struct ParentExitWatchdog {
    disarmed: Arc<AtomicBool>,
    #[cfg(windows)]
    cancel_event: Option<windows_impl::WinEventHandle>,
    worker: Option<JoinHandle<()>>,
}

impl fmt::Debug for ParentExitWatchdog {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ParentExitWatchdog").finish_non_exhaustive()
    }
}

impl ParentExitWatchdog {
    /// Disarms the watchdog so subsequent parent exit will not trigger the termination callback
    /// and cleanly wakes/joins the watcher thread.
    pub fn disarm(&mut self) {
        self.disarmed.store(true, Ordering::Release);
        #[cfg(windows)]
        if let Some(ref ev) = self.cancel_event {
            ev.signal();
        }
        if let Some(handle) = self.worker.take()
            && handle.thread().id() != thread::current().id()
        {
            let _ = handle.join();
        }
    }
}

impl Drop for ParentExitWatchdog {
    fn drop(&mut self) {
        self.disarm();
    }
}

/// Spawns a child-side parent-exit watchdog that blocks on the parent's kernel handle via
/// `WaitForSingleObject(INFINITE)` and immediately calls `std::process::exit(exit_code)` when
/// the parent process terminates by any means (including `TerminateProcess`).
///
/// If the parent process has already exited when called, this function exits immediately.
pub fn spawn_parent_exit_watchdog(
    target: ParentWatchTarget,
    exit_code: i32,
) -> Result<(), LifecycleError> {
    let handle = resolve_watch_target(target)?;
    if !handle.is_alive() {
        std::process::exit(exit_code);
    }
    thread::Builder::new()
        .name("parent-exit-watchdog".to_string())
        .spawn(move || {
            let _ = handle.wait_exit();
            std::process::exit(exit_code);
        })
        .map_err(|err| LifecycleError::new(format!("failed to spawn parent watchdog: {err}")))?;
    Ok(())
}

fn parse_parent_pid_from_env_values(
    sb_val: Option<&str>,
    legacy_val: Option<&str>,
    current_pid: u32,
) -> Result<Option<u32>, LifecycleError> {
    let selected = sb_val
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| (ENV_SB_PARENT_PID, s))
        .or_else(|| {
            legacy_val
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| (ENV_WORKBENCH_PARENT_PID, s))
        });
    let Some((env_name, trimmed)) = selected else {
        return Ok(None);
    };
    let pid = trimmed
        .parse::<u32>()
        .map_err(|err| LifecycleError::new(format!("invalid {env_name}='{trimmed}': {err}")))?;
    if pid == 0 || pid == current_pid {
        return Ok(None);
    }
    Ok(Some(pid))
}

/// Arms [`spawn_parent_exit_watchdog`] from [`ENV_SB_PARENT_PID`] (falling back to legacy
/// [`ENV_WORKBENCH_PARENT_PID`]) when set to a non-zero PID (and different from the current PID).
/// Returns `Ok(Some(pid))` if armed.
pub fn arm_parent_exit_watchdog_from_env(exit_code: i32) -> Result<Option<u32>, LifecycleError> {
    let sb_val = std::env::var(ENV_SB_PARENT_PID).ok();
    let legacy_val = std::env::var(ENV_WORKBENCH_PARENT_PID).ok();
    let Some(pid) = parse_parent_pid_from_env_values(
        sb_val.as_deref(),
        legacy_val.as_deref(),
        std::process::id(),
    )?
    else {
        return Ok(None);
    };
    spawn_parent_exit_watchdog(ParentWatchTarget::Pid(pid), exit_code)?;
    Ok(Some(pid))
}

/// Spawns a cancellable process-exit watchdog that invokes `on_exit` when `handle` terminates
/// unless disarmed first.
pub fn spawn_cancellable_process_watchdog<F>(
    handle: ProcessKernelHandle,
    thread_name: &str,
    on_exit: F,
) -> Result<ParentExitWatchdog, LifecycleError>
where
    F: FnOnce() + Send + 'static,
{
    let disarmed = Arc::new(AtomicBool::new(false));
    let disarmed_worker = Arc::clone(&disarmed);

    #[cfg(windows)]
    let cancel_event = windows_impl::WinEventHandle::create_manual_reset()?;
    #[cfg(windows)]
    let cancel_event_worker = cancel_event.duplicate()?;

    let worker = thread::Builder::new()
        .name(thread_name.to_string())
        .spawn(move || {
            #[cfg(windows)]
            {
                let exited = handle.wait_or_cancel(&cancel_event_worker);
                if exited && !disarmed_worker.load(Ordering::Acquire) {
                    on_exit();
                }
            }
            #[cfg(unix)]
            {
                while !disarmed_worker.load(Ordering::Acquire) {
                    if !handle.is_alive() && !disarmed_worker.load(Ordering::Acquire) {
                        on_exit();
                        break;
                    }
                    thread::sleep(Duration::from_millis(50));
                }
            }
        })
        .map_err(|err| LifecycleError::new(format!("failed to spawn watchdog thread: {err}")))?;

    Ok(ParentExitWatchdog {
        disarmed,
        #[cfg(windows)]
        cancel_event: Some(cancel_event),
        worker: Some(worker),
    })
}

fn resolve_watch_target(target: ParentWatchTarget) -> Result<ProcessKernelHandle, LifecycleError> {
    match target {
        ParentWatchTarget::Pid(pid) => ProcessKernelHandle::open_for_wait(pid),
        #[cfg(windows)]
        ParentWatchTarget::InheritedHandle(raw) => unsafe {
            ProcessKernelHandle::from_owned_raw(raw as *mut std::ffi::c_void)
        },
    }
}

/// Bidirectional parent <-> companion process link for [`LifecycleMode::DesktopCoupled`] (`M4-05`).
///
/// - Forward: spawns the companion inside a `KILL_ON_JOB_CLOSE` [`ManagedProcessTree`] and injects
///   [`ENV_WORKBENCH_PARENT_PID`] so the companion watches the parent's kernel handle too.
/// - Reverse: in [`LifecycleMode::DesktopCoupled`], monitors the companion's duplicated kernel
///   process handle; if the companion is killed unexpectedly (e.g. via Task Manager
///   `TerminateProcess`), terminates any coupled Job Objects and triggers the parent exit action
///   (default: `std::process::exit(exit_code)`), guaranteeing zero surviving processes on either
///   side.
/// - In [`LifecycleMode::BackgroundHost`], the reverse parent-kill trigger is disabled.
pub struct BidirectionalProcessLink {
    mode: LifecycleMode,
    tree: ManagedProcessTree,
    reverse_watchdog: Option<ParentExitWatchdog>,
}

impl fmt::Debug for BidirectionalProcessLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BidirectionalProcessLink")
            .field("mode", &self.mode)
            .field("companion_pid", &self.tree.root_pid())
            .finish_non_exhaustive()
    }
}

impl BidirectionalProcessLink {
    /// Spawns a coupled companion process under `mode`. In [`LifecycleMode::DesktopCoupled`],
    /// unexpected death of the companion terminates `coupled_jobs` and exits the current process
    /// with `parent_exit_code`.
    pub fn spawn(
        command: &mut Command,
        mode: LifecycleMode,
        coupled_jobs: Vec<Arc<ProcessJob>>,
        parent_exit_code: i32,
    ) -> Result<Self, LifecycleError> {
        Self::spawn_with_on_companion_exit(command, mode, move || {
            for job in &coupled_jobs {
                let _ = job.terminate(1);
            }
            std::process::exit(parent_exit_code);
        })
    }

    /// Spawns a coupled companion process with a custom reverse-termination callback (used by
    /// deterministic unit tests as well as [`Self::spawn`]).
    pub fn spawn_with_on_companion_exit<F>(
        command: &mut Command,
        mode: LifecycleMode,
        on_companion_exit: F,
    ) -> Result<Self, LifecycleError>
    where
        F: FnOnce() + Send + 'static,
    {
        if mode == LifecycleMode::DesktopCoupled {
            let pid = std::process::id().to_string();
            command.env(ENV_SB_PARENT_PID, &pid);
            command.env(ENV_WORKBENCH_PARENT_PID, &pid);
        }
        let tree = ManagedProcessTree::spawn(command)?;

        let reverse_watchdog = if mode == LifecycleMode::DesktopCoupled {
            #[cfg(windows)]
            {
                let dup_raw = tree.duplicate_root_wait_handle()?;
                let handle = unsafe { ProcessKernelHandle::from_owned_raw(dup_raw)? };
                Some(spawn_cancellable_process_watchdog(
                    handle,
                    "companion-exit-watchdog",
                    on_companion_exit,
                )?)
            }
            #[cfg(unix)]
            {
                Some(spawn_cancellable_process_watchdog(
                    ProcessKernelHandle::open_for_wait(tree.root_pid())?,
                    "companion-exit-watchdog",
                    on_companion_exit,
                )?)
            }
        } else {
            None
        };

        Ok(Self {
            mode,
            tree,
            reverse_watchdog,
        })
    }

    pub const fn mode(&self) -> LifecycleMode {
        self.mode
    }

    pub const fn companion_pid(&self) -> u32 {
        self.tree.root_pid()
    }

    pub fn job(&self) -> Arc<ProcessJob> {
        self.tree.job()
    }

    pub fn alive_pids(&self) -> Result<Vec<u32>, JobError> {
        self.tree.alive_pids()
    }

    pub fn take_stdio(&mut self) -> (Option<ChildStdin>, Option<ChildStdout>, Option<ChildStderr>) {
        self.tree.take_stdio()
    }

    pub fn try_wait(&mut self) -> Result<Option<ExitStatus>, JobError> {
        self.tree.try_wait()
    }

    /// Disarms the reverse watchdog FIRST, then cleanly shuts down the companion Job Object tree
    /// without triggering parent exit.
    pub fn disarm_and_shutdown(&mut self, timeout: Duration) -> Result<(), JobError> {
        if let Some(mut guard) = self.reverse_watchdog.take() {
            guard.disarm();
        }
        self.tree.terminate_and_wait(timeout)
    }
}

impl Drop for BidirectionalProcessLink {
    fn drop(&mut self) {
        if let Some(mut guard) = self.reverse_watchdog.take() {
            guard.disarm();
        }
    }
}

#[cfg(windows)]
mod windows_impl {
    use std::ffi::c_void;
    use std::ptr::{null, null_mut};
    use std::time::Duration;

    use super::LifecycleError;

    pub(super) const SYNCHRONIZE: u32 = 0x0010_0000;
    pub(super) const PROCESS_TERMINATE: u32 = 0x0001;
    pub(super) const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;

    const INFINITE: u32 = 0xFFFF_FFFF;
    const WAIT_OBJECT_0: u32 = 0x0000_0000;
    const WAIT_TIMEOUT: u32 = 0x0000_0102;
    const STILL_ACTIVE: u32 = 259;
    const DUPLICATE_SAME_ACCESS: u32 = 0x0000_0002;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(
            dw_desired_access: u32,
            b_inherit_handle: i32,
            dw_process_id: u32,
        ) -> *mut c_void;
        fn WaitForSingleObject(h_handle: *mut c_void, dw_milliseconds: u32) -> u32;
        fn WaitForMultipleObjects(
            n_count: u32,
            lp_handles: *const *mut c_void,
            b_wait_all: i32,
            dw_milliseconds: u32,
        ) -> u32;
        fn CreateEventW(
            lp_event_attributes: *const c_void,
            b_manual_reset: i32,
            b_initial_state: i32,
            lp_name: *const u16,
        ) -> *mut c_void;
        fn SetEvent(h_event: *mut c_void) -> i32;
        fn GetExitCodeProcess(h_process: *mut c_void, lp_exit_code: *mut u32) -> i32;
        fn TerminateProcess(h_process: *mut c_void, u_exit_code: u32) -> i32;
        fn GetCurrentProcess() -> *mut c_void;
        fn DuplicateHandle(
            h_source_process_handle: *mut c_void,
            h_source_handle: *mut c_void,
            h_target_process_handle: *mut c_void,
            lp_target_handle: *mut *mut c_void,
            dw_desired_access: u32,
            b_inherit_handle: i32,
            dw_options: u32,
        ) -> i32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
        fn GetLastError() -> u32;
    }

    pub(super) struct WinEventHandle {
        pub(super) raw: *mut c_void,
    }

    unsafe impl Send for WinEventHandle {}
    unsafe impl Sync for WinEventHandle {}

    impl WinEventHandle {
        pub(super) fn create_manual_reset() -> Result<Self, LifecycleError> {
            let raw = unsafe { CreateEventW(null(), 1, 0, null()) };
            if raw.is_null() {
                let err = unsafe { GetLastError() };
                return Err(LifecycleError::new(format!(
                    "CreateEventW failed with Win32 error {err}"
                )));
            }
            Ok(Self { raw })
        }

        pub(super) fn duplicate(&self) -> Result<Self, LifecycleError> {
            let mut out: *mut c_void = null_mut();
            let current = unsafe { GetCurrentProcess() };
            let ok = unsafe {
                DuplicateHandle(
                    current,
                    self.raw,
                    current,
                    &mut out,
                    0,
                    0,
                    DUPLICATE_SAME_ACCESS,
                )
            };
            if ok == 0 || out.is_null() {
                let err = unsafe { GetLastError() };
                return Err(LifecycleError::new(format!(
                    "DuplicateHandle(event) failed with Win32 error {err}"
                )));
            }
            Ok(Self { raw: out })
        }

        pub(super) fn signal(&self) {
            if !self.raw.is_null() {
                unsafe {
                    let _ = SetEvent(self.raw);
                }
            }
        }
    }

    impl Drop for WinEventHandle {
        fn drop(&mut self) {
            if !self.raw.is_null() {
                close_handle(self.raw);
                self.raw = null_mut();
            }
        }
    }

    pub(super) fn open_process(access: u32, pid: u32) -> Result<*mut c_void, LifecycleError> {
        let handle = unsafe { OpenProcess(access, 0, pid) };
        if handle.is_null() {
            let err = unsafe { GetLastError() };
            return Err(LifecycleError::new(format!(
                "OpenProcess(pid={pid}) failed with Win32 error {err}"
            )));
        }
        Ok(handle)
    }

    pub(super) fn wait_for_single_object_infinite(
        handle: *mut c_void,
    ) -> Result<(), LifecycleError> {
        let rc = unsafe { WaitForSingleObject(handle, INFINITE) };
        if rc == WAIT_OBJECT_0 {
            Ok(())
        } else {
            let err = unsafe { GetLastError() };
            Err(LifecycleError::new(format!(
                "WaitForSingleObject(INFINITE) returned {rc:#x} (Win32 error {err})"
            )))
        }
    }

    pub(super) fn wait_for_single_object_timeout(
        handle: *mut c_void,
        timeout: Duration,
    ) -> Result<bool, LifecycleError> {
        let ms = u32::try_from(timeout.as_millis()).unwrap_or(INFINITE - 1);
        let rc = unsafe { WaitForSingleObject(handle, ms) };
        match rc {
            WAIT_OBJECT_0 => Ok(true),
            WAIT_TIMEOUT => Ok(false),
            other => {
                let err = unsafe { GetLastError() };
                Err(LifecycleError::new(format!(
                    "WaitForSingleObject({ms}ms) returned {other:#x} (Win32 error {err})"
                )))
            }
        }
    }

    /// Waits for either `process_handle` (returns `true`) or `cancel_event` (returns `false`).
    pub(super) fn wait_process_or_cancel(
        process_handle: *mut c_void,
        cancel_event: *mut c_void,
    ) -> bool {
        let handles = [process_handle, cancel_event];
        let rc = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
        rc == WAIT_OBJECT_0
    }

    pub(super) fn is_handle_process_alive(handle: *mut c_void) -> bool {
        let wait_rc = unsafe { WaitForSingleObject(handle, 0) };
        if wait_rc == WAIT_OBJECT_0 {
            return false;
        }
        let mut exit_code: u32 = 0;
        let ok = unsafe { GetExitCodeProcess(handle, &mut exit_code) };
        if ok != 0 {
            exit_code == STILL_ACTIVE
        } else {
            wait_rc == WAIT_TIMEOUT
        }
    }

    pub(super) fn terminate_process(
        handle: *mut c_void,
        exit_code: u32,
    ) -> Result<(), LifecycleError> {
        let ok = unsafe { TerminateProcess(handle, exit_code) };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            return Err(LifecycleError::new(format!(
                "TerminateProcess failed with Win32 error {err}"
            )));
        }
        Ok(())
    }

    pub(super) fn close_handle(handle: *mut c_void) {
        unsafe {
            let _ = CloseHandle(handle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifecycle_mode_parses_desktop_and_background_modes() {
        assert_eq!(LifecycleMode::default(), LifecycleMode::DesktopCoupled);
        assert_eq!(
            LifecycleMode::from_cli_str("desktop_coupled"),
            Some(LifecycleMode::DesktopCoupled)
        );
        assert_eq!(
            LifecycleMode::from_cli_str("background_host"),
            Some(LifecycleMode::BackgroundHost)
        );
        assert_eq!(LifecycleMode::from_cli_str("unknown"), None);
    }

    #[cfg(windows)]
    #[test]
    fn bidirectional_link_fires_reverse_callback_in_desktop_coupled_and_not_in_background_host() {
        use std::process::Stdio;
        use std::sync::mpsc;

        // 1. DesktopCoupled: hard-killing companion fires reverse callback promptly.
        let (tx, rx) = mpsc::channel::<()>();
        let mut cmd = Command::new("cmd.exe");
        cmd.args(["/C", "ping -n 30 127.0.0.1 >nul"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        let mut link = BidirectionalProcessLink::spawn_with_on_companion_exit(
            &mut cmd,
            LifecycleMode::DesktopCoupled,
            move || {
                let _ = tx.send(());
            },
        )
        .expect("spawn desktop-coupled companion");

        let companion_pid = link.companion_pid();
        assert!(is_process_alive(companion_pid));
        terminate_process_by_pid(companion_pid, 1).expect("TerminateProcess companion");

        rx.recv_timeout(Duration::from_secs(3))
            .expect("reverse watchdog must fire immediately when companion is killed");
        link.disarm_and_shutdown(Duration::from_secs(3))
            .expect("cleanup remaining job processes");
        assert!(wait_pids_exited(&[companion_pid], Duration::from_secs(3)).is_ok());

        // 2. BackgroundHost: companion death does NOT trigger reverse parent-kill callback.
        let (bg_tx, bg_rx) = mpsc::channel::<()>();
        let mut bg_cmd = Command::new("cmd.exe");
        bg_cmd
            .args(["/C", "ping -n 30 127.0.0.1 >nul"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        let mut bg_link = BidirectionalProcessLink::spawn_with_on_companion_exit(
            &mut bg_cmd,
            LifecycleMode::BackgroundHost,
            move || {
                let _ = bg_tx.send(());
            },
        )
        .expect("spawn background-host companion");
        let bg_pid = bg_link.companion_pid();
        terminate_process_by_pid(bg_pid, 1).expect("TerminateProcess bg companion");
        assert!(wait_pids_exited(&[bg_pid], Duration::from_secs(3)).is_ok());
        assert!(
            bg_rx.recv_timeout(Duration::from_millis(200)).is_err(),
            "BackgroundHost mode must not trigger parent termination on companion exit"
        );
        bg_link
            .disarm_and_shutdown(Duration::from_secs(3))
            .expect("cleanup bg job");
    }

    #[test]
    fn window_close_policy_isolates_desktop_coupled_and_background_host_modes() {
        // Default mode is DesktopCoupled: closing the window immediately shuts down and exits.
        let mut policy = WindowClosePolicy::default();
        assert_eq!(policy.mode(), LifecycleMode::DesktopCoupled);
        assert!(!policy.is_background_host_mode());
        assert!(!policy.should_show_tray_icon());
        assert_eq!(
            policy.decide(CloseRequest::WindowClose),
            CloseDecision::ShutdownAndExit
        );
        assert_eq!(
            policy.decide(CloseRequest::ExplicitExit),
            CloseDecision::ShutdownAndExit
        );

        // Hot-switch to BackgroundHost: closing window hides to tray, explicit exit still shuts down.
        assert!(policy.set_background_host_mode(true));
        assert!(!policy.set_background_host_mode(true)); // idempotent
        assert_eq!(policy.mode(), LifecycleMode::BackgroundHost);
        assert!(policy.is_background_host_mode());
        assert!(policy.should_show_tray_icon());
        assert_eq!(
            policy.decide(CloseRequest::WindowClose),
            CloseDecision::HideToTray
        );
        assert_eq!(
            policy.decide(CloseRequest::ExplicitExit),
            CloseDecision::ShutdownAndExit
        );

        // Disabling background mode while window is hidden must request reopening the main window.
        assert!(WindowClosePolicy::should_reopen_window_on_disable(
            LifecycleMode::BackgroundHost,
            LifecycleMode::DesktopCoupled,
            false
        ));
        assert!(!WindowClosePolicy::should_reopen_window_on_disable(
            LifecycleMode::BackgroundHost,
            LifecycleMode::DesktopCoupled,
            true
        ));

        // Hot-switch back to DesktopCoupled: restores immediate ShutdownAndExit & removes tray.
        assert!(policy.set_background_host_mode(false));
        assert_eq!(policy.mode(), LifecycleMode::DesktopCoupled);
        assert!(!policy.should_show_tray_icon());
        assert_eq!(
            policy.decide(CloseRequest::WindowClose),
            CloseDecision::ShutdownAndExit
        );
    }

    #[test]
    fn wo_111_parent_pid_env_prefers_sb_and_falls_back_to_workbench() {
        let current_pid = 9999;
        assert_eq!(
            parse_parent_pid_from_env_values(Some("1234"), Some("5678"), current_pid).unwrap(),
            Some(1234)
        );
        assert_eq!(
            parse_parent_pid_from_env_values(None, Some("5678"), current_pid).unwrap(),
            Some(5678)
        );
        assert_eq!(
            parse_parent_pid_from_env_values(Some("   "), Some(" 5678 "), current_pid).unwrap(),
            Some(5678)
        );
        assert_eq!(
            parse_parent_pid_from_env_values(None, None, current_pid).unwrap(),
            None
        );
        assert_eq!(
            parse_parent_pid_from_env_values(Some("0"), Some("5678"), current_pid).unwrap(),
            None
        );
        assert_eq!(
            parse_parent_pid_from_env_values(Some("9999"), Some("5678"), current_pid).unwrap(),
            None
        );
        let sb_err = parse_parent_pid_from_env_values(Some("nope"), Some("5678"), current_pid)
            .unwrap_err();
        assert!(sb_err.message.contains(ENV_SB_PARENT_PID));
        let legacy_err = parse_parent_pid_from_env_values(None, Some("nope"), current_pid)
            .unwrap_err();
        assert!(legacy_err.message.contains(ENV_WORKBENCH_PARENT_PID));
    }
}
