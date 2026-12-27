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
$pe = Join-Path $Directory 'pe-report.json'
$cleanup = Join-Path $Directory 'cleanup.json'
$journal = Join-Path $Directory 'desktop-diagnostics.jsonl'
$verified = & "$PSScriptRoot/verify-hosted-cleanup.ps1" -Path $cleanup -PeReportPath $pe -Architecture $Architecture -ExpectedCommit $Commit
$timeline = Get-Content -Raw -LiteralPath (Join-Path $Directory 'timeline.json') | ConvertFrom-Json
$desktop = Get-Content -Raw -LiteralPath (Join-Path $Directory 'desktop-diagnostics.json') | ConvertFrom-Json
foreach ($receipt in $timeline,$desktop) {
    if ($receipt.passed -isnot [bool] -or !$receipt.passed -or $receipt.stage -cne 'complete' -or
        $receipt.arch -cne $Architecture -or $receipt.commit -cne $Commit) { throw 'Unexpected live receipt' }
}
if ($timeline.schema -cne 'memreduct-hosted-timeline/1' -or $timeline.runId -cne $RunId -or
    $timeline.attempt -cne '1' -or $timeline.runner -cne 'github-hosted' -or
    $timeline.parent -cne '3e5e4c12706c7a35d015f6cdc598e1536a035772' -or
    $timeline.packageSha256 -cne $PackageSha256 -or $timeline.sourceSha256 -cne $SourceSha256 -or
    $verified.peReportSha256 -cne $PeSha256 -or $timeline.peSha256 -cne $PeSha256 -or
    $timeline.cleanupSha256 -cne $verified.cleanupSha256 -or $timeline.os -cne $verified.os -or
    $timeline.cliSha256 -cne $verified.cli -or $timeline.guiSha256 -cne $verified.gui -or
    $timeline.probeSha256 -cne $verified.probe) { throw 'Live timeline or native digest mismatch' }
$masks = @(128,$null,231,131,255,1,2,16,8,4,64,32)
if ($timeline.observations.Count -ne $masks.Count) { throw 'Incomplete live series' }
$previous = -1L
for ($i=0; $i -lt $masks.Count; $i++) {
    $row = $timeline.observations[$i]
    $expectedKind = if (!$i) { 'probe' } elseif ($i -eq 1) { 'idle' } else { 'cli' }
    if ($row.kind -cne $expectedKind -or $row.mask -ne $masks[$i] -or
        $row.profileBefore -cnotmatch '^[0-9a-f]{64}$' -or $row.profileBefore -cne $row.profileAfter -or
        $row.startUs -gt $row.endUs -or $row.samples[0].atUs -gt $row.startUs -or
        $row.samples[1].atUs -lt $row.endUs) { throw "Inconsistent observation $i" }
    if ($i -eq 1) {
        if ($null -ne $row.command -or $row.startUs -ne $row.endUs -or
            $row.profileBefore -cne $timeline.observations[2].profileBefore) { throw 'Invalid idle control' }
    } elseif ($row.exitCode -isnot [long] -or $row.exitCode -ne 0 -or
        $row.elapsedUs -ne ($row.endUs - $row.startUs)) { throw "Unexpected process result $i" }
    $points = if ($i -in 1,2) { 'before,after,after30s,after60s' } else { 'before,after' }
    if (($row.samples.point -join ',') -cne $points) { throw "Incomplete sample series $i" }
    foreach ($sample in $row.samples) {
        if ($sample.atUs -isnot [long] -or $sample.atUs -lt $previous -or $sample.totalBytes -le 0 -or
            $sample.availableBytes -lt 0 -or $sample.availableBytes -gt $sample.totalBytes) {
            throw "Inconsistent external snapshot $i"
        }
        $previous = $sample.atUs
    }
    if ($i -in 1,2 -and ($row.samples[2].atUs - $row.endUs -lt 30000000L -or
        $row.samples[2].atUs - $row.endUs -ge 60000000L -or
        $row.samples[3].atUs - $row.endUs -lt 60000000L)) { throw "Missing follow-up window $i" }
}
$lines = [IO.File]::ReadAllLines($journal,[Text.UTF8Encoding]::new($false,$true))
if ($desktop.schema -cne 'memreduct-desktop-diagnostics/2' -or $desktop.run -cne $RunId -or
    $desktop.runAttempt -cne '1' -or $desktop.sha256 -cne $verified.gui -or $desktop.osVersion -cne $verified.os -or
    $desktop.exitCode -ne 0 -or $desktop.commands -ne 1 -or !$desktop.elevated -or
    $desktop.journalSha256 -cne (Get-MrSha256 $journal) -or $lines.Count -ne 1) {
    throw 'Desktop or diagnostic journal mismatch'
}
$event = ConvertFrom-Json -InputObject $lines[0] -NoEnumerate
if ($event.schema -isnot [long] -or $event.schema -ne 2 -or $event.event -cne 'cleanup_completion' -or
    $event.source -cne 'manual' -or $event.attempt -cne 'success' -or $event.report.effective_mask -ne 1 -or
    $event.report.available_delta -ne $desktop.signedAvailableChangeBytes -or
    $event.report.bytes_before - $event.report.bytes_after -ne $desktop.signedUsedDecreaseBytes) {
    throw 'Unexpected desktop diagnostic event'
}
& "$PSScriptRoot/test-rust-ci-memory.ps1" -Report $event.report
