#Requires -Version 7.0
<#
.SYNOPSIS
    Runs the Mem Reduct Rust unit/integration/doc tests with the portable toolchain.

.DESCRIPTION
    Runs `cargo test --locked` for the native x64 or ARM64 target with the same
    environment helper as build-rust.ps1. CARGO_TARGET_DIR is
    <OutputDirectory>\target (default %TEMP%\memreduct-rs-tests\target), so
    the repository is never used for target artifacts and is never cleaned.

    The script returns the cargo exit code (0 when all test binaries succeed).
    It does not run memreduct-rs.exe as a smoke test: use test-rust-cli.ps1
    for that. stdin is not redirected, so interactive prompts would be visible
    (cargo test does not prompt for this project).

    --locked is always passed: the script never rewrites rust\Cargo.lock.
    Pass -UseInheritedToolchain to use the calling shell's Rust/MSVC
    environment; -Offline adds --offline.
#>
[CmdletBinding()]
param(
    [string]$OutputDirectory = (Join-Path $env:TEMP 'memreduct-rs-tests'),
    [ValidateSet('x64', 'arm64')][string]$Architecture = 'x64',
    [switch]$Gui,

    [string]$ToolchainRoot = (Join-Path $env:LOCALAPPDATA 'MemReductToolchain'),

    [switch]$UseInheritedToolchain,

    [switch]$Offline
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if (Test-Path variable:PSNativeCommandUseErrorActionPreference) {
    $PSNativeCommandUseErrorActionPreference = $false
}

$repoRoot = Split-Path -Parent $PSScriptRoot
. (Join-Path $PSScriptRoot 'rust-preview-artifacts.ps1')
$rustDir = Join-Path $repoRoot 'rust'
$manifest = Join-Path $rustDir 'Cargo.toml'
$lockPath = Join-Path $rustDir 'Cargo.lock'
$target = Get-MrRustTarget $Architecture
if ([string][Runtime.InteropServices.RuntimeInformation]::OSArchitecture -ine $Architecture) {
    throw "Native $Architecture test binaries require a matching Windows host."
}

if (-not (Test-Path -LiteralPath $manifest -PathType Leaf)) {
    throw "Rust manifest not found: $manifest"
}

function Get-MrFullPath {
    param([Parameter(Mandatory)][string]$Path, [Parameter(Mandatory)][string]$BaseDirectory)
    if ([System.IO.Path]::IsPathRooted($Path)) {
        return [System.IO.Path]::GetFullPath($Path)
    }
    return [System.IO.Path]::GetFullPath((Join-Path $BaseDirectory $Path))
}

function Get-MrFileSha256 {
    param([Parameter(Mandatory)][string]$Path)
    if (Test-Path -LiteralPath $Path -PathType Leaf) {
        return (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
    }
    return $null
}

$outputFull = Get-MrFullPath -Path $OutputDirectory -BaseDirectory (Get-Location).ProviderPath
$repoRootFull = [System.IO.Path]::GetFullPath($repoRoot)
$repoPrefix = if ($repoRootFull.EndsWith('\')) { $repoRootFull } else { $repoRootFull + '\' }
if ($outputFull.Equals($repoRootFull, [System.StringComparison]::OrdinalIgnoreCase) -or
    $outputFull.StartsWith($repoPrefix, [System.StringComparison]::OrdinalIgnoreCase)) {
    throw "OutputDirectory must be outside the repository (got $outputFull). Pass a directory under %TEMP% or similar."
}

New-Item -ItemType Directory -Path $outputFull -Force | Out-Null
$outputFull = (Resolve-Path -LiteralPath $outputFull).Path
$logDirectory = Join-Path $outputFull 'logs'
New-Item -ItemType Directory -Path $logDirectory -Force | Out-Null

$logPath = Join-Path $logDirectory 'test.log'
$metaPath = Join-Path $outputFull 'test-info.json'
$targetDir = Join-Path $outputFull 'target'

. (Join-Path $PSScriptRoot 'rust-env.ps1') -Architecture $Architecture -ToolchainRoot $ToolchainRoot -UseInheritedToolchain:$UseInheritedToolchain
$envInfo = Get-RustEnvInfo

$cargoArgs = [System.Collections.Generic.List[string]]::new()
$cargoArgs.Add('test')
$cargoArgs.Add('--manifest-path')
$cargoArgs.Add($manifest)
$cargoArgs.Add('--target')
$cargoArgs.Add($target)
$cargoArgs.Add('--locked')
if ($Offline) { $cargoArgs.Add('--offline') }
if ($Gui) { $cargoArgs.Add('--features'); $cargoArgs.Add('gui') }

$quotedArgs = @($cargoArgs | ForEach-Object {
        if ($_ -match '[\s"]') { '"' + ($_ -replace '"', '\"') + '"' } else { $_ }
    })
$commandLine = "$($envInfo.CargoExe) $($quotedArgs -join ' ')"

$env:CARGO_TARGET_DIR = $targetDir
if ($Offline) { $env:CARGO_NET_OFFLINE = 'true' }

$startedUtc = [DateTime]::UtcNow
$stopwatch = [System.Diagnostics.Stopwatch]::StartNew()
$header = @(
    '# Mem Reduct Rust test log',
    "# startedUtc: $($startedUtc.ToString('o'))",
    "# target: $target",
    "# command: $commandLine",
    "# working directory: $rustDir",
    "# CARGO_TARGET_DIR: $targetDir",
    ''
)
Set-Content -LiteralPath $logPath -Value $header -Encoding utf8

$exitCode = 1
Push-Location -LiteralPath $rustDir
try {
    & $envInfo.CargoExe @cargoArgs 2>&1 | ForEach-Object {
        $line = [string]$_
        Add-Content -LiteralPath $logPath -Value $line -Encoding utf8
        Write-Host $line
    }
    $exitCode = $LASTEXITCODE
}
finally {
    Pop-Location
    $stopwatch.Stop()
}

$success = ($exitCode -eq 0)
$metadata = [ordered]@{
    schema               = 'memreduct-rust-test/1'
    timestampUtc         = $startedUtc.ToString('o')
    finishedUtc          = [DateTime]::UtcNow.ToString('o')
    durationMs           = [long][math]::Round($stopwatch.Elapsed.TotalMilliseconds)
    success              = $success
    exitCode             = $exitCode
    target               = $target
    locked               = $true
    offline              = [bool]$Offline
    manifest             = $manifest
    cargoLock            = $lockPath
    cargoLockSha256      = Get-MrFileSha256 -Path $lockPath
    cargoTomlSha256      = Get-MrFileSha256 -Path $manifest
    rustToolchainPin     = $envInfo.RustToolchainPin
    rustToolchainSha256  = Get-MrFileSha256 -Path $envInfo.RustToolchainFile
    cargoTargetDir       = $targetDir
    log                  = $logPath
    command              = $commandLine
    arguments            = @($cargoArgs)
    toolchain            = [ordered]@{
        mode           = $envInfo.Mode
        useInherited   = $envInfo.UseInheritedToolchain
        rustc          = $envInfo.RustcVersionLine
        cargo          = $envInfo.CargoVersionLine
        cl             = $envInfo.ClVersionLine
        link           = $envInfo.LinkVersionLine
        rc             = $envInfo.RcVersionLine
        msvcVersion    = $envInfo.MsvcVersion
        sdkVersion     = $envInfo.SdkVersion
    }
}
Set-Content -LiteralPath $metaPath -Value ($metadata | ConvertTo-Json -Depth 8) -Encoding utf8

if ($success) {
    Write-Host ("Tests passed (cargo exit code 0).")
}
else {
    Write-Host ("Tests failed with exit code {0}." -f $exitCode)
}
Write-Host ("Log: {0}" -f $logPath)
Write-Host ("Metadata: {0}" -f $metaPath)
exit $exitCode
