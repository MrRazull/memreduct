#Requires -Version 7.0
<#
.SYNOPSIS
    Check system commit on native Windows x64 or ARM64 against the SDK,
    PDH memory counters and the process view with and without a commit limit.
.DESCRIPTION
    Builds only a tiny reference probe in a fresh TEMP folder. The 256 MiB
    limit belongs to the second child. No existing process, token, registry
    entry, user profile or installed application is modified. Use inherited
    native developer tools on ARM64. Collect PDH between two SDK readings.
    A restricted inherited job yields an explicit blocked row, never a zero
    or an attempt to escape that job. The JSON omits paths and process IDs.
#>
[CmdletBinding()]
param(
    [string]$ToolchainRoot = (Join-Path $env:LOCALAPPDATA 'MemReductToolchain'),
    [string]$ReportPath,
    [switch]$UseInheritedToolchain
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$architecture = [Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString().ToLowerInvariant()
if ($architecture -notin @('x64','arm64') -or
    [Runtime.InteropServices.RuntimeInformation]::ProcessArchitecture.ToString() -ine $architecture) {
    throw 'Native x64 or ARM64 pwsh is required.'
}
if ($architecture -eq 'arm64' -and !$UseInheritedToolchain) {
    throw 'Use -UseInheritedToolchain from a native ARM64 MSVC developer environment.'
}
. (Join-Path $PSScriptRoot 'memreduct-paths.ps1')
$temp = Get-MrCanonicalPath ([IO.Path]::GetTempPath())
$work = Join-Path $temp ('memreduct-commit-' + [guid]::NewGuid().ToString('N'))
if ($ReportPath) {
    $output = Get-MrCanonicalPath $ReportPath
    $allowed = Test-MrChildPath $output $temp
    if (!$allowed -and $env:RUNNER_TEMP) {
        $allowed = Test-MrChildPath $output (Get-MrCanonicalPath $env:RUNNER_TEMP)
    }
    if (!$allowed -or (Test-Path -LiteralPath $output) -or
        !(Test-Path -LiteralPath (Split-Path -Parent $output) -PathType Container) -or
        [IO.Path]::GetExtension($output) -ine '.json' -or
        [IO.Path]::GetFileName($output).Contains(':')) {
        throw 'ReportPath must name a new JSON file in an existing TEMP or RUNNER_TEMP directory.'
    }
} else {
    $output = Join-Path $work 'commit-comparison.json'
}
New-Item -ItemType Directory -Path $work | Out-Null
$source = Join-Path (Split-Path -Parent $PSScriptRoot) 'tests/monitoring_commit.c'
$probe = Join-Path $work 'monitoring_commit.exe'
$object = Join-Path $work 'monitoring_commit.obj'
. (Join-Path $PSScriptRoot 'rust-env.ps1') -Architecture $architecture -ToolchainRoot $ToolchainRoot -UseInheritedToolchain:$UseInheritedToolchain
$toolchain = Get-RustEnvInfo
& $toolchain.ClExe /nologo /std:clatest /W4 /WX /O2 /MT /utf-8 /DUNICODE /D_UNICODE "/Fo$object" "/Fe$probe" $source pdh.lib /link /SUBSYSTEM:CONSOLE
if ($LASTEXITCODE -ne 0) { throw 'SDK comparison probe did not build.' }

$rows = foreach ($limited in @($false, $true)) {
    $json = if ($limited) { & $probe --limited } else { & $probe }
    if ($LASTEXITCODE -ne 0) { throw "Commit comparison failed (limited=$limited)." }
    $row = $json | ConvertFrom-Json
    if ($row.architecture -ine $architecture) { throw 'Unexpected probe architecture.' }
    $row | Add-Member -NotePropertyName mode -NotePropertyValue $(if ($limited) { 'limited' } else { 'baseline' })
    if ($row.status -eq 'blocked' -and $row.inheritedJob) {
        $row
        continue
    }
    $expectedCap = if ($limited) { 256MB } else { 0 }
    if ($row.status -ne 'measured' -or $row.processCapBytes -ne $expectedCap) {
        throw 'Unverified probe job mode.'
    }
    if ($row.headroom -ne ($row.limit - $row.used) -or $row.limit -le 0 -or $row.pdhLimit -le 0) {
        throw 'Invalid system commit result.'
    }
    # Charge is volatile. Log the difference rather than requiring exact
    # agreement between non-atomic measurements or equating either to RAM.
    $row | Add-Member -NotePropertyName pdhUsedMinusSystemBytes -NotePropertyValue ($row.pdhUsed - $row.used)
    $row | Add-Member -NotePropertyName stableLimit -NotePropertyValue ($row.limitBefore -eq $row.limit)
    $row | Add-Member -NotePropertyName pdhLimitMatches -NotePropertyValue ($row.pdhLimit -eq $row.limit)
    $row | Add-Member -NotePropertyName processLimitDiffers -NotePropertyValue ($row.processLimit -ne $row.limit)
    $row
}
$measured = @($rows | Where-Object { $_.status -eq 'measured' })
$status = if (@($measured | Where-Object { $_.stableLimit -and !$_.pdhLimitMatches }).Count) {
    'failed'
} elseif (!$measured.Count) { 'blocked' }
elseif ($measured.Count -ne 2) { 'partial' }
elseif (@($measured | Where-Object { !$_.stableLimit }).Count) { 'inconclusive' }
else { 'passed' }
$report = [ordered]@{
    schema = 'memreduct-commit-reference/1'
    status = $status
    capturedUtc = [DateTime]::UtcNow.ToString('o')
    windows = [Environment]::OSVersion.Version.ToString()
    probeSha256 = (Get-FileHash -LiteralPath $probe -Algorithm SHA256).Hash
    sourceSha256 = (Get-FileHash -LiteralPath $source -Algorithm SHA256).Hash
    rows = @($rows)
} | ConvertTo-Json -Depth 4
$stream = [IO.File]::Open($output, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None)
try {
    $bytes = [Text.Encoding]::UTF8.GetBytes($report)
    $stream.Write($bytes, 0, $bytes.Length)
} finally { $stream.Dispose() }
Write-Host "[commit] $status ($($measured.Count)/2) $output"
$rows
if ($status -eq 'failed') { throw 'Stable SDK limit disagrees with PDH. Inspect the saved readings.' }
if ($status -ne 'passed') { Write-Warning "Commit comparison $status. Inspect per-mode evidence." }
