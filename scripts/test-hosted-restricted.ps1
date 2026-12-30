#Requires -Version 7.0
# Regression probe for a restricted admin with TokenElevation still set.
# A separate test-hosted-basic-user.ps1 covers a genuinely ordinary user.
[CmdletBinding()]
param([switch]$Worker)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$base = '8294df64c633bd5e9b260eb19ca2eb461eb5a797'
if (!$IsWindows -or $env:GITHUB_ACTIONS -cne 'true' -or $env:MR_HOST_TYPE -cne 'github-hosted' -or
    $env:MR_PUSH_BASE -cne $base -or $env:RUNNER_ARCH -ine $env:MR_ARCH -or
    $env:MR_STANDARD_USER_TEST -cne 'once' -or $env:GITHUB_REPOSITORY -cne 'MrRazull/memreduct' -or
    $env:GITHUB_EVENT_NAME -cne 'push' -or $env:GITHUB_RUN_ATTEMPT -cne '1' -or
    $env:GITHUB_REF -cne 'refs/heads/codex/rust-windows-preview' -or $env:RUNNER_OS -cne 'Windows' -or
    $env:RUNNER_ARCH -cnotin 'X64','ARM64' -or
    $env:RUNNER_ARCH -ine [Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString() -or
    $env:RUNNER_ARCH -ine [Runtime.InteropServices.RuntimeInformation]::ProcessArchitecture.ToString()) {
    throw 'Only supported on the approved native GitHub-hosted Windows push'
}
. (Join-Path $PSScriptRoot 'memreduct-paths.ps1')
$root = Get-MrCanonicalPath $env:RUNNER_TEMP
if ((Get-MrCanonicalPath ([IO.Path]::GetTempPath())).TrimEnd('\') -ine $root.TrimEnd('\')) {
    throw 'Expected the isolated runner temp directory'
}
$package = Get-MrCanonicalPath (Join-Path $root 'memreduct-rs-preview-package')
$cli = Get-MrCanonicalPath (Join-Path $root 'memreduct-rs-build/cli/memreduct-rs.exe')
$gui = Get-MrCanonicalPath (Join-Path $root 'memreduct-rs-build/gui/memreduct-rs-gui.exe')
foreach ($file in $package,$cli,$gui) {
    if (!(Test-MrChildPath $file $root) -or !(Test-Path -LiteralPath $file)) { throw 'Expected a fresh hosted build' }
}
$result = Join-Path $package 'desktop-restricted.json'
if ((Test-Path -LiteralPath $result) -or (Test-Path -LiteralPath "$result.tmp")) {
    throw 'Refusing to reuse a restricted token report'
}
$binaries = @($cli,$gui)
$hashes = @((Get-FileHash -LiteralPath $cli).Hash, (Get-FileHash -LiteralPath $gui).Hash)
if ($hashes[0] -ine $env:MR_CLI_SHA -or $hashes[1] -ine $env:MR_GUI_SHA) {
    throw 'Restricted test images differ from the approved native build'
}

function Get-MrWorkerToken {
    # Process.Start inherits the process identity. Reject a thread identity
    # that could make IsInRole describe a different token.
    $impersonated = [Security.Principal.WindowsIdentity]::GetCurrent($true)
    if ($null -ne $impersonated) {
        $impersonated.Dispose()
        throw 'Unexpected impersonating thread'
    }
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $current = [Diagnostics.Process]::GetCurrentProcess()
    try {
        [pscustomobject]@{
            elevated = [MemReductDesktopTest]::IsElevated($current.SafeHandle)
            administrator = ([Security.Principal.WindowsPrincipal]::new($identity)).IsInRole(
                [Security.Principal.WindowsBuiltInRole]::Administrator)
            system = $identity.IsSystem
        }
    } finally { $current.Dispose(); $identity.Dispose() }
}

function Assert-MrRestricted($Token) {
    if ($Token.elevated -isnot [bool] -or !$Token.elevated -or
        $Token.administrator -isnot [bool] -or $Token.administrator -or
        $Token.system -isnot [bool] -or $Token.system) {
        throw 'Expected TokenElevation=true, Administrator=false and SYSTEM=false'
    }
}

function Invoke-MrRestrictedProbe([int]$Index, [ValidateSet('--status','--clean')][string]$Command) {
    if ($Command -eq '--clean') {
        if ($report.suites.Count -ne 2) { throw 'Both status checks must finish before testing refusal' }
        foreach ($suite in $report.suites) {
            if ($suite.statusExitCode -ne 0 -or $suite.effectiveElevated -isnot [bool] -or $suite.effectiveElevated) {
                throw 'Missing verified non-admin status'
            }
        }
    }
    $binary = $binaries[$Index]
    if ((Get-FileHash -LiteralPath $binary).Hash -cne $hashes[$Index]) { throw 'Build changed' }
    $start = [Diagnostics.ProcessStartInfo]::new($binary)
    $start.UseShellExecute = $false
    $start.CreateNoWindow = $true
    $start.WorkingDirectory = $root
    $start.RedirectStandardOutput = $true
    $start.RedirectStandardError = $true
    $start.ArgumentList.Add($Command)
    $start.ArgumentList.Add('--json')
    Assert-MrRestricted (Get-MrWorkerToken)
    $child = [Diagnostics.Process]::Start($start)
    try {
        $stdout = $child.StandardOutput.ReadToEndAsync()
        $stderr = $child.StandardError.ReadToEndAsync()
        if (!$child.WaitForExit(15000)) { $child.Kill($true); throw 'Probe timed out' }
        if ($stderr.GetAwaiter().GetResult().Length) { throw 'Unexpected probe stderr' }
        [pscustomobject]@{ code=$child.ExitCode; text=$stdout.GetAwaiter().GetResult().TrimEnd() }
    } finally { $child.Dispose() }
}

if ($Worker) {
    $report = [ordered]@{
        schema='memreduct-hosted-restricted/1'; stage='token'; passed=$false
        os=$env:RUNNER_ARCH; commit=$env:GITHUB_SHA; run=$env:GITHUB_RUN_ID
        elevated=$null; administrator=$null; system=$null
        cliSha256=$hashes[0]; guiSha256=$hashes[1]; suites=@()
    }
    try {
        . (Join-Path $PSScriptRoot 'gui-desktop-probes.ps1')
        $token = Get-MrWorkerToken
        foreach ($field in 'elevated','administrator','system') { $report[$field] = $token.$field }
        Assert-MrRestricted $token

        # Two separate passes. Neither EXE receives --clean if either status
        # is ambiguous or if Windows changes the worker's token.
        for ($i=0; $i -lt $binaries.Count; $i++) {
            $name = Split-Path -Leaf $binaries[$i]
            $report.stage = "status-$name"
            $status = Invoke-MrRestrictedProbe $i '--status'
            if ($status.code -ne 0 -or $status.text -cnotmatch '^\{"command":"status","totalBytes":[0-9]+,"usedBytes":[0-9]+,"availableBytes":[0-9]+,"usagePercent":[0-9]+,"elevated":false\}$') {
                throw 'Unexpected status response'
            }
            $body = ConvertFrom-Json -InputObject $status.text
            if ($body.totalBytes -le 0 -or $body.usedBytes+$body.availableBytes -ne $body.totalBytes -or
                $body.usagePercent -gt 100) { throw 'Invalid memory status' }
            $report.suites += [ordered]@{
                binary=$name; statusExitCode=$status.code; effectiveElevated=$body.elevated
                exitCode=$null; refusals=0; regions=$null
            }
        }
        for ($i=0; $i -lt $binaries.Count; $i++) {
            $suite = $report.suites[$i]
            $report.stage = 'refusal-' + $suite.binary
            $refusal = Invoke-MrRestrictedProbe $i '--clean'
            $suite.exitCode = $refusal.code
            if ($refusal.code -ne 3 -or $refusal.text -cne '{"command":"clean","success":false,"exitCode":3,"error":"Administrator privileges are required.","regions":[]}') {
                throw 'Expected administrator refusal with no regions'
            }
            $suite.regions = (ConvertFrom-Json -InputObject $refusal.text).regions
            $suite.refusals = 1
        }
        $report.stage = 'finished'
        $report.passed = $true
    } finally {
        $report | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath "$result.tmp" -Encoding utf8NoBOM
        [IO.File]::Move("$result.tmp",$result)
    }
    exit 0
}

# The workflow pins the authorized push. Verify the checkout and its sole
# parent against the actual push event before launching the restricted worker.
$push = Get-Content -Raw -LiteralPath $env:GITHUB_EVENT_PATH | ConvertFrom-Json
$head = git rev-parse HEAD
$parents = @((git cat-file -p HEAD) -cmatch '^parent [0-9a-f]{40}$')
if ($LASTEXITCODE -or $head -cne $env:GITHUB_SHA -or $push.after -cne $head -or $push.before -cne $base -or
    $push.ref -cne $env:GITHUB_REF -or $push.forced -or $parents.Count -ne 1 -or
    $parents[0] -cne "parent $($push.before)") { throw 'Unexpected push or checkout' }
$shell = Join-Path $PSHOME 'pwsh.exe'
$workerCommand = '"{0}" -NoLogo -NoProfile -NonInteractive -File "{1}" -Worker' -f $shell,$PSCommandPath
& (Join-Path ([Environment]::SystemDirectory) 'runas.exe') /trustlevel:0x20000 $workerCommand
if ($LASTEXITCODE) { throw "Basic User launch failed (exit $LASTEXITCODE)" }
$clock = [Diagnostics.Stopwatch]::StartNew()
while (!(Test-Path -LiteralPath $result -PathType Leaf)) {
    if ($clock.Elapsed.TotalSeconds -ge 120) { throw 'Missing restricted token report' }
    Start-Sleep -Milliseconds 250
}
$check = Get-Content -Raw -LiteralPath $result | ConvertFrom-Json
Write-Host ($check | ConvertTo-Json -Depth 6 -Compress)
Assert-MrRestricted $check
if (!$check.passed -or $check.stage -cne 'finished' -or $check.os -cne $env:RUNNER_ARCH -or
    $check.commit -cne $head -or $check.run -cne $env:GITHUB_RUN_ID -or $check.suites.Count -ne 2 -or
    $check.cliSha256 -cne $hashes[0] -or $check.guiSha256 -cne $hashes[1]) {
    throw "Restricted worker failed at $($check.stage)"
}
for ($i=0; $i -lt $binaries.Count; $i++) {
    $suite = $check.suites[$i]
    if ($suite.binary -cne (Split-Path -Leaf $binaries[$i]) -or $suite.statusExitCode -ne 0 -or
        $suite.effectiveElevated -isnot [bool] -or $suite.effectiveElevated -or $suite.exitCode -ne 3 -or
        $suite.refusals -ne 1 -or $suite.regions -isnot [array] -or $suite.regions.Count -ne 0 -or
        (Get-FileHash -LiteralPath $binaries[$i]).Hash -cne $hashes[$i]) {
        throw 'Invalid restricted token refusal evidence'
    }
}
Write-Host "PASS $($check.os) Basic User, raw elevation retained, both executables refused cleanup"
