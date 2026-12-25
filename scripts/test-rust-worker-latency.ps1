#Requires -Version 7.0
<#
.SYNOPSIS
    Checks WM_NULL latency while the hidden Release GUI smoke worker is busy.
.DESCRIPTION
    Requires a standard user and a test GUI under TEMP. The only other mode
    is the original shell owner of a pinned disposable hosted push.
    Only an isolated copy
    runs, always with --smoke-auto, FakeBackend and its PID-specific Local lock.
    Each probe checks the manual-reset busy event before and after the reply.
    This covers a single simulated 1.8 s delay, not per-region or real cleanup.
    Use a new JSON path under TEMP. The raw logs stay beside the test copy.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Exe,
    [Parameter(Mandatory)][string]$ReportPath,
    [switch]$HostedOwner,
    [ValidateRange(1, 40)][int]$Runs = 3
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if (-not $IsWindows) { throw 'Windows is required.' }
. (Join-Path $PSScriptRoot 'memreduct-paths.ps1')
. (Join-Path $PSScriptRoot 'gui-desktop-probes.ps1')

$current = [Diagnostics.Process]::GetCurrentProcess()
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
try {
    $principal = [Security.Principal.WindowsPrincipal]::new($identity)
    $elevated = [MemReductDesktopTest]::IsElevated($current.SafeHandle)
    $admin = $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
    if ($identity.IsSystem -or $elevated -ne $HostedOwner.IsPresent -or $admin -ne $HostedOwner.IsPresent) {
        throw 'Run this test as a standard user without elevation.'
    }
}
finally { $current.Dispose(); $identity.Dispose() }

$temp = Get-MrCanonicalPath ([IO.Path]::GetTempPath())
$source = Get-MrCanonicalPath $Exe
$output = Get-MrCanonicalPath $ReportPath
if ($HostedOwner) {
    if ($env:GITHUB_ACTIONS -cne 'true' -or $env:MR_HOST_TYPE -cne 'github-hosted' -or
        $env:MR_STANDARD_USER_TEST -cne 'once' -or $env:GITHUB_REPOSITORY -cne 'MrRazull/memreduct' -or
        $env:GITHUB_REF -cne 'refs/heads/codex/rust-windows-preview' -or $env:GITHUB_EVENT_NAME -cne 'push' -or
        $env:GITHUB_RUN_ATTEMPT -cne '1' -or $env:RUNNER_OS -cne 'Windows' -or
        $env:RUNNER_ARCH -cnotin 'X64','ARM64' -or
        $env:RUNNER_ARCH -ine [Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString() -or
        $env:RUNNER_ARCH -ine [Runtime.InteropServices.RuntimeInformation]::ProcessArchitecture.ToString() -or
        $temp.TrimEnd('\') -ine (Get-MrCanonicalPath $env:RUNNER_TEMP).TrimEnd('\') -or
        $source -ine (Join-Path $temp 'memreduct-rs-build\gui\memreduct-rs-gui.exe') -or
        $output -ine (Join-Path $temp 'memreduct-rs-preview-package\worker-latency.json')) {
        throw 'Only the native GitHub Actions desktop can run this hosted probe.'
    }
    $pin = @(Select-String -LiteralPath "$PSScriptRoot/test-hosted-basic-user.ps1" -Pattern '^\$base = ''([a-f0-9]{40})''$')
    $push = Get-Content -Raw -LiteralPath $env:GITHUB_EVENT_PATH | ConvertFrom-Json
    $parents = @(git cat-file -p HEAD | Where-Object { $_ -cmatch '^parent [0-9a-f]{40}$' })
    if ($LASTEXITCODE -or $pin.Count -ne 1 -or $pin[0].Matches[0].Groups[1].Value -cne $env:MR_PUSH_BASE -or
        $push.before -cne $env:MR_PUSH_BASE -or $push.forced -or $push.after -cne $env:GITHUB_SHA -or
        $push.ref -cne $env:GITHUB_REF -or $parents.Count -ne 1 -or $parents[0] -cne "parent $($push.before)" -or
        (git rev-parse HEAD) -cne $env:GITHUB_SHA) { throw 'Unexpected hosted revision.' }
}
if (-not (Test-MrChildPath $source $temp) -or [IO.Path]::GetFileName($source) -ine 'memreduct-rs-gui.exe' -or
    -not [IO.File]::Exists($source)) { throw 'Specify a Release test copy of memreduct-rs-gui.exe under TEMP.' }
$version = [Diagnostics.FileVersionInfo]::GetVersionInfo($source)
if ($version.OriginalFilename -ine 'memreduct-rs-gui.exe' -or $version.ProductName -cne 'Mem Reduct') {
    throw 'The test executable does not have the Rust GUI version resource.'
}
if (-not (Test-MrChildPath $output $temp) -or [IO.Path]::GetExtension($output) -ine '.json' -or
    $output.Substring($temp.Length).Contains(':') -or (Test-Path -LiteralPath $output)) {
    throw 'Specify a new .json report under TEMP.'
}

if (-not ('MemReductWorkerProbe' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Diagnostics;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;
using Microsoft.Win32.SafeHandles;

public static class MemReductWorkerProbe {
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, ExactSpelling = true, SetLastError = true)]
    private static extern SafeWaitHandle OpenEventW(uint access, bool inherit, string name);
    [DllImport("kernel32.dll")]
    private static extern uint WaitForSingleObject(SafeWaitHandle handle, uint timeout);
    [DllImport("user32.dll")]
    private static extern uint GetWindowThreadProcessId(IntPtr window, out int pid);
    [DllImport("user32.dll", CharSet = CharSet.Unicode, ExactSpelling = true)]
    private static extern int GetClassNameW(IntPtr window, StringBuilder name, int capacity);
    [DllImport("user32.dll")]
    private static extern bool IsWindowVisible(IntPtr window);
    [DllImport("user32.dll", ExactSpelling = true, SetLastError = true)]
    private static extern IntPtr SendMessageTimeoutW(IntPtr window, uint message, UIntPtr wparam,
        IntPtr lparam, uint flags, uint timeout, out IntPtr result);

    public sealed class Probe {
        public double AtMs, LatencyMs;
        public bool BusyBefore, Replied, BusyAfter;
    }

    public static Probe[] Sample(IntPtr hwnd, int pid) {
        const uint SYNCHRONIZE = 0x100000, SMTO_ABORTIFHUNG = 2, SMTO_ERRORONEXIT = 0x20;
        var samples = new System.Collections.Generic.List<Probe>();
        var name = new StringBuilder(128);
        using (var busy = OpenEventW(SYNCHRONIZE, false, $@"Local\MemReduct.RsDev.Smoke.{pid}.CleanupBusy")) {
            if (busy.IsInvalid) throw new Win32Exception(Marshal.GetLastWin32Error());
            var clock = Stopwatch.StartNew();
            // Reserve the tail of the 1.8 s worker for launch and scheduling jitter.
            for (int i = 0; i < 15; ++i) {
                int wait = 100 * i - (int)clock.ElapsedMilliseconds;
                if (wait > 0) Thread.Sleep(wait);
                if (GetWindowThreadProcessId(hwnd, out int owner) == 0 || owner != pid ||
                    GetClassNameW(hwnd, name, name.Capacity) == 0 ||
                    name.ToString() != "MemReduct.RsGui.G2Host" || IsWindowVisible(hwnd)) {
                    throw new InvalidOperationException("Expected the hidden smoke window of the test process.");
                }
                var item = new Probe { BusyBefore = WaitForSingleObject(busy, 0) == 0 };
                if (item.BusyBefore) {
                    long start = clock.ElapsedTicks;
                    item.Replied = SendMessageTimeoutW(hwnd, 0 /* WM_NULL */, UIntPtr.Zero, IntPtr.Zero,
                        SMTO_ABORTIFHUNG | SMTO_ERRORONEXIT, 100, out _) != IntPtr.Zero;
                    long end = clock.ElapsedTicks;
                    item.BusyAfter = WaitForSingleObject(busy, 0) == 0;
                    item.AtMs = start * 1000.0 / Stopwatch.Frequency;
                    item.LatencyMs = (end - start) * 1000.0 / Stopwatch.Frequency;
                }
                samples.Add(item);
                if (!item.BusyBefore || !item.Replied || !item.BusyAfter) break;
            }
        }
        return samples.ToArray();
    }
}
'@
}

function Get-WorkerLogMs([string]$Text, [string]$Marker) {
    $lines = [regex]::Matches($Text, '(?m)^\[t=\s*(\d+)ms\] ' + $Marker)
    if ($lines.Count -ne 1) { throw "Expected one worker log marker matching $Marker." }
    return [int]$lines[0].Groups[1].Value
}

function Invoke-WorkerRun($Record) {
    $log = Join-Path $directory $Record.log
    $start = [Diagnostics.ProcessStartInfo]::new($copy)
    $start.WorkingDirectory = $directory
    $start.UseShellExecute = $false
    $start.CreateNoWindow = $true
    $start.WindowStyle = [Diagnostics.ProcessWindowStyle]::Hidden
    $start.RedirectStandardOutput = $true
    $start.RedirectStandardError = $true
    foreach ($arg in '--smoke-auto', '--smoke-ms', '2500', '--log', $log) { $start.ArgumentList.Add($arg) }
    foreach ($key in @($start.Environment.Keys)) {
        if ($key -like 'MEMREDUCT_RS_*') { [void]$start.Environment.Remove($key) }
    }
    $start.Environment['APPDATA'] = Join-Path $directory 'roaming'
    $start.Environment['LOCALAPPDATA'] = Join-Path $directory 'local'
    $start.Environment['MEMREDUCT_RS_SMOKE_LOCK'] = 'local'

    $clock = [Diagnostics.Stopwatch]::StartNew()
    $process = [Diagnostics.Process]::Start($start)
    try {
        $stdout = $process.StandardOutput.BaseStream.CopyToAsync([IO.Stream]::Null)
        $stderr = $process.StandardError.BaseStream.CopyToAsync([IO.Stream]::Null)
        $Record.pid = $process.Id
        $Record.elevated = [MemReductDesktopTest]::IsElevated($process.SafeHandle)
        if ($Record.elevated -ne $elevated -or [MemReductDesktopTest]::ReadProcessImagePath($process.Id) -ine $copy) {
            throw 'Unexpected GUI token or image path.'
        }

        # Read only this process's fresh log. Do not enumerate, activate or post
        # commands to windows. The worker emits its lock marker before sleeping.
        do {
            if ($process.HasExited -or $clock.ElapsedMilliseconds -gt 10000) {
                throw 'Smoke worker did not report its local lock in time.'
            }
            [Threading.Thread]::Sleep(10)
            $text = ''
            if ([IO.File]::Exists($log)) {
                # The logger keeps its writer open until the GUI exits.
                $stream = [IO.File]::Open($log, 'Open', 'Read', 'ReadWrite')
                try {
                    $reader = [IO.StreamReader]::new($stream)
                    try { $text = $reader.ReadToEnd() } finally { $reader.Dispose() }
                }
                finally { $stream.Dispose() }
            }
        } until ($text.Contains("Local\MemReduct.RsDev.Smoke.$($process.Id).Cleanup") -and
                 $text.Contains('Started job id=1 source=Auto'))
        foreach ($marker in @(
            "G2.0 smoke start (duration=2500 ms, pid=$($process.Id),",
            'mode: --smoke-auto', 'no real cleanup or UAC', 'profile: no --smoke-profile supplied',
            'window: hidden top-level window', 'FakeBackend worker delay=1800 ms',
            'worker[1]: Local smoke lock acquired (acquired)'
        )) {
            if (-not $text.Contains($marker)) { throw "Unexpected smoke log. Missing $marker." }
        }
        if ($text -notmatch 'window: top-level created hwnd=0x([0-9A-Fa-f]+) ') { throw 'Missing smoke HWND.' }
        $window = [IntPtr]([Convert]::ToInt64($Matches[1], 16))
        $Record.samples = [MemReductWorkerProbe]::Sample($window, $process.Id)
        if (-not $process.WaitForExit(10000)) { throw 'Smoke failed to self-exit.' }
        [void]$stdout.GetAwaiter().GetResult()
        [void]$stderr.GetAwaiter().GetResult()
        $Record.exitCode = $process.ExitCode
        $Record.wallMs = $clock.Elapsed.TotalMilliseconds
        $text = [IO.File]::ReadAllText($log)
        $Record.logSha256 = (Get-FileHash -LiteralPath $log).Hash
        $Record.acquiredMs = Get-WorkerLogMs $text 'worker\[1\]: Local smoke lock acquired \(acquired\)'
        # A long initial Shell call can leave room for two periodic ticks
        # before the one worker completes. Retain every deferred evaluation.
        $Record.deferredMs = @([regex]::Matches($text,
            '(?m)^\[t=\s*(\d+)ms\] auto: eval#\d+ .* -> Deferred active_id=1 ') |
            ForEach-Object { [int]$_.Groups[1].Value })
        $Record.releasedMs = Get-WorkerLogMs $text 'worker\[1\]: Local smoke lock released \(after FakeBackend run\)'
        $Record.doneMs = Get-WorkerLogMs $text 'worker\[1\]: FakeBackend cleanup done in '
        if ($process.ExitCode -ne 0 -or $Record.releasedMs - $Record.acquiredMs -lt 1799 -or
            $Record.deferredMs.Count -lt 1 -or $Record.deferredMs[0] -lt $Record.acquiredMs -or
            $Record.deferredMs[-1] -gt $Record.releasedMs -or
            $Record.doneMs -lt $Record.releasedMs -or $Record.doneMs -gt $Record.wallMs) {
            $failed = [regex]::Matches($text, '\b[a-z_0-9><=]+=(?:FAIL|fail)\b') | ForEach-Object Value
            $tray = [regex]::Matches($text, 'tray_(?:add_ok|delete_ok|failures)=\d+') | ForEach-Object Value
            throw ("Unconfirmed worker interval, exit={0} acquired={1} released={2} done={3} wall={4} deferred={5} {6} {7}" -f
                $Record.exitCode,$Record.acquiredMs,$Record.releasedMs,$Record.doneMs,$Record.wallMs,
                ($Record.deferredMs -join ','),($failed -join ','),($tray -join ','))
        }
        foreach ($marker in @(
            'SMOKE_RESULT auto_ok=true ok=true exit=0', 'jobs_started=1 jobs_accepted=1 jobs_stale=0',
            'stats_writes=0 stats_write_changes=0 stats_write_failures=0', 'tray: NIM_DELETE ok',
            'auto_reevals=1 auto_reeval_throttled=1 auto_reeval_started=0'
        )) {
            if (-not $text.Contains($marker)) { throw "Invalid smoke result. Missing $marker." }
        }
        if ($Record.samples.Count -ne 15 -or @($Record.samples | Where-Object {
            -not ($_.BusyBefore -and $_.Replied -and $_.BusyAfter)
        }).Count) { throw 'A WM_NULL probe failed or crossed the worker boundary.' }
    }
    finally {
        if (-not $process.HasExited -and -not $process.WaitForExit(5000)) {
            $process.Kill()
            [void]$process.WaitForExit(5000)
        }
        $process.Dispose()
    }
}

$directory = Join-Path $temp ('memreduct-worker-' + [guid]::NewGuid().ToString('N'))
[void](New-Item -ItemType Directory -Path $directory)
[void][IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($output))
$copy = Join-Path $directory 'memreduct-rs-gui.exe'
$sha256 = (Get-FileHash -LiteralPath $source).Hash
[IO.File]::Copy($source, $copy)
if ((Get-FileHash -LiteralPath $copy).Hash -cne $sha256) { throw 'GUI copy hash mismatch.' }
$report = [ordered]@{
    schema = 'memreduct-worker-latency/1'
    utc = [DateTime]::UtcNow.ToString('o')
    exeSha256 = $sha256
    scriptSha256 = (Get-FileHash -LiteralPath $PSCommandPath).Hash
    version = $version.ProductVersion
    os = [Environment]::OSVersion.Version.ToString()
    architecture = [Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString()
    elevated = $elevated
    hostedOwner = $HostedOwner.IsPresent
    scope = 'Hidden --smoke-auto, Local PID lock, one 1800 ms FakeBackend delay. No real cleanup or per-region timing.'
    method = 'WM_NULL every 100 ms. AtMs is relative to the first sampling loop. Worker timestamps are relative to the GUI log origin. Each call must start and finish busy. Nearest-rank p95 must be below 100 ms.'
    logDirectory = [IO.Path]::GetFileName($directory)
    runs = [Collections.Generic.List[object]]::new()
    passed = $false
}
try {
    for ($i = 1; $i -le $Runs; $i++) {
        $record = [ordered]@{ log = "run-$i.log" }
        $report.runs.Add($record)
        Invoke-WorkerRun $record
    }
    $times = @($report.runs | ForEach-Object { $_.samples.LatencyMs } | Sort-Object)
    $report.count = $times.Count
    $report.p50Ms = $times[[int][math]::Ceiling($times.Count * 0.50) - 1]
    $report.p95Ms = $times[[int][math]::Ceiling($times.Count * 0.95) - 1]
    $report.maxMs = $times[-1]
    if ($times.Count -ne 15 * $Runs -or $report.p95Ms -ge 100) { throw 'WM_NULL latency gate failed.' }
    if ((Get-FileHash -LiteralPath $copy).Hash -cne $sha256) { throw 'GUI copy changed.' }
    $report.passed = $true
}
catch {
    $report.error = $_.Exception.Message
    throw
}
finally {
    $stream = [IO.File]::Open($output, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write)
    try {
        $json = [Text.Encoding]::UTF8.GetBytes(($report | ConvertTo-Json -Depth 8))
        $stream.Write($json, 0, $json.Length)
    }
    finally { $stream.Dispose() }
}
Write-Host "PASS $($report.count) busy WM_NULL probes, p95 $($report.p95Ms) ms. Report $output"
