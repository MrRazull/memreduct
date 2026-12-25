#Requires -Version 7.0
<#
    Checks localized accessible names on live, visible controls. All input is
    directed to HWNDs of the child process. No SendKeys or system-wide input.
    -Keyboard adds focus, navigation and cancellation checks in English,
    Russian and Arabic. Use an ordinary interactive desktop with the preview
    slot free. No admin action, autostart button or cleanup command is used.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Exe,
    [string]$Repo = (Split-Path -Parent $PSScriptRoot),
    [switch]$SwitchLanguage,
    [switch]$Keyboard,
    [string]$ReportPath
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'gui-desktop-probes.ps1')
. (Join-Path $PSScriptRoot 'memreduct-paths.ps1')
Add-Type -AssemblyName UIAutomationClient,UIAutomationTypes
if (-not ('PreviewInput' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Text;
public static class PreviewInput {
    [StructLayout(LayoutKind.Sequential)]
    struct GuiInfo {
        public int size, flags;
        public IntPtr active, focus, capture, menuOwner, moveSize, caret;
        public int left, top, right, bottom;
    }
    [DllImport("user32.dll", SetLastError=true)]
    static extern uint GetWindowThreadProcessId(IntPtr hwnd, out int pid);
    [DllImport("user32.dll", SetLastError=true)]
    static extern bool GetGUIThreadInfo(uint threadId, ref GuiInfo info);
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] public static extern int GetDlgCtrlID(IntPtr hwnd);
    [DllImport("user32.dll")] public static extern uint GetDpiForWindow(IntPtr hwnd);
    [DllImport("user32.dll", EntryPoint="GetWindowLongW")]
    static extern int GetWindowLong(IntPtr hwnd, int index);
    [DllImport("user32.dll")] static extern uint MapVirtualKeyW(uint code, uint kind);
    [DllImport("user32.dll", SetLastError=true)]
    static extern bool PostMessageW(IntPtr hwnd, uint message, UIntPtr param, IntPtr data);
    [DllImport("user32.dll", EntryPoint="SendMessageTimeoutW", CharSet=CharSet.Unicode, SetLastError=true)]
    static extern IntPtr SendText(IntPtr hwnd, uint message, UIntPtr param, StringBuilder data,
        uint flags, uint timeout, out IntPtr result);

    static uint Thread(IntPtr hwnd, int pid) {
        uint tid = GetWindowThreadProcessId(hwnd, out int actual);
        if (tid == 0 || actual != pid) throw new InvalidOperationException("Not a preview test window");
        return tid;
    }
    public static bool Rtl(IntPtr hwnd) => (GetWindowLong(hwnd, -20) & 0x00402000) == 0x00402000;
    public static IntPtr Focus(IntPtr parent, int pid) {
        var info = new GuiInfo { size = Marshal.SizeOf<GuiInfo>() };
        if (!GetGUIThreadInfo(Thread(parent, pid), ref info)) throw new Win32Exception();
        return info.active == parent ? info.focus : IntPtr.Zero;
    }
    public static void Key(IntPtr hwnd, int pid, uint key) {
        Thread(hwnd, pid);
        uint code = 1 | (MapVirtualKeyW(key, 0) << 16);
        if (key == 0x25 || key == 0x27) code |= 0x01000000;
        if (!PostMessageW(hwnd, 0x100, (UIntPtr)key, (IntPtr)code) ||
            !PostMessageW(hwnd, 0x101, (UIntPtr)key, (IntPtr)unchecked((int)(code | 0xc0000000))))
            throw new Win32Exception();
    }
    static string Exchange(IntPtr hwnd, int pid, uint message, int param, StringBuilder data) {
        Thread(hwnd, pid);
        if (SendText(hwnd, message, (UIntPtr)param, data, 0x22, 3000, out var result) == IntPtr.Zero ||
            result.ToInt64() < 0 || (message == 0x0c && result == IntPtr.Zero))
            throw new InvalidOperationException("Native text operation failed");
        return data.ToString();
    }
    public static string Text(IntPtr hwnd, int pid) =>
        Exchange(hwnd, pid, 0x0d, 1024, new StringBuilder(1024));
    public static string Item(IntPtr hwnd, int pid, int index, int length) =>
        Exchange(hwnd, pid, 0x0148, index, new StringBuilder(checked(length + 1)));
    public static void SetEdit(IntPtr hwnd, int pid, string text) =>
        Exchange(hwnd, pid, 0x0c, 0, new StringBuilder(text));
}
'@
}

function Assert-Equal($Actual, $Expected, [string]$Description) {
    if ([string]$Actual -cne [string]$Expected) {
        throw "$Description expected [$Expected], got [$Actual]"
    }
}

function Wait-For([string]$Description, [scriptblock]$Probe) {
    $clock = [Diagnostics.Stopwatch]::StartNew()
    do {
        if ($process.HasExited) { throw "Preview exited while waiting for $Description ($($process.ExitCode))" }
        $result = & $Probe
        if ($result) { return $result }
        Start-Sleep -Milliseconds 20
    } while ($clock.ElapsedMilliseconds -lt 7000)
    throw "Timeout waiting for $Description"
}

function Get-Control([string]$Class, [int]$Id) {
    $handle = [MemReductDesktopTest]::FindControl($settings, $Class, $Id)
    if ($handle -eq [IntPtr]::Zero) { throw "Missing $Class $Id" }
    if (-not [MemReductDesktopTest]::IsWindowVisible($handle)) { throw "Hidden $Class $Id" }
    return $handle
}

function Open-Settings([switch]$Tray) {
    if ($Tray) { [MemReductDesktopTest]::Post($main, 0x111, 168, $process.Id) }
    else { [MemReductDesktopTest]::PostFunctionKey($main, 0x71, $process.Id) }
    $script:settings = Wait-For 'visible Settings' {
        $window = [MemReductDesktopTest]::FindWindow($process.Id, $main)
        if ([MemReductDesktopTest]::IsWindowVisible($window)) { $window }
    }
    $script:tab = Get-Control 'SysTabControl32' 0
    Assert-Equal ([MemReductDesktopTest]::Send($tab, 0x1304, 0, $process.Id)) 5 'Tab count'
    $script:element = [Windows.Automation.AutomationElement]::FromHandle($settings)
    Assert-Equal $element.Current.ProcessId $process.Id 'Settings UIA root PID'
}

function Select-Page([int]$Index) {
    # TCM_SETCURFOCUS asks the tab to issue its own TCN_SELCHANGE in the
    # target address space. Never pass a cross-process pointer in WM_NOTIFY.
    $null = [MemReductDesktopTest]::Send($tab, 0x1330, $Index, $process.Id)
    $null = Wait-For "selection of page $Index" {
        [MemReductDesktopTest]::Send($tab, 0x130b, 0, $process.Id) -eq $Index
    }
    $null = Get-Control (@('Button','Button','Button','Edit','Button')[$Index]) (@(2300,2304,2318,2328,2334)[$Index])
}

function Set-Language([string]$Language) {
    Select-Page 0
    $combo = Get-Control 'ComboBox' 2303
    $count = [MemReductDesktopTest]::Send($combo, 0x146, 0, $process.Id)
    for ($i = 0; $i -lt $count; $i++) {
        $len = [MemReductDesktopTest]::Send($combo, 0x149, $i, $process.Id)
        if ($len -lt 0 -or $len -gt 1024) { throw 'Malformed language item' }
        if ([PreviewInput]::Item($combo, $process.Id, $i, $len) -ceq $Language) {
            Assert-Equal ([MemReductDesktopTest]::Send($combo, 0x14e, $i, $process.Id)) $i 'CB_SETCURSEL'
            $apply = Get-Control 'Button' 201
            $null = [MemReductDesktopTest]::Send($settings, 0x111, 201, $process.Id, $apply)
            $null = Wait-For "Apply $Language" {
                [IO.File]::ReadAllText($profileFile) -cmatch ("(?m)^Language=" + [regex]::Escape($Language) + "\r?$")
            }
            return
        }
    }
    throw "Missing language $Language"
}

function Test-Names([string]$Phase, [string]$Language, [string]$Threshold = '90') {
    $labels = switch ($Language) {
        'English' { 'Select language:'; 'Clean when above: (%)'; 'Clean every: (min.)'; 'Clean memory:' }
        'Русский' { 'Выберите язык:'; 'Очистка при заполнении: (%)'; 'Очистка каждые: (мин.)'; 'Очистка памяти:' }
        'العربية' { 'إختيار اللغة:'; 'تنظيف عندما تكون أكبر من: (٪)'; 'تنظيف كل: (دقيقة)'; 'مسح الذاكرة:' }
        default { throw "No assertions for $Language" }
    }
    $values = @($Language, $Threshold, '30', '624')
    Assert-Equal ([PreviewInput]::Rtl($settings)) ($Language -ceq 'العربية') "$Phase RTL"
    for ($i = 0; $i -lt 4; $i++) {
        if ($i -lt 2) { Select-Page $i }
        $id = @(2303,2313,2315,2317)[$i]
        $class = @('ComboBox','Edit','Edit','msctls_hotkey32')[$i]
        $handle = Get-Control $class $id
        $target = [Windows.Automation.AutomationElement]::FromHandle($handle)
        $current = $target.Current
        $name = $current.Name
        $value = if ($id -eq 2317) { [string][MemReductDesktopTest]::Send($handle, 0x402, 0, $process.Id) }
                 else { [PreviewInput]::Text($handle, $process.Id) }
        $pattern = $null
        $hasValue = $target.TryGetCurrentPattern([Windows.Automation.ValuePattern]::Pattern, [ref]$pattern)
        $report.fields.Add([ordered]@{
            phase=$Phase; id=$id; name=$name; value=$value; visible=$true
            uiaType=$current.ControlType.ProgrammaticName; uiaFocusable=$current.IsKeyboardFocusable
            valuePattern=$hasValue; offscreen=$current.IsOffscreen
        })
        Assert-Equal $current.ProcessId $process.Id "$Phase $id PID"
        Assert-Equal $name $labels[$i] "$Phase $id UIA Name"
        Assert-Equal $value $values[$i] "$Phase $id native value"
        $role = @('ComboBox','Edit','Edit','Custom')[$i]
        Assert-Equal $current.ControlType.ProgrammaticName "ControlType.$role" "$Phase $id role"
        Assert-Equal $current.IsKeyboardFocusable $true "$Phase $id focusable"
        Assert-Equal $current.IsOffscreen $false "$Phase $id visible to UIA"
        if ($class -ceq 'Edit') {
            Assert-Equal $hasValue $true "$Phase $id ValuePattern"
            Assert-Equal $pattern.Current.Value $value "$Phase $id UIA value"
            Assert-Equal $pattern.Current.IsReadOnly $false "$Phase $id writable"
        }
    }
    Write-Host "PASS $Phase ($Language), 4 visible fields and native values"
}

function Close-Settings([switch]$Escape) {
    if ($Escape) {
        $focus = [PreviewInput]::Focus($settings, $process.Id)
        [PreviewInput]::Key($focus, $process.Id, 0x1b)
    } else {
        [MemReductDesktopTest]::Post($settings, 0x10, 0, $process.Id)
    }
    $null = Wait-For 'hide Settings' { -not [MemReductDesktopTest]::IsWindowVisible($settings) }
}

function Test-Navigation([string]$Language) {
    Select-Page 0
    $initial = [PreviewInput]::Focus($settings, $process.Id)
    $state = [ordered]@{
        language=$Language; tabFocused=($initial -eq $tab); foreground=([PreviewInput]::GetForegroundWindow() -eq $settings)
        dpi=[PreviewInput]::GetDpiForWindow($settings); rtl=[PreviewInput]::Rtl($settings)
        visited=[Collections.Generic.List[int]]::new()
    }
    $report.keyboard.Add($state)
    Assert-Equal $initial $tab "Focus on $Language Settings tab"
    $state.visited.Add(0)
    foreach ($index in @(1,2,3,4,3,2,1,0)) {
        $current = [MemReductDesktopTest]::Send($tab, 0x130b, 0, $process.Id)
        # Posted VK messages are already logical keys. Check layout separately.
        $key = if ($index -gt $current) { 0x27 } else { 0x25 }
        [PreviewInput]::Key($tab, $process.Id, $key)
        $null = Wait-For "$Language arrow from $current to $index" {
            [MemReductDesktopTest]::Send($tab, 0x130b, 0, $process.Id) -eq $index
        }
        $null = Get-Control (@('Button','Button','Button','Edit','Button')[$index]) (@(2300,2304,2318,2328,2334)[$index])
        $state.visited.Add($index)
    }
    $check = Get-Control 'Button' 2300
    [PreviewInput]::Key($tab, $process.Id, 9)
    $null = Wait-For 'Tab to first checkbox' { [PreviewInput]::Focus($settings, $process.Id) -eq $check }
    $before = [MemReductDesktopTest]::Send($check, 0xf0, 0, $process.Id)
    foreach ($expected in @((1 - $before), $before)) {
        [PreviewInput]::Key($check, $process.Id, 0x20)
        $null = Wait-For "Space toggles checkbox to $expected" {
            [MemReductDesktopTest]::Send($check, 0xf0, 0, $process.Id) -eq $expected
        }
    }
    Close-Settings -Escape
    $button = [MemReductDesktopTest]::FindControl($main, 'Button', 152)
    $null = Wait-For 'return focus to Settings button' { [PreviewInput]::Focus($main, $process.Id) -eq $button }
    Open-Settings -Tray
    Assert-Equal ([PreviewInput]::Focus($settings, $process.Id)) $tab 'Tray Settings focus'
    Write-Host "PASS $Language Settings keyboard, focus, arrows, Tab, Space and Escape"
}

$temp = Get-MrCanonicalPath ([IO.Path]::GetTempPath())
$root = Join-Path $temp ('memreduct-uia-' + [guid]::NewGuid().ToString('N'))
if (!$ReportPath) { $ReportPath = Join-Path $root 'uia.json' }
$ReportPath = Get-MrCanonicalPath $ReportPath
if (-not (Test-MrChildPath $ReportPath $temp) -or (Test-Path -LiteralPath $ReportPath) -or
    [IO.Path]::GetExtension($ReportPath) -ine '.json') { throw 'ReportPath must name a new JSON file under TEMP' }
if ([MemReductDesktopTest]::IsElevated([Diagnostics.Process]::GetCurrentProcess().SafeHandle)) {
    throw 'UI Automation checks require an ordinary token'
}
$mutex = $null
try {
    if ([Threading.Mutex]::TryOpenExisting('Local\MemReduct.RsGui.Preview.Instance.v1', [ref]$mutex) -or
        [MemReductDesktopTest]::FindWindow(0, [IntPtr]::Zero) -ne [IntPtr]::Zero) { throw 'Preview slot occupied' }
} finally { if ($null -ne $mutex) { $mutex.Dispose() } }
$exePath = Get-MrCanonicalPath $Exe
$testExe = Join-Path $root 'memreduct-rs-gui.exe'
$catalog = Join-Path $Repo 'bin\memreduct.lng'
$profileFile = Join-Path $root 'memreduct-rs-preview.ini'
$report = [ordered]@{
    schema='memreduct-uia/1'; exeSha256=(Get-FileHash -LiteralPath $exePath).Hash
    catalogSha256=(Get-FileHash -LiteralPath $catalog).Hash; fields=[Collections.Generic.List[object]]::new()
    keyboard=[Collections.Generic.List[object]]::new(); passed=$false; error=$null
}
$process = $null
try {
    $null = New-Item -ItemType Directory -Path $root
    Copy-Item -LiteralPath $exePath -Destination $testExe
    Copy-Item -LiteralPath $catalog -Destination (Join-Path $root 'memreduct.lng')
    Assert-Equal (Get-FileHash -LiteralPath $testExe).Hash $report.exeSha256 'EXE hash'
    [IO.File]::WriteAllText((Join-Path $root 'portable.dat'), 'MemReduct.RustPreview.Profile.v1', [Text.Encoding]::ASCII)
    [IO.File]::WriteAllLines($profileFile, @(
        '[memreduct]', 'Language=English', 'IsStartMinimized=0', 'AlwaysOnTop=0',
        'AutoreductEnable=0', 'AutoreductValue=90','AutoreductIntervalEnable=0',
        'AutoreductIntervalValue=30','ReductMask2=0x81','IsAllowStandbyListCleanup=0',
        'HotkeyCleanEnable=0','HotkeyClean=624','IsLoadOnStartup=0','CheckUpdatesPeriod=0'
    ))
    $options = [Diagnostics.ProcessStartInfo]::new($testExe)
    $options.UseShellExecute = $false
    $options.WorkingDirectory = $root
    $options.Environment['APPDATA'] = Join-Path $root 'roaming'
    $options.Environment['LOCALAPPDATA'] = Join-Path $root 'local'
    $process = [Diagnostics.Process]::Start($options)
    if ([MemReductDesktopTest]::IsElevated($process.SafeHandle)) { throw 'Unexpected elevated preview' }
    $main = Wait-For 'main window' {
        $window = [MemReductDesktopTest]::FindWindow($process.Id, [IntPtr]::Zero)
        if ([MemReductDesktopTest]::IsWindowVisible($window)) { $window }
    }
    Open-Settings
    Test-Names 'initial' 'English'
    if ($Keyboard) { Test-Navigation 'English' }
    if ($SwitchLanguage -or $Keyboard) {
        Set-Language 'Русский'
        Test-Names 'applied' 'Русский'
        $edit = Get-Control 'Edit' 2313
        [PreviewInput]::SetEdit($edit, $process.Id, '85')
        Test-Names 'edited' 'Русский' '85'
        $field = [Windows.Automation.AutomationElement]::FromHandle($edit)
        $field.GetCurrentPattern([Windows.Automation.ValuePattern]::Pattern).SetValue('84')
        Test-Names 'edited-via-uia' 'Русский' '84'
        Close-Settings
        Open-Settings
        Test-Names 'reopened' 'Русский'
        if ($Keyboard) {
            Test-Navigation 'Русский'
            Set-Language 'العربية'
            Test-Names 'rtl' 'العربية'
            Test-Navigation 'العربية'
        }
    }
    $report.descendants = $element.FindAll([Windows.Automation.TreeScope]::Descendants,
        [Windows.Automation.Condition]::TrueCondition).Count
    if ($report.descendants -eq 0) { throw 'Empty Settings UIA tree' }
    Close-Settings
    [MemReductDesktopTest]::Post($main, 0x111, 171, $process.Id)
    if (!$process.WaitForExit(7000) -or $process.ExitCode -ne 0) { throw 'Preview did not exit normally' }
    $report.passed = $true
} catch {
    $report.error = $_.Exception.Message
    throw
} finally {
    if ($null -ne $process) {
        if (!$process.HasExited) { $process.Kill(); $null = $process.WaitForExit(5000) }
        $process.Dispose()
    }
    $report | ConvertTo-Json -Depth 7 | Set-Content -LiteralPath $ReportPath -Encoding utf8NoBOM
    Write-Host "UIA report $ReportPath"
}
