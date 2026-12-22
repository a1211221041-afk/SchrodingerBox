//! Process-tree memory sampler using Linux procfs, macOS libproc, or Windows process counters.
//!
//! Reads genuine `PrivateWorkingSetSize` directly via Win32 `kernel32!K32GetProcessMemoryInfo`
//! with `PROCESS_MEMORY_COUNTERS_EX2` (verified against Windows SDK `10.0.26100.0/um/Psapi.h`),
//! both for the current `app.exe` process and for any external PID inside a managed Job Object
//! (opened with `PROCESS_QUERY_LIMITED_INFORMATION`). Falls back to `K32QueryWorkingSet`
//! non-shared resident page summation for the current process on older Windows builds.

use std::collections::HashSet;
use std::fmt;

use serde::{Deserialize, Serialize};

const EXCLUDED_EXTERNAL_TOOL_STEMS: &[&str] = &[
    "cargo",
    "rustc",
    "rustdoc",
    "link",
    "lld",
    "lld-link",
    "cl",
    "msbuild",
    "cmake",
    "ninja",
    "make",
    "gcc",
    "g++",
    "clang",
    "clang++",
    "cc1",
    "go",
    "javac",
    "java",
    "gradle",
    "mvn",
    "dotnet",
    "python",
    "python3",
    "pip",
    "uv",
    "npm",
    "pnpm",
    "yarn",
    "bun",
    "tsc",
    "esbuild",
    "vite",
    "webpack",
    "git",
    "gh",
    "pwsh",
    "powershell",
    "cmd",
    "bash",
    "sh",
    "curl",
    "tar",
    "7z",
    "conhost",
    "openconsole",
];

/// Normalizes a process executable path or filename into a lowercase stem without `.exe`.
pub fn normalize_process_exe_stem(exe_name: &str) -> String {
    let trimmed = exe_name.trim();
    let base = trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed);
    let lower = base.to_ascii_lowercase();
    lower.strip_suffix(".exe").unwrap_or(&lower).to_string()
}

/// Returns `true` when `exe_name` identifies a common external build, compiler, script, or shell
/// tool spawned during agent command execution that must be excluded from runtime memory telemetry.
pub fn is_excluded_external_tool_process(exe_name: &str) -> bool {
    let stem = normalize_process_exe_stem(exe_name);
    if stem.is_empty() {
        return false;
    }
    EXCLUDED_EXTERNAL_TOOL_STEMS.contains(&stem.as_str())
}

/// Mutually-exclusive process ownership bucket for runtime monitor telemetry (`WO-107`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessBucket {
    Codex,
    Pi,
    Agy,
    McpOther,
}

/// Managed Job Object PID group attributed to a single Harness engine instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineJobGroup {
    pub engine: ProcessBucket,
    pub root_pid: Option<u32>,
    pub job_pids: Vec<u32>,
}

/// Strictly mutually-exclusive private working set breakdown across Workbench main process,
/// each managed Harness engine (`codex`, `pi`, `agy`), and remaining managed `child / MCP`
/// processes, with external build/shell tools filtered out (`WO-107`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineMemoryBreakdown {
    pub app_pid: u32,
    pub app_private_ws_bytes: u64,
    pub app_peak_private_ws_bytes: u64,
    pub codex_private_ws_bytes: u64,
    pub pi_private_ws_bytes: u64,
    pub agy_private_ws_bytes: u64,
    pub mcp_other_private_ws_bytes: u64,
    pub codex_pids: Vec<u32>,
    pub pi_pids: Vec<u32>,
    pub agy_pids: Vec<u32>,
    pub mcp_other_pids: Vec<u32>,
    pub filtered_external_tool_pids: usize,
    pub skipped_pids: usize,
}

impl EngineMemoryBreakdown {
    pub const fn app_private_ws_kib(&self) -> u64 {
        self.app_private_ws_bytes / 1024
    }

    pub const fn app_peak_private_ws_kib(&self) -> u64 {
        self.app_peak_private_ws_bytes / 1024
    }

    pub const fn codex_private_ws_kib(&self) -> u64 {
        self.codex_private_ws_bytes / 1024
    }

    pub const fn pi_private_ws_kib(&self) -> u64 {
        self.pi_private_ws_bytes / 1024
    }

    pub const fn agy_private_ws_kib(&self) -> u64 {
        self.agy_private_ws_bytes / 1024
    }

    pub const fn mcp_other_private_ws_kib(&self) -> u64 {
        self.mcp_other_private_ws_bytes / 1024
    }

    pub fn pids_for(&self, bucket: ProcessBucket) -> &[u32] {
        match bucket {
            ProcessBucket::Codex => &self.codex_pids,
            ProcessBucket::Pi => &self.pi_pids,
            ProcessBucket::Agy => &self.agy_pids,
            ProcessBucket::McpOther => &self.mcp_other_pids,
        }
    }

    pub const fn private_ws_kib_for(&self, bucket: ProcessBucket) -> u64 {
        match bucket {
            ProcessBucket::Codex => self.codex_private_ws_kib(),
            ProcessBucket::Pi => self.pi_private_ws_kib(),
            ProcessBucket::Agy => self.agy_private_ws_kib(),
            ProcessBucket::McpOther => self.mcp_other_private_ws_kib(),
        }
    }

    pub fn total_alive_managed_children(&self) -> usize {
        self.codex_pids.len()
            + self.pi_pids.len()
            + self.agy_pids.len()
            + self.mcp_other_pids.len()
    }

    pub fn all_managed_child_pids(&self) -> Vec<u32> {
        let mut all = Vec::with_capacity(self.total_alive_managed_children());
        all.extend_from_slice(&self.codex_pids);
        all.extend_from_slice(&self.pi_pids);
        all.extend_from_slice(&self.agy_pids);
        all.extend_from_slice(&self.mcp_other_pids);
        all
    }

    pub const fn total_managed_private_ws_bytes(&self) -> u64 {
        self.app_private_ws_bytes
            .saturating_add(self.codex_private_ws_bytes)
            .saturating_add(self.pi_private_ws_bytes)
            .saturating_add(self.agy_private_ws_bytes)
            .saturating_add(self.mcp_other_private_ws_bytes)
    }
}

fn stem_matches_promoted_engine(engine: ProcessBucket, exe_name: Option<&str>) -> bool {
    let Some(name) = exe_name else {
        return false;
    };
    let stem = normalize_process_exe_stem(name);
    if stem.is_empty() || stem.contains("mcp") {
        return false;
    }
    match engine {
        ProcessBucket::Codex => stem == "codex",
        ProcessBucket::Pi => stem == "pi" || stem == "node",
        ProcessBucket::Agy => stem == "agy" || stem == "antigravity" || stem == "node",
        ProcessBucket::McpOther => false,
    }
}

/// Pure, strictly mutually-exclusive process-tree memory aggregator (`WO-107`).
///
/// Each live PID is visited at most once and attributed to at most one bucket (`Codex`, `Pi`,
/// `Agy`, or `McpOther`). External build/compiler/script/shell tools are excluded before memory
/// summation so `cargo`/`rustc`/etc. never pollute runtime monitor readings or peaks.
pub fn aggregate_engine_memory_breakdown<FName, FMem>(
    app_pid: u32,
    app_private_ws_bytes: u64,
    prev_app_peak_bytes: u64,
    groups: &[EngineJobGroup],
    mut resolve_exe_name: FName,
    mut sample_private_ws: FMem,
) -> EngineMemoryBreakdown
where
    FName: FnMut(u32) -> Option<String>,
    FMem: FnMut(u32) -> Option<u64>,
{
    let mut breakdown = EngineMemoryBreakdown {
        app_pid,
        app_private_ws_bytes,
        app_peak_private_ws_bytes: prev_app_peak_bytes.max(app_private_ws_bytes),
        ..EngineMemoryBreakdown::default()
    };

    let mut seen_pids = HashSet::new();
    seen_pids.insert(0);
    seen_pids.insert(app_pid);

    for group in groups {
        let mut local_seen = HashSet::new();
        let mut candidates: Vec<(u32, Option<String>, bool)> = Vec::new();
        for &pid in &group.job_pids {
            if seen_pids.contains(&pid) || !local_seen.insert(pid) {
                continue;
            }
            let exe_name = resolve_exe_name(pid);
            let excluded = exe_name
                .as_deref()
                .is_some_and(is_excluded_external_tool_process);
            candidates.push((pid, exe_name, excluded));
        }

        let effective_root_pid = if group.engine == ProcessBucket::McpOther {
            None
        } else {
            match group
                .root_pid
                .and_then(|root| candidates.iter().find(|(pid, _, _)| *pid == root))
            {
                Some((root_pid, _, false)) => Some(*root_pid),
                Some((_, _, true)) => {
                    // Windows `.cmd` shims (`pi.cmd` / `agy.cmd`) launch via `cmd.exe` -> `node.exe`.
                    // Promote the actual non-excluded engine runtime child to the engine bucket
                    // while excluding the `cmd.exe` shim itself.
                    candidates
                        .iter()
                        .find(|(_, exe, excluded)| {
                            !*excluded && stem_matches_promoted_engine(group.engine, exe.as_deref())
                        })
                        .or_else(|| {
                            candidates.iter().find(|(_, exe, excluded)| {
                                !*excluded
                                    && !exe
                                        .as_deref()
                                        .map(normalize_process_exe_stem)
                                        .is_some_and(|stem| stem.contains("mcp"))
                            })
                        })
                        .map(|(pid, _, _)| *pid)
                }
                None => {
                    // Root launcher already exited (e.g. batch shim exited after spawning `node`);
                    // only promote a candidate whose executable clearly identifies the engine.
                    candidates
                        .iter()
                        .find(|(_, exe, excluded)| {
                            !*excluded && stem_matches_promoted_engine(group.engine, exe.as_deref())
                        })
                        .map(|(pid, _, _)| *pid)
                }
            }
        };

        for (pid, _exe_name, excluded) in candidates {
            if !seen_pids.insert(pid) {
                continue;
            }
            if excluded {
                breakdown.filtered_external_tool_pids =
                    breakdown.filtered_external_tool_pids.saturating_add(1);
                continue;
            }
            let Some(private_ws_bytes) = sample_private_ws(pid) else {
                breakdown.skipped_pids = breakdown.skipped_pids.saturating_add(1);
                continue;
            };
            let bucket = if Some(pid) == effective_root_pid {
                group.engine
            } else {
                ProcessBucket::McpOther
            };
            match bucket {
                ProcessBucket::Codex => {
                    breakdown.codex_private_ws_bytes = breakdown
                        .codex_private_ws_bytes
                        .saturating_add(private_ws_bytes);
                    breakdown.codex_pids.push(pid);
                }
                ProcessBucket::Pi => {
                    breakdown.pi_private_ws_bytes = breakdown
                        .pi_private_ws_bytes
                        .saturating_add(private_ws_bytes);
                    breakdown.pi_pids.push(pid);
                }
                ProcessBucket::Agy => {
                    breakdown.agy_private_ws_bytes = breakdown
                        .agy_private_ws_bytes
                        .saturating_add(private_ws_bytes);
                    breakdown.agy_pids.push(pid);
                }
                ProcessBucket::McpOther => {
                    breakdown.mcp_other_private_ws_bytes = breakdown
                        .mcp_other_private_ws_bytes
                        .saturating_add(private_ws_bytes);
                    breakdown.mcp_other_pids.push(pid);
                }
            }
        }
    }

    breakdown
}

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

/// Stateful sampler tracking monotonic historical peaks across the main process and managed tree.
#[derive(Debug, Default, Clone)]
pub struct ProcessTreeSampler {
    peak_app_private_ws_bytes: u64,
    peak_total_private_ws_bytes: u64,
}

impl ProcessTreeSampler {
    pub const fn new() -> Self {
        Self {
            peak_app_private_ws_bytes: 0,
            peak_total_private_ws_bytes: 0,
        }
    }

    pub const fn peak_app_private_ws_bytes(&self) -> u64 {
        self.peak_app_private_ws_bytes
    }

    pub const fn peak_total_private_ws_bytes(&self) -> u64 {
        self.peak_total_private_ws_bytes
    }

    /// Samples `app.exe` and every PID in `job_pids`, attributing `codex_root_pid` separately from
    /// other managed descendants (e.g. MCP servers) while excluding external build/shell tools.
    /// Any PID that exits concurrently or refuses `OpenProcess` is safely counted in `skipped_pids`.
    pub fn sample(
        &mut self,
        codex_root_pid: Option<u32>,
        job_pids: &[u32],
    ) -> Result<ProcessTreeTelemetry, MemorySampleError> {
        let app_sample = sample_current_process_memory()?;
        let app_pid = app_sample.pid;
        let app_private_ws_bytes = app_sample.private_working_set_bytes;
        self.peak_app_private_ws_bytes = self.peak_app_private_ws_bytes.max(app_private_ws_bytes);

        let mut codex_private_ws_bytes = 0u64;
        let mut other_children_private_ws_bytes = 0u64;
        let mut skipped_pids = 0usize;
        let mut visited = HashSet::new();
        let mut seen = Vec::with_capacity(job_pids.len());

        for &pid in job_pids {
            if pid == 0 || pid == app_pid || !visited.insert(pid) {
                continue;
            }
            if Some(pid) != codex_root_pid
                && query_process_image_name(pid)
                    .as_deref()
                    .is_some_and(is_excluded_external_tool_process)
            {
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

    /// Samples `app.exe` and per-engine Job Object groups, returning both the legacy aggregate
    /// [`ProcessTreeTelemetry`] and the strictly mutually-exclusive [`EngineMemoryBreakdown`].
    pub fn sample_engines(
        &mut self,
        groups: &[EngineJobGroup],
    ) -> Result<(ProcessTreeTelemetry, EngineMemoryBreakdown), MemorySampleError> {
        let app_sample = sample_current_process_memory()?;
        let breakdown = aggregate_engine_memory_breakdown(
            app_sample.pid,
            app_sample.private_working_set_bytes,
            self.peak_app_private_ws_bytes,
            groups,
            query_process_image_name,
            |pid| {
                sample_process_memory(pid)
                    .ok()
                    .map(|sample| sample.private_working_set_bytes)
            },
        );

        self.peak_app_private_ws_bytes = breakdown.app_peak_private_ws_bytes;
        let total_private_ws_bytes = breakdown.total_managed_private_ws_bytes();
        self.peak_total_private_ws_bytes =
            self.peak_total_private_ws_bytes.max(total_private_ws_bytes);

        let other_children_private_ws_bytes = breakdown
            .pi_private_ws_bytes
            .saturating_add(breakdown.agy_private_ws_bytes)
            .saturating_add(breakdown.mcp_other_private_ws_bytes);
        let alive_child_pids = breakdown.all_managed_child_pids();
        let telemetry = ProcessTreeTelemetry {
            app_pid: breakdown.app_pid,
            app_private_ws_bytes: breakdown.app_private_ws_bytes,
            codex_pid: breakdown.codex_pids.first().copied(),
            codex_private_ws_bytes: breakdown.codex_private_ws_bytes,
            other_children_private_ws_bytes,
            total_private_ws_bytes,
            peak_total_private_ws_bytes: self.peak_total_private_ws_bytes,
            alive_child_processes: alive_child_pids.len(),
            alive_child_pids,
            skipped_pids: breakdown.skipped_pids,
        };

        Ok((telemetry, breakdown))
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

/// Best-effort executable file name lookup for `pid` (used to filter external build/shell tools).
pub fn query_process_image_name(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    #[cfg(windows)]
    {
        windows_impl::query_process_image_name_win32(pid)
    }
    #[cfg(target_os = "linux")]
    {
        linux_process_image_name(pid)
    }
    #[cfg(target_os = "macos")]
    {
        macos_process_image_name(pid)
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        None
    }
}

#[cfg(target_os = "macos")]
fn macos_process_image_name(pid: u32) -> Option<String> {
    let out = std::process::Command::new("ps")
        .args(["-o", "comm=", "-p"])
        .arg(pid.to_string())
        .output()
        .ok()
        .filter(|out| out.status.success())?;
    let raw = std::str::from_utf8(&out.stdout).ok()?.trim();
    let name = raw.rsplit('/').next().unwrap_or(raw).trim();
    (!name.is_empty()).then(|| name.to_string())
}

#[cfg(target_os = "linux")]
fn linux_process_image_name(pid: u32) -> Option<String> {
    if let Ok(path) = std::fs::read_link(format!("/proc/{pid}/exe"))
        && let Some(name) = path.file_name().and_then(|s| s.to_str())
    {
        let cleaned = name.strip_suffix(" (deleted)").unwrap_or(name).trim();
        if !cleaned.is_empty() {
            return Some(cleaned.to_string());
        }
    }
    std::fs::read_to_string(format!("/proc/{pid}/comm"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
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
    const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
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
        fn QueryFullProcessImageNameW(
            h_process: *mut c_void,
            dw_flags: u32,
            lp_exe_name: *mut u16,
            lpdw_size: *mut u32,
        ) -> i32;
    }

    pub(super) fn query_process_image_name_win32(pid: u32) -> Option<String> {
        if pid == 0 {
            return None;
        }
        let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if raw.is_null() {
            return None;
        }
        let guard = OwnedHandle(raw);
        let mut capacity: usize = 512;
        for _ in 0..4 {
            let mut buf = vec![0u16; capacity];
            let mut len = buf.len() as u32;
            let ok = unsafe {
                QueryFullProcessImageNameW(guard.0, 0, buf.as_mut_ptr(), &mut len)
            };
            if ok != 0 {
                let count = (len as usize).min(buf.len());
                let path = String::from_utf16_lossy(&buf[..count]);
                let name = path.rsplit(['\\', '/']).next().unwrap_or(&path).trim();
                return (!name.is_empty()).then(|| name.to_string());
            }
            let err = unsafe { GetLastError() };
            if err == ERROR_INSUFFICIENT_BUFFER {
                capacity = capacity.saturating_mul(2).min(32_768);
                continue;
            }
            return None;
        }
        None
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

    #[test]
    fn wo_107_external_tool_process_filter_excludes_build_and_shell_tools_but_keeps_harness_and_mcp()
    {
        for excluded in [
            "cargo.exe",
            "CARGO.EXE",
            r"C:\Users\dev\.cargo\bin\rustc.exe",
            "rustdoc.exe",
            "link.exe",
            "lld.exe",
            "lld-link.EXE",
            "cl.exe",
            "MSBuild.exe",
            "cmake.exe",
            "ninja",
            "make",
            "gcc",
            "g++",
            "clang",
            "/usr/bin/clang++",
            "cc1",
            "go.exe",
            "javac.exe",
            "java.exe",
            "gradle",
            "mvn",
            "dotnet.exe",
            "python.exe",
            "python3",
            "pip.exe",
            "uv.exe",
            "npm.exe",
            "pnpm.exe",
            "yarn.exe",
            "bun.exe",
            "tsc.exe",
            "esbuild.exe",
            "vite",
            "webpack",
            "git.exe",
            "gh.exe",
            "pwsh.exe",
            "PowerShell.exe",
            "cmd.exe",
            "bash",
            "sh",
            "curl.exe",
            "tar.exe",
            "7z.exe",
            "conhost.exe",
            "OpenConsole.exe",
        ] {
            assert!(
                is_excluded_external_tool_process(excluded),
                "expected external tool `{excluded}` to be filtered out"
            );
        }

        for kept in [
            "codex.exe",
            "pi.exe",
            "agy.EXE",
            "antigravity.exe",
            "node.exe",
            "mcp-server.exe",
            "localmcp.exe",
            "everything-mcp",
            "workbench.exe",
            "",
        ] {
            assert!(
                !is_excluded_external_tool_process(kept),
                "expected managed Harness/MCP process `{kept}` to be retained"
            );
        }
    }

    #[test]
    fn wo_107_engine_memory_breakdown_buckets_mutually_exclusively_filters_tools_and_zeroes_idle() {
        use std::collections::HashMap;

        let names: HashMap<u32, &str> = HashMap::from([
            (100, "codex.exe"),
            (101, "localmcp.exe"),
            (102, "cargo.exe"),
            (103, "rustc.exe"),
            (104, "link.exe"),
            (200, "cmd.exe"),  // Windows `pi.cmd` batch shim
            (201, "node.exe"), // real Pi RPC runtime promoted out of `cmd.exe` shim
            (202, "pwsh.exe"),
            (203, "mcp-sqlite.exe"),
            (300, "agy.EXE"),
            (301, "OpenConsole.exe"),
        ]);
        let mib = 1024 * 1024;
        let mem: HashMap<u32, u64> = HashMap::from([
            (100, 95 * mib),
            (101, 30 * mib),
            (102, 600 * mib),
            (103, 2400 * mib),
            (104, 1200 * mib),
            (200, 3 * mib),
            (201, 140 * mib),
            (202, 55 * mib),
            (203, 25 * mib),
            (300, 110 * mib),
            (301, 18 * mib),
        ]);

        // Deliberately include overlapping PID `101` in two groups to prove strict mutual exclusion.
        let groups = vec![
            EngineJobGroup {
                engine: ProcessBucket::Codex,
                root_pid: Some(100),
                job_pids: vec![100, 101, 102, 103, 104],
            },
            EngineJobGroup {
                engine: ProcessBucket::Pi,
                root_pid: Some(200),
                job_pids: vec![200, 201, 202, 203, 101],
            },
            EngineJobGroup {
                engine: ProcessBucket::Agy,
                root_pid: Some(300),
                job_pids: vec![300, 301],
            },
        ];

        let bd = aggregate_engine_memory_breakdown(
            10,
            87 * mib,
            80 * mib,
            &groups,
            |pid| names.get(&pid).map(|s| (*s).to_string()),
            |pid| mem.get(&pid).copied(),
        );

        assert_eq!(bd.app_private_ws_kib(), 87 * 1024);
        // Main process peak tracks ONLY app_private_ws_bytes (never 4+ GB of cargo/rustc/children).
        assert_eq!(bd.app_peak_private_ws_kib(), 87 * 1024);
        assert_eq!(bd.codex_pids, vec![100]);
        assert_eq!(bd.codex_private_ws_kib(), 95 * 1024);
        assert_eq!(bd.pi_pids, vec![201]);
        assert_eq!(bd.pi_private_ws_kib(), 140 * 1024);
        assert_eq!(bd.agy_pids, vec![300]);
        assert_eq!(bd.agy_private_ws_kib(), 110 * 1024);
        assert_eq!(bd.mcp_other_pids, vec![101, 203]);
        assert_eq!(bd.mcp_other_private_ws_kib(), 55 * 1024);
        assert_eq!(bd.filtered_external_tool_pids, 6);
        assert_eq!(bd.total_alive_managed_children(), 5);
        assert_eq!(
            bd.total_managed_private_ws_bytes(),
            (87 + 95 + 140 + 110 + 55) * mib
        );

        // When Pi and Agy are reclaimed / idle (empty groups), they must report strictly 0 KiB.
        let codex_only = vec![EngineJobGroup {
            engine: ProcessBucket::Codex,
            root_pid: Some(100),
            job_pids: vec![100, 102],
        }];
        let bd_idle = aggregate_engine_memory_breakdown(
            10,
            82 * mib,
            bd.app_peak_private_ws_bytes,
            &codex_only,
            |pid| names.get(&pid).map(|s| (*s).to_string()),
            |pid| mem.get(&pid).copied(),
        );
        assert_eq!(bd_idle.app_peak_private_ws_kib(), 87 * 1024);
        assert_eq!(bd_idle.codex_private_ws_kib(), 95 * 1024);
        assert_eq!(bd_idle.pi_private_ws_kib(), 0);
        assert!(bd_idle.pi_pids.is_empty());
        assert_eq!(bd_idle.agy_private_ws_kib(), 0);
        assert!(bd_idle.agy_pids.is_empty());
        assert_eq!(bd_idle.mcp_other_private_ws_kib(), 0);
        assert!(bd_idle.mcp_other_pids.is_empty());
    }
}
