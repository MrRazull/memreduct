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
. "$PSScriptRoot/rust-ci-receipts.ps1"

function Get-MrArtifactDigest([string]$Name) {
    $item = Get-Item -LiteralPath (Join-Path $PackageDirectory $Name) -Force
    if ($item.PSIsContainer -or !$item.Length -or ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        throw "Expected a regular file for $Name"
    }
    Get-MrSha256 $item.FullName
}

function Read-MrCiReceipt([string]$Name) {
    return Read-MrCiObject (Join-Path $PackageDirectory $Name)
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
$receipts = @('msi-basic.json','msi-source.json','msi-owner.json')
if (!$Hosted) {
    # The ordinary upload also selects matching JSON paths. Do not silently
    # attach stale installation reports to a ZIP-only build.
    foreach ($name in $receipts) {
        if (Test-Path -LiteralPath (Join-Path $PackageDirectory $name)) {
            throw "Unexpected MSI receipt on a non-hosted build: $name"
        }
    }
} else {
    $msi = Get-MrArtifactDigest "$base-unsigned.msi"
    $recipe = Get-MrArtifactDigest "$base-msi-source.zip"
    $pins.MsiSha256 = $msi
    $pins.RecipeSha256 = $recipe
    # Recheck uses a different test commit from the original application.
    # Bind the OS build and independent reference to that same test session.
    $reference = Read-MrCiReceipt 'reference.json'
    $desktop = Read-MrCiReceipt 'desktop-basic.json'
    if (!(Test-MrPinnedText $reference.arch $Architecture) -or $reference.os -isnot [string] -or
        $reference.os -cnotmatch '\A10\.0\.([1-9][0-9]*)\.0\z' -or
        $reference.commit -isnot [string] -or $reference.commit -cnotmatch '\A[0-9a-f]{40}\z' -or
        !(Test-MrPinnedText $desktop.testCommit $reference.commit) -or !(Test-MrPinnedText $desktop.packageCommit $Commit) -or
        !(Test-MrPinnedText $desktop.schema 'memreduct-hosted-standard/1') -or !(Test-MrPinnedText $desktop.stage 'finished') -or
        !(Test-MrPinnedText $desktop.os $Architecture) -or !(Test-MrPinnedText $desktop.cliSha256 $pins.cliSha256) -or
        !(Test-MrPinnedText $desktop.guiSha256 $pins.guiSha256) -or $desktop.passed -isnot [bool] -or !$desktop.passed -or
        $desktop.expectedIdentity -isnot [bool] -or !$desktop.expectedIdentity -or
        $desktop.administrator -isnot [bool] -or $desktop.administrator -or $desktop.system -isnot [bool] -or $desktop.system -or
        $desktop.elevated -isnot [bool] -or $desktop.elevated) { throw 'Inconsistent standard-user or reference evidence' }
    $osBuild = ([version]$reference.os).Build
    # Only the pure GUID calculation is needed here, never the installer.
    . "$PSScriptRoot/../packaging/rust-msi/Layout.ps1"
    $product = Get-MrPreviewGuid "product-with-markers/$($manifest.architecture)/$($pins.PackageSha256)"
    $hasOwner = Test-Path -LiteralPath (Join-Path $PackageDirectory 'msi-owner.json')
    foreach ($name in $receipts) {
        $owner = $name -ceq 'msi-owner.json'
        if ($owner -and !$hasOwner) { continue }
        $data = Read-MrCiReceipt $name
        if (!(Test-MrPinnedText $data.gitHead $Commit) -or !(Test-MrPinnedText $data.architecture $Architecture) -or
            !(Test-MrPinnedText $data.packageSha256 $PackageSha256) -or !(Test-MrPinnedText $data.sourceSha256 $SourceSha256) -or
            !(Test-MrPinnedText $data.msiSha256 $msi)) { throw "Inconsistent build provenance in $name" }
        if ($name -ceq 'msi-source.json') {
            if ($data.reproduced -isnot [bool] -or !$data.reproduced -or
                !(Test-MrPinnedText $data.rebuiltSha256 $msi) -or !(Test-MrPinnedText $data.sha256 $recipe)) {
                throw 'MSI reproduction evidence mismatch'
            }
            continue
        }
        $outcome = Get-MrMsiOutcome $data $Architecture $owner
        if ($outcome -cnotin 'PASS','POLICY_REJECTED (1625)' -or !(Test-MrReceiptInteger $data['osBuild'] $osBuild) -or
            !(Test-MrPinnedText $data['productCode'] $product)) { throw "Invalid MSI acceptance in $name" }
        if (!$owner -and ($hasOwner -ne ($outcome -ceq 'POLICY_REJECTED (1625)'))) {
            throw 'MSI owner receipt must occur exactly after the standard-user policy refusal'
        }
        if ($outcome -ceq 'PASS' -and !(Test-MrPinnedText $data.guiLaunch['imageSha256'] $pins.guiSha256)) {
            throw "Installed GUI imageSha256 differs from the native package in $name"
        }
    }
}
# Native standard-token reports are optional on an elevated runner. If
# supplied, both reports must refer to the exact packaged GUI and catalog.
# The hosted standard-user pair is mandatory and names the package commit.
$catalog = @($manifest.files | Where-Object path -CEQ 'app/memreduct.lng')
if ($catalog.Count -ne 1) { throw 'Missing packaged language catalog' }
$desktopFiles = @(Get-ChildItem -LiteralPath $PackageDirectory -File -Force |
    Where-Object { $_.Name -match '^desktop-(locales|uia)-.*\.json\z' })
$basicFiles = @($desktopFiles | Where-Object { $_.Name -cin 'desktop-locales-basic.json','desktop-uia-basic.json' })
if ($basicFiles.Count -ne (2 * [int]$Hosted.IsPresent)) { throw 'Unexpected hosted locale or UIA reports' }
if ($Hosted) {
    Assert-MrCiDesktopEvidence (Join-Path $PackageDirectory 'desktop-locales-basic.json') `
        (Join-Path $PackageDirectory 'desktop-uia-basic.json') $Architecture $pins.guiSha256 $catalog[0].sha256 $Commit
}
$other = @($desktopFiles | Where-Object { $_ -notin $basicFiles })
if ($other.Count) {
    $locales = @($other | Where-Object Name -CMatch '\Adesktop-locales-[0-9a-f]{32}\.json\z')
    $uia = @($other | Where-Object Name -CMatch '\Adesktop-uia-[0-9a-f]{32}\.json\z')
    if ($other.Count -ne 2 -or $locales.Count -ne 1 -or $uia.Count -ne 1) { throw 'Unexpected native locale or UIA reports' }
    Assert-MrCiDesktopEvidence $locales[0].FullName $uia[0].FullName $Architecture $pins.guiSha256 $catalog[0].sha256
}
[pscustomobject]$pins
