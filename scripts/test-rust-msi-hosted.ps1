#Requires -Version 7.0
<#
    Integration test for the disposable user or the existing hosted VM owner.
    The controller pins the push and creates a disposable local user with a
    loaded Windows profile. Never use on a workstation or a self-hosted runner.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)][ValidateSet('x64','arm64')][string]$Architecture,
    [Parameter(Mandatory)][string]$PackagePath,
    [Parameter(Mandatory)][ValidatePattern('\A[0-9a-f]{64}\z')][string]$PackageSha256,
    [Parameter(Mandatory)][ValidatePattern('\A[0-9a-f]{64}\z')][string]$SourceSha256,
    [Parameter(Mandatory)][string]$MsiPath,
    [Parameter(Mandatory)][ValidatePattern('\A[0-9a-f]{64}\z')][string]$MsiSha256,
    [switch]$HostedOwner
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if (!$IsWindows -or $env:GITHUB_ACTIONS -cne 'true' -or $env:MR_HOST_TYPE -cne 'github-hosted' -or
    $env:MR_STANDARD_USER_TEST -cne 'once' -or $env:GITHUB_REPOSITORY -cne 'MrRazull/memreduct' -or
    $env:GITHUB_REF -cne 'refs/heads/codex/rust-windows-preview' -or $env:GITHUB_EVENT_NAME -cne 'push' -or
    $env:GITHUB_SHA -cnotmatch '^[a-f0-9]{40}$' -or $env:GITHUB_RUN_ID -cnotmatch '^[1-9][0-9]+$' -or
    $env:MR_PUSH_BASE -cnotmatch '^[a-f0-9]{40}$' -or $env:MR_PUSH_BASE -ceq $env:GITHUB_SHA -or
    $SourceSha256 -ine $env:MR_SOURCE_SHA -or ($HostedOwner -and $PackageSha256 -ine $env:MR_PACKAGE_SHA) -or
    (!$HostedOwner -and ($PackageSha256 -ine $env:MR_APP_SHA -or $MsiSha256 -ine $env:MR_MSI_SHA)) -or
    $env:GITHUB_RUN_ATTEMPT -cne '1' -or $env:RUNNER_OS -cne 'Windows' -or
    $env:RUNNER_ARCH -ine $Architecture -or $env:RUNNER_ARCH -cnotin 'X64','ARM64' -or
    $env:RUNNER_ARCH -ine [Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString() -or
    $env:RUNNER_ARCH -ine [Runtime.InteropServices.RuntimeInformation]::ProcessArchitecture.ToString()) {
    throw 'MSI installation requires the approved native GitHub-hosted Windows job'
}
. (Join-Path $PSScriptRoot 'memreduct-paths.ps1')
. (Join-Path $PSScriptRoot 'gui-desktop-probes.ps1')
. (Join-Path $PSScriptRoot 'rust-preview-artifacts.ps1')
. (Join-Path $PSScriptRoot '../packaging/rust-msi/Layout.ps1')
$root = (Get-MrCanonicalPath $env:RUNNER_TEMP).TrimEnd('\')
$leaf = Split-Path -Leaf $root
if ($root -ine (Get-MrCanonicalPath ([IO.Path]::GetTempPath())).TrimEnd('\') -or
    $root -ine (Get-MrCanonicalPath $env:TEMP).TrimEnd('\')) { throw 'Expected the runner TEMP directory' }
$controller = Get-Content -Raw -LiteralPath (Join-Path $PSScriptRoot 'test-hosted-basic-user.ps1')
$pins = [regex]::Matches($controller,'(?m)^\$base = ''([a-f0-9]{40})''\r?$')
if ($pins.Count -ne 1 -or $pins[0].Groups[1].Value -cne $env:MR_PUSH_BASE) { throw 'Unexpected controller pin' }
if ($HostedOwner) {
    # Pin this specific push to the same parent as the standard-user
    # controller. Never request elevation or change an installer policy.
    $checkout = Get-MrCanonicalPath $env:GITHUB_WORKSPACE
    if ((Get-MrCanonicalPath $PSScriptRoot) -ine (Join-Path $checkout 'scripts') -or
        $env:MR_PUSH_BASE -cnotmatch '^[a-f0-9]{40}$' -or $env:MR_TEST_SID -or
        $env:GITHUB_SHA -cnotmatch '^[a-f0-9]{40}$' -or $leaf -cnotmatch '^_temp$') {
        throw 'Expected the hosted owner checkout and one-use push'
    }
    $push = Get-Content -Raw -LiteralPath $env:GITHUB_EVENT_PATH | ConvertFrom-Json
    $head = git -C $checkout rev-parse --verify HEAD
    if ($LASTEXITCODE -or $head -cne $env:GITHUB_SHA -or $push.created -or $push.deleted -or
        $push.before -cne $env:MR_PUSH_BASE -or
        $push.after -cne $head -or $push.ref -cne $env:GITHUB_REF -or $push.forced) {
        throw 'Unexpected hosted owner revision'
    }
    $parents = @((git -C $checkout cat-file -p HEAD) -cmatch '^parent [0-9a-f]{40}$')
    if ($LASTEXITCODE -or $parents.Count -ne 1 -or $parents[0] -cne "parent $env:MR_PUSH_BASE") {
        throw 'The hosted MSI test requires exactly the approved parent'
    }
    $expectedName = $env:USERNAME
} else {
    if ($leaf -cnotmatch '^mr-user-[a-f0-9]{32}$' -or
        (Get-MrCanonicalPath $PSScriptRoot) -ine (Join-Path $root 'scripts')) {
        throw 'Expected the one-use worker directory'
    }
    $expectedName = 'mrtest' + $leaf.Substring(8,10)
}
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$current = [Diagnostics.Process]::GetCurrentProcess()
try {
    $testedSid = $identity.User.Value
    $admin = ([Security.Principal.WindowsPrincipal]::new($identity)).IsInRole(
        [Security.Principal.WindowsBuiltInRole]::Administrator)
    $elevated = [MemReductDesktopTest]::IsElevated($current.SafeHandle)
    if ($identity.IsSystem -or !$expectedName -or $testedSid -cnotmatch '^S-1-5-21-(\d+-){3}\d+$' -or
        ($identity.Name -split '\\')[-1] -ine $expectedName -or
        $admin -ne [bool]$HostedOwner -or $elevated -ne [bool]$HostedOwner -or
        (!$HostedOwner -and ($testedSid -cne $env:MR_TEST_SID -or $identity.Groups.Value -contains 'S-1-5-32-544'))) {
        throw 'Unexpected MSI test account, role or elevation'
    }

    Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Security.Principal;
using System.Text;
using Microsoft.Win32.SafeHandles;
[assembly: DefaultDllImportSearchPaths(DllImportSearchPath.System32)]
public static class MrHostedMsi {
    // OSVERSIONINFOEXW, with wProductType at offset 282.
    [StructLayout(LayoutKind.Explicit, Size=284)]
    struct VersionInfo {
        [FieldOffset(0)] public uint Size;
        [FieldOffset(12)] public uint Build;
        [FieldOffset(282)] public byte ProductType;
    }
    [DllImport("ntdll.dll")]
    static extern int RtlGetVersion(ref VersionInfo version);
    public static bool IsServer2022() {
        var version = new VersionInfo { Size = (uint)Marshal.SizeOf<VersionInfo>() };
        if (RtlGetVersion(ref version) != 0) throw new InvalidOperationException("Unknown OS product type");
        return version.ProductType == 3 && version.Build == 20348;
    }
    [DllImport("userenv.dll", CharSet=CharSet.Unicode, SetLastError=true)]
    static extern bool GetUserProfileDirectory(IntPtr token, StringBuilder path, ref uint length);
    [DllImport("msi.dll", CharSet=CharSet.Unicode)]
    static extern uint MsiEnumProductsEx(string product, string sid, uint context, uint index,
        StringBuilder found, out uint actualContext, StringBuilder userSid, ref uint length);
    [DllImport("msi.dll", CharSet=CharSet.Unicode)]
    static extern int MsiQueryProductState(string product);
    [DllImport("msi.dll", CharSet=CharSet.Unicode)]
    static extern uint MsiGetProductInfo(string product, string property, StringBuilder value, ref uint length);
    [DllImport("advapi32.dll", SetLastError=true)]
    static extern bool OpenProcessToken(SafeProcessHandle process, uint access, out SafeAccessTokenHandle token);

    public static bool SameUser(SafeProcessHandle process, string sid) {
        const uint TOKEN_QUERY = 8;
        if (!OpenProcessToken(process, TOKEN_QUERY, out SafeAccessTokenHandle token))
            throw new Win32Exception(Marshal.GetLastWin32Error());
        using (token)
        using (var identity = new WindowsIdentity(token.DangerousGetHandle()))
            return identity.User.Value == sid;
    }

    public static string Profile(IntPtr token) {
        uint count = 1024;
        var path = new StringBuilder((int)count);
        if (!GetUserProfileDirectory(token, path, ref count)) throw new Win32Exception();
        return path.ToString();
    }

    public static string InstalledVersion(string product) {
        uint count = 64;
        var buffer = new StringBuilder((int)count);
        uint result = MsiGetProductInfo(product, "VersionString", buffer, ref count);
        if (result != 0) throw new InvalidOperationException("MSI version query failed: " + result);
        return buffer.ToString();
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

$server2022 = $Architecture -ieq 'x64' -and [MrHostedMsi]::IsServer2022()
if ($HostedOwner -and !$server2022) { throw 'The VM owner test is restricted to Windows Server 2022 x64' }
if ((Split-Path -Leaf $profileDir) -ine $expectedName -or (Get-MrCanonicalPath $profileDir) -ine $profileDir) {
    throw 'Expected a separate real profile for the disposable user'
}
if ($HostedOwner) {
    if ($env:USERPROFILE -ine $profileDir -or $env:LOCALAPPDATA -ine (Join-Path $profileDir 'AppData\Local') -or
        $env:APPDATA -ine (Join-Path $profileDir 'AppData\Roaming')) { throw 'Unexpected hosted owner profile' }
} else {
    $env:USERPROFILE = $profileDir
    $env:LOCALAPPDATA = Join-Path $profileDir 'AppData\Local'
    $env:APPDATA = Join-Path $profileDir 'AppData\Roaming'
}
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
$reportName = if ($HostedOwner) { 'msi-owner.json' } else { 'msi-basic.json' }
$result = Join-Path $packageDir $reportName
if ((Test-Path -LiteralPath $result) -or (Test-Path -LiteralPath "$result.tmp")) { throw 'MSI test already attempted' }
$report = [ordered]@{
    schema='memreduct-hosted-msi/1'; stage='verify'; passed=$false; architecture=$Architecture.ToLowerInvariant()
    packageSha256=$PackageSha256; sourceSha256=$SourceSha256; msiSha256=$MsiSha256
    standardUser=(!$HostedOwner); hostedOwner=[bool]$HostedOwner; elevated=$elevated; policyRejected=$false
    server2022=$server2022; osBuild=[Environment]::OSVersion.Version.Build
    installed=$false; removed=$false; statuses=@(); guiLaunch=$null
    cleanupErrors=@(); registrationAbsent=$false; directoryAbsent=$false
    profilePreserved=$false; occupiedRejected=$false; fixtureRemoved=$false
    upgraded=$false; previousProductRemoved=$false; userFilesPreserved=$false; reinstallPreserved=$false
    downgradeRejected=$false; downgradeReasonVerified=$false
    shortcutVerified=$false; shortcutRemoved=$false; foreignShortcutPreserved=$false
    markerKeyInitiallyAbsent=$false; markersVerified=$false; markerKeyAbsent=$false
    occupiedReasonVerified=$false; menuReasonVerified=$false
}

function Assert-MrMarkerState([ValidateSet('absent','installed')][string]$Expected) {
    # Read-only. Only the MSI may create or remove its own five named DWORDs.
    # Do not log paths, the names of foreign entries or their contents.
    $report.markerKeyAbsent = $false
    $hive = $node = $null
    try {
        $hive = [Microsoft.Win32.RegistryKey]::OpenBaseKey(
            [Microsoft.Win32.RegistryHive]::CurrentUser,[Microsoft.Win32.RegistryView]::Registry64)
        $node = $hive.OpenSubKey($markerKey,$false)
        $report.markerKeyAbsent = $null -eq $node
        if ($Expected -eq 'absent') {
            if (!$report.markerKeyAbsent) { throw 'occupied' }
            return
        }
        if (!$node -or $node.SubKeyCount -ne 0 -or $node.ValueCount -ne 5) { throw 'unexpected layout' }
        $names = $node.GetValueNames()
        foreach ($name in 'cli','gui','lang','license','portable') {
            if ($names -cnotcontains $name -or $node.GetValueKind($name) -ne [Microsoft.Win32.RegistryValueKind]::DWord -or
                $node.GetValue($name) -ne 1) { throw 'unexpected marker' }
        }
        $report.markersVerified = $true
    } catch {
        throw "Failed to verify private HKCU markers (expected $Expected)"
    } finally {
        if ($node) { $node.Dispose() }
        if ($hive) { $hive.Dispose() }
    }
}

function Get-MrMsiFailure([string]$Log) {
    # Keep paths, account names and property values out of the report.
    # Only export numeric MSI error IDs and standard action identifiers.
    if (!(Test-Path -LiteralPath $Log -PathType Leaf)) { return 'no MSI log' }
    try {
        $codes = @()
        $failed = @()
        $missing = @()
        $last = ''
        foreach ($line in (Get-Content -LiteralPath $Log)) {
            if ($line -match '\bError\s+([0-9]{4})\b') { $codes += $Matches[1] }
            if ($line -match '\b2228\b' -and $line -match '\b(Signature|AppSearch|DrLocator|RegLocator|IniLocator|CompLocator|Registry|Shortcut|Directory|File|Media|Feature|Component|Upgrade|Property)\b') {
                $missing += $Matches[1]
            }
            if ($line -match '^Action start [^ ]+:\s+([A-Za-z0-9_]{1,72})\.') { $last = $Matches[1] }
            if ($line -match '^Action ended [^ ]+:\s+([A-Za-z0-9_]{1,72})\.\s+Return value 3\.') {
                $failed += $Matches[1]
            }
        }
        return "MSI errors=$($codes -join ','), 2228-tables=$($missing -join ','), failed=$($failed -join ','), last=$last"
    } catch { return 'unreadable MSI log' }
}

function Assert-MrConflictReason([ValidateSet('occupied','menu','downgrade')][string]$Tag, [string]$Reason) {
    $log = Join-Path $root "msi-${Tag}_i.log"
    $verified = (Test-Path -LiteralPath $log -PathType Leaf) -and
        (Select-String -LiteralPath $log -SimpleMatch -CaseSensitive -Pattern $Reason -Quiet)
    $report["${Tag}ReasonVerified"] = $verified
    if (!$verified) {
        throw "Unconfirmed $Tag rejection (expected LaunchConditions), $(Get-MrMsiFailure $log)"
    }
}

function Invoke-MrHostedMsi([string]$Action, [string]$Target, [string]$Tag=$Action, [int]$ExpectedExit=0) {
    $log = Join-Path $root "msi-$Tag.log"
    if (Test-Path -LiteralPath $log) { throw "Unexpected prior MSI log for $Tag" }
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
        $report["exit_$Tag"] = $process.ExitCode
        if ($process.ExitCode -ne $ExpectedExit) {
            throw "msiexec /$Action exited $($process.ExitCode), $(Get-MrMsiFailure $log)"
        }
    } finally { $process.Dispose() }
}

# The first stable release has no earlier public installer. Author a private,
# lower ProductVersion with the exact CAB from the verified release. It never
# enters the upload directory. File versions still describe the actual PEs.
function New-MrPreviousMsi([string]$Path, [string]$CabPath) {
    $fixture = [pscustomobject]@{
        architecture=$receipt.architecture; version='3.5.999'; files=$receipt.files
        sourceArchive=[pscustomobject]@{ sha256=$receipt.sourceSha256 }
    }
    $icon = Get-Item -LiteralPath (Join-Path $repo 'rust/resources/res/100.ico')
    $layout = New-MrPreviewLayout $fixture $receipt.packageSha256 $receipt.cabinetSha256 $icon
    if ([version]$layout.numericVersion -ge [version]$receipt.version -or
        $layout.productCode -ceq $product -or $layout.packageCode -ceq $receipt.packageCode -or
        $layout.upgradeCode -cne $receipt.upgradeCode -or $layout.markerKey -cne $markerKey -or
        $layout.directory -cne $receipt.directory -or $layout.menuDirectory -cne $receipt.menuDirectory -or
        $layout.shortcutName -cne $receipt.shortcutName) { throw 'Unexpected previous MSI layout' }
    foreach ($row in $layout.tables.File.rows) {
        if ($row[4]) { $row[4] = "$($receipt.version).0" }
    }
    $db = [MemReduct.Preview.Database]::new($MsiPath,$false)
    try { $bytes = $db.ReadCabinet() } finally { $db.Dispose() }
    $cab = [IO.File]::Open($CabPath,[IO.FileMode]::CreateNew,[IO.FileAccess]::Write,[IO.FileShare]::None)
    try { $cab.Write($bytes,0,$bytes.Length) } finally { $cab.Dispose() }
    if ((Get-MrSha256 $CabPath) -cne $receipt.cabinetSha256) { throw 'Unverified previous MSI cabinet' }
    $db = [MemReduct.Preview.Database]::new($Path,$true)
    try {
        foreach ($item in $layout.summary.GetEnumerator()) { $db.SetSummary($item.Key,$item.Value) }
        foreach ($table in $layout.tables.Values) {
            $db.Execute($table.create,$null)
            foreach ($row in $table.rows) { $db.Execute($table.insert,$row) }
        }
        $db.Execute('INSERT INTO `_Streams` (`Name`,`Data`) VALUES (?,?)',@('payload.cab',[IO.FileInfo]::new($CabPath)))
        $db.Commit()
    } finally { $db.Dispose() }
    [MemReduct.Preview.Database]::NormalizeRootTimestamp($Path)
    $report.previousVersion = $layout.numericVersion
    $report.previousProductCode = $layout.productCode
    $report.previousMsiSha256 = Get-MrSha256 $Path
    $report.syntheticPrevious = $true
    return $layout.productCode
}

function Assert-MrUserFiles {
    if ((Get-MrCanonicalPath $installDir) -ine $installDir) { throw 'Unexpected profile directory' }
    foreach ($file in $userFiles.GetEnumerator()) {
        if ((Get-MrCanonicalPath $file.Key) -ine $file.Key -or
            (Get-MrSha256 $file.Key) -cne $file.Value) { throw 'Changed or missing test user file' }
    }
}

function Add-MrUserFile([string]$Name) {
    $path = Join-Path $installDir $Name
    if ((Get-MrCanonicalPath $path) -ine $path) { throw 'Unexpected user file path' }
    $contents = [Text.Encoding]::ASCII.GetBytes("[memreduct]`r`nTestId=$([guid]::NewGuid().ToString('N'))`r`n")
    $memory = [IO.MemoryStream]::new($contents)
    try { $hash = (Get-FileHash -InputStream $memory).Hash.ToLowerInvariant() }
    finally { $memory.Dispose() }
    $file = [IO.File]::Open($path,[IO.FileMode]::CreateNew,[IO.FileAccess]::Write,[IO.FileShare]::None)
    try { $userFiles.Add($path,$hash); $file.Write($contents,0,$contents.Length) }
    finally { $file.Dispose() }
    Assert-MrUserFiles
}

function Assert-MrProfileOnly {
    Assert-MrMarkerState absent
    Assert-MrUserFiles
    if ([MrHostedMsi]::Installed($product,$testedSid) -or [MrHostedMsi]::Installed($previous,$testedSid) -or
        (Test-Path -LiteralPath $menuDir) -or @(Get-ChildItem -LiteralPath $installDir -Force).Count -ne $userFiles.Count) {
        throw 'Expected no registration, shortcut or installed files after removal'
    }
}

function Assert-MrProfileInstall([switch]$PreviousVersion) {
    $active,$absent,$version = if ($PreviousVersion) {
        $previous,$product,$report.previousVersion
    } else {
        $product,$previous,$receipt.version
    }
    if (![MrHostedMsi]::Installed($active,$testedSid) -or [MrHostedMsi]::Installed($absent,$testedSid) -or
        [MrHostedMsi]::InstalledVersion($active) -cne $version) { throw 'Unexpected per-user product or version' }
    Assert-MrInstalledFiles $userFiles.Count
    Assert-MrUserFiles
}

function Test-MrHostedProfile {
    $report.stage = 'profile-preflight'
    Assert-MrMarkerState absent
    if ((Test-Path -LiteralPath $installDir) -or (Test-Path -LiteralPath $menuDir) -or
        [MrHostedMsi]::Installed($product,$testedSid) -or [MrHostedMsi]::Installed($previous,$testedSid)) {
        throw 'Profile exercise needs a clean installation path'
    }
    $userFiles = @{}
    $failure = $null
    $removing = $null
    try {
        $report.stage = 'profile-install'
        Invoke-MrHostedMsi 'i' $MsiPath 'profile_i'
        Assert-MrProfileInstall
        $report.stage = 'profile-create'
        Add-MrUserFile 'memreduct-rs-preview.ini'
        Add-MrUserFile 'my-notes.txt'
        $report.profileSha256 = $userFiles[(Join-Path $installDir 'memreduct-rs-preview.ini')]
        $report.stage = 'profile-uninstall'
        $removing = $product
        Invoke-MrHostedMsi 'x' $product 'profile_x'
        $removing = $null
        Assert-MrProfileOnly
        $report.profilePreserved = $true

        # A retained profile is legal. An unrelated file at a managed path
        # must block a fresh install and survive it byte for byte.
        $report.stage = 'occupied-file'
        Add-MrUserFile 'memreduct-rs.exe'
        Invoke-MrHostedMsi 'i' $MsiPath 'occupied_i' 1603
        Assert-MrConflictReason occupied 'A file already occupies a Mem Reduct Rust installation path.'
        Assert-MrProfileOnly
        $collision = Join-Path $installDir 'memreduct-rs.exe'
        [IO.File]::Delete($collision)
        $userFiles.Remove($collision)
        $report.occupiedRejected = $true

        $report.stage = 'previous-install'
        Invoke-MrHostedMsi 'i' $previousPath 'previous_i'
        Assert-MrProfileInstall -PreviousVersion
        $report.stage = 'major-upgrade'
        Invoke-MrHostedMsi 'i' $MsiPath 'upgrade_i'
        Assert-MrProfileInstall
        $report.previousProductRemoved = $true
        $report.upgraded = $true
        $report.stage = 'downgrade'
        Invoke-MrHostedMsi 'i' $previousPath 'downgrade_i' 1603
        Assert-MrConflictReason downgrade 'A newer or identical version of Mem Reduct Rust is already installed.'
        Assert-MrProfileInstall
        $report.downgradeRejected = $true
        $report.stage = 'upgrade-uninstall'
        $removing = $product
        Invoke-MrHostedMsi 'x' $product 'upgrade_x'
        $removing = $null
        Assert-MrProfileOnly
        $report.userFilesPreserved = $true
        $report.stage = 'reinstall'
        Invoke-MrHostedMsi 'i' $MsiPath 'reinstall_i'
        Assert-MrProfileInstall
        $report.stage = 'reinstall-uninstall'
        $removing = $product
        Invoke-MrHostedMsi 'x' $product 'reinstall_x'
        $removing = $null
        Assert-MrProfileOnly
        $report.reinstallPreserved = $true
        $report.stage = 'profile-cleanup'
    } catch {
        $failure = $_.Exception.Message
    } finally {
        # Only these two ProductCodes were absent at preflight. Never retry
        # a failed /x or remove files whose identity cannot be proved.
        foreach ($code in $product,$previous) {
            if ($removing -ceq $code) { continue }
            try {
                if ([MrHostedMsi]::Installed($code,$testedSid)) {
                    $tag = if ($code -ceq $product) { 'profile_cleanup_x' } else { 'previous_cleanup_x' }
                    Invoke-MrHostedMsi 'x' $code $tag
                }
            } catch { $report.cleanupErrors += $_.Exception.Message }
        }
        if ($userFiles.Count) {
            try {
                Assert-MrProfileOnly
                foreach ($path in $userFiles.Keys) { [IO.File]::Delete($path) }
                [IO.Directory]::Delete($installDir,$false)
                $report.fixtureRemoved = !(Test-Path -LiteralPath $installDir)
            } catch { $report.cleanupErrors += "profile cleanup $($_.Exception.Message)" }
        }
        try {
            Assert-MrMarkerState absent
            $report.registrationAbsent = ![MrHostedMsi]::Installed($product,$testedSid) -and
                ![MrHostedMsi]::Installed($previous,$testedSid)
            $report.directoryAbsent = !(Test-Path -LiteralPath $installDir)
            $report.shortcutRemoved = !(Test-Path -LiteralPath $menuDir)
            $report.removed = $report.registrationAbsent -and $report.directoryAbsent -and $report.shortcutRemoved
        } catch { $report.removed = $false; $report.cleanupErrors += $_.Exception.Message }
    }
    if ($failure -or $report.cleanupErrors.Count -or !$report.profilePreserved -or !$report.upgraded -or
        !$report.previousProductRemoved -or !$report.downgradeRejected -or !$report.downgradeReasonVerified -or
        !$report.userFilesPreserved -or !$report.reinstallPreserved -or
        !$report.occupiedRejected -or !$report.fixtureRemoved -or !$report.removed) {
        $details = @($failure) + $report.cleanupErrors
        throw "MSI stage=$($report.stage), removed=$($report.removed), $($details -join ' | ')"
    }
}

function Test-MrHostedUpgrade {
    $report.stage = 'previous-package'
    $folder = Join-Path $root ('mr-previous-' + [guid]::NewGuid().ToString('N'))
    $null = New-Item -ItemType Directory -Path $folder
    if ((Get-MrCanonicalPath $folder) -ine $folder -or !(Test-MrChildPath $folder $root)) { throw 'Unexpected MSI scratch directory' }
    $previousPath = Join-Path $folder 'previous.msi'
    $cabPath = Join-Path $folder 'payload.cab'
    $previous = New-MrPreviousMsi $previousPath $cabPath
    $lock = [IO.File]::OpenRead($previousPath)
    try {
        if ((Get-MrSha256 $previousPath) -cne $report.previousMsiSha256) { throw 'Modified previous installer' }
        $db = [MemReduct.Preview.Database]::new($previousPath,$false)
        try {
            $cab = [IO.MemoryStream]::new($db.ReadCabinet())
            try {
                if ((Get-FileHash -InputStream $cab).Hash -ine $receipt.cabinetSha256) { throw 'Modified previous payload' }
            } finally { $cab.Dispose() }
            $icon = [IO.MemoryStream]::new($db.ReadIcon())
            try {
                $entry = @($sourceSet | Where-Object path -CEQ 'rust/resources/res/100.ico')
                if ($entry.Count -ne 1 -or (Get-FileHash -InputStream $icon).Hash -ine $entry[0].sha256) {
                    throw 'Previous installer icon differs from the verified sources'
                }
            } finally { $icon.Dispose() }
        } finally { $db.Dispose() }
        Test-MrHostedProfile
    } finally {
        $lock.Dispose()
        if ((Get-MrCanonicalPath $folder) -ine $folder -or (Get-MrCanonicalPath $previousPath) -ine $previousPath -or
            (Get-MrCanonicalPath $cabPath) -ine $cabPath -or (Get-MrSha256 $previousPath) -cne $report.previousMsiSha256 -or
            (Get-MrSha256 $cabPath) -cne $receipt.cabinetSha256) { throw 'Refusing to delete an unexpected previous package' }
        [IO.File]::Delete($previousPath)
        [IO.File]::Delete($cabPath)
        [IO.Directory]::Delete($folder,$false)
    }
}

function Assert-MrMenuLink([switch]$PassThru) {
    if ((Get-MrCanonicalPath $shortcut) -ine $shortcut -or
        !(Test-Path -LiteralPath $shortcut -PathType Leaf) -or
        @(Get-ChildItem -LiteralPath $menuDir -Force).Count -ne 1) {
        throw 'Expected one regular current-user Start menu link'
    }
    # Read the existing link only. Do not save it or invoke the shell target.
    $shell = New-Object -ComObject WScript.Shell
    $link = $null
    try {
        $link = $shell.CreateShortcut($shortcut)
        $target = $link.TargetPath
        $directory = $link.WorkingDirectory.TrimEnd('\')
        if ($target -ine (Join-Path $installDir 'memreduct-rs-gui.exe') -or
            $directory -ine $installDir -or ![string]::IsNullOrEmpty($link.Arguments) -or
            (Get-MrCanonicalPath $target) -ine $target -or (Get-MrCanonicalPath $directory) -ine $directory) {
            throw 'Unexpected GUI link target, working directory or arguments'
        }
        $report.shortcutVerified = $true
        if ($PassThru) { [pscustomobject]@{ TargetPath=$target; WorkingDirectory=$directory } }
    } finally {
        if ($link) { $null = [Runtime.InteropServices.Marshal]::FinalReleaseComObject($link) }
        $null = [Runtime.InteropServices.Marshal]::FinalReleaseComObject($shell)
    }
}

function Test-MrMenuCollision {
    $report.stage = 'occupied-start-menu'
    Assert-MrMarkerState absent
    if ((Test-Path -LiteralPath $installDir) -or (Test-Path -LiteralPath $menuDir) -or
        [MrHostedMsi]::Installed($product,$testedSid)) {
        throw 'Expected a clean profile before the shortcut collision test'
    }
    # Inert bytes at the exact .lnk path simulate an unrelated existing file.
    $marker = [guid]::NewGuid().ToByteArray()
    $stream = [IO.MemoryStream]::new($marker)
    try { $expected = (Get-FileHash -InputStream $stream).Hash }
    finally { $stream.Dispose() }
    $null = New-Item -ItemType Directory -Path $menuDir
    $created = $false
    try {
        if ((Get-MrCanonicalPath $menuDir) -ine $menuDir) { throw 'Unexpected menu directory' }
        $file = [IO.File]::Open($shortcut,[IO.FileMode]::CreateNew,[IO.FileAccess]::Write,[IO.FileShare]::None)
        try { $created = $true; $file.Write($marker,0,$marker.Length) }
        finally { $file.Dispose() }
        if ((Get-FileHash -LiteralPath $shortcut).Hash -cne $expected) { throw 'Menu fixture mismatch' }
        Invoke-MrHostedMsi 'i' $MsiPath 'menu_i' 1603
        Assert-MrConflictReason menu 'The Mem Reduct Rust Start menu shortcut already exists.'
        Assert-MrMarkerState absent
        if ([MrHostedMsi]::Installed($product,$testedSid) -or (Test-Path -LiteralPath $installDir) -or
            (Get-MrCanonicalPath $shortcut) -ine $shortcut -or
            @(Get-ChildItem -LiteralPath $menuDir -Force).Count -ne 1 -or
            (Get-FileHash -LiteralPath $shortcut).Hash -cne $expected) {
            throw 'Unexpected installation, menu contents or modified shortcut after conflict'
        }
        $report.foreignShortcutPreserved = $true
    } finally {
        try {
            if (($report.Contains('exit_menu_i') -and $report.exit_menu_i -in 0,1641,3010) -or
                [MrHostedMsi]::Installed($product,$testedSid)) {
                Invoke-MrHostedMsi 'x' $product 'menu_cleanup_x'
            }
        } finally {
            if ((Get-MrCanonicalPath $menuDir) -ine $menuDir) { throw 'Unexpected menu path at cleanup' }
            if ($created -and (Test-Path -LiteralPath $shortcut)) {
                if ((Get-MrCanonicalPath $shortcut) -ine $shortcut -or
                    (Get-FileHash -LiteralPath $shortcut).Hash -cne $expected) {
                    throw 'Refusing to delete an unexpected shortcut'
                }
                [IO.File]::Delete($shortcut)
            }
            if (Test-Path -LiteralPath $menuDir) { [IO.Directory]::Delete($menuDir,$false) }
        }
    }
    Assert-MrMarkerState absent
    if ((Test-Path -LiteralPath $menuDir) -or (Test-Path -LiteralPath $installDir) -or
        [MrHostedMsi]::Installed($product,$testedSid)) { throw 'Start menu fixture not removed' }
}

function Assert-MrInstalledFiles([int]$ExtraFiles=0) {
    Assert-MrMarkerState installed
    if ((Get-MrCanonicalPath $installDir) -ine $installDir -or
        @(Get-ChildItem -LiteralPath $installDir -Force).Count -ne (5 + $ExtraFiles) -or $receipt.files.Count -ne 5) {
        throw 'Unexpected installation directory or file count'
    }
    foreach ($item in $receipt.files) {
        $path = Join-Path $installDir (Split-Path -Leaf $item.path)
        if ((Get-MrCanonicalPath $path) -ine $path -or (Get-FileHash -LiteralPath $path).Hash -ine $item.sha256) {
            throw "Unexpected installed file $($item.path)"
        }
    }
    Assert-MrMenuLink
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
            $status.command -cne 'status' -or $status.elevated -isnot [bool] -or $status.elevated -ne $elevated -or
            $status.totalBytes -le 0 -or $status.availableBytes -lt 0 -or $status.usedBytes -lt 0 -or
            $status.usedBytes + $status.availableBytes -ne $status.totalBytes -or $status.usagePercent -notin (0..100)) {
            throw "Invalid status or unexpected token from $Binary"
        }
        $report.statuses += [ordered]@{ binary=$Binary; command='status'; elevated=$status.elevated; exitCode=0 }
    } finally { $process.Dispose() }
}

function Wait-MrInstalledWindow([Diagnostics.Process]$Process, [IntPtr]$Owner) {
    $clock = [Diagnostics.Stopwatch]::StartNew()
    do {
        if ($Process.HasExited) { throw "Installed GUI exited early ($($Process.ExitCode))" }
        $window = [MemReductDesktopTest]::FindWindow($Process.Id,$Owner)
        if ($window -ne [IntPtr]::Zero -and [MemReductDesktopTest]::IsWindowVisible($window)) { return $window }
        Start-Sleep -Milliseconds 40
    } while ($clock.ElapsedMilliseconds -lt 15000)
    throw 'Timed out waiting for a visible window of the installed GUI'
}

function Test-MrInstalledGui {
    $report.stage = 'gui-preflight'
    $evidence = [ordered]@{
        passed=$false; pid=0; imageSha256=$null; imageVerified=$false
        tokenVerified=$false; elevated=$null; noArguments=$false
        mainVisible=$false; wmNull=$false; f2Settings=$false; settingsTabs=0; settingsClosed=$false
        exitCode=$null; forcedStop=$false; filesUnchanged=$false; noProfileOrLog=$false
    }
    $report.guiLaunch = $evidence
    # A default launch must not activate a previous process or load a real
    # profile. The exact five installed files include the isolated marker.
    $mutex = $null
    try {
        if ([Threading.Mutex]::TryOpenExisting('Local\MemReduct.RsGui.Preview.Instance.v1',[ref]$mutex) -or
            [MemReductDesktopTest]::FindWindow(0,[IntPtr]::Zero) -ne [IntPtr]::Zero) {
            throw 'The preview instance slot is occupied'
        }
    } finally { if ($null -ne $mutex) { $mutex.Dispose() } }
    $roaming = Join-Path $env:APPDATA 'Henry++\Mem Reduct Rust Preview'
    if (Test-Path -LiteralPath $roaming) { throw 'Expected no previous roaming preview directory' }
    $link = Assert-MrMenuLink -PassThru
    $expected = @($receipt.files | Where-Object path -CEQ 'app/memreduct-rs-gui.exe')
    $image = [IO.File]::OpenRead($link.TargetPath)
    $process = $null
    try {
        $evidence.imageSha256 = (Get-FileHash -InputStream $image).Hash.ToLowerInvariant()
        if ($expected.Count -ne 1 -or $expected[0].sha256 -cne $evidence.imageSha256) {
            throw 'The installed GUI differs from its manifest'
        }
        # Never activate the .lnk through the shell or invoke runas. A
        # parameterless launch keeps automatic cleanup disabled on both tokens.
        $start = [Diagnostics.ProcessStartInfo]::new($link.TargetPath)
        $start.UseShellExecute = $false
        $start.WorkingDirectory = $link.WorkingDirectory
        if ($start.ArgumentList.Count -or $start.Arguments -or $start.Verb) { throw 'Unexpected GUI launch parameters' }
        $evidence.noArguments = $true
        $report.stage = 'gui-start'
        $process = [Diagnostics.Process]::Start($start)
        $evidence.pid = $process.Id
        if ($process.Id -le 0 -or $process.HasExited -or
            [MemReductDesktopTest]::ReadProcessImagePath($process.Id) -ine $link.TargetPath) {
            throw 'Unexpected installed GUI process image'
        }
        $evidence.imageVerified = $true
        $evidence.elevated = [MemReductDesktopTest]::IsElevated($process.SafeHandle)
        if ($evidence.elevated -ne $elevated -or ![MrHostedMsi]::SameUser($process.SafeHandle,$testedSid)) {
            throw 'Unexpected installed GUI token'
        }
        $evidence.tokenVerified = $true
        $report.stage = 'gui-main'
        $main = Wait-MrInstalledWindow $process ([IntPtr]::Zero)
        $evidence.mainVisible = $true
        $null = [MemReductDesktopTest]::Send($main,0,0,$process.Id) # WM_NULL
        $evidence.wmNull = $true
        $report.stage = 'gui-settings'
        [MemReductDesktopTest]::PostFunctionKey($main,0x71,$process.Id) # F2
        $settings = Wait-MrInstalledWindow $process $main
        $tab = [MemReductDesktopTest]::FindControl($settings,'SysTabControl32')
        if ($tab -eq [IntPtr]::Zero) { throw 'Installed Settings has no tabs' }
        $evidence.settingsTabs = [MemReductDesktopTest]::Send($tab,0x1304,0,$process.Id)
        if ($evidence.settingsTabs -ne 5) { throw 'Unexpected number of Settings tabs' }
        $evidence.f2Settings = $true
        [MemReductDesktopTest]::Post($settings,0x10,0,$process.Id) # WM_CLOSE, never Apply
        $clock = [Diagnostics.Stopwatch]::StartNew()
        while ([MemReductDesktopTest]::IsWindowVisible($settings)) {
            if ($process.HasExited -or $clock.ElapsedMilliseconds -ge 8000) { throw 'Settings did not close normally' }
            Start-Sleep -Milliseconds 40
        }
        if ($process.HasExited -or [MemReductDesktopTest]::FindWindow($process.Id,[IntPtr]::Zero) -ne $main -or
            ![MemReductDesktopTest]::IsWindowVisible($main)) { throw 'The installed main window disappeared' }
        $evidence.settingsClosed = $true
        $report.stage = 'gui-exit'
        # A separate standard account does not own the runner's taskbar.
        # Address this process's Exit command directly, without tray input.
        [MemReductDesktopTest]::Post($main,0x111,171,$process.Id)
        if (!$process.WaitForExit(10000)) { throw 'Installed GUI did not respond to Exit' }
        $evidence.exitCode = $process.ExitCode
        if ($evidence.exitCode -ne 0) { throw 'Installed GUI returned a failure status' }
    } finally {
        try {
            if ($null -ne $process -and !$process.HasExited) {
                try {
                    $own = [MemReductDesktopTest]::FindWindow($process.Id,[IntPtr]::Zero)
                    if ($own -ne [IntPtr]::Zero) { [MemReductDesktopTest]::Post($own,0x111,171,$process.Id) }
                } catch { } # Exit may race with process teardown.
                if (!$process.WaitForExit(3000)) {
                    $evidence.forcedStop = $true
                    try { $process.Kill() } catch [InvalidOperationException] { if (!$process.HasExited) { throw } }
                    if (!$process.WaitForExit(5000)) { throw 'Unable to stop the installed test process' }
                }
            }
        } finally {
            if ($null -ne $process) { $process.Dispose() }
            $image.Dispose()
        }
    }
    $report.stage = 'gui-files'
    Assert-MrInstalledFiles
    $evidence.filesUnchanged = $true
    if (Test-Path -LiteralPath $roaming) { throw 'Installed GUI created an unexpected roaming profile' }
    $evidence.noProfileOrLog = $true
    $evidence.passed = $true
}

$handle = [IO.File]::OpenRead($MsiPath)
try {
    $inputs = @{
        Architecture=$Architecture; PackagePath=$PackagePath; PackageSha256=$PackageSha256
        SourceSha256=$SourceSha256; MsiPath=$MsiPath; MsiSha256=$MsiSha256
    }
    $receipt = & (Join-Path $PSScriptRoot 'package-rust-msi.ps1') @inputs -VerifyOnly -PassThru
    $arch = $report.architecture
    $directory = if ($arch -ceq 'arm64') { 'Mem Reduct Rust ARM64' } else { 'Mem Reduct Rust x64' }
    $repo = Split-Path -Parent $PSScriptRoot
    $sourceSet = @(Get-MrRustSources $repo)
    if ($receipt.msiSha256 -ine $MsiSha256 -or $receipt.packageSha256 -ine $PackageSha256 -or
        $receipt.gitHead -cne $env:GITHUB_SHA -or $receipt.gitDirty -or $receipt.architecture -cne $arch -or
        $receipt.sourceSha256 -ine $SourceSha256 -or $receipt.sourceInventorySha256 -cne (Get-MrSourceHash $sourceSet) -or
        $receipt.directory -cne $directory -or $receipt.version -cne (Get-MrRustVersion $repo) -or
        $receipt.productCode -cne (Get-MrPreviewGuid "product/$arch/$($receipt.version)/$($receipt.packageSha256)") -or
        $receipt.upgradeCode -cne (Get-MrPreviewGuid "family/$arch") -or $receipt.signed -or $receipt.productionReady) {
        throw 'Missing or inconsistent MSI verification result'
    }
    $product = $receipt.productCode
    $markerKey = 'Software\MemReductRust-' + $receipt.upgradeCode.Trim('{}')
    if ($receipt.markerKey -cne $markerKey) { throw 'Unexpected MSI marker location' }
    $report.productCode = $product
    $report.gitHead = $receipt.gitHead
    $report.stage = 'preflight'
    Assert-MrMarkerState absent
    $report.markerKeyInitiallyAbsent = $true
    $installDir = Join-Path $local $receipt.directory
    $programs = [Environment]::GetFolderPath('Programs','DoNotVerify')
    if (!$programs -or (Get-MrCanonicalPath $programs) -ine $programs -or !(Test-MrChildPath $programs $env:APPDATA) -or
        $receipt.menuDirectory -cne $receipt.directory -or
        $receipt.shortcutName -cne "$($receipt.directory).lnk") { throw 'Expected a private user Start menu directory' }
    $menuDir = Join-Path $programs $receipt.menuDirectory
    $shortcut = Join-Path $menuDir $receipt.shortcutName
    if ((Test-Path -LiteralPath $installDir) -or (Test-Path -LiteralPath $menuDir) -or
        [MrHostedMsi]::Installed($product,$testedSid)) {
        throw 'Expected a clean profile with no previous product'
    }
    $failure = $null
    try {
        $report.stage = 'install'
        Invoke-MrHostedMsi 'i' $MsiPath
        $report.stage = 'registration'
        if (![MrHostedMsi]::Installed($product,$testedSid) -or
            [MrHostedMsi]::InstalledVersion($product) -cne $receipt.version) { throw 'Unexpected per-user product registration' }
        $report.stage = 'files'
        Assert-MrInstalledFiles
        $report.installed = $true
        foreach ($binary in 'memreduct-rs.exe','memreduct-rs-gui.exe') {
            $report.stage = "status-$binary"
            Test-MrInstalledStatus $binary
        }
        $report.stage = 'files-after-status'
        Assert-MrInstalledFiles
        Test-MrInstalledGui
        $report.stage = 'uninstall'
    } catch {
        $failure = $_.Exception.Message
    } finally {
        # A successful /i and the clean preflight establish ownership of this
        # exact pinned ProductCode on the one-use VM. A failed post-install
        # query must not bypass /x. A failed /i needs positive evidence first.
        $remove = $report.Contains('exit_i') -and $report.exit_i -in 0,1641,3010
        if (!$remove) {
            try { $remove = [MrHostedMsi]::Installed($product,$testedSid) }
            catch { $report.cleanupErrors += "before /x $($_.Exception.Message)" }
        }
        if ($remove) {
            try { Invoke-MrHostedMsi 'x' $product }
            catch { $report.cleanupErrors += $_.Exception.Message }
        }
        try {
            $report.registrationAbsent = ![MrHostedMsi]::Installed($product,$testedSid)
            if (!$report.registrationAbsent) { $report.cleanupErrors += 'MSI registration remains' }
        } catch { $report.cleanupErrors += "after /x $($_.Exception.Message)" }
        try {
            $report.directoryAbsent = !(Test-Path -LiteralPath $installDir)
            if (!$report.directoryAbsent) { $report.cleanupErrors += 'Installation directory remains' }
            $report.shortcutRemoved = !(Test-Path -LiteralPath $menuDir)
            if (!$report.shortcutRemoved) { $report.cleanupErrors += 'Start menu directory remains' }
        } catch { $report.cleanupErrors += 'Cannot check installation directory' }
        try { Assert-MrMarkerState absent }
        catch { $report.cleanupErrors += 'Cannot confirm removal of MSI HKCU markers' }
        $report.removed = $report.Contains('exit_x') -and $report.exit_x -eq 0 -and
            $report.registrationAbsent -and $report.directoryAbsent -and $report.shortcutRemoved -and $report.markerKeyAbsent
    }
    # Policy denial is evidence of an unavailable standard-user installation,
    # never a successful install. Accept only the initial /i with no residue.
    if (!$HostedOwner -and $server2022 -and $report.stage -ceq 'install' -and $report.Contains('exit_i') -and
        $report.exit_i -eq 1625 -and !$report.Contains('exit_x') -and !$report.installed -and
        !$report.cleanupErrors.Count -and $report.registrationAbsent -and
        $report.directoryAbsent -and $report.shortcutRemoved -and $report.markerKeyAbsent -and !$report.markersVerified) {
        $report.stage = 'policyRejected'
        $report.policyRejected = $true
        $report.policyDetail = $failure
        return
    }
    if ($failure -or $report.cleanupErrors.Count) {
        $details = @($failure) + $report.cleanupErrors
        throw "MSI stage=$($report.stage), removed=$($report.removed), $($details -join ' | ')"
    }
    if (!$report.installed -or !$report.removed -or $report.statuses.Count -ne 2 -or
        !$report.guiLaunch.passed -or $report.guiLaunch.forcedStop) {
        throw 'Incomplete MSI exercise'
    }
    Test-MrHostedUpgrade
    Test-MrMenuCollision
    if (!$report.markerKeyInitiallyAbsent -or !$report.markersVerified -or !$report.markerKeyAbsent -or
        !$report.occupiedReasonVerified -or !$report.menuReasonVerified) { throw 'Incomplete marker or conflict checks' }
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
