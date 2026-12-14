<#
.SYNOPSIS
    Reproducible M0-12 Release benchmark & Windows Private Working Set sampler for Harness Workbench.
.DESCRIPTION
    Executes the compiled Release `workbench.exe` across three real GUI runs with zero Harness
    subprocesses:
      1. Blank/empty state idle Private Working Set (`--scenario empty`)
      2. Full M0 replay state idle Private Working Set (`--scenario default`)
      3. Live 60 token/s streaming replay benchmark measuring real GPUI frame intervals,
         delta-to-paint latency, and before/peak/after Private Working Set (`--replay-bench-out`)
    Combines all genuine OS/GPUI readings into `.workorders/006/m0-metrics.json`.
#>
[CmdletBinding()]
param(
    [string]$BinaryPath = "",
    [string]$OutPath = "",
    [int]$SettleMs = 2000,
    [int]$BenchTokens = 180,
    [int]$BenchTps = 60,
    [switch]$Rebuild
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
if ([string]::IsNullOrWhiteSpace($BinaryPath)) {
    $BinaryPath = Join-Path $repoRoot "target\release\workbench.exe"
}
if ([string]::IsNullOrWhiteSpace($OutPath)) {
    $OutPath = Join-Path $repoRoot ".workorders\006\m0-metrics.json"
}

if ($Rebuild -or -not (Test-Path -LiteralPath $BinaryPath)) {
    Write-Host "[bench-m0-replay] Building Release workbench.exe..."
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
$tmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("workbench-m0-bench-" + [System.Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $tmpDir -Force | Out-Null

function Invoke-WorkbenchRun {
    param(
        [string]$Label,
        [string[]]$Arguments,
        [string]$ExpectedJsonPath,
        [int]$TimeoutSeconds = 45
    )

    Write-Host "[bench-m0-replay] Running $Label ..."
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
    $emptyJsonPath = Join-Path $tmpDir "empty-idle.json"
    $replayJsonPath = Join-Path $tmpDir "replay-idle.json"
    $benchJsonPath = Join-Path $tmpDir "replay-60tps.json"

    $emptyIdle = Invoke-WorkbenchRun `
        -Label "empty-state idle memory (settle ${SettleMs}ms)" `
        -Arguments @("--scenario", "empty", "--settle-ms", "$SettleMs", "--sample-memory-out", $emptyJsonPath) `
        -ExpectedJsonPath $emptyJsonPath

    $replayIdle = Invoke-WorkbenchRun `
        -Label "replay-state idle memory (settle ${SettleMs}ms)" `
        -Arguments @("--scenario", "default", "--settle-ms", "$SettleMs", "--sample-memory-out", $replayJsonPath) `
        -ExpectedJsonPath $replayJsonPath

    $benchRun = Invoke-WorkbenchRun `
        -Label "60 token/s live streaming replay ($BenchTokens tokens @ $BenchTps tok/s)" `
        -Arguments @(
            "--scenario", "running",
            "--bench-tokens", "$BenchTokens",
            "--bench-tps", "$BenchTps",
            "--settle-ms", "1000",
            "--replay-bench-out", $benchJsonPath
        ) `
        -ExpectedJsonPath $benchJsonPath

    if ($emptyIdle.memory.private_working_set_bytes -le 0) {
        throw "Invalid empty-state PrivateWorkingSetSize reading (<= 0)"
    }
    if ($replayIdle.memory.private_working_set_bytes -le 0) {
        throw "Invalid replay-state PrivateWorkingSetSize reading (<= 0)"
    }
    if ($benchRun.frame_time_ms.count -le 0) {
        throw "60 token/s bench recorded zero frames"
    }

    $targetMib = 100.0
    $emptyWithin = [double]$emptyIdle.memory.private_working_set_mib -le $targetMib
    $replayWithin = [double]$replayIdle.memory.private_working_set_mib -le $targetMib
    $postBenchWithin = ($null -ne $benchRun.memory_after) -and ([double]$benchRun.memory_after.private_working_set_mib -le $targetMib)

    $combined = [ordered]@{
        measured_at = (Get-Date).ToUniversalTime().ToString("yyyy-MM-ddTHH:mm:ssZ")
        os_version = [System.Environment]::OSVersion.VersionString
        binary_path = $exeInfo.FullName.Replace("\", "/")
        binary_size_bytes = $exeInfo.Length
        target_idle_private_ws_mib = $targetMib
        empty_state_idle = [ordered]@{
            scenario = $emptyIdle.scenario
            settle_ms = $emptyIdle.settle_ms
            active_harness_processes = $emptyIdle.active_harness_processes
            thread_count = $emptyIdle.thread_count
            is_empty_state = $emptyIdle.is_empty_state
            within_100_mib_target = $emptyWithin
            memory = $emptyIdle.memory
        }
        replay_state_idle = [ordered]@{
            scenario = $replayIdle.scenario
            settle_ms = $replayIdle.settle_ms
            active_harness_processes = $replayIdle.active_harness_processes
            thread_count = $replayIdle.thread_count
            is_empty_state = $replayIdle.is_empty_state
            within_100_mib_target = $replayWithin
            memory = $replayIdle.memory
        }
        replay_60tps_bench = [ordered]@{
            scenario = $benchRun.scenario
            target_tokens_per_sec = $benchRun.target_tokens_per_sec
            total_tokens = $benchRun.total_tokens
            total_batches_committed = $benchRun.total_batches_committed
            total_bytes_streamed = $benchRun.total_bytes_streamed
            duration_ms = $benchRun.duration_ms
            effective_tokens_per_sec = $benchRun.effective_tokens_per_sec
            frame_time_ms = $benchRun.frame_time_ms
            delta_to_paint_ms = $benchRun.delta_to_paint_ms
            memory_before = $benchRun.memory_before
            memory_peak_private_ws_mib = $benchRun.memory_peak_private_ws_mib
            memory_after = $benchRun.memory_after
            post_bench_within_100_mib_target = $postBenchWithin
        }
    }

    $outDir = Split-Path -Parent $OutPath
    if (-not [string]::IsNullOrWhiteSpace($outDir) -and -not (Test-Path -LiteralPath $outDir)) {
        New-Item -ItemType Directory -Path $outDir -Force | Out-Null
    }
    $combinedJson = $combined | ConvertTo-Json -Depth 10
    Set-Content -LiteralPath $OutPath -Value $combinedJson -Encoding UTF8

    Write-Host ""
    Write-Host "=== M0-12 Release Real Metrics Summary ==="
    Write-Host ("Empty Idle Private WS  : {0:N2} MiB (<= 100 MiB: {1}) [{2}]" -f $emptyIdle.memory.private_working_set_mib, $emptyWithin, $emptyIdle.memory.sampled_via)
    Write-Host ("Replay Idle Private WS : {0:N2} MiB (<= 100 MiB: {1}) [{2}]" -f $replayIdle.memory.private_working_set_mib, $replayWithin, $replayIdle.memory.sampled_via)
    Write-Host ("60 tok/s Effective TPS : {0:N2} tok/s ({1} tokens -> {2} coalesced batches)" -f $benchRun.effective_tokens_per_sec, $benchRun.total_tokens, $benchRun.total_batches_committed)
    Write-Host ("Frame Time (ms)        : p50={0:N2}  p95={1:N2}  max={2:N2}  (n={3})" -f $benchRun.frame_time_ms.p50_ms, $benchRun.frame_time_ms.p95_ms, $benchRun.frame_time_ms.max_ms, $benchRun.frame_time_ms.count)
    Write-Host ("Delta-to-Paint (ms)    : p50={0:N2}  p95={1:N2}  max={2:N2}  (n={3})" -f $benchRun.delta_to_paint_ms.p50_ms, $benchRun.delta_to_paint_ms.p95_ms, $benchRun.delta_to_paint_ms.max_ms, $benchRun.delta_to_paint_ms.count)
    Write-Host ("Bench Memory (MiB)     : before={0:N2}  peak={1:N2}  after={2:N2}" -f $benchRun.memory_before.private_working_set_mib, $benchRun.memory_peak_private_ws_mib, $benchRun.memory_after.private_working_set_mib)
    Write-Host ("Saved metrics report   : {0}" -f $OutPath)
} finally {
    if (Test-Path -LiteralPath $tmpDir) {
        Remove-Item -LiteralPath $tmpDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}
