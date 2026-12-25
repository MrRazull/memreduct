#Requires -Version 7.0
<#
.SYNOPSIS
    Export the exact application sources plus MSI authoring scripts.
.DESCRIPTION
    Verifies the pinned preview and MSI first. Uses the corresponding source
    ZIP for application bytes, never the current working tree. Adds only the
    selected MSI build and test sources from this recipe. Checks executable
    scripts against the trusted checkout before rebuilding in a fresh pwsh.
    No installer runs.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)][ValidateSet('x64','arm64')][string]$Architecture,
    [Parameter(Mandatory)][string]$PackagePath,
    [Parameter(Mandatory)][string]$PackageSha256,
    [Parameter(Mandatory)][string]$SourceSha256,
    [Parameter(Mandatory)][string]$MsiPath,
    [Parameter(Mandatory)][string]$MsiSha256,
    [Parameter(Mandatory)][string]$OutputDirectory,
    [switch]$PassThru
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'memreduct-paths.ps1')
. (Join-Path $PSScriptRoot 'rust-preview-artifacts.ps1')
$repo = Split-Path -Parent $PSScriptRoot
$root = Get-MrCanonicalPath ([IO.Path]::GetTempPath())
$target = Get-MrCanonicalPath $OutputDirectory
if (!(Test-MrChildPath $target $root) -or !(Test-Path -LiteralPath $target -PathType Container)) {
    throw 'MSI source export needs an existing directory inside TEMP'
}
$app = Get-MrCanonicalPath $PackagePath
if ($app -cnotmatch '\.zip$') { throw 'Expected an application ZIP' }
$source = $app -creplace '\.zip$','-source.zip'
$pin = [IO.File]::OpenRead($source)
$files = [Collections.Generic.Dictionary[string,byte[]]]::new([StringComparer]::OrdinalIgnoreCase)
try {
    $options = @{
        Architecture=$Architecture; PackagePath=$app; PackageSha256=$PackageSha256
        SourceSha256=$SourceSha256; MsiPath=$MsiPath; MsiSha256=$MsiSha256
    }
    $msi = & (Join-Path $PSScriptRoot 'package-rust-msi.ps1') @options -VerifyOnly -PassThru
    # Use known source paths as an allow-list. A deleted/renamed source in
    # an older snapshot requires reviewing that historical checkout.
    $allowed = [Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
    foreach ($item in (Get-MrRustSources $repo)) { $null = $allowed.Add($item.path) }
    $archive = [IO.Compression.ZipArchive]::new($pin,[IO.Compression.ZipArchiveMode]::Read,$true)
    try {
        $size = 0L
        foreach ($entry in $archive.Entries) {
            $size += $entry.Length
            if ($size -gt 32MB -or !$allowed.Remove($entry.FullName)) { throw 'Unexpected MSI source path or size' }
            $data = [IO.MemoryStream]::new()
            $stream = $entry.Open()
            try { $stream.CopyTo($data); $files.Add($entry.FullName,$data.ToArray()) }
            finally { $stream.Dispose(); $data.Dispose() }
        }
    } finally { $archive.Dispose() }
} finally { $pin.Dispose() }

foreach ($path in 'packaging/rust-msi/Database.cs','packaging/rust-msi/Layout.ps1',
    'scripts/package-rust-msi.ps1','scripts/test-rust-msi.ps1','scripts/export-rust-msi-source.ps1') {
    $pathOnDisk = Join-Path $repo $path
    if ((Get-MrCanonicalPath $pathOnDisk) -ine $pathOnDisk) { throw "Redirected authoring file $path" }
    $files.Add($path,[IO.File]::ReadAllBytes($pathOnDisk))
}

$arch = $msi.architecture
$baseName = "memreduct-rs-preview-$($msi.version)-$arch"
$leaf = Split-Path -Leaf $app
if ($leaf -cnotmatch '^[a-zA-Z0-9.-]+\.zip$') { throw 'Unexpected preview ZIP name' }
$notes = @"
Mem Reduct Rust Preview $($msi.version) for $arch
GPL-3.0-only. See LICENSE.

This modified preview contains the Rust port and a separate per-user MSI.
The per-user MSI recipe was added on 2026-12-26.
The application source comes from the matching source archive.
Application commit $($msi.gitHead), dirty=$($msi.gitDirty).
The MSI builder, layout and Windows Installer API wrapper are included here.

To reproduce the unsigned MSI, extract this source package and use native
64-bit PowerShell 7 on Windows. Keep both original release ZIPs together.
Run from the extracted source directory, adjusting the path to the ZIPs.

./scripts/package-rust-msi.ps1 -Architecture $arch -PackagePath ../$leaf -PackageSha256 $($msi.packageSha256) -SourceSha256 $($msi.sourceSha256) -PassThru

Expected unsigned MSI SHA-256 on the original Windows toolchain
$($msi.msiSha256)

To change and rebuild the application, use a local Git checkout with
the desired changes committed, the pinned Rust compiler from
rust/rust-toolchain.toml and MSVC with the matching Windows SDK.
Run in a native developer shell with cargo, rustc, cl, link and rc.

./scripts/build-rust.ps1 -Architecture $arch -Component cli -UseInheritedToolchain -Offline
./scripts/build-rust.ps1 -Architecture $arch -Component gui -UseInheritedToolchain -Offline
./scripts/package-rust-preview.ps1 -Architecture $arch

For a new build, use the new ZIP pair and its actual hashes in the MSI command.
The MSI tool builds and verifies a local preview. It never installs or signs it.
"@
$files.Add('README-MSI.txt',[Text.Encoding]::UTF8.GetBytes($notes.Replace("`r`n","`n")))
[string[]]$names = $files.Keys
[array]::Sort($names,[StringComparer]::Ordinal)
$memory = [IO.MemoryStream]::new()
try {
    $archive = [IO.Compression.ZipArchive]::new($memory,[IO.Compression.ZipArchiveMode]::Create,$true)
    try {
        foreach ($name in $names) {
            $entry = $archive.CreateEntry($name,[IO.Compression.CompressionLevel]::NoCompression)
            $entry.LastWriteTime = [DateTimeOffset]::new(2000,1,1,0,0,0,[TimeSpan]::Zero)
            $entry.ExternalAttributes = 0
            $stream = $entry.Open()
            try { $stream.Write($files[$name],0,$files[$name].Length) }
            finally { $stream.Dispose() }
        }
    } finally { $archive.Dispose() }
    $memory.Position = 0
    $archive = [IO.Compression.ZipArchive]::new($memory,[IO.Compression.ZipArchiveMode]::Read,$true)
    try {
        if ($archive.Entries.Count -ne $names.Count) { throw 'Missing MSI build source' }
        foreach ($name in $names) {
            $actual = $archive.GetEntry($name).Open()
            $expected = [IO.MemoryStream]::new($files[$name])
            try {
                if ((Get-FileHash -InputStream $actual).Hash -cne (Get-FileHash -InputStream $expected).Hash) {
                    throw "MSI source export mismatch for $name"
                }
            } finally { $actual.Dispose(); $expected.Dispose() }
        }
    } finally { $archive.Dispose() }
    $memory.Position = 0
    $hash = (Get-FileHash -InputStream $memory).Hash.ToLowerInvariant()
    $scratch = Join-Path $root ('memreduct-msi-rebuild-' + [guid]::NewGuid().ToString('N'))
    $null = New-Item -ItemType Directory -Path $scratch
    try {
        $staged = Join-Path $scratch "$baseName-msi-source.zip"
        $output = [IO.File]::Open($staged,[IO.FileMode]::CreateNew,[IO.FileAccess]::Write,[IO.FileShare]::None)
        try { $memory.WriteTo($output) } finally { $output.Dispose() }
        if ((Get-MrSha256 $staged) -cne $hash) { throw 'Written MSI source archive mismatch' }
        $extracted = Join-Path $scratch 'source'
        [IO.Compression.ZipFile]::ExtractToDirectory($staged,$extracted)
        # A ZIP pin is not authority to execute its build scripts. Verify all
        # executable inputs against the checkout, including the ZIP verifier.
        foreach ($script in 'scripts/package-rust-msi.ps1','scripts/package-rust-preview.ps1',
            'scripts/memreduct-paths.ps1','scripts/rust-preview-artifacts.ps1',
            'packaging/rust-msi/Layout.ps1','packaging/rust-msi/Database.cs') {
            $candidate = Join-Path $extracted $script
            if ((Get-MrCanonicalPath $candidate) -ine $candidate -or
                (Get-MrSha256 $candidate) -cne (Get-MrSha256 (Join-Path $repo $script))) {
                throw "Refusing an unreviewed build dependency from source ZIP $script"
            }
        }
        # A new process must compile the exported Database.cs instead of
        # reusing the authoring assembly already present in this process.
        $rebuilt = Join-Path $scratch 'output'
        $arguments = @('-NoLogo','-NoProfile','-NonInteractive','-File',
            (Join-Path $extracted 'scripts/package-rust-msi.ps1'),'-Architecture',$arch,
            '-PackagePath',$app,'-PackageSha256',$msi.packageSha256,'-SourceSha256',$msi.sourceSha256,
            '-OutputDirectory',$rebuilt)
        & (Join-Path $PSHOME 'pwsh.exe') @arguments | ForEach-Object { Write-Host $_ }
        if ($LASTEXITCODE) { throw "Rebuilding MSI from exported source failed ($LASTEXITCODE)" }
        $rebuiltHash = Get-MrSha256 (Join-Path $rebuilt "$baseName-unsigned.msi")
        if ($rebuiltHash -cne $msi.msiSha256 -or $rebuiltHash -ine $MsiSha256) {
            throw 'Exported source did not reproduce the target MSI'
        }
        $path = Join-Path $target "$baseName-msi-source.zip"
        [IO.File]::Copy($staged,$path,$false)
        if ((Get-MrSha256 $path) -cne $hash) { throw 'Final MSI source archive mismatch' }
    } finally {
        if ((Get-MrCanonicalPath $scratch) -ceq $scratch -and (Test-MrChildPath $scratch $root) -and
            (Split-Path -Leaf $scratch) -cmatch '^memreduct-msi-rebuild-[a-f0-9]{32}$') {
            Remove-Item -LiteralPath $scratch -Recurse -Force
        }
    }
} finally { $memory.Dispose() }
Write-Host "Verified MSI source archive $path ($($names.Count) files, SHA-256 $hash), reproduced MSI $rebuiltHash"
if ($PassThru) {
    [pscustomobject]@{
        sourcePath=$path; sha256=$hash; msiSha256=$msi.msiSha256; fileCount=$names.Count
        rebuiltSha256=$rebuiltHash; reproduced=$true; gitHead=$msi.gitHead; architecture=$arch
        packageSha256=$msi.packageSha256; sourceSha256=$msi.sourceSha256
    }
}
