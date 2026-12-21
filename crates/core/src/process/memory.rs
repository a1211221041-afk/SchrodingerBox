//! Process-tree memory sampler using Linux procfs, macOS libproc, or Windows process counters.
//!
//! Reads genuine `PrivateWorkingSetSize` directly via Win32 `kernel32!K32GetProcessMemoryInfo`
//! with `PROCESS_MEMORY_COUNTERS_EX2` (verified against Windows SDK `10.0.26100.0/um/Psapi.h`),
//! both for the current `app.exe` process and for any external PID inside a managed Job Object
//! (opened with `PROCESS_QUERY_LIMITED_INFORMATION`). Falls back to `K32QueryWorkingSet`
//! non-shared resident page summation for the current process on older Windows builds.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Point-in-time memory sample for a single OS process (all values in raw bytes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessMemorySample {
    pub pid: u32,
    /// Private working set on Windows, anonymous RSS on Linux, physical footprint or RSS on macOS.
    pub private_working_set_bytes: u64,
    /// Total resident working set (`WorkingSetSize`, includes shared DLL pages).
    pub working_set_bytes: u64,
    /// Peak resident working set, approximated by current RSS on macOS.
    pub peak_working_set_bytes: u64,
    /// Private committed virtual memory, approximated by the private sample on macOS.
    pub private_commit_bytes: u64,
    /// Exact OS API path used to acquire this reading.
    pub sampled_via: String,
}

impl ProcessMemorySample {
    pub const fn private_working_set_kib(&self) -> u64 {
        self.private_working_set_bytes / 1024
    }

    pub fn private_working_set_mib(&self) -> f64 {
        (self.private_working_set_bytes as f64) / (1024.0 * 1024.0)
    }

    pub fn working_set_mib(&self) -> f64 {
        (self.working_set_bytes as f64) / (1024.0 * 1024.0)
    }

    pub fn peak_working_set_mib(&self) -> f64 {
        (self.peak_working_set_bytes as f64) / (1024.0 * 1024.0)
    }

    pub fn private_commit_mib(&self) -> f64 {
        (self.private_commit_bytes as f64) / (1024.0 * 1024.0)
    }

    /// Formats this sample as a compact JSON object without requiring external serialization crates.
    pub fn to_json_object(&self) -> String {
        format!(
            concat!(
                "{{\n",
                "  \"pid\": {},\n",
                "  \"private_working_set_bytes\": {},\n",
                "  \"private_working_set_kib\": {},\n",
                "  \"private_working_set_mib\": {:.2},\n",
                "  \"working_set_bytes\": {},\n",
                "  \"working_set_mib\": {:.2},\n",
                "  \"peak_working_set_bytes\": {},\n",
                "  \"peak_working_set_mib\": {:.2},\n",
                "  \"private_commit_bytes\": {},\n",
                "  \"private_commit_mib\": {:.2},\n",
                "  \"sampled_via\": \"{}\"\n",
                "}}"
            ),
            self.pid,
            self.private_working_set_bytes,
            self.private_working_set_kib(),
            self.private_working_set_mib(),
            self.working_set_bytes,
            self.working_set_mib(),
            self.peak_working_set_bytes,
            self.peak_working_set_mib(),
            self.private_commit_bytes,
            self.private_commit_mib(),
            self.sampled_via,
        )
    }
}

/// Aggregated private working set telemetry across `app.exe`, the active Codex root process,
/// and all other child/grandchild processes inside the Windows Job Object (e.g. local MCP servers).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessTreeTelemetry {
    pub app_pid: u32,
    pub app_private_ws_bytes: u64,
    pub codex_pid: Option<u32>,
    pub codex_private_ws_bytes: u64,
    pub other_children_private_ws_bytes: u64,
    pub total_private_ws_bytes: u64,
    pub peak_total_private_ws_bytes: u64,
    pub alive_child_processes: usize,
    pub alive_child_pids: Vec<u32>,
    /// Number of Job PIDs that exited mid-sample or denied query access (safely skipped).
    pub skipped_pids: usize,
}

impl ProcessTreeTelemetry {
    pub const fn app_private_ws_kib(&self) -> u64 {
        self.app_private_ws_bytes / 1024
    }

    pub const fn codex_private_ws_kib(&self) -> u64 {
        self.codex_private_ws_bytes / 1024
    }

    pub const fn other_children_private_ws_kib(&self) -> u64 {
        self.other_children_private_ws_bytes / 1024
    }

    pub const fn harness_total_private_ws_kib(&self) -> u64 {
        self.codex_private_ws_bytes
            .saturating_add(self.other_children_private_ws_bytes)
            / 1024
    }

    pub const fn total_private_ws_kib(&self) -> u64 {
        self.total_private_ws_bytes / 1024
    }

    pub const fn peak_total_private_ws_kib(&self) -> u64 {
        self.peak_total_private_ws_bytes / 1024
    }
}

/// Stateful sampler tracking the monotonic historical peak across the full managed process tree.
#[derive(Debug, Default, Clone)]
pub struct ProcessTreeSampler {
    peak_total_private_ws_bytes: u64,
}

impl ProcessTreeSampler {
    pub const fn new() -> Self {
        Self {
            peak_total_private_ws_bytes: 0,
        }
    }

    pub const fn peak_total_private_ws_bytes(&self) -> u64 {
        self.peak_total_private_ws_bytes
    }

    /// Samples `app.exe` and every PID in `job_pids`, attributing `codex_root_pid` separately from
    /// other descendants (e.g. MCP servers / tool children). Any PID that exits concurrently or
    /// refuses `OpenProcess` is safely counted in `skipped_pids` without panicking.
    pub fn sample(
        &mut self,
        codex_root_pid: Option<u32>,
        job_pids: &[u32],
    ) -> Result<ProcessTreeTelemetry, MemorySampleError> {
        let app_sample = sample_current_process_memory()?;
        let app_pid = app_sample.pid;
        let app_private_ws_bytes = app_sample.private_working_set_bytes;

        let mut codex_private_ws_bytes = 0u64;
        let mut other_children_private_ws_bytes = 0u64;
        let mut skipped_pids = 0usize;
        let mut seen = Vec::with_capacity(job_pids.len());

        for &pid in job_pids {
            if pid == 0 || pid == app_pid || seen.contains(&pid) {
                continue;
            }
            seen.push(pid);
            match sample_process_memory(pid) {
                Ok(sample) => {
                    if Some(pid) == codex_root_pid {
                        codex_private_ws_bytes =
                            codex_private_ws_bytes.saturating_add(sample.private_working_set_bytes);
                    } else {
                        other_children_private_ws_bytes = other_children_private_ws_bytes
                            .saturating_add(sample.private_working_set_bytes);
                    }
                }
                Err(_) => {
                    skipped_pids = skipped_pids.saturating_add(1);
                }
            }
        }

        let total_private_ws_bytes = app_private_ws_bytes
            .saturating_add(codex_private_ws_bytes)
            .saturating_add(other_children_private_ws_bytes);
        self.peak_total_private_ws_bytes =
            self.peak_total_private_ws_bytes.max(total_private_ws_bytes);

        let reported_codex_pid = codex_root_pid.filter(|pid| seen.contains(pid));

        Ok(ProcessTreeTelemetry {
            app_pid,
            app_private_ws_bytes,
            codex_pid: reported_codex_pid,
            codex_private_ws_bytes,
            other_children_private_ws_bytes,
            total_private_ws_bytes,
            peak_total_private_ws_bytes: self.peak_total_private_ws_bytes,
            alive_child_processes: seen.len(),
            alive_child_pids: seen,
            skipped_pids,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemorySampleError {
    pub message: String,
}

impl fmt::Display for MemorySampleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for MemorySampleError {}

/// Samples current process memory using the platform's native counters.
pub fn sample_current_process_memory() -> Result<ProcessMemorySample, MemorySampleError> {
    #[cfg(windows)]
    {
        windows_impl::sample_current_process_memory_win32()
    }
    #[cfg(target_os = "linux")]
    {
        linux_memory(std::process::id())
    }
    #[cfg(target_os = "macos")]
    {
        macos_memory(std::process::id())
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        Err(MemorySampleError {
            message: "private working set sampling is unsupported on this platform".into(),
        })
    }
}

/// Samples resident memory for another process using the same platform counters.
pub fn sample_process_memory(pid: u32) -> Result<ProcessMemorySample, MemorySampleError> {
    if pid == std::process::id() {
        return sample_current_process_memory();
    }
    #[cfg(windows)]
    {
        windows_impl::sample_external_process_memory_win32(pid)
    }
    #[cfg(target_os = "linux")]
    {
        linux_memory(pid)
    }
    #[cfg(target_os = "macos")]
    {
        macos_memory(pid)
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        Err(MemorySampleError {
            message: "external process memory sampling is unsupported on this platform".into(),
        })
    }
}

#[cfg(any(target_os = "macos", test))]
fn parse_ps_rss_bytes(stdout: &[u8]) -> Option<u64> {
    std::str::from_utf8(stdout)
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()?
        .checked_mul(1024)
}

#[cfg(target_os = "macos")]
fn macos_memory(pid: u32) -> Result<ProcessMemorySample, MemorySampleError> {
    let native_pid = libc::c_int::try_from(pid)
        .ok()
        .filter(|&p| p > 0)
        .ok_or_else(|| MemorySampleError {
            message: format!("invalid process id {pid}"),
        })?;
    // SAFETY: V2 contains only integer fields. Despite the void** signature, libproc
    // writes the selected structure directly into the supplied buffer.
    let mut info: libc::rusage_info_v2 = unsafe { std::mem::zeroed() };
    let status = unsafe {
        libc::proc_pid_rusage(
            native_pid,
            libc::RUSAGE_INFO_V2,
            (&raw mut info).cast::<libc::rusage_info_t>(),
        )
    };
    let (private, rss, source) = if status == 0 {
        (
            info.ri_phys_footprint,
            info.ri_resident_size,
            "macos proc_pid_rusage (phys_footprint)",
        )
    } else {
        let rss = std::process::Command::new("ps")
            .args(["-o", "rss=", "-p"])
            .arg(pid.to_string())
            .output()
            .ok()
            .filter(|out| out.status.success())
            .and_then(|out| parse_ps_rss_bytes(&out.stdout))
            .ok_or_else(|| MemorySampleError {
                message: format!("proc_pid_rusage and ps failed for pid {pid}"),
            })?;
        (rss, rss, "macos ps rss")
    };
    // V2 lacks peak RSS and private commit. Use the current readings as estimates.
    Ok(ProcessMemorySample {
        pid,
        private_working_set_bytes: private,
        working_set_bytes: rss,
        peak_working_set_bytes: rss,
        private_commit_bytes: private,
        sampled_via: source.into(),
    })
}

#[cfg(target_os = "linux")]
fn linux_memory(pid: u32) -> Result<ProcessMemorySample, MemorySampleError> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).map_err(|err| {
        MemorySampleError {
            message: format!("read process {pid}: {err}"),
        }
    })?;
    let bytes = |key: &str| {
        status
            .lines()
            .find_map(|line| {
                line.strip_prefix(key)?
                    .split_whitespace()
                    .next()?
                    .parse::<u64>()
                    .ok()
            })
            .unwrap_or(0)
            * 1024
    };
    // Anonymous resident pages approximate the private working set without walking smaps.
    let rss = bytes("VmRSS:");
    Ok(ProcessMemorySample {
        pid,
        private_working_set_bytes: bytes("RssAnon:").min(rss),
        working_set_bytes: rss,
        peak_working_set_bytes: bytes("VmHWM:").max(rss),
        private_commit_bytes: bytes("VmData:") + bytes("VmStk:"),
        sampled_via: "/proc/pid/status (RssAnon)".into(),
    })
}

#[cfg(windows)]
mod windows_impl {
    use std::ffi::c_void;
    use std::mem::{size_of, zeroed};

    use super::{MemorySampleError, ProcessMemorySample};

    const ERROR_BAD_LENGTH: u32 = 24;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    /// Bit 8 (`Shared : 1`) inside `PSAPI_WORKING_SET_BLOCK`.
    const PSAPI_WS_BLOCK_SHARED_BIT: usize = 1usize << 8;

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub(super) struct ProcessMemoryCountersEx {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
        private_usage: usize,
    }

    /// Exact ABI match for `PROCESS_MEMORY_COUNTERS_EX2` in Windows SDK `Psapi.h`.
    #[repr(C)]
    #[derive(Clone, Copy)]
    pub(super) struct ProcessMemoryCountersEx2 {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
        private_usage: usize,
        private_working_set_size: usize,
        shared_commit_usage: u64,
    }

    #[repr(C)]
    struct SystemInfo {
        oem_id_or_arch: u32,
        page_size: u32,
        min_app_addr: *mut c_void,
        max_app_addr: *mut c_void,
        active_processor_mask: usize,
        number_of_processors: u32,
        processor_type: u32,
        allocation_granularity: u32,
        processor_level: u16,
        processor_revision: u16,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn GetCurrentProcessId() -> u32;
        fn OpenProcess(
            dw_desired_access: u32,
            b_inherit_handle: i32,
            dw_process_id: u32,
        ) -> *mut c_void;
        fn CloseHandle(h_object: *mut c_void) -> i32;
        fn GetLastError() -> u32;
        fn GetSystemInfo(lp_system_info: *mut SystemInfo);
        fn K32GetProcessMemoryInfo(
            process: *mut c_void,
            ppsmem_counters: *mut c_void,
            cb: u32,
        ) -> i32;
        fn K32QueryWorkingSet(process: *mut c_void, pv: *mut c_void, cb: u32) -> i32;
    }

    struct OwnedHandle(*mut c_void);

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    pub(super) fn sample_current_process_memory_win32()
    -> Result<ProcessMemorySample, MemorySampleError> {
        // SAFETY: `GetCurrentProcess` and `GetCurrentProcessId` are thread-safe kernel32 calls.
        let handle = unsafe { GetCurrentProcess() };
        let pid = unsafe { GetCurrentProcessId() };
        sample_handle_memory_win32(handle, pid, true)
    }

    pub(super) fn sample_external_process_memory_win32(
        pid: u32,
    ) -> Result<ProcessMemorySample, MemorySampleError> {
        if pid == 0 {
            return Err(MemorySampleError {
                message: "cannot sample PID 0".to_string(),
            });
        }
        let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if raw.is_null() {
            let err = unsafe { GetLastError() };
            return Err(MemorySampleError {
                message: format!(
                    "OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, pid={pid}) failed with Win32 error {err}"
                ),
            });
        }
        let guard = OwnedHandle(raw);
        sample_handle_memory_win32(guard.0, pid, false)
    }

    fn sample_handle_memory_win32(
        handle: *mut c_void,
        pid: u32,
        allow_query_working_set_fallback: bool,
    ) -> Result<ProcessMemorySample, MemorySampleError> {
        // Fast path: Windows 10/11 `PROCESS_MEMORY_COUNTERS_EX2` reports `PrivateWorkingSetSize`
        // directly in a single kernel call (works with PROCESS_QUERY_LIMITED_INFORMATION).
        let mut ex2: ProcessMemoryCountersEx2 = unsafe { zeroed() };
        ex2.cb = size_of::<ProcessMemoryCountersEx2>() as u32;
        let ok = unsafe {
            K32GetProcessMemoryInfo(handle, (&mut ex2 as *mut ProcessMemoryCountersEx2).cast(), ex2.cb)
        };
        if ok != 0 {
            return Ok(ProcessMemorySample {
                pid,
                private_working_set_bytes: ex2.private_working_set_size as u64,
                working_set_bytes: ex2.working_set_size as u64,
                peak_working_set_bytes: ex2.peak_working_set_size as u64,
                private_commit_bytes: ex2.private_usage as u64,
                sampled_via: "K32GetProcessMemoryInfo(PROCESS_MEMORY_COUNTERS_EX2)".to_string(),
            });
        }

        // Fallback path for older Windows 10 builds lacking `PROCESS_MEMORY_COUNTERS_EX2`.
        let mut ex: ProcessMemoryCountersEx = unsafe { zeroed() };
        ex.cb = size_of::<ProcessMemoryCountersEx>() as u32;
        let ex_ok = unsafe {
            K32GetProcessMemoryInfo(handle, (&mut ex as *mut ProcessMemoryCountersEx).cast(), ex.cb)
        };
        if ex_ok == 0 {
            let err = unsafe { GetLastError() };
            return Err(MemorySampleError {
                message: format!(
                    "K32GetProcessMemoryInfo(pid={pid}) failed with Win32 error {err}"
                ),
            });
        }

        if allow_query_working_set_fallback {
            let private_ws_bytes = query_private_working_set_via_pages(handle)?;
            return Ok(ProcessMemorySample {
                pid,
                private_working_set_bytes: private_ws_bytes,
                working_set_bytes: ex.working_set_size as u64,
                peak_working_set_bytes: ex.peak_working_set_size as u64,
                private_commit_bytes: ex.private_usage as u64,
                sampled_via: "K32QueryWorkingSet".to_string(),
            });
        }

        Ok(ProcessMemorySample {
            pid,
            private_working_set_bytes: ex.working_set_size.min(ex.private_usage) as u64,
            working_set_bytes: ex.working_set_size as u64,
            peak_working_set_bytes: ex.peak_working_set_size as u64,
            private_commit_bytes: ex.private_usage as u64,
            sampled_via: "K32GetProcessMemoryInfo(PROCESS_MEMORY_COUNTERS_EX)".to_string(),
        })
    }

    fn query_private_working_set_via_pages(handle: *mut c_void) -> Result<u64, MemorySampleError> {
        let mut sys_info: SystemInfo = unsafe { zeroed() };
        unsafe { GetSystemInfo(&mut sys_info) };
        let page_size = (sys_info.page_size.max(4096)) as u64;

        // First slot stores `NumberOfEntries: usize`; following slots are `PSAPI_WORKING_SET_BLOCK`.
        let mut entries_capacity: usize = 8192;
        for _ in 0..8 {
            let mut buf = vec![0usize; 1 + entries_capacity];
            let byte_len = (buf.len() * size_of::<usize>()) as u32;
            let ok = unsafe { K32QueryWorkingSet(handle, buf.as_mut_ptr().cast(), byte_len) };
            if ok != 0 {
                let count = buf[0].min(entries_capacity);
                let private_pages = buf[1..=count]
                    .iter()
                    .filter(|&&flags| (flags & PSAPI_WS_BLOCK_SHARED_BIT) == 0)
                    .count() as u64;
                return Ok(private_pages.saturating_mul(page_size));
            }
            let err = unsafe { GetLastError() };
            if err == ERROR_BAD_LENGTH {
                let needed = buf[0];
                entries_capacity = needed.saturating_add(needed / 4).max(entries_capacity * 2);
                continue;
            }
            return Err(MemorySampleError {
                message: format!("K32QueryWorkingSet failed with Win32 error {err}"),
            });
        }

        Err(MemorySampleError {
            message: "K32QueryWorkingSet exceeded retry limit due to rapidly growing working set"
                .to_string(),
        })
    }

    #[cfg(test)]
    pub(super) const fn ex2_struct_size() -> usize {
        size_of::<ProcessMemoryCountersEx2>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ps_rss_converts_kib_to_bytes_and_rejects_invalid_output() {
        assert_eq!(parse_ps_rss_bytes(b"  1234\n"), Some(1234 * 1024));
        assert_eq!(parse_ps_rss_bytes(b""), None);
        assert_eq!(parse_ps_rss_bytes(b"not a number"), None);
        assert_eq!(parse_ps_rss_bytes(b"18446744073709551615"), None);
    }

    #[cfg(all(windows, target_pointer_width = "64"))]
    #[test]
    fn process_memory_counters_ex2_matches_x64_windows_sdk_size() {
        assert_eq!(windows_impl::ex2_struct_size(), 96);
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn current_process_private_working_set_sampling_returns_nonzero_real_bytes() {
        let sample = sample_current_process_memory()
            .expect("native memory sampler must succeed for current process");
        assert_eq!(sample.pid, std::process::id());
        assert!(
            sample.private_working_set_bytes > 0,
            "private working set must be non-zero, got {:?}",
            sample
        );
        // macOS physical footprint can include compressed pages outside the RSS.
        #[cfg(target_os = "macos")]
        assert!(sample.working_set_bytes > 0);
        #[cfg(not(target_os = "macos"))]
        assert!(
            sample.working_set_bytes >= sample.private_working_set_bytes,
            "total working set ({}) must be >= private working set ({})",
            sample.working_set_bytes,
            sample.private_working_set_bytes
        );
        assert!(sample.peak_working_set_bytes >= sample.working_set_bytes);
        assert!(sample.private_working_set_kib() > 0);
        assert!(sample.private_working_set_mib() > 0.0);

        let json = sample.to_json_object();
        assert!(json.contains("\"private_working_set_mib\""));
        assert!(json.contains(&sample.sampled_via));
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn process_tree_sampler_safely_skips_inaccessible_or_dead_pids_without_panicking() {
        let mut sampler = ProcessTreeSampler::new();
        // PID 4 (System) or huge bogus PID cannot be opened with limited query info or does not exist.
        let telemetry = sampler
            .sample(Some(u32::MAX - 3), &[u32::MAX - 3, u32::MAX - 7])
            .expect("sampler must gracefully skip dead/inaccessible PIDs");
        assert!(telemetry.app_private_ws_bytes > 0);
        assert_eq!(telemetry.skipped_pids, 2);
        assert_eq!(telemetry.codex_private_ws_bytes, 0);
        assert_eq!(telemetry.other_children_private_ws_bytes, 0);
        assert_eq!(
            telemetry.total_private_ws_bytes,
            telemetry.app_private_ws_bytes
        );
    }
}
