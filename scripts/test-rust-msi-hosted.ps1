#Requires -Version 7.0
<#
    Worker-only integration test for test-hosted-basic-user.ps1.
    The controller pins the push and creates a disposable local user with a
    loaded Windows profile. Never use on a workstation or a self-hosted runner.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)][ValidateSet('x64','arm64')][string]$Architecture,
    [Parameter(Mandatory)][string]$PackagePath,
    [Parameter(Mandatory)][string]$PackageSha256,
    [Parameter(Mandatory)][string]$SourceSha256,
    [Parameter(Mandatory)][string]$MsiPath,
    [Parameter(Mandatory)][string]$MsiSha256
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if (!$IsWindows -or $env:GITHUB_ACTIONS -cne 'true' -or $env:MR_HOST_TYPE -cne 'github-hosted' -or
    $env:MR_STANDARD_USER_TEST -cne 'once' -or $env:GITHUB_REPOSITORY -cne 'MrRazull/memreduct' -or
    $env:GITHUB_REF -cne 'refs/heads/codex/rust-windows-preview' -or $env:GITHUB_EVENT_NAME -cne 'push' -or
    $env:GITHUB_RUN_ATTEMPT -cne '1' -or $env:RUNNER_OS -cne 'Windows' -or
    $env:RUNNER_ARCH -ine $Architecture -or $env:RUNNER_ARCH -cnotin 'X64','ARM64' -or
    $env:RUNNER_ARCH -ine [Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString() -or
    $env:RUNNER_ARCH -ine [Runtime.InteropServices.RuntimeInformation]::ProcessArchitecture.ToString()) {
    throw 'MSI installation requires the approved native GitHub-hosted Windows job'
}
. (Join-Path $PSScriptRoot 'memreduct-paths.ps1')
. (Join-Path $PSScriptRoot 'gui-desktop-probes.ps1')
$root = (Get-MrCanonicalPath $env:RUNNER_TEMP).TrimEnd('\')
$leaf = Split-Path -Leaf $root
if ($leaf -cnotmatch '^mr-user-[a-f0-9]{32}$' -or
    $root -ine (Get-MrCanonicalPath ([IO.Path]::GetTempPath())).TrimEnd('\') -or
    (Get-MrCanonicalPath $PSScriptRoot) -ine (Join-Path $root 'scripts')) {
    throw 'Expected the one-use worker directory'
}
$expectedName = 'mrtest' + $leaf.Substring(8,10)
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$current = [Diagnostics.Process]::GetCurrentProcess()
try {
    if ($identity.IsSystem -or $identity.User.Value -cne $env:MR_TEST_SID -or
        ($identity.Name -split '\\')[-1] -ine $expectedName -or
        $identity.Groups.Value -contains 'S-1-5-32-544' -or
        ([Security.Principal.WindowsPrincipal]::new($identity)).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator) -or
        [MemReductDesktopTest]::IsElevated($current.SafeHandle)) {
        throw 'Refusing MSI test without the exact non-elevated disposable user'
    }

    Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Text;
[assembly: DefaultDllImportSearchPaths(DllImportSearchPath.System32)]
public static class MrHostedMsi {
    [DllImport("userenv.dll", CharSet=CharSet.Unicode, SetLastError=true)]
    static extern bool GetUserProfileDirectory(IntPtr token, StringBuilder path, ref uint length);
    [DllImport("msi.dll", CharSet=CharSet.Unicode)]
    static extern uint MsiEnumProductsEx(string product, string sid, uint context, uint index,
        StringBuilder found, out uint actualContext, StringBuilder userSid, ref uint length);
    [DllImport("msi.dll", CharSet=CharSet.Unicode)]
    static extern int MsiQueryProductState(string product);

    public static string Profile(IntPtr token) {
        uint count = 1024;
        var path = new StringBuilder((int)count);
        if (!GetUserProfileDirectory(token, path, ref count)) throw new Win32Exception();
        return path.ToString();
    }

    public static bool Installed(string product, string sid) {
        var found = new StringBuilder(39);
        var user = new StringBuilder(256);
        uint count = 256;
        uint result = MsiEnumProductsEx(product, null, 7, 0, found, out uint context, user, ref count);
        int state = MsiQueryProductState(product);
        if (result == 259 && state == -1) return false;
        if (result != 0 || state != 5 || context != 2 || user.ToString() != sid || found.ToString() != product)
            throw new InvalidOperationException("MSI registration result=" + result + ", state=" + state +
                ", context=" + context + ", userMatch=" + (user.ToString() == sid) +
                ", productMatch=" + (found.ToString() == product));
        return true;
    }
}
'@
    $profileDir = [MrHostedMsi]::Profile($identity.Token)
} finally { $identity.Dispose(); $current.Dispose() }

if ((Split-Path -Leaf $profileDir) -ine $expectedName -or (Get-MrCanonicalPath $profileDir) -ine $profileDir) {
    throw 'Expected a separate real profile for the disposable user'
}
$env:USERPROFILE = $profileDir
$env:LOCALAPPDATA = Join-Path $profileDir 'AppData\Local'
$env:APPDATA = Join-Path $profileDir 'AppData\Roaming'
$local = [Environment]::GetFolderPath('LocalApplicationData')
if (!$local -or (Get-MrCanonicalPath $local) -ine $env:LOCALAPPDATA -or !(Test-Path -LiteralPath $local -PathType Container)) {
    throw 'Load the disposable Windows user profile before the MSI test'
}
$packageDir = Join-Path $root 'memreduct-rs-preview-package'
if ((Get-MrCanonicalPath $packageDir) -ine $packageDir) { throw 'Unexpected package directory' }
foreach ($file in $MsiPath,$PackagePath,($PackagePath -replace '\.zip$','-source.zip')) {
    if ((Split-Path -Parent $file) -ine $packageDir -or (Get-MrCanonicalPath $file) -ine $file -or
        !(Test-Path -LiteralPath $file -PathType Leaf)) { throw 'Expected an input in the worker package directory' }
}
$result = Join-Path $packageDir 'msi-basic.json'
if ((Test-Path -LiteralPath $result) -or (Test-Path -LiteralPath "$result.tmp")) { throw 'MSI test already attempted' }
$report = [ordered]@{
    schema='memreduct-hosted-msi/1'; stage='verify'; passed=$false; architecture=$Architecture.ToLowerInvariant()
    packageSha256=$PackageSha256; sourceSha256=$SourceSha256; msiSha256=$MsiSha256
    standardUser=$true; installed=$false; removed=$false; statuses=@()
    cleanupErrors=@(); registrationAbsent=$false; directoryAbsent=$false
}

function Get-MrMsiFailure([string]$Log) {
    # Keep paths, account names and property values out of the report.
    # Only export numeric MSI error IDs and standard action identifiers.
    if (!(Test-Path -LiteralPath $Log -PathType Leaf)) { return 'no MSI log' }
    try {
        $codes = @()
        $failed = @()
        $last = ''
        foreach ($line in (Get-Content -LiteralPath $Log)) {
            if ($line -match '\bError\s+([0-9]{4})\b') { $codes += $Matches[1] }
            if ($line -match '^Action start [^ ]+:\s+([A-Za-z0-9_]{1,72})\.') { $last = $Matches[1] }
            if ($line -match '^Action ended [^ ]+:\s+([A-Za-z0-9_]{1,72})\.\s+Return value 3\.') {
                $failed += $Matches[1]
            }
        }
        return "MSI errors=$($codes -join ','), failed=$($failed -join ','), last=$last"
    } catch { return 'unreadable MSI log' }
}

function Invoke-MrHostedMsi([string]$Action, [string]$Target) {
    $log = Join-Path $root "msi-$Action.log"
    $start = [Diagnostics.ProcessStartInfo]::new((Join-Path ([Environment]::SystemDirectory) 'msiexec.exe'))
    $start.UseShellExecute = $false
    $start.WindowStyle = [Diagnostics.ProcessWindowStyle]::Hidden
    $start.WorkingDirectory = $root
    foreach ($arg in "/$Action",$Target,'/qn','/norestart','/Liwea!',$log) { $start.ArgumentList.Add($arg) }
    $process = [Diagnostics.Process]::Start($start)
    try {
        if (!$process.WaitForExit(90000)) {
            $process.Kill()
            $null = $process.WaitForExit(5000)
            throw "msiexec /$Action timed out, $(Get-MrMsiFailure $log)"
        }
        $report["exit_$Action"] = $process.ExitCode
        if ($process.ExitCode) {
            throw "msiexec /$Action exited $($process.ExitCode), $(Get-MrMsiFailure $log)"
        }
    } finally { $process.Dispose() }
}

function Assert-MrInstalledFiles {
    if ((Get-MrCanonicalPath $installDir) -ine $installDir -or
        @(Get-ChildItem -LiteralPath $installDir -Force).Count -ne 5 -or $receipt.files.Count -ne 5) {
        throw 'Unexpected installation directory or file count'
    }
    foreach ($item in $receipt.files) {
        $path = Join-Path $installDir (Split-Path -Leaf $item.path)
        if ((Get-MrCanonicalPath $path) -ine $path -or (Get-FileHash -LiteralPath $path).Hash -ine $item.sha256) {
            throw "Unexpected installed file $($item.path)"
        }
    }
}

function Test-MrInstalledStatus([string]$Binary) {
    $start = [Diagnostics.ProcessStartInfo]::new((Join-Path $installDir $Binary))
    $start.UseShellExecute = $false
    $start.WorkingDirectory = $installDir
    $start.CreateNoWindow = $true
    $start.RedirectStandardOutput = $true
    $start.RedirectStandardError = $true
    $start.ArgumentList.Add('--status')
    $start.ArgumentList.Add('--json')
    $process = [Diagnostics.Process]::Start($start)
    try {
        $stdout = $process.StandardOutput.ReadToEndAsync()
        $stderr = $process.StandardError.ReadToEndAsync()
        if (!$process.WaitForExit(15000)) { $process.Kill($true); throw "Status timeout for $Binary" }
        $status = ConvertFrom-Json -InputObject $stdout.GetAwaiter().GetResult()
        if ($process.ExitCode -or $stderr.GetAwaiter().GetResult().Length -or $status -isnot [pscustomobject] -or
            $status.command -cne 'status' -or $status.elevated -isnot [bool] -or $status.elevated -or
            $status.totalBytes -le 0 -or $status.availableBytes -lt 0 -or $status.usedBytes -lt 0 -or
            $status.usedBytes + $status.availableBytes -ne $status.totalBytes -or $status.usagePercent -notin (0..100)) {
            throw "Invalid non-elevated status from $Binary"
        }
        $report.statuses += [ordered]@{ binary=$Binary; command='status'; elevated=$false; exitCode=0 }
    } finally { $process.Dispose() }
}

$handle = [IO.File]::OpenRead($MsiPath)
try {
    $receipt = & (Join-Path $PSScriptRoot 'package-rust-msi.ps1') @PSBoundParameters -VerifyOnly -PassThru
    if ($receipt.msiSha256 -ine $MsiSha256 -or $receipt.packageSha256 -ine $PackageSha256 -or
        $receipt.sourceSha256 -ine $SourceSha256 -or $receipt.directory -cne "Mem Reduct Rust Preview $($report.architecture)" -or
        $receipt.productCode -cnotmatch '^\{[A-F0-9-]{36}\}$' -or $receipt.signed -or $receipt.productionReady) {
        throw 'Missing or inconsistent MSI verification result'
    }
    $product = $receipt.productCode
    $report.productCode = $product
    $report.gitHead = $receipt.gitHead
    $report.stage = 'preflight'
    $installDir = Join-Path $local $receipt.directory
    if ((Test-Path -LiteralPath $installDir) -or [MrHostedMsi]::Installed($product,$env:MR_TEST_SID)) {
        throw 'Expected a clean profile with no previous product'
    }
    $failure = $null
    try {
        $report.stage = 'install'
        Invoke-MrHostedMsi 'i' $MsiPath
        $report.stage = 'registration'
        if (![MrHostedMsi]::Installed($product,$env:MR_TEST_SID)) { throw 'No per-user product registration' }
        $report.stage = 'files'
        Assert-MrInstalledFiles
        $report.installed = $true
        foreach ($binary in 'memreduct-rs.exe','memreduct-rs-gui.exe') {
            $report.stage = "status-$binary"
            Test-MrInstalledStatus $binary
        }
        $report.stage = 'files-after-status'
        Assert-MrInstalledFiles
        $report.stage = 'uninstall'
    } catch {
        $failure = $_.Exception.Message
    } finally {
        # A successful /i and the clean preflight establish ownership of this
        # exact pinned ProductCode on the one-use VM. A failed post-install
        # query must not bypass /x. A failed /i needs positive evidence first.
        $remove = $report.Contains('exit_i') -and $report.exit_i -in 0,1641,3010
        if (!$remove) {
            try { $remove = [MrHostedMsi]::Installed($product,$env:MR_TEST_SID) }
            catch { $report.cleanupErrors += "before /x $($_.Exception.Message)" }
        }
        if ($remove) {
            try { Invoke-MrHostedMsi 'x' $product }
            catch { $report.cleanupErrors += $_.Exception.Message }
        }
        try {
            $report.registrationAbsent = ![MrHostedMsi]::Installed($product,$env:MR_TEST_SID)
            if (!$report.registrationAbsent) { $report.cleanupErrors += 'MSI registration remains' }
        } catch { $report.cleanupErrors += "after /x $($_.Exception.Message)" }
        try {
            $report.directoryAbsent = !(Test-Path -LiteralPath $installDir)
            if (!$report.directoryAbsent) { $report.cleanupErrors += 'Preview directory remains' }
        } catch { $report.cleanupErrors += 'Cannot check preview directory' }
        $report.removed = $report.Contains('exit_x') -and $report.exit_x -eq 0 -and
            $report.registrationAbsent -and $report.directoryAbsent
    }
    if ($failure -or $report.cleanupErrors.Count) {
        $details = @($failure) + $report.cleanupErrors
        throw "MSI stage=$($report.stage), removed=$($report.removed), $($details -join ' | ')"
    }
    if (!$report.installed -or !$report.removed -or $report.statuses.Count -ne 2) {
        throw 'Incomplete MSI exercise'
    }
    $report.stage = 'finished'
    $report.passed = $true
} catch {
    $report.error = $_.Exception.Message
    throw
} finally {
    $handle.Dispose()
    $report | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath "$result.tmp" -Encoding utf8NoBOM
    [IO.File]::Move("$result.tmp",$result)
}
