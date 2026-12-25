#Requires -Version 7.0
<#
.SYNOPSIS
    Exercises the ordinary Rust preview GUI with test profiles under TEMP.

.DESCRIPTION
    Runs the built executable with its desktop entry point and targets only
    windows owned by test processes. The default smoke tests the ordinary
    startup, portable import and Settings. Use -LifecycleCycles 100 and
    -TaskbarCycles 20 with -ReportPath for local M12–M14 evidence. The tray
    loop removes only this process's notification icon before each targeted
    TaskbarCreated; it does not restart Explorer. Each removal records the
    single NIM_DELETE and every GetRect result before the timed recovery.
    For a separate diagnostic run, -WarmupSeconds 40 records one hidden
    idle sample per second before the usual six warmup cycles. By default
    there is no idle delay. Keep the original run for acceptance.
    wmNullLatencyMs times the first WM_NULL after visibility or recovery.
    postToReplyMs includes the posted command, polling and the same reply.
    Add -HotkeyLifecycle to check owned hotkey registrations and conflict
    handling under a non-elevated token without simulating keypresses.
    Pass -LegacyCoexistencePid and -ReportPath to observe an existing C
    instance while exercising an isolated preview with automatic cleanup off.
    Pass -CProfileReadback and -LegacyCProfileReadback with the probes built
    by build-msvc.ps1 -ProfileReadback to test both C decoding contexts.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Exe,
    [ValidateRange(0, 10000)][int]$LifecycleCycles = 0,
    [ValidateRange(0, 10000)][int]$TaskbarCycles = 0,
    [switch]$HotkeyLifecycle,
    [ValidateRange(0, 2147483647)][int]$LegacyCoexistencePid = 0,
    [string]$ReportPath,
    [string]$CProfileReadback,
    [string]$LegacyCProfileReadback,
    [ValidateRange(0, 3600)][int]$WarmupSeconds = 0
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'memreduct-paths.ps1')
. (Join-Path $PSScriptRoot 'gui-desktop-probes.ps1')
. (Join-Path $PSScriptRoot 'gui-desktop-counters.ps1')


$wmCommand = 0x0111
$wmClose = 0x0010
$cmdSettings = 152
$cmdTraySettings = 168
$cmdToggle = 164
$cmdExit = 171
$settingsApplyId = 201
$settingsStartMinimizedId = 2301
$buttonGetCheck = 0x00F0
$buttonSetCheck = 0x00F1
$buttonChecked = 1
$tabGetItemCount = 0x1304
$timeoutMs = 10000
$windowPollMs = 20
if ($WarmupSeconds -and -not ($LifecycleCycles -or $TaskbarCycles)) {
    throw '-WarmupSeconds requires -LifecycleCycles or -TaskbarCycles.'
}

function Assert-NoPreviewInstance {
    $mutex = $null
    try {
        if ([Threading.Mutex]::TryOpenExisting('Local\MemReduct.RsGui.Preview.Instance.v1', [ref]$mutex) -or
            [MemReductDesktopTest]::FindWindow(0, [IntPtr]::Zero) -ne [IntPtr]::Zero) {
            throw 'Desktop smoke requires the preview instance slot to be free. Exit the running Rust preview and retry.'
        }
    }
    finally {
        if ($null -ne $mutex) { $mutex.Dispose() }
    }
}

function New-TestGui([string]$Directory, [switch]$Roaming) {
    New-Item -ItemType Directory -Path $Directory | Out-Null
    $testExe = Join-Path $Directory 'memreduct-rs-gui.exe'
    Copy-Item -LiteralPath $exeFull -Destination $testExe
    if (-not $Roaming) {
        [IO.File]::WriteAllText((Join-Path $Directory 'portable.dat'),
            'MemReduct.RustPreview.Profile.v1', [Text.Encoding]::ASCII)
    }
    return $testExe
}

function Start-TestGui([string]$TestExe, [string[]]$Arguments = @()) {
    $options = [Diagnostics.ProcessStartInfo]::new($TestExe)
    $options.UseShellExecute = $false
    $options.WorkingDirectory = Split-Path -Parent $TestExe
    # Keep both the portable and the roaming tests inside their fixture directory.
    $options.Environment['APPDATA'] = Join-Path $options.WorkingDirectory 'roaming'
    $options.Environment['LOCALAPPDATA'] = Join-Path $options.WorkingDirectory 'local'
    foreach ($argument in $Arguments) { $options.ArgumentList.Add($argument) }
    $process = [Diagnostics.Process]::Start($options)
    $processes.Add($process)
    return $process
}

function Wait-GuiState([Diagnostics.Process]$Process, [string]$Description, [scriptblock]$Condition) {
    $timer = [Diagnostics.Stopwatch]::StartNew()
    do {
        if ($Process.HasExited) { throw "GUI exited with code $($Process.ExitCode) while waiting for $Description" }
        $result = & $Condition
        if ($result) { return $result }
        Start-Sleep -Milliseconds $windowPollMs
    } while ($timer.ElapsedMilliseconds -lt $timeoutMs)
    throw "Timed out waiting for $Description (PID $($Process.Id))"
}

function Assert-GuiExited([Diagnostics.Process]$Process, [string]$Description) {
    if (-not $Process.WaitForExit($timeoutMs)) { throw "$Description did not exit (PID $($Process.Id))" }
    if ($Process.ExitCode -ne 0) { throw "$Description exited with code $($Process.ExitCode)" }
}

function Invoke-LegacyCoexistence($Report) {
    $current = [Diagnostics.Process]::GetCurrentProcess()
    try {
        $session = $current.SessionId
        if ([MemReductDesktopTest]::IsElevated($current.SafeHandle)) {
            throw 'Legacy coexistence exercises a preview under a standard token.'
        }
    }
    finally { $current.Dispose() }

    $legacy = Get-Process -Id $LegacyCoexistencePid
    try {
        if ($legacy.ProcessName -ine 'memreduct' -or $legacy.SessionId -ne $session) {
            throw 'The supplied PID must be a running C Mem Reduct in this desktop session.'
        }
    }
    finally { $legacy.Dispose() }
    $legacyImage = [MemReductDesktopTest]::ReadProcessImagePath($LegacyCoexistencePid)
    $legacyVersion = [Diagnostics.FileVersionInfo]::GetVersionInfo($legacyImage)
    if ($legacyVersion.OriginalFilename -ine 'memreduct.exe' -or $legacyVersion.ProductName -ine 'Mem Reduct') {
        throw 'The running C image must have Mem Reduct product metadata.'
    }
    $legacyWindow = [MemReductDesktopTest]::FindLegacyMainWindow($LegacyCoexistencePid)
    if (-not [MemReductDesktopTest]::HasLegacyTrayIcon($legacyWindow, $LegacyCoexistencePid)) {
        throw 'The existing C main window and tray icon must both be present.'
    }
    $Report.legacyPid = $LegacyCoexistencePid
    $Report.legacyVersion = $legacyVersion.ProductVersion
    $Report.legacyExeSha256 = (Get-FileHash -LiteralPath $legacyImage).Hash

    Assert-NoPreviewInstance
    $directory = Join-Path $work 'legacy-coexistence'
    $testExe = New-TestGui $directory
    $profile = Join-Path $directory 'memreduct-rs-preview.ini'
    [IO.File]::WriteAllLines($profile, @(
        '[memreduct]', 'IsStartMinimized=1', 'AutoreductEnable=0',
        'AutoreductIntervalEnable=0', 'HotkeyCleanEnable=0', 'CheckUpdatesPeriod=0', 'LogCleanResults=0'
    ))
    $Report.profileBeforeSha256 = (Get-FileHash -LiteralPath $profile).Hash
    $preview = Start-TestGui $testExe @('--start-minimized')
    if ([MemReductDesktopTest]::IsElevated($preview.SafeHandle)) { throw 'The preview must run under a standard token.' }
    $Report.previewPid = $preview.Id
    $window = Wait-GuiState $preview 'the hidden preview and its tray icon' {
        $candidate = [MemReductDesktopTest]::FindWindow($preview.Id, [IntPtr]::Zero)
        if ($candidate -ne [IntPtr]::Zero -and -not [MemReductDesktopTest]::IsWindowVisible($candidate) -and
            [MemReductDesktopTest]::HasTrayIcon($candidate, $preview.Id)) { $candidate }
    }
    if (-not [MemReductDesktopTest]::HasLegacyTrayIcon($legacyWindow, $LegacyCoexistencePid)) {
        throw 'The C tray icon was absent during the preview tray check.'
    }
    $Report.bothTrayIcons = $true

    $duplicate = Start-TestGui $testExe
    Assert-GuiExited $duplicate 'Second preview launch while C is running'
    $null = Wait-GuiState $preview 'the original preview shown by the second launch' {
        [MemReductDesktopTest]::FindWindow($preview.Id, [IntPtr]::Zero) -eq $window -and
            [MemReductDesktopTest]::IsWindowVisible($window)
    }
    $Report.secondLaunchActivatedPreview = $true
    [MemReductDesktopTest]::Post($window, $wmCommand, $cmdExit, $preview.Id)
    Assert-GuiExited $preview 'Preview exit while C is running'
    Assert-NoPreviewInstance
    $Report.profileAfterSha256 = (Get-FileHash -LiteralPath $profile).Hash
    if ($Report.profileAfterSha256 -cne $Report.profileBeforeSha256) { throw 'The preview fixture INI changed.' }
    if (-not [MemReductDesktopTest]::HasLegacyTrayIcon($legacyWindow, $LegacyCoexistencePid) -or
        (Get-FileHash -LiteralPath $legacyImage).Hash -cne $Report.legacyExeSha256) {
        throw 'The original C tray or image changed during the coexistence run.'
    }
    $Report.legacyStillPresent = $true
}

function Get-DesktopSample([Diagnostics.Process]$Process, [int]$Cycle, [string]$State) {
    $snapshot = [MemReductDesktopCounters]::Read($Process.SafeHandle)
    [ordered]@{
        cycle = $Cycle
        state = $State
        elapsedMs = $clock.ElapsedMilliseconds
        gdi = $snapshot.GdiObjects
        user = $snapshot.UserObjects
        handles = $snapshot.Handles
        privateBytes = $snapshot.PrivateBytes
    }
}

function Measure-WindowMessage([Diagnostics.Process]$Process, [IntPtr]$Window) {
    $timer = [Diagnostics.Stopwatch]::StartNew()
    $null = [MemReductDesktopTest]::Send($Window, 0, 0, $Process.Id) # WM_NULL
    return [math]::Round($timer.Elapsed.TotalMilliseconds, 3)
}

function Get-Percentile([double[]]$Values, [double]$Fraction) {
    $sorted = @($Values | Sort-Object)
    return $sorted[[int][math]::Ceiling($Fraction * $sorted.Count) - 1]
}

function Get-DesktopLatencySummary([double[]]$Values) {
    if (-not $Values.Count) { throw 'A latency summary requires a nonempty sample.' }
    return [ordered]@{
        count = $Values.Count
        p50 = Get-Percentile $Values 0.5
        p95 = Get-Percentile $Values 0.95
        max = ($Values | Measure-Object -Maximum).Maximum
    }
}

function Set-DesktopLatencyReport($Report) {
    $Report.wmNullLatencyMs = [ordered]@{}
    $Report.postToReplyMs = [ordered]@{}
    $Report.postToReplyMethod = 'From before Post to the first WM_NULL reply after visibility or icon recovery. Includes state polling. Nearest rank over post-warmup observations. Reported separately from the WM_NULL gate.'
    foreach ($group in 'main', 'settings', 'tray') {
        $records = $Report.lifecycle
        $replyKey = "${group}WmNullMs"
        if ($group -eq 'tray') {
            $records = $Report.taskbar
            $replyKey = 'wmNullMs'
        }
        if ($records.Count -eq 0) { continue }
        $totalKey = "${group}PostToReplyMs"
        foreach ($record in $records) {
            if ($null -eq $record[$replyKey] -or $null -eq $record[$totalKey]) {
                throw "Missing $group timing in cycle $($record.cycle)."
            }
        }
        $reply = Get-DesktopLatencySummary @($records | ForEach-Object { $_[$replyKey] })
        $total = Get-DesktopLatencySummary @($records | ForEach-Object { $_[$totalKey] })
        $Report.wmNullLatencyMs[$group] = $reply
        $total.exceedsBudget = $total.p95 -gt $Report.latencyGateMs
        $Report.postToReplyMs[$group] = $total
        if ($total.exceedsBudget) {
            Write-Warning "$group Post to first WM_NULL reply p95 is $($total.p95) ms, above $($Report.latencyGateMs) ms including state polling."
        }
        if ($reply.p95 -gt $Report.latencyGateMs) {
            $Report.gateFailures.Add("$group WM_NULL p95 exceeds $($Report.latencyGateMs) ms.")
        }
    }
}

function Get-DesktopResourceSummary($Baseline, $Samples) {
    $tailCount = [math]::Min(5, $Samples.Count)
    $tailSamples = $Samples | Select-Object -Last $tailCount
    $summary = [ordered]@{}
    foreach ($metric in @('gdi', 'user', 'handles', 'privateBytes')) {
        $values = @($Samples | ForEach-Object { $_[$metric] })
        $tail = Get-Percentile @($tailSamples | ForEach-Object { $_[$metric] }) 0.5
        $summary[$metric] = [ordered]@{
            baseline = $Baseline[$metric]
            tailMedian = $tail
            tailDelta = $tail - $Baseline[$metric]
            minimum = ($values | Measure-Object -Minimum).Minimum
            maximum = ($values | Measure-Object -Maximum).Maximum
            final = $values[-1]
        }
    }
    return $summary
}

function Test-DesktopResources($Report, [string]$Phase, $Summary) {
    foreach ($metric in @('gdi', 'user', 'handles')) {
        if ($Summary[$metric].tailDelta -gt 0) {
            $Report.gateFailures.Add("$Phase $metric tail median exceeds its hidden baseline.")
        }
    }
    if ($Summary.privateBytes.maximum - $Summary.privateBytes.baseline -gt $Report.privateBytesGate) {
        $Report.gateFailures.Add("$Phase Private Bytes exceeded its hidden baseline by more than 1 MiB.")
    }
}

function Invoke-DesktopLifecycle($Report) {
    $portableExe = New-TestGui (Join-Path $work 'lifecycle')
    $profile = Join-Path (Split-Path -Parent $portableExe) 'memreduct-rs-preview.ini'
    $fixture = @(
        '[memreduct]', 'IsStartMinimized=0', 'AutoreductEnable=0', 'AutoreductIntervalEnable=0',
        'HotkeyCleanEnable=0', 'StatisticLastReduct=1700000000',
        '[desktop-lifecycle-fixture]', 'Sentinel=preserve this line', ''
    ) -join "`r`n"
    [IO.File]::WriteAllText($profile, $fixture, [Text.Encoding]::ASCII)
    $Report.profileInitialSha256 = (Get-FileHash -LiteralPath $profile).Hash
    $clock = [Diagnostics.Stopwatch]::StartNew()

    Assert-NoPreviewInstance
    $main = Start-TestGui $portableExe
    $Report.pid = $main.Id
    $window = Wait-GuiState $main 'the visible ordinary main window' {
        $candidate = [MemReductDesktopTest]::FindWindow($main.Id, [IntPtr]::Zero)
        if ([MemReductDesktopTest]::IsWindowVisible($candidate)) { $candidate }
    }
    $null = Wait-GuiState $main 'its initial tray icon' {
        [MemReductDesktopTest]::HasTrayIcon($window, $main.Id)
    }
    $Report.initialTrayIconPresent = $true
    $trayMessage = [MemReductDesktopTest]::GetTaskbarCreatedMessage()
    if ($TaskbarCycles) {
        # A shell reannouncement can arrive while the icon is still present.
        # Verify that a close while the tray refresh is pending still hides.
        $null = [MemReductDesktopTest]::Send($window, $trayMessage, 0, $main.Id)
    }
    [MemReductDesktopTest]::Post($window, $wmClose, 0, $main.Id)
    $null = Wait-GuiState $main 'the initial main window to hide in its tray' {
        -not [MemReductDesktopTest]::IsWindowVisible($window)
    }
    if ($TaskbarCycles) {
        Start-Sleep -Milliseconds 250
        if ($main.HasExited -or [MemReductDesktopTest]::IsWindowVisible($window) -or
            -not [MemReductDesktopTest]::HasTrayIcon($window, $main.Id)) {
            throw 'The preview did not stay hidden after reannouncing an existing tray icon.'
        }
        $Report['presentTrayReannounce'] = $true
    }

    if ($WarmupSeconds) {
        # Keep the diagnostic interval separate from the six ordinary
        # warmup cycles, their baseline, and every timed observation.
        $Report.idleWarmup = [Collections.Generic.List[object]]::new()
        $idle = [Diagnostics.Stopwatch]::StartNew()
        for ($second = 0; $second -le $WarmupSeconds; $second++) {
            $remaining = 1000 * $second - $idle.ElapsedMilliseconds
            if ($remaining -gt 0) { [Threading.Thread]::Sleep([int]$remaining) }
            if ($main.HasExited -or [MemReductDesktopTest]::IsWindowVisible($window)) {
                throw "The preview did not stay hidden during idle warmup at second $second."
            }
            $sample = Get-DesktopSample $main $second 'idle-hidden'
            $sample.idleMs = $idle.Elapsed.TotalMilliseconds
            $Report.idleWarmup.Add($sample)
        }
        if (-not [MemReductDesktopTest]::HasTrayIcon($window, $main.Id) -or
            (Get-FileHash -LiteralPath $profile).Hash -cne $Report.profileInitialSha256) {
            throw 'Idle warmup lost the tray icon or changed the test profile.'
        }
    }

    $startMinimizedValue = 0
    $warmupCycles = 6
    $Report.warmupCycles = $warmupCycles
    $Report.warmupApplyCycles = if ($LifecycleCycles -ge 2) { 2 } else { 0 }
    $Report.windowPollMs = $windowPollMs
    $Report.latencyGateMs = 100
    $Report.privateBytesGate = 1MB
    $Report.resourceGate = 'Warm up two Apply and Cancel pairs when measuring Apply. Use the median of up to five final samples for GDI, USER and Handles, and the maximum for Private Bytes. Check change from warmup separately for the complete run and window cycles, and from the last warmup or window sample for tray cycles.'
    $profileExpected = $fixture
    $hiddenSamples = [Collections.Generic.List[object]]::new()

    for ($cycle = 1 - $warmupCycles; $cycle -le $LifecycleCycles; $cycle++) {
        $record = [ordered]@{ cycle = $cycle; action = 'Close' }
        if ($cycle -gt 0) { $Report.lifecycle.Add($record) }
        $timer = [Diagnostics.Stopwatch]::StartNew()
        [MemReductDesktopTest]::Post($window, $wmCommand, $cmdToggle, $main.Id)
        $null = Wait-GuiState $main 'the original main window to show' {
            [MemReductDesktopTest]::FindWindow($main.Id, [IntPtr]::Zero) -eq $window -and
                [MemReductDesktopTest]::IsWindowVisible($window)
        }
        $record.showMs = $timer.Elapsed.TotalMilliseconds
        $record.mainWmNullMs = Measure-WindowMessage $main $window
        $record.mainPostToReplyMs = $timer.Elapsed.TotalMilliseconds
        $timer.Restart()
        [MemReductDesktopTest]::Post($window, $wmCommand, $cmdTraySettings, $main.Id)
        $settings = Wait-GuiState $main 'visible owned Settings' {
            $candidate = [MemReductDesktopTest]::FindWindow($main.Id, $window)
            if ([MemReductDesktopTest]::IsWindowVisible($candidate)) { $candidate }
        }
        $record.settingsOpenMs = $timer.Elapsed.TotalMilliseconds
        $record.settingsWmNullMs = Measure-WindowMessage $main $settings
        $record.settingsPostToReplyMs = $timer.Elapsed.TotalMilliseconds
        $checkbox = [MemReductDesktopTest]::FindControl($settings, 'Button', $settingsStartMinimizedId)
        if ($checkbox -eq [IntPtr]::Zero -or
            [MemReductDesktopTest]::Send($checkbox, $buttonGetCheck, 0, $main.Id) -ne $startMinimizedValue) {
            throw "Start minimized did not load from the persisted settings on cycle $cycle"
        }
        $warmupSettingsAction = $LifecycleCycles -ge 2 -and $cycle -in (-3..0)
        if ($warmupSettingsAction -or $cycle -in (1..8)) {
            $newValue = 1 - $startMinimizedValue
            $null = [MemReductDesktopTest]::Send($checkbox, $buttonSetCheck, $newValue, $main.Id)
            if ($cycle % 2 -ne 0) {
                $record.action = 'Cancel'
            }
            else {
                $record.action = 'Apply'
                $apply = [MemReductDesktopTest]::GetDlgItem($settings, $settingsApplyId)
                if ($apply -eq [IntPtr]::Zero) { throw 'Settings Apply button is unavailable' }
                $timer.Restart()
                $null = [MemReductDesktopTest]::Send($settings, $wmCommand, $settingsApplyId, $main.Id, $apply)
                $record.applyMs = $timer.Elapsed.TotalMilliseconds
                $startMinimizedValue = $newValue
                $profileExpected = $fixture.Replace('IsStartMinimized=0', "IsStartMinimized=$newValue")
            }
        }

        $timer.Restart()
        if ($record.action -eq 'Cancel') {
            [MemReductDesktopTest]::Post($settings, $wmCommand, 2, $main.Id) # IDCANCEL
        }
        else {
            [MemReductDesktopTest]::Post($settings, $wmClose, 0, $main.Id)
        }
        $null = Wait-GuiState $main 'Settings to hide' { -not [MemReductDesktopTest]::IsWindowVisible($settings) }
        $record.settingsCloseMs = $timer.Elapsed.TotalMilliseconds
        $timer.Restart()
        [MemReductDesktopTest]::Post($window, $wmClose, 0, $main.Id)
        $null = Wait-GuiState $main 'the original main window to hide in the tray' {
            [MemReductDesktopTest]::FindWindow($main.Id, [IntPtr]::Zero) -eq $window -and
                -not [MemReductDesktopTest]::IsWindowVisible($window)
        }
        $record.hideMs = $timer.Elapsed.TotalMilliseconds
        $null = Measure-WindowMessage $main $window
        $record.sample = Get-DesktopSample $main $cycle 'hidden'
        if ([Convert]::ToHexString([IO.File]::ReadAllBytes($profile)) -cne
            [Convert]::ToHexString([Text.Encoding]::ASCII.GetBytes($profileExpected))) {
            throw "Profile bytes differ from expected after $($record.action) on cycle $cycle"
        }
        $record.profileSha256 = (Get-FileHash -LiteralPath $profile).Hash
        if ($cycle -le 0) {
            $Report.warmup.Add($record)
            continue
        }
        $hiddenSamples.Add($record.sample)
    }

    if ($TaskbarCycles) {
        $Report.traySettleMs = 150
        $Report.trayRemovalTimeoutMs = $timeoutMs
        $Report.trayRemovalMethod = 'Wait for pending refreshes, check WM_NULL and hidden tray state, issue one NIM_DELETE. Query times start on return from DELETE. Recovery timing starts immediately before Post.'
    }
    for ($cycle = 1; $cycle -le $TaskbarCycles; $cycle++) {
        $record = [ordered]@{ cycle = $cycle }
        $Report.taskbar.Add($record)
        if (-not [MemReductDesktopTest]::HasTrayIcon($window, $main.Id)) {
            throw "The preview tray icon is already absent before cycle $cycle"
        }
        # A previous window show or tray recovery can still have a 50 ms
        # refresh pending. Give it the same settling interval on every cycle.
        $setup = [Diagnostics.Stopwatch]::StartNew()
        Start-Sleep -Milliseconds $Report.traySettleMs
        $record.settleMs = $setup.Elapsed.TotalMilliseconds
        $record.beforeDeleteWmNullMs = Measure-WindowMessage $main $window
        if ($main.HasExited -or [MemReductDesktopTest]::IsWindowVisible($window) -or
            -not [MemReductDesktopTest]::HasTrayIcon($window, $main.Id)) {
            throw "Expected a hidden window with its tray icon before removal on cycle $cycle"
        }
        $record.removal = [MemReductDesktopTest]::RemoveTrayIcon($window, $main.Id, $windowPollMs, $timeoutMs)
        $record.preparationMs = $setup.Elapsed.TotalMilliseconds
        if (-not $record.removal.DeleteAccepted) {
            throw "Shell refused NIM_DELETE for the test tray icon on cycle $cycle"
        }
        if (-not $record.removal.Absent) {
            $trace = $record.removal
            throw "Tray icon absence not confirmed on cycle $cycle (PID $($main.Id), queries $($trace.Queries.Count), last HRESULT $($trace.LastHResult), longest GetRect $($trace.MaxQueryMs) ms, wait $($trace.WaitMs) ms)"
        }
        $record.iconRemoved = $true
        $timer = [Diagnostics.Stopwatch]::StartNew()
        [MemReductDesktopTest]::Post($window, $trayMessage, 0, $main.Id)
        $null = Wait-GuiState $main 'its tray icon to return after TaskbarCreated' {
            [MemReductDesktopTest]::HasTrayIcon($window, $main.Id)
        }
        $record.recoveryMs = $timer.Elapsed.TotalMilliseconds
        $record.iconRestored = $true
        $record.wmNullMs = Measure-WindowMessage $main $window
        $record.trayPostToReplyMs = $timer.Elapsed.TotalMilliseconds
        $record.sample = Get-DesktopSample $main $cycle 'tray-recovered'
        $hiddenSamples.Add($record.sample)
    }

    if (-not [MemReductDesktopTest]::HasTrayIcon($window, $main.Id)) {
        throw 'The preview tray icon is absent before exit'
    }
    [MemReductDesktopTest]::Post($window, $wmCommand, $cmdExit, $main.Id)
    Assert-GuiExited $main 'Lifecycle GUI'
    $Report.exitCode = $main.ExitCode
    Assert-NoPreviewInstance
    if ([Convert]::ToHexString([IO.File]::ReadAllBytes($profile)) -cne
        [Convert]::ToHexString([Text.Encoding]::ASCII.GetBytes($profileExpected))) {
        throw 'Profile bytes differ from expected after tray cycles and exit'
    }
    $Report.profileFinalSha256 = (Get-FileHash -LiteralPath $profile).Hash
    $Report.profileRestored = $Report.profileInitialSha256 -eq $Report.profileFinalSha256
    $expectedFiles = @('memreduct-rs-gui.exe', 'memreduct-rs-preview.ini', 'portable.dat')
    $extraEntries = @(Get-ChildItem -LiteralPath (Split-Path -Parent $portableExe) -Force |
        Where-Object Name -NotIn $expectedFiles)
    if ($extraEntries.Count) { throw "Unexpected portable directory entries: $($extraEntries.Name -join ', ')" }

    $baseline = $Report.warmup[-1].sample
    $Report.resources = Get-DesktopResourceSummary $baseline $hiddenSamples
    Test-DesktopResources $Report 'Complete run' $Report.resources
    $Report.resourcesByPhase = [ordered]@{}
    if ($LifecycleCycles) {
        $Report.resourcesByPhase.lifecycle = Get-DesktopResourceSummary $baseline @($Report.lifecycle | ForEach-Object { $_.sample })
        Test-DesktopResources $Report 'Window cycles' $Report.resourcesByPhase.lifecycle
        $baseline = $Report.lifecycle[-1].sample
    }
    if ($TaskbarCycles) {
        $Report.resourcesByPhase.taskbar = Get-DesktopResourceSummary $baseline @($Report.taskbar | ForEach-Object { $_.sample })
        Test-DesktopResources $Report 'Tray cycles' $Report.resourcesByPhase.taskbar
    }
    Set-DesktopLatencyReport $Report
    if ($Report.gateFailures.Count) { throw ($Report.gateFailures -join ' ') }
}

function Get-RareHotkeyState {
    [ordered]@{
        F9Free = [MemReductDesktopTest]::IsRareHotkeyFree(0x78)
        F10Free = [MemReductDesktopTest]::IsRareHotkeyFree(0x79)
        F11Free = [MemReductDesktopTest]::IsRareHotkeyFree(0x7A)
    }
}

function Invoke-HotkeyLifecycle($Report) {
    $currentProcess = [Diagnostics.Process]::GetCurrentProcess()
    try { $Report.runnerElevated = [MemReductDesktopTest]::IsElevated($currentProcess.SafeHandle) }
    finally { $currentProcess.Dispose() }
    if ($Report.runnerElevated) { throw 'Hotkey lifecycle requires a non-elevated runner.' }
    Assert-NoPreviewInstance
    $Report.modifiers = 'Ctrl+Alt+Shift'
    $Report.beforeLaunch = Get-RareHotkeyState
    if (-not ($Report.beforeLaunch.F9Free -and $Report.beforeLaunch.F10Free -and $Report.beforeLaunch.F11Free)) {
        throw 'Hotkey lifecycle requires Ctrl+Alt+Shift+F9, F10 and F11 to be initially free.'
    }

    $hotkeySet = 0x0401 # HKM_SETHOTKEY
    $hotkeyGet = 0x0402 # HKM_GETHOTKEY
    # HOTKEYF_SHIFT | HOTKEYF_CONTROL | HOTKEYF_ALT in the high byte.
    $firstKey = 0x0778
    $secondKey = 0x0779
    $occupiedKey = 0x077A
    $portableExe = New-TestGui (Join-Path $work 'hotkey')
    $profile = Join-Path (Split-Path -Parent $portableExe) 'memreduct-rs-preview.ini'
    $fixture = @(
        '[memreduct]', 'IsStartMinimized=0', 'AutoreductEnable=0', 'AutoreductIntervalEnable=0',
        'IsShowReductConfirmation=1', 'HotkeyCleanEnable=1', "HotkeyClean=$firstKey", 'StatisticLastReduct=1700000000',
        '[desktop-hotkey-fixture]', 'Sentinel=preserve this line', ''
    ) -join "`r`n"
    [IO.File]::WriteAllText($profile, $fixture, [Text.Encoding]::ASCII)
    $Report.profileInitialSha256 = (Get-FileHash -LiteralPath $profile).Hash

    $main = Start-TestGui $portableExe
    $Report.pid = $main.Id
    $Report.guiElevated = [MemReductDesktopTest]::IsElevated($main.SafeHandle)
    if ($Report.guiElevated) { throw 'The preview GUI unexpectedly started elevated.' }
    $window = Wait-GuiState $main 'the visible hotkey test main window' {
        $candidate = [MemReductDesktopTest]::FindWindow($main.Id, [IntPtr]::Zero)
        if ([MemReductDesktopTest]::IsWindowVisible($candidate)) { $candidate }
    }
    $null = Measure-WindowMessage $main $window
    $Report.afterLaunch = Get-RareHotkeyState
    if ($Report.afterLaunch.F9Free -or -not $Report.afterLaunch.F10Free) {
        throw 'The preview did not reserve Ctrl+Alt+Shift+F9 at ordinary startup.'
    }

    [MemReductDesktopTest]::Post($window, $wmCommand, $cmdSettings, $main.Id)
    $settings = Wait-GuiState $main 'visible owned Settings for hotkey test' {
        $candidate = [MemReductDesktopTest]::FindWindow($main.Id, $window)
        if ([MemReductDesktopTest]::IsWindowVisible($candidate)) { $candidate }
    }
    $hotkey = [MemReductDesktopTest]::FindControl($settings, 'msctls_hotkey32')
    $apply = [MemReductDesktopTest]::GetDlgItem($settings, $settingsApplyId)
    if ($hotkey -eq [IntPtr]::Zero -or $apply -eq [IntPtr]::Zero -or
        [MemReductDesktopTest]::Send($hotkey, $hotkeyGet, 0, $main.Id) -ne $firstKey) {
        throw 'Settings did not load Ctrl+Alt+Shift+F9 into its hotkey control.'
    }

    $null = [MemReductDesktopTest]::Send($hotkey, $hotkeySet, $secondKey, $main.Id)
    $null = [MemReductDesktopTest]::Send($settings, $wmCommand, $settingsApplyId, $main.Id, $apply)
    $Report.afterApply = Get-RareHotkeyState
    if (-not $Report.afterApply.F9Free -or $Report.afterApply.F10Free) {
        throw 'Apply failed to release F9 and reserve F10.'
    }
    $expectedProfile = $fixture.Replace("HotkeyClean=$firstKey", "HotkeyClean=$secondKey")
    if ([IO.File]::ReadAllText($profile, [Text.Encoding]::ASCII) -cne $expectedProfile) {
        throw 'Apply failed to save F10 or changed unrelated profile contents.'
    }
    $Report.profileAppliedSha256 = (Get-FileHash -LiteralPath $profile).Hash

    $reservation = [MemReductDesktopTest+RareHotkeyReservation]::new(0x7A)
    try {
        $startMinimized = [MemReductDesktopTest]::FindControl($settings, 'Button', $settingsStartMinimizedId)
        if ($startMinimized -eq [IntPtr]::Zero) { throw 'Settings is missing Start minimized.' }
        $null = [MemReductDesktopTest]::Send($startMinimized, $buttonSetCheck, $buttonChecked, $main.Id)
        $null = [MemReductDesktopTest]::Send($hotkey, $hotkeySet, $occupiedKey, $main.Id)
        $null = [MemReductDesktopTest]::Send($settings, $wmCommand, $settingsApplyId, $main.Id, $apply)
        $Report.conflictStatus = [MemReductDesktopTest]::FindOwnedStaticText(
            $settings, $main.Id, 'Cannot register cleanup hotkey:')
        $Report.afterConflict = Get-RareHotkeyState
        $Report.conflictControlValue = [MemReductDesktopTest]::Send($hotkey, $hotkeyGet, 0, $main.Id)
        $Report.conflictKeepsCheckboxEdit = [MemReductDesktopTest]::Send($startMinimized, $buttonGetCheck, 0, $main.Id) -eq $buttonChecked
        $Report.profileConflictSha256 = (Get-FileHash -LiteralPath $profile).Hash
        if (-not $Report.conflictStatus -or $Report.afterConflict.F10Free -or $Report.afterConflict.F11Free -or
            $Report.conflictControlValue -ne $occupiedKey -or -not $Report.conflictKeepsCheckboxEdit -or
            $Report.profileConflictSha256 -ne $Report.profileAppliedSha256) {
            throw 'Conflicting Apply must preserve the F10 registration, pending edits and every profile byte.'
        }
    }
    finally {
        $reservation.Dispose()
    }
    $Report.afterConflictRelease = Get-RareHotkeyState
    if (-not $Report.afterConflictRelease.F11Free -or $Report.afterConflictRelease.F10Free) {
        throw 'F11 must be free after releasing the conflict probe while the preview still owns F10.'
    }

    [MemReductDesktopTest]::Post($settings, $wmClose, 0, $main.Id)
    [MemReductDesktopTest]::Post($window, $wmCommand, $cmdExit, $main.Id)
    Assert-GuiExited $main 'Hotkey lifecycle GUI'
    $Report.exitCode = $main.ExitCode
    Assert-NoPreviewInstance
    $Report.afterExit = Get-RareHotkeyState
    if (-not ($Report.afterExit.F9Free -and $Report.afterExit.F10Free -and $Report.afterExit.F11Free)) {
        throw 'All test hotkeys must be free after the preview exits.'
    }
    $Report.profileFinalSha256 = (Get-FileHash -LiteralPath $profile).Hash
    if ($Report.profileFinalSha256 -ne $Report.profileAppliedSha256) {
        throw 'The portable profile changed after the successful Apply.'
    }

    $reservation = [MemReductDesktopTest+RareHotkeyReservation]::new(0x79)
    try {
        $retryProcess = Start-TestGui $portableExe
        $retryWindow = Wait-GuiState $retryProcess 'the main window with a startup hotkey conflict' {
            $candidate = [MemReductDesktopTest]::FindWindow($retryProcess.Id, [IntPtr]::Zero)
            if ([MemReductDesktopTest]::IsWindowVisible($candidate)) { $candidate }
        }
        $Report.startupConflict = [MemReductDesktopTest]::FindOwnedStaticText(
            $retryWindow, $retryProcess.Id, 'Cannot register cleanup hotkey:')
        if (-not $Report.startupConflict) { throw 'The preview did not report the startup conflict.' }
    }
    finally { $reservation.Dispose() }

    [MemReductDesktopTest]::Post($retryWindow, $wmCommand, $cmdSettings, $retryProcess.Id)
    $retrySettings = Wait-GuiState $retryProcess 'settings after releasing the startup hotkey' {
        $candidate = [MemReductDesktopTest]::FindWindow($retryProcess.Id, $retryWindow)
        if ([MemReductDesktopTest]::IsWindowVisible($candidate)) { $candidate }
    }
    $retryApply = [MemReductDesktopTest]::GetDlgItem($retrySettings, $settingsApplyId)
    $null = [MemReductDesktopTest]::Send($retrySettings, $wmCommand, $settingsApplyId, $retryProcess.Id, $retryApply)
    $Report.recoveredStartupHotkey = -not (Get-RareHotkeyState).F10Free
    if (-not $Report.recoveredStartupHotkey -or (Get-FileHash -LiteralPath $profile).Hash -ne $Report.profileFinalSha256 -or
        [MemReductDesktopTest]::FindOwnedStaticText($retryWindow, $retryProcess.Id, 'Cannot register cleanup hotkey:')) {
        throw 'Apply failed to reserve the unchanged startup hotkey without rewriting the profile.'
    }
    [MemReductDesktopTest]::Post($retryWindow, $wmCommand, $cmdExit, $retryProcess.Id)
    Assert-GuiExited $retryProcess 'Recovered hotkey GUI'
    if (-not (Get-RareHotkeyState).F10Free) { throw 'The recovered hotkey was not released.' }
    $expectedFiles = @('memreduct-rs-gui.exe', 'memreduct-rs-preview.ini', 'portable.dat')
    $extraEntries = @(Get-ChildItem -LiteralPath (Split-Path -Parent $portableExe) -Force |
        Where-Object Name -NotIn $expectedFiles)
    if ($extraEntries.Count) { throw "Unexpected portable directory entries: $($extraEntries.Name -join ', ')" }
}

function Assert-CProfileReadback(
    [string]$Probe,
    [string]$Path,
    [string]$Minimized,
    [string]$Sentinel,
    [System.Collections.IDictionary]$ExpectedG2 = $null
) {
    if (-not $Probe) { return }
    $ini = Get-MrCanonicalPath $Path
    if (-not (Test-MrChildPath -Path $ini -Root $work)) {
        throw "The C parser fixture escaped the test directory: $ini"
    }

    $hash = (Get-FileHash -LiteralPath $ini).Hash
    Write-Host "Checking $(Split-Path -Leaf $ini) with $(Split-Path -Leaf $Probe)"
    $probeArguments = @($ini, 'desktop-smoke-fixture', 'FixtureSentinel', $Minimized, '131', '2147483648', $Sentinel)
    if ($ExpectedG2 -and $ExpectedG2.Count) {
        $probeArguments += '--expect-g2'
        foreach ($key in $ExpectedG2.Keys) {
            $probeArguments += [string]$key
            $probeArguments += [string]$ExpectedG2[$key]
        }
    }
    & $Probe @probeArguments
    if ($LASTEXITCODE -ne 0) { throw "C profile readback disagrees with $ini" }
    if ((Get-FileHash -LiteralPath $ini).Hash -ne $hash) { throw "C profile readback changed $ini" }
}

function Invoke-ProfileFixture {
    param(
        [string]$Name,
        [Text.Encoding]$Encoding,
        [string]$Sentinel,
        [switch]$Roaming,
        [switch]$ReadSourceInC,
        [switch]$ImportAsAnsi
    )

    $caseDir = Join-Path $work $Name
    $guiDir = Join-Path $caseDir 'preview'
    $testExe = New-TestGui $guiDir -Roaming:$Roaming
    $sourceDir = if ($Roaming) { Join-Path $caseDir 'original\Henry++\Mem Reduct' } else { Join-Path $caseDir 'original' }
    $null = [IO.Directory]::CreateDirectory($sourceDir)
    $sourceProfile = Join-Path $sourceDir 'memreduct.ini'
    $header = @('[ memreduct ] ; settings')
    if ($Name -eq 'roaming-utf16') {
        $header += "$([char]0x00A0)IsStartMinimized=73"
    }
    # Keep every key read by G2Settings::apply_pairs in one profile. Values
    # outside the UI ranges are deliberate: G2 normalizes them for display
    # (150 -> 100, interval 0 -> 1, warning 1000 -> 100), while an unchanged
    # Apply must preserve their original C-compatible bytes. CheckUpdatesPeriod
    # is read by G2 but intentionally has no writer in the current Apply path.
    $g2ProfileValues = [ordered]@{
        Language = 'Deutsch'
        AutoreductEnable = 'TRUE'
        AutoreductValue = '150'
        AutoreductIntervalEnable = '1'
        AutoreductIntervalValue = '0'
        AlwaysOnTop = '1'
        IsStartMinimized = '0'
        IsShowReductConfirmation = 'false'
        IsNotificationsSound = '0'
        BalloonCleanResults = 'false'
        LogCleanResults = '1'
        TrayLevelWarning = '1000'
        TrayLevelDanger = '0'
        TrayActionDc = '2'
        TrayActionMc = '0'
        CheckUpdatesPeriod = '48'
        ReductMask2 = '0x83'
        IsAllowStandbyListCleanup = '0'
        HotkeyCleanEnable = '0'
        HotkeyClean = '884'
        TrayUseTransparency = '1'
        TrayShowBorder = '0'
        TrayRoundCorners = '1'
        TrayChangeBg = '1'
        TrayUseAntialiasing = '0'
        TrayColorText = '66051'
        TrayColorBg = '1193046'
        TrayColorWarning = '6311952'
        TrayColorDanger = '16702650'
        TrayFont = 'Consolas;9;700'
        StatisticLastReduct = '2147483648'
        UnrecognizedSetting = 'keep'
    }
    $g2Lines = foreach ($key in $g2ProfileValues.Keys) { "$key=$($g2ProfileValues[$key])" }
    $fixture = ($header + $g2Lines + @(
        '[desktop-smoke-fixture]', "FixtureSentinel=$Sentinel",
        '[MEMREDUCT]', 'ISSTARTMINIMIZED=0', 'REDUCTMASK2=0xE7',
        'LANGUAGE=English', 'AUTOREDUCTVALUE=42', ''
    )) -join [Environment]::NewLine
    [IO.File]::WriteAllText($sourceProfile, $fixture, $Encoding)
    $sourceHash = (Get-FileHash -LiteralPath $sourceProfile).Hash
    if ($ReadSourceInC) {
        Assert-CProfileReadback $legacyProfileReadbackExe $sourceProfile '0' $Sentinel $g2ProfileValues
    }

    $profileDir = if ($Roaming) { Join-Path $guiDir 'roaming\Henry++\Mem Reduct Rust Preview' } else { $guiDir }
    $previewProfile = Join-Path $profileDir 'memreduct-rs-preview.ini'
    Assert-NoPreviewInstance
    $importOption = if ($ImportAsAnsi) { '--import-ansi-profile' } else { '--import-profile' }
    $process = Start-TestGui $testExe @('--start-minimized', '-nowow64', $importOption, $sourceProfile)
    $window = Wait-GuiState $process "the main window for $Name" {
        $candidate = [MemReductDesktopTest]::FindWindow($process.Id, [IntPtr]::Zero)
        if ([MemReductDesktopTest]::FindControl($candidate, 'Static', 1100) -ne [IntPtr]::Zero) { $candidate }
    }
    if ([MemReductDesktopTest]::IsWindowVisible($window)) {
        throw "--start-minimized unexpectedly shows the main window for $Name"
    }
    if (-not (Test-Path -LiteralPath $previewProfile -PathType Leaf)) {
        throw "Profile import did not create $previewProfile"
    }
    if ($ImportAsAnsi) {
        if ([IO.File]::ReadAllText($previewProfile) -cne $fixture) {
            throw "ANSI profile import did not preserve the source text for $Name"
        }
    } elseif ((Get-FileHash -LiteralPath $previewProfile).Hash -ne $sourceHash) {
        throw "Profile import did not copy $sourceProfile to $previewProfile"
    }
    $checkMetadata = $Name -eq 'portable-ansi' -and
        [IO.DriveInfo]::new([IO.Path]::GetPathRoot($previewProfile)).DriveFormat -eq 'NTFS'
    if ($checkMetadata) {
        $profileAcl = Get-Acl -LiteralPath $previewProfile
        $profileAcl.SetAccessRuleProtection($true, $true)
        Set-Acl -LiteralPath $previewProfile -AclObject $profileAcl
        $access = [Security.AccessControl.AccessControlSections]::Access
        $beforeDacl = (Get-Acl -LiteralPath $previewProfile).GetSecurityDescriptorSddlForm($access)
        $streamPath = $previewProfile + ':memreduct-metadata'
        [IO.File]::WriteAllText($streamPath, 'profile stream sentinel', [Text.Encoding]::ASCII)
    }
    [MemReductDesktopTest]::Post($window, $wmCommand, $cmdToggle, $process.Id)
    $null = Wait-GuiState $process "the tray Show command for $Name" {
        [MemReductDesktopTest]::IsWindowVisible($window)
    }
    [MemReductDesktopTest]::Post($window, $wmCommand, $cmdSettings, $process.Id)
    $settings = Wait-GuiState $process "settings for $Name" {
        $candidate = [MemReductDesktopTest]::FindWindow($process.Id, $window)
        if ([MemReductDesktopTest]::IsWindowVisible($candidate)) { $candidate }
    }
    $startMinimized = [MemReductDesktopTest]::FindControl($settings, 'Button', $settingsStartMinimizedId)
    $apply = [MemReductDesktopTest]::GetDlgItem($settings, $settingsApplyId)
    if ($startMinimized -eq [IntPtr]::Zero -or $apply -eq [IntPtr]::Zero) {
        throw "Settings are missing Start minimized or Apply for $Name"
    }
    if ([MemReductDesktopTest]::Send($startMinimized, $buttonGetCheck, 0, $process.Id) -ne 0) {
        throw "Settings did not load Start minimized as disabled for $Name"
    }
    $null = [MemReductDesktopTest]::Send($startMinimized, $buttonSetCheck, $buttonChecked, $process.Id)
    if ($checkMetadata) {
        $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
        try { $sid = $identity.User }
        finally { $identity.Dispose() }
        $originalDirectoryAcl = Get-Acl -LiteralPath $profileDir
        foreach ($deniedRights in @('CreateFiles, CreateDirectories', 'CreateDirectories')) {
            $restrictedAcl = Get-Acl -LiteralPath $profileDir
            $denyCreate = [Security.AccessControl.FileSystemAccessRule]::new($sid,
                [Security.AccessControl.FileSystemRights]$deniedRights,
                [Security.AccessControl.AccessControlType]::Deny)
            $restrictedAcl.AddAccessRule($denyCreate)
            try {
                Set-Acl -LiteralPath $profileDir -AclObject $restrictedAcl
                $null = [MemReductDesktopTest]::Send($settings, $wmCommand, $settingsApplyId, $process.Id, $apply)
                if ($deniedRights -ne 'CreateDirectories') {
                    $errorText = [MemReductDesktopTest]::FindOwnedStaticText($settings, $process.Id, 'Settings could not be saved:')
                    if (-not $errorText -or (Get-FileHash -LiteralPath $previewProfile).Hash -ne $sourceHash) {
                        throw 'Apply with a read-only profile directory did not report failure or preserve the INI'
                    }
                }
            }
            finally {
                Set-Acl -LiteralPath $profileDir -AclObject $originalDirectoryAcl
            }
        }
    } else {
        $null = [MemReductDesktopTest]::Send($settings, $wmCommand, $settingsApplyId, $process.Id, $apply)
    }
    $expectedProfile = $fixture.Replace('IsStartMinimized=0', 'IsStartMinimized=1')
    if ([IO.File]::ReadAllText($previewProfile) -cne $expectedProfile) {
        throw "Apply changed an unrelated profile value or failed to update IsStartMinimized for $Name"
    }
    if ($checkMetadata) {
        $afterDacl = (Get-Acl -LiteralPath $previewProfile).GetSecurityDescriptorSddlForm($access)
        if ($afterDacl -cne $beforeDacl -or [IO.File]::ReadAllText($streamPath) -cne 'profile stream sentinel') {
            throw 'Apply changed the profile DACL or its named stream'
        }
        Write-Host 'PASS Apply handles a read-only profile directory and preserves the DACL and named stream after retry'
    }
    [MemReductDesktopTest]::Post($settings, $wmClose, 0, $process.Id)
    [MemReductDesktopTest]::Post($window, $wmCommand, $cmdExit, $process.Id)
    Assert-GuiExited $process "Preview for $Name"
    if ((Get-FileHash -LiteralPath $sourceProfile).Hash -ne $sourceHash) {
        throw "Profile import or Apply changed the source for $Name"
    }
    $appliedG2ProfileValues = [ordered]@{}
    foreach ($key in $g2ProfileValues.Keys) { $appliedG2ProfileValues[$key] = $g2ProfileValues[$key] }
    $appliedG2ProfileValues['IsStartMinimized'] = '1'
    Assert-CProfileReadback $profileReadbackExe $previewProfile '1' $Sentinel $appliedG2ProfileValues
    Assert-CProfileReadback $legacyProfileReadbackExe $previewProfile '1' $Sentinel $appliedG2ProfileValues
    $readback = if ($readbackEnabled) { ", C readback of $($appliedG2ProfileValues.Count) profile keys" } else { '' }
    Write-Host "PASS profile import, Apply and preservation for $Name (code page $($Encoding.CodePage)$readback)"
}

$exeFull = (Get-Item -LiteralPath $Exe).FullName
$profileReadbackExe = if ($CProfileReadback) { (Get-Item -LiteralPath $CProfileReadback).FullName }
$legacyProfileReadbackExe = if ($LegacyCProfileReadback) { (Get-Item -LiteralPath $LegacyCProfileReadback).FullName }
$readbackEnabled = $profileReadbackExe -or $legacyProfileReadbackExe
$tempRoot = Get-MrCanonicalPath ([IO.Path]::GetTempPath())
$work = Join-Path $tempRoot ('memreduct-rs-desktop-' + [guid]::NewGuid().ToString('N'))
$processes = [Collections.Generic.List[Diagnostics.Process]]::new()

New-Item -ItemType Directory -Path $work | Out-Null
try {
    if ($LifecycleCycles -or $TaskbarCycles -or $HotkeyLifecycle -or $LegacyCoexistencePid) {
        if ($readbackEnabled) { throw 'C profile readback belongs to the profile smoke.' }
        if (-not $ReportPath) { throw 'Specify -ReportPath to record the results.' }
        $reportFile = Get-MrCanonicalPath $ReportPath
        $stream = [IO.File]::Open($reportFile, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write)
        try {
            $report = [ordered]@{
                schemaVersion = 1
                result = 'failed'
                startedUtc = [DateTime]::UtcNow.ToString('o')
                exe = $exeFull
                exeSha256 = (Get-FileHash -LiteralPath $exeFull).Hash
                scriptSha256 = (Get-FileHash -LiteralPath $PSCommandPath).Hash
                probesScriptSha256 = (Get-FileHash -LiteralPath (Join-Path $PSScriptRoot 'gui-desktop-probes.ps1')).Hash
                countersScriptSha256 = (Get-FileHash -LiteralPath (Join-Path $PSScriptRoot 'gui-desktop-counters.ps1')).Hash
                lifecycleRequested = $LifecycleCycles
                taskbarRequested = $TaskbarCycles
                warmupSeconds = $WarmupSeconds
                hotkeyRequested = [bool]$HotkeyLifecycle
                scope = 'Short ordinary Release preview run. Tray cycles use targeted TaskbarCreated after removing the preview icon. Hotkey lifecycle checks Win32 registrations without sending keypresses. No Explorer restart or long-duration acceptance.'
                warmup = [Collections.Generic.List[object]]::new()
                lifecycle = [Collections.Generic.List[object]]::new()
                taskbar = [Collections.Generic.List[object]]::new()
                gateFailures = [Collections.Generic.List[string]]::new()
            }
            try {
                if ($LifecycleCycles -or $TaskbarCycles) {
                    Invoke-DesktopLifecycle $report
                    Write-Host "PASS $LifecycleCycles window/Settings cycles and $TaskbarCycles targeted TaskbarCreated cycles"
                }
                if ($HotkeyLifecycle) {
                    $report.hotkey = [ordered]@{}
                    Invoke-HotkeyLifecycle $report.hotkey
                    Write-Host 'PASS hotkey startup registration, Apply, conflict rollback and Exit release'
                }
                if ($LegacyCoexistencePid) {
                    $report.legacyCoexistence = [ordered]@{}
                    Invoke-LegacyCoexistence $report.legacyCoexistence
                    Write-Host 'PASS existing C tray, isolated preview and activation on repeat launch'
                }
                $report.result = 'passed'
            }
            catch {
                $report.failure = $_.Exception.Message
                throw
            }
            finally {
                $report.finishedUtc = [DateTime]::UtcNow.ToString('o')
                $bytes = [Text.Encoding]::UTF8.GetBytes(($report | ConvertTo-Json -Depth 10))
                $stream.Write($bytes)
            }
        }
        finally {
            $stream.Dispose()
            Write-Host "Desktop lifecycle report $reportFile"
        }
        exit 0
    }
    if ($ReportPath) { throw '-ReportPath requires lifecycle, taskbar, hotkey, or legacy coexistence checks.' }

    $portableExe = New-TestGui (Join-Path $work 'ordinary')
    Assert-NoPreviewInstance
    $main = Start-TestGui $portableExe
    $window = Wait-GuiState $main 'the visible ordinary main window' {
        $candidate = [MemReductDesktopTest]::FindWindow($main.Id, [IntPtr]::Zero)
        if ([MemReductDesktopTest]::IsWindowVisible($candidate)) { $candidate }
    }
    foreach ($id in @(1100, 1101, 1102, 1110, 1111, 1112, 1120, 1121, 1122, 1130, 1140, 1141)) {
        if ([MemReductDesktopTest]::FindControl($window, 'Static', $id) -eq [IntPtr]::Zero) {
            throw "Ordinary main window is missing dashboard label $id"
        }
    }
    foreach ($id in 1150..1152) {
        if ([MemReductDesktopTest]::FindControl($window, 'msctls_progress32', $id) -eq [IntPtr]::Zero) {
            throw "Ordinary main window is missing memory bar $id"
        }
    }
    $elevated = [MemReductDesktopTest]::IsElevated($main.SafeHandle)
    $visibleAction = if ($elevated) { 165 } else { 203 }
    $otherAction = if ($elevated) { 203 } else { 165 }
    if (-not [MemReductDesktopTest]::IsWindowVisible([MemReductDesktopTest]::GetDlgItem($window, $visibleAction)) -or
        [MemReductDesktopTest]::GetDlgItem($window, $otherAction) -ne [IntPtr]::Zero) {
        throw 'The dashboard does not show the single action for the current token'
    }

    [MemReductDesktopTest]::PostFunctionKey($window, 0x70, $main.Id) # F1
    $about = Wait-GuiState $main 'the About dialog opened by F1' {
        $candidate = [MemReductDesktopTest]::FindOwnedDialog($main.Id, $window)
        if ([MemReductDesktopTest]::IsWindowVisible($candidate)) { $candidate }
    }
    $null = [MemReductDesktopTest]::Send($about, $wmClose, 0, $main.Id)
    $null = Wait-GuiState $main 'the About dialog to close' {
        [MemReductDesktopTest]::FindOwnedDialog($main.Id, $window) -eq [IntPtr]::Zero
    }

    [MemReductDesktopTest]::PostFunctionKey($window, 0x71, $main.Id) # F2
    $settings = Wait-GuiState $main 'the visible settings window owned by the main window' {
        $candidate = [MemReductDesktopTest]::FindWindow($main.Id, $window)
        if ([MemReductDesktopTest]::IsWindowVisible($candidate)) { $candidate }
    }
    $tab = [MemReductDesktopTest]::FindControl($settings, 'SysTabControl32')
    if ($tab -eq [IntPtr]::Zero -or [MemReductDesktopTest]::Send($tab, $tabGetItemCount, 0, $main.Id) -ne 5) {
        throw 'Ordinary settings window must contain five tabs'
    }
    foreach ($class in @('ComboBox', 'Edit', 'msctls_hotkey32')) {
        if ([MemReductDesktopTest]::FindControl($settings, $class) -eq [IntPtr]::Zero) {
            throw "Ordinary settings window is missing a $class control"
        }
    }
    if ([MemReductDesktopTest]::GetDlgItem($settings, $settingsApplyId) -eq [IntPtr]::Zero) {
        throw 'Ordinary settings window is missing Apply'
    }
    [MemReductDesktopTest]::Post($settings, $wmClose, 0, $main.Id)
    $null = Wait-GuiState $main 'settings to close' { -not [MemReductDesktopTest]::IsWindowVisible($settings) }
    Write-Host 'PASS ordinary GUI startup, dashboard, F1 About and F2 Settings'

    [MemReductDesktopTest]::Post($window, $wmClose, 0, $main.Id)
    $null = Wait-GuiState $main 'the main window to hide in the tray' {
        [MemReductDesktopTest]::FindWindow($main.Id, [IntPtr]::Zero) -eq $window -and
            -not [MemReductDesktopTest]::IsWindowVisible($window)
    }
    $duplicate = Start-TestGui $portableExe
    Assert-GuiExited $duplicate 'Second GUI launch'
    $null = Wait-GuiState $main 'the original main window to show after the second launch' {
        [MemReductDesktopTest]::FindWindow($main.Id, [IntPtr]::Zero) -eq $window -and
            [MemReductDesktopTest]::IsWindowVisible($window)
    }
    [MemReductDesktopTest]::Post($window, $wmCommand, $cmdExit, $main.Id)
    Assert-GuiExited $main 'Ordinary GUI'
    Write-Host 'PASS close to tray, activation by repeat launch and Exit'

    [Text.Encoding]::RegisterProvider([Text.CodePagesEncodingProvider]::Instance)
    $codePage = (Get-WinSystemLocale).TextInfo.ANSICodePage
    $legacyEncoding = [Text.Encoding]::GetEncoding($codePage,
        [Text.EncoderFallback]::ExceptionFallback, [Text.DecoderFallback]::ExceptionFallback)
    $sentinel = $null
    foreach ($codePoint in @(0x00E9, 0x0416, 0x03A6, 0x05D0, 0x0627, 0x0E01, 0x6F22, 0xAC00)) {
        $character = [string][char]$codePoint
        try {
            [void]$legacyEncoding.GetByteCount($character)
            $sentinel = $character
            break
        }
        catch [Text.EncoderFallbackException] {}
    }
    if (-not $sentinel) { throw "No non-ASCII test character is available for system code page $codePage" }
    Invoke-ProfileFixture -Name 'portable-ansi' -Encoding $legacyEncoding -Sentinel $sentinel -ReadSourceInC
    if ($readbackEnabled) {
        $unicodeSentinel = [string][char]0x0416 + [char]0x2603 + [char]::ConvertFromUtf32(0x1F680)
        Invoke-ProfileFixture -Name 'roaming-utf16' -Encoding ([Text.Encoding]::Unicode) -Sentinel $unicodeSentinel -Roaming -ReadSourceInC
        Invoke-ProfileFixture -Name 'portable-utf8-bom' -Encoding ([Text.UTF8Encoding]::new($true)) -Sentinel $unicodeSentinel
        Invoke-ProfileFixture -Name 'roaming-utf8' -Encoding ([Text.UTF8Encoding]::new($false)) -Sentinel $unicodeSentinel -Roaming
        $ambiguousAnsi = $null
        try { $ambiguousAnsi = $legacyEncoding.GetString([byte[]]@(0xC2, 0xA9)) }
        catch [Text.DecoderFallbackException] {}
        if ($ambiguousAnsi -and $ambiguousAnsi -cne [string][char]0x00A9) {
            Invoke-ProfileFixture -Name 'portable-explicit-ansi' -Encoding $legacyEncoding -Sentinel $ambiguousAnsi -ReadSourceInC -ImportAsAnsi
        }
    }
}
finally {
    foreach ($process in $processes) {
        try {
            if (-not $process.HasExited) {
                $process.Kill()
                if (-not $process.WaitForExit($timeoutMs)) {
                    Write-Warning "Timed out terminating desktop smoke PID $($process.Id)"
                }
            }
        }
        catch [InvalidOperationException] {
            if (-not $process.HasExited) { throw }
        }
        finally {
            $process.Dispose()
        }
    }
    $check = Get-MrCanonicalPath $work
    if ($check -ceq $work -and (Test-MrChildPath -Path $check -Root $tempRoot)) {
        Remove-Item -LiteralPath $check -Recurse -Force
    }
}
exit 0
