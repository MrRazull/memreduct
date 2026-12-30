#Requires -Version 7.0
<#
.SYNOPSIS
    Stages and verifies an unsigned Mem Reduct portable release for x64 or ARM64.

.DESCRIPTION
    Requires matching build-rust.ps1 Release outputs and records their hashes
    together with the source inventory. The source zip is built next to the
    app zip and contains corresponding GPL-3.0 source. -VerifyOnly accepts
    a staging directory or app zip and optionally its -SourcePath. Explicit
    -Architecture and -Version constrain verification. -PassThru returns the
    staging path when building and the validated manifest when verifying.
#>
[CmdletBinding()]
param(
    [ValidateSet('x64', 'arm64')][string]$Architecture = 'x64',
    [string]$CliExe,
    [string]$GuiExe,
    [string]$OutputDirectory = (Join-Path $env:TEMP 'memreduct-rs-preview-package'),
    [string]$Version = '',
    [switch]$NoZip,
    [switch]$VerifyOnly,
    [switch]$PassThru,
    [string]$PackagePath = '',
    [string]$SourcePath = ''
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if (Test-Path variable:PSNativeCommandUseErrorActionPreference) {
    $PSNativeCommandUseErrorActionPreference = $false
}

. (Join-Path $PSScriptRoot 'memreduct-paths.ps1')
. (Join-Path $PSScriptRoot 'rust-preview-artifacts.ps1')
$repoRoot = Split-Path -Parent $PSScriptRoot
$tempRoot = Get-MrCanonicalPath ([IO.Path]::GetTempPath())
$cliName = 'memreduct-rs.exe'
$guiName = 'memreduct-rs-gui.exe'
$legacyPayload = @('app/memreduct-rs.exe', 'app/memreduct-rs-gui.exe',
    'app/memreduct.lng', 'app/LICENSE', 'README.txt')
$payloadFiles = $legacyPayload + 'app/portable.dat'
$previewMarker = 'MemReduct.RustPreview.Profile.v1'
$hashedFiles = $payloadFiles + 'manifest.json'
$packageFiles = $hashedFiles + 'SHA256SUMS.txt'

function Test-PreviewVersion([string]$Text) {
    return $Text -cmatch '^[0-9A-Za-z][0-9A-Za-z.-]{0,63}$' -and
        -not $Text.Contains('..') -and -not $Text.EndsWith('.')
}

function Assert-PreviewBinary($Info, [string]$Component, [string]$Target, [switch]$Legacy) {
    $expectedBinary = if ($Component -eq 'gui') { $guiName } else { $cliName }
    if ($Info -isnot [System.Management.Automation.PSCustomObject]) { throw "Invalid $Component buildInfo object" }
    $hasIdentity = $null -ne $Info.PSObject.Properties['binary'] -or $null -ne $Info.PSObject.Properties['features']
    if ($Legacy -and -not $hasIdentity) {
        Write-Warning "Legacy $Component metadata has no recorded binary/features."
    }
    elseif ($Info.binary -isnot [string] -or $Info.binary -cne $expectedBinary -or
        $Info.features -isnot [array] -or
        ($Component -eq 'cli' -and $Info.features.Length -ne 0) -or
        ($Component -eq 'gui' -and ($Info.features.Length -ne 1 -or
            $Info.features[0] -isnot [string] -or $Info.features[0] -cne 'gui'))) {
        throw "$Component build has unexpected binary/features (the bench GUI is excluded)"
    }
    if ($Info.target -isnot [string] -or $Info.target -cne $Target) { throw "$Component build target must be $Target" }
    if ($Info.cargoProfile -isnot [string] -or $Info.cargoProfile -cne 'release' -or
        $Info.locked -isnot [bool] -or -not $Info.locked) {
        throw "$Component build must be a locked Release"
    }
}

function Assert-PreviewImage([string]$Path, [string]$ExpectedArchitecture, [string]$ExpectedVersion, [string]$ExpectedBinary) {
    $pe = Get-MrPeHeader $Path
    if ($pe.architecture -cne $ExpectedArchitecture) {
        throw "PE machine $($pe.machine) is inconsistent with $($ExpectedArchitecture): $Path"
    }
    if ($pe.subsystem -cne 'WindowsGui' -or -not ($pe.resources -and $pe.aslr -and $pe.dep -and $pe.cfg)) {
        throw "Preview PE requires WindowsGui, .rsrc, ASLR, DEP and CFG: $Path"
    }
    # GetFileVersionInfoW can silently return empty metadata at MAX_PATH.
    # Extend only this already-canonical path, never a package entry name.
    $versionPath = $Path
    if ($IsWindows -and $Path.Length -ge 260) {
        if ($Path -match '^[A-Za-z]:\\') { $versionPath = '\\?\' + $Path }
        elseif ($Path -match '^\\\\(?![?.]\\)') { $versionPath = '\\?\UNC\' + $Path.Substring(2) }
    }
    $versionInfo = [Diagnostics.FileVersionInfo]::GetVersionInfo($versionPath)
    $internalName = [IO.Path]::GetFileNameWithoutExtension($ExpectedBinary)
    if (-not [string]::Equals($versionInfo.InternalName, $internalName, [StringComparison]::Ordinal) -or
        -not [string]::Equals($versionInfo.OriginalFilename, $ExpectedBinary, [StringComparison]::Ordinal) -or
        -not [string]::Equals($versionInfo.ProductName, 'Mem Reduct', [StringComparison]::Ordinal)) {
        throw "Preview PE identity mismatch for ${ExpectedBinary}: $Path"
    }
    if ($versionInfo.FileVersion -cne $ExpectedVersion -or $versionInfo.ProductVersion -cne $ExpectedVersion) {
        throw "Preview PE version differs from $($ExpectedVersion): $Path"
    }
    if ((Get-Item -LiteralPath $Path).Length -gt 1.5MB) {
        throw "Preview PE exceeds the 1.5 MiB size budget: $Path"
    }
}

function Get-PackageBuildInfo([string]$ExePath, [string]$Component, [string]$Target, [string]$SourceHash) {
    $infoPath = Join-Path (Split-Path -Parent $ExePath) 'build-info.json'
    if (-not (Test-Path -LiteralPath $infoPath -PathType Leaf)) {
        throw "build-info.json not found next to $Component exe: $infoPath"
    }
    $info = Get-Content -LiteralPath $infoPath -Raw | ConvertFrom-Json -NoEnumerate
    if ($info.schema -cne 'memreduct-rust-build/2' -or $info.success -isnot [bool] -or
        -not $info.success -or $info.component -cne $Component) {
        throw "build-info.json does not describe a successful current $Component build: $infoPath"
    }
    Assert-PreviewBinary $info $Component $Target
    if ($info.sourceSha256 -cne $SourceHash) {
        throw "$Component sources differ from the current snapshot; rebuild before packaging"
    }
    if ($info.artifact.sha256 -cne (Get-MrSha256 $ExePath) -or
        $info.artifact.sizeBytes -ne (Get-Item -LiteralPath $ExePath).Length) {
        throw "build-info.json artifact does not match $Component exe (sha/size): $infoPath"
    }
    $pdb = Get-MrCanonicalPath $info.symbols.path
    if (-not (Test-MrChildPath -Path $pdb -Root (Split-Path -Parent $ExePath)) -or
        $info.symbols.sha256 -cne (Get-MrSha256 $pdb)) {
        throw "build-info.json symbols do not match the $Component PDB: $infoPath"
    }
    return [ordered]@{
        buildInfoSha256 = Get-MrSha256 $infoPath
        timestampUtc = $info.timestampUtc
        finishedUtc = $info.finishedUtc
        target = $info.target
        binary = $info.binary
        features = @($info.features)
        cargoProfile = $info.cargoProfile
        locked = $info.locked
        offline = $info.offline
        sourceSha256 = $info.sourceSha256
        cargoLockSha256 = $info.cargoLockSha256
        cargoTomlSha256 = $info.cargoTomlSha256
        rustToolchainPin = $info.rustToolchainPin
        artifactSha256 = $info.artifact.sha256
        artifactSizeBytes = $info.artifact.sizeBytes
        symbolsSha256 = $info.symbols.sha256
    }
}

function Read-SumFile([string]$Root, [string[]]$Expected) {
    $map = [ordered]@{}
    foreach ($line in Get-Content -LiteralPath (Join-Path $Root 'SHA256SUMS.txt')) {
        if ([string]::IsNullOrWhiteSpace($line)) { continue }
        $match = [regex]::Match($line, '^([0-9a-fA-F]{64}) \*(.+)$')
        if (-not $match.Success) { throw "bad SHA256SUMS.txt line: $line" }
        $relative = $match.Groups[2].Value.Replace('\', '/')
        if ($Expected -cnotcontains $relative -or $map.Contains($relative)) {
            throw "unexpected or duplicate SHA256SUMS.txt path: $relative"
        }
        $map.Add($relative, $match.Groups[1].Value.ToLowerInvariant())
    }
    if ($map.Count -ne $Expected.Count) { throw 'SHA256SUMS.txt has an incomplete file set' }
    return $map
}

function Assert-PreviewFileSet([string]$Root, [string[]]$Expected) {
    $app = Join-Path $Root 'app'
    $rootItems = @(Get-ChildItem -LiteralPath $Root -Force)
    $appItem = $rootItems | Where-Object Name -ceq 'app'
    if ($null -eq $appItem -or -not $appItem.PSIsContainer -or
        ($appItem.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        throw 'Package requires an ordinary app directory'
    }
    $items = @($rootItems | Where-Object Name -cne 'app') + @(Get-ChildItem -LiteralPath $app -Force)
    if ($items.Count -ne $Expected.Count) { throw 'Package has an unexpected number of files' }
    foreach ($item in $items) {
        $path = [IO.Path]::GetRelativePath($Root, $item.FullName).Replace('\', '/')
        if ($item.PSIsContainer -or ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -or
            $Expected -cnotcontains $path -or $item.Length -gt 2MB) {
            throw "Unexpected package item: $path"
        }
    }
}

function Assert-PreviewManifestShape($Manifest) {
    # PowerShell coerces comparisons to the left-hand type. A JSON string
    # "false" can compare equal to $false yet be truthy in a later check.
    if ($Manifest -isnot [System.Management.Automation.PSCustomObject] -or
        ($Manifest.schema -isnot [long] -and $Manifest.schema -isnot [int]) -or $Manifest.schema -notin 1,2) {
        throw 'Invalid manifest object or schema'
    }
    foreach ($field in 'signed','autoUpdate','manualInstallOnly','productionReady','gitDirty') {
        $value = $Manifest.PSObject.Properties[$field]
        if ($field -eq 'gitDirty' -and $Manifest.schema -eq 1 -and $null -eq $value) { continue }
        if ($null -eq $value -or $value.Value -isnot [bool]) { throw "Expected boolean $field" }
    }
    foreach ($field in 'kind','channel','version','architecture','gitHead','cliSha256','guiSha256') {
        if ($Manifest.$field -isnot [string]) { throw "Expected string $field" }
    }
    if ($Manifest.buildInfo -isnot [System.Management.Automation.PSCustomObject] -or $Manifest.files -isnot [array]) {
        throw 'Invalid manifest buildInfo or files'
    }
    foreach ($item in $Manifest.files) {
        if ($item -isnot [System.Management.Automation.PSCustomObject] -or
            $item.path -isnot [string] -or $item.sha256 -isnot [string] -or
            ($item.size -isnot [long] -and $item.size -isnot [int])) { throw 'Invalid manifest file entry' }
    }
    if ($Manifest.schema -eq 2) {
        if ($Manifest.sources -isnot [array] -or $Manifest.sourceSha256 -isnot [string]) {
            throw 'Invalid manifest source inventory'
        }
        foreach ($item in $Manifest.sources) {
            if ($item -isnot [System.Management.Automation.PSCustomObject] -or
                $item.path -isnot [string] -or $item.sha256 -isnot [string]) { throw 'Invalid manifest source entry' }
        }
        if ($null -ne $Manifest.sourceArchive -and
            ($Manifest.sourceArchive -isnot [System.Management.Automation.PSCustomObject] -or
             $Manifest.sourceArchive.name -isnot [string] -or $Manifest.sourceArchive.sha256 -isnot [string])) {
            throw 'Invalid manifest sourceArchive object'
        }
    }
}

function Verify-PreviewRoot([string]$Root) {
    $marker = Join-Path $Root 'app/portable.dat'
    $portable = Test-Path -LiteralPath $marker -PathType Leaf
    $expectedPayload = if ($portable) { $payloadFiles } else { $legacyPayload }
    $expectedHashed = $expectedPayload + 'manifest.json'
    Assert-PreviewFileSet $Root ($expectedHashed + 'SHA256SUMS.txt')
    $sums = Read-SumFile $Root $expectedHashed
    foreach ($relative in $expectedHashed) {
        if ((Get-MrSha256 (Join-Path $Root $relative)) -cne $sums[$relative]) {
            throw "checksum mismatch: $relative"
        }
    }
    $manifest = Get-Content -LiteralPath (Join-Path $Root 'manifest.json') -Raw | ConvertFrom-Json -NoEnumerate
    Assert-PreviewManifestShape $manifest
    if ($manifest.kind -cne 'memreduct-rs-package' -or
        $manifest.channel -cne 'release-unsigned' -or $manifest.signed -ne $false -or
        $manifest.autoUpdate -ne $false -or $manifest.manualInstallOnly -ne $true -or
        $manifest.productionReady -ne $false) {
        throw 'manifest.json has unexpected schema/kind/channel/readiness fields'
    }
    if (-not (Test-PreviewVersion $manifest.version)) { throw 'manifest.json has invalid version' }
    if ($manifest.schema -eq 2) {
        if (-not $portable) { throw 'Preview is missing portable.dat' }
        $profileMode = $manifest.PSObject.Properties['profileMode']
        if ($profileMode) {
            $markerText = [Text.Encoding]::ASCII.GetString([IO.File]::ReadAllBytes($marker))
            if ($profileMode.Value -isnot [string] -or $profileMode.Value -cne 'isolated-portable' -or
                -not [string]::Equals($markerText, $previewMarker, [StringComparison]::Ordinal)) {
                throw 'Preview portable.dat does not match the isolated profile declared in the manifest'
            }
        }
        elseif ((Get-Item -LiteralPath $marker).Length -ne 0) {
            throw 'Legacy schema 2 requires an empty portable.dat'
        }
    }
    if ($manifest.architecture -cnotin @('x64', 'arm64')) { throw 'manifest.json has invalid architecture' }
    if ($manifest.gitHead -cnotmatch '^(?:[0-9a-f]{40}|unknown)$') { throw 'manifest.json has invalid gitHead' }
    if ($manifest.files.Length -ne $expectedPayload.Count) { throw 'manifest.json has an incomplete file set' }
    $seen = [Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
    foreach ($entry in $manifest.files) {
        $relative = [string]$entry.path
        if ($expectedPayload -cnotcontains $relative -or -not $seen.Add($relative)) {
            throw "unexpected or duplicate manifest file: $relative"
        }
        if ($entry.sha256 -cne $sums[$relative] -or $entry.size -ne (Get-Item -LiteralPath (Join-Path $Root $relative)).Length) {
            throw "manifest payload metadata mismatch: $relative"
        }
    }
    $target = Get-MrRustTarget $manifest.architecture
    foreach ($component in @('cli', 'gui')) {
        $info = $manifest.buildInfo.$component
        Assert-PreviewBinary $info $component $target -Legacy:($manifest.schema -eq 1)
        $binary = if ($component -eq 'cli') { $cliName } else { $guiName }
        $relative = "app/$binary"
        $image = Join-Path $Root $relative
        $shaProperty = $component + 'Sha256'
        if ($info.artifactSha256 -isnot [string] -or
            ($info.artifactSizeBytes -isnot [long] -and $info.artifactSizeBytes -isnot [int]) -or
            $manifest.$shaProperty -cne $sums[$relative] -or
            $info.artifactSha256 -cne $sums[$relative] -or
            $info.artifactSizeBytes -ne (Get-Item -LiteralPath $image).Length) {
            throw "$component buildInfo does not match the packaged exe"
        }
        if ($manifest.schema -eq 2) {
            Assert-PreviewImage $image $manifest.architecture $manifest.version $binary
            if ($info.sourceSha256 -isnot [string] -or $info.sourceSha256 -cne $manifest.sourceSha256) {
                throw "$component source hash mismatch"
            }
        }
        elseif ((Get-MrPeHeader $image).architecture -cne $manifest.architecture) {
            throw "Legacy package machine does not match $($manifest.architecture)"
        }
    }
    if ($manifest.schema -eq 2) {
        if ($manifest.sourceSha256 -cnotmatch '^[0-9a-f]{64}$' -or
            (Get-MrSourceHash @($manifest.sources)) -cne $manifest.sourceSha256) {
            throw 'Manifest source inventory hash mismatch'
        }
        $sourcePaths = @($manifest.sources.path)
        $essential = @(Get-MrRustSourceFiles) + @('rust/src/lib.rs', 'rust/src/main.rs',
            'rust/src/main_gui.rs', 'rust/resources/resource.rc', 'rust/resources/res/manifest.xml')
        foreach ($path in $essential) {
            if ($sourcePaths -cnotcontains $path) { throw "Manifest omitted required source: $path" }
        }
        # These payloads are copied verbatim. Their hashes must agree across both archives.
        foreach ($pair in @(@('app/memreduct.lng', 'bin/memreduct.lng'), @('app/LICENSE', 'LICENSE'))) {
            $payloadPath, $sourcePathInArchive = $pair
            $entries = @($manifest.sources | Where-Object path -ceq $sourcePathInArchive)
            if ($entries.Count -ne 1 -or $entries[0].sha256 -cne $sums[$payloadPath]) {
                throw "Payload differs from corresponding source: $payloadPath"
            }
        }
        $lockHash = ($manifest.sources | Where-Object path -ceq 'rust/Cargo.lock').sha256
        $tomlHash = ($manifest.sources | Where-Object path -ceq 'rust/Cargo.toml').sha256
        foreach ($info in @($manifest.buildInfo.cli, $manifest.buildInfo.gui)) {
            if ($info.cargoLockSha256 -cne $lockHash -or $info.cargoTomlSha256 -cne $tomlHash) {
                throw 'Manifest Cargo files do not match build-info'
            }
        }
        if ($null -ne $manifest.sourceArchive -and
            ($manifest.sourceArchive.name -cnotmatch '^[0-9A-Za-z.-]+-source\.zip$' -or
             $manifest.sourceArchive.sha256 -cnotmatch '^[0-9a-f]{64}$')) {
            throw 'Manifest source archive metadata is invalid'
        }
    }
    return $manifest
}

function Verify-PackagePath([string]$Path) {
    $full = Get-MrCanonicalPath $Path
    if (Test-Path -LiteralPath $full -PathType Container) {
        return Verify-PreviewRoot $full
    }
    if (-not (Test-Path -LiteralPath $full -PathType Leaf) -or -not $full.EndsWith('.zip', [StringComparison]::OrdinalIgnoreCase)) {
        throw "Package must be an existing zip or staging directory: $full"
    }
    $verifyRoot = Join-Path $tempRoot ('memreduct-rs-verify-' + [guid]::NewGuid().ToString('N'))
    $archive = [IO.Compression.ZipFile]::OpenRead($full)
    try {
        $seen = [Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
        foreach ($entry in $archive.Entries) {
            $name = $entry.FullName.Replace('\', '/')
            if (-not $seen.Add($name) -or $entry.Length -gt 2MB -or
                ($packageFiles -cnotcontains $name -and ($name -cne 'app/' -or $entry.Length -ne 0))) {
                throw "Unexpected or duplicate zip entry: $name"
            }
        }
        if (-not $seen.IsSupersetOf([string[]]($legacyPayload + 'manifest.json' + 'SHA256SUMS.txt'))) {
            throw 'Package zip has an incomplete file set'
        }
        [IO.Compression.ZipFileExtensions]::ExtractToDirectory($archive, $verifyRoot, $false)
        return Verify-PreviewRoot $verifyRoot
    }
    finally {
        $archive.Dispose()
        if (Test-Path -LiteralPath $verifyRoot) {
            $resolved = Get-MrCanonicalPath $verifyRoot
            if ($resolved -cne $verifyRoot -or -not (Test-MrChildPath -Path $resolved -Root $tempRoot)) {
                throw "Verification directory moved outside its expected location: $resolved"
            }
            Remove-Item -LiteralPath $resolved -Recurse -Force
        }
    }
}

function Verify-SourceArchive([string]$Path, $Manifest) {
    if ($Manifest.schema -ne 2 -or $null -eq $Manifest.sourceArchive) {
        throw 'This manifest does not describe a source archive'
    }
    if ((Get-MrSha256 $Path) -cne $Manifest.sourceArchive.sha256) { throw 'Source archive hash mismatch' }
    $expected = [Collections.Generic.Dictionary[string,string]]::new([StringComparer]::Ordinal)
    foreach ($source in $Manifest.sources) { $expected.Add($source.path, $source.sha256) }
    $archive = [IO.Compression.ZipFile]::OpenRead($Path)
    try {
        foreach ($entry in $archive.Entries) {
            if ($entry.Length -gt 2MB -or -not $expected.ContainsKey($entry.FullName)) {
                throw "Unexpected or duplicate source entry: $($entry.FullName)"
            }
            $stream = $entry.Open()
            try { $hash = (Get-FileHash -InputStream $stream -Algorithm SHA256).Hash.ToLowerInvariant() }
            finally { $stream.Dispose() }
            if ($hash -cne $expected[$entry.FullName]) { throw "Source entry mismatch: $($entry.FullName)" }
            [void]$expected.Remove($entry.FullName)
        }
        if ($expected.Count -ne 0) { throw 'Source archive is incomplete' }
    }
    finally { $archive.Dispose() }
}

if ($VerifyOnly) {
    if ([string]::IsNullOrWhiteSpace($PackagePath)) { throw '-VerifyOnly requires -PackagePath <zip-or-staging-directory>' }
    $manifest = Verify-PackagePath $PackagePath
    if ($PSBoundParameters.ContainsKey('Architecture') -and $manifest.architecture -ine $Architecture) {
        throw "Package architecture $($manifest.architecture) does not match requested architecture $Architecture"
    }
    if ($PSBoundParameters.ContainsKey('Version') -and
        -not [string]::Equals($manifest.version, $Version, [StringComparison]::Ordinal)) {
        throw "Package version $($manifest.version) does not match requested version $Version"
    }
    if ($SourcePath) { Verify-SourceArchive (Get-MrCanonicalPath $SourcePath) $manifest }
    Write-Host "Verify-only OK: $PackagePath ($($manifest.architecture), schema $($manifest.schema))"
    Write-Host ("Verified {0} manifest files and {1} SHA256SUMS entries." -f $manifest.files.Count, ($manifest.files.Count + 1))
    if ($PassThru) { $manifest }
    exit 0
}

$cargoVersion = Get-MrRustVersion $repoRoot
if (-not $Version) { $Version = $cargoVersion }
if (-not (Test-PreviewVersion $Version)) { throw "Version must be a safe short token: $Version" }
if ($Version -cne $cargoVersion) { throw "Version must match Cargo.toml ($cargoVersion)" }

$suffix = if ($Architecture -eq 'arm64') { '-arm64' } else { '' }
if (-not $CliExe) { $CliExe = Join-Path $tempRoot "memreduct-rs$suffix\$cliName" }
if (-not $GuiExe) { $GuiExe = Join-Path $tempRoot "memreduct-rs-gui$suffix\$guiName" }
$cli = Get-MrCanonicalPath $CliExe
$gui = Get-MrCanonicalPath $GuiExe
$outFull = Get-MrCanonicalPath $OutputDirectory
$repoFull = Get-MrCanonicalPath $repoRoot
foreach ($path in @($cli, $gui, $outFull)) {
    if (-not (Test-MrChildPath -Path $path -Root $tempRoot)) { throw "Preview path must resolve under OS temp: $path" }
}
if ($outFull -eq $repoFull -or (Test-MrChildPath -Path $outFull -Root $repoFull)) {
    throw "OutputDirectory must be outside the repository: $outFull"
}

$sources = @(Get-MrRustSources $repoRoot)
$sourceHash = Get-MrSourceHash $sources
$target = Get-MrRustTarget $Architecture
$cliInfo = Get-PackageBuildInfo $cli cli $target $sourceHash
$guiInfo = Get-PackageBuildInfo $gui gui $target $sourceHash
Assert-PreviewImage $cli $Architecture $Version $cliName
Assert-PreviewImage $gui $Architecture $Version $guiName

$gitHead = 'unknown'
$gitDirty = $true
if (Test-Path -LiteralPath (Join-Path $repoRoot '.git')) {
    $savedGitConfigCount = [Environment]::GetEnvironmentVariable('GIT_CONFIG_COUNT', 'Process')
    try {
        [Environment]::SetEnvironmentVariable('GIT_CONFIG_COUNT', $null, 'Process')
        $head = & git -C $repoRoot rev-parse --verify HEAD 2>$null
        if ($LASTEXITCODE -eq 0 -and $head -cmatch '^[0-9a-f]{40}$') {
            $gitHead = $head
            $status = @(& git -C $repoRoot status --porcelain 2>$null)
            if ($LASTEXITCODE -eq 0) { $gitDirty = $status.Count -gt 0 }
        }
    }
    finally { [Environment]::SetEnvironmentVariable('GIT_CONFIG_COUNT', $savedGitConfigCount, 'Process') }
}

$stageName = "MemReduct-$Version-$Architecture-portable"
$stage = Join-Path $outFull $stageName
foreach ($target in $stage,"$stage.zip","$stage-source.zip") {
    if (Test-Path -LiteralPath $target) { throw "Release output already exists: $target" }
}
$app = Join-Path $stage 'app'
New-Item -ItemType Directory -Path $app | Out-Null
Copy-Item -LiteralPath $cli -Destination (Join-Path $app $cliName)
Copy-Item -LiteralPath $gui -Destination (Join-Path $app $guiName)
Copy-Item -LiteralPath (Join-Path $repoRoot 'bin\memreduct.lng') -Destination $app
Copy-Item -LiteralPath (Join-Path $repoRoot 'LICENSE') -Destination $app
[IO.File]::WriteAllText((Join-Path $app 'portable.dat'), $previewMarker, [Text.Encoding]::ASCII)

$sourceInfo = $null
if (-not $NoZip) {
    $sourceZip = Join-Path $outFull "$stageName-source.zip"
    $archive = [IO.Compression.ZipFile]::Open($sourceZip, [IO.Compression.ZipArchiveMode]::Create)
    try {
        foreach ($source in $sources) {
            [void][IO.Compression.ZipFileExtensions]::CreateEntryFromFile(
                $archive, (Join-Path $repoRoot $source.path), $source.path, [IO.Compression.CompressionLevel]::Optimal)
        }
    }
    finally { $archive.Dispose() }
    $sourceInfo = [ordered]@{ name = Split-Path -Leaf $sourceZip; sha256 = Get-MrSha256 $sourceZip }
}
$sourceNote = if ($sourceInfo) { "Corresponding GPL-3.0 source: $($sourceInfo.name)" } else { "Source inventory: manifest.json" }
@"
Mem Reduct Rust $Version ($Architecture) \u00b7 Portable
https://github.com/MrRazull/memreduct/releases/tag/v$Version

\u0420\u0430\u0441\u043f\u0430\u043a\u0443\u0439\u0442\u0435 \u0430\u0440\u0445\u0438\u0432 \u0446\u0435\u043b\u0438\u043a\u043e\u043c \u0432 \u043e\u0442\u0434\u0435\u043b\u044c\u043d\u0443\u044e \u043f\u0430\u043f\u043a\u0443 \u0441 \u043f\u0440\u0430\u0432\u043e\u043c \u0437\u0430\u043f\u0438\u0441\u0438.
\u041e\u0442\u043a\u0440\u043e\u0439\u0442\u0435 app\memreduct-rs-gui.exe. \u0423\u0441\u0442\u0430\u043d\u043e\u0432\u043a\u0430 \u043d\u0435 \u0442\u0440\u0435\u0431\u0443\u0435\u0442\u0441\u044f.
\u0420\u0443\u0441\u0441\u043a\u0438\u0439 \u044f\u0437\u044b\u043a \u043c\u043e\u0436\u043d\u043e \u0432\u044b\u0431\u0440\u0430\u0442\u044c \u0447\u0435\u0440\u0435\u0437 F2 \u2192 General \u2192 Select language \u2192 \u0420\u0443\u0441\u0441\u043a\u0438\u0439 \u2192 Apply.
\u0417\u0430\u043a\u0440\u044b\u0442\u0438\u0435 \u043e\u043a\u043d\u0430 \u0441\u0432\u043e\u0440\u0430\u0447\u0438\u0432\u0430\u0435\u0442 \u043f\u0440\u043e\u0433\u0440\u0430\u043c\u043c\u0443 \u0432 \u0442\u0440\u0435\u0439. \u0414\u043b\u044f \u043f\u043e\u043b\u043d\u043e\u0433\u043e \u0432\u044b\u0445\u043e\u0434\u0430 \u0432\u044b\u0431\u0435\u0440\u0438\u0442\u0435
\u00ab\u0412\u044b\u0439\u0442\u0438\u00bb \u0432 \u043c\u0435\u043d\u044e \u0437\u043d\u0430\u0447\u043a\u0430 \u0440\u044f\u0434\u043e\u043c \u0441 \u0447\u0430\u0441\u0430\u043c\u0438.

\u041f\u043e \u043d\u0430\u0436\u0430\u0442\u0438\u044e \u00ab\u041e\u0447\u0438\u0441\u0442\u0438\u0442\u044c \u043f\u0430\u043c\u044f\u0442\u044c\u00bb \u043d\u0430\u0447\u0438\u043d\u0430\u0435\u0442\u0441\u044f \u043e\u0447\u0438\u0441\u0442\u043a\u0430. Windows \u043c\u043e\u0436\u0435\u0442 \u0437\u0430\u043f\u0440\u043e\u0441\u0438\u0442\u044c
\u043f\u0440\u0430\u0432\u0430 \u0430\u0434\u043c\u0438\u043d\u0438\u0441\u0442\u0440\u0430\u0442\u043e\u0440\u0430. \u041d\u0435\u043a\u043e\u0442\u043e\u0440\u044b\u0435 \u043e\u043f\u0435\u0440\u0430\u0446\u0438\u0438 \u0432\u0440\u0435\u043c\u0435\u043d\u043d\u043e \u0437\u0430\u043c\u0435\u0434\u043b\u044f\u044e\u0442 \u043a\u043e\u043c\u043f\u044c\u044e\u0442\u0435\u0440.
\u0414\u043b\u044f \u043f\u0440\u043e\u0441\u043c\u043e\u0442\u0440\u0430 \u0431\u0435\u0437 \u0432\u044b\u043f\u043e\u043b\u043d\u0435\u043d\u0438\u044f \u0449\u0451\u043b\u043a\u043d\u0438\u0442\u0435 \u043f\u0440\u0430\u0432\u043e\u0439 \u043a\u043d\u043e\u043f\u043a\u043e\u0439 \u043f\u043e \u043a\u043d\u043e\u043f\u043a\u0435 \u043e\u0447\u0438\u0441\u0442\u043a\u0438.
\u0423\u0442\u0438\u043b\u0438\u0442\u0430 \u043d\u0435 \u043f\u043e\u0434\u043f\u0438\u0441\u0430\u043d\u0430. \u041d\u0435 \u043e\u0442\u043a\u043b\u044e\u0447\u0430\u0439\u0442\u0435 \u0437\u0430\u0449\u0438\u0442\u0443 Windows.

Extract the whole ZIP to its own writable folder, then open
app\memreduct-rs-gui.exe. Close hides the window. Choose Exit in the tray
menu to quit. F2 opens Settings. Right-click the cleanup button to inspect
the plan. Clicking the main button starts cleanup and may prompt for
administrator access. Re-reading evicted pages can slow applications down.
These binaries are unsigned. Keep Windows security protections enabled.

\u041e\u0431\u043d\u043e\u0432\u043b\u0435\u043d\u0438\u0435 / Update
\u0417\u0430\u0432\u0435\u0440\u0448\u0438\u0442\u0435 \u0440\u0430\u0431\u043e\u0442\u0443 \u0441\u0442\u0430\u0440\u043e\u0439 \u043a\u043e\u043f\u0438\u0438. \u0421\u043e\u0445\u0440\u0430\u043d\u0438\u0442\u0435 \u0440\u0435\u0437\u0435\u0440\u0432\u043d\u0443\u044e \u043a\u043e\u043f\u0438\u044e \u043f\u0430\u043f\u043a\u0438.
\u0420\u0430\u0441\u043f\u0430\u043a\u0443\u0439\u0442\u0435 \u043d\u043e\u0432\u0443\u044e \u0432\u0435\u0440\u0441\u0438\u044e \u043e\u0442\u0434\u0435\u043b\u044c\u043d\u043e \u0438 \u043f\u0435\u0440\u0435\u043d\u0435\u0441\u0438\u0442\u0435 \u0432 \u043d\u0435\u0451 \u0442\u043e\u043b\u044c\u043a\u043e \u0444\u0430\u0439\u043b \u043d\u0430\u0441\u0442\u0440\u043e\u0435\u043a
app\memreduct-rs-preview.ini. \u041e\u0441\u0442\u0430\u0432\u044c\u0442\u0435 \u043d\u043e\u0432\u044b\u0439 app\portable.dat \u043d\u0430 \u043c\u0435\u0441\u0442\u0435.
Exit the previous copy. Back up the folder, extract this version separately
and copy only app\memreduct-rs-preview.ini if you want to keep settings.
The original app\portable.dat selects the local profile for both binaries.
Automatic cleanup requires an elevated GUI with --enable-preview-auto and
an enabled trigger in Settings. There is no automatic updater.

Read-only CLI examples
app\memreduct-rs.exe --version
app\memreduct-rs.exe --status --json
app\memreduct-rs.exe --clean --dry-run --json

GPL-3.0-only \u00b7 app\LICENSE
Commit $gitHead (dirty=$gitDirty)
$sourceNote
SHA256SUMS.txt covers the payload and manifest. To verify both ZIPs, use
scripts/package-rust-preview.ps1 from the corresponding source archive with
-VerifyOnly -PackagePath <portable-zip> -SourcePath <source-zip>.
"@ | Set-Content -LiteralPath (Join-Path $stage 'README.txt') -Encoding utf8NoBOM

$files = foreach ($relative in $payloadFiles) {
    $path = Join-Path $stage $relative
    [ordered]@{ path = $relative; size = (Get-Item -LiteralPath $path).Length; sha256 = Get-MrSha256 $path }
}
$manifest = [ordered]@{
    schema = 2
    kind = 'memreduct-rs-package'
    channel = 'release-unsigned'
    version = $Version
    architecture = $Architecture
    generatedUtc = [DateTime]::UtcNow.ToString('o')
    gitHead = $gitHead
    gitDirty = $gitDirty
    signed = $false
    autoUpdate = $false
    manualInstallOnly = $true
    productionReady = $false
    profileMode = 'isolated-portable'
    cliSha256 = $cliInfo.artifactSha256
    guiSha256 = $guiInfo.artifactSha256
    buildInfo = [ordered]@{ cli = $cliInfo; gui = $guiInfo }
    files = @($files)
    sourceSha256 = $sourceHash
    sources = $sources
    sourceArchive = $sourceInfo
}
$manifestPath = Join-Path $stage 'manifest.json'
$manifest | ConvertTo-Json -Depth 12 | Set-Content -LiteralPath $manifestPath -Encoding utf8NoBOM
$sums = @($files | ForEach-Object { "$($_.sha256) *$($_.path)" })
$sums += "$(Get-MrSha256 $manifestPath) *manifest.json"
Set-Content -LiteralPath (Join-Path $stage 'SHA256SUMS.txt') -Value $sums -Encoding ascii

[void](Verify-PackagePath $stage)
Write-Host "Staging verified: $stage"
if ($NoZip) {
    if ($PassThru) { $stage }
    exit 0
}
$zip = Join-Path $outFull "$stageName.zip"
[IO.Compression.ZipFile]::CreateFromDirectory($stage, $zip, [IO.Compression.CompressionLevel]::Optimal, $false)
$verified = Verify-PackagePath $zip
Verify-SourceArchive $sourceZip $verified
Write-Host "Zip: $zip"
Write-Host ("Zip size: {0} bytes" -f (Get-Item -LiteralPath $zip).Length)
Write-Host "Zip SHA-256: $(Get-MrSha256 $zip)"
Write-Host "Source zip: $sourceZip"
Write-Host "Source SHA-256: $($sourceInfo.sha256)"
Write-Host ("Verified {0} manifest files and {1} SHA256SUMS entries." -f $payloadFiles.Count, $hashedFiles.Count)
if ($PassThru) { $stage }
exit 0
