#Requires -Version 7.0
# A single push on a disposable, native GitHub-hosted job only. No local mode.
[CmdletBinding()]
param()
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$base = '4c0c6272ef4b4436729ff7e8be29dcef743ba99a'
if (!$IsWindows -or $env:GITHUB_ACTIONS -cne 'true' -or
    $env:MR_HOST_TYPE -cne 'github-hosted' -or $env:RUNNER_OS -cne 'Windows' -or
    $env:GITHUB_REPOSITORY -cne 'MrRazull/memreduct' -or
    $env:GITHUB_REF -cne 'refs/heads/codex/rust-windows-preview' -or
    $env:GITHUB_EVENT_NAME -cne 'push' -or $env:GITHUB_RUN_ATTEMPT -cne '1' -or
    $env:MR_PUSH_BASE -cne $base -or $env:RUNNER_ARCH -cnotin 'X64','ARM64' -or
    $env:RUNNER_ARCH -ine $env:MR_ARCH -or
    $env:RUNNER_ARCH -ine [Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString() -or
    $env:RUNNER_ARCH -ine [Runtime.InteropServices.RuntimeInformation]::ProcessArchitecture.ToString()) {
    throw 'Refusing cleanup outside the approved hosted push'
}
$push = Get-Content -Raw -LiteralPath $env:GITHUB_EVENT_PATH | ConvertFrom-Json
$head = git rev-parse HEAD
$parents = @((git cat-file -p HEAD) -cmatch '^parent [0-9a-f]{40}$')
if ($LASTEXITCODE -or $head -cne $env:GITHUB_SHA -or $push.after -cne $head -or
    $push.before -cne $base -or $push.ref -cne $env:GITHUB_REF -or $push.forced -or
    $parents.Count -ne 1 -or $parents[0] -cne "parent $base") { throw 'Refusing unexpected commit' }
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
try {
    if ($identity.IsSystem -or !([Security.Principal.WindowsPrincipal]::new($identity)).IsInRole(
        [Security.Principal.WindowsBuiltInRole]::Administrator)) { throw 'Requires an already elevated user' }
} finally { $identity.Dispose() }

. (Join-Path $PSScriptRoot 'rust-preview-artifacts.ps1')
. (Join-Path $PSScriptRoot 'gui-desktop-probes.ps1')
$arch = $env:RUNNER_ARCH.ToLowerInvariant()
$work = Join-Path $env:RUNNER_TEMP 'memreduct-hosted-once'
$evidence = Join-Path $work 'evidence'
$receipt = Get-Content -Raw -LiteralPath (Join-Path $evidence 'cleanup.json') | ConvertFrom-Json
$peFile = Join-Path $evidence 'pe-report.json'
if ($receipt.passed -isnot [bool] -or !$receipt.passed -or $receipt.commit -cne $head -or
    $receipt.arch -cne $arch -or (Get-MrSha256 $peFile) -cne $env:MR_PE_SHA) {
    throw 'Missing verified cleanup or PE report for this commit and architecture'
}
$guiImage = (Get-Content -Raw -LiteralPath $peFile | ConvertFrom-Json).images[1]
if ($guiImage.component -cne 'gui' -or $guiImage.sha256 -cne $receipt.gui) { throw 'Unexpected GUI hash' }
$dir = Join-Path $work 'desktop-log-check'
$null = New-Item -ItemType Directory -Path $dir
$exe = Join-Path $dir 'memreduct-rs-gui.exe'
$ini = Join-Path $dir 'memreduct-rs-preview.ini'
$journal = Join-Path $dir 'memreduct-rs-preview.diagnostics.v2.jsonl'
$v1 = Join-Path $dir 'memreduct-rs-preview.diagnostics.jsonl'
Copy-Item -LiteralPath (Join-Path $work 'memreduct-rs-gui.exe') -Destination $exe
if ((Get-MrSha256 $exe) -cne $receipt.gui -or (Get-MrPeHeader $exe).architecture -cne $arch) {
    throw 'Unexpected desktop image'
}
# Only the disposable profile enables diagnostics. No hotkey, automatic trigger, installer or elevation.
[IO.File]::WriteAllText((Join-Path $dir 'portable.dat'), 'MemReduct.RustPreview.Profile.v1', [Text.Encoding]::ASCII)
[IO.File]::WriteAllLines($ini, @(
    '[memreduct]', 'IsStartMinimized=0', 'AutoreductEnable=0', 'AutoreductIntervalEnable=0',
    'HotkeyCleanEnable=0', 'IsShowReductConfirmation=0', 'ReductMask2=0x01',
    'BalloonCleanResults=0', 'IsNotificationsSound=0', 'LogCleanResults=0', 'DiagnosticLogging=1'
), [Text.Encoding]::ASCII)

$result = [ordered]@{
    schema='memreduct-desktop-diagnostics/2'; arch=$arch; commit=$head
    run=$env:GITHUB_RUN_ID; runAttempt=$env:GITHUB_RUN_ATTEMPT; sha256=$receipt.gui
    osVersion=[Environment]::OSVersion.Version.ToString(); profileBefore=Get-MrSha256 $ini
    stage='preflight'; startedUtc=[DateTime]::UtcNow.ToString('o'); commands=0; passed=$false
}
$child = $null
$window = [IntPtr]::Zero
try {
    $mutex = $null
    try {
        if ([Threading.Mutex]::TryOpenExisting('Local\MemReduct.RsGui.Preview.Instance.v1',[ref]$mutex) -or
            [MemReductDesktopTest]::FindWindow(0,[IntPtr]::Zero) -ne [IntPtr]::Zero) {
            throw 'The preview instance slot is already occupied'
        }
    } finally { if ($null -ne $mutex) { $mutex.Dispose() } }
    $result.stage = 'launch'
    $start = [Diagnostics.ProcessStartInfo]::new($exe)
    $start.UseShellExecute = $false
    $start.WorkingDirectory = $dir
    $start.Environment['APPDATA'] = Join-Path $dir 'roaming'
    $start.Environment['LOCALAPPDATA'] = Join-Path $dir 'local'
    $start.ArgumentList.Add('--portable')
    $child = [Diagnostics.Process]::Start($start)
    $timer = [Diagnostics.Stopwatch]::StartNew()
    do {
        if ($child.HasExited -or $timer.ElapsedMilliseconds -gt 30000) { throw 'Missing preview window' }
        Start-Sleep -Milliseconds 50
        $window = [MemReductDesktopTest]::FindWindow($child.Id, [IntPtr]::Zero)
    } until ($window -ne [IntPtr]::Zero -and [MemReductDesktopTest]::IsWindowVisible($window))
    if (!$child.WaitForInputIdle(15000)) { throw 'Preview did not enter its message loop' }
    $result.windowReadyMs = $timer.ElapsedMilliseconds
    $result.elevated = [MemReductDesktopTest]::IsElevated($child.SafeHandle)
    $clean = [MemReductDesktopTest]::GetDlgItem($window,165)
    if (!$result.elevated -or !$clean -or ![MemReductDesktopTest]::IsWindowVisible($clean) -or
        (Get-MrSha256 $ini) -cne $result.profileBefore -or (Get-MrSha256 $exe) -cne $receipt.gui -or
        (Test-Path -LiteralPath $journal) -or (Test-Path -LiteralPath $v1)) { throw 'Refusing unexpected desktop state' }
    $result.stage = 'manual'
    $result.commandUtc = [DateTime]::UtcNow.ToString('o')
    $timer.Restart()
    # Send the real button command once. Never retry a timeout.
    $result.commands = 1
    $null = [MemReductDesktopTest]::Send($window,0x111,165,$child.Id,$clean)
    $result.commandReplyUs = [long]($timer.Elapsed.TotalMicroseconds)
    do {
        if ($child.HasExited -or $timer.ElapsedMilliseconds -gt 90000) { throw 'No completed diagnostic record' }
        Start-Sleep -Milliseconds 40
    } until ((Test-Path -LiteralPath $journal -PathType Leaf) -and (Get-Item -LiteralPath $journal).Length -gt 0)
    $result.recordObservedMs = $timer.ElapsedMilliseconds
    $result.stage = 'exit'
    [MemReductDesktopTest]::Post($window,0x111,171,$child.Id)
    if (!$child.WaitForExit(15000) -or $child.ExitCode -ne 0) { throw 'Desktop exit failed' }
    $result.exitCode = $child.ExitCode
    $result.stage = 'validate'
    $lines = [IO.File]::ReadAllLines($journal,[Text.UTF8Encoding]::new($false,$true))
    if ($lines.Count -ne 1 -or $lines[0].Length -gt 16384 -or $lines[0].Contains('\')) {
        throw 'Expected exactly one path-free JSON event'
    }
    $event = ConvertFrom-Json -InputObject $lines[0] -NoEnumerate
    if ($event -isnot [pscustomobject] -or $event.schema -isnot [long] -or $event.schema -ne 2 -or
        $event.event -cnotin 'cleanup_completion','cleanup_start_failure') {
        throw 'Expected one desktop cleanup event'
    }
    # Keep the original record when a later acceptance condition fails.
    $result.journalSha256 = Get-MrSha256 $journal
    Copy-Item -LiteralPath $journal -Destination (Join-Path $evidence 'desktop-diagnostics.jsonl')
    $result.stage = 'outcome'
    if ($event.event -cne 'cleanup_completion') { throw 'Desktop cleanup failed to start' }
    $report = $event.report
    if ($event.version -cne $guiImage.version -or $event.source -cne 'manual' -or $event.attempt -cne 'success' -or
        $null -ne $event.not_started -or $event.history_saved -isnot [bool] -or !$event.history_saved -or
        $event.triggers.interval -or $event.triggers.threshold -or $event.duration_ms -isnot [long] -or
        $event.duration_ms -lt 0 -or $event.duration_ms -ne ($event.finished_ms - $event.started_ms) -or
        !$report.completed -or $report.requested_mask -ne 0 -or $report.effective_mask -ne 1 -or $report.region_count -ne 1 -or
        $report.succeeded_count -ne 1 -or $report.failed_count -ne 0 -or $report.skipped_count -ne 0 -or
        $report.regions -isnot [array] -or $report.regions.Count -ne 1 -or
        $report.regions[0].key -cne 'workingSet' -or !$report.regions[0].attempted -or !$report.regions[0].succeeded -or
        $report.regions[0].status -cne '0x00000000' -or $report.regions[0].duration_ms -isnot [long] -or
        $report.regions[0].duration_ms -lt 0 -or $report.first_error -cne '0x00000000' -or
        $report.elevation_required -or $null -ne $report.volume_flush -or (Test-Path -LiteralPath $v1) -or
        (Test-Path -LiteralPath (Join-Path $dir 'memreduct-rs-preview.cleanup.log'))) {
        throw 'Unexpected live diagnostic event or legacy log'
    }
    $result.stage = 'privileges'
    if ($report.privileges_status -cne '0x00000000' -or $report.privileges_restore_status -cne '0x00000000') {
        throw 'Privilege acquisition or restoration not confirmed'
    }
    $result.stage = 'memory'
    & "$PSScriptRoot/test-rust-ci-memory.ps1" -Report $report
    $result.signedUsedDecreaseBytes = $report.bytes_before - $report.bytes_after
    $result.signedAvailableChangeBytes = $report.available_delta
    $result.stage = 'history'
    $result.profileAfter = Get-MrSha256 $ini
    if ($result.profileBefore -ceq $result.profileAfter -or (Get-MrSha256 $exe) -cne $result.sha256) {
        throw 'Missing history update or unexpected image change'
    }
    $result.stage = 'complete'
    $result.passed = $true
    Write-Host "PASS $arch native desktop, one manual working-set operation and one diagnostic event"
} catch {
    $result.failure = [ordered]@{ type=$_.Exception.GetType().Name; line=$_.InvocationInfo.ScriptLineNumber }
    throw
} finally {
    if ($null -ne $child) {
        if (!$child.HasExited) { $child.Kill($true); $null = $child.WaitForExit(10000) }
        $child.Dispose()
    }
    $result.finishedUtc = [DateTime]::UtcNow.ToString('o')
    $result | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath (Join-Path $evidence 'desktop-diagnostics.json') -Encoding utf8NoBOM
}
