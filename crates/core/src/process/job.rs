//! Windows Job Object / Unix process group managed process tree (`M1-03`).
//!
//! On Unix the root starts a fresh group before exec. Linux tracks non-zombie group members
//! via procfs, other Unix systems via ps. Children starting a new session leave the group.
//! On Windows every spawned Harness root process and all of its descendants (child tools,
//! local MCP servers, etc.) are bound to a Win32 Job Object configured with
//! `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`. Provides live process-tree PID enumeration via
//! `QueryInformationJobObject(JobObjectBasicProcessIdList)` and deterministic teardown
//! via `TerminateJobObject` + wait until the alive PID list drains to zero.

use std::fmt;
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Error returned by Windows Job Object or managed process-tree operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobError {
    pub message: String,
}

impl JobError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for JobError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for JobError {}

/// Thread-safe RAII wrapper around a Win32 Job Object handle configured with
/// `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
pub struct ProcessJob {
    #[cfg(windows)]
    inner: windows_impl::WinJobHandle,
    #[cfg(unix)]
    pgid: std::sync::OnceLock<libc::pid_t>,
}

impl fmt::Debug for ProcessJob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProcessJob").finish_non_exhaustive()
    }
}

impl ProcessJob {
    /// Creates an anonymous Windows Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
    pub fn new() -> Result<Self, JobError> {
        #[cfg(windows)]
        {
            Ok(Self {
                inner: windows_impl::WinJobHandle::create_kill_on_close()?,
            })
        }
        #[cfg(unix)]
        {
            Ok(Self {
                pgid: std::sync::OnceLock::new(),
            })
        }
    }

    /// Assigns an existing spawned [`Child`] process into this Job Object.
    pub fn assign_child(&self, child: &Child) -> Result<(), JobError> {
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle as _;
            self.inner.assign_process(child.as_raw_handle())
        }
        #[cfg(unix)]
        {
            let pid = child.id() as libc::pid_t;
            // SAFETY: only adopt a fresh group led by this child, never the host group.
            if pid <= 1 || unsafe { libc::getpgid(pid) } != pid {
                return Err(JobError::new("child is not a process group leader"));
            }
            self.pgid
                .set(pid)
                .map_err(|_| JobError::new("group already assigned"))
        }
    }

    /// Enumerates all currently alive process IDs inside this Job Object (root + descendants).
    pub fn alive_pids(&self) -> Result<Vec<u32>, JobError> {
        #[cfg(windows)]
        {
            self.inner.query_process_ids()
        }
        #[cfg(unix)]
        {
            let Some(&pgid) = self.pgid.get() else {
                return Ok(Vec::new());
            };
            #[cfg(target_os = "linux")]
            {
                let entries = std::fs::read_dir("/proc")
                    .map_err(|err| JobError::new(format!("read /proc: {err}")))?;
                Ok(entries
                    .flatten()
                    .filter_map(|entry| {
                        let pid = entry.file_name().to_str()?.parse().ok()?;
                        let (state, group) = linux_process_state(pid)?;
                        (group == pgid && !matches!(state, 'Z' | 'X')).then_some(pid)
                    })
                    .collect())
            }
            #[cfg(not(target_os = "linux"))]
            {
                let output = Command::new("ps")
                    .args(["-axo", "pid=,pgid=,stat="])
                    .output()
                    .map_err(|err| JobError::new(format!("list process groups: {err}")))?;
                if !output.status.success() {
                    return Err(JobError::new(format!("ps failed: {}", output.status)));
                }
                Ok(parse_ps_group_pids(
                    &String::from_utf8_lossy(&output.stdout),
                    pgid,
                ))
            }
        }
    }

    /// Terminates every process in this Job Object with `exit_code`.
    pub fn terminate(&self, exit_code: u32) -> Result<(), JobError> {
        #[cfg(windows)]
        {
            self.inner.terminate(exit_code)
        }
        #[cfg(unix)]
        {
            let _ = exit_code;
            if let Some(&pgid) = self.pgid.get() {
                // SAFETY: assign_child only accepts a dedicated group with pgid > 1.
                if unsafe { libc::kill(-pgid, libc::SIGKILL) } == -1 {
                    let err = std::io::Error::last_os_error();
                    if err.raw_os_error() != Some(libc::ESRCH) {
                        return Err(JobError::new(format!("kill group {pgid}: {err}")));
                    }
                }
            }
            Ok(())
        }
    }

    /// Terminates every process in this Job Object and polls `JobObjectBasicProcessIdList`
    /// until zero processes remain or `timeout` elapses.
    pub fn terminate_and_wait(&self, exit_code: u32, timeout: Duration) -> Result<(), JobError> {
        self.terminate(exit_code)?;
        self.wait_until_empty(timeout)
    }

    /// Polls `alive_pids()` until zero processes remain in the Job Object or `timeout` elapses.
    pub fn wait_until_empty(&self, timeout: Duration) -> Result<(), JobError> {
        let deadline = Instant::now() + timeout;
        loop {
            let pids = self.alive_pids()?;
            if pids.is_empty() {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(JobError::new(format!(
                    "timed out waiting for Job Object processes to exit; remaining pids: {pids:?}"
                )));
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    }
}

#[cfg(any(test, all(unix, not(target_os = "linux"))))]
fn parse_ps_group_pids(output: &str, pgid: i32) -> Vec<u32> {
    output
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_ascii_whitespace();
            let pid = fields.next()?.parse::<u32>().ok()?;
            let group = fields.next()?.parse::<i32>().ok()?;
            let stat = fields.next()?;
            (pid > 0 && group == pgid && !stat.contains('Z')).then_some(pid)
        })
        .collect()
}

/// Linux stat fields 3 (state) and 5 (process group). The command can contain spaces and ')'.
#[cfg(target_os = "linux")]
pub(super) fn linux_process_state(pid: u32) -> Option<(char, libc::pid_t)> {
    let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
    let fields = &stat[stat.iter().rposition(|&b| b == b')')? + 1..];
    let mut fields = std::str::from_utf8(fields).ok()?.split_ascii_whitespace();
    Some((fields.next()?.chars().next()?, fields.nth(1)?.parse().ok()?))
}

/// A root process and its descendants in a Windows Job Object or dedicated Unix process group.
pub struct ManagedProcessTree {
    job: Arc<ProcessJob>,
    child: Option<Child>,
    root_pid: u32,
}

impl ManagedProcessTree {
    /// Configures `CREATE_NO_WINDOW` on Windows, spawns `command`, and immediately binds the
    /// process to a fresh `KILL_ON_JOB_CLOSE` Job Object so neither the root process nor any
    /// descendant (e.g. local MCP server) can leak as an orphan.
    pub fn spawn(command: &mut Command) -> Result<Self, JobError> {
        let job = Arc::new(ProcessJob::new()?);

        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            command.process_group(0);
        }

        let mut child = command
            .spawn()
            .map_err(|err| JobError::new(format!("failed to spawn process: {err}")))?;
        let root_pid = child.id();

        if let Err(err) = job.assign_child(&child) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(err);
        }

        Ok(Self {
            job,
            child: Some(child),
            root_pid,
        })
    }

    /// Shared handle to the underlying [`ProcessJob`] (for safe concurrent PID telemetry queries).
    pub fn job(&self) -> Arc<ProcessJob> {
        Arc::clone(&self.job)
    }

    /// OS PID of the root process spawned for this tree.
    pub const fn root_pid(&self) -> u32 {
        self.root_pid
    }

    /// Duplicates the root child's Win32 process kernel handle with
    /// `SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION` so lifecycle watchdogs can wait on the
    /// exact kernel object without PID-reuse races.
    #[cfg(windows)]
    pub(crate) fn duplicate_root_wait_handle(&self) -> Result<*mut std::ffi::c_void, JobError> {
        use std::os::windows::io::AsRawHandle as _;
        let child = self
            .child
            .as_ref()
            .ok_or_else(|| JobError::new("root child handle already reaped"))?;
        windows_impl::duplicate_process_wait_handle(child.as_raw_handle())
    }

    /// Takes ownership of the child's piped stdio streams (each `Some` if configured as piped).
    pub fn take_stdio(&mut self) -> (Option<ChildStdin>, Option<ChildStdout>, Option<ChildStderr>) {
        match self.child.as_mut() {
            Some(child) => (child.stdin.take(), child.stdout.take(), child.stderr.take()),
            None => (None, None, None),
        }
    }

    /// Non-blocking status check on the root child process.
    pub fn try_wait(&mut self) -> Result<Option<ExitStatus>, JobError> {
        match self.child.as_mut() {
            Some(child) => child
                .try_wait()
                .map_err(|err| JobError::new(format!("try_wait failed: {err}"))),
            None => Ok(None),
        }
    }

    /// Enumerates all currently alive PIDs in the entire managed process tree.
    pub fn alive_pids(&self) -> Result<Vec<u32>, JobError> {
        self.job.alive_pids()
    }

    /// Returns `true` if at least one process in the Job Object is still alive.
    pub fn has_alive_processes(&self) -> bool {
        self.job
            .alive_pids()
            .map(|pids| !pids.is_empty())
            .unwrap_or(false)
    }

    /// Terminates every process in the Job Object, reaps the root `Child` handle, and verifies
    /// that `alive_pids()` drains to zero within `timeout`.
    pub fn terminate_and_wait(&mut self, timeout: Duration) -> Result<(), JobError> {
        let term_res = self.job.terminate_and_wait(1, timeout);
        if let Some(mut child) = self.child.take() {
            let _ = child.wait();
        }
        term_res
    }

    /// Waits up to `grace` for processes in the Job to exit naturally (e.g., after closing stdin),
    /// then falls back to `TerminateJobObject` + waiting until zero PIDs remain.
    pub fn shutdown_gracefully_or_terminate(
        &mut self,
        grace: Duration,
        terminate_timeout: Duration,
    ) -> Result<(), JobError> {
        if self.job.wait_until_empty(grace).is_ok() {
            if let Some(mut child) = self.child.take() {
                let _ = child.wait();
            }
            return Ok(());
        }
        self.terminate_and_wait(terminate_timeout)
    }
}

impl Drop for ManagedProcessTree {
    fn drop(&mut self) {
        // A failed enumeration or an exited leader must not leave descendants running.
        let _ = self.job.terminate_and_wait(1, Duration::from_secs(2));
        if let Some(mut child) = self.child.take() {
            let _ = child.try_wait();
        }
    }
}

#[cfg(windows)]
mod windows_impl {
    use std::ffi::c_void;
    use std::mem::{size_of, zeroed};
    use std::ptr::{null, null_mut};

    use super::JobError;

    const JOB_OBJECT_BASIC_PROCESS_ID_LIST_CLASS: u32 = 3;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
    const ERROR_MORE_DATA: u32 = 234;

    /// Exact ABI match for `JOBOBJECT_BASIC_LIMIT_INFORMATION` (`winnt.h`).
    #[repr(C)]
    #[derive(Clone, Copy)]
    pub(super) struct JobObjectBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    /// Exact ABI match for `IO_COUNTERS` (`winnt.h`).
    #[repr(C)]
    #[derive(Clone, Copy)]
    pub(super) struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    /// Exact ABI match for `JOBOBJECT_EXTENDED_LIMIT_INFORMATION` (`winnt.h`).
    #[repr(C)]
    #[derive(Clone, Copy)]
    pub(super) struct JobObjectExtendedLimitInformation {
        basic_limit_information: JobObjectBasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(lp_job_attributes: *const c_void, lp_name: *const u16) -> *mut c_void;
        fn SetInformationJobObject(
            h_job: *mut c_void,
            job_object_information_class: u32,
            lp_job_object_information: *const c_void,
            cb_job_object_information_length: u32,
        ) -> i32;
        fn AssignProcessToJobObject(h_job: *mut c_void, h_process: *mut c_void) -> i32;
        fn QueryInformationJobObject(
            h_job: *mut c_void,
            job_object_information_class: u32,
            lp_job_object_information: *mut c_void,
            cb_job_object_information_length: u32,
            lp_return_length: *mut u32,
        ) -> i32;
        fn TerminateJobObject(h_job: *mut c_void, u_exit_code: u32) -> i32;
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

    const SYNCHRONIZE: u32 = 0x0010_0000;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;

    pub(super) fn duplicate_process_wait_handle(
        source: *mut c_void,
    ) -> Result<*mut c_void, JobError> {
        let mut duplicated: *mut c_void = null_mut();
        let current = unsafe { GetCurrentProcess() };
        let ok = unsafe {
            DuplicateHandle(
                current,
                source,
                current,
                &mut duplicated,
                SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                0,
                0,
            )
        };
        if ok == 0 || duplicated.is_null() {
            let err = unsafe { GetLastError() };
            return Err(JobError::new(format!(
                "DuplicateHandle(root child process) failed with Win32 error {err}"
            )));
        }
        Ok(duplicated)
    }

    pub(super) struct WinJobHandle {
        handle: *mut c_void,
    }

    // SAFETY: Win32 Job Object kernel handles can be safely shared across threads for
    // `AssignProcessToJobObject`, `QueryInformationJobObject`, and `TerminateJobObject`;
    // `CloseHandle` only runs once when the owning `Arc<ProcessJob>` drops.
    unsafe impl Send for WinJobHandle {}
    unsafe impl Sync for WinJobHandle {}

    impl WinJobHandle {
        pub(super) fn create_kill_on_close() -> Result<Self, JobError> {
            let handle = unsafe { CreateJobObjectW(null(), null()) };
            if handle.is_null() {
                let err = unsafe { GetLastError() };
                return Err(JobError::new(format!(
                    "CreateJobObjectW failed with Win32 error {err}"
                )));
            }

            let job = Self { handle };
            let mut info: JobObjectExtendedLimitInformation = unsafe { zeroed() };
            info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = unsafe {
                SetInformationJobObject(
                    job.handle,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                    (&info as *const JobObjectExtendedLimitInformation).cast(),
                    size_of::<JobObjectExtendedLimitInformation>() as u32,
                )
            };
            if ok == 0 {
                let err = unsafe { GetLastError() };
                return Err(JobError::new(format!(
                    "SetInformationJobObject(KILL_ON_JOB_CLOSE) failed with Win32 error {err}"
                )));
            }
            Ok(job)
        }

        pub(super) fn assign_process(&self, process_handle: *mut c_void) -> Result<(), JobError> {
            let ok = unsafe { AssignProcessToJobObject(self.handle, process_handle) };
            if ok == 0 {
                let err = unsafe { GetLastError() };
                return Err(JobError::new(format!(
                    "AssignProcessToJobObject failed with Win32 error {err}"
                )));
            }
            Ok(())
        }

        pub(super) fn query_process_ids(&self) -> Result<Vec<u32>, JobError> {
            // Layout of JOBOBJECT_BASIC_PROCESS_ID_LIST:
            //   DWORD NumberOfAssignedProcesses (4 bytes)
            //   DWORD NumberOfProcessIdsInList  (4 bytes)
            //   ULONG_PTR ProcessIdList[capacity]
            // On 64-bit Windows, the two DWORDs occupy exactly one `usize` (8 bytes).
            // On 32-bit Windows, the two DWORDs occupy two `usize`s (8 bytes).
            let header_usizes = 8 / size_of::<usize>();
            let mut capacity: usize = 32;

            for _ in 0..8 {
                let mut buf = vec![0usize; header_usizes + capacity];
                let byte_len = (buf.len() * size_of::<usize>()) as u32;
                let mut return_len: u32 = 0;

                let ok = unsafe {
                    QueryInformationJobObject(
                        self.handle,
                        JOB_OBJECT_BASIC_PROCESS_ID_LIST_CLASS,
                        buf.as_mut_ptr().cast(),
                        byte_len,
                        &mut return_len,
                    )
                };

                let header_ptr = buf.as_ptr().cast::<u32>();
                let assigned = unsafe { *header_ptr } as usize;
                let in_list = unsafe { *header_ptr.add(1) } as usize;

                if ok != 0 {
                    let count = in_list.min(capacity);
                    let pids = buf[header_usizes..header_usizes + count]
                        .iter()
                        .map(|&raw| raw as u32)
                        .filter(|&pid| pid != 0)
                        .collect();
                    return Ok(pids);
                }

                let err = unsafe { GetLastError() };
                if err == ERROR_MORE_DATA {
                    capacity = assigned.max(capacity * 2).saturating_add(16);
                    continue;
                }
                return Err(JobError::new(format!(
                    "QueryInformationJobObject(JobObjectBasicProcessIdList) failed with Win32 error {err}"
                )));
            }

            Err(JobError::new(
                "QueryInformationJobObject(JobObjectBasicProcessIdList) exceeded retry limit",
            ))
        }

        pub(super) fn terminate(&self, exit_code: u32) -> Result<(), JobError> {
            let ok = unsafe { TerminateJobObject(self.handle, exit_code) };
            if ok == 0 {
                let err = unsafe { GetLastError() };
                return Err(JobError::new(format!(
                    "TerminateJobObject failed with Win32 error {err}"
                )));
            }
            Ok(())
        }
    }

    impl Drop for WinJobHandle {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                unsafe {
                    let _ = CloseHandle(self.handle);
                }
                self.handle = null_mut();
            }
        }
    }

    #[cfg(test)]
    pub(super) const fn struct_sizes() -> (usize, usize, usize) {
        (
            size_of::<JobObjectBasicLimitInformation>(),
            size_of::<IoCounters>(),
            size_of::<JobObjectExtendedLimitInformation>(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(windows)]
    use crate::process::memory::{ProcessTreeSampler, sample_process_memory};

    #[test]
    fn ps_group_members_include_descendants_and_exclude_zombies_and_other_groups() {
        let ps = "  40  40 Z+\n 41 40 S+\n 42 40 R\n 43 43 S\n 44 40\n bad 40 S\n";
        assert_eq!(parse_ps_group_pids(ps, 40), vec![41, 42]);
        assert!(parse_ps_group_pids(ps, 99).is_empty());
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn unix_terminates_managed_group_without_signalling_the_host() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 30 & wait"]);
        let mut tree = ManagedProcessTree::spawn(&mut cmd).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while tree.alive_pids().unwrap().len() < 2 {
            assert!(Instant::now() < deadline, "missing grandchild");
            std::thread::sleep(Duration::from_millis(10));
        }
        let pids = tree.alive_pids().unwrap();
        assert!(pids.contains(&tree.root_pid()));
        assert!(!pids.contains(&std::process::id()));
        #[cfg(target_os = "macos")]
        {
            let sample = crate::process::sample_process_memory(tree.root_pid()).unwrap();
            assert_eq!(sample.pid, tree.root_pid());
            assert!(sample.working_set_bytes > 0);
        }
        tree.terminate_and_wait(Duration::from_secs(3)).unwrap();
        assert!(
            pids.into_iter()
                .all(|pid| !crate::process::is_process_alive(pid))
        );
        assert!(crate::process::is_process_alive(std::process::id()));
    }

    #[cfg(all(windows, target_pointer_width = "64"))]
    #[test]
    fn win32_job_object_structs_match_x64_windows_sdk_sizes() {
        assert_eq!(windows_impl::struct_sizes(), (64, 48, 144));
    }

    #[cfg(windows)]
    #[test]
    fn managed_process_tree_tracks_root_and_grandchild_samples_memory_and_terminates_to_zero() {
        use std::process::Stdio;

        // `cmd /C ping -n 30 127.0.0.1 >nul` spawns both `cmd.exe` (root) and `PING.EXE` (grandchild)
        // inside the same Job Object, exercising multi-level descendant enumeration & teardown.
        let mut cmd = Command::new("cmd.exe");
        cmd.args(["/C", "ping -n 30 127.0.0.1 >nul"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        let mut tree = ManagedProcessTree::spawn(&mut cmd).expect("spawn process tree in Job");
        let root_pid = tree.root_pid();

        // Wait up to 3s for the grandchild `PING.EXE` to appear inside the Job Object.
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut pids = Vec::new();
        while Instant::now() < deadline {
            pids = tree.alive_pids().expect("query alive pids");
            if pids.len() >= 2 {
                break;
            }
            std::thread::sleep(Duration::from_millis(40));
        }

        assert!(
            pids.contains(&root_pid),
            "Job Object must contain root pid {root_pid}, got {pids:?}"
        );
        assert!(
            pids.len() >= 2,
            "Job Object must enumerate both root cmd.exe and grandchild ping.exe, got {pids:?}"
        );

        // Verify ProcessTreeSampler reads real private working sets across app + root + grandchild.
        let mut sampler = ProcessTreeSampler::new();
        let active_telemetry = sampler
            .sample(Some(root_pid), &pids)
            .expect("process tree telemetry sample succeeds");
        assert_eq!(active_telemetry.app_pid, std::process::id());
        assert!(active_telemetry.app_private_ws_bytes > 0);
        assert_eq!(active_telemetry.codex_pid, Some(root_pid));
        assert!(
            active_telemetry.codex_private_ws_bytes > 0,
            "root child private working set should be non-zero: {active_telemetry:?}"
        );
        assert!(
            active_telemetry.other_children_private_ws_bytes > 0,
            "grandchild private working set should be non-zero: {active_telemetry:?}"
        );
        assert_eq!(active_telemetry.alive_child_processes, pids.len());
        assert_eq!(
            active_telemetry.total_private_ws_bytes,
            active_telemetry.app_private_ws_bytes
                + active_telemetry.codex_private_ws_bytes
                + active_telemetry.other_children_private_ws_bytes
        );
        assert!(
            active_telemetry.peak_total_private_ws_bytes >= active_telemetry.total_private_ws_bytes
        );

        let recorded_grandchild = pids
            .iter()
            .copied()
            .find(|&pid| pid != root_pid)
            .expect("grandchild pid present");

        // Terminate the entire Job Object and verify zero surviving PIDs.
        tree.terminate_and_wait(Duration::from_secs(3))
            .expect("Job Object must terminate cleanly with zero survivors");
        assert!(tree.alive_pids().unwrap().is_empty());
        assert!(!tree.has_alive_processes());

        // Subsequent telemetry after exit drops active children to 0 while keeping historical peak.
        let after_telemetry = sampler
            .sample(None, &[])
            .expect("post-exit telemetry sample succeeds");
        assert_eq!(after_telemetry.alive_child_processes, 0);
        assert_eq!(after_telemetry.codex_private_ws_bytes, 0);
        assert_eq!(after_telemetry.other_children_private_ws_bytes, 0);
        assert!(
            after_telemetry.peak_total_private_ws_bytes
                >= active_telemetry.peak_total_private_ws_bytes
        );

        // Give Windows kernel a brief moment to close the exited grandchild table entry and ensure
        // sampling an exited/dead PID never panics.
        let _ = sample_process_memory(recorded_grandchild);
    }

    #[cfg(windows)]
    #[test]
    fn dropping_process_job_automatically_kills_assigned_children_via_kill_on_close() {
        use std::process::Stdio;

        let mut cmd = Command::new("cmd.exe");
        cmd.args(["/C", "ping -n 30 127.0.0.1 >nul"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        let job = ProcessJob::new().expect("create Job");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            cmd.creation_flags(0x0800_0000);
        }
        let mut child = cmd.spawn().expect("spawn child");
        job.assign_child(&child).expect("assign child to Job");

        // Drop the job handle directly without calling terminate(): KILL_ON_JOB_CLOSE must kill child.
        drop(job);

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut exited = false;
        while Instant::now() < deadline {
            if child.try_wait().expect("try_wait").is_some() {
                exited = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        if !exited {
            let _ = child.kill();
        }
        let _ = child.wait();
        assert!(
            exited,
            "child process must terminate immediately when KILL_ON_JOB_CLOSE Job handle is dropped"
        );
    }
}
