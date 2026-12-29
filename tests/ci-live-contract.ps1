#Requires -Version 7.0
<#
  Offline regressions for scripts/test-rust-ci-live.ps1. The source is the
  archived, successful live step (not the result of the entire job).
  Only five text files are copied. No binary, installer or cleanup is run.
  Supply -Evidence for another export of the same x64 and arm64 fixtures.
#>
[CmdletBinding()]
param([string]$Evidence = "$PSScriptRoot/../reports/evidence/2026-12-28/rules/native")
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$validate = Join-Path $PSScriptRoot '../scripts/test-rust-ci-live.ps1'
$names = 'cleanup.json','pe-report.json','timeline.json','desktop-diagnostics.json','desktop-diagnostics.jsonl'
$temp = [IO.Path]::GetFullPath([IO.Path]::GetTempPath())
$scratch = Join-Path $temp ('mr-live-validation-' + [guid]::NewGuid().ToString('N'))

function Assert-MrRejectedChange([string]$Name, [string]$From, [string]$To, [string]$Reason) {
    $path = Join-Path $scratch $Name
    $original = [IO.File]::ReadAllText($path)
    $pattern = [regex]::new($From)
    $changed = $pattern.Replace($original, $To, 1)
    if ($changed -ceq $original) { throw "Mutation did not match $Name ($From)" }
    $isEvent = $Name -ceq 'desktop-diagnostics.jsonl'
    $receipt = Join-Path $scratch 'desktop-diagnostics.json'
    $oldReceipt = [IO.File]::ReadAllText($receipt)
    try {
        [IO.File]::WriteAllText($path, $changed)
        if ($isEvent) {
            # A stale digest would reject every mutation before the event is inspected.
            $digest = (Get-FileHash -LiteralPath $path).Hash.ToLowerInvariant()
            $updated = $oldReceipt.Replace($journalHash, $digest)
            if ($updated -ceq $oldReceipt) { throw 'Journal hash fixture was not updated' }
            [IO.File]::WriteAllText($receipt, $updated)
        }
        try { & $validate @pins }
        catch {
            if ($_.Exception.Message -notmatch $Reason) { throw }
            Write-Output "PASS $arch rejected: $From"
            return
        }
        throw "Unexpected acceptance of $Name ($From)"
    } finally {
        [IO.File]::WriteAllText($path, $original)
        if ($isEvent) { [IO.File]::WriteAllText($receipt, $oldReceipt) }
    }
}

$null = New-Item -ItemType Directory -Path $scratch
try {
    foreach ($arch in 'x64','arm64') {
        foreach ($name in $names) {
            $source = Join-Path $Evidence "$arch/$name"
            [IO.File]::Copy((Convert-Path -LiteralPath $source), (Join-Path $scratch $name), $true)
        }
        $timeline = Get-Content -Raw -LiteralPath "$scratch/timeline.json" | ConvertFrom-Json
        $journalHash = (Get-FileHash -LiteralPath "$scratch/desktop-diagnostics.jsonl").Hash.ToLowerInvariant()
        $pins = @{
            Directory=$scratch; Architecture=$arch; Commit=$timeline.commit; RunId=$timeline.runId
            PackageSha256=$timeline.packageSha256; SourceSha256=$timeline.sourceSha256; PeSha256=$timeline.peSha256
        }
        & $validate @pins
        Write-Output "PASS $arch unmodified evidence"
        $eventFile = 'desktop-diagnostics.jsonl'
        Assert-MrRejectedChange $eventFile '"failed_count":0' '"failed_count":1' 'failed_count'
        Assert-MrRejectedChange $eventFile '"privileges_restore_status":"0x00000000"' '"privileges_restore_status":"0xC0000022"' 'privileges_restore_status'
        Assert-MrRejectedChange $eventFile '"key":"workingSet"' '"key":"registryCache"' 'key'
        Assert-MrRejectedChange $eventFile '"completed":true' '"completed":"true"' 'completed'
        Assert-MrRejectedChange $eventFile '"history_saved":true' '"history_saved":false' 'history_saved'
        Assert-MrRejectedChange $eventFile '"threshold":false' '"threshold":true' 'threshold'
        Assert-MrRejectedChange $eventFile '"duration_ms":\d+' '"duration_ms":0' 'duration_ms'
        Assert-MrRejectedChange $eventFile '"failed_count":0' '"failed_count":1,"failed_count":0' 'duplicate'
        Assert-MrRejectedChange $eventFile '"version":"[^"]+"' '"version":"0.0.0"' 'version'
        Assert-MrRejectedChange $eventFile '"not_started":null,' '' 'not_started'
        Assert-MrRejectedChange $eventFile '"regions":\[(\{[^}]+\})\]' '"regions":$1' 'regions'
        Assert-MrRejectedChange $eventFile '\A(\{[^\r\n]+\})' '[$1]' 'JSON object'
        Assert-MrRejectedChange 'desktop-diagnostics.json' '"elevated":\s*true' '"elevated":"false"' 'elevated'
        Assert-MrRejectedChange 'desktop-diagnostics.json' '"signedUsedDecreaseBytes":\s*(-?\d+)' '"signedUsedDecreaseBytes":"$1"' 'signedUsedDecreaseBytes'
        Assert-MrRejectedChange 'timeline.json' '--clean:full' '--status' 'command'
        Assert-MrRejectedChange 'timeline.json' '"mask":\s*128' '"mask":"128"' 'mask'
        Assert-MrRejectedChange 'timeline.json' '"profileBefore":\s*"[0-9a-f]+"' '"profileBefore":"bad"' 'profileBefore'
        Assert-MrRejectedChange 'timeline.json' '"elevated":\s*true' '"elevated":false' 'elevated'
        Assert-MrRejectedChange 'timeline.json' '"usedBytes":\s*\d+' '"usedBytes":0' 'status memory'
        Assert-MrRejectedChange 'timeline.json' '"commitBytes":\s*\d+' '"commitBytes":-1' 'commitBytes'
        Assert-MrRejectedChange 'timeline.json' '"availableBytes":\s*\d+' '"availableBytes":false' 'availableBytes'
        Assert-MrRejectedChange 'timeline.json' '"startUs":\s*\d+' '"startUs":null' 'startUs'
        Assert-MrRejectedChange 'timeline.json' '"command":\s*null' '"command":null,"exitCode":0' 'idle'
        & $validate @pins
        # A valid completion may consume memory. Both signed changes can be
        # negative, and total RAM may change between the two measurements.
        $event = Get-Content -Raw -LiteralPath "$scratch/$eventFile" | ConvertFrom-Json
        $report = $event.report
        $report.total_after = $report.total_before + 1
        $report.available_after = $report.available_before - 1
        $report.bytes_after = $report.bytes_before + 2
        $report.available_delta = -1
        $report.bytes_released = 0
        [IO.File]::WriteAllText("$scratch/$eventFile", ($event | ConvertTo-Json -Compress -Depth 10))
        $digest = (Get-FileHash -LiteralPath "$scratch/$eventFile").Hash.ToLowerInvariant()
        $receiptPath = "$scratch/desktop-diagnostics.json"
        $receipt = [IO.File]::ReadAllText($receiptPath).Replace($journalHash,$digest)
        $receipt = $receipt -creplace '"signedUsedDecreaseBytes":\s*-?\d+', '"signedUsedDecreaseBytes":-2'
        $receipt = $receipt -creplace '"signedAvailableChangeBytes":\s*-?\d+', '"signedAvailableChangeBytes":-1'
        [IO.File]::WriteAllText($receiptPath,$receipt)
        & $validate @pins
        Write-Output "PASS $arch signed memory changes"
    }
} finally {
    # Delete only the named scratch files. An unexpected extra file is an error.
    if ([IO.Path]::GetDirectoryName($scratch).TrimEnd('\','/') -ceq $temp.TrimEnd('\','/') -and
        [IO.Path]::GetFileName($scratch) -cmatch '^mr-live-validation-[0-9a-f]{32}$' -and
        !((Get-Item -LiteralPath $scratch).Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        foreach ($name in $names) { [IO.File]::Delete((Join-Path $scratch $name)) }
        [IO.Directory]::Delete($scratch)
    }
}
