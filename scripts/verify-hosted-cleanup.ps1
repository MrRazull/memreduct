#Requires -Version 7.0
<#
  Offline consistency check of a successful cleanup.json against the native
  pe-report.json and a caller-supplied commit. Never invokes the application.
  The two pre-inventory reports require -AllowLegacy and exact archived bytes.
  This does not authenticate the provenance of the supplied CI artifacts.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Path,
    [Parameter(Mandatory)][string]$PeReportPath,
    [Parameter(Mandatory)][ValidateSet('x64','arm64')][string]$Architecture,
    [Parameter(Mandatory)][ValidatePattern('\A[0-9a-f]{40}\z')][string]$ExpectedCommit,
    [switch]$AllowLegacy
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$arch = $Architecture.ToLowerInvariant()
$zero = '0x00000000'

# Keep exact key spelling and array shape. Neither duplicate keys nor numbers
# rounded by conversion through floating point are acceptable as evidence.
function ConvertFrom-ReportElement([System.Text.Json.JsonElement]$Element) {
    switch ($Element.ValueKind) {
        'Object' {
            $map = [hashtable]::new([StringComparer]::Ordinal)
            foreach ($item in $Element.EnumerateObject()) {
                if ($map.ContainsKey($item.Name)) { throw 'Duplicate JSON property' }
                $map.Add($item.Name, (ConvertFrom-ReportElement $item.Value))
            }
            return $map
        }
        'Array' {
            $values = [Collections.Generic.List[object]]::new()
            foreach ($item in $Element.EnumerateArray()) { $values.Add((ConvertFrom-ReportElement $item)) }
            return ,$values.ToArray()
        }
        'Number' { return $Element.GetUInt64() }
        'String' { return $Element.GetString() }
        'True'   { return $true }
        'False'  { return $false }
        'Null'   { return $null }
        default  { throw 'Unknown JSON token' }
    }
}

function Read-Report([string]$File) {
    $bytes = [IO.File]::ReadAllBytes((Convert-Path -LiteralPath $File))
    $hash = [Security.Cryptography.SHA256]::Create()
    try { $digest = [BitConverter]::ToString($hash.ComputeHash($bytes)).Replace('-','').ToLowerInvariant() }
    finally { $hash.Dispose() }
    $doc = [System.Text.Json.JsonDocument]::Parse([ReadOnlyMemory[byte]]::new($bytes))
    try { return @{ sha256=$digest; data=(ConvertFrom-ReportElement $doc.RootElement) } }
    finally { $doc.Dispose() }
}

function Assert-Value($Value, $Expected, [string]$Field) {
    if ($null -eq $Expected) {
        $ok = $null -eq $Value
    } elseif ($Expected -is [string]) {
        $ok = $Value -is [string] -and $Expected.Equals($Value, [StringComparison]::Ordinal)
    } elseif ($Expected -is [bool]) {
        $ok = $Value -is [bool] -and $Value -eq $Expected
    } else {
        $ok = $Value -is [uint64] -and $Value -eq $Expected
    }
    if (!$ok) { throw "Invalid $Field" }
}

# All scalar constants and all variable fields must be accounted for.
function Assert-Fields($Object, [string]$Label, [hashtable]$Fixed, [string[]]$Other = @()) {
    if ($Object -isnot [hashtable] -or $Object.psbase.Count -ne ($Fixed.psbase.Count + $Other.Count)) {
        throw "Unexpected fields in $Label"
    }
    foreach ($key in @($Fixed.Keys) + $Other) {
        if (!$Object.ContainsKey($key)) { throw "Missing $Label.$key" }
        if ($Fixed.ContainsKey($key)) { Assert-Value $Object[$key] $Fixed[$key] "$Label.$key" }
    }
}

function Assert-Array($Value, [int]$Length, [string]$Label) {
    if ($Value -isnot [array] -or $Value.Length -ne $Length) { throw "Invalid $Label array" }
}

function Assert-BusyRefusals($Check) {
    Assert-Fields $Check 'busyCheck' @{
        scope='sameSession'; eventBefore='notPresent'; eventHeld='busy'
        eventAfterRelease='notBusy'; eventAfterDrop='notPresent'
        profileBlocked=$true; privilegesUnchanged=$true
    } 'cases'
    $names = 'memreduct-rs.exe','memreduct-rs-gui.exe'
    Assert-Array $Check.cases $names.Length 'busy cases'
    for ($i=0; $i -lt $names.Length; $i++) {
        $child = $Check.cases[$i]
        Assert-Fields $child "busy child $i" @{
            binary=$names[$i]; exitCode=1; stderrEmpty=$true; eventAfter='busy'
        } 'result'
        Assert-Fields $child.result "busy result $i" @{
            command='clean'; success=$false; exitCode=1; error='cleanup_busy'
            message='Cleanup skipped: another cleanup owns the global cleanup lock or its state could not be checked.'
        } 'regions'
        Assert-Array $child.result.regions 0 'busy regions'
    }
}

function Assert-Inventory($Inventory, $Seen) {
    Assert-Fields $Inventory 'volumeInventory' @{
        beforeCount=$Seen; afterCount=$Seen; stable=$true; matchedBackend=$true
    } 'byType','withLetter','withoutLetter'
    $types = [Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
    $allowed = [string[]]@('unknown','noRoot','removable','fixed','remote','cdrom','ramdisk')
    if ($Inventory.byType -isnot [array] -or $Inventory.byType.Length -notin 1..7) {
        throw 'Invalid drive type list'
    }
    foreach ($row in $Inventory.byType) {
        Assert-Fields $row 'byType' @{} 'type','withLetter','withoutLetter'
        if ($row.type -isnot [string] -or !$allowed.Contains($row.type) -or !$types.Add($row.type) -or
            $row.withLetter -isnot [uint64] -or $row.withoutLetter -isnot [uint64] -or
            $row.withLetter -gt $Seen -or $row.withoutLetter -gt $Seen -or
            ($row.withLetter + $row.withoutLetter) -eq 0) { throw 'Invalid drive type counts' }
    }
    $total = 0L
    foreach ($column in 'withLetter','withoutLetter') {
        $count = 0L
        $kinds = 0
        foreach ($row in $Inventory.byType) {
            $count += $row[$column]
            if ($row[$column] -gt 0) { $kinds++ }
        }
        $inferred = if ($count) { $count } else { $null }
        Assert-Fields $Inventory[$column] $column @{
            count=$count; driveTypes=$kinds; inferredOpened=$inferred; inferredFlushed=$inferred
        }
        $total += $count
    }
    if ($total -ne $Seen) { throw 'Inventory total does not match the backend' }
}

$cleanup = Read-Report $Path
$pe = Read-Report $PeReportPath
$report = $cleanup.data
$masks = 128,231,131,255,1,2,16,8,4,64,32
$bits = [ordered]@{
    workingSet=1; systemFileCache=2; modifiedFileCache=128; modifiedPageList=16
    standbyList=8; standbyPriority0List=4; registryCache=64; combineMemoryLists=32
}
$legacy = $ExpectedCommit -ieq '5e59aceecc1cecfdc2d28df32a2faaa276c7cb29'
$digests = @('cli','probe')
if (!$legacy) { $digests += 'gui' }
Assert-Fields $report 'cleanup' @{
    commit=$ExpectedCommit.ToLowerInvariant(); arch=$arch; passed=$true
} ($digests + @('os','cases'))
foreach ($key in $digests) {
    if ($report[$key] -isnot [string] -or $report[$key] -cnotmatch '\A[a-f0-9]{64}\z') {
        throw "Invalid $key SHA-256"
    }
}
if ($report.os -isnot [string] -or $report.os -cnotmatch '\A10\.0\.[0-9]+\.0\z') { throw 'Invalid Windows version' }
$machine = if ($arch -ceq 'x64') { '0x8664' } else { '0xAA64' }
$hostArch = if ($arch -ceq 'x64') { 'X64' } else { 'Arm64' }
Assert-Fields $pe.data 'PE report' @{
    schema='memreduct-rust-pe/1'; architecture=$arch; hostArchitecture=$hostArch
} 'images'
Assert-Array $pe.data.images 2 'PE images'
$components = 'cli','gui'
for ($i=0; $i -lt $components.Count; $i++) {
    $image = $pe.data.images[$i]
    if ($image -isnot [hashtable] -or $image.pe -isnot [hashtable]) { throw 'Malformed PE image' }
    Assert-Value $image.component $components[$i] 'PE component'
    Assert-Value $image.pe.architecture $arch 'PE architecture'
    Assert-Value $image.pe.machine $machine 'PE machine'
}
Assert-Value $pe.data.images[0].sha256 $report.cli 'CLI digest in PE report'
if (!$legacy) {
    Assert-Value $pe.data.images[1].sha256 $report.gui 'GUI digest in PE report'
    if ($report.gui -ceq $report.cli) { throw 'Expected distinct CLI and GUI images' }
}
if ($legacy) {
    $archive = @{
        x64='a7deabc04c659848de9e84bbafe60e33e6dac2689ada24f15862cd3ce55f80da'
        arm64='110b37836c84bc8edae7fe5fe5866894cf6d7cbbde49ebdb85a0ebcdddb93330'
    }
    if (!$AllowLegacy -or $cleanup.sha256 -cne $archive[$arch]) { throw 'Expected an explicitly allowed, unmodified archive' }
}
Assert-Array $report.cases $masks.Length 'cases'
$regions = 0
$flushCases = 0
$inventory = $null
for ($index=0; $index -lt $masks.Length; $index++) {
    $mask = $masks[$index]
    $case = $report.cases[$index]
    $label = 'mask 0x{0:X2}' -f $mask
    $keys = @(foreach ($entry in $bits.GetEnumerator()) { if ($mask -band $entry.Value) { $entry.Key } })
    Assert-Fields $case $label @{ mask=$mask; code=0 } 'plan','result'
    $request = if ($mask -eq 255) { 255 } else { 0 }
    $configured = if ($mask -eq 255) { 131 } else { $mask }
    Assert-Fields $case.plan "$label plan" @{
        command='clean-plan'; dryRun=$true; requestedMask=$request; configuredMask=$configured
        effectiveMask=$mask; unknownBits=0; zeroMaskFallback=$false
    } 'regions'
    Assert-Array $case.plan.regions $keys.Length "$label planned regions"
    $result = $case.result
    $fixed = @{
        success=$true; exitCode=0; privilegesStatus=$zero; privilegesRestoreStatus=$zero; firstError=$zero
        regionCount=$keys.Length; succeededCount=$keys.Length; failedCount=0; skippedCount=0
    }
    $other = @('regions')
    if ($mask -band 128) { $other += 'volumeFlush' }
    if ($mask -eq 128) {
        $fixed += @{
            mask=128; arch=$arch.ToUpperInvariant(); restored=$true; contractValid=$true
            lockReleased=$true; memoryReadingsAvailable=$true
        }
        $other += 'before','after'
        if (!$legacy) { $other += 'volumeInventory','busyCheck' }
    } else {
        $fixed += @{ command='clean'; statsUpdated=$false }
        $other += 'bytesBefore','bytesAfter','bytesReleased'
    }
    Assert-Fields $result "$label result" $fixed $other
    Assert-Array $result.regions $keys.Length "$label completed regions"
    for ($i=0; $i -lt $keys.Length; $i++) {
        Assert-Value $case.plan.regions[$i] $keys[$i] "$label planned region $i"
        $region = $result.regions[$i]
        Assert-Fields $region "$label region $i" @{
            key=$keys[$i]; attempted=$true; succeeded=$true; status=$zero
        } 'durationMs'
        if ($region.durationMs -isnot [uint64]) { throw "Invalid $label duration" }
        $regions++
    }
    if ($mask -band 128) {
        $v = $result.volumeFlush
        if ($v.seen -isnot [uint64] -or !$v.seen -or $v.seen -gt [uint32]::MaxValue) {
            throw "Invalid $label volume count"
        }
        $expected = @{
            opened=$v.seen; flushed=$v.seen; openFailures=0; flushFailures=0
            enumerationError=0; firstError=$zero
        }
        if ($mask -eq 128) { $expected.status = $zero }
        Assert-Fields $v "$label volumeFlush" $expected 'seen'
        $flushCases++
    }
    if ($mask -eq 128) {
        $privileges = 'SeProfileSingleProcessPrivilege','SeIncreaseQuotaPrivilege'
        foreach ($name in 'before','after') { Assert-Fields $result[$name] $name @{} $privileges }
        foreach ($name in $privileges) {
            $state = $result.before[$name]
            if ($state -isnot [string] -or $state -cnotmatch '\A(enabled|disabled)\z') { throw "Missing $name" }
            Assert-Value $result.after[$name] $state "restored $name"
        }
        if (!$legacy) {
            Assert-BusyRefusals $result.busyCheck
            $inventory = $result.volumeInventory
            Assert-Inventory $inventory $v.seen
        }
    } else {
        if ($result.bytesBefore -isnot [uint64] -or $result.bytesAfter -isnot [uint64]) {
            throw "Invalid $label memory readings"
        }
        $released = [Math]::Max([decimal]0, ([decimal]$result.bytesBefore - [decimal]$result.bytesAfter))
        Assert-Value $result.bytesReleased $released "$label bytesReleased"
    }
}
$probe = $report.cases[0].result
[pscustomobject]@{
    arch=$arch; os=$report.os; commit=$report.commit; cli=$report.cli; gui=$report['gui']; probe=$report.probe
    cleanupSha256=$cleanup.sha256; peReportSha256=$pe.sha256
    cases=$masks.Length; regions=$regions; flushCases=$flushCases
    probePrivileges=$probe.before; probeFlushed=$probe.volumeFlush.flushed; probeDurationMs=$probe.regions[0].durationMs
    inventory=$inventory; busyCheck=$probe['busyCheck']
    bothClassesObserved=(!$legacy -and $inventory.withLetter.count -gt 0 -and $inventory.withoutLetter.count -gt 0)
}
