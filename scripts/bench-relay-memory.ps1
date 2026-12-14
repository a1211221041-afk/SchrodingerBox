<#
.SYNOPSIS
    Reproducible M7-02 Release memory benchmark for standalone `workbench-relay.exe`.
.DESCRIPTION
    1. Builds Release `workbench-relay.exe` and the `relay_loadgen` WSS stress example.
    2. Generates a temporary self-signed Ed25519 TLS certificate/key for real WSS termination.
    3. Launches the real Release `workbench-relay.exe` with TLS enabled and samples Windows
       `WorkingSetSize` and `PrivateUsage` (Private Bytes) via Win32 `GetProcessMemoryInfo` at:
         - cold idle
         - every 150 ms during concurrent WSS load (default: 16 slots x 2 tunnels = 32 active
           bidirectional tunnels, 80 concurrent WSS connections forwarding continuous binary frames)
         - post-disconnect settled state
    4. Asserts both peak Private Bytes and peak Working Set <= 25.0 MiB and writes JSON report.
#>
[CmdletBinding()]
param(
    [string]$BinaryPath = "",
    [string]$OutPath = "",
    [int]$Slots = 16,
    [int]$TunnelsPerSlot = 2,
    [int]$DurationSecs = 6,
    [int]$FrameBytes = 16384,
    [double]$MaxResidentMiB = 25.0,
    [switch]$Rebuild
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
if ([string]::IsNullOrWhiteSpace($BinaryPath)) {
    $BinaryPath = Join-Path $repoRoot "target\release\workbench-relay.exe"
}
if ([string]::IsNullOrWhiteSpace($OutPath)) {
    $OutPath = Join-Path $repoRoot ".workorders\028\relay-memory-bench.json"
}

$loadgenPath = Join-Path $repoRoot "target\release\examples\relay_loadgen.exe"

if ($Rebuild -or -not (Test-Path -LiteralPath $BinaryPath) -or -not (Test-Path -LiteralPath $loadgenPath)) {
    Write-Host "[bench-relay-memory] Building Release workbench-relay and relay_loadgen..."
    Push-Location $repoRoot
    try {
        cargo build --release -p workbench-relay --bin workbench-relay --example relay_loadgen
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build --release -p workbench-relay failed with exit code $LASTEXITCODE"
        }
    } finally {
        Pop-Location
    }
}

Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;

public static class RelayMemSampler {
    [StructLayout(LayoutKind.Sequential)]
    public struct PROCESS_MEMORY_COUNTERS_EX {
        public uint cb;
        public uint PageFaultCount;
        public UIntPtr PeakWorkingSetSize;
        public UIntPtr WorkingSetSize;
        public UIntPtr QuotaPeakPagedPoolUsage;
        public UIntPtr QuotaPagedPoolUsage;
        public UIntPtr QuotaPeakNonPagedPoolUsage;
        public UIntPtr QuotaNonPagedPoolUsage;
        public UIntPtr PagefileUsage;
        public UIntPtr PeakPagefileUsage;
        public UIntPtr PrivateUsage;
    }

    [DllImport("psapi.dll", SetLastError = true)]
    private static extern bool GetProcessMemoryInfo(
        IntPtr hProcess,
        out PROCESS_MEMORY_COUNTERS_EX counters,
        uint cb
    );

    public static PROCESS_MEMORY_COUNTERS_EX Sample(IntPtr handle) {
        PROCESS_MEMORY_COUNTERS_EX c = new PROCESS_MEMORY_COUNTERS_EX();
        c.cb = (uint)Marshal.SizeOf(typeof(PROCESS_MEMORY_COUNTERS_EX));
        if (!GetProcessMemoryInfo(handle, out c, c.cb)) {
            throw new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error());
        }
        return c;
    }
}
"@

function Get-MemorySample {
    param([System.Diagnostics.Process]$Process)
    $Process.Refresh()
    $c = [RelayMemSampler]::Sample($Process.Handle)
    $wsBytes = [uint64]$c.WorkingSetSize.ToUInt64()
    $privBytes = [uint64]$c.PrivateUsage.ToUInt64()
    $peakWsBytes = [uint64]$c.PeakWorkingSetSize.ToUInt64()
    return [ordered]@{
        working_set_bytes      = $wsBytes
        working_set_mib        = [math]::Round($wsBytes / 1MB, 3)
        private_bytes          = $privBytes
        private_mib            = [math]::Round($privBytes / 1MB, 3)
        peak_working_set_bytes = $peakWsBytes
        peak_working_set_mib   = [math]::Round($peakWsBytes / 1MB, 3)
    }
}

$tmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("workbench-relay-bench-" + [System.Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $tmpDir -Force | Out-Null
$relayProc = $null

try {
    $relayHost = "relay.bench.local"
    & $loadgenPath --gen-cert-dir $tmpDir --relay-host $relayHost
    if ($LASTEXITCODE -ne 0) {
        throw "relay_loadgen --gen-cert-dir failed with exit code $LASTEXITCODE"
    }

    $certPath = Join-Path $tmpDir "relay_cert.pem"
    $keyPath = Join-Path $tmpDir "relay_key.pem"
    $readyFile = Join-Path $tmpDir "relay.ready"
    $stderrFile = Join-Path $tmpDir "relay.stderr.log"

    $relayArgs = @(
        "--listen", "127.0.0.1:0",
        "--relay-host", $relayHost,
        "--tls-cert", $certPath,
        "--tls-key", $keyPath,
        "--max-global-conns", "256",
        "--max-tunnels-per-slot", "16",
        "--rate-limit-bytes-per-sec", "0",
        "--ready-file", $readyFile
    )

    $relayProc = Start-Process -FilePath $BinaryPath -ArgumentList $relayArgs -RedirectStandardError $stderrFile -NoNewWindow -PassThru

    $waitDeadline = [DateTime]::UtcNow.AddSeconds(10)
    while (-not (Test-Path -LiteralPath $readyFile)) {
        if ($relayProc.HasExited) {
            $errText = if (Test-Path -LiteralPath $stderrFile) { Get-Content -LiteralPath $stderrFile -Raw } else { "" }
            throw "workbench-relay.exe exited early with code $($relayProc.ExitCode): $errText"
        }
        if ([DateTime]::UtcNow -gt $waitDeadline) {
            throw "Timed out waiting for workbench-relay.exe ready file"
        }
        Start-Sleep -Milliseconds 50
    }

    $boundAddr = (Get-Content -LiteralPath $readyFile -Raw).Trim()
    Start-Sleep -Milliseconds 300
    $coldIdle = Get-MemorySample -Process $relayProc

    $loadStdout = Join-Path $tmpDir "loadgen.stdout.json"
    $loadStderr = Join-Path $tmpDir "loadgen.stderr.log"
    $loadArgs = @(
        "--addr", $boundAddr,
        "--relay-host", $relayHost,
        "--cert-pem", $certPath,
        "--slots", "$Slots",
        "--tunnels-per-slot", "$TunnelsPerSlot",
        "--duration-secs", "$DurationSecs",
        "--frame-bytes", "$FrameBytes"
    )
    $loadProc = Start-Process -FilePath $loadgenPath -ArgumentList $loadArgs -RedirectStandardOutput $loadStdout -RedirectStandardError $loadStderr -NoNewWindow -PassThru

    $peakPrivateBytes = [uint64]$coldIdle.private_bytes
    $peakWsBytes = [uint64]$coldIdle.working_set_bytes
    $samples = 0

    while (-not $loadProc.HasExited) {
        if ($relayProc.HasExited) {
            throw "workbench-relay.exe crashed during load with exit code $($relayProc.ExitCode)"
        }
        $s = Get-MemorySample -Process $relayProc
        if ($s.private_bytes -gt $peakPrivateBytes) { $peakPrivateBytes = $s.private_bytes }
        if ($s.working_set_bytes -gt $peakWsBytes) { $peakWsBytes = $s.working_set_bytes }
        $samples += 1
        Start-Sleep -Milliseconds 150
    }

    if ($loadProc.ExitCode -ne 0) {
        $lerr = if (Test-Path -LiteralPath $loadStderr) { Get-Content -LiteralPath $loadStderr -Raw } else { "" }
        throw "relay_loadgen exited with code $($loadProc.ExitCode): $lerr"
    }

    $loadSummary = (Get-Content -LiteralPath $loadStdout -Raw | ConvertFrom-Json)

    # Allow sockets to finish closing and sample post-disconnect settled memory.
    Start-Sleep -Milliseconds 1000
    $settled = Get-MemorySample -Process $relayProc
    $exeInfo = Get-Item -LiteralPath $BinaryPath

    $peakPrivateMiB = [math]::Round($peakPrivateBytes / 1MB, 3)
    $peakWsMiB = [math]::Round([math]::Max($peakWsBytes, [uint64]$settled.peak_working_set_bytes) / 1MB, 3)
    $passed = ($peakPrivateMiB -le $MaxResidentMiB) -and ($peakWsMiB -le $MaxResidentMiB)

    $report = [ordered]@{
        measured_at            = (Get-Date).ToString("o")
        binary_path            = $BinaryPath
        binary_size_bytes      = $exeInfo.Length
        binary_size_mib        = [math]::Round($exeInfo.Length / 1MB, 3)
        mode                   = "wss-tls-rustls"
        bound_addr             = $boundAddr
        workload               = [ordered]@{
            slots                 = $loadSummary.slots
            tunnels               = $loadSummary.tunnels
            total_wss_connections = $loadSummary.total_wss_connections
            frame_bytes           = $FrameBytes
            duration_secs         = $DurationSecs
            frames_roundtripped   = $loadSummary.frames_roundtripped
            bytes_forwarded       = $loadSummary.bytes_forwarded
            elapsed_ms            = $loadSummary.elapsed_ms
        }
        sample_count           = $samples
        cold_idle              = $coldIdle
        peak_under_load        = [ordered]@{
            private_bytes       = $peakPrivateBytes
            private_mib         = $peakPrivateMiB
            working_set_bytes   = [math]::Max($peakWsBytes, [uint64]$settled.peak_working_set_bytes)
            working_set_mib     = $peakWsMiB
        }
        settled_after_disconnect = $settled
        threshold_mib          = $MaxResidentMiB
        passed                 = $passed
    }

    $outDir = Split-Path -Parent $OutPath
    if (-not [string]::IsNullOrWhiteSpace($outDir) -and -not (Test-Path -LiteralPath $outDir)) {
        New-Item -ItemType Directory -Path $outDir -Force | Out-Null
    }
    $report | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath $OutPath -Encoding UTF8

    Write-Host ("[bench-relay-memory] Binary={0} MiB | ColdIdle Private={1} MiB WS={2} MiB | Peak Private={3} MiB WS={4} MiB | Settled Private={5} MiB WS={6} MiB | Passed={7}" -f `
        $report.binary_size_mib, `
        $coldIdle.private_mib, $coldIdle.working_set_mib, `
        $peakPrivateMiB, $peakWsMiB, `
        $settled.private_mib, $settled.working_set_mib, `
        $passed)

    if (-not $passed) {
        throw "workbench-relay exceeded <= $MaxResidentMiB MiB threshold (peak Private=$peakPrivateMiB MiB, peak WS=$peakWsMiB MiB)"
    }
} finally {
    if ($null -ne $relayProc -and -not $relayProc.HasExited) {
        try { $relayProc.Kill($true) } catch {}
        try { $relayProc.WaitForExit(3000) | Out-Null } catch {}
    }
    Remove-Item -LiteralPath $tmpDir -Recurse -Force -ErrorAction SilentlyContinue
}
