#Requires -Version 7.0
<#
    Checks localized accessible names on live, visible controls. All input is
    directed to HWNDs of the child process. No SendKeys or system-wide input.
    -Keyboard adds focus, navigation and cancellation checks in English,
    Russian and Arabic. -SnapshotDirectory captures only the owned windows
    using PrintWindow. Use an ordinary interactive desktop with the preview
    slot free. No admin action, autostart button or cleanup command is used.
    -Plan runs a separate, read-only scenario on three synthetic profiles
    through test-rust-uia-isolated.ps1 on a named test desktop only.
    It reads the cleanup button without invoking it. Only the dedicated
    preview command opens the read-only plan, which is dismissed with Esc.
    -Diagnostics uses the isolated desktop and a fresh portable profile to
    verify logging through Apply, cancellation, language changes and restarts.
    The report records comparisons and the validated event without file paths.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Exe,
    [string]$Repo = (Split-Path -Parent $PSScriptRoot),
    [switch]$SwitchLanguage,
    [switch]$Keyboard,
    [switch]$Plan,
    [switch]$Diagnostics,
    [string]$SnapshotDirectory,
    [ValidatePattern('^MemReductUIA-[a-f0-9]{32}$')][string]$ExpectedDesktop,
    [string]$ReportPath
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if ($Plan -and ($Keyboard -or $SwitchLanguage)) { throw 'Use -Plan separately from the settings tests' }
if ($Plan -and !$ExpectedDesktop) { throw 'Use test-rust-uia-isolated.ps1 -Plan on a separate test desktop' }
if ($Diagnostics -and ($Plan -or $Keyboard -or $SwitchLanguage -or $SnapshotDirectory -or !$ExpectedDesktop)) {
    throw 'Use test-rust-uia-isolated.ps1 -Diagnostics as a separate test'
}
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
    [DllImport("user32.dll")] static extern IntPtr GetThreadDesktop(uint threadId);
    [DllImport("kernel32.dll")] static extern uint GetCurrentThreadId();
    [DllImport("user32.dll", CharSet=CharSet.Unicode)]
    static extern bool GetUserObjectInformationW(IntPtr handle, int index, StringBuilder value, uint bytes, out uint size);
    static bool ThreadDesktopIs(uint threadId, string expected) {
        var buffer = new StringBuilder(128);
        return GetUserObjectInformationW(GetThreadDesktop(threadId),2,buffer,256,out _) &&
            String.Equals(buffer.ToString(),expected,StringComparison.OrdinalIgnoreCase);
    }
    public static bool OnDesktop(IntPtr hwnd, int pid, string expected) =>
        ThreadDesktopIs(Thread(hwnd,pid),expected);
    public static bool OnTestDesktop(string expected) => ThreadDesktopIs(GetCurrentThreadId(),expected);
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
    public static bool LayoutRtl(IntPtr hwnd) => (GetWindowLong(hwnd, -20) & 0x00400000) != 0;
    public static bool TabStop(IntPtr hwnd) => (GetWindowLong(hwnd, -16) & 0x00010000) != 0;
    public static void CompareDraft(IntPtr parent, IntPtr button, int pid) {
        if (Thread(parent, pid) != Thread(button, pid) || GetDlgCtrlID(button) != 205 ||
            Text(button, pid) != "Compare commands…")
            throw new InvalidOperationException("Not the compare button");
        if (!PostMessageW(button, 0x00F5, UIntPtr.Zero, IntPtr.Zero)) throw new Win32Exception();
    }
    public static IntPtr Focus(IntPtr parent, int pid) {
        var info = new GuiInfo { size = Marshal.SizeOf<GuiInfo>() };
        if (!GetGUIThreadInfo(Thread(parent, pid), ref info)) throw new Win32Exception();
        return info.active == parent ? info.focus : IntPtr.Zero;
    }
    public static void Key(IntPtr hwnd, int pid, uint key) {
        Thread(hwnd, pid);
        uint code = 1 | (MapVirtualKeyW(key, 0) << 16);
        if (key == 0x25 || key == 0x27) code |= 0x01000000;
        if (!PostMessageW(hwnd, 0x100, (UIntPtr)key, (IntPtr)code)) throw new Win32Exception();
        // A modal dialog may destroy its Cancel button on key-down. Never
        // redirect the key-up to a recycled handle. The caller must still
        // verify dismissal, focus and the byte-for-byte unchanged profile.
        bool dismiss = key == 0x1b || key == 0x0d;
        uint thread = GetWindowThreadProcessId(hwnd, out int owner);
        if (dismiss && thread == 0) return;
        if (owner != pid || thread == 0) throw new InvalidOperationException("Lost keyboard target");
        if (!PostMessageW(hwnd, 0x101, (UIntPtr)key, (IntPtr)unchecked((int)(code | 0xc0000000)))) {
            int error = Marshal.GetLastWin32Error();
            if (!dismiss || error != 1400 || GetWindowThreadProcessId(hwnd, out _) != 0)
                throw new Win32Exception(error);
        }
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
        'English' { 'Select language:'; 'Clean at or above: (%)'; 'Clean every: (min.)'; 'Clean memory:' }
        'Русский' { 'Выберите язык:'; 'Очистка при загрузке от: (%)'; 'Очистка каждые: (мин.)'; 'Очистка памяти:' }
        'العربية' { 'إختيار اللغة:'; 'تنظيف عند بلوغ النسبة: (٪)'; 'تنظيف كل: (دقيقة)'; 'مسح الذاكرة:' }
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
        $matchesFixture = $value -ceq $values[$i]
        $report.fields.Add([ordered]@{
            phase=$Phase; id=$id; name=$name; value=$(if ($matchesFixture) { $value } else { '<unexpected>' }); visible=$true
            uiaType=$current.ControlType.ProgrammaticName; uiaFocusable=$current.IsKeyboardFocusable
            valuePattern=$hasValue; offscreen=$current.IsOffscreen
        })
        Assert-Equal $current.ProcessId $process.Id "$Phase $id PID"
        Assert-Equal $name $labels[$i] "$Phase $id UIA Name"
        if (!$matchesFixture) { throw "$Phase $id native value differs from fixture (length $($value.Length))" }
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
    # The warning concerns a draft setting only. Auto cleanup is disabled.
    # Never choose OK. Check the dialog's real default is Cancel before Enter.
    Select-Page 4
    $allow = Get-Control 'Button' 2334
    Assert-Equal ([MemReductDesktopTest]::Send($allow, 0xf0, 0, $process.Id)) 0 'Initial standby permission'
    $saved = (Get-FileHash -LiteralPath $profileFile).Hash
    $null = [MemReductDesktopTest]::Send($allow, 0xf1, 1, $process.Id)
    foreach ($key in 0x1b,0x0d) {
        $focused = [PreviewInput]::Focus($settings, $process.Id)
        Assert-Equal $focused $tab 'Tab focus before default Apply'
        [PreviewInput]::Key($tab, $process.Id, 0x0d)
        $warning = Wait-For 'warning for draft standby permission' {
            $dialog = [MemReductDesktopTest]::FindOwnedDialog($process.Id, $settings)
            if ([MemReductDesktopTest]::IsWindowVisible($dialog)) { $dialog }
        }
        $cancel = Wait-For 'Cancel as the safe default' {
            $focusedButton = [PreviewInput]::Focus($warning, $process.Id)
            if ($focusedButton -and [PreviewInput]::GetDlgCtrlID($focusedButton) -eq 2) { $focusedButton }
        }
        [PreviewInput]::Key($cancel, $process.Id, $key)
        $null = Wait-For 'dismissed warning' {
            ![MemReductDesktopTest]::IsWindowVisible($warning)
        }
        $null = Wait-For 'focus after Cancel' { [PreviewInput]::Focus($settings,$process.Id) -eq $tab }
        Assert-Equal (Get-FileHash -LiteralPath $profileFile).Hash $saved 'Cancelled draft left profile intact'
    }
    $null = [MemReductDesktopTest]::Send($allow, 0xf1, 0, $process.Id)
    $state.cancelledWarningWithEscapeAndEnter = $true
    Select-Page 0
    Write-Host "PASS $Language Settings focus, arrows, Tab, Space, default Apply and warning Escape/Enter"
}

$temp = Get-MrCanonicalPath ([IO.Path]::GetTempPath())
function Test-VisibleLogName([string]$Size) {
    $field = Get-Control 'Edit' 2337
    $path = [PreviewInput]::Text($field,$process.Id)
    $expected = [IO.Path]::ChangeExtension($profileFile, 'diagnostics.v2.jsonl')
    if ($path -ine $expected) { throw "Unexpected log path on $Size" }
    # For single-line EDIT, EM_GETFIRSTVISIBLELINE returns the first visible
    # character. Check both ends of the file name with EM_POSFROMCHAR too.
    $start = $path.Length - [IO.Path]::GetFileName($path).Length
    $first = [MemReductDesktopTest]::Send($field,0xCE,0,$process.Id)
    $rect = [int[]]::new(4)
    if (![PreviewCapture]::GetClientRect($field,$rect) -or $first -lt 0 -or $first -gt $start) {
        throw "Log name scrolled out of view on $Size (first=$first start=$start)"
    }
    $positions = foreach ($index in $start,($path.Length-1)) {
        $x = [MemReductDesktopTest]::Send($field,0xD6,$index,$process.Id) -band 0xffff
        if ($x -ge 0x8000) { $x -= 0x10000 }
        if ($x -lt 0 -or $x -ge $rect[2]) { throw "Log name clipped on $Size (x=$x width=$($rect[2]))" }
        $x
    }
    $report.visibleLogNames.Add([ordered]@{
        view=$Size; width=$rect[2]; startX=$positions[0]; endX=$positions[1]; fullTextPreserved=$true
    })
}

function Save-PreviewWindows([string]$Prefix) {
    if (!$SnapshotDirectory) { return }
    Close-Settings
    Save-PreviewWindow $main "$Prefix-main"
    if ($Prefix -eq 'ru') {
        $initial = [PreviewCapture]::ResizeOwned($main, $process.Id, 510, 452)
        try { Save-PreviewWindow $main "$Prefix-main-min" }
        finally { $null = [PreviewCapture]::ResizeOwned($main, $process.Id, $initial[0], $initial[1]) }
    }
    Open-Settings
    foreach ($index in 0..4) {
        Select-Page $index
        Save-PreviewWindow $settings "$Prefix-page-$index"
        if ($index -eq 4) { Test-VisibleLogName "$Prefix-page" }
        if ($index -eq 2 -and $Prefix -eq 'ru') {
            $background = Get-Control 'Edit' 2324
            $original = [PreviewInput]::Text($background, $process.Id)
            $hash = (Get-FileHash -LiteralPath $profileFile).Hash
            [PreviewInput]::SetEdit($background,$process.Id,'#9127E0')
            Save-PreviewWindow $settings 'ru-color-draft'
            [PreviewInput]::SetEdit($background,$process.Id,$original)
            Assert-Equal (Get-FileHash -LiteralPath $profileFile).Hash $hash 'Unapplied swatch'
            $tool = Get-Control 'Button' 205
            Assert-Equal ([PreviewInput]::Text($tool,$process.Id)) 'Повысить контраст' 'Contrast tool'
            $warning = Get-Control 'Edit' 2325
            $danger = Get-Control 'Edit' 2326
            $oldWarning = [PreviewInput]::Text($warning,$process.Id)
            $oldDanger = [PreviewInput]::Text($danger,$process.Id)
            # Even a late invalid field must prevent edits to earlier valid ones.
            [PreviewInput]::SetEdit($danger,$process.Id,'#XYZ')
            $null = [MemReductDesktopTest]::SendAndWait($settings,0x111,205,$process.Id,$tool,10000)
            Assert-Equal ([PreviewInput]::Text($danger,$process.Id)) '#XYZ' 'Invalid draft preserved'
            Assert-Equal ([PreviewInput]::Text($warning,$process.Id)) $oldWarning 'No partial color correction'
            Assert-Equal (Get-FileHash -LiteralPath $profileFile).Hash $hash 'Invalid contrast left profile intact'
            [PreviewInput]::SetEdit($danger,$process.Id,$oldDanger)
            $null = [MemReductDesktopTest]::SendAndWait($settings,0x111,205,$process.Id,$tool,10000)
            $newWarning = [PreviewInput]::Text($warning,$process.Id)
            $newDanger = [PreviewInput]::Text($danger,$process.Id)
            if ($oldWarning -ceq $newWarning -or $oldDanger -ceq $newDanger) { throw 'Contrast not corrected' }
            Assert-Equal ([PreviewInput]::Text($background,$process.Id)) $original 'Good contrast left alone'
            Save-PreviewWindow $settings 'ru-contrast-draft'
            $null = [MemReductDesktopTest]::SendAndWait($settings,0x111,205,$process.Id,$tool,10000)
            Assert-Equal ([PreviewInput]::Text($warning,$process.Id)) $newWarning 'Idempotent warning color'
            Assert-Equal ([PreviewInput]::Text($danger,$process.Id)) $newDanger 'Idempotent critical color'
            Assert-Equal (Get-FileHash -LiteralPath $profileFile).Hash $hash 'Unapplied contrast'
            Close-Settings
            Open-Settings
            Select-Page 2
            Assert-Equal ([PreviewInput]::Text((Get-Control 'Edit' 2325),$process.Id)) $oldWarning 'Cancel warning color'
            Assert-Equal ([PreviewInput]::Text((Get-Control 'Edit' 2326),$process.Id)) $oldDanger 'Cancel critical color'
            $report.contrast = [ordered]@{ original=@($oldWarning,$oldDanger); corrected=@($newWarning,$newDanger)
                invalidDraftPreserved=$true; goodPairPreserved=$true; idempotent=$true; profileUnchanged=$true; cancelRestored=$true }
        }
    }
    $initial = [PreviewCapture]::ResizeOwned($settings, $process.Id, 570, 458)
    try {
        foreach ($index in 0..4) {
            Select-Page $index
            Save-PreviewWindow $settings "$Prefix-min-$index"
            if ($index -eq 4) { Test-VisibleLogName "$Prefix-min" }
        }
    } finally { $null = [PreviewCapture]::ResizeOwned($settings, $process.Id, $initial[0], $initial[1]) }
    Select-Page 0
}
function Assert-PreviewPanel([string]$Name) {
    if ($Name -notmatch '-(page|min)-([0-4])$') { return }
    $page = [int]$Matches[2]
    $apply = Get-Control 'Button' 201
    $applyText = [PreviewInput]::Text($apply,$process.Id)
    if (!$applyText -or ![Windows.Automation.AutomationElement]::FromHandle($apply).Current.IsEnabled) {
        throw "Apply unavailable on $Name"
    }
    if ($page) {
        $tool = Get-Control 'Button' 205
        if (![PreviewInput]::Text($tool,$process.Id)) { throw "Missing page action on $Name" }
    }
    $report.panelChecks.Add($Name)
}

function Save-PreviewWindow([IntPtr]$Window, [string]$Name) {
    Assert-PreviewPanel $Name
    Start-Sleep -Milliseconds 280
    $previous = [PreviewCapture]::SetThreadDpiAwarenessContext([IntPtr](-4))
    try {
        $rect = [int[]]::new(4)
        if ($process.HasExited -or ![PreviewCapture]::GetWindowRect($Window, $rect) -or
            ![MemReductDesktopTest]::IsWindowVisible($Window)) { throw "Invalid target $Name" }
        $width = $rect[2] - $rect[0]
        $height = $rect[3] - $rect[1]
        if ($width -notin 1..4096 -or $height -notin 1..4096) { throw 'Invalid window size' }
        $bitmap = [Drawing.Bitmap]::new($width, $height, [Drawing.Imaging.PixelFormat]::Format24bppRgb)
        try {
            $graphics = [Drawing.Graphics]::FromImage($bitmap)
            try {
                $dc = $graphics.GetHdc()
                try {
                    $ownerPid = 0
                    if (![PreviewCapture]::GetWindowThreadProcessId($Window, [ref]$ownerPid) -or
                        $ownerPid -ne $process.Id -or ![PreviewCapture]::PrintWindow($Window, $dc, 2)) {
                        throw "Failed to render owned window $Name"
                    }
                    # Keep the bitmap DC alive until the target UI thread has
                    # responded again. PrintWindow alone can return a partial
                    # footer under load even when the native buttons are visible.
                    $null = [MemReductDesktopTest]::SendAndWait($Window,0,0,$process.Id,[IntPtr]::Zero,5000)
                } finally { $graphics.ReleaseHdc($dc) }
            } finally { $graphics.Dispose() }
            # PrintWindow emits the entire RTL device surface in reverse order,
            # including the system caption. Normalize the capture's scan direction.
            if ([PreviewInput]::LayoutRtl($Window)) { $bitmap.RotateFlip([Drawing.RotateFlipType]::RotateNoneFlipX) }
            Assert-PreviewPanel $Name
            $bitmap.Save((Join-Path $SnapshotDirectory "$Name.png"), [Drawing.Imaging.ImageFormat]::Png)
        } finally { $bitmap.Dispose() }
    } finally { $null = [PreviewCapture]::SetThreadDpiAwarenessContext($previous) }
}
if ($SnapshotDirectory) {
    $SnapshotDirectory = Get-MrCanonicalPath $SnapshotDirectory
    if (!(Test-MrChildPath $SnapshotDirectory $temp) -or (Test-Path -LiteralPath $SnapshotDirectory)) {
        throw 'Snapshots require a fresh directory under TEMP'
    }
    $null = New-Item -ItemType Directory -Path $SnapshotDirectory
    Add-Type -AssemblyName System.Drawing
    Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class PreviewCapture {
    [DllImport("user32.dll")] static extern bool SetWindowPos(IntPtr window, IntPtr after, int x, int y, int w, int h, uint flags);
    [DllImport("user32.dll")] static extern uint GetDpiForWindow(IntPtr window);
    public static int[] ResizeOwned(IntPtr window, int pid, int width, int height) {
        IntPtr prev = SetThreadDpiAwarenessContext((IntPtr)(-4));
        try {
            var rect = new int[4];
            var dpi = GetDpiForWindow(window);
            if (dpi == 0 || !GetWindowRect(window,rect) ||
                GetWindowThreadProcessId(window, out int actual) == 0 || actual != pid ||
                !SetWindowPos(window,IntPtr.Zero,0,0,(int)Math.Round(width*dpi/96.0),
                    (int)Math.Round(height*dpi/96.0),0x16)) throw new InvalidOperationException("Resize failed");
            return new int[]{(int)Math.Round((rect[2]-rect[0])*96.0/dpi),(int)Math.Round((rect[3]-rect[1])*96.0/dpi)};
        } finally { SetThreadDpiAwarenessContext(prev); }
    }
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr window, [Out] int[] rect);
    [DllImport("user32.dll")] public static extern bool GetClientRect(IntPtr window, [Out] int[] rect);
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr window, out int pid);
    [DllImport("user32.dll")] public static extern IntPtr SetThreadDpiAwarenessContext(IntPtr context);
    [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr window, IntPtr target, uint flags);
}
'@
}
$root = Join-Path $temp ('memreduct-uia-' + [guid]::NewGuid().ToString('N'))
if (!$ReportPath) { $ReportPath = Join-Path $root 'uia.json' }
$ReportPath = Get-MrCanonicalPath $ReportPath
if (-not (Test-MrChildPath $ReportPath $temp) -or (Test-Path -LiteralPath $ReportPath) -or
    [IO.Path]::GetExtension($ReportPath) -ine '.json') { throw 'ReportPath must name a new JSON file under TEMP' }
function Assert-PreviewPreflight {
    if ($ExpectedDesktop -and ![PreviewInput]::OnTestDesktop($ExpectedDesktop)) {
        throw 'UI Automation worker is not on the expected test desktop'
    }
    if ([MemReductDesktopTest]::IsElevated([Diagnostics.Process]::GetCurrentProcess().SafeHandle)) {
        throw 'UI Automation checks require an ordinary token'
    }
    $mutex = $null
    try {
        if ([Threading.Mutex]::TryOpenExisting('Local\MemReduct.RsGui.Preview.Instance.v1', [ref]$mutex) -or
            [MemReductDesktopTest]::FindWindow(0, [IntPtr]::Zero) -ne [IntPtr]::Zero) {
            if ($Plan -or $Diagnostics) { $report.status = 'blocked' }
            throw 'Preview slot occupied'
        }
    } finally { if ($null -ne $mutex) { $mutex.Dispose() } }
}
$exePath = Get-MrCanonicalPath $Exe
$testedVersion = [Diagnostics.FileVersionInfo]::GetVersionInfo($exePath).ProductVersion
if (($Plan -or $Diagnostics) -and (!(Test-MrChildPath $exePath $temp) -or
    (Split-Path -Leaf $exePath) -ine 'memreduct-rs-gui.exe')) { throw 'Expected a TEMP preview for this isolated test' }
$testExe = Join-Path $root 'memreduct-rs-gui.exe'
$catalog = Join-Path $Repo 'bin\memreduct.lng'
$profileFile = Join-Path $root 'memreduct-rs-preview.ini'
$report = [ordered]@{
    schema='memreduct-uia/1'; exeSha256=(Get-FileHash -LiteralPath $exePath).Hash
    catalogSha256=(Get-FileHash -LiteralPath $catalog).Hash; fields=[Collections.Generic.List[object]]::new()
    keyboard=[Collections.Generic.List[object]]::new(); passed=$false; error=$null
}
$process = $null
if ($Diagnostics) {
    $report.schema = 'memreduct-diagnostics-uia/1'
    $report.status = 'failed'
    $report.stage = 'prepare'
    $report.guiLaunched = $false
    $report.isolatedDesktop = $false
    $report.launches = 0
    $report.exits = 0
    $report.checks = [ordered]@{}
    $report.controls = [Collections.Generic.List[object]]::new()
    $diagnosticFile = [IO.Path]::ChangeExtension($profileFile, 'diagnostics.v2.jsonl')
}
function Start-PreviewFixture([string]$Language, [string]$Mask) {
    [IO.File]::WriteAllLines($profileFile, @(
        '[memreduct]', "Language=$Language", 'IsStartMinimized=0', 'AlwaysOnTop=0',
        'AutoreductEnable=0', 'AutoreductValue=90','AutoreductIntervalEnable=0',
        'AutoreductIntervalValue=30',"ReductMask2=$Mask",'IsAllowStandbyListCleanup=0',
        'HotkeyCleanEnable=0','HotkeyClean=624','IsLoadOnStartup=0','CheckUpdatesPeriod=0'
    ))
    $script:initialHash = (Get-FileHash -LiteralPath $profileFile).Hash
    Start-PreviewProcess
}

# Used directly for restarts so the application must reload the actual saved INI.
function Start-PreviewProcess {
    Assert-Equal (Get-FileHash -LiteralPath $testExe).Hash $report.exeSha256 'EXE hash'
    $options = [Diagnostics.ProcessStartInfo]::new($testExe)
    $options.UseShellExecute = $false
    $options.WorkingDirectory = $root
    $options.Environment['APPDATA'] = Join-Path $root 'roaming'
    $options.Environment['LOCALAPPDATA'] = Join-Path $root 'local'
    # Recheck the slot immediately before each launch, including language
    # changes. Another process can start after a previous case has exited.
    Assert-PreviewPreflight
    $script:process = [Diagnostics.Process]::Start($options)
    if ($Plan -or $Diagnostics) { $report.guiLaunched = $true }
    if ([MemReductDesktopTest]::IsElevated($process.SafeHandle)) { throw 'Unexpected elevated preview' }
    $script:main = Wait-For 'main window' {
        $window = [MemReductDesktopTest]::FindWindow($process.Id, [IntPtr]::Zero)
        if ([MemReductDesktopTest]::IsWindowVisible($window)) { $window }
    }
    if ($ExpectedDesktop) {
        $report.isolatedDesktop = [PreviewInput]::OnDesktop($main, $process.Id, $ExpectedDesktop)
        if (!$report.isolatedDesktop) { throw 'Preview is not on the isolated test desktop' }
    }
    if ($Diagnostics) { $report.launches++ }
}

function Stop-PreviewFixture {
    [MemReductDesktopTest]::Post($main, 0x111, 171, $process.Id)
    if (!$process.WaitForExit(7000) -or $process.ExitCode -ne 0) { throw 'Preview did not exit normally' }
    $process.Dispose()
    $script:process = $null
    if ($Diagnostics) { $report.exits++ }
}

function Assert-DiagnosticCheck([string]$Name, [bool]$Passed) {
    $report.checks[$Name] = $Passed
    if (!$Passed) { throw "Diagnostic check failed: $Name" }
}

function Test-DiagnosticControls([string]$Language, [int]$ExpectedState) {
    Select-Page 4
    $toggle = Get-Control 'Button' 2336
    $path = Get-Control 'Edit' 2337
    $caption = if ($Language -ceq 'Русский') { 'Вести подробный журнал диагностики (до 1 МиБ)' }
               else { 'Record detailed diagnostics (up to 1 MiB)' }
    $pathName = if ($Language -ceq 'Русский') { 'Путь к журналу диагностики' } else { 'Diagnostic log path' }
    $edit = [Windows.Automation.AutomationElement]::FromHandle($path)
    $value = $edit.GetCurrentPattern([Windows.Automation.ValuePattern]::Pattern).Current
    $state = [MemReductDesktopTest]::Send($toggle, 0xf0, 0, $process.Id)
    $observation = [ordered]@{
        stage=$report.stage; language=$Language; tab=5; toggleId=2336; pathId=2337
        visible=([MemReductDesktopTest]::IsWindowVisible($toggle) -and [MemReductDesktopTest]::IsWindowVisible($path))
        localized=([PreviewInput]::Text($toggle, $process.Id) -ceq $caption -and $edit.Current.Name -ceq $pathName)
        pathMatches=([PreviewInput]::Text($path, $process.Id) -ieq $diagnosticFile -and $value.Value -ieq $diagnosticFile)
        readOnly=$value.IsReadOnly; focusable=$edit.Current.IsKeyboardFocusable
        checked=$state; expected=$ExpectedState
        legacyChecked=[MemReductDesktopTest]::Send((Get-Control 'Button' 2335), 0xf0, 0, $process.Id)
    }
    $report.controls.Add($observation)
    Assert-DiagnosticCheck "controls_$($report.stage)" ($observation.visible -and $observation.localized -and
        $observation.pathMatches -and $observation.readOnly -and $observation.focusable -and
        $observation.checked -eq $ExpectedState -and $observation.legacyChecked -eq 0)
}

function Switch-DiagnosticCheckbox([int]$ExpectedState) {
    $toggle = Get-Control 'Button' 2336
    # BM_CLICK only on the newly identified checkbox owned by the fixture.
    $null = [MemReductDesktopTest]::Send($toggle, 0xf5, 0, $process.Id)
    Assert-Equal ([MemReductDesktopTest]::Send($toggle, 0xf0, 0, $process.Id)) $ExpectedState 'Draft logging state'
    $writeButton = Get-Control 'Button' 205
    $null = Wait-For 'disabled log probe while consent is pending' {
        ![Windows.Automation.AutomationElement]::FromHandle($writeButton).Current.IsEnabled
    }
    Assert-DiagnosticCheck "pending_$($report.stage)" (![Windows.Automation.AutomationElement]::FromHandle($writeButton).Current.IsEnabled)
}

function Submit-DiagnosticSettings([int]$ExpectedState) {
    $apply = Get-Control 'Button' 201
    $null = [MemReductDesktopTest]::SendAndWait($settings, 0x111, 201, $process.Id, $apply, 10000)
    $keys = @([IO.File]::ReadAllLines($profileFile) -imatch '^DiagnosticLogging=')
    Assert-DiagnosticCheck "profile_$($report.stage)" ($keys.Count -eq 1 -and $keys[0] -ceq "DiagnosticLogging=$ExpectedState")
}

function Test-ManualDefaults([string]$Language) {
    $russian = $Language -ceq 'Русский'
    $prompt = if ($russian) { 'Подтверждать ручную очистку в Mem Reduct' } else { 'Confirm manual cleanup in Mem Reduct' }
    $result = if ($russian) { 'Показывать уведомление о результате очистки' } else { 'Show a notification after cleanup' }
    Select-Page 0
    $confirm = Get-Control 'Button' 2302
    Assert-Equal ([PreviewInput]::Text($confirm,$process.Id)) $prompt 'Manual confirmation label'
    Assert-Equal ([MemReductDesktopTest]::Send($confirm,0xf0,0,$process.Id)) 0 'Manual confirmation default'
    Select-Page 3
    $notification = Get-Control 'Button' 2333
    Assert-Equal ([PreviewInput]::Text($notification,$process.Id)) $result 'Result notification label'
    Assert-Equal ([MemReductDesktopTest]::Send($notification,0xf0,0,$process.Id)) 0 'Result notification default'
}

function Get-DraftComparison([IntPtr]$Button) {
    # CompareDraft accepts only the settings tool (205) with its exact caption.
    [PreviewInput]::CompareDraft($settings,$Button,$process.Id)
    $dialog = Wait-For 'compare draft' {
        $owned = [MemReductDesktopTest]::FindOwnedDialog($process.Id, $settings)
        if ([MemReductDesktopTest]::IsWindowVisible($owned)) { $owned }
    }
    Assert-Equal ([PreviewInput]::Text($dialog,$process.Id)) 'Compare commands' 'Read-only comparison'
    $items = [Windows.Automation.AutomationElement]::FromHandle($dialog).FindAll(
        [Windows.Automation.TreeScope]::Descendants, [Windows.Automation.Condition]::TrueCondition)
    $text = ($items | ForEach-Object { if ($_.Current.ProcessId -eq $process.Id) { $_.Current.Name } }) -join ' '
    [PreviewInput]::Key($dialog,$process.Id,0x1b)
    $null = Wait-For 'dismissed comparison' { ![MemReductDesktopTest]::IsWindowVisible($dialog) }
    return $text
}

function Test-DiagnosticSettings {
    $report.stage = 'initial'
    $previousLog = [IO.Path]::ChangeExtension($profileFile, 'diagnostics.jsonl')
    if (Test-Path -LiteralPath $previousLog) { throw 'Expected an empty diagnostic fixture' }
    [IO.File]::WriteAllText($previousLog, '{"schema":1,"event":"diagnostic_enabled"}' + [char]10)
    $previousHash = (Get-FileHash -LiteralPath $previousLog).Hash
    Start-PreviewFixture 'English' '0x01'
    $original = [IO.File]::ReadAllLines($profileFile)
    Open-Settings
    Test-ManualDefaults 'English'
    $watch = Get-Control 'Button' 205
    $rules = [MemReductDesktopTest]::FindControl($main, 'Static', 1170)
    Assert-DiagnosticCheck 'watchControl' ($rules -ne [IntPtr]::Zero -and [PreviewInput]::Text($watch,$process.Id) -ceq 'Observe rules')
    $null = [MemReductDesktopTest]::SendAndWait($settings,0x111,205,$process.Id,$watch,10000)
    Assert-DiagnosticCheck 'observeOnly' ([PreviewInput]::Text($rules,$process.Id).StartsWith('Observe only') -and
        [PreviewInput]::Text($watch,$process.Id) -ceq 'Stop observing' -and
        (Get-FileHash -LiteralPath $profileFile).Hash -ceq $initialHash)
    $detail = [MemReductDesktopTest]::FindControl($main, 'Static', 1171)
    $low = Wait-For 'point observation of the Windows Low signal' {
        $line = [PreviewInput]::Text($detail,$process.Id)
        if ($line -cmatch ' · Low (on|off|error)$') { $Matches[1] }
    }
    $report.lowSignal = $low
    Assert-DiagnosticCheck 'lowObserved' ($low -cin 'on','off')
    $null = [MemReductDesktopTest]::SendAndWait($settings,0x111,205,$process.Id,$watch,10000)
    Assert-DiagnosticCheck 'observeOff' ([PreviewInput]::Text($rules,$process.Id).StartsWith('Auto cleanup') -and
        ![PreviewInput]::Text($detail,$process.Id).Contains(' · Low ') -and
        (Get-FileHash -LiteralPath $profileFile).Hash -ceq $initialHash)
    Select-Page 1
    $compare = Get-Control 'Button' 205
    Assert-DiagnosticCheck 'compareTool' ([PreviewInput]::Text($compare,$process.Id) -ceq 'Compare commands…')
    $direct = Get-DraftComparison $compare
    Assert-DiagnosticCheck 'directCompared' ($direct.Contains('Button · 0x01 · Windows permission → cleanup') -and
        $direct.Contains('Hotkey · 0x01 · disabled') -and
        (Get-FileHash -LiteralPath $profileFile).Hash -ceq $initialHash)
    # Form a draft of just the two operations excluded for automatic use.
    # BM_SETCHECK changes only the draft; the displayed dialog must use it.
    foreach ($id in 2307,2308,2304) {
        $null = [MemReductDesktopTest]::Send((Get-Control 'Button' $id), 0xf1, [int]($id -ne 2304), $process.Id)
    }
    $text = Get-DraftComparison $compare
    Assert-DiagnosticCheck 'draftCompared' ($text.Contains('Button · 0x18 · confirmation → Windows permission') -and
        $text.Contains('Hotkey · 0x18 · disabled') -and
        $text.Contains('Automatic · 0x00') -and $text.Contains('No automatic operations remain.') -and
        [regex]::Matches($text, 'excluded from automatic cleanup').Count -eq 2)
    Assert-DiagnosticCheck 'compareUnchanged' ((Get-FileHash -LiteralPath $profileFile).Hash -ceq $initialHash -and
        [MemReductDesktopTest]::Send((Get-Control 'Button' 2304),0xf0,0,$process.Id) -eq 0)
    Test-DiagnosticControls 'English' 0
    Assert-DiagnosticCheck 'absentByDefault' (!(Test-Path -LiteralPath $diagnosticFile))

    $report.stage = 'cancel'
    Switch-DiagnosticCheckbox 1
    Close-Settings
    Assert-DiagnosticCheck 'cancelUnchanged' (!(Test-Path -LiteralPath $diagnosticFile) -and
        (Get-FileHash -LiteralPath $profileFile).Hash -ceq $initialHash)
    Open-Settings
    Test-DiagnosticControls 'English' 0

    $report.stage = 'enable'
    Switch-DiagnosticCheckbox 1
    $before = [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()
    Submit-DiagnosticSettings 1
    $after = [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()
    $lines = [IO.File]::ReadAllLines($diagnosticFile, [Text.UTF8Encoding]::new($false, $true))
    Assert-DiagnosticCheck 'oneLine' ($lines.Length -eq 1)
    $entry = $lines[0] | ConvertFrom-Json -AsHashtable
    Assert-DiagnosticCheck 'enabledEvent' (($entry.Keys | Sort-Object) -join ',' -ceq 'event,schema,unix_ms,version' -and
        $entry.schema -is [long] -and $entry.schema -eq 2 -and $entry.event -ceq 'diagnostic_enabled' -and
        $entry.unix_ms -is [long] -and $entry.unix_ms -ge $before -and $entry.unix_ms -le $after -and
        $entry.version -cmatch '^\d+\.\d+\.\d+[-+.a-zA-Z0-9]*$')
    $logHash = (Get-FileHash -LiteralPath $diagnosticFile).Hash
    $report.event = [ordered]@{
        schema=$entry.schema; event=$entry.event; unix_ms=$entry.unix_ms; version=$entry.version
        beforeMs=$before; afterMs=$after; lines=$lines.Length; sha256=$logHash
    }
    $saved = [IO.File]::ReadAllLines($profileFile) -inotmatch '^DiagnosticLogging='
    Assert-DiagnosticCheck 'onlyDiagnosticFlagChanged' (($saved -join "`n") -ceq ($original -join "`n"))

    $report.stage = 'repeat'
    $enabledHash = (Get-FileHash -LiteralPath $profileFile).Hash
    Submit-DiagnosticSettings 1
    Assert-DiagnosticCheck 'repeatUnchanged' ((Get-FileHash -LiteralPath $diagnosticFile).Hash -ceq $logHash -and
        (Get-FileHash -LiteralPath $profileFile).Hash -ceq $enabledHash)

    $report.stage = 'language'
    Set-Language 'Русский'
    Test-ManualDefaults 'Русский'
    Test-DiagnosticControls 'Русский' 1
    Assert-DiagnosticCheck 'languageUnchangedLog' ((Get-FileHash -LiteralPath $diagnosticFile).Hash -ceq $logHash)
    Close-Settings
    Stop-PreviewFixture

    $report.stage = 'restartEnabled'
    Start-PreviewProcess
    Open-Settings
    Test-DiagnosticControls 'Русский' 1
    Assert-DiagnosticCheck 'restartUnchangedLog' ((Get-FileHash -LiteralPath $diagnosticFile).Hash -ceq $logHash)
    $report.stage = 'probe'
    $test = Get-Control 'Button' 205
    Assert-DiagnosticCheck 'testButton' ([PreviewInput]::Text($test,$process.Id) -ceq 'Проверить запись' -and
        [Windows.Automation.AutomationElement]::FromHandle($test).Current.IsEnabled)
    $hold = [IO.File]::Open($diagnosticFile, 'Open', 'Read', 'Read')
    try {
        $null = [MemReductDesktopTest]::SendAndWait($settings,0x111,205,$process.Id,$test,10000)
        Assert-DiagnosticCheck 'lockedNoWrite' ((Get-FileHash -LiteralPath $diagnosticFile).Hash -ceq $logHash)
    } finally { $hold.Dispose() }
    # Check rejection of a partial tail and a full journal without losing
    # either. Replace only files owned by this disposable fixture.
    $originalBytes = [IO.File]::ReadAllBytes($diagnosticFile)
    foreach ($case in 'incomplete','limit') {
        $bytes = if ($case -eq 'incomplete') { $originalBytes[0..($originalBytes.Length - 2)] }
                 else { ,([byte[]]::new(1MB)) }
        [IO.File]::WriteAllBytes($diagnosticFile,[byte[]]$bytes)
        $fixtureHash = (Get-FileHash -LiteralPath $diagnosticFile).Hash
        $null = [MemReductDesktopTest]::SendAndWait($settings,0x111,205,$process.Id,$test,10000)
        Assert-DiagnosticCheck "${case}Preserved" ((Get-FileHash -LiteralPath $diagnosticFile).Hash -ceq $fixtureHash)
    }
    [IO.File]::WriteAllBytes($diagnosticFile,$originalBytes)
    $null = [MemReductDesktopTest]::SendAndWait($settings,0x111,205,$process.Id,$test,10000)
    $updated = [IO.File]::ReadAllLines($diagnosticFile, [Text.UTF8Encoding]::new($false,$true))
    $probe = $updated[-1] | ConvertFrom-Json
    Assert-DiagnosticCheck 'probeWritten' ($updated.Count -eq 2 -and $updated[0] -ceq $lines[0] -and
        $probe.event -ceq 'diagnostic_check' -and $probe.schema -eq 2)
    $logHash = (Get-FileHash -LiteralPath $diagnosticFile).Hash
    $report.probe = [ordered]@{event=$probe.event;schema=$probe.schema;lines=$updated.Count;sha256=$logHash}
    Assert-DiagnosticCheck 'v1Preserved' ((Get-FileHash -LiteralPath $previousLog).Hash -ceq $previousHash)

    $report.stage = 'disable'
    Switch-DiagnosticCheckbox 0
    $null = [MemReductDesktopTest]::SendAndWait($settings,0x111,205,$process.Id,$test,10000)
    Assert-DiagnosticCheck 'draftOptOut' ((Get-FileHash -LiteralPath $diagnosticFile).Hash -ceq $logHash)
    Submit-DiagnosticSettings 0
    Assert-DiagnosticCheck 'disablePreservesLog' ((Get-FileHash -LiteralPath $diagnosticFile).Hash -ceq $logHash)
    Close-Settings
    Stop-PreviewFixture

    $report.stage = 'restartDisabled'
    Start-PreviewProcess
    Open-Settings
    Test-DiagnosticControls 'Русский' 0
    Close-Settings
    Stop-PreviewFixture
    Assert-DiagnosticCheck 'finalLogUnchanged' ((Get-FileHash -LiteralPath $diagnosticFile).Hash -ceq $logHash)
    $report.stage = 'invalidHistory'
    [IO.File]::WriteAllLines($profileFile, @(
        '[memreduct]','Language=English','IsStartMinimized=0','AutoreductIntervalEnable=1',
        'AutoreductIntervalValue=30','HotkeyCleanEnable=0','RustPreviewAutoHistory=corrupt'
    ))
    $badHash = (Get-FileHash -LiteralPath $profileFile).Hash
    Start-PreviewProcess
    $rules = [MemReductDesktopTest]::FindControl($main,'Static',1170)
    $why = [MemReductDesktopTest]::FindControl($main,'Static',1171)
    $null = Wait-For 'history lock' { [PreviewInput]::Text($rules,$process.Id) -ceq 'Auto cleanup blocked' }
    Assert-DiagnosticCheck 'blockedHistory' ([PreviewInput]::Text($why,$process.Id).Contains('RustPreviewAutoHistory'))
    $instruction = [PreviewInput]::Text($why,$process.Id)
    foreach ($command in 207,207,206,206) {
        $null = [MemReductDesktopTest]::Send($main,0x111,$command,$process.Id)
        Assert-Equal ([PreviewInput]::Text($rules,$process.Id)) 'Auto cleanup blocked' 'History lock after mode change'
        Assert-Equal ([PreviewInput]::Text($why,$process.Id)) $instruction 'Recovery instruction takes priority'
    }
    Assert-DiagnosticCheck 'stableRecoveryHint' ([PreviewInput]::Text($why,$process.Id) -ceq $instruction)
    Stop-PreviewFixture
    Assert-DiagnosticCheck 'historyPreserved' ((Get-FileHash -LiteralPath $profileFile).Hash -ceq $badHash -and
        (Get-FileHash -LiteralPath $diagnosticFile).Hash -ceq $logHash)
    Assert-DiagnosticCheck 'noCleanupLog' (!(Test-Path -LiteralPath ([IO.Path]::ChangeExtension($profileFile, 'cleanup.log'))))
    $report.stage = 'complete'
    $report.status = 'passed'
    $report.passed = $true
}

function Get-CleanCaption([string]$Language) {
    if ($Language -ceq 'English') { return 'Clean memory' }
    $selected = $false
    foreach ($line in [IO.File]::ReadAllLines($catalog)) {
        if ($line -match '^\s*\[([^\]]+)\]\s*$') { $selected = $Matches[1].Trim() -ceq $Language }
        elseif ($selected -and $line -match '^\s*017\s*=(.+)$') { return $Matches[1] }
    }
    throw "Missing IDS_CLEAN for $Language"
}

function Test-PlanDialog([string]$Language, [string]$Prefix, [string]$Mask, [string[]]$Expected) {
    Start-PreviewFixture $Language $Mask
    $title = if ($Language -ceq 'Русский') { 'План очистки' } else { 'Cleanup plan' }
    $caption = Get-CleanCaption $Language
    $button = Wait-For "$Prefix clean button" {
        $candidate = [MemReductDesktopTest]::FindControl($main, 'Button', 203)
        if ([MemReductDesktopTest]::IsWindowVisible($candidate)) { $candidate }
    }
    Assert-Equal $button ([MemReductDesktopTest]::GetDlgItem($main, 203)) 'Direct child'
    Assert-Equal ([PreviewInput]::GetDlgCtrlID($button)) 203 'Cleanup ID'
    Assert-Equal ([PreviewInput]::Text($button, $process.Id)) $caption 'Native cleanup button'
    Assert-Equal ([PreviewInput]::Rtl($main)) ($Prefix -eq 'ar') 'Main window RTL'
    if ($SnapshotDirectory) {
        $null = Wait-For "$Prefix first dashboard reading" {
            $commit = [MemReductDesktopTest]::GetDlgItem($main, 1141)
            if ($commit -ne [IntPtr]::Zero) {
                $reading = [PreviewInput]::Text($commit, $process.Id)
                $reading -notin @('', 'Reading memory…', 'Читаем показатели памяти…')
            }
        }
        Save-PreviewWindow $main "$Prefix-main"
    }
    $control = [Windows.Automation.AutomationElement]::FromHandle($button).Current
    Assert-Equal $control.ProcessId $process.Id 'Cleanup button PID'
    Assert-Equal $control.Name $caption 'UIA cleanup button'
    # Startup uses SW_SHOWNOACTIVATE. Also inspect the active window after
    # cancellation, when the button must have real keyboard focus.
    $initialFocusable = $control.IsKeyboardFocusable
    Assert-Equal ([PreviewInput]::TabStop($button)) $true 'Cleanup button tab stop'
    Assert-Equal $control.IsEnabled $true 'Cleanup button enabled'

    # 203 and 165 can start cleanup or UAC. Never invoke either of them.
    # Post the read-only menu command to the verified main HWND, with both
    # HIWORD(wParam) and lParam zero. Never send Enter to the task dialog.
    if (!$Plan -or !$ExpectedDesktop -or $process.HasExited -or
        [MemReductDesktopTest]::IsElevated($process.SafeHandle) -or
        [MemReductDesktopTest]::ReadProcessImagePath($process.Id) -ine $testExe -or
        ![PreviewInput]::OnTestDesktop($ExpectedDesktop) -or
        ![PreviewInput]::OnDesktop($main, $process.Id, $ExpectedDesktop) -or
        ![PreviewInput]::OnDesktop($button, $process.Id, $ExpectedDesktop)) {
        throw 'Expected an ordinary preview process on the private test desktop'
    }
    Assert-Equal ([PreviewInput]::Text($main, $process.Id)) "Mem Reduct $testedVersion" 'Main caption'
    [MemReductDesktopTest]::Post($main, 0x111, 208, $process.Id)
    $dialog = Wait-For "$Prefix plan dialog" {
        $owned = [MemReductDesktopTest]::FindOwnedDialog($process.Id, $main)
        if ([MemReductDesktopTest]::IsWindowVisible($owned)) { $owned }
    }
    Assert-Equal ([PreviewInput]::OnDesktop($dialog, $process.Id, $ExpectedDesktop)) $true 'Plan desktop'
    Assert-Equal ([PreviewInput]::Text($dialog, $process.Id)) "Mem Reduct $testedVersion" 'Plan caption'
    Assert-Equal ([MemReductDesktopTest]::GetDlgItem($dialog, 100)) ([IntPtr]::Zero) 'No native cleanup action'
    $focus = Wait-For "$Prefix plan focus" {
        $focused = [PreviewInput]::Focus($dialog, $process.Id)
        if ($focused -ne [IntPtr]::Zero) { $focused }
    }
    $rootElement = [Windows.Automation.AutomationElement]::FromHandle($dialog)
    Assert-Equal $rootElement.Current.ProcessId $process.Id 'Plan dialog PID'
    if ($SnapshotDirectory) { Save-PreviewWindow $dialog "$Prefix-plan" }
    $items = $rootElement.FindAll([Windows.Automation.TreeScope]::Descendants, [Windows.Automation.Condition]::TrueCondition)
    $names = [Collections.Generic.List[string]]::new()
    $close = $null
    $elements = [Collections.Generic.List[string]]::new()
    foreach ($item in $items) {
        $current = $item.Current
        if ($current.ProcessId -ne $process.Id) { continue }
        $type = $current.ControlType.ProgrammaticName
        $nativeId = if ($current.NativeWindowHandle) { [PreviewInput]::GetDlgCtrlID([IntPtr]$current.NativeWindowHandle) }
        $elements.Add("$type/$($current.AutomationId)/$nativeId/off=$($current.IsOffscreen)/focus=$($current.HasKeyboardFocus)")
        # DirectUI may expose command buttons as Panes. Reject an unexpected
        # command even if it is currently offscreen.
        if (($current.AutomationId -cmatch '^CommandButton_' -and $current.AutomationId -cne 'CommandButton_8') -or
            ($type -eq 'ControlType.Button' -and $nativeId -in 2,100)) {
            throw "Unexpected plan command $($current.AutomationId)/$nativeId"
        }
        if ($current.IsOffscreen) { continue }
        $names.Add($current.Name)
        if (($type -in 'ControlType.Button','ControlType.Pane' -and $current.AutomationId -ceq 'CommandButton_8') -or
            ($type -eq 'ControlType.Button' -and $nativeId -eq 8)) { $close = $current }
    }
    if (!$names.Contains($title)) { throw "Missing $Prefix task dialog instruction" }
    $content = $names -join ' '
    foreach ($fragment in $Expected) {
        if (!$content.Contains($fragment)) { throw "Missing $Prefix plan text [$fragment]" }
    }
    if (!$close -or !$close.IsEnabled) {
        throw "Missing Close in plan dialog (UIA elements [$($elements -join ',')])"
    }
    $closeHandle = [IntPtr]$close.NativeWindowHandle
    # DM_GETDEFID describes native dialog IDs. A DirectUI container can
    # return IDOK even though Close has a different command ID. Verify
    # the actual HWND in the preview thread's focus queue in either case.
    $default = [MemReductDesktopTest]::Send($dialog, 0x400, 0, $process.Id)
    $defaultId = if (($default -shr 16) -eq 0x534B) { $default -band 0xFFFF }
    if ($closeHandle -and [PreviewInput]::GetDlgCtrlID($closeHandle) -eq 8 -and $null -ne $defaultId) {
        Assert-Equal $defaultId 8 'Native default button'
    }
    $nativeFocus = [PreviewInput]::GetDlgCtrlID($focus)
    if (!$close.HasKeyboardFocus -and $nativeFocus -ne 8 -and $focus -ne $closeHandle) {
        throw "Close focus unverified (native ID $nativeFocus, default $default)"
    }
    $rtl = [PreviewInput]::LayoutRtl($dialog)
    Assert-Equal $rtl ($Prefix -eq 'ar') 'Plan RTL'
    Assert-Equal ([PreviewInput]::Focus($dialog, $process.Id)) $focus 'Plan focus before Escape'
    [PreviewInput]::Key($focus, $process.Id, 0x1b)
    $null = Wait-For "$Prefix plan dismissal" { ![MemReductDesktopTest]::IsWindowVisible($dialog) }
    $null = Wait-For "$Prefix restored plan focus" { [PreviewInput]::Focus($main, $process.Id) -eq $button }
    $afterEscape = [Windows.Automation.AutomationElement]::FromHandle($button).Current.IsKeyboardFocusable
    $role = $control.ControlType.ProgrammaticName
    Stop-PreviewFixture
    Assert-Equal (Get-FileHash -LiteralPath $profileFile).Hash $initialHash 'Read-only plan profile'
    $report.plans.Add([ordered]@{
        language=$Language; mask=$Mask; planCommand=208; cleanButton=203; cleanCaption=$caption
        closeButton=8; actionButton=$null; closeFocused=$true
        cleanRole=$role; initiallyFocusable=$initialFocusable; focusableAfterEscape=$afterEscape
        nativeDefaultId=$defaultId; closeHwndFocused=($focus -eq $closeHandle)
        escape=$true; focusReturned=$true; profileUnchanged=$true; rtl=$rtl
    })
    Write-Host "PASS $Prefix read-only plan, Close focus, Escape and unchanged profile"
}

try {
    $null = New-Item -ItemType Directory -Path $root
    Copy-Item -LiteralPath $exePath -Destination $testExe
    Copy-Item -LiteralPath $catalog -Destination (Join-Path $root 'memreduct.lng')
    [IO.File]::WriteAllText((Join-Path $root 'portable.dat'), 'MemReduct.RustPreview.Profile.v1', [Text.Encoding]::ASCII)
    if ($Diagnostics) {
        Assert-DiagnosticCheck 'catalogMatches' ((Get-FileHash -LiteralPath (Join-Path $root 'memreduct.lng')).Hash -ceq $report.catalogSha256)
        Test-DiagnosticSettings
        return
    }
    if ($Plan) {
        $report.schema = 'memreduct-plan-uia/2'
        $report.status = 'failed'
        $report.guiLaunched = $false
        $report.isolatedDesktop = $false
        $report.plans = [Collections.Generic.List[object]]::new()
        Test-PlanDialog 'English' 'en' '0x80' @('Profile 0x80', '1 operation', 'Flushing volume buffers')
        Test-PlanDialog 'Русский' 'ru' '0x100' @('Неизвестные биты 0x100', '0xE7', '6 операций', 'Подставлен набор по умолчанию', 'Сброс буферов томов')
        Test-PlanDialog 'العربية' 'ar' '0xFF' @('Profile 0xFF', '8 operations', 'Flushing volume buffers', 'Windows may stop responding')
        $report.status = 'passed'
        $report.passed = $true
        return
    }
    if ($SnapshotDirectory) {
        $report.visibleLogNames = [Collections.Generic.List[object]]::new()
        $report.panelChecks = [Collections.Generic.List[string]]::new()
    }
    Start-PreviewFixture 'English' '0x81'
    Open-Settings
    Test-Names 'initial' 'English'
    Save-PreviewWindows 'en'
    if ($Keyboard) { Test-Navigation 'English' }
    if ($SwitchLanguage -or $Keyboard) {
        Set-Language 'Русский'
        Test-Names 'applied' 'Русский'
        Save-PreviewWindows 'ru'
        Select-Page 1
        $edit = Get-Control 'Edit' 2313
        [PreviewInput]::SetEdit($edit, $process.Id, '85')
        Test-Names 'edited' 'Русский' '85'
        $field = [Windows.Automation.AutomationElement]::FromHandle($edit)
        $pattern = $field.GetCurrentPattern([Windows.Automation.ValuePattern]::Pattern)
        $pattern.SetValue('84')
        $native = [PreviewInput]::Text($edit, $process.Id)
        $automation = $pattern.Current.Value
        $report.immediateEdit = [ordered]@{ native=($native -ceq '84'); automation=($automation -ceq '84') }
        if ($native -cne '84' -or $automation -cne '84') { throw 'Unexpected value immediately after UIA SetValue' }
        Test-Names 'edited-via-uia' 'Русский' '84'
        Close-Settings
        Open-Settings
        Test-Names 'reopened' 'Русский'
        if ($Keyboard) {
            Test-Navigation 'Русский'
            Set-Language 'العربية'
            Test-Names 'rtl' 'العربية'
            Save-PreviewWindows 'ar'
            Test-Navigation 'العربية'
        }
    }
    if ($SnapshotDirectory -and $SwitchLanguage) {
        Set-Language 'Română'
        Save-PreviewWindows 'ro'
        Set-Language 'Türkçe'
        Save-PreviewWindows 'tr'
    }
    $report.descendants = $element.FindAll([Windows.Automation.TreeScope]::Descendants,
        [Windows.Automation.Condition]::TrueCondition).Count
    if ($report.descendants -eq 0) { throw 'Empty Settings UIA tree' }
    Close-Settings
    Stop-PreviewFixture
    $report.passed = $true
} catch {
    # Diagnostic reports never serialize native error text or TEMP paths.
    $report.error = if (!$Diagnostics) { $_.Exception.Message }
                    elseif ($report.status -eq 'blocked') { 'Preview slot occupied' }
                    else { "Failed at $($report.stage), line $($_.InvocationInfo.ScriptLineNumber) ($($_.Exception.GetType().Name))" }
    throw
} finally {
    if ($null -ne $process) {
        if (!$process.HasExited) { $process.Kill(); $null = $process.WaitForExit(5000) }
        $process.Dispose()
    }
    if ($Plan -and $report.Contains('plans')) { $report.completedCases = $report.plans.Count }
    $report | ConvertTo-Json -Depth 7 | Set-Content -LiteralPath $ReportPath -Encoding utf8NoBOM
    Write-Host "UIA report $ReportPath"
}
