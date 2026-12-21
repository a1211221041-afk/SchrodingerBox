<#
.SYNOPSIS
    Package Windows x64 release binaries for 薛定谔的魔盒 (SB) into sb-windows-x64-<Version>.zip.

.EXAMPLE
    ./scripts/package-windows.ps1 -Version v0.1.0 -TargetDir target/release -OutDir dist
#>
[CmdletBinding()]
param(
    [string]$Version = "",
    [string]$TargetDir = "target/release",
    [string]$OutDir = "dist"
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$repoRoot = Split-Path -Parent $PSScriptRoot

function Resolve-RepoPath {
    param([Parameter(Mandatory = $true)][string]$PathValue)
    if ([System.IO.Path]::IsPathRooted($PathValue)) {
        return $PathValue
    }
    return Join-Path $repoRoot $PathValue
}

if ([string]::IsNullOrWhiteSpace($Version)) {
    $gitTag = ""
    try {
        $gitTag = (& git -C $repoRoot describe --tags --exact-match 2>$null | Select-Object -First 1)
    } catch {
        $gitTag = ""
    }
    if (-not [string]::IsNullOrWhiteSpace($gitTag)) {
        $Version = $gitTag.Trim()
    } else {
        $sha = "dev"
        try {
            $gitSha = (& git -C $repoRoot rev-parse --short HEAD 2>$null | Select-Object -First 1)
            if (-not [string]::IsNullOrWhiteSpace($gitSha)) {
                $sha = $gitSha.Trim()
            }
        } catch {
            $sha = "dev"
        }
        $Version = "dev-$sha"
    }
} else {
    $Version = $Version.Trim()
}

$resolvedTargetDir = Resolve-RepoPath -PathValue $TargetDir
$resolvedOutDir = Resolve-RepoPath -PathValue $OutDir

$binaries = @(
    "workbench.exe",
    "workbench-cli.exe",
    "workbench-relay.exe"
)

foreach ($bin in $binaries) {
    $binPath = Join-Path $resolvedTargetDir $bin
    if (-not (Test-Path -LiteralPath $binPath -PathType Leaf)) {
        throw "Required binary not found: $binPath"
    }
}

New-Item -ItemType Directory -Path $resolvedOutDir -Force | Out-Null

$archiveName = "sb-windows-x64-$Version.zip"
$zipPath = Join-Path $resolvedOutDir $archiveName
$stageDir = Join-Path ([System.IO.Path]::GetTempPath()) ("sb-win-pkg-" + [System.Guid]::NewGuid().ToString("N"))

try {
    New-Item -ItemType Directory -Path $stageDir -Force | Out-Null

    foreach ($bin in $binaries) {
        Copy-Item -LiteralPath (Join-Path $resolvedTargetDir $bin) -Destination (Join-Path $stageDir $bin) -Force
    }

    $optionalIcons = @(
        "crates/app/assets/sb-icon.svg",
        "crates/app/assets/sb-icon-512.png"
    )
    foreach ($iconRel in $optionalIcons) {
        $iconPath = Join-Path $repoRoot $iconRel
        if (Test-Path -LiteralPath $iconPath -PathType Leaf) {
            $assetsDir = Join-Path $stageDir "assets"
            New-Item -ItemType Directory -Path $assetsDir -Force | Out-Null
            Copy-Item -LiteralPath $iconPath -Destination (Join-Path $assetsDir (Split-Path -Leaf $iconPath)) -Force
        }
    }

    if (Test-Path -LiteralPath $zipPath) {
        Remove-Item -LiteralPath $zipPath -Force
    }

    Compress-Archive -Path (Join-Path $stageDir "*") -DestinationPath $zipPath -CompressionLevel Optimal -Force

    if (-not (Test-Path -LiteralPath $zipPath -PathType Leaf)) {
        throw "Failed to create archive: $zipPath"
    }

    $sizeBytes = (Get-Item -LiteralPath $zipPath).Length
    Write-Host "Windows package ready: $zipPath ($sizeBytes bytes)"
} finally {
    if (Test-Path -LiteralPath $stageDir) {
        Remove-Item -LiteralPath $stageDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}
