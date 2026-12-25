#Requires -Version 7.0
<#
.SYNOPSIS
    Builds the G2.0 GUI host and runs its explicit, self-exiting --smoke
    (manual) or --smoke-auto (simulated automatic path) smoke.

.DESCRIPTION
    Step 1 (unless -SkipBuild): calls scripts/build-rust.ps1 -Component gui,
    which builds only memreduct-rs-gui.exe with --locked --features gui
    (CLI target memreduct-rs is not rebuilt or touched).

    Step 2: starts <OutputDirectory>\memreduct-rs-gui.exe with
    `--smoke --smoke-ms <DurationMs> --log <log>` in the foreground and
    waits for it. With -Auto the switch is replaced by `--smoke-auto`
    (which implies --smoke; requires -DurationMs >= 2000). Smoke modes
    create a hidden top-level window, register the tray icon/menu, arm the
    adaptive timer, run ONE FakeBackend worker and exit by themselves after
    NIM_DELETE + KillTimer. It never runs a real cleanup, never asks for
    UAC and never touches the C memreduct.exe or a running Mem Reduct GUI.
    It opens no settings window unless -Settings is passed; even then that
    window is a read-only five-tab scaffold with no editable controls,
    Apply or INI writes.

    Manual --smoke: TimerMode::TrayAutoOff; the job is started through the
    tray-command path (WM_COMMAND 165), exactly like a menu click. Checked
    markers produce gui-smoke-info.json and logs\gui-smoke-test.log.

    -Auto (--smoke-auto): TimerMode::TrayAutoOn with threshold_enabled=true
    and threshold_percent=0. The elevated gate is a SMOKE SIMULATION
    (logged explicitly, never a token/UAC check). The only job is selected
    by Coordinator::evaluate_auto from the Refresh(Start) heavy cycle and
    runs on the same FakeBackend. The 1800 ms fake worker lets the 1 s
    periodic tick land while the job is active, so evaluate_auto returns
    Deferred and sets one auto_reeval; WM_APP_JOB_DONE -> complete then
    performs that one re-evaluation and the 30 s min-pause yields Throttled
    (no immediate second start). Checked markers include auto_ok=true and
    the auto_evaluations/auto_starts/auto_accepts counters; evidence goes
    to gui-auto-smoke-info.json and logs\gui-auto-smoke-test.log, with the
    smoke log in logs\smoke-auto.log.

    Step 3: checks the exit code, the smoke log markers and that the PID is
    gone; writes the mode's JSON and test log. In both modes the initial
    heavy refresh must report pagefile=available(...) and cache=available(...)
    and the tray presenter state logged right after that heavy observe must
    carry pagefile/system_cache metrics (also stored as heavy* fields in the
    info JSON).

    -ProfilePath PATH (optional) passes `--smoke-profile PATH` to the host.
    The host reads only that explicitly supplied INI through g2_config,
    read-only; it never searches for or writes the real user profile. A
    missing file gives G2Settings defaults + read_error=Some(NotFound)
    evidence. --smoke keeps its deterministic manual policy; with -Auto the
    profile's auto_policy is authoritative (threshold=0 simulation is used
    only when no profile is passed). If that profile has both auto triggers
    disabled, --smoke-auto is expected to stay Idle and this script will
    report missing auto_ok markers / non-zero exit: that is expected, not a
    harness crash. Evidence still goes to the normal mode log/JSON files.

    -WriteProfile (smoke-only, requires -ProfilePath to an existing temp copy
    under %TEMP%) adds `--smoke-write-profile` to the host invocation. The
    host reads `StatisticLastReduct` read-only at startup and seeds the
    coordinator; on the accepted full-success FakeBackend report it writes
    `StatisticLastReduct=unix_now` into that same explicit profile once. The
    script snapshots the profile hash/value before the run, verifies exactly
    one successful write and that `StatisticLastReduct` changed after, and
    stores before/after in the info JSON. Without -WriteProfile the script
    verifies that a supplied profile is byte-for-byte unchanged and that
    stats_writes=0. It refuses -WriteProfile for any path outside the OS temp
    directory, so the real user profile can never be the target here.

    -Settings opens the read-only settings scaffold from WM_COMMAND 152 and
    drives WM_NOTIFY/TCN_SELCHANGE plus WM_CLOSE. -Layout resizes the real main
    window (WM_SIZE) and injects an in-process WM_DPICHANGED with 144 DPI
    (WM_APP driver, no cross-process pointers). Combined -Settings -Layout also
    resizes the settings window and checks its 144-DPI layout/font.

    Exit code: 0 when the build and smoke checks pass; the build/smoke
    failure code otherwise.
#>
[CmdletBinding()]
param(
    [string]$OutputDirectory,
    [ValidateSet('x64', 'arm64')][string]$Architecture = 'x64',

    [string]$ToolchainRoot = (Join-Path $env:LOCALAPPDATA 'MemReductToolchain'),

    [ValidateRange(1000, 3000)]
    [int]$DurationMs = 2500,

    [switch]$SkipBuild,

    [switch]$Auto,

    [string]$ProfilePath,

    [switch]$WriteProfile,

    [ValidateSet('none', 'local', 'local-busy')]
    [string]$SmokeLock = 'none',

    [switch]$Window,

    [switch]$ListView,

    [switch]$Settings,

    [switch]$Layout,

    [switch]$ExitingClose,

    [switch]$TrayShow,

    [switch]$CloseToTray,

    [switch]$DropJobDone,

    [switch]$UseInheritedToolchain,

    [switch]$Offline
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if (Test-Path variable:PSNativeCommandUseErrorActionPreference) {
    $PSNativeCommandUseErrorActionPreference = $false
}

$repoRoot = Split-Path -Parent $PSScriptRoot
. (Join-Path $PSScriptRoot 'memreduct-paths.ps1')
$buildScript = Join-Path $PSScriptRoot 'build-rust.ps1'
if ($Auto -and $DurationMs -lt 2000) {
    throw "-Auto (--smoke-auto) requires -DurationMs >= 2000 (got $DurationMs): the busy-cycle Deferred must fit into the run."
}
if ($Auto -and $SmokeLock -eq 'local-busy') {
    throw "-SmokeLock local-busy is supported only for the manual --smoke path."
}
$profileArg = ''
if (-not [string]::IsNullOrEmpty($ProfilePath)) {
    $profileCandidate = if ([System.IO.Path]::IsPathRooted($ProfilePath)) {
        $ProfilePath
    }
    else {
        Join-Path (Get-Location).ProviderPath $ProfilePath
    }
    $profileArg = [System.IO.Path]::GetFullPath($profileCandidate)
}
if ($WriteProfile) {
    if ([string]::IsNullOrEmpty($profileArg)) {
        throw "-WriteProfile requires -ProfilePath PATH (an existing temp copy; never the real profile)."
    }
    $tempRoot = Get-MrCanonicalPath ([IO.Path]::GetTempPath())
    $profileArg = Get-MrCanonicalPath $profileArg
    if (-not (Test-MrChildPath -Path $profileArg -Root $tempRoot)) {
        throw "-WriteProfile is smoke-only and may write only a temp profile copy under $tempRoot (got $profileArg); refusing to touch any non-temp profile."
    }
    if (-not (Test-Path -LiteralPath $profileArg -PathType Leaf)) {
        throw "-WriteProfile requires an existing temp profile copy (got missing path $profileArg)."
    }
}
if ([string]::IsNullOrEmpty($OutputDirectory)) {
    $leaf = if ($Architecture -eq 'arm64') { 'memreduct-rs-gui-arm64' } else { 'memreduct-rs-gui' }
    $OutputDirectory = Join-Path $env:TEMP $leaf
}
if (-not [System.IO.Path]::IsPathRooted($OutputDirectory)) {
    $OutputDirectory = Join-Path (Get-Location).ProviderPath $OutputDirectory
}
$outputFull = [System.IO.Path]::GetFullPath($OutputDirectory)
$repoRootFull = [System.IO.Path]::GetFullPath($repoRoot)
$repoPrefix = if ($repoRootFull.EndsWith('\')) { $repoRootFull } else { $repoRootFull + '\' }
if ($outputFull.Equals($repoRootFull, [System.StringComparison]::OrdinalIgnoreCase) -or
    $outputFull.StartsWith($repoPrefix, [System.StringComparison]::OrdinalIgnoreCase)) {
    throw "OutputDirectory must be outside the repository (got $outputFull)."
}
New-Item -ItemType Directory -Path $outputFull -Force | Out-Null
$outputFull = (Resolve-Path -LiteralPath $outputFull).Path
$logDirectory = Join-Path $outputFull ('logs\smoke-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $logDirectory -Force | Out-Null

$testLog = Join-Path $logDirectory $(if ($Auto) { 'gui-auto-smoke-test.log' } else { 'gui-smoke-test.log' })
$smokeLog = Join-Path $logDirectory $(if ($Auto) { 'smoke-auto.log' } else { 'smoke-gui.log' })
$infoPath = Join-Path $logDirectory $(if ($Auto) { 'gui-auto-smoke-info.json' } else { 'gui-smoke-info.json' })
$exe = Join-Path $outputFull 'memreduct-rs-gui.exe'

function Write-TestLog {
    param([string]$Message)
    $line = "[{0}] {1}" -f ([DateTime]::Now.ToString('HH:mm:ss.fff')), $Message
    Add-Content -LiteralPath $testLog -Value $line -Encoding utf8
    Write-Host $line
}

function Get-ProfileStatistic {
    param([string]$Path)
    $text = Get-Content -LiteralPath $Path -Raw -ErrorAction Stop
    if ($text -match '(?im)^\s*StatisticLastReduct\s*=\s*(.*?)\s*$') {
        return $Matches[1].Trim()
    }
    return $null
}

Set-Content -LiteralPath $testLog -Value @(
    '# Mem Reduct Rust GUI smoke test',
    "# started: $([DateTime]::Now.ToString('o'))",
    "# repository: $repoRoot",
    "# outputDirectory: $outputFull",
    "# profilePath: $(if ($profileArg) { $profileArg } else { '<none: defaults, no profile read>' })",
    ''
) -Encoding utf8

$buildExit = $null
if (-not $SkipBuild) {
    Write-TestLog "building GUI: build-rust.ps1 -Component gui"
    $buildParams = @{
        Component        = 'gui'
        Architecture     = $Architecture
        OutputDirectory  = $outputFull
        ToolchainRoot    = $ToolchainRoot
        UseInheritedToolchain = [bool]$UseInheritedToolchain
        Offline          = [bool]$Offline
    }
    & $buildScript @buildParams
    $buildExit = $LASTEXITCODE
    if ($buildExit -ne 0) {
        Write-TestLog "BUILD FAILED with exit code $buildExit"
        exit $buildExit
    }
    Write-TestLog "build finished (exit 0)"
}
else {
    Write-TestLog 'build skipped (-SkipBuild)'
}

if (-not (Test-Path -LiteralPath $exe -PathType Leaf)) {
    Write-TestLog "ERROR: GUI binary is missing: $exe"
    exit 1
}

$item = Get-Item -LiteralPath $exe
$sha = (Get-FileHash -LiteralPath $exe -Algorithm SHA256).Hash.ToLowerInvariant()
Write-TestLog ("binary: {0} ({1} bytes) sha256={2}" -f $item.FullName, $item.Length, $sha)
if (Test-Path -LiteralPath $smokeLog -PathType Leaf) {
    Remove-Item -LiteralPath $smokeLog -Force
}

# Snapshot the explicitly supplied profile BEFORE the host starts. Every
# profile run is checked after the run: with -WriteProfile it must change
# (StatisticLastReduct -> new seconds, exactly one successful write);
# without it the file must be byte-for-byte unchanged (read-only).
$profileBeforeExists = $false
$profileBeforeHash = $null
$profileBeforeStatistic = $null
if ($profileArg) {
    $profileBeforeExists = Test-Path -LiteralPath $profileArg -PathType Leaf
    if ($profileBeforeExists) {
        $profileBeforeHash = (Get-FileHash -LiteralPath $profileArg -Algorithm SHA256).Hash.ToLowerInvariant()
        $profileBeforeStatistic = Get-ProfileStatistic -Path $profileArg
    }
}

# Foreground Start-Process; smoke mode is required. A failed run is bounded by
# a 15 s watchdog in the test. The host can use its bounded grace period
# to finish the worker or observe the required periodic snapshot.
$expectSecondHeavy = ($Window -or $ListView -or $Settings -or $Layout -or $TrayShow) -and
    -not $CloseToTray -and $DurationMs -ge 2400
$periodicProbe = if ($expectSecondHeavy) { 'window-heavy' }
    elseif (-not ($Auto -or $ExitingClose) -and $DurationMs -ge 2400) { 'tray-light' }
    else { $null }
$smokeSwitch = if ($Auto) { '--smoke-auto' } else { '--smoke' }
$arguments = @($smokeSwitch, '--smoke-ms', [string]$DurationMs, '--log', ('"' + $smokeLog + '"'))
if ($profileArg) {
    $arguments += @('--smoke-profile', ('"' + $profileArg + '"'))
}
if ($WriteProfile) {
    $arguments += '--smoke-write-profile'
}
$stopwatch = [System.Diagnostics.Stopwatch]::StartNew()
# Smoke-only test hook read by the host: local exercises g2_lock in the
# worker on Local\MemReduct.RsDev.Smoke.<pid>.* names; local-busy
# pre-acquires those Local objects on the UI thread so the worker must
# report NotStarted(LockBusy). No Global\ object and no UAC is involved.
$previousSmokeLock = [Environment]::GetEnvironmentVariable('MEMREDUCT_RS_SMOKE_LOCK', 'Process')
$previousSmokeWindow = [Environment]::GetEnvironmentVariable('MEMREDUCT_RS_SMOKE_WINDOW', 'Process')
$previousSmokeListView = [Environment]::GetEnvironmentVariable('MEMREDUCT_RS_SMOKE_LISTVIEW', 'Process')
$previousSmokeSettings = [Environment]::GetEnvironmentVariable('MEMREDUCT_RS_SMOKE_SETTINGS', 'Process')
$previousSmokeLayout = [Environment]::GetEnvironmentVariable('MEMREDUCT_RS_SMOKE_LAYOUT', 'Process')
$previousSmokeExitingClose = [Environment]::GetEnvironmentVariable('MEMREDUCT_RS_SMOKE_EXITING_CLOSE', 'Process')
$previousSmokeTrayShow = [Environment]::GetEnvironmentVariable('MEMREDUCT_RS_SMOKE_TRAY_SHOW', 'Process')
$previousSmokeCloseToTray = [Environment]::GetEnvironmentVariable('MEMREDUCT_RS_SMOKE_CLOSE_TO_TRAY', 'Process')
$previousSmokeDropJobDone = [Environment]::GetEnvironmentVariable('MEMREDUCT_RS_SMOKE_DROP_JOB_DONE', 'Process')
if ($SmokeLock -eq 'none') {
    Remove-Item Env:MEMREDUCT_RS_SMOKE_LOCK -ErrorAction SilentlyContinue
}
else {
    $env:MEMREDUCT_RS_SMOKE_LOCK = $SmokeLock
}
if ($Window -or $CloseToTray) {
    $env:MEMREDUCT_RS_SMOKE_WINDOW = '1'
}
else {
    Remove-Item Env:MEMREDUCT_RS_SMOKE_WINDOW -ErrorAction SilentlyContinue
}
if ($ListView) {
    $env:MEMREDUCT_RS_SMOKE_LISTVIEW = '1'
}
else {
    Remove-Item Env:MEMREDUCT_RS_SMOKE_LISTVIEW -ErrorAction SilentlyContinue
}
if ($Settings) {
    $env:MEMREDUCT_RS_SMOKE_SETTINGS = '1'
}
else {
    Remove-Item Env:MEMREDUCT_RS_SMOKE_SETTINGS -ErrorAction SilentlyContinue
}
if ($Layout) {
    $env:MEMREDUCT_RS_SMOKE_LAYOUT = '1'
}
else {
    Remove-Item Env:MEMREDUCT_RS_SMOKE_LAYOUT -ErrorAction SilentlyContinue
}
if ($ExitingClose) {
    $env:MEMREDUCT_RS_SMOKE_EXITING_CLOSE = '1'
}
else {
    Remove-Item Env:MEMREDUCT_RS_SMOKE_EXITING_CLOSE -ErrorAction SilentlyContinue
}
if ($TrayShow) {
    $env:MEMREDUCT_RS_SMOKE_TRAY_SHOW = '1'
}
else {
    Remove-Item Env:MEMREDUCT_RS_SMOKE_TRAY_SHOW -ErrorAction SilentlyContinue
}
if ($CloseToTray) {
    $env:MEMREDUCT_RS_SMOKE_CLOSE_TO_TRAY = '1'
}
else {
    Remove-Item Env:MEMREDUCT_RS_SMOKE_CLOSE_TO_TRAY -ErrorAction SilentlyContinue
}
if ($DropJobDone) {
    # Fault injection: the worker publishes its outcome but suppresses the
    # WM_APP_JOB_DONE post. The UI timer must recover it via the outcome slot.
    $env:MEMREDUCT_RS_SMOKE_DROP_JOB_DONE = '1'
}
else {
    Remove-Item Env:MEMREDUCT_RS_SMOKE_DROP_JOB_DONE -ErrorAction SilentlyContinue
}
$periodicVariable = 'MEMREDUCT_RS_SMOKE_EXPECT_PERIODIC'
$previousPeriodic = [Environment]::GetEnvironmentVariable($periodicVariable, 'Process')
try {
    [Environment]::SetEnvironmentVariable($periodicVariable, $periodicProbe, 'Process')
    $process = Start-Process -FilePath $exe -ArgumentList $arguments -PassThru -NoNewWindow
}
finally {
    [Environment]::SetEnvironmentVariable($periodicVariable, $previousPeriodic, 'Process')
}
if ($null -ne $previousSmokeLock) {
    $env:MEMREDUCT_RS_SMOKE_LOCK = $previousSmokeLock
}
else {
    Remove-Item Env:MEMREDUCT_RS_SMOKE_LOCK -ErrorAction SilentlyContinue
}
if ($null -ne $previousSmokeWindow) {
    $env:MEMREDUCT_RS_SMOKE_WINDOW = $previousSmokeWindow
}
else {
    Remove-Item Env:MEMREDUCT_RS_SMOKE_WINDOW -ErrorAction SilentlyContinue
}
if ($null -ne $previousSmokeListView) {
    $env:MEMREDUCT_RS_SMOKE_LISTVIEW = $previousSmokeListView
}
else {
    Remove-Item Env:MEMREDUCT_RS_SMOKE_LISTVIEW -ErrorAction SilentlyContinue
}
if ($null -ne $previousSmokeSettings) {
    $env:MEMREDUCT_RS_SMOKE_SETTINGS = $previousSmokeSettings
}
else {
    Remove-Item Env:MEMREDUCT_RS_SMOKE_SETTINGS -ErrorAction SilentlyContinue
}
if ($null -ne $previousSmokeLayout) {
    $env:MEMREDUCT_RS_SMOKE_LAYOUT = $previousSmokeLayout
}
else {
    Remove-Item Env:MEMREDUCT_RS_SMOKE_LAYOUT -ErrorAction SilentlyContinue
}
if ($null -ne $previousSmokeExitingClose) {
    $env:MEMREDUCT_RS_SMOKE_EXITING_CLOSE = $previousSmokeExitingClose
}
else {
    Remove-Item Env:MEMREDUCT_RS_SMOKE_EXITING_CLOSE -ErrorAction SilentlyContinue
}
if ($null -ne $previousSmokeTrayShow) {
    $env:MEMREDUCT_RS_SMOKE_TRAY_SHOW = $previousSmokeTrayShow
}
else {
    Remove-Item Env:MEMREDUCT_RS_SMOKE_TRAY_SHOW -ErrorAction SilentlyContinue
}
if ($null -ne $previousSmokeCloseToTray) {
    $env:MEMREDUCT_RS_SMOKE_CLOSE_TO_TRAY = $previousSmokeCloseToTray
}
else {
    Remove-Item Env:MEMREDUCT_RS_SMOKE_CLOSE_TO_TRAY -ErrorAction SilentlyContinue
}
if ($null -ne $previousSmokeDropJobDone) {
    $env:MEMREDUCT_RS_SMOKE_DROP_JOB_DONE = $previousSmokeDropJobDone
}
else {
    Remove-Item Env:MEMREDUCT_RS_SMOKE_DROP_JOB_DONE -ErrorAction SilentlyContinue
}
$pidValue = $process.Id
Write-TestLog "started PID=$pidValue args=$($arguments -join ' ') mode=$(if ($Auto) { 'smoke-auto' } else { 'smoke' }) profile=$(if ($profileArg) { $profileArg } else { '<none>' }) writeProfile=$([bool]$WriteProfile) dropJobDone=$([bool]$DropJobDone)"
$exited = $process.WaitForExit(15000)
$stopwatch.Stop()
if (-not $exited) {
    Write-TestLog "ERROR: smoke did not exit in 15 s (PID=$pidValue); killing it"
    try { $process.Kill() } catch { }
    [void]$process.WaitForExit(5000)
    $process.Dispose()
    exit 1
}
$process.Refresh()
$exitCode = $process.ExitCode
$elapsedMs = [long][math]::Round($stopwatch.Elapsed.TotalMilliseconds)
Write-TestLog "smoke exited: PID=$pidValue exit=$exitCode elapsedMs=$elapsedMs"

$logText = if (Test-Path -LiteralPath $smokeLog -PathType Leaf) {
    Get-Content -LiteralPath $smokeLog -Raw
}
else {
    ''
}
if ($Auto) {
    $markers = @(
        'SMOKE_RESULT auto_ok=true ok=true exit=0',
        'mode: --smoke-auto',
        'startup: SMOKE-AUTO SIMULATION: elevated gate = true (simulated only; no token/UAC',
        'auto: eval#1',
        'Started job id=1 source=Auto',
        'Deferred active_id=1 (auto_reeval pending',
        'auto: post-completion reeval at ',
        'no immediate second job',
        'auto_starts=1 auto_accepts=1 auto_successes=1',
        'auto_reevals=1 auto_reeval_throttled=1 auto_reeval_started=0',
        'tray.flush -> Applied(Add)',
        'tray: NIM_ADD ok',
        $(if ($DropJobDone) {
            'worker: timer poll found completed job id=1 generation=1 (WM_APP_JOB_DONE not required)'
        }
        else {
            'WM_APP_JOB_DONE: wParam generation=1 lParam id=1'
        }),
        'clean result accepted: job id=1 generation=1 attempt=Some(Success)',
        'snapshot=heavy',
        'pagefile=available',
        'cache=available',
        'tray: tooltip=',
        'tray: NIM_DELETE ok',
        'KillTimer(1) ok',
        'run_message_loop=Ok(0)'
    )
}
else {
    $markers = @(
        'SMOKE_RESULT ok=true exit=0',
        'tray.flush -> Applied(Add)',
        'tray: NIM_ADD ok',
        $(if ($DropJobDone) {
            'worker: timer poll found completed job id=1 generation=1 (WM_APP_JOB_DONE not required)'
        }
        else {
            'WM_APP_JOB_DONE: wParam generation=1 lParam id=1'
        }),
        $(if ($SmokeLock -eq 'local-busy') {
            'clean result accepted: job id=1 generation=1; not started: LockBusy; attempt=None'
        }
        else {
            'clean result accepted: job id=1 generation=1 attempt=Some(Success)'
        }),
        'snapshot=heavy',
        'pagefile=available',
        'cache=available',
        'tray: tooltip=',
        'tray: NIM_DELETE ok',
        'KillTimer(1) ok',
        'run_message_loop=Ok(0)'
    )
}
if ($Auto -or $DurationMs -ge 2400) {
    $markers += 'cycle: periodic#1 snapshot=light'
}
if ($profileArg) {
    $markers += @(
        'profile: --smoke-profile',
        'profile: G2Settings load result:'
    )
    if ($Auto) {
        $markers += @(
            'profile: G2Settings loaded:',
            'policy: source=profile',
            'policy_matches_source=ok'
        )
    }
    $markers += @(
        'statistic: read path=',
        'statistic: coordinator seeded via with_last_success_from_unix_secs'
    )
    if ($WriteProfile) {
        $markers += @(
            'status=FromProfile',
            'statistic: write opt-in ENABLED',
            'statistic: write requested:',
            'statistic: write outcome=Ok(',
            'stats_writes=1 stats_write_changes=1 stats_write_failures=0'
        )
    }
    else {
        $markers += @(
            'statistic: write opt-in disabled',
            'stats_writes=0 stats_write_changes=0 stats_write_failures=0'
        )
    }
}
if ($Window -or $CloseToTray) {
    $markers += @(
        'window: preview shell and STATIC status label created',
        'window: preview shell shown (visible=true)'
    )
}
if ($ListView) {
    $markers += @(
        'window: comctl32 v6 initialized (ListView + Tab classes)',
        'listview created: rows=9 cols=2 items=9',
        'window: listview updated: changed=18 cells, rows=9 cols=2 full_refill=true',
        'listview readback: item_count=9 cols=2 all_nonempty=true',
        'window: preview shell shown (visible=true)'
    )
}
if ($Settings) {
    $markers += @(
        'window: preview shell shown (visible=true)',
        'settings smoke: queued WM_COMMAND id=152 (Settings, attempt=1)',
        'settings smoke: queued WM_COMMAND id=152 (Settings, attempt=2)',
        'settings window created: tabs=5',
        'layout: settings source=initial',
        'settings page selected: 0 source=initial; previous=0 cur_sel=Some(0) tabs=5 visible=[true,false,false,false,false] ok=true',
        'settings window already exists; shown again: visible=true',
        'settings smoke: initial tabs=5 cur_sel=Some(0) active_page=0 visible_pages=[0] ok=true',
        'settings smoke: SendMessage WM_NOTIFY TCN_SELCHANGE (cur_sel=1)',
        'settings page selected: 1 source=WM_NOTIFY: TCN_SELCHANGE; previous=0 cur_sel=Some(1) tabs=5 visible=[false,true,false,false,false] ok=true',
        'settings notify: code=TCN_SELCHANGE index=1 handled=true',
        'settings smoke: SendMessage WM_NOTIFY TCN_SELCHANGE (cur_sel=4)',
        'settings page selected: 4 source=WM_NOTIFY: TCN_SELCHANGE; previous=1 cur_sel=Some(4) tabs=5 visible=[false,false,false,false,true] ok=true',
        'settings notify: code=TCN_SELCHANGE index=4 handled=true',
        'settings close smoke: handled=true settings_visible=false exiting=false',
        'settings smoke: ok=true tabs=5 initial=Some(0) selected=[0,1,4] cur_sel=Some(4) active_page=4 visible_pages=[4] instances=1 reopened_visible=true same_instance=true'
    )
}
if ($Layout) {
    $markers += @(
        'window: preview shell shown (visible=true)',
        'layout smoke: queued internal WM_APP resize + WM_DPICHANGED(144) check',
        'layout smoke: resizing real main window to ',
        'layout smoke: after_resize ok=true',
        'layout: main source=WM_DPICHANGED dpi=144',
        'layout: UI font applied settings=false dpi=144 px=18',
        'layout smoke: after_dpi144 ok=true expected_dpi=144 dpi=144'
    )
    if ($Settings) {
        $markers += @(
            'layout smoke: settings_after_resize ok=true',
            'layout: settings source=WM_DPICHANGED dpi=144',
            'layout: UI font applied settings=true dpi=144 px=18',
            'layout smoke: settings_after_dpi144 ok=true expected_dpi=144 dpi=144'
        )
    }
}
if ($expectSecondHeavy) {
    $markers += 'cycle: periodic#2 snapshot=heavy'
}
if ($SmokeLock -eq 'local') {
    $markers += @('Local smoke lock acquired (acquired)', 'Local smoke lock released (after FakeBackend run)')
}
if ($ExitingClose) {
    $markers += @(
        'exiting close smoke: queued internal WM_APP probe (exiting=true, then WM_CLOSE)',
        'exiting close smoke: set exiting=true; sending WM_CLOSE (visible_before=true)',
        'exiting close smoke: ok=true visible_before=true visible_after=true timer_killed=false quit_posted=false exiting_after_restore=false'
    )
}
if ($TrayShow) {
    $markers += @(
        'window: main window created hidden for the tray ShowWindow smoke',
        'window: posted WM_COMMAND 164 (TrayCommand::ShowWindow) to the UI queue',
        "WM_COMMAND: tray 'Показать окно' (id=164) -> visible=true"
    )
}
if ($CloseToTray) {
    $markers += @(
        'window: posted WM_CLOSE for the close-to-tray smoke; tray/timer must continue',
        'WM_CLOSE: window hidden to tray (visible=false); tray/timer continue'
    )
}
if (-not $profileArg) {
    $markers += @(
        'statistic: no --smoke-profile supplied; statistic read skipped; seed=None',
        'statistic: coordinator=Coordinator::new',
        'statistic: write opt-in disabled',
        'stats_writes=0 stats_write_changes=0 stats_write_failures=0'
    )
}

# Heavy-cycle evidence: the cycle line of the heavy snapshot must carry real
# pagefile/cache readings, and the tray tooltip/values logged immediately
# after observe must carry pagefile/system_cache metrics too (neutral struct
# field names, independent of locale labels). A successful zero-total read
# (e.g. no pagefile configured) must have no percentage or tray metric.
$logLines = @($logText -split "`r?`n")
$heavyLine = $logLines | Where-Object { $_ -match 'cycle: .* snapshot=heavy ' } | Select-Object -First 1
$heavyPagefileAvailable = [bool]($heavyLine -match ' pagefile=available\(')
$heavyCacheAvailable = [bool]($heavyLine -match ' cache=available\(')
$heavyCommitAvailable = [bool]($heavyLine -match ' commit=Some\(')
$heavyPagefilePercent = $null
if ($heavyLine -match ' pagefile=available\((\d+)%\)') { $heavyPagefilePercent = [int]$Matches[1] }
$heavyCachePercent = $null
if ($heavyLine -match ' cache=available\((\d+)%\)') { $heavyCachePercent = [int]$Matches[1] }
$heavyTooltipLine = $logLines | Where-Object { $_ -match 'tray: tooltip=' } | Select-Object -First 1
$heavyTooltipPagefileAvailable = [bool]($heavyTooltipLine -match 'pagefile: Some\(TrayMetric')
$heavyTooltipCacheAvailable = [bool]($heavyTooltipLine -match 'system_cache: Some\(TrayMetric')
$heavyTooltipPagefileMatches = if ($null -ne $heavyPagefilePercent) {
    $heavyTooltipLine -match "pagefile: Some\(TrayMetric \{ percent: $heavyPagefilePercent,"
} else {
    ($heavyLine -match ' pagefile=available\(n/a\) .* pagefile_total=Some\(0\) ') -and
        ($heavyTooltipLine -match 'pagefile: None[, }]')
}
$heavyTooltipCacheMatches = if ($null -ne $heavyCachePercent) {
    $heavyTooltipLine -match "system_cache: Some\(TrayMetric \{ percent: $heavyCachePercent,"
} else {
    ($heavyLine -match ' cache=available\(n/a\) .* cache_total=Some\(0\) ') -and
        ($heavyTooltipLine -match 'system_cache: None[, }]')
}
$heavyEvidenceOk = $heavyPagefileAvailable -and $heavyCacheAvailable -and $heavyCommitAvailable -and
    $heavyTooltipPagefileMatches -and $heavyTooltipCacheMatches
$statsWrites = $null
$statsWriteChanges = $null
$statsWriteFailures = $null
if ($logText -match 'stats_writes=(\d+) stats_write_changes=(\d+) stats_write_failures=(\d+)') {
    $statsWrites = [int]$Matches[1]
    $statsWriteChanges = [int]$Matches[2]
    $statsWriteFailures = [int]$Matches[3]
}

# Profile evidence after the run. With -WriteProfile the explicit temp copy
# must exist after, change by hash and have a different StatisticLastReduct
# value; without it every supplied profile must be byte-for-byte unchanged.
$profileAfterExists = $false
$profileAfterHash = $null
$profileAfterStatistic = $null
if ($profileArg) {
    $profileAfterExists = Test-Path -LiteralPath $profileArg -PathType Leaf
    if ($profileAfterExists) {
        $profileAfterHash = (Get-FileHash -LiteralPath $profileArg -Algorithm SHA256).Hash.ToLowerInvariant()
        $profileAfterStatistic = Get-ProfileStatistic -Path $profileArg
    }
}
$profileUnchanged = if ($profileBeforeExists -and $profileAfterExists) {
    $profileBeforeHash -eq $profileAfterHash
}
elseif (-not $profileBeforeExists -and -not $profileAfterExists) {
    $true
}
else {
    $false
}
$profileChanged = -not $profileUnchanged
$statisticChanged = $profileBeforeExists -and $profileAfterExists -and
    ($null -ne $profileBeforeStatistic) -and ($null -ne $profileAfterStatistic) -and
    ($profileBeforeStatistic -ne $profileAfterStatistic)
$profileEvidenceOk = if ($WriteProfile) {
    $profileAfterExists -and $profileChanged -and $statisticChanged
}
elseif ($profileArg) {
    $profileUnchanged
}
else {
    $true
}

$missing = @()
foreach ($marker in $markers) {
    if (-not $logText.Contains($marker)) { $missing += $marker }
}

# A clean exit must leave no process with this PID behind.
$alive = $false
try {
    $alive = $null -ne (Get-Process -Id $pidValue -ErrorAction SilentlyContinue)
}
catch {
    $alive = $false
}

$success = ($exitCode -eq 0) -and ($missing.Count -eq 0) -and (-not $alive) -and $heavyEvidenceOk -and $profileEvidenceOk
$info = [ordered]@{
    schema          = 'memreduct-rust-gui-smoke/1'
    timestampUtc    = [DateTime]::UtcNow.ToString('o')
    success         = $success
    pid             = $pidValue
    exitCode        = $exitCode
    elapsedMs       = $elapsedMs
    durationMs      = $DurationMs
    processAlive    = $alive
    binary          = $item.FullName
    binarySizeBytes = $item.Length
    binarySha256    = $sha
    smokeLog        = $smokeLog
    testLog         = $testLog
    missingMarkers  = @($missing)
    heavyLine       = $heavyLine
    heavyPagefileAvailable       = $heavyPagefileAvailable
    heavyCacheAvailable          = $heavyCacheAvailable
    heavyCommitAvailable         = $heavyCommitAvailable
    heavyPagefilePercent         = $heavyPagefilePercent
    heavyCachePercent            = $heavyCachePercent
    heavyTooltipLine             = $heavyTooltipLine
    heavyTooltipPagefileAvailable = $heavyTooltipPagefileAvailable
    heavyTooltipCacheAvailable    = $heavyTooltipCacheAvailable
    heavyTooltipPagefileMatches   = $heavyTooltipPagefileMatches
    heavyTooltipCacheMatches      = $heavyTooltipCacheMatches
    statsWrites                   = $statsWrites
    statsWriteChanges             = $statsWriteChanges
    statsWriteFailures            = $statsWriteFailures
    writeProfile                  = [bool]$WriteProfile
    profileBeforeExists           = $profileBeforeExists
    profileBeforeSha256           = $profileBeforeHash
    profileBeforeStatistic        = $profileBeforeStatistic
    profileAfterExists            = $profileAfterExists
    profileAfterSha256            = $profileAfterHash
    profileAfterStatistic         = $profileAfterStatistic
    profileUnchanged              = $profileUnchanged
    profileChanged                = $profileChanged
    statisticChanged              = $statisticChanged
    profileEvidenceOk             = $profileEvidenceOk
}
if ($Auto) {
    $info['mode'] = 'smoke-auto'
    $info['autoOk'] = $logText.Contains('SMOKE_RESULT auto_ok=true')
}
if ($profileArg) {
    $info['profilePath'] = $profileArg
}
Set-Content -LiteralPath $infoPath -Value ($info | ConvertTo-Json -Depth 6) -Encoding utf8
Write-TestLog "smoke log: $smokeLog"
Write-TestLog "metadata: $infoPath"
if ($success) {
    Write-TestLog $(if ($Auto) { 'GUI SMOKE-AUTO PASSED' } else { 'GUI SMOKE PASSED' })
    exit 0
}
Write-TestLog ("GUI SMOKE{0} FAILED: exitCode={1}; missingMarkers={2}; processAlive={3}; heavyEvidence(pagefile={4},cache={5},tooltipPagefileMatches={6},tooltipCacheMatches={7}); profileEvidence(ok={8},writeProfile={9},beforeExists={10},afterExists={11},unchanged={12},changed={13},statisticBefore={14},statisticAfter={15},statisticChanged={16})" -f $(if ($Auto) { '-AUTO' } else { '' }), $exitCode, ($missing -join ' | '), $alive, $heavyPagefileAvailable, $heavyCacheAvailable, $heavyTooltipPagefileMatches, $heavyTooltipCacheMatches, $profileEvidenceOk, [bool]$WriteProfile, $profileBeforeExists, $profileAfterExists, $profileUnchanged, $profileChanged, $profileBeforeStatistic, $profileAfterStatistic, $statisticChanged)
exit 1
