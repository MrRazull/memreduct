#Requires -Version 7.0
# Run only after test-hosted-basic-user.ps1 on the disposable native VM.
# Exercise the authored full UI. Never accept setup or retry a button press.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$MsiPath,
    [Parameter(Mandatory)][ValidatePattern('\A[0-9a-f]{64}\z')][string]$MsiSha256,
    [Parameter(Mandatory)][ValidateSet('x64','arm64')][string]$Architecture,
    [Parameter(Mandatory)][ValidatePattern('\A[0-9]+\.[0-9]+\.[0-9]+\z')][string]$Version,
    [Parameter(Mandatory)][ValidatePattern('\A[0-9a-f]{40}\z')][string]$Commit
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$stage = 'hosted job'
$child = $null
$failed = $false
try {
    $arch = $Architecture.ToLowerInvariant()
    if (!$IsWindows -or $env:GITHUB_ACTIONS -cne 'true' -or $env:MR_HOST_TYPE -cne 'github-hosted' -or
        $env:GITHUB_REPOSITORY -cne 'MrRazull/memreduct' -or $env:GITHUB_EVENT_NAME -cne 'push' -or
        $env:GITHUB_REF -cne 'refs/heads/codex/rust-windows-preview' -or $env:GITHUB_RUN_ATTEMPT -cne '1' -or
        $env:GITHUB_RUN_ID -cnotmatch '\A[1-9][0-9]*\z' -or $env:GITHUB_SHA -cne $Commit -or
        $env:MR_PUSH_BASE -ceq $Commit -or $env:MR_TEST_SID -or $env:RUNNER_OS -cne 'Windows' -or
        $env:RUNNER_ARCH -cnotin 'X64','ARM64' -or $env:MR_ARCH -ine $arch -or $env:RUNNER_ARCH -ine $arch -or
        [Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString() -ine $arch -or
        [Runtime.InteropServices.RuntimeInformation]::ProcessArchitecture.ToString() -ine $arch) {
        throw 'Unexpected runner'
    }

    $stage = 'checkout and one-use push'
    . "$PSScriptRoot/memreduct-paths.ps1"
    . "$PSScriptRoot/rust-preview-artifacts.ps1"
    $checkout = Get-MrCanonicalPath $env:GITHUB_WORKSPACE
    $root = (Get-MrCanonicalPath $env:RUNNER_TEMP).TrimEnd('\')
    if ((Get-MrCanonicalPath $PSScriptRoot) -ine (Join-Path $checkout 'scripts') -or
        (Get-MrRustVersion $checkout) -cne $Version -or (Split-Path -Leaf $root) -cne '_temp') { throw 'Unexpected workspace' }
    foreach ($path in $env:TEMP,$env:TMP,([IO.Path]::GetTempPath())) {
        if ((Get-MrCanonicalPath $path).TrimEnd('\') -ine $root) { throw 'Unexpected TEMP' }
    }
    $controller = Get-Content -Raw -LiteralPath "$PSScriptRoot/test-hosted-basic-user.ps1"
    $pins = [regex]::Matches($controller,'(?m)^\$base = ''([a-f0-9]{40})''\r?$')
    if ($pins.Count -ne 1 -or $pins[0].Groups[1].Value -cne $env:MR_PUSH_BASE) { throw 'Unexpected controller pin' }
    $push = Get-Content -Raw -LiteralPath $env:GITHUB_EVENT_PATH | ConvertFrom-Json
    $head = git -C $checkout rev-parse --verify HEAD 2>$null
    if ($LASTEXITCODE -or $head -cne $Commit -or $push.created -or $push.deleted -or $push.forced -or
        $push.before -cne $env:MR_PUSH_BASE -or $push.after -cne $head -or $push.ref -cne $env:GITHUB_REF) {
        throw 'Unexpected revision'
    }
    $parents = @((git -C $checkout cat-file -p HEAD 2>$null) -cmatch '^parent [0-9a-f]{40}$')
    if ($LASTEXITCODE -or $parents.Count -ne 1 -or $parents[0] -cne "parent $env:MR_PUSH_BASE") { throw 'Unexpected parent' }

    $stage = 'hosted owner'
    . "$PSScriptRoot/gui-desktop-probes.ps1"
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $current = [Diagnostics.Process]::GetCurrentProcess()
    try {
        $admin = ([Security.Principal.WindowsPrincipal]::new($identity)).IsInRole(
            [Security.Principal.WindowsBuiltInRole]::Administrator)
        if ($identity.IsSystem -or !$env:USERNAME -or ($identity.Name -split '\\')[-1] -ine $env:USERNAME -or
            $identity.User.Value -cnotmatch '^S-1-5-21-(\d+-){3}\d+$' -or !$admin -or
            ![MemReductDesktopTest]::IsElevated($current.SafeHandle)) { throw 'Unexpected account' }
    } finally { $current.Dispose(); $identity.Dispose() }

    $stage = 'installer location and build receipt'
    $package = Join-Path $root 'memreduct-rs-preview-package'
    $expected = Join-Path $package "MemReduct-$Version-$arch-unsigned.msi"
    $receipt = Join-Path $package 'msi-source.json'
    if (![IO.Path]::IsPathFullyQualified($MsiPath) -or [IO.Path]::GetFullPath($MsiPath) -ine $expected -or
        (Get-MrCanonicalPath $expected) -ine $expected -or (Get-MrCanonicalPath $receipt) -ine $receipt -or
        !(Test-Path -LiteralPath $expected -PathType Leaf)) { throw 'Unexpected installer' }
    $source = Get-Content -Raw -LiteralPath $receipt | ConvertFrom-Json
    if ($source.gitHead -cne $Commit -or $source.architecture -ine $arch -or $source.reproduced -isnot [bool] -or
        !$source.reproduced -or $source.msiSha256 -ine $MsiSha256 -or $source.rebuiltSha256 -ine $MsiSha256) {
        throw 'Unexpected source receipt'
    }

    $stage = 'native UI probe'
    Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;
[assembly: DefaultDllImportSearchPaths(DllImportSearchPath.System32)]
public static class MrInstallerUi {
    delegate bool Callback(IntPtr window, IntPtr param);
    [DllImport("user32.dll")] static extern bool EnumWindows(Callback callback, IntPtr param);
    [DllImport("user32.dll")] static extern bool EnumChildWindows(IntPtr parent, Callback callback, IntPtr param);
    [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr hwnd);
    [DllImport("user32.dll")] static extern bool IsWindowEnabled(IntPtr hwnd);
    [DllImport("user32.dll")] static extern IntPtr GetParent(IntPtr hwnd);
    [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr hwnd, out uint pid);
    [DllImport("user32.dll",CharSet=CharSet.Unicode)] static extern int GetClassName(IntPtr hwnd, StringBuilder name, int length);
    [DllImport("user32.dll",CharSet=CharSet.Unicode)] static extern IntPtr SendMessageTimeout(
        IntPtr hwnd, uint message, UIntPtr count, StringBuilder buffer, uint flags, uint timeout, out UIntPtr result);
    [DllImport("user32.dll",CharSet=CharSet.Unicode)] static extern bool PostMessage(
        IntPtr hwnd, uint message, UIntPtr wparam, IntPtr lparam);

    static bool Visible(IntPtr hwnd, int pid) =>
        GetWindowThreadProcessId(hwnd, out uint owner) != 0 && owner == pid && IsWindowVisible(hwnd);

    // GetWindowText cannot retrieve child control text across processes.
    static string Text(IntPtr hwnd) {
        var buffer = new StringBuilder(1024);
        return SendMessageTimeout(hwnd, 0x000D, (UIntPtr)buffer.Capacity, buffer, 0x23, 250, out _) == IntPtr.Zero
            ? "" : buffer.ToString().Trim();
    }
    static string Class(IntPtr hwnd) {
        var buffer = new StringBuilder(64);
        GetClassName(hwnd, buffer, buffer.Capacity);
        return buffer.ToString();
    }
    static bool Caption(string actual, string expected) => actual == expected || actual == "&" + expected;

    public static bool Dismiss(int pid, string product, string version, string directory, bool canceled) {
        string title = product + " Setup";
        string heading = canceled ? "Setup canceled" : "Install " + product;
        string body = canceled ? "Setup was canceled. Run the installer again to make changes."
            : "Version " + version + " will be installed for your Windows account. Open the app from the Start menu after setup.";
        string action = canceled ? "Close" : "Cancel";
        var dialogs = new List<IntPtr>();
        EnumWindows((h,p) => {
            if (Visible(h,pid) && IsWindowEnabled(h) && Text(h) == title) dialogs.Add(h);
            return true;
        }, IntPtr.Zero);
        if (dialogs.Count != 1) return false;
        IntPtr dialog = dialogs[0], target = IntPtr.Zero;
        bool hasHeading = false, hasBody = false, hasPath = false, install = false;
        int buttons = 0;
        EnumChildWindows(dialog, (h,p) => {
            if (!Visible(h,pid) || GetParent(h) != dialog) return true;
            string cls = Class(h), text = Text(h);
            if (cls.Equals("Button", StringComparison.OrdinalIgnoreCase)) {
                buttons++;
                if (IsWindowEnabled(h) && Caption(text, action)) target = h;
                if (IsWindowEnabled(h) && Caption(text, "Install")) install = true;
            } else if (cls.Equals("Static", StringComparison.OrdinalIgnoreCase)) {
                hasHeading |= text == heading;
                hasBody |= text == body;
                hasPath |= directory.Equals(text.TrimEnd('\\'), StringComparison.OrdinalIgnoreCase);
            }
            return true;
        }, IntPtr.Zero);
        if (!hasHeading || !hasBody || buttons != (canceled ? 1 : 2) ||
            (!canceled && (!install || !hasPath)) || target == IntPtr.Zero) return false;
        // Recheck identity just before the only permitted BM_CLICK. Asynchronous
        // delivery keeps the timeout effective even if the next dialog is modal.
        if (!Visible(dialog,pid) || Text(dialog) != title || !Visible(target,pid) ||
            GetParent(target) != dialog || !IsWindowEnabled(target) ||
            !Class(target).Equals("Button", StringComparison.OrdinalIgnoreCase) || !Caption(Text(target),action))
            return false;
        if (!PostMessage(target, 0x00F5, UIntPtr.Zero, IntPtr.Zero)) throw new InvalidOperationException();
        return true;
    }
}
'@

    $product = if ($arch -ceq 'arm64') { 'Mem Reduct Rust ARM64' } else { 'Mem Reduct Rust x64' }
    $directory = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) $product
    $log = Join-Path $root ('mr-setup-ui-' + [guid]::NewGuid().ToString('N') + '.log')
    $start = [Diagnostics.ProcessStartInfo]::new((Join-Path ([Environment]::SystemDirectory) 'msiexec.exe'))
    $start.UseShellExecute = $false
    $start.WorkingDirectory = $package
    foreach ($arg in '/i',$expected,'/qf','/norestart','/L*v',$log) { $start.ArgumentList.Add($arg) }
    $stage = 'MSI digest'
    if ((Get-MrSha256 $expected) -ine $MsiSha256) { throw 'MSI changed' }
    $stage = 'launch'
    $child = [Diagnostics.Process]::Start($start)
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $cancel = $close = $false
    $stage = 'visible InstallDlg, controls and destination'
    while (!$child.HasExited) {
        if ($clock.Elapsed.TotalSeconds -ge 60) { throw 'Installer timeout' }
        if (!$cancel) {
            $cancel = [MrInstallerUi]::Dismiss($child.Id, $product, $Version, $directory, $false)
            if ($cancel) { $stage = 'CanceledDlg or exit' }
        } elseif (!$close) {
            $close = [MrInstallerUi]::Dismiss($child.Id, $product, $Version, $directory, $true)
            if ($close) { $stage = 'exit after Close' }
        }
        Start-Sleep -Milliseconds 100
    }
    if (!$cancel -or $child.ExitCode -ne 1602) { throw 'Expected user cancellation' }
    $stage = 'installer transaction log'
    $trace = [IO.File]::ReadAllText($log)
    if ($trace -notmatch '\bInstallDlg\b' -or $trace -match 'InstallInitialize' -or
        (Get-MrSha256 $expected) -ine $MsiSha256) { throw 'Invalid cancellation evidence' }
} catch {
    # Never echo exception text, window text, file paths or the verbose installer log.
    $failed = $true
} finally {
    if ($null -ne $child) {
        try {
            if (!$child.HasExited) { $child.Kill(); $null = $child.WaitForExit(5000) }
        } catch { $failed = $true }
        finally { $child.Dispose() }
    }
}
if ($failed) { Write-Host "FAIL MSI UI at $stage"; exit 1 }
Write-Host "PASS $arch MSI UI $Version, Install dialog verified, Cancel clicked, Close clicked=$close, exit 1602, no InstallInitialize"
