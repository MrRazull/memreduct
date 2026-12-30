#Requires -Version 7.0
# From the checked-out, tested commit, prepare exactly six release assets.
# No install, execution of downloaded binaries, publishing or replacement.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$ArtifactsDirectory,
    [Parameter(Mandatory)][string]$OutputDirectory,
    [Parameter(Mandatory)][ValidatePattern('\A[0-9a-f]{40}\z')][string]$Commit,
    [Parameter(Mandatory)][ValidatePattern('\A[1-9][0-9]+\z')][string]$RunId,
    [Parameter(Mandatory)][string]$Tag
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
. "$PSScriptRoot/rust-preview-artifacts.ps1"
. "$PSScriptRoot/memreduct-paths.ps1"
$repo = Split-Path -Parent $PSScriptRoot
$version = Get-MrRustVersion $repo
$head = git -C $repo rev-parse --verify HEAD
if ($LASTEXITCODE -or $head -cne $Commit -or $Tag -cne "v$version") { throw 'Check the release commit and tag' }
$status = @(git -C $repo status --porcelain)
if ($LASTEXITCODE -or $status.Count) { throw 'Expected a clean checkout' }
$inventory = Get-MrSourceHash @(Get-MrRustSources $repo)
$inputs = Get-MrCanonicalPath $ArtifactsDirectory
$out = Get-MrCanonicalPath $OutputDirectory
if ((Test-Path -LiteralPath $out) -or (Test-MrChildPath $out $inputs) -or (Test-MrChildPath $out $repo)) {
    throw 'Select a fresh staging directory outside the artifacts and checkout'
}
$work = Join-Path ([IO.Path]::GetTempPath()) ('mr-stage-' + [guid]::NewGuid().ToString('N'))
$null = New-Item -ItemType Directory -Path "$work/upload","$work/source"
try {
    foreach ($arch in 'x64','arm64') {
        $base = "MemReduct-$version-$arch"
        $download = Join-Path $inputs "memreduct-rs-preview-$arch"
        $live = Join-Path $inputs "memreduct-rs-cleanup-$arch"
        $stage = Join-Path $work $arch
        $null = New-Item -ItemType Directory -Path "$stage/symbols","$stage/recipe"
        foreach ($name in "$base-portable.zip","$base-portable-source.zip","$base-unsigned.msi","$base-msi-source.zip",
            'pe-report.json','reference.json','desktop-basic.json','desktop-locales-basic.json',
            'desktop-uia-basic.json','msi-basic.json','msi-source.json','msi-owner.json') {
            if ($name -eq 'msi-owner.json' -and !(Test-Path -LiteralPath "$download/$name")) { continue }
            [IO.File]::Copy("$download/$name","$stage/$name")
        }
        foreach ($pdb in 'memreduct_rs.pdb','memreduct_rs_gui.pdb') {
            [IO.File]::Copy("$inputs/memreduct-rs-symbols-$arch/$pdb","$stage/symbols/$pdb")
        }
        $app = "$stage/$base-portable.zip"
        $source = "$stage/$base-portable-source.zip"
        $msi = "$stage/$base-unsigned.msi"
        $pins = @{
            Architecture=$arch; Commit=$Commit; PackageSha256=Get-MrSha256 $app
            SourceSha256=Get-MrSha256 $source; PeSha256=Get-MrSha256 "$stage/pe-report.json"
        }
        $desktop = Get-Content -Raw -LiteralPath "$stage/desktop-basic.json" | ConvertFrom-Json
        if ($desktop.packageRun -cne $RunId -or $desktop.testRun -cne $RunId) { throw 'Unexpected desktop run' }
        $verified = & "$PSScriptRoot/test-rust-ci-pins.ps1" @pins -PackageDirectory $stage -Hosted
        & "$PSScriptRoot/test-rust-ci-live.ps1" @pins -Directory $live -RunId $RunId
        $msiArgs = @{
            Architecture=$arch; PackagePath=$app; PackageSha256=$pins.PackageSha256
            SourceSha256=$pins.SourceSha256; MsiPath=$msi; MsiSha256=$verified.MsiSha256
        }
        $proof = & "$PSScriptRoot/package-rust-msi.ps1" @msiArgs -VerifyOnly -PassThru
        if ($proof.gitDirty -or $proof.gitHead -cne $Commit -or $proof.version -cne $version -or
            $proof.sourceInventorySha256 -cne $inventory -or $proof.signed -or $proof.autoUpdate) {
            throw 'Unexpected MSI source or distribution mode'
        }
        $recipe = & "$PSScriptRoot/export-rust-msi-source.ps1" @msiArgs -OutputDirectory "$stage/recipe" -PassThru
        if (!$recipe.reproduced -or $recipe.rebuiltSha256 -ine $verified.MsiSha256 -or $recipe.sha256 -ine $verified.RecipeSha256) {
            throw "Could not reproduce the $arch installer and its build recipe"
        }
        foreach ($name in "$base-portable-source.zip","$base-msi-source.zip") {
            [IO.File]::Copy("$stage/$name","$work/source/$name")
        }
        [IO.File]::Copy($app,"$work/upload/$base-portable.zip")
        [IO.File]::Copy($msi,"$work/upload/$base-setup.msi")
        if ((Get-MrSha256 "$work/upload/$base-portable.zip") -cne $pins.PackageSha256 -or
            (Get-MrSha256 "$work/upload/$base-setup.msi") -ine $verified.MsiSha256) { throw 'Staged asset mismatch' }
    }
    [IO.File]::Copy("$repo/LICENSE","$work/source/LICENSE")
    [IO.File]::Copy("$repo/RELEASING.md","$work/source/RELEASING.md")
    [IO.Compression.ZipFile]::CreateFromDirectory("$work/source","$work/upload/MemReduct-$version-sources.zip")
    $assets = @(Get-ChildItem -LiteralPath "$work/upload" -File | Sort-Object Name)
    if ($assets.Count -ne 5) { throw 'Incomplete release' }
    $lines = foreach ($asset in $assets) { "$(Get-MrSha256 $asset.FullName) *$($asset.Name)" }
    [IO.File]::WriteAllText("$work/upload/SHA256SUMS.txt",($lines -join [char]10) + [char]10)
    $null = [IO.Directory]::CreateDirectory((Split-Path -Parent $out))
    [IO.Directory]::Move("$work/upload",$out)
    $lines
} finally {
    $temp = Get-MrCanonicalPath ([IO.Path]::GetTempPath())
    if ((Test-Path -LiteralPath $work) -and (Test-MrChildPath (Get-MrCanonicalPath $work) $temp) -and
        (Get-MrCanonicalPath $work) -ieq $work -and (Split-Path -Leaf $work) -cmatch '^mr-stage-[a-f0-9]{32}$') {
        Remove-Item -LiteralPath $work -Recurse -Force
    }
}
