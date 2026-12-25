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
        $stage = @(Get-ChildItem -LiteralPath $work -Directory | Where-Object Name -like 'memreduct-rs-preview-*' | Sort-Object LastWriteTime | Select-Object -Last 1)[0].FullName
        if ([string]::IsNullOrEmpty($stage)) { throw 'staging directory not found' }
    }

    Invoke-Package -Arguments @('-VerifyOnly', '-PackagePath', $stage)
    Write-Host 'PASS baseline staging verify'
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
        $manifest | ConvertTo-Json -Depth 20 | Set-Content -LiteralPath $manifestPath -Encoding utf8NoBOM
        $sums = @($manifest.files | ForEach-Object { "$($_.sha256) *$($_.path)" })
        $sums += "$(Get-MrSha256 $manifestPath) *manifest.json"
        Set-Content -LiteralPath (Join-Path $candidate 'SHA256SUMS.txt') -Value $sums -Encoding ascii
        Invoke-Package -Arguments @('-VerifyOnly', '-PackagePath', $candidate, '-SourcePath', "$stage-source.zip") -ExpectedError $expected
        Write-Host "PASS rejected $case with updated checksums"
    }

    foreach ($case in @('bad-readme', 'bad-manifest', 'bad-extra')) {
        $candidate = Join-Path $work $case
        Copy-Item -LiteralPath $stage -Destination $candidate -Recurse
        switch ($case) {
            'bad-readme' { Add-Content -LiteralPath (Join-Path $candidate 'README-PREVIEW.txt') -Value 'TAMPERED' }
            'bad-manifest' { Add-Content -LiteralPath (Join-Path $candidate 'manifest.json') -Value ' ' }
            'bad-extra' { Set-Content -LiteralPath (Join-Path $candidate 'extra.txt') -Value 'extra' }
        }
        $expected = if ($case -eq 'bad-extra') { 'unexpected number of files' } else { 'checksum mismatch' }
        Invoke-Package -Arguments @('-VerifyOnly', '-PackagePath', $candidate) -ExpectedError $expected
        Write-Host "PASS rejected $case"
    }

    # Semantic manifest gate: rewrite both manifest and its SHA256SUMS entry so
    # the rejection must come from the buildInfo feature check, not checksums.
    $candidate = Join-Path $work 'bad-manifest-features'
    Copy-Item -LiteralPath $stage -Destination $candidate -Recurse
    $manifestPath = Join-Path $candidate 'manifest.json'
    $manifest = Get-Content -LiteralPath $manifestPath -Raw | ConvertFrom-Json
    $manifest.buildInfo.gui.features = @('gui', 'bench')
    $manifest | ConvertTo-Json -Depth 20 | Set-Content -LiteralPath $manifestPath -Encoding utf8NoBOM
    $newManifestHash = (Get-FileHash -LiteralPath $manifestPath -Algorithm SHA256).Hash.ToLowerInvariant()
    $sumsPath = Join-Path $candidate 'SHA256SUMS.txt'
    $sumLines = @(Get-Content -LiteralPath $sumsPath | ForEach-Object {
        if ($_ -match ' \*manifest\.json$') { "$newManifestHash *manifest.json" } else { $_ }
    })
    Set-Content -LiteralPath $sumsPath -Value $sumLines -Encoding utf8NoBOM
    Invoke-Package -Arguments @('-VerifyOnly', '-PackagePath', $candidate) -ExpectedError 'unexpected binary/features'
    Write-Host 'PASS rejected bad-manifest-features'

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
