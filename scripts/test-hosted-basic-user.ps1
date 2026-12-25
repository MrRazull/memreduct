#Requires -Version 7.0
<#
    Exercise the two native Release binaries with Windows' Basic User trust
    level on a disposable hosted desktop. No accounts, passwords, UAC, HKCU
    changes or services are needed. Never assume that runas actually dropped
    elevation. Both the probe and the preview must check their own token.
#>
[CmdletBinding()]
param([switch]$Worker)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if (!$IsWindows -or $env:GITHUB_ACTIONS -cne 'true' -or $env:MR_HOST_TYPE -cne 'github-hosted') {
    throw 'Only supported on GitHub-hosted Windows runners'
}
. (Join-Path $PSScriptRoot 'memreduct-paths.ps1')
$root = Get-MrCanonicalPath $env:RUNNER_TEMP
if ((Get-MrCanonicalPath ([IO.Path]::GetTempPath())).TrimEnd('\') -ine $root.TrimEnd('\')) {
    throw 'Expected the isolated runner temp directory'
}
$package = Get-MrCanonicalPath (Join-Path $root 'memreduct-rs-preview-package')
$gui = Get-MrCanonicalPath (Join-Path $root 'memreduct-rs-build/gui/memreduct-rs-gui.exe')
$cli = Get-MrCanonicalPath (Join-Path $root 'memreduct-rs-build/cli/memreduct-rs.exe')
foreach ($file in $package,$gui,$cli) {
    if (!(Test-MrChildPath $file $root) -or !(Test-Path -LiteralPath $file)) { throw 'Expected a fresh hosted build' }
}
$locales = Join-Path $package 'desktop-locales-basic.json'
$uia = Join-Path $package 'desktop-uia-basic.json'
$result = Join-Path $package 'desktop-basic.json'
foreach ($file in $locales,$uia,$result,"$result.tmp") {
    if (Test-Path -LiteralPath $file) { throw 'Refusing to reuse a previous desktop result' }
}

if ($Worker) {
    $report = [ordered]@{
        schema='memreduct-hosted-basic/1'; stage='token'; passed=$false
        os=[string][Runtime.InteropServices.RuntimeInformation]::OSArchitecture
        elevated=$null; administrator=$null; system=$null
        guiSha256=(Get-FileHash -LiteralPath $gui).Hash
        cliSha256=(Get-FileHash -LiteralPath $cli).Hash
    }
    try {
        . (Join-Path $PSScriptRoot 'gui-desktop-probes.ps1')
        $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
        $current = [Diagnostics.Process]::GetCurrentProcess()
        try {
            $report.elevated = [MemReductDesktopTest]::IsElevated($current.SafeHandle)
            $report.system = $identity.IsSystem
            $report.administrator = ([Security.Principal.WindowsPrincipal]::new($identity)).IsInRole(
                [Security.Principal.WindowsBuiltInRole]::Administrator)
        } finally { $identity.Dispose(); $current.Dispose() }
        if ($report.elevated -or $report.administrator -or $report.system) {
            throw 'Windows did not provide a basic user token'
        }
        $report.stage = 'locales'
        & (Join-Path $PSScriptRoot 'test-rust-desktop-locales.ps1') -Exe $gui -ReportPath $locales
        $report.stage = 'uia'
        & (Join-Path $PSScriptRoot 'test-rust-uia-isolated.ps1') -Exe $gui -ReportPath $uia
        if ($LASTEXITCODE) { throw 'Isolated UIA probe failed' }
        foreach ($binary in $cli,$gui) {
            # -Clean tests refusal only, after independently verifying both
            # the caller's role and the EXE's non-elevated --status response.
            $report.stage = 'refusal-' + (Split-Path -Leaf $binary)
            & (Join-Path $PSScriptRoot 'test-rust-cli.ps1') -Exe $binary -Clean
            if ($LASTEXITCODE) { throw 'CLI refusal test failed' }
        }
        $report.stage = 'finished'
        $report.passed = $true
    } finally {
        $report | ConvertTo-Json | Set-Content -LiteralPath "$result.tmp" -Encoding utf8NoBOM
        [IO.File]::Move("$result.tmp",$result)
    }
    exit 0
}

$shell = Join-Path $PSHOME 'pwsh.exe'
$workerCommand = '"{0}" -NoLogo -NoProfile -NonInteractive -File "{1}" -Worker' -f $shell,$PSCommandPath
# Basic User is the built-in Software Restriction Policy level. No /user,
# password, service management, elevation prompt or desktop switch.
& (Join-Path ([Environment]::SystemDirectory) 'runas.exe') /trustlevel:0x20000 $workerCommand
if ($LASTEXITCODE) { throw "Basic User launch failed (exit $LASTEXITCODE)" }
$clock = [Diagnostics.Stopwatch]::StartNew()
while (!(Test-Path -LiteralPath $result -PathType Leaf)) {
    if ($clock.Elapsed.TotalSeconds -ge 210) { throw 'No completed Basic User report within 210 seconds' }
    Start-Sleep -Milliseconds 250
}
$check = Get-Content -Raw -LiteralPath $result | ConvertFrom-Json
if (!$check.passed -or $check.stage -cne 'finished' -or $check.elevated -ne $false -or
    $check.system -ne $false -or $check.administrator -ne $false -or
    $check.guiSha256 -ine (Get-FileHash -LiteralPath $gui).Hash -or
    $check.cliSha256 -ine (Get-FileHash -LiteralPath $cli).Hash) {
    throw "Basic User failed at $($check.stage), elevated=$($check.elevated), admin=$($check.administrator)"
}
$language = Get-Content -Raw -LiteralPath $locales | ConvertFrom-Json
$fields = Get-Content -Raw -LiteralPath $uia | ConvertFrom-Json
if ($language.elevated -ne $false -or !$language.passed -or $language.cases.Count -ne 33 -or
    @($language.cases | Where-Object { !$_.passed }).Count -or $language.executableSha256 -ine $check.guiSha256 -or
    !$fields.passed -or !$fields.isolatedDesktop -or $fields.fields.Count -ne 20 -or
    $fields.exeSha256 -ine $check.guiSha256) { throw 'Incomplete Basic User reports' }
Write-Host "PASS $($check.os) Basic User, 33 locale cases, 20 UIA observations, both CLI refusal suites"
