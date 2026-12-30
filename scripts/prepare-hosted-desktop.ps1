#Requires -Version 7.0
# Probe the actual shell on the test desktop. Never stop or restart an existing Explorer.
[CmdletBinding()]
param()
$ErrorActionPreference = 'Stop'
if (!$IsWindows -or $env:GITHUB_ACTIONS -cne 'true' -or $env:MR_HOST_TYPE -cne 'github-hosted') {
    throw 'Only supported on GitHub-hosted Windows runners'
}
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class HostedShell {
    delegate bool Callback(IntPtr window, IntPtr data);
    [DllImport("user32.dll")] static extern bool EnumWindows(Callback callback, IntPtr data);
    [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr hwnd);
    [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr hwnd, out int pid);
    [DllImport("user32.dll",CharSet=CharSet.Unicode)] static extern int GetClassNameW(IntPtr hwnd, System.Text.StringBuilder text, int length);
    [DllImport("user32.dll",CharSet=CharSet.Unicode)] static extern int GetWindowTextW(IntPtr hwnd, System.Text.StringBuilder text, int length);
    [DllImport("user32.dll")] static extern bool GetWindowRect(IntPtr hwnd, [Out] int[] rect);
    [DllImport("user32.dll")] static extern int GetSystemMetrics(int index);
    [DllImport("user32.dll")] public static extern bool PostMessageW(IntPtr hwnd, uint msg, UIntPtr w, IntPtr l);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)]
    public static extern IntPtr FindWindowW(string cls, string name);
    [DllImport("user32.dll")]
    public static extern IntPtr GetShellWindow();
    [DllImport("user32.dll")]
    public static extern IntPtr SendMessageTimeoutW(IntPtr hwnd, uint msg, UIntPtr w, IntPtr l,
        uint flags, uint ms, out IntPtr result);
    public static bool Ping(IntPtr hwnd) {
        return hwnd != IntPtr.Zero && SendMessageTimeoutW(hwnd,0,UIntPtr.Zero,IntPtr.Zero,2,1000,out _) != IntPtr.Zero;
    }
    // See Runic-Artifex/sdk#1066. Only a full-screen Windows setup surface
    // with an OOBE proxy or an exact account prompt can match this query.
    public static IntPtr SetupWindow(int processId) {
        IntPtr found = IntPtr.Zero;
        bool proxy = FindWindowW("Shell_OOBEProxy",null) != IntPtr.Zero;
        EnumWindows((hwnd,_) => {
            GetWindowThreadProcessId(hwnd, out int owner);
            if (owner != processId || !IsWindowVisible(hwnd)) return true;
            var name = new System.Text.StringBuilder(128);
            GetClassNameW(hwnd,name,128);
            if (name.ToString() != "Windows.UI.Core.CoreWindow") return true;
            int[] r = new int[4];
            if (!GetWindowRect(hwnd,r) || r[0]>0 || r[1]>0 ||
                r[2]<GetSystemMetrics(0) || r[3]<GetSystemMetrics(1)) return true;
            name.Clear();
            GetWindowTextW(hwnd,name,128);
            if (!proxy && name.ToString() != "Microsoft account") return true;
            found = hwnd;
            return false;
        },IntPtr.Zero);
        return found;
    }
}
'@
$session = [Diagnostics.Process]::GetCurrentProcess().SessionId
$probe = Join-Path $env:RUNNER_TEMP 'native-tray-probe.exe'
& $probe
$unavailable = $LASTEXITCODE -eq 1
if ($LASTEXITCODE -notin 0,1) { throw 'SDK tray probe failed' }
# The two trusted branches use the same fresh Windows 11 image. Its
# first-run web host can block Shell_NotifyIcon even if Explorer responds.
# This setup step never grants access to the live cleanup or MSI tests.
if ($unavailable -and $env:RUNNER_OS -ceq 'Windows' -and
    [Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString() -ieq 'arm64' -and
    $env:RUNNER_ARCH -ceq 'ARM64' -and $env:GITHUB_REPOSITORY -ceq 'MrRazull/memreduct' -and
    $env:GITHUB_EVENT_NAME -cin 'push','workflow_dispatch' -and
    $env:GITHUB_REF -cin 'refs/heads/codex/rust-windows-preview','refs/heads/master') {
    $hosts = @(Get-Process -Name WWAHost -ErrorAction SilentlyContinue | Where-Object SessionId -eq $session)
    Write-Host "ARM desktop setup check: hosts=$($hosts.Count) proxy=$([HostedShell]::FindWindowW('Shell_OOBEProxy',$null))"
    foreach ($candidate in $hosts) {
        $systemImage = $candidate.Path -ieq (Join-Path ([Environment]::SystemDirectory) 'WWAHost.exe')
        $account = $candidate.MainWindowTitle -eq 'Microsoft account'
        Write-Host "ARM first-run host: Windows image=$systemImage account caption=$account"
        if (!$systemImage -or $hosts.Count -ne 1) { continue }
        $window = [HostedShell]::SetupWindow($candidate.Id)
        # EnumWindows can omit UWP windows. On a freshly provisioned GitHub
        # VM this is the only web app host, before any application tests.
        if ($window -ne [IntPtr]::Zero) {
            $null = [HostedShell]::PostMessageW($window,0x10,[UIntPtr]::Zero,[IntPtr]::Zero)
        } else {
            $null = $candidate.CloseMainWindow()
        }
        if (!$candidate.WaitForExit(3000)) {
            Write-Host 'Closing the sole first-run web app host on the ephemeral ARM test desktop'
            $candidate.Kill()
            if (!$candidate.WaitForExit(5000)) { throw 'Setup window did not close' }
        }
        Start-Sleep -Seconds 3
    }
}
function Get-ShellReady {
    $shell = [HostedShell]::GetShellWindow()
    $tray = [HostedShell]::FindWindowW('Shell_TrayWnd',$null)
    $ready = [HostedShell]::Ping($tray)
    $count = @(Get-Process -Name explorer -ErrorAction SilentlyContinue | Where-Object SessionId -eq $session).Count
    Write-Host "Shell probe session=$session explorers=$count desktop=$shell taskbar=$tray responsive=$ready"
    $ready
}
if (!(Get-ShellReady)) {
    if ([HostedShell]::GetShellWindow() -eq [IntPtr]::Zero -and
        [HostedShell]::FindWindowW('Shell_TrayWnd',$null) -eq [IntPtr]::Zero) {
        Write-Host 'Starting Windows Explorer on an empty disposable desktop'
        Start-Process -FilePath (Join-Path ([Environment]::GetFolderPath('Windows')) 'explorer.exe') -WindowStyle Hidden
    }
    foreach ($attempt in 1..15) {
        Start-Sleep -Seconds 2
        if (Get-ShellReady) { break }
    }
}
if (!(Get-ShellReady)) { Write-Warning 'No responsive taskbar. The GUI checks remain mandatory.' }
if ($unavailable) {
    foreach ($attempt in 1..3) {
        Start-Sleep -Seconds 3
        & $probe
        if ($LASTEXITCODE -ne 1) { break }
    }
    if ($LASTEXITCODE) { throw 'Hosted shell refused native SDK tray icons' }
}
