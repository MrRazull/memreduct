#Requires -Version 7.0
<#
    Run only the UI Automation fixture on a separate Win32 desktop under the
    caller's ordinary token. Never switch the user's input desktop. Explorer,
    real foreground navigation and tray tests belong to separate probes.
    -Plan posts the separate read-only command (208) and checks Close/Escape.
    The ordinary cleanup button (203) is inspected without invoking it.
    -Diagnostics checks the logging flag and JSONL output on a temporary
    portable profile, with no keyboard injection or cleanup operations.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Exe,
    [Parameter(Mandatory)][string]$ReportPath,
    [switch]$Plan,
    [switch]$Diagnostics,
    [switch]$Keyboard,
    [string]$SnapshotDirectory
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if ($Diagnostics -and ($Plan -or $SnapshotDirectory)) { throw 'Use -Diagnostics as a separate test without snapshots' }
if ($Keyboard -and ($Plan -or $Diagnostics)) { throw 'Use -Keyboard only with the Settings fixture' }
. (Join-Path $PSScriptRoot 'memreduct-paths.ps1')
$exePath = Get-MrCanonicalPath $Exe
$outputPath = Get-MrCanonicalPath $ReportPath
$temp = Get-MrCanonicalPath ([IO.Path]::GetTempPath())
if (!$IsWindows -or !(Test-MrChildPath $exePath $temp) -or
    (Split-Path -Leaf $exePath) -ine 'memreduct-rs-gui.exe' -or
    !(Test-Path -LiteralPath $exePath -PathType Leaf) -or
    !(Test-MrChildPath $outputPath $temp) -or (Test-Path -LiteralPath $outputPath) -or
    [IO.Path]::GetExtension($outputPath) -ine '.json') { throw 'Expected a TEMP preview and a new TEMP JSON report' }
if ($SnapshotDirectory) {
    $SnapshotDirectory = (Get-MrCanonicalPath $SnapshotDirectory).TrimEnd([IO.Path]::DirectorySeparatorChar)
    if (!(Test-MrChildPath $SnapshotDirectory $temp) -or (Test-Path -LiteralPath $SnapshotDirectory)) {
        throw 'Snapshots require a fresh directory under TEMP'
    }
}
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
try {
    if ($identity.IsSystem -or ([Security.Principal.WindowsPrincipal]::new($identity)).IsInRole(
        [Security.Principal.WindowsBuiltInRole]::Administrator)) { throw 'An ordinary user is required' }
} finally { $identity.Dispose() }

# A separate desktop shares the logon session's Local namespace. Do not let
# this probe activate a user's existing preview. The worker checks again
# before each launch, in case another instance starts in between.
if ($Plan -or $Diagnostics) {
    $slot = $null
    try {
        if ([Threading.Mutex]::TryOpenExisting('Local\MemReduct.RsGui.Preview.Instance.v1', [ref]$slot)) {
            $blocked = [ordered]@{
                schema=if ($Diagnostics) { 'memreduct-diagnostics-uia/1' } else { 'memreduct-plan-uia/2' }
                status='blocked'; passed=$false
                exeSha256=(Get-FileHash -LiteralPath $exePath -Algorithm SHA256).Hash
                guiLaunched=$false; isolatedDesktop=$false; error='Preview slot occupied'
            }
            if ($Plan) { $blocked.plans = @(); $blocked.completedCases = 0 }
            else { $blocked.controls = @(); $blocked.launches = 0; $blocked.exits = 0 }
            $blocked | ConvertTo-Json | Set-Content -LiteralPath $outputPath -Encoding utf8NoBOM
            throw "Preview slot occupied. No GUI launched. Report: $outputPath"
        }
    } finally { if ($null -ne $slot) { $slot.Dispose() } }
}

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
    public static int Check(string shell,string scripts,string gui,string report,bool plan,bool diagnostics,bool keyboard,string snapshots) {
        string desktop="MemReductUIA-"+Guid.NewGuid().ToString("N");
        string script=System.IO.Path.Combine(scripts,"test-rust-uia.ps1");
        foreach(string value in new[]{shell,script,gui,report,snapshots})
            if (value.Contains("\"")) throw new ArgumentException("Unexpected quote in file name");
        var command=new StringBuilder("\""+shell+"\" -NoLogo -NoProfile -NonInteractive -File \""+
            script+"\" -Exe \""+gui+"\" -ReportPath \""+report+"\" "+(plan?"-Plan":diagnostics?"-Diagnostics":"-SwitchLanguage")+
            " -ExpectedDesktop "+desktop);
        if (keyboard) command.Append(" -Keyboard");
        if (snapshots.Length != 0) command.Append(" -SnapshotDirectory \""+snapshots+"\"");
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
$exitCode = [MrUiaTestDesktop]::Check((Join-Path $PSHOME 'pwsh.exe'),$PSScriptRoot,$exePath,$outputPath,
    [bool]$Plan,[bool]$Diagnostics,[bool]$Keyboard,[string]$SnapshotDirectory)
if (!(Test-Path -LiteralPath $outputPath)) { throw "No UIA report (exit $exitCode)" }
$result = Get-Content -Raw -LiteralPath $outputPath | ConvertFrom-Json
if ($exitCode -or !$result.passed -or !$result.isolatedDesktop -or
    $result.exeSha256 -ine (Get-FileHash -LiteralPath $exePath).Hash) {
    throw "UIA verification failed (exit $exitCode): $($result.error)"
}
if ($Diagnostics) {
    if ($result.schema -cne 'memreduct-diagnostics-uia/1' -or $result.status -cne 'passed' -or !$result.guiLaunched -or
        $result.launches -ne 4 -or $result.exits -ne 4 -or $result.controls.Count -ne 5 -or
        ($result.controls.language -join ',') -cne 'English,English,Русский,Русский,Русский' -or
        ($result.controls.checked -join ',') -cne '0,0,1,1,0' -or
        $result.event.schema -ne 2 -or $result.event.event -cne 'diagnostic_enabled' -or $result.event.lines -ne 1 -or
        $result.probe.schema -ne 2 -or $result.probe.event -cne 'diagnostic_check' -or $result.probe.lines -ne 2) {
        throw 'Incomplete diagnostic logging verification'
    }
    foreach ($name in @(
        'catalogMatches', 'absentByDefault', 'cancelUnchanged', 'profile_enable', 'oneLine', 'enabledEvent',
        'onlyDiagnosticFlagChanged', 'profile_repeat', 'repeatUnchanged', 'languageUnchangedLog',
        'restartUnchangedLog', 'profile_disable', 'disablePreservesLog', 'finalLogUnchanged', 'noCleanupLog',
        'watchControl', 'observeOnly', 'observeOff', 'compareTool', 'testButton', 'lockedNoWrite',
        'probeWritten', 'v1Preserved', 'draftOptOut', 'directCompared', 'draftCompared', 'compareUnchanged',
        'incompletePreserved', 'limitPreserved', 'lowObserved', 'blockedHistory', 'historyPreserved',
        'pending_cancel', 'pending_enable', 'pending_disable', 'stableRecoveryHint'
    )) {
        if ($result.checks.$name -ne $true) { throw "Missing or failed diagnostic check $name" }
    }
    foreach ($row in $result.controls) {
        if ($row.tab -ne 5 -or $row.toggleId -ne 2336 -or $row.pathId -ne 2337 -or !$row.visible -or
            !$row.localized -or !$row.pathMatches -or !$row.readOnly -or !$row.focusable -or $row.legacyChecked -ne 0) {
            throw 'Unexpected diagnostics controls'
        }
    }
    Write-Host "PASS isolated diagnostics UIA, observation, history interlock, English and Russian, 4 launches and two JSONL events. Report: $outputPath"
    exit 0
}
if ($Plan) {
    if ($result.schema -cne 'memreduct-plan-uia/2' -or $result.status -ne 'passed' -or !$result.guiLaunched -or
        $result.completedCases -ne 3 -or ($result.plans.language -join ',') -cne 'English,Русский,العربية' -or
        ($result.plans.mask -join ',') -cne '0x80,0x100,0xFF' -or
        ($result.plans.cleanCaption -join ',') -cne 'Clean memory,Очистить память,محو الذاكرة') {
        throw 'Missing plan languages'
    }
    foreach ($case in $result.plans) {
        if ($case.planCommand -ne 208 -or $case.cleanButton -ne 203 -or $case.closeButton -ne 8 -or
            $null -ne $case.actionButton -or !$case.closeFocused -or
            !$case.escape -or !$case.focusReturned -or !$case.profileUnchanged -or
            $case.rtl -ne ($case.language -ceq 'العربية')) { throw 'Incomplete plan verification' }
    }
    Write-Host "PASS isolated plan UIA, English, Russian and Arabic. Report: $outputPath"
    exit 0
}
if ($SnapshotDirectory) {
    $languages = if ($Keyboard) { 'en','ru','ar','ro','tr' } else { 'en','ru','ro','tr' }
    $views = foreach ($language in $languages) {
        foreach ($size in 'page','min') {
            foreach ($page in 0..4) { "$language-$size-$page"; "$language-$size-$page" }
        }
    }
    if (($result.panelChecks -join ',') -cne ($views -join ',') -or
        $result.visibleLogNames.Count -ne 2 * $languages.Count -or !$result.contrast.invalidDraftPreserved) {
        throw 'Incomplete panel, log name or contrast checks'
    }
    foreach ($row in $result.visibleLogNames) {
        if (!$row.fullTextPreserved -or $row.startX -lt 0 -or $row.endX -lt 0 -or
            $row.startX -ge $row.width -or $row.endX -ge $row.width) { throw 'Clipped log file name' }
    }
}
$observations = if ($Keyboard) { 24 } else { 20 }
if (!$result.immediateEdit.native -or !$result.immediateEdit.automation -or $result.fields.Count -ne $observations) {
    throw 'Incomplete Settings verification'
}
if ($Keyboard) {
    if (($result.keyboard.language -join ',') -cne 'English,Русский,العربية') { throw 'Missing keyboard cases' }
    foreach ($row in $result.keyboard) {
        if (!$row.tabFocused -or !$row.cancelledWarningWithEscapeAndEnter -or
            ($row.visited -join ',') -cne '0,1,2,3,4,3,2,1,0' -or
            $row.rtl -ne ($row.language -ceq 'العربية')) { throw 'Incomplete keyboard navigation' }
    }
}
Write-Host "PASS isolated UIA, $observations visible field observations and direct native/UIA readback. Report: $outputPath"
exit 0
