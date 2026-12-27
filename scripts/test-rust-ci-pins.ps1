#Requires -Version 7.0
<#
    Capture the native step's digests once. Subsequent steps must receive
    these digests through step outputs, independently of the upload folder.
    No binary, installer or content of the archives is executed.
#>
[CmdletBinding(DefaultParameterSetName='Verify')]
param(
    [Parameter(Mandatory)][ValidateSet('x64','arm64')][string]$Architecture,
    [Parameter(Mandatory)][string]$PackageDirectory,
    [string]$BuildDirectory,
    [Parameter(Mandatory)][ValidatePattern('^[0-9a-f]{40}\z')][string]$Commit,
    [Parameter(Mandatory,ParameterSetName='Capture')][switch]$Capture,
    [Parameter(Mandatory,ParameterSetName='Verify')][ValidatePattern('^[0-9a-f]{64}\z')][string]$PackageSha256,
    [Parameter(Mandatory,ParameterSetName='Verify')][ValidatePattern('^[0-9a-f]{64}\z')][string]$SourceSha256,
    [Parameter(Mandatory,ParameterSetName='Verify')][ValidatePattern('^[0-9a-f]{64}\z')][string]$PeSha256,
    [Parameter(ParameterSetName='Verify')][switch]$Hosted
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
. "$PSScriptRoot/rust-preview-artifacts.ps1"

function Get-MrArtifactDigest([string]$Name) {
    $item = Get-Item -LiteralPath (Join-Path $PackageDirectory $Name) -Force
    if ($item.PSIsContainer -or !$item.Length -or ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        throw "Expected a regular file for $Name"
    }
    Get-MrSha256 $item.FullName
}

function Read-MrCiReceipt([string]$Name) {
    $data = Get-Content -LiteralPath (Join-Path $PackageDirectory $Name) -Raw |
        ConvertFrom-Json -AsHashtable -NoEnumerate
    if ($data -isnot [Collections.IDictionary]) { throw "Expected one JSON object in $Name" }
    return $data
}

# Never let PowerShell coerce a JSON boolean or array into a matching digest.
function Test-MrPinnedText($Actual, [string]$Expected) {
    return ($Actual -is [string]) -and $Actual -ieq $Expected
}

$version = Get-MrRustVersion (Split-Path -Parent $PSScriptRoot)
$base = "memreduct-rs-preview-$version-$Architecture"
$zips = @(Get-ChildItem -LiteralPath $PackageDirectory -File -Filter '*.zip')
$apps = @($zips | Where-Object Name -NotLike '*-source.zip')
if ($apps.Count -ne 1 -or $apps[0].Name -cnotlike "$base-*.zip" -or $zips.Count -ne (2 + [int]$Hosted.IsPresent)) {
    throw 'Unexpected application or source ZIP set'
}
$app = $apps[0]
$source = "$($app.BaseName)-source.zip"
$pins = [ordered]@{
    PackagePath = $app.FullName
    PackageSha256 = Get-MrArtifactDigest $app.Name
    SourceSha256 = Get-MrArtifactDigest $source
    PeSha256 = Get-MrArtifactDigest 'pe-report.json'
}
if ($PSCmdlet.ParameterSetName -eq 'Verify' -and
    ($PackageSha256 -ine $pins.PackageSha256 -or $SourceSha256 -ine $pins.SourceSha256 -or $PeSha256 -ine $pins.PeSha256)) {
    throw 'Native step SHA-256 mismatch for application, source or PE report'
}
$manifest = & "$PSScriptRoot/package-rust-preview.ps1" -VerifyOnly -PassThru -Architecture $Architecture -Version $version -PackagePath $app.FullName -SourcePath (Join-Path $PackageDirectory $source)
if ($manifest.schema -ne 2 -or $manifest.gitDirty -or !(Test-MrPinnedText $manifest.gitHead $Commit) -or
    $manifest.sourceArchive.name -cne $source -or !(Test-MrPinnedText $manifest.sourceArchive.sha256 $pins.SourceSha256)) {
    throw 'Package must identify the clean workflow commit and its source'
}
$pe = Read-MrCiReceipt 'pe-report.json'
if (!(Test-MrPinnedText $pe.schema 'memreduct-rust-pe/1') -or !(Test-MrPinnedText $pe.architecture $Architecture) -or
    !(Test-MrPinnedText $pe.hostArchitecture $Architecture) -or $pe.images -isnot [array] -or
    $pe.images.Count -ne 2) { throw 'Unexpected native PE report' }
$symbols = @{ cli='memreduct_rs.pdb'; gui='memreduct_rs_gui.pdb' }
foreach ($key in $symbols.Keys) {
    $images = @($pe.images | Where-Object { Test-MrPinnedText $_.component $key })
    $pdb = Get-MrArtifactDigest ('symbols/' + $symbols[$key])
    if ($images.Count -ne 1 -or !(Test-MrPinnedText $images[0].sha256 $manifest.buildInfo.$key.artifactSha256) -or
        !(Test-MrPinnedText $images[0].pdbSha256 $pdb) -or !(Test-MrPinnedText $manifest.buildInfo.$key.symbolsSha256 $pdb)) {
        throw "PE or PDB mismatch for $key"
    }
    if ($BuildDirectory) {
        $exe = if ($key -eq 'gui') { 'memreduct-rs-gui.exe' } else { 'memreduct-rs.exe' }
        $image = Get-Item -LiteralPath (Join-Path $BuildDirectory "$key/$exe") -Force
        if ($image.PSIsContainer -or ($image.Attributes -band [IO.FileAttributes]::ReparsePoint) -or
            !(Test-MrPinnedText $images[0].sha256 (Get-MrSha256 $image.FullName))) {
            throw "Build image differs from the native package for $key"
        }
    }
    $pins["${key}Sha256"] = $images[0].sha256
}
if (@(Get-ChildItem -LiteralPath (Join-Path $PackageDirectory 'symbols') -File -Filter '*.pdb').Count -ne 2 -or
    @(Get-ChildItem -LiteralPath $PackageDirectory -File -Filter '*.msi').Count -ne [int]$Hosted.IsPresent) {
    throw 'Unexpected symbol or installer set'
}
if ($Hosted) {
    $msi = Get-MrArtifactDigest "$base-unsigned.msi"
    $recipe = Get-MrArtifactDigest "$base-msi-source.zip"
    $pins.MsiSha256 = $msi
    $pins.RecipeSha256 = $recipe
    $receipts = @('msi-basic.json','msi-source.json')
    if (Test-Path -LiteralPath (Join-Path $PackageDirectory 'msi-owner.json')) { $receipts += 'msi-owner.json' }
    foreach ($name in $receipts) {
        $data = Read-MrCiReceipt $name
        if (!(Test-MrPinnedText $data.gitHead $Commit) -or !(Test-MrPinnedText $data.architecture $Architecture) -or
            !(Test-MrPinnedText $data.packageSha256 $PackageSha256) -or !(Test-MrPinnedText $data.sourceSha256 $SourceSha256) -or
            !(Test-MrPinnedText $data.msiSha256 $msi)) { throw "Inconsistent build provenance in $name" }
        if ($name -eq 'msi-source.json' -and ($data.reproduced -isnot [bool] -or !$data.reproduced -or
            !(Test-MrPinnedText $data.rebuiltSha256 $msi) -or !(Test-MrPinnedText $data.sha256 $recipe))) {
            throw 'MSI reproduction evidence mismatch'
        }
    }
}
[pscustomobject]$pins
