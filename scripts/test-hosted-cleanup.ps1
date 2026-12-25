#Requires -Version 7.0
# A single push on a disposable, native GitHub-hosted job only. No local mode.
[CmdletBinding()]
param()
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$base = '7c00095f2f95394225682a85825195b908947176'
if (!$IsWindows -or $env:GITHUB_ACTIONS -cne 'true' -or
    $env:MR_HOST_TYPE -cne 'github-hosted' -or $env:RUNNER_OS -cne 'Windows' -or
    $env:GITHUB_REPOSITORY -cne 'MrRazull/memreduct' -or
    $env:GITHUB_REF -cne 'refs/heads/codex/rust-windows-preview' -or
    $env:GITHUB_EVENT_NAME -cne 'push' -or $env:GITHUB_RUN_ATTEMPT -cne '1' -or
    $env:MR_PUSH_BASE -cne $base -or $env:RUNNER_ARCH -cnotin 'X64','ARM64' -or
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
$arch = $env:RUNNER_ARCH.ToLowerInvariant()
$triple = Get-MrRustTarget $arch
$work = Join-Path $env:RUNNER_TEMP 'memreduct-hosted-once'
$null = New-Item -ItemType Directory -Path $work
$cli = Join-Path $work 'memreduct-rs.exe'
$gui = Join-Path $work 'memreduct-rs-gui.exe'
$probe = Join-Path $work 'hosted_cleanup.exe'
$source = Join-Path $env:RUNNER_TEMP 'memreduct-rs-build/cli/memreduct-rs.exe'
$guiSource = Join-Path $env:RUNNER_TEMP 'memreduct-rs-build/gui/memreduct-rs-gui.exe'
$cliHash = Get-MrSha256 $source
$guiHash = Get-MrSha256 $guiSource
Copy-Item -LiteralPath $source -Destination $cli
Copy-Item -LiteralPath $guiSource -Destination $gui
function Assert-CleanImages {
    if ((Get-MrSha256 $cli) -cne $cliHash -or (Get-MrSha256 $gui) -cne $guiHash) {
        throw 'Unexpected cleanup image'
    }
}
Assert-CleanImages
$target = Join-Path $work 'build'
Push-Location -LiteralPath (Join-Path $PSScriptRoot '../rust')
try {
    cargo build --locked --offline --release --lib --target $triple --target-dir $target
    if ($LASTEXITCODE) { throw 'Library build failed' }
    $options = @('--edition','2024','--target',$triple,'-C','panic=abort','-C','opt-level=3',
        '-C','lto=thin','-C','codegen-units=1','-D','warnings',
        '--extern',"memreduct_core=$target\$triple\release\libmemreduct_core.rlib",
        '-L',"dependency=$target\$triple\release\deps",'..\tests\hosted_cleanup.rs','-o',$probe)
    rustc @options
    if ($LASTEXITCODE) { throw 'Probe build failed' }
} finally { Pop-Location }
foreach ($path in $cli,$gui,$probe) {
    if ((Get-MrPeHeader $path).architecture -cne $arch) { throw 'Non-native image' }
}
$probeHash = Get-MrSha256 $probe

function Invoke-CheckedProcess([string]$File, [string[]]$Arguments) {
    Assert-CleanImages
    if ($File -ceq $probe -and (Get-MrSha256 $probe) -cne $probeHash) { throw 'Probe changed' }
    $psi = [Diagnostics.ProcessStartInfo]::new($File)
    $psi.WorkingDirectory = $work
    $psi.UseShellExecute = $false
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    if ($File -ceq $probe) { $psi.Environment['MEMREDUCT_DISPOSABLE_PROBE'] = 'volume-80' }
    foreach ($arg in $Arguments) { $psi.ArgumentList.Add($arg) }
    $child = [Diagnostics.Process]::Start($psi)
    try {
        $out = $child.StandardOutput.ReadToEndAsync()
        $err = $child.StandardError.ReadToEndAsync()
        if (!$child.WaitForExit(90000)) { $child.Kill($true); throw 'Timeout, no retry' }
        Assert-CleanImages
        if ($err.GetAwaiter().GetResult().Length) { throw 'Unexpected stderr' }
        $json = ConvertFrom-Json -InputObject $out.GetAwaiter().GetResult()
        if ($json -isnot [pscustomobject]) { throw 'Expected a JSON object' }
        [pscustomobject]@{ code=$child.ExitCode; body=$json }
    } finally { $child.Dispose() }
}

function Assert-BusyCheck($Check) {
    if ($Check.scope -cne 'sameSession' -or $Check.eventBefore -cne 'notPresent' -or
        $Check.eventHeld -cne 'busy' -or $Check.eventAfterRelease -cne 'notBusy' -or
        $Check.eventAfterDrop -cne 'notPresent' -or $Check.profileBlocked -isnot [bool] -or
        !$Check.profileBlocked -or $Check.privilegesUnchanged -isnot [bool] -or
        !$Check.privilegesUnchanged -or $Check.cases -isnot [array] -or $Check.cases.Length -ne 2) {
        throw 'Unexpected production cleanup lock state'
    }
    $names = 'memreduct-rs.exe','memreduct-rs-gui.exe'
    $expected = '{"command":"clean","success":false,"exitCode":1,"error":"cleanup_busy","message":"Cleanup skipped: another cleanup owns the global cleanup lock or its state could not be checked.","regions":[]}'
    for ($i=0; $i -lt $names.Length; $i++) {
        $case = $Check.cases[$i]
        if ($case.binary -cne $names[$i] -or $case.exitCode -isnot [long] -or $case.exitCode -ne 1 -or
            $case.stderrEmpty -isnot [bool] -or !$case.stderrEmpty -or $case.eventAfter -cne 'busy' -or
            (ConvertTo-Json -InputObject $case.result -Compress -Depth 5) -cne $expected) {
            throw 'Unexpected busy refusal'
        }
    }
    Write-Host 'PASS same-session Global lock, both EXEs returned cleanup_busy with exit 1 and zero regions'
}

function Get-ExpectedKeys([int]$Mask) {
    $regions = [ordered]@{
        workingSet=1;systemFileCache=2;modifiedFileCache=128;modifiedPageList=16
        standbyList=8;standbyPriority0List=4;registryCache=64;combineMemoryLists=32
    }
    foreach ($entry in $regions.GetEnumerator()) { if ($Mask -band $entry.Value) { $entry.Key } }
}

function Assert-VolumeInventory($Inventory, $Backend) {
    # No per-GUID events are available. An inference is valid only for a
    # stable, complete inventory and a successful flush of every volume.
    if ($Inventory.stable -isnot [bool] -or !$Inventory.stable -or
        $Inventory.matchedBackend -isnot [bool] -or !$Inventory.matchedBackend -or
        $Inventory.beforeCount -ne $Backend.seen -or $Inventory.afterCount -ne $Backend.seen -or
        $Backend.seen -ne $Backend.opened -or $Backend.seen -ne $Backend.flushed -or
        $Backend.openFailures -or $Backend.flushFailures -or $Backend.enumerationError -or
        $Backend.firstError -cne '0x00000000' -or $Backend.status -cne '0x00000000') {
        throw 'Cannot attribute aggregate results to a stable volume inventory'
    }
    $types = @()
    foreach ($row in $Inventory.byType) {
        if ($row.type -cnotin 'unknown','noRoot','removable','fixed','remote','cdrom','ramdisk' -or
            $row.type -cin $types -or $row.withLetter -lt 0 -or $row.withoutLetter -lt 0 -or
            ($row.withLetter + $row.withoutLetter) -le 0) { throw 'Invalid drive type counts' }
        $types += $row.type
    }
    $total = 0
    foreach ($column in 'withLetter','withoutLetter') {
        $group = $Inventory.$column
        $count = ($Inventory.byType | Measure-Object -Property $column -Sum).Sum
        $kinds = @($Inventory.byType | Where-Object { $_.$column -gt 0 }).Count
        if ($group.count -ne $count -or $group.driveTypes -ne $kinds) {
            throw 'Drive type totals do not match the letter classification'
        }
        if ($count -gt 0) {
            if ($group.inferredOpened -ne $count -or $group.inferredFlushed -ne $count) {
                throw 'Incomplete volume coverage'
            }
        } elseif ($null -ne $group.inferredOpened -or $null -ne $group.inferredFlushed) {
            throw 'Cannot claim coverage of an absent volume class'
        }
        $total += $count
        Write-Host "0x80 $column volumes=$count driveTypes=$kinds (inferred from stable snapshots and aggregate success)"
    }
    if ($total -ne $Backend.seen) { throw 'Inventory total does not match the backend' }
}

function Assert-Outcome($Result, [int]$Mask) {
    $r = $Result.body
    $keys = @(Get-ExpectedKeys $Mask)
    $zero = '0x00000000'
    if ($Result.code -notin 0,1 -or $r.exitCode -ne $Result.code -or
        $r.privilegesStatus -cne $zero -or $r.privilegesRestoreStatus -cne $zero -or
        $r.regionCount -ne $keys.Count -or $r.regions.Count -ne $keys.Count -or
        ($r.regions.key -join ',') -cne ($keys -join ',') -or $r.skippedCount -ne 0) {
        throw 'Privilege, region sequence or exit mismatch'
    }
    $failed = 0
    $first = $zero
    foreach ($region in $r.regions) {
        if ($region.attempted -ne $true -or $region.durationMs -lt 0 -or
            $region.status -cnotmatch '^0x[0-9A-F]{8}$' -or
            $region.succeeded -ne ([Convert]::ToUInt32($region.status.Substring(2),16) -lt 2147483648)) {
            throw 'Invalid raw region outcome'
        }
        if (!$region.succeeded) { if (!$failed) { $first = $region.status }; $failed++ }
    }
    if ($r.failedCount -ne $failed -or $r.succeededCount -ne ($keys.Count-$failed) -or
        $r.firstError -cne $first -or $r.success -ne ($failed -eq 0) -or
        $Result.code -ne [int]($failed -gt 0)) { throw 'Aggregate mismatch' }
    if ($Mask -band 128) {
        $v = $r.volumeFlush
        $op = $r.regions | Where-Object key -CEQ modifiedFileCache
        if ($v.seen -le 0 -or $v.seen -ne ($v.opened + $v.openFailures) -or
            $v.opened -ne ($v.flushed + $v.flushFailures) -or $v.enumerationError -ne 0 -or
            $op.status -cne $v.firstError -or $op.succeeded -ne ($v.flushed -eq $v.seen)) {
            throw 'Volume outcome mismatch'
        }
    } elseif ($r.PSObject.Properties['volumeFlush']) { throw 'Unexpected volume result' }
    if ($Mask -eq 128) {
        if (!$r.contractValid -or !$r.restored -or !$r.lockReleased -or !$r.memoryReadingsAvailable -or
            $r.mask -ne $Mask -or $r.arch -cne $env:RUNNER_ARCH -or
            ($r.before | ConvertTo-Json -Compress) -cne ($r.after | ConvertTo-Json -Compress)) {
            throw 'Probe did not verify privilege restoration'
        }
        Assert-BusyCheck $r.busyCheck
        Assert-VolumeInventory $r.volumeInventory $r.volumeFlush
    } elseif ($r.command -cne 'clean' -or $r.statsUpdated -or $r.PSObject.Properties['memoryReadings'] -or
        $r.bytesBefore -lt 0 -or $r.bytesAfter -lt 0 -or
        $r.bytesReleased -ne [Math]::Max([long]0,([long]$r.bytesBefore - [long]$r.bytesAfter))) {
        throw 'Invalid memory readings or unexpected profile write'
    }
}

$profileFile = Join-Path $work 'memreduct-rs-preview.ini'
[IO.File]::WriteAllText((Join-Path $work 'portable.dat'),'MemReduct.RustPreview.Profile.v1',[Text.Encoding]::ASCII)
foreach ($binary in $cli,$gui) {
    $status = Invoke-CheckedProcess $binary @('--status','--json')
    if ($status.code -or $status.body.elevated -isnot [bool] -or !$status.body.elevated) { throw 'No existing elevation' }
}
$report = [ordered]@{
    commit=$head; os=[Environment]::OSVersion.Version.ToString(); arch=$arch
    cli=$cliHash; gui=$guiHash; probe=$probeHash
    cases=[Collections.Generic.List[object]]::new()
    passed=$false
}
$negative = 0
try {
    # Probe first. No additional CLI operation is allowed without verified restoration.
    foreach ($mask in 128,231,131,255,1,2,16,8,4,64,32) {
        $flag = if ($mask -eq 255) { '--clean:full' } else { '--clean' }
        $configured = if ($mask -eq 255) { 131 } else { $mask }
        $ini = @('[memreduct]','AutoreductEnable=0','AutoreductIntervalEnable=0')
        if ($mask -ne 231) { $ini += "ReductMask2=$configured" }
        [IO.File]::WriteAllLines($profileFile,$ini,[Text.Encoding]::ASCII)
        $before = Get-MrSha256 $profileFile
        $plan = Invoke-CheckedProcess $cli @($flag,'--json','--dry-run')
        $p = $plan.body
        $request = if ($mask -eq 255) { 255 } else { 0 }
        if ($plan.code -or $p.command -cne 'clean-plan' -or $p.dryRun -ne $true -or
            $p.requestedMask -ne $request -or $p.effectiveMask -ne $mask -or $p.unknownBits -ne 0 -or
            $p.configuredMask -ne $configured -or $p.zeroMaskFallback -or
            ($p.regions -join ',') -cne ((Get-ExpectedKeys $mask) -join ',') -or
            (Get-MrSha256 $profileFile) -cne $before) { throw "Unexpected dry run for $mask" }
        $result = if ($mask -eq 128) { Invoke-CheckedProcess $probe @() }
                  else { Invoke-CheckedProcess $cli @($flag,'--json') }
        $report.cases.Add([ordered]@{ mask=$mask; plan=$p; code=$result.code; result=$result.body })
        Write-Host ('mask {0:X2} exit {1}' -f $mask,$result.code)
        Assert-Outcome $result $mask
        if ((Get-MrSha256 $profileFile) -cne $before) { throw 'CLI changed profile' }
        if ($result.code -ne 0) { $negative++ }
    }
    if ($negative -or $report.cases.Count -ne 11) { throw "$negative cleanup cases reported failures" }
    $report.passed = $true
} finally {
    $report | ConvertTo-Json -Depth 10 | Set-Content -LiteralPath (Join-Path $work 'cleanup.json') -Encoding utf8NoBOM
}
