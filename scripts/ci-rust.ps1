#Requires -Version 7.0
<#
.SYNOPSIS
    Runs the local and hosted Windows preview checks.

.DESCRIPTION
    Native runs test both feature sets, the CLI, FakeBackend GUI and desktop GUI.
    -CrossBuild links both test suites and inspects a package for a different
    architecture without starting target binaries. -OldExe adds a TEMP-only rollback exercise
    with an existing C reference. -OldPortablePath and -RollbackProfilePath
    rehearse a full C portable cutover using the new Rust application ZIP.
#>
[CmdletBinding()]
param(
    [ValidateSet('x64', 'arm64')][string]$Architecture = 'x64',
    [switch]$Offline,
    [switch]$UseInheritedToolchain,
    [switch]$CrossBuild,
    [switch]$SkipPackage,
    [string]$ToolchainRoot = (Join-Path $env:LOCALAPPDATA 'MemReductToolchain'),
    [string]$BuildDirectory,
    [string]$PackageDirectory,
    [string]$OldExe,
    [string]$OldPortablePath,
    [string]$RollbackProfilePath
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'memreduct-paths.ps1')

$temp = Get-MrCanonicalPath ([IO.Path]::GetTempPath())
$hostArchitecture = [string][Runtime.InteropServices.RuntimeInformation]::OSArchitecture
if (-not $CrossBuild -and $hostArchitecture -ine $Architecture) {
    throw "Native $Architecture tests require a matching host. Pass -CrossBuild for PE and package checks only."
}
if ([bool]$OldPortablePath -ne [bool]$RollbackProfilePath) {
    throw '-OldPortablePath and -RollbackProfilePath must be supplied together.'
}
if ($OldExe -and $OldPortablePath) { throw 'Choose -OldExe or -OldPortablePath for rollback.' }
if ($CrossBuild -and ($OldExe -or $OldPortablePath)) { throw 'Rollback requires a same-architecture package.' }
if ($SkipPackage -and $OldPortablePath) { throw 'Portable rollback requires the app ZIP produced by packaging.' }
$suffix = if ($Architecture -eq 'arm64') { '-arm64' } else { '' }
if ($BuildDirectory) {
    $root = Get-MrCanonicalPath $BuildDirectory
    if (-not (Test-MrChildPath -Path $root -Root $temp)) { throw 'BuildDirectory must be under OS temp' }
    $cliDirectory = Join-Path $root 'cli'
    $guiDirectory = Join-Path $root 'gui'
    $testDirectory = Join-Path $root 'tests'
}
else {
    $cliDirectory = Join-Path $temp "memreduct-rs$suffix"
    $guiDirectory = Join-Path $temp "memreduct-rs-gui$suffix"
    $testDirectory = Join-Path $temp "memreduct-rs-ci-tests$suffix"
}

if (-not $PackageDirectory) { $PackageDirectory = Join-Path $temp "memreduct-rs-preview-package-ci$suffix" }
$pkgRoot = Get-MrCanonicalPath $PackageDirectory
if (-not (Test-MrChildPath -Path $pkgRoot -Root $temp)) { throw 'PackageDirectory must be under OS temp' }
foreach ($directory in @($cliDirectory, $guiDirectory, (Join-Path $testDirectory 'default'), (Join-Path $testDirectory 'gui'))) {
    foreach ($path in @($directory, (Join-Path $directory 'logs'), (Join-Path $directory 'target'))) {
        if (-not (Test-MrChildPath -Path (Get-MrCanonicalPath $path) -Root $temp)) {
            throw "CI output directory escaped OS temp: $path"
        }
    }
}
New-Item -ItemType Directory -Path $pkgRoot -Force | Out-Null
$common = @{
    Architecture = $Architecture
    ToolchainRoot = $ToolchainRoot
    Offline = $Offline
    UseInheritedToolchain = $UseInheritedToolchain
}
$cli = Join-Path $cliDirectory 'memreduct-rs.exe'
$gui = Join-Path $guiDirectory 'memreduct-rs-gui.exe'

function Assert-LastExit([string]$Name) {
    if ($LASTEXITCODE -ne 0) { throw "$Name failed with exit code $LASTEXITCODE" }
}

function Test-CrossLink {
    . (Join-Path $PSScriptRoot 'rust-preview-artifacts.ps1')
    . (Join-Path $PSScriptRoot 'rust-env.ps1') -Architecture $Architecture -ToolchainRoot $ToolchainRoot -UseInheritedToolchain:$UseInheritedToolchain
    $target = Get-MrRustTarget $Architecture
    $cargo = (Get-RustEnvInfo).CargoExe
    $results = [Collections.Generic.List[object]]::new()
    Push-Location -LiteralPath (Join-Path $PSScriptRoot '../rust')
    try {
        foreach ($suite in 'default', 'gui') {
            $directory = Join-Path $testDirectory $suite
            $null = New-Item -ItemType Directory -Force -Path $directory
            $options = @('test', '--no-run', '--locked', '--target', $target,
                '--target-dir', (Join-Path $directory 'target'), '--message-format=json-render-diagnostics')
            if ($Offline) { $options += '--offline' }
            $expected = @('memreduct_core', 'memreduct-rs')
            if ($suite -eq 'gui') { $options += @('--features', 'gui'); $expected += 'memreduct-rs-gui' }
            $messages = & $cargo @options
            Assert-LastExit "Cross-link $suite"
            $actual = @()
            foreach ($line in $messages) {
                $item = $line | ConvertFrom-Json
                if ($item.reason -ne 'compiler-artifact' -or !$item.profile.test -or !$item.executable) { continue }
                $pe = Get-MrPeHeader $item.executable
                if ($pe.architecture -cne $Architecture) { throw "Wrong test architecture for $($item.target.name)" }
                $actual += $item.target.name
                $results.Add([ordered]@{
                    suite=$suite; target=$item.target.name; machine=$pe.machine
                    sha256=Get-MrSha256 $item.executable; executed=$false
                })
            }
            if (Compare-Object $expected $actual -CaseSensitive) {
                throw "Incorrect test target set for $suite ($($actual -join ', '))"
            }
            Write-Host "PASS cross-linked $suite ($($actual.Count) $Architecture test images, no execution)"
        }
    } finally { Pop-Location }
    $results | ConvertTo-Json -Depth 4 | Set-Content -LiteralPath (Join-Path $pkgRoot 'test-link.json') -Encoding utf8NoBOM
}

function Assert-CliArgumentExit([string]$Exe, [string[]]$Arguments, [int]$ExpectedCode) {
    $start = [Diagnostics.ProcessStartInfo]::new($Exe)
    $start.UseShellExecute = $false
    $start.RedirectStandardOutput = $true
    $start.RedirectStandardError = $true
    foreach ($argument in $Arguments) { $start.ArgumentList.Add($argument) }
    $process = [Diagnostics.Process]::Start($start)
    try {
        $stdout = $process.StandardOutput.ReadToEndAsync()
        $stderr = $process.StandardError.ReadToEndAsync()
        $label = "$(Split-Path -Leaf $Exe) $($Arguments -join ' ')"
        if (-not $process.WaitForExit(10000)) {
            $process.Kill()
            $null = $process.WaitForExit(5000)
            throw "$label timed out"
        }
        $outText = $stdout.GetAwaiter().GetResult()
        $errText = $stderr.GetAwaiter().GetResult()
        $successStreams = $outText.Trim().Length -gt 0 -and $errText.Trim().Length -eq 0
        $errorStreams = $outText.Trim().Length -eq 0 -and $errText.Trim().Length -gt 0
        if ($process.ExitCode -ne $ExpectedCode -or
            ($ExpectedCode -eq 0 -and -not $successStreams) -or
            ($ExpectedCode -ne 0 -and -not $errorStreams)) {
            throw "$label returned unexpected exit code or output (actual=$($process.ExitCode), expected=$ExpectedCode)"
        }
        Write-Host "PASS $label (exit $ExpectedCode)"
    }
    finally { $process.Dispose() }
}

if (-not $CrossBuild) {
    Write-Host '=== Rust tests ==='
    & (Join-Path $PSScriptRoot 'test-rust.ps1') @common -OutputDirectory (Join-Path $testDirectory 'default')
    Assert-LastExit 'Rust default tests'
    & (Join-Path $PSScriptRoot 'test-rust.ps1') @common -Gui -OutputDirectory (Join-Path $testDirectory 'gui')
    Assert-LastExit 'Rust GUI tests'
}
else { Test-CrossLink }

Write-Host '=== Release builds ==='
& (Join-Path $PSScriptRoot 'build-rust.ps1') @common -OutputDirectory $cliDirectory
Assert-LastExit 'CLI build'
& (Join-Path $PSScriptRoot 'build-rust.ps1') @common -Component gui -OutputDirectory $guiDirectory
Assert-LastExit 'GUI build'

Write-Host '=== PE and symbols ==='
$peReport = Join-Path $pkgRoot 'pe-report.json'
$inputPaths = @{ Architecture = $Architecture; CliExe = $cli; GuiExe = $gui }
$peOptions = @{ ToolchainRoot = $ToolchainRoot; UseInheritedToolchain = $UseInheritedToolchain; ReportPath = $peReport }
& (Join-Path $PSScriptRoot 'test-rust-pe.ps1') @inputPaths @peOptions
Assert-LastExit 'PE and symbols'

if (-not $CrossBuild) {
    Write-Host '=== CLI and Win32 smoke ==='
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    try {
        $principal = [Security.Principal.WindowsPrincipal]::new($identity)
        $nonElevated = -not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
    }
    finally { $identity.Dispose() }
    if (-not $nonElevated) { Write-Host 'Elevated runner: CLI clean-refusal cases skipped.' }
    & (Join-Path $PSScriptRoot 'test-rust-cli.ps1') -Exe $cli -Clean:$nonElevated
    Assert-LastExit 'CLI smoke'
    & (Join-Path $PSScriptRoot 'test-rust-cli.ps1') -Exe $gui -Clean:$nonElevated
    Assert-LastExit 'GUI executable CLI smoke'
    foreach ($exe in @($cli, $gui)) {
        foreach ($alias in @('-help', '/?')) {
            Assert-CliArgumentExit $exe @($alias) 0
        }
        foreach ($arguments in @(
            @('--help', '--version'), @('--help', '--json'), @('--version', '--quiet'),
            @('--status', '--help'), @('--help', '--status')
        )) {
            Assert-CliArgumentExit $exe $arguments 2
        }
    }
    Assert-CliArgumentExit $cli @('-h') 2
    Assert-CliArgumentExit $gui @('-h') 0
    & (Join-Path $PSScriptRoot 'test-rust-gui.ps1') @common -SkipBuild -OutputDirectory $guiDirectory
    Assert-LastExit 'GUI smoke'
    & (Join-Path $PSScriptRoot 'test-rust-gui.ps1') @common -SkipBuild -OutputDirectory $guiDirectory -Auto -DropJobDone
    Assert-LastExit 'GUI auto smoke and worker completion polling'
    # The visible window needs two 1 s ticks after the initial refresh.
    # Use the host's maximum smoke duration to allow for startup and WM_TIMER delivery.
    & (Join-Path $PSScriptRoot 'test-rust-gui.ps1') @common -SkipBuild -OutputDirectory $guiDirectory -ListView -Settings -Layout -DurationMs 3000
    Assert-LastExit 'GUI ListView, settings and DPI smoke'
    $profileFixture = Join-Path $guiDirectory ('smoke-profile-' + [guid]::NewGuid().ToString('N') + '.ini')
    Set-Content -LiteralPath $profileFixture -Value @('[memreduct]', 'StatisticLastReduct=1700000000') -Encoding utf8NoBOM
    & (Join-Path $PSScriptRoot 'test-rust-gui.ps1') @common -SkipBuild -OutputDirectory $guiDirectory -SmokeLock local -WriteProfile -ProfilePath $profileFixture
    Assert-LastExit 'GUI TEMP profile and Local lock smoke'
    & (Join-Path $PSScriptRoot 'test-rust-desktop.ps1') -Exe $gui
    Assert-LastExit 'Ordinary desktop GUI smoke'
    if ($nonElevated) {
        $localeReport = Join-Path $pkgRoot ('desktop-locales-' + [guid]::NewGuid().ToString('N') + '.json')
        & (Join-Path $PSScriptRoot 'test-rust-desktop-locales.ps1') -Exe $gui -ReportPath $localeReport
        Assert-LastExit 'Native desktop locale matrix'
        $uiaReport = Join-Path $pkgRoot ('desktop-uia-' + [guid]::NewGuid().ToString('N') + '.json')
        # A visible EDIT can receive physical input between the automation's
        # SetValue and readback. Keep the fixture on its own input-free desktop.
        & (Join-Path $PSScriptRoot 'test-rust-uia-isolated.ps1') -Exe $gui -ReportPath $uiaReport
        Assert-LastExit 'Native visible controls and accessible names'
    }
    else {
        Write-Warning 'SKIP locale and UIA checks. A standard-token desktop session is required.'
    }
}

if (-not $SkipPackage) {
    Write-Host '=== App and corresponding source archives ==='
    $stage = & (Join-Path $PSScriptRoot 'package-rust-preview.ps1') @inputPaths -OutputDirectory $pkgRoot -PassThru
    Assert-LastExit 'Preview packaging and verification'
    & (Join-Path $PSScriptRoot 'test-rust-package.ps1') @inputPaths
    Assert-LastExit 'Package verifier self-test'

    $symbolDirectory = Get-MrCanonicalPath (Join-Path $pkgRoot 'symbols')
    if (-not (Test-MrChildPath -Path $symbolDirectory -Root $pkgRoot)) { throw 'Symbols directory escaped PackageDirectory' }
    New-Item -ItemType Directory -Path $symbolDirectory -Force | Out-Null
    $images = (Get-Content -LiteralPath $peReport -Raw | ConvertFrom-Json).images
    foreach ($image in $images) {
        Copy-Item -LiteralPath $image.pdb -Destination $symbolDirectory -Force
        $symbol = Join-Path $symbolDirectory (Split-Path -Leaf $image.pdb)
        if ((Get-FileHash -LiteralPath $symbol -Algorithm SHA256).Hash -ine $image.pdbSha256) {
            throw "Copied symbol hash mismatch: $symbol"
        }
    }
}
if ($OldPortablePath) {
    Write-Host '=== TEMP portable rollback from the app ZIP ==='
    $rollback = @{
        Root = Join-Path $pkgRoot 'rollback'
        OldPortablePath = $OldPortablePath
        ProfilePath = $RollbackProfilePath
        PackagePath = "$stage.zip"
    }
    & (Join-Path $PSScriptRoot 'dry-run-rollback.ps1') @rollback
    Assert-LastExit 'Portable rollback exercise'
}
elseif ($OldExe) {
    Write-Host '=== TEMP rollback exercise ==='
    if ($SkipPackage) {
        $stage = & (Join-Path $PSScriptRoot 'package-rust-preview.ps1') @inputPaths -OutputDirectory $pkgRoot -NoZip -PassThru
        Assert-LastExit 'Preview staging for rollback'
    }
    $rollback = @{ Root = Join-Path $pkgRoot 'rollback'; OldExe = $OldExe; PackagePath = $stage }
    & (Join-Path $PSScriptRoot 'dry-run-rollback.ps1') @rollback
    Assert-LastExit 'Rollback exercise'
}
if ($CrossBuild) {
    Write-Host "WINDOWS $Architecture CROSS-BUILD, PE AND REQUESTED PACKAGE CHECKS PASSED"
}
else {
    if ($nonElevated) {
        Write-Host "NATIVE WINDOWS $Architecture PREVIEW CHECKS PASSED"
    } else {
        Write-Host "NATIVE WINDOWS $Architecture ELEVATED SUBSET PASSED (standard-token CLI, locale and UIA cases skipped)"
    }
}
exit 0
