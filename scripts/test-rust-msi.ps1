#Requires -Version 7.0
<#
    Offline MSI self-test. No msiexec, installed product lookup or payload execution.
    Fixtures are private copies under TEMP. Uses the caller's independent ZIP pins.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)][ValidateSet('x64','arm64')][string]$Architecture,
    [Parameter(Mandatory)][string]$PackagePath,
    [Parameter(Mandatory)][string]$PackageSha256,
    [Parameter(Mandatory)][string]$SourceSha256
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'memreduct-paths.ps1')
$builder = Join-Path $PSScriptRoot 'package-rust-msi.ps1'
$tempRoot = Get-MrCanonicalPath ([IO.Path]::GetTempPath())
$root = Join-Path $tempRoot ('memreduct-rs-msi-test-' + [guid]::NewGuid().ToString('N'))
$inputPair = @{
    Architecture=$Architecture; PackagePath=(Get-MrCanonicalPath $PackagePath)
    PackageSha256=$PackageSha256; SourceSha256=$SourceSha256
}
$rejected = [Collections.Generic.List[string]]::new()

function Assert-MrRejected([string]$Case, [hashtable]$Options, [string]$Expected) {
    $message = ''
    try { $null = & $builder @Options } catch { $message = $_.Exception.Message }
    if (!$message.Contains($Expected)) { throw "Expected $Case rejection '$Expected', got '$message'" }
    $rejected.Add($Case)
    Write-Host "PASS rejected $Case"
}

function Assert-MrMarkerSchema($Receipt) {
    # Inspect the actual MSI independently of the layout builder. No HKCU
    # access. Check the registry KeyPath requirements of ICE38 and ICE43,
    # including the owner of the non-advertised .lnk.
    $key = 'Software\MemReductRustPreview-' + $Receipt.productCode.Trim('{}')
    if ($Receipt.markerKey -cne $key) { throw 'Unexpected marker path' }
    $db = [MemReduct.Preview.Database]::new($Receipt.msiPath,$false)
    try {
        $components = $db.ReadRows('SELECT `Component`,`Attributes`,`KeyPath` FROM `Component`')
        $registry = $db.ReadRows('SELECT `Registry`,`Root`,`Key`,`Name`,`Value`,`Component_` FROM `Registry`')
        $locators = $db.ReadRows('SELECT `Signature_`,`Root`,`Key`,`Name`,`Type` FROM `RegLocator`')
        $search = $db.ReadRows('SELECT `Property`,`Signature_` FROM `AppSearch`')
        $links = $db.ReadRows('SELECT `Component_`,`Target` FROM `Shortcut`')
        $tables = $db.ReadRows('SELECT `Name` FROM `_Tables`')
        $actions = $db.ReadRows('SELECT `Action`,`Sequence` FROM `InstallExecuteSequence`')
        $conditions = $db.ReadRows('SELECT `Condition` FROM `LaunchCondition`')
    } finally { $db.Dispose() }
    if ($components.Length -ne 5 -or $registry.Length -ne 5 -or $locators.Length -ne 6 -or
        $links.Length -ne 1 -or $links[0][0] -cne 'gui' -or $links[0][1] -cne '[#gui]' -or
        @($tables | Where-Object { $_[0] -in 'RemoveRegistry','CustomAction' }).Count -or
        @($actions | Where-Object { $_[0] -ceq 'RemoveRegistryValues' -and $_[1] -eq '2600' }).Count -ne 1 -or
        @($actions | Where-Object { $_[0] -ceq 'WriteRegistryValues' -and $_[1] -eq '5000' }).Count -ne 1) {
        throw 'Unexpected MSI marker schema, shortcut or registry action'
    }
    $properties = foreach ($id in 'default','cli','gui','lang','license','portable') {
        $name = if ($id -ne 'default') { $id } else { '' }
        $prop = 'MRKEY' + $id.ToUpperInvariant()
        if (@($locators | Where-Object {
                $_[0] -ceq "Existing_$id" -and $_[1] -eq '1' -and $_[2] -ceq $key -and
                $_[3] -ceq $name -and $_[4] -eq '18'
            }).Count -ne 1 -or @($search | Where-Object {
                $_[0] -ceq $prop -and $_[1] -ceq "Existing_$id"
            }).Count -ne 1) {
            throw "Missing HKCU collision check for $id"
        }
        if ($name -and (@($components | Where-Object {
                $_[0] -ceq $id -and $_[1] -eq '260' -and $_[2] -ceq "Marker_$id"
            }).Count -ne 1 -or @($registry | Where-Object {
                $_[0] -ceq "Marker_$id" -and $_[1] -eq '1' -and $_[2] -ceq $key -and
                $_[3] -ceq $id -and $_[4] -ceq '#1' -and $_[5] -ceq $id
            }).Count -ne 1)) {
            throw "Invalid HKCU component KeyPath for $id"
        }
        $prop
    }
    $expected = "Installed OR NOT ($($properties -join ' OR '))"
    if (@($conditions | Where-Object { $_[0] -ceq $expected }).Count -ne 1) {
        throw 'Missing registry collision launch condition'
    }
    Write-Host 'PASS five HKCU DWORD KeyPaths, GUI link ownership and six collision searches'
}

$null = New-Item -ItemType Directory -Path $root
try {
    $out = Join-Path $root 'unsigned preview'
    $baseline = & $builder @inputPair -OutputDirectory $out -PassThru
    $verify = $inputPair + @{ VerifyOnly=$true; MsiPath=$baseline.msiPath; MsiSha256=$baseline.msiSha256 }
    $check = & $builder @verify -PassThru
    if ($check.msiSha256 -cne $baseline.msiSha256 -or $check.signed -or $check.productionReady -or
        $check.files.Count -ne 5 -or $check.architecture -ine $Architecture -or $check.autoUpdate) {
        throw 'Unexpected MSI verification receipt'
    }
    Assert-MrMarkerSchema $check

    $rejectOutput = Join-Path $root 'must-not-exist'
    $build = $inputPair + @{ OutputDirectory=$rejectOutput }
    foreach ($case in 'PackageSha256','SourceSha256','MsiSha256') {
        $test = $verify.Clone()
        $test[$case] = '0' * 64
        $label = @{ PackageSha256='Application ZIP'; SourceSha256='Source ZIP'; MsiSha256='MSI' }[$case]
        Assert-MrRejected $case $test "$label SHA-256 mismatch"
    }
    $test = $build.Clone()
    $test.Architecture = if ($Architecture -eq 'x64') { 'arm64' } else { 'x64' }
    Assert-MrRejected 'wrong architecture' $test 'does not match requested architecture'
    $test = $build.Clone()
    $test.OutputDirectory = $out
    Assert-MrRejected 'existing output directory' $test 'new directory under TEMP'
    $test.OutputDirectory = $tempRoot
    Assert-MrRejected 'TEMP root as output' $test 'new directory under TEMP'

    $copy = Join-Path $root (Split-Path -Leaf $inputPair.PackagePath)
    $source = $copy -replace '\.zip$','-source.zip'
    [IO.File]::Copy($inputPair.PackagePath,$copy)
    [IO.File]::Copy(($inputPair.PackagePath -replace '\.zip$','-source.zip'),$source)
    [IO.File]::AppendAllText($source,'changed')
    $test = $build.Clone()
    $test.PackagePath = $copy
    $test.SourceSha256 = (Get-FileHash -LiteralPath $source).Hash
    Assert-MrRejected 'changed source with regenerated pin' $test 'Source archive hash mismatch'
    if (Test-Path -LiteralPath $rejectOutput) { throw 'Failure produced an MSI output directory' }

    # Even granting the caller an updated MSI hash must not permit alternate
    # installation paths, actions, metadata or a replacement cabinet.
    foreach ($needle in 'LocalAppDataFolder','InstallFiles','Preview contributors','MSCF','[#gui]','ProgramMenuFolder',
        'MemReductRustPreview-','Marker_gui','WriteRegistryValues','RemoveRegistryValues','Existing_default') {
        $bytes = [IO.File]::ReadAllBytes($baseline.msiPath)
        $offset = [Text.Encoding]::ASCII.GetString($bytes).IndexOf($needle,[StringComparison]::Ordinal)
        if ($offset -lt 0) { throw "Fixture marker missing $needle" }
        $bytes[$offset] = $bytes[$offset] -bxor 1
        $copy = Join-Path $root "$needle.msi"
        [IO.File]::WriteAllBytes($copy,$bytes)
        $test = $verify.Clone()
        $test.MsiPath = $copy
        $test.MsiSha256 = (Get-FileHash -LiteralPath $copy).Hash
        Assert-MrRejected "regenerated MSI pin with altered $needle" $test 'differs from reproducible unsigned preview'
    }
    Write-Host "MSI SELF-TEST PASSED $Architecture SHA-256 $($baseline.msiSha256), $($rejected.Count) expected rejections"
} finally {
    if ((Get-MrCanonicalPath $root) -ceq $root -and (Test-MrChildPath $root $tempRoot) -and
        (Split-Path -Leaf $root) -cmatch '^memreduct-rs-msi-test-[a-f0-9]{32}$') {
        Remove-Item -LiteralPath $root -Recurse -Force
    }
}
