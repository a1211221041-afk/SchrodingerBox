//! Zero-subprocess Windows native Private Working Set sampler (M0-12).
//!
//! Reads the current process's genuine `PrivateWorkingSetSize` directly via Win32
//! `kernel32!K32GetProcessMemoryInfo` with `PROCESS_MEMORY_COUNTERS_EX2` (verified
//! against Windows SDK `10.0.26100.0/um/Psapi.h`), falling back to `K32QueryWorkingSet`
//! non-shared resident page summation on older Windows builds where `EX2` is unavailable.

use std::fmt;

/// Point-in-time memory sample for a single OS process (all values in raw bytes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessMemorySample {
    pub pid: u32,
    /// Genuine OS private working set (`PrivateWorkingSetSize`, matches Task Manager / PerfMon).
    pub private_working_set_bytes: u64,
    /// Total resident working set (`WorkingSetSize`, includes shared DLL pages).
    pub working_set_bytes: u64,
    /// Peak resident working set (`PeakWorkingSetSize`).
    pub peak_working_set_bytes: u64,
    /// Private committed virtual memory (`PrivateUsage`).
    pub private_commit_bytes: u64,
    /// Exact OS API path used to acquire this reading.
    pub sampled_via: &'static str,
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

/// Samples the current process's genuine Private Working Set using native Windows APIs
/// with zero external subprocess overhead.
pub fn sample_current_process_memory() -> Result<ProcessMemorySample, MemorySampleError> {
    #[cfg(windows)]
    {
        windows_impl::sample_current_process_memory_win32()
    }
    #[cfg(not(windows))]
    {
        Err(MemorySampleError {
            message: "private working set sampling is only implemented for Windows".to_string(),
        })
    }
}

#[cfg(windows)]
mod windows_impl {
    use std::ffi::c_void;
    use std::mem::{size_of, zeroed};

    use super::{MemorySampleError, ProcessMemorySample};

    const ERROR_BAD_LENGTH: u32 = 24;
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
        fn GetLastError() -> u32;
        fn GetSystemInfo(lp_system_info: *mut SystemInfo);
        fn K32GetProcessMemoryInfo(
            process: *mut c_void,
            ppsmem_counters: *mut c_void,
            cb: u32,
        ) -> i32;
        fn K32QueryWorkingSet(process: *mut c_void, pv: *mut c_void, cb: u32) -> i32;
    }

    pub(super) fn sample_current_process_memory_win32()
    -> Result<ProcessMemorySample, MemorySampleError> {
        // SAFETY: `GetCurrentProcess` and `GetCurrentProcessId` are thread-safe kernel32 calls.
        let handle = unsafe { GetCurrentProcess() };
        let pid = unsafe { GetCurrentProcessId() };

        // Fast path: Windows 10/11 `PROCESS_MEMORY_COUNTERS_EX2` reports `PrivateWorkingSetSize`
        // directly in a single kernel call with zero heap allocations.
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
                sampled_via: "K32GetProcessMemoryInfo(PROCESS_MEMORY_COUNTERS_EX2)",
            });
        }

        // Fallback path for older Windows 10 builds lacking `PROCESS_MEMORY_COUNTERS_EX2`:
        // query `PROCESS_MEMORY_COUNTERS_EX` plus private page count via `K32QueryWorkingSet`.
        let mut ex: ProcessMemoryCountersEx = unsafe { zeroed() };
        ex.cb = size_of::<ProcessMemoryCountersEx>() as u32;
        let ex_ok = unsafe {
            K32GetProcessMemoryInfo(handle, (&mut ex as *mut ProcessMemoryCountersEx).cast(), ex.cb)
        };
        if ex_ok == 0 {
            let err = unsafe { GetLastError() };
            return Err(MemorySampleError {
                message: format!("K32GetProcessMemoryInfo failed with Win32 error {err}"),
            });
        }

        let private_ws_bytes = query_private_working_set_via_pages(handle)?;
        Ok(ProcessMemorySample {
            pid,
            private_working_set_bytes: private_ws_bytes,
            working_set_bytes: ex.working_set_size as u64,
            peak_working_set_bytes: ex.peak_working_set_size as u64,
            private_commit_bytes: ex.private_usage as u64,
            sampled_via: "K32QueryWorkingSet",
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

    #[cfg(all(windows, target_pointer_width = "64"))]
    #[test]
    fn process_memory_counters_ex2_matches_x64_windows_sdk_size() {
        assert_eq!(windows_impl::ex2_struct_size(), 96);
    }

    #[cfg(windows)]
    #[test]
    fn current_process_private_working_set_sampling_returns_nonzero_real_bytes() {
        let sample = sample_current_process_memory()
            .expect("Windows native memory sampler must succeed for current process");
        assert_eq!(sample.pid, std::process::id());
        assert!(
            sample.private_working_set_bytes > 0,
            "private working set must be non-zero, got {:?}",
            sample
        );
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
        assert!(json.contains(sample.sampled_via));
    }
}
