<#
.SYNOPSIS
    Package SchrodingerBox for Windows x64 as a portable ZIP and, when available, an Inno Setup installer.

.EXAMPLE
    ./scripts/package-windows.ps1 -Version v0.1.0 -TargetDir target/release -OutDir dist
#>
[CmdletBinding()]
param(
    [string]$Version = "",
    [string]$TargetDir = "target/release",
    [string]$OutDir = "dist",
    [switch]$SkipInstaller,
    [switch]$RequireInstaller
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

if ($SkipInstaller -and $RequireInstaller) {
    throw "-SkipInstaller and -RequireInstaller are mutually exclusive."
}

$repoRoot = Split-Path -Parent $PSScriptRoot

function Find-InnoCompiler {
    $command = Get-Command ISCC.exe -CommandType Application -ErrorAction SilentlyContinue
    if ($command) {
        return $command.Source
    }

    foreach ($root in ${env:ProgramFiles(x86)}, $env:ProgramFiles, "$env:LOCALAPPDATA\Programs") {
        $candidate = "$root\Inno Setup 6\ISCC.exe"
        if (Test-Path -LiteralPath $candidate -PathType Leaf) {
            return $candidate
        }
    }
}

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

$packageName = "sb-windows-x64-$Version"
$zipPath = Join-Path $resolvedOutDir "$packageName.zip"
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

    if ($SkipInstaller) {
        return
    }

    $isccPath = Find-InnoCompiler
    if (-not $isccPath) {
        if ($RequireInstaller) {
            throw "Inno Setup 6 (ISCC.exe) is required to build the Windows installer."
        }
        Write-Warning "Inno Setup 6 (ISCC.exe) not found. Only the portable ZIP was created."
        return
    }

    $installerName = "$packageName-setup"
    $installerPath = Join-Path $resolvedOutDir "$installerName.exe"
    if (Test-Path -LiteralPath $installerPath -PathType Leaf) {
        Remove-Item -LiteralPath $installerPath -Force
    }

    & $isccPath `
        "/DAppVersion=$Version" `
        "/DSourceDir=$stageDir" `
        "/DOutputDir=$resolvedOutDir" `
        "/DOutputBaseFilename=$installerName" `
        "/DRepoRoot=$repoRoot" `
        (Join-Path $PSScriptRoot "installer-windows.iss")
    if ($LASTEXITCODE -ne 0) {
        throw "ISCC.exe failed with exit code $LASTEXITCODE."
    }
    if (-not (Test-Path -LiteralPath $installerPath -PathType Leaf) -or (Get-Item -LiteralPath $installerPath).Length -eq 0) {
        throw "Missing or empty Windows installer: $installerPath"
    }
    Write-Host "Windows installer ready: $installerPath"
} finally {
    if (Test-Path -LiteralPath $stageDir) {
        Remove-Item -LiteralPath $stageDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}
