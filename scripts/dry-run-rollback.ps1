#Requires -Version 7.0
<#
.SYNOPSIS
    Exercises file-layout cutover and rollback in an isolated TEMP directory.

.DESCRIPTION
    Seeds the mock installed tree from an existing C reference, backs it up,
    switches to the app directory of a verified Rust package and restores the
    C payload and INI. Checks hashes and paths without running either executable.
    Use -OldPortablePath with an extracted C portable payload, -ProfilePath with
    a separate INI copy and -PackagePath with the Rust ZIP to also rehearse
    recovery after interruption between the two cutover directory moves.
#>
[CmdletBinding(DefaultParameterSetName = 'Legacy')]
param(
    [string]$Root = (Join-Path $env:TEMP 'memreduct-rs-rollback-dryrun'),
    [Parameter(ParameterSetName = 'Legacy')][string]$OldExe = '',
    [Parameter(Mandatory, ParameterSetName = 'Portable')][string]$OldPortablePath,
    [Parameter(Mandatory, ParameterSetName = 'Portable')][string]$ProfilePath,
    [Parameter(Mandatory)][string]$PackagePath,
    [string]$ReportPath = ''
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'memreduct-paths.ps1')
. (Join-Path $PSScriptRoot 'rust-preview-artifacts.ps1')

$temp = Get-MrCanonicalPath ([IO.Path]::GetTempPath())
$rootFull = Get-MrCanonicalPath $Root
if (-not (Test-MrChildPath -Path $rootFull -Root $temp)) { throw "Root must be under OS temp: $rootFull" }

$portable = $PSCmdlet.ParameterSetName -eq 'Portable'
if ($portable) {
    $oldPortable = Get-MrCanonicalPath $OldPortablePath
    if (-not (Test-Path -LiteralPath $oldPortable -PathType Container)) {
        throw '-OldPortablePath must name an extracted C portable directory'
    }
    $old = Join-Path $oldPortable 'memreduct.exe'
    $profile = Get-MrCanonicalPath $ProfilePath
    if (-not (Test-Path -LiteralPath $profile -PathType Leaf)) { throw "Profile copy is missing: $profile" }
}
else {
    if ([string]::IsNullOrWhiteSpace($OldExe)) { throw '-OldExe must name an existing C reference exe' }
    $old = Get-MrCanonicalPath $OldExe
}
if (-not (Test-Path -LiteralPath $old -PathType Leaf)) { throw "Input file is missing: $old" }
$architecture = (Get-MrPeHeader $old).architecture
$packageInput = Get-MrCanonicalPath $PackagePath
if ($portable -and (-not (Test-Path -LiteralPath $packageInput -PathType Leaf) -or
    -not $packageInput.EndsWith('.zip', [StringComparison]::OrdinalIgnoreCase))) {
    throw 'The portable rehearsal requires the Rust distribution ZIP'
}
if (-not $portable -and -not (Test-Path -LiteralPath $packageInput -PathType Container)) {
    throw '-PackagePath must point to a preview staging directory'
}
$packageHash = if ($portable) { Get-MrSha256 $packageInput }
$case = Join-Path $rootFull ('case-' + [guid]::NewGuid().ToString('N'))
if (Test-Path -LiteralPath $case) { throw "Case already exists: $case" }
if (-not $ReportPath) { $ReportPath = Join-Path $case 'rollback-dryrun-report.json' }
$reportFull = Get-MrCanonicalPath $ReportPath
if (-not (Test-MrChildPath -Path $reportFull -Root $temp) -or (Test-Path -LiteralPath $reportFull)) {
    throw "ReportPath must name a new file under OS temp: $reportFull"
}
if ($portable -and -not (Test-MrChildPath -Path $reportFull -Root $rootFull)) {
    throw 'ReportPath must be under Root for a portable rehearsal'
}

$savedTemp = $env:TEMP
$savedTmp = $env:TMP
try {
    if ($portable) {
        New-Item -ItemType Directory -Path $case | Out-Null
        if ((Get-MrCanonicalPath $case) -cne $case) { throw 'Rollback case path changed' }
        # Keep the existing verifier's temporary extraction inside this case.
        $env:TEMP = $case
        $env:TMP = $case
    }
    $package = & (Join-Path $PSScriptRoot 'package-rust-preview.ps1') -VerifyOnly -PackagePath $packageInput -Architecture $architecture -PassThru
    if ($LASTEXITCODE -ne 0) { throw 'Preview package verification failed' }
}
finally {
    if ($portable) {
        $env:TEMP = $savedTemp
        $env:TMP = $savedTmp
    }
}
$profileMode = $package.PSObject.Properties['profileMode']
if ($package.schema -ne 2 -or $null -eq $profileMode -or $profileMode.Value -cne 'isolated-portable') {
    throw 'Rollback requires schema 2 with a verified isolated preview profile'
}

$oldDir = Join-Path $case 'old-c'
$newDir = Join-Path $case 'new-rust'
$backup = Join-Path $case 'backup'
$installed = Join-Path $case 'installed'
$displaced = Join-Path $case 'displaced'
$retired = Join-Path $case 'retired-preview'

function Assert-CasePath([string]$Path) {
    $actual = Get-MrCanonicalPath $Path
    if ($actual -cne $Path -or -not (Test-MrChildPath -Path $actual -Root $case) -or
        -not (Test-MrChildPath -Path $actual -Root $temp)) {
        throw "Unexpected rollback case path: $actual"
    }
}

foreach ($dir in @($oldDir, $newDir, $backup, $installed)) {
    Assert-CasePath $dir
    New-Item -ItemType Directory -Path $dir | Out-Null
    Assert-CasePath $dir
}

function Get-Manifest([string]$Directory) {
    foreach ($file in (Get-ChildItem -LiteralPath $Directory -Force | Sort-Object Name)) {
        if ($file.PSIsContainer -or ($file.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            throw "Unexpected rollback payload item: $($file.FullName)"
        }
        [ordered]@{
            path = $file.Name
            size = $file.Length
            sha256 = (Get-FileHash -LiteralPath $file.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
        }
    }
}

function Copy-Payload([string]$From, [string]$To) {
    Assert-CasePath $To
    foreach ($file in (Get-Manifest $From)) {
        Copy-Item -LiteralPath (Join-Path $From $file.path) -Destination $To
    }
}

function Move-CaseDirectory([string]$From, [string]$To) {
    Assert-CasePath $From
    Assert-CasePath $To
    if (Test-Path -LiteralPath $To) { throw "Rollback destination already exists: $To" }
    Move-Item -LiteralPath $From -Destination $To
}

function Assert-Manifest($Expected, $Actual, [string]$Stage) {
    if (($Expected | ConvertTo-Json -Compress) -cne ($Actual | ConvertTo-Json -Compress)) {
        throw "Unexpected file paths or hashes after $Stage"
    }
}

$stage = $packageInput
if ($portable) {
    $stage = Join-Path $case 'preview-zip'
    Assert-CasePath $stage
    $archive = [IO.Compression.ZipFile]::OpenRead($packageInput)
    try {
        if ((Get-MrSha256 $packageInput) -cne $packageHash) { throw 'Package ZIP changed before extraction' }
        [IO.Compression.ZipFileExtensions]::ExtractToDirectory($archive, $stage, $false)
    }
    finally { $archive.Dispose() }
    Assert-CasePath $stage
    $oldPortableManifest = @(Get-Manifest $oldPortable)
    foreach ($required in @('memreduct.exe', 'memreduct.lng', 'portable.dat', 'License.txt')) {
        if ($oldPortableManifest.path -inotcontains $required) { throw "C portable payload is missing $required" }
    }
    if ($oldPortableManifest.path -icontains 'memreduct.ini') {
        throw 'Pass memreduct.ini separately with -ProfilePath'
    }
    $profileHash = Get-MrSha256 $profile
    Copy-Payload $oldPortable $oldDir
    Assert-Manifest $oldPortableManifest @(Get-Manifest $oldDir) 'copying the C portable payload'
}
else {
    Copy-Item -LiteralPath $old -Destination (Join-Path $oldDir 'memreduct.exe')
}
Copy-Payload (Join-Path $stage 'app') $newDir
$expectedApp = @($package.files | Where-Object path -clike 'app/*' | Sort-Object path | ForEach-Object {
    [ordered]@{ path = $_.path.Substring(4); size = $_.size; sha256 = $_.sha256 }
})
Assert-Manifest $expectedApp @(Get-Manifest $newDir) 'copying the verified staging app'
$cIni = Join-Path $oldDir 'memreduct.ini'
$rustIni = Join-Path $newDir 'memreduct-rs-preview.ini'
if ($portable) {
    Copy-Item -LiteralPath $profile -Destination $cIni
    Copy-Item -LiteralPath $profile -Destination $rustIni
    if ((Get-MrSha256 $cIni) -cne $profileHash -or (Get-MrSha256 $rustIni) -cne $profileHash) {
        throw 'Portable profile copies differ from the input INI'
    }
}
else {
    Set-Content -LiteralPath $cIni -Value @('[memreduct]', 'ReductMask2 = 231', 'UnrecognizedSetting = keep') -Encoding utf8NoBOM
    Set-Content -LiteralPath $rustIni -Value @('[memreduct]', 'ReductMask2 = 129', 'UnrecognizedSetting = keep') -Encoding utf8NoBOM
}

$oldManifest = @(Get-Manifest $oldDir)
$oldExeHash = Get-MrSha256 $old
if (($oldManifest | Where-Object { $_.path -ceq 'memreduct.exe' }).sha256 -cne $oldExeHash) {
    throw 'C reference hash differs from the copied fixture'
}
$newManifest = @(Get-Manifest $newDir)
Copy-Payload $oldDir $installed
$initial = @(Get-Manifest $installed)
Assert-Manifest $oldManifest $initial 'initial installation fixture'
Copy-Payload $installed $backup
$backupManifest = @(Get-Manifest $backup)
Assert-Manifest $initial $backupManifest 'backup'

Move-CaseDirectory $installed $displaced
if ($portable) {
    # Stop in the state left by interruption after moving C aside, then
    # restore C from its intact displaced directory before retrying cutover.
    if (Test-Path -LiteralPath $installed) { throw 'Expected an empty installation path at interruption' }
    Assert-Manifest $initial @(Get-Manifest $displaced) 'interrupted cutover'
    Assert-Manifest $newManifest @(Get-Manifest $newDir) 'preview staged during interruption'
    Move-CaseDirectory $displaced $installed
    $recovered = @(Get-Manifest $installed)
    Assert-Manifest $initial $recovered 'interruption recovery'
    Move-CaseDirectory $installed $displaced
}
Move-CaseDirectory $newDir $installed
$switched = @(Get-Manifest $installed)
Assert-Manifest $newManifest $switched 'switch'
Move-CaseDirectory $installed $retired
New-Item -ItemType Directory -Path $installed | Out-Null
Copy-Payload $backup $installed
$restored = @(Get-Manifest $installed)
Assert-Manifest $initial $restored 'rollback'
Assert-Manifest $newManifest @(Get-Manifest $retired) 'retiring the preview'
Assert-Manifest $oldManifest @(Get-Manifest $displaced) 'preserving the displaced C payload'
if ((Get-MrSha256 $old) -cne $oldExeHash) { throw 'C reference changed during rollback dry-run' }
if ($portable) {
    Assert-Manifest $oldPortableManifest @(Get-Manifest $oldPortable) 'checking the C input after rollback'
    if ((Get-MrSha256 $profile) -cne $profileHash -or (Get-MrSha256 $packageInput) -cne $packageHash) {
        throw 'Input INI or package ZIP changed during rollback dry-run'
    }
}

$proof = [ordered]@{
    kind = 'rollback-dry-run'
    realRollback = $false
    architecture = $architecture
    utc = [DateTime]::UtcNow.ToString('o')
    case = $case
    packageStage = $stage
    packagedApp = $expectedApp
    oldC = $oldManifest
    newRust = $newManifest
    installedBeforeSwitch = $initial
    backup = $backupManifest
    installedAfterSwitch = $switched
    rolledBack = $restored
    backupMatchesOld = $true
    switchMatchesNew = $true
    rollbackMatchesOld = $true
}
if ($portable) {
    $proof.portable = [ordered]@{
        cPayload = $oldPortable
        cVersion = [Diagnostics.FileVersionInfo]::GetVersionInfo($old).ProductVersion
        cFiles = $oldPortableManifest
        sourceIni = $profile
        sourceIniSha256 = $profileHash
        rustZip = $packageInput
        rustZipSha256 = $packageHash
        rustVersion = $package.version
        interruptionPoint = 'after-displacing-c-before-moving-preview'
        recoveredC = $recovered
        interruptionRecoveryMatchesOld = $true
        inputsUnchanged = $true
    }
}
if ((Get-MrCanonicalPath $reportFull) -cne $reportFull) { throw 'ReportPath changed during the rollback exercise' }
$proofJson = $proof | ConvertTo-Json -Depth 10
$reportFile = [IO.File]::Open($reportFull, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write)
try {
    $bytes = [Text.Encoding]::UTF8.GetBytes($proofJson + [Environment]::NewLine)
    $reportFile.Write($bytes, 0, $bytes.Length)
}
finally { $reportFile.Dispose() }

Write-Host "Dry-run case: $case"
Write-Host 'backupMatchesOld=true; switchMatchesNew=true; rollbackMatchesOld=true'
if ($portable) { Write-Host 'interruptionRecoveryMatchesOld=true; inputsUnchanged=true' }
Write-Host "JSON: $reportFull"
exit 0
