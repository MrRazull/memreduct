#Requires -Version 7.0
<#
.SYNOPSIS
    Builds the Mem Reduct Rust CLI pilot or the G2.0 GUI host with the
    portable MSVC/Rust toolchain.

.DESCRIPTION
    Runs `cargo build --locked` for x86_64-pc-windows-msvc (default) or
    aarch64-pc-windows-msvc (-Architecture arm64) from outside the source
    tree, copies the resulting binary to <OutputDirectory>\memreduct-rs.exe
    (default) or <OutputDirectory>\memreduct-rs-gui.exe (-Component gui), and
    records the exact command, tool versions, SHA-256 and size in
    <OutputDirectory>\build-info.json.

    Defaults:
      -Profile Release                    -> cargo build --locked --release
      -Profile Debug                      -> cargo build --locked --profile dev
      -OutputDirectory %TEMP%\memreduct-rs
                                         (arm64 default: %TEMP%\memreduct-rs-arm64)
      -Component cli                   -> --bin memreduct-rs
      -Component gui                   -> --bin memreduct-rs-gui --features gui
                                         (default OutputDirectory:
                                          %TEMP%\memreduct-rs-gui, arm64:
                                          %TEMP%\memreduct-rs-gui-arm64)
      -Component gui -Bench            -> --features gui,bench as a separate
                                          memreduct-rs-gui-bench.exe under
                                          %TEMP%\memreduct-rs-gui-bench
                                          (bench-only ready-event/self-log hooks;
                                          never packaged)
      -ToolchainRoot %LOCALAPPDATA%\MemReductToolchain
    CARGO_TARGET_DIR is always <OutputDirectory>\target. The repository is
    never used as a target directory, and -OutputDirectory inside the
    repository is rejected.

    --locked is always passed: the script never rewrites rust\Cargo.lock.
    The script never runs the produced executable and never requests UAC.

    Pass -UseInheritedToolchain to use cargo/rustc/cl/link/rc and the
    MSVC/SDK environment already present in the calling shell. Pass -Offline
    to add --offline (no registry access).

    ARM64 is a cross-build only here: it proves compilation and linking, but
    running the result requires a native ARM64 Windows machine. The portable
    toolchain needs the ARM64 MSVC CRT/SDK libraries; see reports/g1-arm64.md.

    Exit code: 0 on success; the cargo exit code (usually 101) on failure.
#>
[CmdletBinding()]
param(
    [ValidateSet('Release', 'Debug')]
    [string]$Profile = 'Release',

    [ValidateSet('x64', 'arm64')]
    [string]$Architecture = 'x64',

    [ValidateSet('cli', 'gui')]
    [string]$Component = 'cli',

    # Build the benchmark-instrumented GUI (features "gui,bench") as a separate
    # memreduct-rs-gui-bench.exe. Never used for the normal GUI or package.
    [switch]$Bench,

    [string]$OutputDirectory,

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
. (Join-Path $PSScriptRoot 'memreduct-paths.ps1')
. (Join-Path $PSScriptRoot 'rust-preview-artifacts.ps1')
$rustDir = Join-Path $repoRoot 'rust'
$manifest = Join-Path $rustDir 'Cargo.toml'
$lockPath = Join-Path $rustDir 'Cargo.lock'
$target = Get-MrRustTarget $Architecture
if ($Bench -and $Component -ne 'gui') {
    throw '-Bench requires -Component gui (the benchmark build has features gui,bench).'
}
if ([string]::IsNullOrEmpty($OutputDirectory)) {
    $benchLeaf = if ($Bench) { '-bench' } else { '' }
    $defaultLeaf = switch ("$Component-$Architecture$benchLeaf") {
        'cli-x64' { 'memreduct-rs' }
        'cli-arm64' { 'memreduct-rs-arm64' }
        'gui-x64' { 'memreduct-rs-gui' }
        'gui-arm64' { 'memreduct-rs-gui-arm64' }
        'gui-x64-bench' { 'memreduct-rs-gui-bench' }
        'gui-arm64-bench' { 'memreduct-rs-gui-bench-arm64' }
    }
    $OutputDirectory = Join-Path $env:TEMP $defaultLeaf
}
$isGui = ($Component -eq 'gui')
$cargoBinaryName = if ($isGui) { 'memreduct-rs-gui.exe' } else { 'memreduct-rs.exe' }
$binaryName = if ($isGui -and $Bench) { 'memreduct-rs-gui-bench.exe' } else { $cargoBinaryName }
$cargoProfile = if ($Profile -eq 'Release') { 'release' } else { 'dev' }
# Cargo names the output directory after the built-in profile's historical
# directory: the "dev" profile still writes into target\<triple>\debug.
$artifactProfileDir = if ($Profile -eq 'Release') { 'release' } else { 'debug' }

if (-not (Test-Path -LiteralPath $manifest -PathType Leaf)) {
    throw "Rust manifest not found: $manifest"
}
foreach ($variable in @('RUSTFLAGS', 'CARGO_ENCODED_RUSTFLAGS')) {
    if (Test-Path -LiteralPath "Env:$variable") {
        throw "Clear $variable for this locked build so Cargo uses the declared release flags."
    }
}

# Resolve -OutputDirectory against the caller's current location, not against
# the script or the rust manifest directory.
$outputFull = Get-MrCanonicalPath $OutputDirectory
$repoRootFull = Get-MrCanonicalPath $repoRoot
if ($outputFull.Equals($repoRootFull, [StringComparison]::OrdinalIgnoreCase) -or
    (Test-MrChildPath -Path $outputFull -Root $repoRootFull)) {
    throw "OutputDirectory must be outside the repository (got $outputFull). Pass a directory under %TEMP% or similar."
}

New-Item -ItemType Directory -Path $outputFull -Force | Out-Null
$outputFull = (Resolve-Path -LiteralPath $outputFull).Path
$logDirectory = Join-Path $outputFull 'logs'
New-Item -ItemType Directory -Path $logDirectory -Force | Out-Null

$logName = if ($isGui -and $Bench) {
    "build-gui-bench-{0}.log" -f $Profile.ToLowerInvariant()
}
elseif ($isGui) {
    "build-gui-{0}.log" -f $Profile.ToLowerInvariant()
}
else {
    "build-{0}.log" -f $Profile.ToLowerInvariant()
}
$logPath = Join-Path $logDirectory $logName
$metaPath = Join-Path $outputFull 'build-info.json'
$targetDir = Join-Path $outputFull 'target'
$artifactPath = Join-Path $targetDir ("{0}\{1}\{2}" -f $target, $artifactProfileDir, $cargoBinaryName)
$finalExe = Join-Path $outputFull $binaryName
$pdbName = [IO.Path]::GetFileNameWithoutExtension($cargoBinaryName).Replace('-', '_') + '.pdb'
$sourcePdb = Join-Path (Split-Path -Parent $artifactPath) $pdbName
$finalPdb = Join-Path $outputFull $pdbName
$sourceHash = Get-MrSourceHash @(Get-MrRustSources $repoRoot)

# Load the environment after the path checks so a bad -OutputDirectory cannot
# leave variables behind. Dot-sourcing sets CARGO_HOME/RUSTUP_HOME/PATH/etc.
. (Join-Path $PSScriptRoot 'rust-env.ps1') -ToolchainRoot $ToolchainRoot -Architecture $Architecture -UseInheritedToolchain:$UseInheritedToolchain
$envInfo = Get-RustEnvInfo

# The MSVC link.exe embedded a timestamp and PDB identity by default, so two
# clean builds of the same sources produced different hashes. /Brepro makes
# the linked image content-addressable; keep the per-target ARM64 -L paths
# that rust-env.ps1 added.
$rustflagsVariable = if ($Architecture -eq 'arm64') {
    'CARGO_TARGET_AARCH64_PC_WINDOWS_MSVC_RUSTFLAGS'
}
else {
    'CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS'
}
$buildFlags = @('-C', 'link-arg=/Brepro')
if ($envInfo.ArmLibraryPaths.Count -gt 0) {
    foreach ($path in $envInfo.ArmLibraryPaths) { $buildFlags += '-L', "native=$path" }
}
else {
    $targetFlags = [Environment]::GetEnvironmentVariable($rustflagsVariable, 'Process')
    if ($targetFlags) { $buildFlags = @($targetFlags -split '\s+' | Where-Object { $_ }) + $buildFlags }
}
if ($Profile -eq 'Release') {
    $buildFlags += '-C', 'control-flow-guard=yes', '-C', 'target-feature=+crt-static', '-C', 'debuginfo=line-tables-only'
}

$cargoArgs = [System.Collections.Generic.List[string]]::new()
$cargoArgs.Add('build')
$cargoArgs.Add('--manifest-path')
$cargoArgs.Add($manifest)
$cargoArgs.Add('--target')
$cargoArgs.Add($target)
$cargoArgs.Add('--locked')
if ($isGui) {
    $cargoArgs.Add('--features')
    $cargoArgs.Add($(if ($Bench) { 'gui,bench' } else { 'gui' }))
    $cargoArgs.Add('--bin')
    $cargoArgs.Add('memreduct-rs-gui')
}
else {
    # Explicitly build only the CLI target: the GUI binary has
    # `required-features = ["gui"]` and must not creep into the CLI build.
    $cargoArgs.Add('--bin')
    $cargoArgs.Add('memreduct-rs')
}
if ($Profile -eq 'Release') {
    $cargoArgs.Add('--release')
}
else {
    $cargoArgs.Add('--profile')
    $cargoArgs.Add('dev')
}
if ($Offline) { $cargoArgs.Add('--offline') }

$quotedArgs = @($cargoArgs | ForEach-Object {
        if ($_ -match '[\s"]') { '"' + ($_ -replace '"', '\"') + '"' } else { $_ }
    })
$commandLine = "$($envInfo.CargoExe) $($quotedArgs -join ' ')"

$env:CARGO_TARGET_DIR = $targetDir
if ($Offline) { $env:CARGO_NET_OFFLINE = 'true' }

# Do not leave a stale executable from an earlier successful build next to a
# failed one. Only the script-owned artifact in OutputDirectory is removed.
foreach ($file in @($finalExe, $finalPdb, $metaPath)) {
    if (Test-Path -LiteralPath $file -PathType Leaf) { Remove-Item -LiteralPath $file -Force }
}

$startedUtc = [DateTime]::UtcNow
$stopwatch = [System.Diagnostics.Stopwatch]::StartNew()
$header = @(
    '# Mem Reduct Rust build log',
    "# startedUtc: $($startedUtc.ToString('o'))",
    "# component: $Component",
    "# profile: $Profile (cargo profile $cargoProfile)",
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
    $env:CARGO_ENCODED_RUSTFLAGS = $buildFlags -join [char]0x1f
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
    Remove-Item -LiteralPath Env:CARGO_ENCODED_RUSTFLAGS -ErrorAction SilentlyContinue
}

$success = ($exitCode -eq 0)
$artifact = $null
$symbols = $null
$featureList = @(if ($isGui) { 'gui' }; if ($Bench) { 'bench' })
if ($success -and $sourceHash -cne (Get-MrSourceHash @(Get-MrRustSources $repoRoot))) {
    $success = $false
    $exitCode = 1
    Write-Host 'ERROR: Rust sources changed while Cargo was building.'
}
if ($success -and $Profile -eq 'Release' -and -not (Test-Path -LiteralPath $sourcePdb -PathType Leaf)) {
    $success = $false
    $exitCode = 1
    Write-Host "ERROR: Release symbols were not emitted: $sourcePdb"
}
if ($success -and -not (Test-Path -LiteralPath $artifactPath -PathType Leaf)) {
    $success = $false
    $exitCode = 1
    $missingMessage = "cargo reported success but the expected binary is missing: $artifactPath"
    Add-Content -LiteralPath $logPath -Value $missingMessage -Encoding utf8
    Write-Host "ERROR: $missingMessage"
}
if ($success) {
    Copy-Item -LiteralPath $artifactPath -Destination $finalExe -Force
    $sourceSha = Get-MrSha256 -Path $artifactPath
    $finalSha = Get-MrSha256 -Path $finalExe
    if ($sourceSha -ne $finalSha) {
        $success = $false
        $exitCode = 1
        Add-Content -LiteralPath $logPath -Value 'ERROR: copied artifact hash differs from the cargo output.' -Encoding utf8
        Write-Host 'ERROR: copied artifact hash differs from the cargo output.'
    }
    else {
        $item = Get-Item -LiteralPath $finalExe
        $artifact = [ordered]@{
            path         = $finalExe
            sha256       = $finalSha
            sizeBytes    = $item.Length
            sourcePath   = $artifactPath
            sourceSha256 = $sourceSha
        }
        if ($Profile -eq 'Release') {
            Copy-Item -LiteralPath $sourcePdb -Destination $finalPdb
            $symbols = [ordered]@{
                path = $finalPdb
                sha256 = Get-MrSha256 $finalPdb
                sizeBytes = (Get-Item -LiteralPath $finalPdb).Length
            }
        }
    }
}

$metadata = [ordered]@{
    schema            = 'memreduct-rust-build/2'
    timestampUtc      = $startedUtc.ToString('o')
    finishedUtc       = [DateTime]::UtcNow.ToString('o')
    durationMs        = [long][math]::Round($stopwatch.Elapsed.TotalMilliseconds)
    success           = $success
    exitCode          = $exitCode
    component         = $Component
    binary            = $binaryName
    features          = $featureList
    profile           = $Profile
    cargoProfile      = $cargoProfile
    artifactProfileDir = $artifactProfileDir
    target            = $target
    architecture      = $Architecture
    locked            = $true
    offline           = [bool]$Offline
    manifest          = $manifest
    cargoLock         = $lockPath
    cargoLockSha256   = Get-MrSha256 -Path $lockPath
    cargoTomlSha256   = Get-MrSha256 -Path $manifest
    sourceSha256      = $sourceHash
    rustToolchainPin  = $envInfo.RustToolchainPin
    rustToolchainSha256 = Get-MrSha256 -Path $envInfo.RustToolchainFile
    cargoTargetDir    = $targetDir
    outputDirectory   = $outputFull
    outputExe         = if ($artifact) { $artifact.path } else { $null }
    log               = $logPath
    command           = $commandLine
    arguments         = @($cargoArgs)
    buildFlags        = $buildFlags
    artifact          = $artifact
    symbols           = $symbols
    toolchain         = [ordered]@{
        mode                = $envInfo.Mode
        architecture        = $envInfo.Architecture
        useInherited        = $envInfo.UseInheritedToolchain
        toolchainRoot       = $envInfo.ToolchainRoot
        cargoHome           = $envInfo.CargoHome
        rustupHome          = $envInfo.RustupHome
        cargoExe            = $envInfo.CargoExe
        rustcExe            = $envInfo.RustcExe
        clExe               = $envInfo.ClExe
        linkExe             = $envInfo.LinkExe
        rcExe               = $envInfo.RcExe
        rustc               = $envInfo.RustcVersionLine
        cargo               = $envInfo.CargoVersionLine
        cl                  = $envInfo.ClVersionLine
        link                = $envInfo.LinkVersionLine
        rc                  = $envInfo.RcVersionLine
        msvcVersion         = $envInfo.MsvcVersion
        sdkVersion          = $envInfo.SdkVersion
        rustToolchainPin    = $envInfo.RustToolchainPin
    }
}
Set-Content -LiteralPath $metaPath -Value ($metadata | ConvertTo-Json -Depth 8) -Encoding utf8

if ($success) {
    Write-Host ("Built: {0} ({1} bytes)" -f $artifact.path, $artifact.sizeBytes)
    Write-Host ("SHA256: {0}" -f $artifact.sha256)
    Write-Host ("Log: {0}" -f $logPath)
    Write-Host ("Metadata: {0}" -f $metaPath)
    exit 0
}

Write-Host ("Build failed with exit code {0}." -f $exitCode)
Write-Host ("Log: {0}" -f $logPath)
Write-Host ("Metadata: {0}" -f $metaPath)
exit $exitCode
