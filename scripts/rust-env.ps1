#Requires -Version 7.0
<#
.SYNOPSIS
    Dot-source helper: prepares the Rust + MSVC + Windows SDK environment.

.DESCRIPTION
    Dot-source this file to configure the current PowerShell process:

        . .\scripts\rust-env.ps1
        . .\scripts\rust-env.ps1 -ToolchainRoot D:\MemReductToolchain
        . .\scripts\rust-env.ps1 -Architecture arm64
        . .\scripts\rust-env.ps1 -UseInheritedToolchain

    Portable mode (default) takes CARGO_HOME/RUSTUP_HOME from
    <ToolchainRoot>\rust, prepends the cargo bin, MSVC Hostx64\x64 and the
    SDK x64 bin directories to PATH, and sets INCLUDE/LIB from the newest
    MSVC and Windows SDK versions found under <ToolchainRoot>. The x64 host
    environment is used to compile Cargo build scripts and proc-macros even
    for an ARM64 target. With -Architecture arm64, the helper additionally
    sets CARGO_TARGET_AARCH64_PC_WINDOWS_MSVC_RUSTFLAGS so the ARM64 target
    link searches the ARM64 MSVC CRT and SDK import libraries.

    ARM64 cross-builds use the portable ARM64 CRT and SDK libraries. Native
    Windows ARM64 runners can use -UseInheritedToolchain with an ARM64
    PowerShell, Rust host and MSVC developer environment.

    -UseInheritedToolchain leaves PATH, INCLUDE, LIB, CARGO_HOME and
    RUSTUP_HOME untouched. cargo, rustc, cl, link and rc must already be
    resolvable - for example from vcvarsall.bat, a VS Developer prompt or
    ilammy/msvc-dev-cmd.

    Only the current process environment changes. Nothing is installed or
    downloaded (RUSTUP_AUTO_INSTALL=0), no environment dump is printed, and
    the channel pinned in rust/rust-toolchain.toml must match rustc.

    After dot-sourcing, Get-RustEnvInfo returns tool paths and versions.
#>
[CmdletBinding()]
param(
    [string]$ToolchainRoot = (Join-Path $env:LOCALAPPDATA 'MemReductToolchain'),
    [ValidateSet('x64', 'arm64')]
    [string]$Architecture = 'x64',
    [switch]$UseInheritedToolchain
)

function Get-MrRustProcessOutput {
    param(
        [Parameter(Mandatory)][string]$FilePath,
        [string[]]$Arguments = @()
    )

    $text = (& $FilePath @Arguments 2>&1 | Out-String)
    return [pscustomobject]@{
        Text     = [string]$text
        ExitCode = $LASTEXITCODE
    }
}

$__mrRustCargoHome = $null
$__mrRustRustupHome = $null
$__mrRustMsvcDir = $null
$__mrRustMsvcVersion = $null
$__mrRustSdkVersion = $null
$__mrRustSdkC = $null
$__mrRustSdkArch = $null
$__mrRustArmLibraries = @()
$__mrRustExe = @{}
$__mrRustPin = $null
$__mrRustPinPath = Join-Path (Split-Path -Parent $PSScriptRoot) 'rust\rust-toolchain.toml'

if ($UseInheritedToolchain) {
    if ($Architecture -eq 'arm64' -and [Runtime.InteropServices.RuntimeInformation]::ProcessArchitecture -ne 'Arm64') {
        throw 'Inherited ARM64 tools require a native ARM64 PowerShell process. Use the portable toolchain for cross-builds from x64.'
    }
    foreach ($name in @('cargo', 'rustc', 'cl', 'link', 'rc')) {
        $command = Get-Command -Name "$name.exe" -CommandType Application -ErrorAction SilentlyContinue |
            Select-Object -First 1
        if ($null -eq $command) {
            throw "$name.exe was not found in PATH. Initialize the MSVC developer environment and the Rust toolchain first, or omit -UseInheritedToolchain."
        }
        $__mrRustExe[$name] = $command.Source
    }
    $__mrRustMsvcVersion = $env:VCToolsVersion
    $__mrRustSdkVersion = ([string]$env:WindowsSDKVersion).TrimEnd('\')
    Write-Host '[rust-env] using inherited cargo/rustc/MSVC/SDK from PATH and the current environment'
}
else {
    if ([string]::IsNullOrWhiteSpace($ToolchainRoot)) {
        throw '-ToolchainRoot is empty and LOCALAPPDATA is not set.'
    }

    $__mrRustCargoHome = Join-Path $ToolchainRoot 'rust\cargo'
    $__mrRustRustupHome = Join-Path $ToolchainRoot 'rust\rustup'
    $__mrRustCargoBin = Join-Path $__mrRustCargoHome 'bin'

    $msvcRoot = Join-Path $ToolchainRoot 'msvc\VC\Tools\MSVC'
    if (-not (Test-Path -LiteralPath $msvcRoot -PathType Container)) {
        throw "MSVC root not found: $msvcRoot. Pass -ToolchainRoot or -UseInheritedToolchain."
    }
    $msvcVersionDir = Get-ChildItem -LiteralPath $msvcRoot -Directory |
        Sort-Object { [version]$_.Name } -Descending | Select-Object -First 1
    if ($null -eq $msvcVersionDir) { throw "No MSVC version directory found under $msvcRoot" }
    $__mrRustMsvcDir = $msvcVersionDir.FullName
    $__mrRustMsvcVersion = $msvcVersionDir.Name

    $__mrRustSdkC = Join-Path $ToolchainRoot 'microsoft.windows.sdk.cpp\c'
    # Cargo and build scripts run as x64 host binaries even for an arm64
    # target, so the host environment keeps using the x64 libraries. The
    # ARM64 libraries are passed to Rust target links with -L native below.
    $__mrRustSdkArch = Join-Path $ToolchainRoot 'microsoft.windows.sdk.cpp.x64\c'
    $sdkIncludeRoot = Join-Path $__mrRustSdkC 'Include'
    if (-not (Test-Path -LiteralPath $sdkIncludeRoot -PathType Container)) {
        throw "Windows SDK headers not found: $sdkIncludeRoot. Pass -ToolchainRoot or -UseInheritedToolchain."
    }
    $sdkVersionDir = Get-ChildItem -LiteralPath $sdkIncludeRoot -Directory |
        Sort-Object { [version]$_.Name } -Descending | Select-Object -First 1
    if ($null -eq $sdkVersionDir) { throw "No Windows SDK version found under $sdkIncludeRoot" }
    $__mrRustSdkVersion = $sdkVersionDir.Name

    $msvcBin = Join-Path $__mrRustMsvcDir 'bin\Hostx64\x64'
    $sdkBin = Join-Path $__mrRustSdkC "bin\$__mrRustSdkVersion\x64"
    $include = @(
        (Join-Path $__mrRustMsvcDir 'include'),
        (Join-Path $__mrRustSdkC "Include\$__mrRustSdkVersion\ucrt"),
        (Join-Path $__mrRustSdkC "Include\$__mrRustSdkVersion\um"),
        (Join-Path $__mrRustSdkC "Include\$__mrRustSdkVersion\shared")
    ) -join ';'
    $msvcLib = Join-Path $__mrRustMsvcDir 'lib\x64'
    $sdkUcrtLib = Join-Path $__mrRustSdkArch 'ucrt\x64'
    $sdkUmLib = Join-Path $__mrRustSdkArch 'um\x64'
    $lib = @($msvcLib, $sdkUcrtLib, $sdkUmLib) -join ';'

    foreach ($directory in @($__mrRustCargoBin, $msvcBin, $sdkBin, (Join-Path $__mrRustMsvcDir 'include'), $msvcLib, (Join-Path $__mrRustSdkC "Include\$__mrRustSdkVersion\ucrt"), (Join-Path $__mrRustSdkC "Include\$__mrRustSdkVersion\um"), (Join-Path $__mrRustSdkC "Include\$__mrRustSdkVersion\shared"), $sdkUcrtLib, $sdkUmLib)) {
        if (-not (Test-Path -LiteralPath $directory -PathType Container)) {
            throw "Required portable toolchain directory not found: $directory. Pass -ToolchainRoot or -UseInheritedToolchain."
        }
    }

    if ($Architecture -eq 'arm64') {
        $armMsvcLib = Join-Path $__mrRustMsvcDir 'lib\arm64'
        $armSdkArch = Join-Path $ToolchainRoot 'microsoft.windows.sdk.cpp.arm64\c'
        $armUcrtLib = Join-Path $armSdkArch 'ucrt\arm64'
        $armUmLib = Join-Path $armSdkArch 'um\arm64'
        foreach ($directory in @($armMsvcLib, $armUcrtLib, $armUmLib)) {
            if (-not (Test-Path -LiteralPath $directory -PathType Container)) {
                throw "ARM64 library directory not found: $directory. The portable toolchain needs the ARM64 MSVC CRT and Windows SDK libraries."
            }
        }
        $__mrRustArmLibraries = @($armMsvcLib, $armUcrtLib, $armUmLib)
        # Only the aarch64 target sees these paths; the x64 host link of
        # build.rs / proc-macros continues to use LIB above.
        $env:CARGO_TARGET_AARCH64_PC_WINDOWS_MSVC_RUSTFLAGS = "-L native=$armMsvcLib -L native=$armUcrtLib -L native=$armUmLib"
    }

    $env:CARGO_HOME = $__mrRustCargoHome
    $env:RUSTUP_HOME = $__mrRustRustupHome
    $env:INCLUDE = $include
    $env:LIB = $lib
    $env:PATH = (@($__mrRustCargoBin, $msvcBin, $sdkBin) -join ';') + ';' + $env:PATH

    $__mrRustExe['cargo'] = Join-Path $__mrRustCargoBin 'cargo.exe'
    $__mrRustExe['rustc'] = Join-Path $__mrRustCargoBin 'rustc.exe'
    $__mrRustExe['cl'] = Join-Path $msvcBin 'cl.exe'
    $__mrRustExe['link'] = Join-Path $msvcBin 'link.exe'
    $__mrRustExe['rc'] = Join-Path $sdkBin 'rc.exe'
}

foreach ($name in @('cargo', 'rustc', 'cl', 'link', 'rc')) {
    if (-not (Test-Path -LiteralPath $__mrRustExe[$name] -PathType Leaf)) {
        throw "$name executable not found: $($__mrRustExe[$name])"
    }
}

# Never let rustup start a download on its own.
$env:RUSTUP_AUTO_INSTALL = '0'

$cargoResult = Get-MrRustProcessOutput -FilePath $__mrRustExe['cargo'] -Arguments @('--version')
$cargoFirstLine = @($cargoResult.Text -split "`r?`n" | Where-Object { $_.Trim() }) | Select-Object -First 1
if ($cargoResult.ExitCode -ne 0 -or $null -eq $cargoFirstLine -or $cargoFirstLine -notmatch '^cargo\s+(\S+)') {
    throw "cargo --version failed (exit $($cargoResult.ExitCode)): $($cargoResult.Text.Trim())"
}
$__mrRustCargoVersion = $Matches[1]

$rustcResult = Get-MrRustProcessOutput -FilePath $__mrRustExe['rustc'] -Arguments @('--version')
$rustcFirstLine = @($rustcResult.Text -split "`r?`n" | Where-Object { $_.Trim() }) | Select-Object -First 1
if ($rustcResult.ExitCode -ne 0 -or $null -eq $rustcFirstLine -or $rustcFirstLine -notmatch '^rustc\s+(\S+)') {
    throw "rustc --version failed (exit $($rustcResult.ExitCode)): $($rustcResult.Text.Trim())"
}
$__mrRustRustcVersion = $Matches[1]

# cl.exe prints its banner and exits 0 when called without arguments.
$clResult = Get-MrRustProcessOutput -FilePath $__mrRustExe['cl']
$clBanner = @($clResult.Text -split "`r?`n" | Where-Object { $_ -match 'Optimizing Compiler Version' })
if ($clBanner.Count -eq 0) {
    throw "cl.exe did not print a compiler version banner (exit $($clResult.ExitCode))."
}
$__mrRustClLine = $clBanner[0].Trim()
$__mrRustClVersion = if ($__mrRustClLine -match 'Version\s+([0-9][0-9.]*)') { $Matches[1] } else { $__mrRustClLine }

# link.exe returns 1100 without inputs, so judge it by the banner, not the exit code.
$linkResult = Get-MrRustProcessOutput -FilePath $__mrRustExe['link']
$linkBanner = @($linkResult.Text -split "`r?`n" | Where-Object { $_ -match 'Incremental Linker Version' })
if ($linkBanner.Count -eq 0) {
    throw "link.exe did not print a linker version banner (exit $($linkResult.ExitCode))."
}
$__mrRustLinkLine = $linkBanner[0].Trim()
$__mrRustLinkVersion = if ($__mrRustLinkLine -match 'Version\s+([0-9][0-9.]*)') { $Matches[1] } else { $__mrRustLinkLine }

# rc.exe is silent without arguments; /? prints its banner and exits 0.
$rcResult = Get-MrRustProcessOutput -FilePath $__mrRustExe['rc'] -Arguments @('/?')
$rcBanner = @($rcResult.Text -split "`r?`n" | Where-Object { $_ -match 'Resource Compiler Version' })
if ($rcBanner.Count -eq 0) {
    throw "rc.exe did not print a resource compiler version banner (exit $($rcResult.ExitCode))."
}
$__mrRustRcLine = $rcBanner[0].Trim()
$__mrRustRcVersion = if ($__mrRustRcLine -match 'Version\s+([0-9][0-9.]*)') { $Matches[1] } else { $__mrRustRcLine }

if (Test-Path -LiteralPath $__mrRustPinPath -PathType Leaf) {
    $pinText = Get-Content -LiteralPath $__mrRustPinPath -Raw
    if ($pinText -match '(?m)^\s*channel\s*=\s*"([^"]+)"') { $__mrRustPin = $Matches[1] }
    if ($null -ne $__mrRustPin -and $__mrRustPin -match '^\d+\.\d+\.\d+$' -and $__mrRustRustcVersion -ne $__mrRustPin) {
        throw "rustc $__mrRustRustcVersion does not match the pinned rust-toolchain.toml channel $__mrRustPin. Install/use the pinned toolchain instead of a different one."
    }
}
else {
    Write-Warning "rust/rust-toolchain.toml not found at $__mrRustPinPath; the Rust version pin was not checked."
}

$__mrRustMode = if ($UseInheritedToolchain) { 'inherited' } else { 'portable' }

Write-Host ("[rust-env] mode={0}; rustc {1}; cargo {2}" -f $__mrRustMode, $__mrRustRustcVersion, $__mrRustCargoVersion)
Write-Host ("[rust-env] target architecture: {0}" -f $Architecture)
Write-Host ("[rust-env] cl {0}; link {1}; rc {2}" -f $__mrRustClVersion, $__mrRustLinkVersion, $__mrRustRcVersion)
if (-not $UseInheritedToolchain) {
    Write-Host ("[rust-env] MSVC {0}; SDK {1}; toolchain root {2}" -f $__mrRustMsvcVersion, $__mrRustSdkVersion, $ToolchainRoot)
}
if ($__mrRustPin) {
    Write-Host ("[rust-env] rust-toolchain.toml channel {0} matches rustc" -f $__mrRustPin)
}

if ($UseInheritedToolchain) {
    $hostTarget = if ($Architecture -eq 'arm64') { 'aarch64-pc-windows-msvc' } else { 'x86_64-pc-windows-msvc' }
    $hostDetails = Get-MrRustProcessOutput -FilePath $__mrRustExe['rustc'] -Arguments @('-vV')
    if ($hostDetails.ExitCode -ne 0 -or $hostDetails.Text -notmatch "(?m)^host: $hostTarget\s*$") {
        throw "Inherited rustc host does not match $hostTarget"
    }
}

$global:MemReductRustEnv = [pscustomobject]@{
    Mode                 = $__mrRustMode
    Architecture         = $Architecture
    ToolchainRoot        = $ToolchainRoot
    UseInheritedToolchain = [bool]$UseInheritedToolchain
    CargoHome            = $env:CARGO_HOME
    RustupHome           = $env:RUSTUP_HOME
    CargoExe             = $__mrRustExe['cargo']
    RustcExe             = $__mrRustExe['rustc']
    ClExe                = $__mrRustExe['cl']
    LinkExe              = $__mrRustExe['link']
    RcExe                = $__mrRustExe['rc']
    CargoVersion         = $__mrRustCargoVersion
    CargoVersionLine     = $cargoFirstLine
    RustcVersion         = $__mrRustRustcVersion
    RustcVersionLine     = $rustcFirstLine
    ClVersion            = $__mrRustClVersion
    ClVersionLine        = $__mrRustClLine
    LinkVersion          = $__mrRustLinkVersion
    LinkVersionLine      = $__mrRustLinkLine
    RcVersion            = $__mrRustRcVersion
    RcVersionLine        = $__mrRustRcLine
    MsvcVersion          = $__mrRustMsvcVersion
    SdkVersion           = $__mrRustSdkVersion
    ArmLibraryPaths      = $__mrRustArmLibraries
    RustToolchainPin     = $__mrRustPin
    RustToolchainFile    = if (Test-Path -LiteralPath $__mrRustPinPath -PathType Leaf) { $__mrRustPinPath } else { $null }
}

function Get-RustEnvInfo {
    if ($null -eq $global:MemReductRustEnv) {
        throw 'Rust environment is not initialized. Dot-source scripts/rust-env.ps1 first.'
    }
    return $global:MemReductRustEnv
}
