#Requires -Version 7.0
# Exactly one preassigned row per new hosted x64 VM. There is no local or
# retry mode. The in-memory workload itself cannot start a child process.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][ValidateRange(1,84)][int]$Trial,
    [Parameter(Mandatory)][string]$CliPath,
    [Parameter(Mandatory)][ValidatePattern('^[0-9a-fA-F]{64}$')][string]$CliSha256,
    [Parameter(Mandatory)][string]$OutputDirectory
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$base = '3e5e4c12706c7a35d015f6cdc598e1536a035772'
$branch = 'refs/heads/codex/rust-windows-preview'
if (!$IsWindows -or $env:GITHUB_ACTIONS -cne 'true' -or
    $env:MR_HOST_TYPE -cne 'github-hosted' -or $env:RUNNER_OS -cne 'Windows' -or
    $env:GITHUB_REPOSITORY -cne 'MrRazull/memreduct' -or $env:GITHUB_REF -cne $branch -or
    $env:GITHUB_JOB -cne 'trial' -or $env:GITHUB_WORKFLOW_REF -cne "MrRazull/memreduct/.github/workflows/preview-trials.yml@$branch" -or
    $env:GITHUB_EVENT_NAME -cne 'push' -or $env:GITHUB_RUN_ATTEMPT -cne '1' -or
    $env:GITHUB_RUN_ID -cnotmatch '^[1-9][0-9]+$' -or $env:MR_PUSH_BASE -cne $base -or
    $env:MR_TRIAL -cne [string]$Trial -or $env:MR_ARCH -cne 'x64' -or $env:RUNNER_ARCH -cne 'X64' -or
    [Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString() -cne 'X64' -or
    [Runtime.InteropServices.RuntimeInformation]::ProcessArchitecture.ToString() -cne 'X64') {
    throw 'Refusing measurement outside the approved trial job'
}
$push = Get-Content -Raw -LiteralPath $env:GITHUB_EVENT_PATH | ConvertFrom-Json
$head = git rev-parse HEAD
$parents = @((git cat-file -p HEAD) -cmatch '^parent [0-9a-f]{40}$')
if ($LASTEXITCODE -or $head -cne $env:GITHUB_SHA -or $push.after -cne $head -or
    $push.before -cne $base -or $push.ref -cne $branch -or $push.forced -or
    $parents.Count -ne 1 -or $parents[0] -cne "parent $base") { throw 'Refusing unexpected trial commit' }
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
try {
    if ($identity.IsSystem -or !([Security.Principal.WindowsPrincipal]::new($identity)).IsInRole(
        [Security.Principal.WindowsBuiltInRole]::Administrator)) { throw 'Requires an already elevated user' }
} finally { $identity.Dispose() }

. (Join-Path $PSScriptRoot 'rust-preview-artifacts.ps1')
$root = [IO.Path]::TrimEndingDirectorySeparator([IO.Path]::GetFullPath($env:RUNNER_TEMP))
$appDir = Join-Path $root 'preview-trial-app'
$work = Join-Path $root 'preview-trial-once'
if (![IO.Path]::IsPathFullyQualified($CliPath) -or ![IO.Path]::IsPathFullyQualified($OutputDirectory) -or
    [IO.Path]::GetFullPath($CliPath) -ine (Join-Path $appDir 'memreduct-rs.exe') -or
    [IO.Path]::GetDirectoryName([IO.Path]::GetFullPath($OutputDirectory)) -ine $root -or
    [IO.Path]::GetFileName($OutputDirectory) -cnotmatch '^[a-zA-Z0-9_-]+$' -or
    (Test-Path -LiteralPath $OutputDirectory) -or (Test-Path -LiteralPath $work)) {
    throw 'Unexpected trial paths or non-fresh VM'
}
$null = New-Item -ItemType Directory -Path $OutputDirectory
$outFile = Join-Path $OutputDirectory 'trial.json'
$cli = Join-Path $work 'memreduct-rs.exe'
$ini = Join-Path $work 'memreduct-rs-preview.ini'
$marker = Join-Path $work 'portable.dat'
$scheduleFile = Join-Path $PSScriptRoot 'preview-trial-plan.csv'
$sourceFile = Join-Path $PSScriptRoot '../tests/trial_workload.cs'
$CliSha256 = $CliSha256.ToLowerInvariant()
$report = [ordered]@{
    schema='memreduct-preview-trial/1'; trial=$Trial; row=$null; runId=$env:GITHUB_RUN_ID
    attempt=$env:GITHUB_RUN_ATTEMPT; job=$env:GITHUB_JOB; runner=$env:MR_HOST_TYPE
    commit=$head; parent=$base; arch='x64'; os=[Environment]::OSVersion.Version.ToString()
    imageOS=$env:ImageOS; imageVersion=$env:ImageVersion; cliSha256=$CliSha256
    scriptSha256=Get-MrSha256 $PSCommandPath
    workloadSha256=Get-MrSha256 $sourceFile
    planSha256=Get-MrSha256 $scheduleFile
    profileBefore=$null; profileAfter=$null; mask=$null; plan=$null; result=$null; exitCode=$null
    startUtc=[DateTime]::UtcNow.ToString('o'); t0Utc=$null; commandUs=$null
    sampling='GetPerformanceInfo. Monotonic us from command start or no-call marker. PDH rates are system-wide.'
    baselineMs=5000; tailMs=60000; periodUs=500000; workload=$null; samples=@()
    samplerError=$null; stage='setup'; failure=$null; passed=$false
}
$meter = $null
$held = [Collections.Generic.List[IDisposable]]::new()

function Assert-TrialFiles {
    if ((Get-MrSha256 $cli) -cne $CliSha256 -or (Get-MrSha256 $ini) -cne $report.profileBefore -or
        [IO.File]::ReadAllText($marker) -cne 'MemReduct.RustPreview.Profile.v1') {
        throw 'Trial inputs changed'
    }
}

function Invoke-TrialCommand([bool]$PlanOnly) {
    if ($report.row.action -cne 'cleanup' -or $report.mask -notin 231,135,7,3,1) {
        throw 'No executable permitted in a control row'
    }
    Assert-TrialFiles
    $psi = [Diagnostics.ProcessStartInfo]::new($cli)
    $psi.WorkingDirectory = $work
    $psi.UseShellExecute = $false
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.ArgumentList.Add('--clean')
    $psi.ArgumentList.Add('--json')
    if ($PlanOnly) { $psi.ArgumentList.Add('--dry-run') }
    $child = [Diagnostics.Process]::new()
    try {
        $child.StartInfo = $psi
        if (!$PlanOnly) { $meter.Begin() }
        if (!$child.Start()) { throw 'Trial child did not start' }
        $stdout = $child.StandardOutput.ReadToEndAsync()
        $stderr = $child.StandardError.ReadToEndAsync()
        if (!$PlanOnly -and !$child.HasExited) { $meter.During() }
        if (!$child.WaitForExit(90000)) { $child.Kill($true); throw 'Trial timeout, no retry' }
        if (!$PlanOnly) {
            # Start the export and return before reading any files, checking
            # the result or doing PowerShell JSON processing.
            $meter.Complete($true)
            $report.exitCode = $child.ExitCode
        }
        if ($stderr.GetAwaiter().GetResult().Length) { throw 'Unexpected trial stderr' }
        $json = ConvertFrom-Json -InputObject $stdout.GetAwaiter().GetResult()
        if ($json -isnot [pscustomobject]) { throw 'Expected one command response' }
        if ($PlanOnly) {
            if ($child.ExitCode -ne 0) { throw 'Trial dry-run failed' }
            $report.plan = $json
        } else {
            $report.result = $json
        }
    } finally { $child.Dispose() }
}

function Assert-TrialOutcome {
    $r = $report.result
    $ok = '0x00000000'
    if ($report.exitCode -ne 0 -or $r.command -cne 'clean' -or $r.exitCode -ne 0 -or
        $r.success -isnot [bool] -or !$r.success -or $r.statsUpdated -or
        $r.privilegesStatus -cne $ok -or $r.privilegesRestoreStatus -cne $ok -or $r.firstError -cne $ok -or
        $r.failedCount -ne 0 -or $r.skippedCount -ne 0 -or $r.succeededCount -ne $keys.Count -or
        $r.regionCount -ne $keys.Count -or $r.regions.Count -ne $keys.Count -or
        ($r.regions.key -join ',') -cne ($keys -join ',') -or $r.PSObject.Properties['memoryReadings'] -or
        $r.bytesBefore -lt 0 -or $r.bytesAfter -lt 0 -or
        $r.bytesReleased -ne [Math]::Max([long]0, [long]($r.bytesBefore - $r.bytesAfter))) {
        throw 'Trial execution or restoration mismatch'
    }
    foreach ($region in $r.regions) {
        if (!$region.attempted -or !$region.succeeded -or $region.durationMs -isnot [long] -or
            $region.durationMs -lt 0 -or $region.status -cnotmatch '^0x[0-7][0-9A-F]{7}$') {
            throw 'Invalid trial operation'
        }
    }
    if ($report.mask -band 128) {
        $v = $r.volumeFlush
        if ($v.seen -le 0 -or $v.seen -ne $v.opened -or $v.seen -ne $v.flushed -or
            $v.openFailures -or $v.flushFailures -or $v.enumerationError -or $v.firstError -cne $ok) {
            throw 'Incomplete trial volume operation'
        }
    } elseif ($r.PSObject.Properties['volumeFlush']) { throw 'Unexpected trial volume operation' }
}

function Save-TrialReport {
    if ($null -ne $meter) {
        $report.workload = $meter.Data
        $report.t0Utc = $meter.T0Utc
        $report.commandUs = $meter.CommandUs
        $report.samplerError = $meter.SamplerError
    }
    $report | ConvertTo-Json -Depth 12 | Set-Content -LiteralPath $outFile -Encoding utf8NoBOM
}

try {
    $null = New-Item -ItemType Directory -Path $work
    $schedule = (Get-Content -LiteralPath $scheduleFile -Encoding utf8) -join [char]10
    $fingerprint = [Convert]::ToHexString([Security.Cryptography.SHA256]::HashData([Text.Encoding]::UTF8.GetBytes($schedule)))
    if ($fingerprint -ine 'b4d647af9a483e66d8674122d7626787282e7d8b6798a0e9bf0981889eee0214') {
        throw 'Trial schedule differs from the approved assignment'
    }
    $rows = @($schedule | ConvertFrom-Csv)
    $row = $rows[$Trial - 1]
    $report.row = $row
    if ($rows.Count -ne 84 -or $row.run -cne [string]$Trial -or $row.isolation -cne 'fresh_vm' -or
        $row.action -cnotin 'no_call','cleanup' -or ($row.action -ceq 'no_call' -and $row.mask -cne '') -or
        ($row.action -ceq 'cleanup' -and $row.mask -cnotin '0xE7','0x87','0x07','0x03','0x01')) {
        throw 'Unexpected trial row'
    }
    foreach ($path in $appDir,$CliPath) {
        if ((Get-Item -LiteralPath $path -Force).Attributes -band [IO.FileAttributes]::ReparsePoint) {
            throw 'Unexpected link in trial input'
        }
    }
    if ((Get-MrSha256 $CliPath) -cne $CliSha256 -or (Get-MrPeHeader $CliPath).architecture -cne 'x64') {
        throw 'Trial image does not match the pinned build'
    }
    Copy-Item -LiteralPath $CliPath -Destination $cli
    [IO.File]::WriteAllText($marker, 'MemReduct.RustPreview.Profile.v1', [Text.Encoding]::ASCII)
    $lines = @('[memreduct]','AutoreductEnable=0','AutoreductIntervalEnable=0')
    if ($row.action -ceq 'cleanup') {
        $report.mask = [Convert]::ToInt32($row.mask.Substring(2),16)
        $lines += "ReductMask2=$($report.mask)"
    }
    [IO.File]::WriteAllLines($ini, $lines, [Text.Encoding]::ASCII)
    foreach ($path in $ini,$marker,$cli) {
        $held.Add([IO.File]::Open($path,[IO.FileMode]::Open,[IO.FileAccess]::Read,[IO.FileShare]::Read))
    }
    $report.profileBefore = Get-MrSha256 $ini
    Assert-TrialFiles
    if ($row.action -ceq 'cleanup') {
        $report.stage = 'dry-run'
        $bits = [ordered]@{workingSet=1;systemFileCache=2;modifiedFileCache=128;standbyPriority0List=4;registryCache=64;combineMemoryLists=32}
        $keys = @(foreach ($entry in $bits.GetEnumerator()) { if ($report.mask -band $entry.Value) { $entry.Key } })
        Invoke-TrialCommand $true
        $p = $report.plan
        if ($p.command -cne 'clean-plan' -or !$p.dryRun -or $p.requestedMask -ne 0 -or
            $p.configuredMask -ne $report.mask -or $p.effectiveMask -ne $report.mask -or
            $p.unknownBits -ne 0 -or $p.zeroMaskFallback -or ($p.regions -join ',') -cne ($keys -join ',')) {
            throw 'Actual dry-run does not match the assigned mask'
        }
        Assert-TrialFiles
    }

    $report.stage = 'warmup'
    Save-TrialReport
    Add-Type -Path $sourceFile -CompilerOptions '/optimize+'
    $meter = [MemReduct.Trials.Workload]::new()
    $meter.Prepare()
    if ($meter.Data.editorSha256 -cne '6caf33e528d4b33ac6ba617c192b17c98c584779532e5cc952b10912fd38dd07' -or
        $meter.Data.exportSha256 -cne '8a23a8cec87f4edbd7da1633302af9661882df45a6fc601bb33a584a668c60aa' -or
        $meter.Data.expectedChecksum -ne 1889934998558770902L) { throw 'Synthetic workload mismatch' }
    $report.stage = 'intervention'
    if ($row.action -ceq 'cleanup') {
        Invoke-TrialCommand $false
        $report.stage = 'validate-cleanup'
        Assert-TrialOutcome
    } else {
        # A control has no dry-run, child, fallback mask, status or volume probe.
        $meter.Control()
    }
    if (!$meter.Data.verified) { throw 'Editor or export integrity failure' }
    $report.stage = 'follow-up'
    $meter.FollowUp()
    $report.samples = $meter.Finish()
    $report.stage = 'validate'
    $report.profileAfter = Get-MrSha256 $ini
    Assert-TrialFiles
    if ($meter.SamplerError -or $meter.Data.activeProcessors -lt 1 -or
        $meter.Data.totalUs -lt $meter.CommandUs + $meter.Data.exportUs + $meter.Data.firstReturnUs -or
        ($row.action -ceq 'cleanup' -and $meter.CommandUs -le 0) -or
        ($row.action -ceq 'no_call' -and ($meter.CommandUs -ne 0 -or $null -ne $report.result -or $null -ne $report.plan))) {
        throw 'Incomplete or inconsistent trial'
    }
    $points = @{}
    foreach ($s in $report.samples) {
        if ($s.point -ne 'periodic') { $points[$s.point] = $s }
        if ($null -ne $s.error -or $s.fromEndUs -ne ($s.atUs - $meter.CommandUs)) {
            throw 'Missing or inconsistent physical memory observation'
        }
    }
    if ($points.before.atUs -gt 0 -or $points.after.fromEndUs -lt 0 -or
        $points.after30s.fromEndUs -lt 30000000 -or $points.after60s.fromEndUs -lt 60000000 -or
        $report.samples[0].atUs -gt -4000000) { throw 'Incomplete measurement window' }
    $report.stage = 'complete'
    $report.passed = $true
} catch {
    $report.failure = [ordered]@{type=$_.Exception.GetType().Name; line=$_.InvocationInfo.ScriptLineNumber}
    if ($null -ne $meter) { $report.samples = $meter.Finish() }
    throw "Trial $Trial failed during $($report.stage). No retry."
} finally {
    try { Save-TrialReport }
    finally {
        if ($null -ne $meter) { $meter.Dispose() }
        foreach ($file in $held) { $file.Dispose() }
    }
}
Write-Host "PASS trial $Trial, $($row.action), $($report.samples.Count) observations"
