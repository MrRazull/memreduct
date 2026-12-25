#Requires -Version 7.0
<#
    Run only the UI Automation fixture on a separate Win32 desktop under the
    caller's ordinary token. Never switch the user's input desktop. Explorer,
    real foreground navigation and tray tests belong to separate probes.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Exe,
    [Parameter(Mandatory)][string]$ReportPath
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'memreduct-paths.ps1')
$exePath = Get-MrCanonicalPath $Exe
$outputPath = Get-MrCanonicalPath $ReportPath
$temp = Get-MrCanonicalPath ([IO.Path]::GetTempPath())
if (!$IsWindows -or !(Test-MrChildPath $exePath $temp) -or
    (Split-Path -Leaf $exePath) -ine 'memreduct-rs-gui.exe' -or
    !(Test-Path -LiteralPath $exePath -PathType Leaf) -or
    !(Test-MrChildPath $outputPath $temp) -or (Test-Path -LiteralPath $outputPath) -or
    [IO.Path]::GetExtension($outputPath) -ine '.json') { throw 'Expected a TEMP preview and a new TEMP JSON report' }
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
try {
    if ($identity.IsSystem -or ([Security.Principal.WindowsPrincipal]::new($identity)).IsInRole(
        [Security.Principal.WindowsBuiltInRole]::Administrator)) { throw 'An ordinary user is required' }
} finally { $identity.Dispose() }

if (!('MrUiaTestDesktop' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
using System.ComponentModel;
using System.Text;
public static class MrUiaTestDesktop {
    [StructLayout(LayoutKind.Sequential, CharSet=CharSet.Unicode)]
    struct StartupInfo {
        public int size;
        public string reserved,desktop,title;
        public int x,y,w,h,cols,rows,attrs,flags;
        public ushort show,cb;
        public IntPtr p,stdin,stdout,stderr;
    }
    [StructLayout(LayoutKind.Sequential)]
    struct ProcessInfo { public IntPtr process,thread; public uint pid,tid; }
    [DllImport("user32.dll",CharSet=CharSet.Unicode,SetLastError=true)]
    static extern IntPtr CreateDesktopW(string name,IntPtr device,IntPtr mode,uint flags,uint access,IntPtr security);
    [DllImport("user32.dll")] static extern bool CloseDesktop(IntPtr desk);
    [DllImport("kernel32.dll",CharSet=CharSet.Unicode,SetLastError=true)]
    static extern bool CreateProcessW(string app,StringBuilder command,IntPtr a,IntPtr b,bool inherit,uint flags,
        IntPtr environment,string dir,ref StartupInfo start,out ProcessInfo info);
    [DllImport("kernel32.dll")] static extern bool CloseHandle(IntPtr h);
    [DllImport("kernel32.dll")] static extern uint WaitForSingleObject(IntPtr h,uint ms);
    [DllImport("kernel32.dll")] static extern bool GetExitCodeProcess(IntPtr h,out uint code);
    public static int Check(string shell,string scripts,string gui,string report) {
        string desktop="MemReductUIA-"+Guid.NewGuid().ToString("N");
        string script=System.IO.Path.Combine(scripts,"test-rust-uia.ps1");
        foreach(string value in new[]{shell,script,gui,report})
            if (value.Contains("\"")) throw new ArgumentException("Unexpected quote in file name");
        var command=new StringBuilder("\""+shell+"\" -NoLogo -NoProfile -NonInteractive -File \""+
            script+"\" -Exe \""+gui+"\" -ReportPath \""+report+"\" -SwitchLanguage -ExpectedDesktop "+desktop);
        // DESKTOP_READOBJECTS | DESKTOP_CREATEWINDOW | DESKTOP_WRITEOBJECTS.
        IntPtr desk=CreateDesktopW(desktop,IntPtr.Zero,IntPtr.Zero,0,0x83,IntPtr.Zero);
        if(desk==IntPtr.Zero) throw new Win32Exception();
        try {
            var start=new StartupInfo {size=Marshal.SizeOf<StartupInfo>(),desktop=desktop};
            if(!CreateProcessW(shell,command,IntPtr.Zero,IntPtr.Zero,false,0,IntPtr.Zero,scripts,
                ref start,out var p)) throw new Win32Exception();
            CloseHandle(p.thread);
            try {
                uint wait=WaitForSingleObject(p.process,120000);
                if(wait==258) {
                    // This is the child we just created. Keep its process
                    // handle open until the timeout cleanup has finished.
                    using(var worker=System.Diagnostics.Process.GetProcessById((int)p.pid)) {
                        if(WaitForSingleObject(p.process,0)==258) worker.Kill(true);
                        if(WaitForSingleObject(p.process,10000)!=0)
                            throw new Exception("Timed-out UIA worker did not exit");
                    }
                    throw new TimeoutException("UIA test did not exit within 120 seconds");
                }
                if(wait!=0 || !GetExitCodeProcess(p.process,out uint code))
                    throw new Win32Exception();
                return (int)code;
            } finally { CloseHandle(p.process); }
        } finally { CloseDesktop(desk); }
    }
}
'@
}
$exitCode = [MrUiaTestDesktop]::Check((Join-Path $PSHOME 'pwsh.exe'),$PSScriptRoot,$exePath,$outputPath)
if (!(Test-Path -LiteralPath $outputPath)) { throw "No UIA report (exit $exitCode)" }
$result = Get-Content -Raw -LiteralPath $outputPath | ConvertFrom-Json
if ($exitCode -or !$result.passed -or !$result.isolatedDesktop -or !$result.immediateEdit.native -or
    !$result.immediateEdit.automation -or $result.fields.Count -ne 20 -or
    $result.exeSha256 -ine (Get-FileHash -LiteralPath $exePath).Hash) {
    throw "UIA verification failed (exit $exitCode): $($result.error)"
}
Write-Host "PASS isolated UIA, 20 visible field observations and direct native/UIA readback. Report: $outputPath"
exit 0
