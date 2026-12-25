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
}
'@
$session = [Diagnostics.Process]::GetCurrentProcess().SessionId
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
