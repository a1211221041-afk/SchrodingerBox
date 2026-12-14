<#
.SYNOPSIS
    Reproducible M1-10 50x2000 long-history SQLite stress & memory-settle benchmark for Harness Workbench.
.DESCRIPTION
    1. Generates a real 50-thread x 2,000-item (= 100,000 transcript records) SQLite WAL database
       containing multiple >16 KiB multi-file unified Diffs offloaded into `payload_blobs`.
    2. Launches a cold Release `workbench.exe` against that 50x2000 database:
         - Samples cold-start Windows `PrivateWorkingSetSize` (zero transcripts loaded)
         - Sequentially switches 10 distinct threads (verifying old view cache eviction <= 1 resident)
         - Expands 5 >16 KiB unified Diffs on demand from `payload_blobs` and records peak Private WS
         - Runs idle process reclaim check confirming Windows Job Object surviving child PIDs == 0
         - Waits `-SettleSecs` (default 120s for full 2-minute M1 acceptance; pass `-SettleSecs 15`
           for quick CI runs) and samples settled `PrivateWorkingSetSize` against the <= 100 MiB target
    3. Saves the complete genuine telemetry JSON report to `-OutPath`.
#>
[CmdletBinding()]
param(
    [string]$BinaryPath = "",
    [string]$OutPath = "",
    [string]$DbPath = "",
    [int]$SettleSecs = 120,
    [int]$Threads = 50,
    [int]$ItemsPerThread = 2000,
    [switch]$Rebuild,
    [switch]$KeepDb
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
if ([string]::IsNullOrWhiteSpace($BinaryPath)) {
    $BinaryPath = Join-Path $repoRoot "target\release\workbench.exe"
}
if ([string]::IsNullOrWhiteSpace($OutPath)) {
    $OutPath = Join-Path $repoRoot ".workorders\011\m1-memory-bench.json"
}

if ($Rebuild -or -not (Test-Path -LiteralPath $BinaryPath)) {
    Write-Host "[bench-m1-memory] Building Release workbench.exe..."
    Push-Location $repoRoot
    try {
        cargo build --release --bin workbench
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build --release --bin workbench failed with exit code $LASTEXITCODE"
        }
    } finally {
        Pop-Location
    }
}

$exeInfo = Get-Item -LiteralPath $BinaryPath
$tmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("workbench-m1-stress-" + [System.Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $tmpDir -Force | Out-Null

$createdTempDb = [string]::IsNullOrWhiteSpace($DbPath)
if ($createdTempDb) {
    $DbPath = Join-Path $tmpDir ("stress-{0}x{1}.db" -f $Threads, $ItemsPerThread)
}

function Invoke-WorkbenchRun {
    param(
        [string]$Label,
        [string[]]$Arguments,
        [string]$ExpectedJsonPath,
        [int]$TimeoutSeconds = 180
    )

    Write-Host "[bench-m1-memory] Running $Label ..."
    $proc = Start-Process -FilePath $BinaryPath -ArgumentList $Arguments -PassThru
    $exited = $proc.WaitForExit($TimeoutSeconds * 1000)
    if (-not $exited) {
        try { $proc.Kill($true) } catch {}
        throw "[$Label] Timed out after ${TimeoutSeconds}s"
    }
    if ($proc.ExitCode -ne 0) {
        throw "[$Label] workbench.exe exited with code $($proc.ExitCode)"
    }
    if (-not (Test-Path -LiteralPath $ExpectedJsonPath)) {
        throw "[$Label] Expected JSON output missing at $ExpectedJsonPath"
    }
    $raw = Get-Content -LiteralPath $ExpectedJsonPath -Raw -Encoding UTF8
    return ($raw | ConvertFrom-Json)
}

try {
    $genReportPath = Join-Path $tmpDir "stress-db-gen.json"
    $benchRawPath = Join-Path $tmpDir "stress-m1-raw.json"

    # Step 1: Generate the 50x2000 SQLite stress DB in a dedicated prep invocation so the
    # benchmark process starts completely cold against an already-populated database on disk.
    $genReport = Invoke-WorkbenchRun `
        -Label ("generate {0}x{1} SQLite stress DB" -f $Threads, $ItemsPerThread) `
        -Arguments @(
            "--db-path", $DbPath,
            "--stress-generate-only",
            "--stress-threads", "$Threads",
            "--stress-items", "$ItemsPerThread",
            "--stress-m1-out", $genReportPath
        ) `
        -ExpectedJsonPath $genReportPath `
        -TimeoutSeconds 120

    $expectedTotalItems = $Threads * $ItemsPerThread
    if ($genReport.thread_count -ne $Threads -or $genReport.total_transcript_items -ne $expectedTotalItems) {
        throw ("Unexpected stress DB dataset counts: threads={0}, items={1}" -f $genReport.thread_count, $genReport.total_transcript_items)
    }
    if ($genReport.large_diff_blob_count -lt 5 -or $genReport.min_large_diff_blob_bytes -le 16384) {
        throw ("Expected >= 5 large Diff blobs (>16 KiB), got count={0}, min_bytes={1}" -f $genReport.large_diff_blob_count, $genReport.min_large_diff_blob_bytes)
    }

    # Step 2: Run cold Release workbench.exe against the 50x2000 DB -> switch 10 threads,
    # expand 5 >16 KiB Diffs, check reclaim & Job Object zero survivors, wait SettleSecs.
    $benchTimeout = [Math]::Max(90, $SettleSecs + 90)
    $benchRun = Invoke-WorkbenchRun `
        -Label ("cold Release workbench.exe 50x2000 stress + {0}s settle" -f $SettleSecs) `
        -Arguments @(
            "--db-path", $DbPath,
            "--settle-secs", "$SettleSecs",
            "--stress-m1-out", $benchRawPath
        ) `
        -ExpectedJsonPath $benchRawPath `
        -TimeoutSeconds $benchTimeout

    # Strict M1-10 invariants verification
    if ($benchRun.threads_switched -lt [Math]::Min(10, $Threads)) {
        throw ("Expected >= 10 thread switches, got {0}" -f $benchRun.threads_switched)
    }
    if ($benchRun.diffs_expanded -lt [Math]::Min(5, $Threads)) {
        throw ("Expected >= 5 large Diff expansions, got {0}" -f $benchRun.diffs_expanded)
    }
    if ($benchRun.max_resident_transcript_threads -gt 1) {
        throw ("Cache eviction failed: max_resident_transcript_threads={0} (expected <= 1)" -f $benchRun.max_resident_transcript_threads)
    }
    if ($benchRun.job_alive_child_processes -ne 0 -or -not $benchRun.job_zero_children_verified) {
        throw ("Expected 0 Job Object surviving child processes, got {0}" -f $benchRun.job_alive_child_processes)
    }
    if ($benchRun.settled_memory.private_working_set_bytes -le 0) {
        throw "Invalid settled PrivateWorkingSetSize reading (<= 0)"
    }
    if (-not $benchRun.within_100_mib_target) {
        throw ("Settled Private Working Set {0:N2} MiB exceeded 100 MiB M1 budget!" -f $benchRun.settled_private_ws_mib)
    }

    $combined = [ordered]@{
        measured_at = (Get-Date).ToUniversalTime().ToString("yyyy-MM-ddTHH:mm:ssZ")
        os_version = [System.Environment]::OSVersion.VersionString
        binary_path = $exeInfo.FullName.Replace("\", "/")
        binary_size_bytes = $exeInfo.Length
        target_idle_private_ws_mib = 100.0
        dataset = $genReport
        stress_run = $benchRun
        passed = ($benchRun.within_100_mib_target -and $benchRun.job_zero_children_verified -and ($benchRun.max_resident_transcript_threads -le 1))
    }

    $outDir = Split-Path -Parent $OutPath
    if (-not [string]::IsNullOrWhiteSpace($outDir) -and -not (Test-Path -LiteralPath $outDir)) {
        New-Item -ItemType Directory -Path $outDir -Force | Out-Null
    }
    $combinedJson = $combined | ConvertTo-Json -Depth 10
    Set-Content -LiteralPath $OutPath -Value $combinedJson -Encoding UTF8

    Write-Host ""
    Write-Host "=== M1-10 Release 50x2000 Long-History Memory Stress Summary ==="
    Write-Host ("Dataset                  : {0} threads x {1} items = {2:N0} rows ({3:N2} MiB DB, generated in {4} ms)" -f $genReport.thread_count, $genReport.items_per_thread, $genReport.total_transcript_items, ($genReport.db_file_size_bytes / 1MB), $genReport.generation_ms)
    Write-Host ("Large Diff Blobs (>16K)  : {0} blobs (min {1:N1} KiB)" -f $genReport.large_diff_blob_count, ($genReport.min_large_diff_blob_bytes / 1024.0))
    Write-Host ("Switches / Diffs Loaded  : {0} threads switched, {1} >16 KiB Diffs expanded, max resident threads = {2}" -f $benchRun.threads_switched, $benchRun.diffs_expanded, $benchRun.max_resident_transcript_threads)
    Write-Host ("Cold-Start Private WS    : {0:N2} MiB [{1}]" -f $benchRun.cold_start_private_ws_mib, $benchRun.cold_start_memory.sampled_via)
    Write-Host ("Peak Private WS          : {0:N2} MiB" -f $benchRun.peak_private_ws_mib)
    Write-Host ("Settled Private WS ({0}s) : {1:N2} MiB (<= 100 MiB: {2})" -f $SettleSecs, $benchRun.settled_private_ws_mib, $benchRun.within_100_mib_target)
    Write-Host ("Job Surviving Children   : {0} (verified zero: {1})" -f $benchRun.job_alive_child_processes, $benchRun.job_zero_children_verified)
    Write-Host ("Saved M1 bench report    : {0}" -f $OutPath)
} finally {
    if ($createdTempDb -and -not $KeepDb -and (Test-Path -LiteralPath $tmpDir)) {
        Remove-Item -LiteralPath $tmpDir -Recurse -Force -ErrorAction SilentlyContinue
    } elseif (-not $createdTempDb -and (Test-Path -LiteralPath $tmpDir)) {
        Remove-Item -LiteralPath $tmpDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}
