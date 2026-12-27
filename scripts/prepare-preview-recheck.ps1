#Requires -Version 7.0
<#
    Restore the two original EXEs for a single hosted acceptance recheck.
    Download the preview and symbols from run 52180518873 into separate
    recheck-preview and recheck-symbols directories under RUNNER_TEMP.
    Verify every file independently of the download action. Nothing from
    either artifact is executed. Keep the original ZIPs and build metadata.
#>
[CmdletBinding()]
param([Parameter(Mandatory)][ValidateSet('x64','arm64')][string]$Architecture)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$base = 'c5e393526fbc2bbfbd2db3f3b2a7c1bb64916aba'
$branch = 'refs/heads/codex/rust-windows-preview'
if (!$IsWindows -or $env:GITHUB_ACTIONS -cne 'true' -or $env:MR_HOST_TYPE -cne 'github-hosted' -or
    $env:GITHUB_REPOSITORY -cne 'MrRazull/memreduct' -or $env:GITHUB_REF -cne $branch -or
    $env:GITHUB_WORKFLOW_REF -cne "MrRazull/memreduct/.github/workflows/preview-recheck.yml@$branch" -or
    $env:GITHUB_JOB -cne 'acceptance' -or $env:GITHUB_EVENT_NAME -cne 'push' -or
    $env:GITHUB_RUN_ATTEMPT -cne '1' -or $env:GITHUB_RUN_ID -cnotmatch '^[1-9][0-9]+$' -or
    $env:MR_PUSH_BASE -cne $base -or $env:RUNNER_OS -cne 'Windows' -or
    $env:RUNNER_ARCH -cnotin 'X64','ARM64' -or $env:MR_ARCH -cne $Architecture -or
    $Architecture -cne $env:RUNNER_ARCH.ToLowerInvariant() -or
    $Architecture -ine [Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString() -or
    $Architecture -ine [Runtime.InteropServices.RuntimeInformation]::ProcessArchitecture.ToString()) {
    throw 'Only the initial native Windows acceptance job is authorized'
}
$push = Get-Content -Raw -LiteralPath $env:GITHUB_EVENT_PATH | ConvertFrom-Json
$head = git rev-parse HEAD
$parents = @((git cat-file -p HEAD) -cmatch '^parent [0-9a-f]{40}$')
if ($LASTEXITCODE -or $head -cne $env:GITHUB_SHA -or $push.after -cne $head -or
    $push.before -cne $base -or $push.ref -cne $branch -or $push.forced -isnot [bool] -or $push.forced -or
    $parents.Count -ne 1 -or $parents[0] -cne "parent $base") {
    throw 'Expected a direct push from the original preview commit'
}
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
try {
    if ($identity.IsSystem -or !([Security.Principal.WindowsPrincipal]::new($identity)).IsInRole(
        [Security.Principal.WindowsBuiltInRole]::Administrator)) { throw 'Requires an already elevated user' }
} finally { $identity.Dispose() }

. "$PSScriptRoot/memreduct-paths.ps1"
. "$PSScriptRoot/rust-preview-artifacts.ps1"
$root = Get-MrCanonicalPath $env:RUNNER_TEMP
if ($root -ine [IO.Path]::TrimEndingDirectorySeparator([IO.Path]::GetFullPath($env:RUNNER_TEMP)) -or
    $root -ine (Get-MrCanonicalPath ([IO.Path]::GetTempPath())) -or
    !(Test-MrChildPath (Get-MrCanonicalPath $env:GITHUB_OUTPUT) $root)) {
    throw 'Expected the isolated runner temp directory and step output file'
}

function Copy-MrRecheckInput([string]$From, [string]$To, [hashtable]$Files) {
    $dir = Get-Item -LiteralPath $From -Force
    if (!$dir.PSIsContainer -or ($dir.Attributes -band [IO.FileAttributes]::ReparsePoint) -or
        (Get-MrCanonicalPath $From) -ine $From) { throw 'Unexpected download directory' }
    $items = @(Get-ChildItem -LiteralPath $From -Force)
    if ($items.Count -ne $Files.Count) { throw 'Unexpected download inventory' }
    $null = New-Item -ItemType Directory -Path $To
    foreach ($item in $items) {
        if ($Files.Keys -cnotcontains $item.Name -or $item.PSIsContainer -or
            ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -or
            $item.Length -le 0 -or $item.Length -gt 8MB) { throw 'Unexpected download entry' }
        $target = Join-Path $To $item.Name
        [IO.File]::Copy($item.FullName, $target, $false)
        if ((Get-MrSha256 $target) -cne $Files[$item.Name]) {
            throw "Original artifact digest mismatch for $($item.Name)"
        }
    }
}

function Initialize-MrRecheck([string]$Directory, [string]$Arch, [string]$Commit, [string]$Scripts) {
    # Only these five files per native runner were retained after acceptance
    # failed. The ZIP manifest holds the original buildInfo records.
    $expected = @{
        x64 = @{
            stamp = '20261227T222330093Z'
            app = '75944b37abdf5761c83e5c6621069d1812ce9440298809df79bf835d379fab33'
            source = '2a089c3098c3b3ff59c92fe85f222c9d16c73bc403afa5a9698685e68ce05885'
            pe = '2c2be938d61d503baa8656d26643fca34fa5f33992f277712dd87a41e6230663'
            cliPdb = '795982e0311199fa8775c4ec80cfcbe9d5ccaf24028d6652fa15f8df59b67d1c'
            guiPdb = 'de5a004ef14867d735dbb40259eb0894e405287860480bc57840cd464fd7f21c'
        }
        arm64 = @{
            stamp = '20261227T222435760Z'
            app = '83be42f98e7275ec60b782deb492fc99d02c9163918876a6a6c1bbb6b2466973'
            source = '88de1999d1c0eae7b6cb524f15710b873bea1a1e17cda2fc480a795da35e066e'
            pe = '54b27f23a45b5d90d7fbbd891c560096fe0b156d9c64c994766371487d7b93ed'
            cliPdb = '0b9ab4a9ce94ceb1b1595215232ca9af716a3fc5714431823f4bb2f8a0589637'
            guiPdb = '897b7b783f66244ea05b974a8547d4435c3f443ff922f1264617a46fde66ab1e'
        }
    }[$Arch]
    $name = "memreduct-rs-preview-3.5.3-preview.1-$Arch-$($expected.stamp)"
    $package = Join-Path $Directory 'memreduct-rs-preview-package'
    $build = Join-Path $Directory 'memreduct-rs-build'
    if ((Test-Path -LiteralPath $package) -or (Test-Path -LiteralPath $build)) {
        throw 'Refusing to reuse a previous build or package'
    }
    $inventory = Get-MrSourceHash @(Get-MrRustSources (Split-Path -Parent $Scripts))
    if ($inventory -cne 'e54a0fe69dad9e0c77afbb23ab51e26a7fffbd6123940fac0e9c84eaa4434995') {
        throw 'The checked-out application sources differ from the original preview'
    }
    Copy-MrRecheckInput (Join-Path $Directory 'recheck-preview') $package @{
        "$name.zip"=$expected.app; "$name-source.zip"=$expected.source; 'pe-report.json'=$expected.pe
    }
    Copy-MrRecheckInput (Join-Path $Directory 'recheck-symbols') (Join-Path $package 'symbols') @{
        'memreduct_rs.pdb'=$expected.cliPdb; 'memreduct_rs_gui.pdb'=$expected.guiPdb
    }

    # Use fixed destinations only. Never use an archive member as a path.
    $null = New-Item -ItemType Directory -Path $build
    $archive = [IO.Compression.ZipFile]::OpenRead((Join-Path $package "$name.zip"))
    try {
        $images = @{ cli='memreduct-rs.exe'; gui='memreduct-rs-gui.exe' }
        foreach ($role in $images.Keys) {
            $file = $images[$role]
            $entry = $archive.GetEntry("app/$file")
            if (!$entry -or $entry.ExternalAttributes -ne 0 -or $entry.Length -le 0 -or $entry.Length -gt 1.5MB) {
                throw "Invalid packaged image for $role"
            }
            $dir = New-Item -ItemType Directory -Path (Join-Path $build $role)
            [IO.Compression.ZipFileExtensions]::ExtractToFile($entry, (Join-Path $dir.FullName $file), $false)
        }
        # Verify the full ZIP entry sets, per-file hashes, clean original
        # gitHead, PE headers and both extracted EXEs against the PE/PDB pins.
        $checks = @{
            Architecture=$Arch; Commit=$Commit; BuildDirectory=$build; PackageDirectory=$package
            PackageSha256=$expected.app; SourceSha256=$expected.source; PeSha256=$expected.pe
        }
        $pins = & "$Scripts/test-rust-ci-pins.ps1" @checks
        if ($LASTEXITCODE -or $pins.PackagePath -cne (Join-Path $package "$name.zip")) {
            throw 'Invalid original preview package'
        }
    } finally { $archive.Dispose() }
    return [ordered]@{
        PackageCommit=$Commit; AppName="$name.zip"; PackageSha256=$pins.PackageSha256
        SourceSha256=$pins.SourceSha256; PeSha256=$pins.PeSha256
        CliSha256=$pins.cliSha256; GuiSha256=$pins.guiSha256
    }
}

$outputs = Initialize-MrRecheck $root $Architecture $base $PSScriptRoot
foreach ($key in $outputs.Keys) { "$key=$($outputs[$key])" >> $env:GITHUB_OUTPUT }
Write-Host "Verified native $Architecture preview from $base for acceptance at $head"
