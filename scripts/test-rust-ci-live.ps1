#Requires -Version 7.0
# Offline verification of the five selected reports, after copying them into
# the upload directory. No application, installer or Windows operation here.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Directory,
    [Parameter(Mandatory)][ValidateSet('x64','arm64')][string]$Architecture,
    [Parameter(Mandatory)][ValidatePattern('^[0-9a-f]{40}$')][string]$Commit,
    [Parameter(Mandatory)][ValidatePattern('^[0-9]+$')][string]$RunId,
    [Parameter(Mandatory)][ValidatePattern('^[0-9a-f]{64}$')][string]$PackageSha256,
    [Parameter(Mandatory)][ValidatePattern('^[0-9a-f]{64}$')][string]$SourceSha256,
    [Parameter(Mandatory)][ValidatePattern('^[0-9a-f]{64}$')][string]$PeSha256
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
. "$PSScriptRoot/rust-preview-artifacts.ps1"
. "$PSScriptRoot/rust-ci-receipts.ps1"

# Each entry is either an exact scalar (including null) or a required type.
# Counters and timestamps are nonnegative. Signed deltas are checked by value.
function Assert-MrLiveFields($Value, [string]$Label, [hashtable]$Fields) {
    if ($Value -isnot [hashtable]) { throw "Expected object in $Label" }
    foreach ($key in $Fields.Keys) {
        if (!$Value.ContainsKey($key)) { throw "Missing $Label.$key" }
        $expected = $Fields[$key]
        $actual = $Value[$key]
        if ($expected -is [type]) {
            $valid = $actual -is $expected -and ($expected -ne [long] -or $actual -ge 0)
        } else {
            $valid = [object]::Equals($actual, $expected)
        }
        if (!$valid) { throw "Invalid $Label.$key" }
    }
    if ($Value.psbase.Count -ne $Fields.Count) { throw "Unexpected field in $Label" }
}

function Get-MrLiveProfileDigest([string[]]$Lines) {
    # The Windows runner writes these disposable profiles with ASCII WriteAllLines.
    $bytes = [Text.Encoding]::ASCII.GetBytes(($Lines -join "`r`n") + "`r`n")
    $hash = [Security.Cryptography.SHA256]::Create()
    try { return [BitConverter]::ToString($hash.ComputeHash($bytes)).Replace('-','').ToLowerInvariant() }
    finally { $hash.Dispose() }
}

$pe = Join-Path $Directory 'pe-report.json'
$cleanup = Join-Path $Directory 'cleanup.json'
$journal = Join-Path $Directory 'desktop-diagnostics.jsonl'
$verified = & "$PSScriptRoot/verify-hosted-cleanup.ps1" -Path $cleanup -PeReportPath $pe -Architecture $Architecture -ExpectedCommit $Commit
if ($verified.peReportSha256 -cne $PeSha256) { throw 'Native PE digest mismatch' }
$images = (Read-MrCiObject $pe).images
$guiVersion = ($images | Where-Object { $_.component -ceq 'gui' }).version
if ($guiVersion -isnot [string] -or !$guiVersion) { throw 'Missing desktop image version' }
$timeline = Read-MrCiObject (Join-Path $Directory 'timeline.json')
$desktop = Read-MrCiObject (Join-Path $Directory 'desktop-diagnostics.json')
Assert-MrLiveFields $timeline 'timeline' @{
    schema='memreduct-hosted-timeline/1'; stage='complete'; passed=$true; arch=$Architecture
    commit=$Commit; parent='9108abd0b8c5a09d974db8cbf72a5b322e78f8d1'; os=$verified.os
    runId=$RunId; attempt='1'; runner='github-hosted'; toolchain=[string]
    packageSha256=$PackageSha256; sourceSha256=$SourceSha256; peSha256=$PeSha256
    cleanupSha256=$verified.cleanupSha256; cliSha256=$verified.cli; guiSha256=$verified.gui
    probeSha256=$verified.probe; scope=[string]; sampling=[string]; status=[hashtable]; observations=[array]
}
$target = if ($Architecture -ceq 'x64') { 'x86_64' } else { 'aarch64' }
if ($timeline.toolchain -cnotmatch "\A[0-9]+\.[0-9]+\.[0-9]+-$target-pc-windows-msvc\z") {
    throw 'Invalid timeline.toolchain'
}
$binaries = 'memreduct-rs.exe','memreduct-rs-gui.exe'
Assert-MrLiveFields $timeline.status 'status' @{ 'memreduct-rs.exe'=[hashtable]; 'memreduct-rs-gui.exe'=[hashtable] }
foreach ($binary in $binaries) {
    $status = $timeline.status[$binary]
    Assert-MrLiveFields $status "status.$binary" @{
        command='status'; elevated=$true; totalBytes=[long]; usedBytes=[long]; availableBytes=[long]; usagePercent=[long]
    }
    if ($status.totalBytes -le 0 -or $status.usedBytes -ne ($status.totalBytes - $status.availableBytes) -or
        $status.usagePercent -gt 100) { throw "Inconsistent status memory for $binary" }
}

$masks = @(128L,$null,231L,131L,255L,1L,2L,16L,8L,4L,64L,32L)
if ($timeline.observations.Count -ne $masks.Count) { throw 'Incomplete live series' }
$previous = -1L
for ($i=0; $i -lt $masks.Count; $i++) {
    $row = $timeline.observations[$i]
    $mask = $masks[$i]
    $kind = if (!$i) { 'probe' } elseif ($i -eq 1) { 'idle' } else { 'cli' }
    $command = switch ($kind) {
        'probe' { 'hosted_cleanup.exe' }
        'idle'  { $null }
        'cli'   { if ($mask -eq 255) { 'memreduct-rs.exe --clean:full --json' } else { 'memreduct-rs.exe --clean --json' } }
    }
    # The control and the default operation use identical profiles. Full
    # explicitly overrides a configured mask of 131 without changing the INI.
    $ini = @('[memreduct]','AutoreductEnable=0','AutoreductIntervalEnable=0')
    if ($i -notin 1,2) {
        $configured = if ($mask -eq 255) { 131 } else { $mask }
        $ini += "ReductMask2=$configured"
    }
    $digest = Get-MrLiveProfileDigest $ini
    $fields = @{
        kind=$kind; mask=$mask; command=$command; profileBefore=$digest; profileAfter=$digest
        startUs=[long]; endUs=[long]; samples=[array]
    }
    if ($kind -cne 'idle') { $fields += @{ exitCode=0L; elapsedUs=[long] } }
    Assert-MrLiveFields $row "$kind observation $i" $fields
    if ($row.startUs -gt $row.endUs) { throw "Invalid observation times $i" }
    if ($kind -ceq 'idle') {
        if ($row.startUs -ne $row.endUs) { throw 'Invalid idle control' }
    } elseif ($row.elapsedUs -ne ($row.endUs - $row.startUs)) { throw "Unexpected process duration $i" }

    $points = @('before','after')
    if ($i -in 1,2) { $points += 'after30s','after60s' }
    if ($row.samples.Count -ne $points.Count) { throw "Incomplete sample series $i" }
    for ($j=0; $j -lt $points.Count; $j++) {
        $sample = $row.samples[$j]
        Assert-MrLiveFields $sample "snapshot $i.$j" @{
            point=$points[$j]; utc=[string]; atUs=[long]; totalBytes=[long]; availableBytes=[long]
            commitBytes=[long]; commitLimitBytes=[long]; systemCacheBytes=[long]
        }
        if ($sample.atUs -lt $previous -or $sample.totalBytes -le 0 -or $sample.availableBytes -gt $sample.totalBytes -or
            $sample.commitLimitBytes -le 0 -or $sample.commitBytes -gt $sample.commitLimitBytes) {
            throw "Inconsistent external snapshot $i.$j"
        }
        $previous = $sample.atUs
    }
    if ($row.samples[0].atUs -gt $row.startUs -or $row.samples[1].atUs -lt $row.endUs) {
        throw "Snapshots do not bracket observation $i"
    }
    if ($i -in 1,2 -and ($row.samples[2].atUs - $row.endUs -lt 30000000L -or
        $row.samples[2].atUs - $row.endUs -ge 60000000L -or
        $row.samples[3].atUs - $row.endUs -lt 60000000L)) { throw "Missing follow-up window $i" }
}

$lines = [IO.File]::ReadAllLines((Convert-Path -LiteralPath $journal),[Text.UTF8Encoding]::new($false,$true))
if ($lines.Count -ne 1 -or $lines[0].Length -gt 16384 -or $lines[0].Contains('\')) {
    throw 'Expected exactly one path-free desktop event'
}
$event = Read-MrCiObject $journal
Assert-MrLiveFields $event 'event' @{
    schema=2L; event='cleanup_completion'; version=$guiVersion; source='manual'; attempt='success'
    not_started=$null; history_saved=$true; unix_ms=[long]; started_ms=[long]; finished_ms=[long]
    duration_ms=[long]; job_id=[long]; generation=[long]; triggers=[hashtable]; report=[hashtable]
}
if ($event.duration_ms -ne ($event.finished_ms - $event.started_ms)) { throw 'Inconsistent event.duration_ms' }
Assert-MrLiveFields $event.triggers 'triggers' @{ interval=$false; threshold=$false }
$zero = '0x00000000'
Assert-MrLiveFields $event.report 'report' @{
    requested_mask=0L; effective_mask=1L; completed=$true; elevation_required=$false; region_count=1L
    succeeded_count=1L; failed_count=0L; skipped_count=0L; privileges_status=$zero
    privileges_restore_status=$zero; first_error=$zero; volume_flush=$null; regions=[array]
    bytes_before=[long]; bytes_after=[long]; bytes_released=[long]; total_before=[long]; total_after=[long]
    available_before=[long]; available_after=[long]; available_delta=($event.report.available_after - $event.report.available_before)
}
if ($event.report.regions.Count -ne 1) { throw 'Unexpected desktop regions' }
Assert-MrLiveFields $event.report.regions[0] 'region' @{
    key='workingSet'; attempted=$true; succeeded=$true; status=$zero; duration_ms=[long]
}
& "$PSScriptRoot/test-rust-ci-memory.ps1" -Report $event.report

$desktopProfile = Get-MrLiveProfileDigest @(
    '[memreduct]','IsStartMinimized=0','AutoreductEnable=0','AutoreductIntervalEnable=0',
    'HotkeyCleanEnable=0','IsShowReductConfirmation=0','ReductMask2=0x01',
    'BalloonCleanResults=0','IsNotificationsSound=0','LogCleanResults=0','DiagnosticLogging=1'
)
Assert-MrLiveFields $desktop 'desktop' @{
    schema='memreduct-desktop-diagnostics/2'; stage='complete'; passed=$true; arch=$Architecture; commit=$Commit
    run=$RunId; runAttempt='1'; sha256=$verified.gui; osVersion=$verified.os; elevated=$true; commands=1L; exitCode=0L
    journalSha256=(Get-MrSha256 $journal); profileBefore=$desktopProfile; profileAfter=[string]
    windowReadyMs=[long]; commandReplyUs=[long]; recordObservedMs=[long]
    startedUtc=[string]; commandUtc=[string]; finishedUtc=[string]
    signedAvailableChangeBytes=$event.report.available_delta
    signedUsedDecreaseBytes=($event.report.bytes_before - $event.report.bytes_after)
}
if ($desktop.profileAfter -cnotmatch '\A[0-9a-f]{64}\z' -or $desktop.profileAfter -ceq $desktop.profileBefore) {
    throw 'Missing desktop profile update'
}
