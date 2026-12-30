#Requires -Version 7.0
<#
.SYNOPSIS
    Negative/positive self-test for the preview package verifier (TEMP-only).

.DESCRIPTION
    Creates an app and source zip, checks -VerifyOnly on both and on the
    staging directory, then exercises verification failures for corruption,
    unexpected files, mismatched versions, architectures, PE roles and resources.
    With -PackagePath, uses an existing app ZIP and its sibling -source.zip
    and skips the checks that need the original build directory.
    No network, installation, signing or real cleanup is involved;
    all artifacts and tampered copies are under a unique OS-temp directory.
#>
[CmdletBinding(DefaultParameterSetName = 'Build')]
param(
    [string]$WorkDirectory = (Join-Path $env:TEMP ('memreduct-rs-package-test-' + [guid]::NewGuid().ToString('N'))),
    [ValidateSet('x64', 'arm64')][string]$Architecture = 'x64',
    [Parameter(ParameterSetName = 'Build')][string]$CliExe,
    [Parameter(ParameterSetName = 'Build')][string]$GuiExe,
    [Parameter(Mandatory, ParameterSetName = 'Prebuilt')][string]$PackagePath,
    [switch]$KeepArtifacts
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if (Test-Path variable:PSNativeCommandUseErrorActionPreference) {
    $PSNativeCommandUseErrorActionPreference = $false
}
. (Join-Path $PSScriptRoot 'memreduct-paths.ps1')
. (Join-Path $PSScriptRoot 'rust-preview-artifacts.ps1')
$packageScript = Join-Path $PSScriptRoot 'package-rust-preview.ps1'
$tempRoot = Get-MrCanonicalPath ([IO.Path]::GetTempPath())
$work = Get-MrCanonicalPath $WorkDirectory
if (-not (Test-MrChildPath -Path $work -Root $tempRoot)) {
    throw "WorkDirectory must be inside the OS temp directory ($tempRoot); got $work"
}
if (Test-Path -LiteralPath $work) { throw "WorkDirectory already exists: $work" }
New-Item -ItemType Directory -Path $work -Force | Out-Null

$log = Join-Path $work 'last-package.log'
$suffix = if ($Architecture -eq 'arm64') { '-arm64' } else { '' }
if (-not $CliExe) { $CliExe = Join-Path $tempRoot "memreduct-rs$suffix\memreduct-rs.exe" }
if (-not $GuiExe) { $GuiExe = Join-Path $tempRoot "memreduct-rs-gui$suffix\memreduct-rs-gui.exe" }
$buildArgs = @('-Architecture', $Architecture, '-CliExe', $CliExe, '-GuiExe', $GuiExe)
function Invoke-Package {
    param([string[]]$Arguments, [string]$ExpectedError)
    & pwsh -NoProfile -File $packageScript @Arguments *> $log
    $code = $LASTEXITCODE
    if ($ExpectedError) {
        $found = Select-String -LiteralPath $log -SimpleMatch $ExpectedError -Quiet
        if ($code -eq 0 -or -not $found) {
            Get-Content -LiteralPath $log -Tail 25 | ForEach-Object { Write-Host $_ }
            throw "Expected rejection '$ExpectedError' (exit $code): $($Arguments -join ' ')"
        }
    }
    elseif ($code -ne 0) {
        Get-Content -LiteralPath $log -Tail 25 | ForEach-Object { Write-Host $_ }
        throw "package script failed (exit $code): $($Arguments -join ' ')"
    }
}

function Test-PreviewBuildInputs {
    # These cases require matching build-info.json files from the build tree.
    $benchDir = Join-Path $work 'bench-gui-input'
    New-Item -ItemType Directory -Path $benchDir -Force | Out-Null
    $guiInfoSource = Join-Path (Split-Path -Parent $GuiExe) 'build-info.json'
    $fixtureExe = Join-Path $benchDir 'memreduct-rs-gui.exe'
    Copy-Item -LiteralPath $GuiExe -Destination $fixtureExe
    $fixtureArgs = @('-NoZip', '-Architecture', $Architecture, '-CliExe', $CliExe,
        '-GuiExe', $fixtureExe, '-OutputDirectory', (Join-Path $work 'bad-input-output'))
    foreach ($case in @('bench-gui', 'wrong-target', 'debug-profile', 'unlocked', 'stale-source')) {
        $info = Get-Content -LiteralPath $guiInfoSource -Raw | ConvertFrom-Json
        $expected = switch ($case) {
            'bench-gui' { $info.features = @('gui', 'bench'); 'unexpected binary/features' }
            'wrong-target' { $info.target = Get-MrRustTarget $otherArchitecture; 'build target must be' }
            'debug-profile' { $info.cargoProfile = 'dev'; 'must be a locked Release' }
            'unlocked' { $info.locked = $false; 'must be a locked Release' }
            'stale-source' { $info.sourceSha256 = '0' * 64; 'sources differ from the current snapshot' }
        }
        $info | ConvertTo-Json -Depth 10 | Set-Content -LiteralPath (Join-Path $benchDir 'build-info.json') -Encoding utf8NoBOM
        Invoke-Package -Arguments $fixtureArgs -ExpectedError $expected
        Write-Host "PASS rejected $case build-info"
    }
}

function Write-PreviewFixtureManifest([string]$Root, $Metadata) {
    # -InputObject preserves a one-element root array for malformed fixtures.
    $path = Join-Path $Root 'manifest.json'
    ConvertTo-Json -InputObject $Metadata -Depth 20 | Set-Content -LiteralPath $path -Encoding utf8NoBOM
    $sums = @($Metadata.files | ForEach-Object { "$($_.sha256) *$($_.path)" })
    $sums += "$(Get-MrSha256 $path) *manifest.json"
    Set-Content -LiteralPath (Join-Path $Root 'SHA256SUMS.txt') -Value $sums -Encoding ascii
}

function Test-PreviewManifestShape([string]$Stage) {
    $candidate = Join-Path $work 'shape'
    Copy-Item -LiteralPath $Stage -Destination $candidate -Recurse
    $original = Get-Content -LiteralPath (Join-Path $Stage 'manifest.json') -Raw
    # Only the manifest and its digest change. Preserve the known-good
    # payload checksum lines even while deliberately breaking files[].
    $sums = @(Get-Content -LiteralPath (Join-Path $Stage 'SHA256SUMS.txt') |
        Where-Object { $_ -notmatch ' \*manifest\.json$' })
    $path = Join-Path $candidate 'manifest.json'
    foreach ($case in 'wrapped-manifest','string-schema','string-signed','numeric-autoUpdate',
        'numeric-manualInstallOnly','string-productionReady','numeric-gitDirty','missing-gitDirty',
        'array-channel','scalar-files','array-file-path','string-file-size','scalar-sources','array-source-path',
        'array-sourceArchive','array-buildInfo','scalar-gui-features','nested-gui-features',
        'null-cli-features','blank-cli-feature','bench-gui-features') {
        $m = $original | ConvertFrom-Json
        $expected = switch ($case) {
            'wrapped-manifest' { $m = @($m); 'Invalid manifest object or schema' }
            'string-schema' { $m.schema = '2'; 'Invalid manifest object or schema' }
            'string-signed' { $m.signed = 'false'; 'Expected boolean signed' }
            'numeric-autoUpdate' { $m.autoUpdate = 0; 'Expected boolean autoUpdate' }
            'numeric-manualInstallOnly' { $m.manualInstallOnly = 1; 'Expected boolean manualInstallOnly' }
            'string-productionReady' { $m.productionReady = 'false'; 'Expected boolean productionReady' }
            'numeric-gitDirty' { $m.gitDirty = 0; 'Expected boolean gitDirty' }
            'missing-gitDirty' { $m.PSObject.Properties.Remove('gitDirty'); 'Expected boolean gitDirty' }
            'array-channel' { $m.channel = @($m.channel); 'Expected string channel' }
            'scalar-files' { $m.files = $m.files[0]; 'Invalid manifest buildInfo or files' }
            'array-file-path' { $m.files[0].path = @($m.files[0].path); 'Invalid manifest file entry' }
            'string-file-size' { $m.files[0].size = [string]$m.files[0].size; 'Invalid manifest file entry' }
            'scalar-sources' { $m.sources = $m.sources[0]; 'Invalid manifest source inventory' }
            'array-source-path' { $m.sources[0].path = @($m.sources[0].path); 'Invalid manifest source entry' }
            'array-sourceArchive' { $m.sourceArchive = @($m.sourceArchive); 'Invalid manifest sourceArchive object' }
            'array-buildInfo' { $m.buildInfo = @($m.buildInfo); 'Invalid manifest buildInfo or files' }
            'scalar-gui-features' { $m.buildInfo.gui.features = 'gui'; 'unexpected binary/features' }
            'nested-gui-features' { $m.buildInfo.gui.features = ,@('gui'); 'unexpected binary/features' }
            'null-cli-features' { $m.buildInfo.cli.features = $null; 'unexpected binary/features' }
            'blank-cli-feature' { $m.buildInfo.cli.features = @(''); 'unexpected binary/features' }
            'bench-gui-features' { $m.buildInfo.gui.features = @('gui','bench'); 'unexpected binary/features' }
        }
        ConvertTo-Json -InputObject $m -Depth 20 | Set-Content -LiteralPath $path -Encoding utf8NoBOM
        $sums + "$(Get-MrSha256 $path) *manifest.json" |
            Set-Content -LiteralPath (Join-Path $candidate 'SHA256SUMS.txt') -Encoding ascii
        Invoke-Package -Arguments @('-VerifyOnly', '-PackagePath', $candidate, '-SourcePath', "$Stage-source.zip") -ExpectedError $expected
        Write-Host "PASS rejected $case with updated manifest hash"
    }

    foreach ($schema in 1,2) {
        $legacy = Join-Path $work "legacy-$schema"
        Copy-Item -LiteralPath $Stage -Destination $legacy -Recurse
        $m = $original | ConvertFrom-Json
        $m.PSObject.Properties.Remove('profileMode')
        $marker = Join-Path $legacy 'app/portable.dat'
        if ($schema -eq 1) {
            $m.schema = 1
            foreach ($component in 'cli','gui') {
                $m.buildInfo.$component.PSObject.Properties.Remove('binary')
                $m.buildInfo.$component.PSObject.Properties.Remove('features')
            }
            $m.files = @($m.files | Where-Object path -CNE 'app/portable.dat')
            [IO.File]::Delete($marker)
        } else {
            [IO.File]::WriteAllBytes($marker,[byte[]]@())
            $record = $m.files | Where-Object path -CEQ 'app/portable.dat'
            $record.size = 0
            $record.sha256 = Get-MrSha256 $marker
        }
        Write-PreviewFixtureManifest $legacy $m
        Invoke-Package -Arguments @('-VerifyOnly', '-PackagePath', $legacy, '-Architecture', $Architecture)
        Write-Host "PASS legacy schema $schema staging verify"
    }
}

$result = $false
try {
    if ($PackagePath) {
        if (-not $PackagePath.EndsWith('.zip', [StringComparison]::OrdinalIgnoreCase)) { throw 'Expected an app ZIP' }
        $stage = Join-Path $work 'prebuilt-stage'
        Copy-Item -LiteralPath $PackagePath -Destination "$stage.zip"
        Copy-Item -LiteralPath ($PackagePath -replace '\.zip$', '-source.zip') -Destination "$stage-source.zip"
        Invoke-Package -Arguments @('-VerifyOnly', '-Architecture', $Architecture,
            '-PackagePath', "$stage.zip", '-SourcePath', "$stage-source.zip")
        [IO.Compression.ZipFile]::ExtractToDirectory("$stage.zip", $stage)
    }
    else {
        Invoke-Package -Arguments ($buildArgs + @('-OutputDirectory', $work))
        $stage = @(Get-ChildItem -LiteralPath $work -Directory | Where-Object Name -like 'MemReduct-*-portable' | Sort-Object LastWriteTime | Select-Object -Last 1)[0].FullName
        if ([string]::IsNullOrEmpty($stage)) { throw 'staging directory not found' }
    }

    Invoke-Package -Arguments @('-VerifyOnly', '-PackagePath', $stage)
    Write-Host 'PASS baseline staging verify'
    $guide = [IO.File]::ReadAllText((Join-Path $stage 'README.txt'), [Text.UTF8Encoding]::new($false,$true))
    if (!$guide.Contains('Распакуйте архив целиком') -or !$guide.Contains('Extract the whole ZIP') -or
        !$guide.Contains('app\memreduct-rs-gui.exe') -or $guide -cmatch '\\u[0-9a-fA-F]{4}' -or
        $guide.Contains([char]0xfffd)) {
        throw 'Expected a readable UTF-8 portable guide in Russian and English'
    }
    Write-Host 'PASS UTF-8 portable guide and desktop launch instructions'
    # Exercise both VERSIONINFO reads beyond MAX_PATH, including rejection
    # of a role swap with regenerated hashes in the same deep directory.
    $longRoot = Join-Path $work 'long-path'
    while ($longRoot.Length -lt 240) { $longRoot = Join-Path $longRoot ('x' * 48) }
    New-Item -ItemType Directory -Path $longRoot -Force | Out-Null
    $longStage = Join-Path $longRoot 'valid'
    Copy-Item -LiteralPath $stage -Destination $longStage -Recurse
    Invoke-Package -Arguments @('-VerifyOnly', '-PackagePath', $longStage, '-Architecture', $Architecture)
    Write-Host 'PASS long-path staging verify'
    $version = Get-MrRustVersion (Split-Path -Parent $PSScriptRoot)
    $otherArchitecture = if ($Architecture -eq 'x64') { 'arm64' } else { 'x64' }
    Invoke-Package -Arguments @('-VerifyOnly', '-PackagePath', $stage, '-Architecture', $Architecture, '-Version', $version)
    Invoke-Package -Arguments @('-VerifyOnly', '-PackagePath', $stage, '-Architecture', $otherArchitecture) -ExpectedError 'does not match requested architecture'
    Invoke-Package -Arguments @('-VerifyOnly', '-PackagePath', $stage, '-Version', '0.0.0-mismatch') -ExpectedError 'does not match requested version'
    Write-Host 'PASS VerifyOnly honors explicit architecture and version'

    # Recompute the entire payload metadata chain. Each failure must come from
    # a semantic check, even with a valid and unchanged corresponding source ZIP.
    foreach ($case in @('trailing-nul', 'utf8-bom', 'cli-as-gui', 'gui-as-cli', 'changed-locale', 'changed-license')) {
        $candidate = if ($case -eq 'cli-as-gui') { Join-Path $longRoot $case } else { Join-Path $work $case }
        Copy-Item -LiteralPath $stage -Destination $candidate -Recurse
        $manifestPath = Join-Path $candidate 'manifest.json'
        $manifest = Get-Content -LiteralPath $manifestPath -Raw | ConvertFrom-Json
        $component = $null
        if ($case -in @('cli-as-gui', 'gui-as-cli')) {
            $replacement, $component = $case -split '-as-'
            $relative = 'app/' + $manifest.buildInfo.$component.binary
            $other = Join-Path $candidate ('app/' + $manifest.buildInfo.$replacement.binary)
            Copy-Item -LiteralPath $other -Destination (Join-Path $candidate $relative) -Force
            $expected = 'Preview PE identity mismatch'
        }
        elseif ($case -in @('changed-locale', 'changed-license')) {
            $relative = if ($case -eq 'changed-locale') { 'app/memreduct.lng' } else { 'app/LICENSE' }
            [IO.File]::AppendAllText((Join-Path $candidate $relative), 'TAMPERED')
            $expected = 'Payload differs from corresponding source'
        }
        else {
            $relative = 'app/portable.dat'
            $markerPath = Join-Path $candidate $relative
            $markerBytes = [IO.File]::ReadAllBytes($markerPath)
            $invalidBytes = if ($case -eq 'trailing-nul') { $markerBytes + [byte]0 }
                            else { [Text.Encoding]::UTF8.GetPreamble() + $markerBytes }
            [IO.File]::WriteAllBytes($markerPath, $invalidBytes)
            $expected = 'does not match the isolated profile'
        }
        $entry = $manifest.files | Where-Object path -ceq $relative
        $changed = Join-Path $candidate $relative
        $entry.size = (Get-Item -LiteralPath $changed).Length
        $entry.sha256 = Get-MrSha256 $changed
        if ($component) {
            $manifest.($component + 'Sha256') = $entry.sha256
            $manifest.buildInfo.$component.artifactSha256 = $entry.sha256
            $manifest.buildInfo.$component.artifactSizeBytes = $entry.size
        }
        Write-PreviewFixtureManifest $candidate $manifest
        Invoke-Package -Arguments @('-VerifyOnly', '-PackagePath', $candidate, '-SourcePath', "$stage-source.zip") -ExpectedError $expected
        Write-Host "PASS rejected $case with updated checksums"
    }

    foreach ($case in @('bad-readme', 'bad-manifest', 'bad-extra')) {
        $candidate = Join-Path $work $case
        Copy-Item -LiteralPath $stage -Destination $candidate -Recurse
        switch ($case) {
            'bad-readme' { Add-Content -LiteralPath (Join-Path $candidate 'README.txt') -Value 'TAMPERED' }
            'bad-manifest' { Add-Content -LiteralPath (Join-Path $candidate 'manifest.json') -Value ' ' }
            'bad-extra' { Set-Content -LiteralPath (Join-Path $candidate 'extra.txt') -Value 'extra' }
        }
        $expected = if ($case -eq 'bad-extra') { 'unexpected number of files' } else { 'checksum mismatch' }
        Invoke-Package -Arguments @('-VerifyOnly', '-PackagePath', $candidate) -ExpectedError $expected
        Write-Host "PASS rejected $case"
    }

    Test-PreviewManifestShape $stage

    if (-not $PackagePath) { Test-PreviewBuildInputs }

    $goodZip = "$stage.zip"
    Invoke-Package -Arguments @('-VerifyOnly', '-PackagePath', $goodZip, '-SourcePath', "$stage-source.zip",
        '-Architecture', $Architecture, '-Version', $version)
    Write-Host 'PASS app and source zip verify'

    $zipRoot = Join-Path $work 'zip-root'
    Copy-Item -LiteralPath $stage -Destination $zipRoot -Recurse
    Set-Content -LiteralPath (Join-Path $zipRoot 'extra-zip-entry.txt') -Value 'extra'
    $badZip = Join-Path $work 'bad-extra.zip'
    Compress-Archive -Path (Join-Path $zipRoot '*') -DestinationPath $badZip -CompressionLevel Optimal
    Invoke-Package -Arguments @('-VerifyOnly', '-PackagePath', $badZip) -ExpectedError 'Unexpected or duplicate zip entry'
    Write-Host 'PASS rejected extra zip entry'

    if (-not $PackagePath) {
        $unsafeVersionDir = Join-Path $work 'unsafe-version'
        Invoke-Package -Arguments ($buildArgs + @('-NoZip', '-OutputDirectory', $unsafeVersionDir, '-Version', '..\evil')) -ExpectedError 'Version must be a safe short token'
        Write-Host 'PASS rejected unsafe Version'
    }

    $result = $true
    Write-Host ('PACKAGE SELF-TEST PASSED: {0}' -f $work)
}
finally {
    if ($result -and -not $KeepArtifacts) {
        $check = Get-MrCanonicalPath $work
        if ($check -ceq $work -and (Test-MrChildPath -Path $check -Root $tempRoot) -and
            (Split-Path -Leaf $check).StartsWith('memreduct-rs-package-test-', [System.StringComparison]::OrdinalIgnoreCase)) {
            Remove-Item -LiteralPath $check -Recurse -Force
        }
    }
}
if (-not $result) { exit 1 }
exit 0
