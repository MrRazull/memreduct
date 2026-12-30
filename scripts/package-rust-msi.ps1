#Requires -Version 7.0
<#
.SYNOPSIS
    Build or verify a per-user, unsigned Rust MSI. No installation.
.DESCRIPTION
    Requires an application ZIP, its matching sibling -source.zip, and two
    independently supplied SHA-256 pins. -VerifyOnly also requires an MSI pin
    and reproduces the complete unsigned database on this Windows toolchain.
    Build output goes to a new directory under TEMP. No signing or networking.
#>
[CmdletBinding(DefaultParameterSetName='Build')]
param(
    [Parameter(Mandatory)][ValidateSet('x64','arm64')][string]$Architecture,
    [Parameter(Mandatory)][string]$PackagePath,
    [Parameter(Mandatory)][ValidatePattern('^[0-9a-fA-F]{64}\z')][string]$PackageSha256,
    [Parameter(Mandatory)][ValidatePattern('^[0-9a-fA-F]{64}\z')][string]$SourceSha256,
    [Parameter(ParameterSetName='Build')][string]$OutputDirectory = (Join-Path ([IO.Path]::GetTempPath()) ('memreduct-rs-msi-' + [guid]::NewGuid().ToString('N'))),
    [Parameter(ParameterSetName='Verify',Mandatory)][switch]$VerifyOnly,
    [Parameter(ParameterSetName='Verify',Mandatory)][string]$MsiPath,
    [Parameter(ParameterSetName='Verify',Mandatory)][ValidatePattern('^[0-9a-fA-F]{64}\z')][string]$MsiSha256,
    [switch]$PassThru
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if (!$IsWindows -or ![Environment]::Is64BitProcess) { throw 'Use native 64-bit PowerShell 7 on Windows' }
if ($PSCmdlet.ParameterSetName -eq 'Verify' -and !$VerifyOnly) { throw 'Verification requires -VerifyOnly' }
. (Join-Path $PSScriptRoot 'memreduct-paths.ps1')
. (Join-Path $PSScriptRoot 'rust-preview-artifacts.ps1')
$repo = Split-Path -Parent $PSScriptRoot
$recipe = Join-Path $repo 'packaging/rust-msi'
. (Join-Path $recipe 'Layout.ps1')
if (!('MemReduct.Preview.Database' -as [type])) { Add-Type -Path (Join-Path $recipe 'Database.cs') }
$arch = $Architecture.ToLowerInvariant()
$version = Get-MrRustVersion $repo
$tempRoot = Get-MrCanonicalPath ([IO.Path]::GetTempPath())
$work = Join-Path $tempRoot ('memreduct-msi-build-' + [guid]::NewGuid().ToString('N'))
$locks = [Collections.Generic.List[IO.FileStream]]::new()

function Open-MrPinnedFile([string]$Path, [string]$Hash, [string]$Kind) {
    $file = Get-Item -LiteralPath $Path -Force
    if ($file -isnot [IO.FileInfo] -or $file.Attributes.HasFlag([IO.FileAttributes]::ReparsePoint) -or
        $file.Length -le 0 -or $file.Length -gt 32MB) { throw "Expected a regular, bounded $Kind file" }
    $locks.Add([IO.File]::OpenRead($file.FullName))
    if ((Get-MrSha256 $file.FullName) -ine $Hash) { throw "$Kind SHA-256 mismatch" }
    return $file.FullName
}

function Invoke-MrCabTool([string]$Program, [string[]]$Arguments) {
    $start = [Diagnostics.ProcessStartInfo]::new((Join-Path ([Environment]::SystemDirectory) $Program))
    $start.UseShellExecute = $false
    $start.CreateNoWindow = $true
    $start.WorkingDirectory = $work
    $start.RedirectStandardOutput = $true
    foreach ($arg in $Arguments) { $start.ArgumentList.Add($arg) }
    $process = [Diagnostics.Process]::Start($start)
    try {
        $log = $process.StandardOutput.ReadToEndAsync()
        if (!$process.WaitForExit(60000)) { $process.Kill(); throw "$Program timed out" }
        if ($process.ExitCode) { throw "$Program failed ($($process.ExitCode)) $($log.GetAwaiter().GetResult())" }
    } finally { $process.Dispose() }
}

function New-MrCabinet($Payload) {
    $directives = @('.OPTION EXPLICIT','.Set CabinetNameTemplate=payload.cab','.Set DiskDirectoryTemplate=.',
        '.Set Cabinet=on','.Set Compress=on','.Set CompressionType=MSZIP','.Set MaxDiskSize=0',
        '.Set InfFileName=payload.inf','.Set RptFileName=payload.rpt')
    $archive = [IO.Compression.ZipFile]::OpenRead($appZip)
    try {
        foreach ($id in $Payload.Keys) {
            $name = ($Payload[$id] -split '\|')[-1]
            $path = Join-Path $work $name
            $entry = $archive.GetEntry("app/$name")
            [IO.Compression.ZipFileExtensions]::ExtractToFile($entry,$path)
            # DOS file dates in a CAB are local time. No ZIP or wall-clock timestamps.
            [IO.File]::SetLastWriteTime($path,[datetime]::new(2000,1,1,12,0,0))
            if ($name.EndsWith('.exe')) {
                $info = [Diagnostics.FileVersionInfo]::GetVersionInfo($path)
                $number = $info.FileMajorPart,$info.FileMinorPart,$info.FileBuildPart,$info.FilePrivatePart -join '.'
                if ($number -cne "$($layout.numericVersion).0") { throw "Unexpected numeric PE version $number" }
            }
            $directives += "$name $id"
        }
    } finally { $archive.Dispose() }
    Set-Content -LiteralPath (Join-Path $work 'package.ddf') -Value $directives -Encoding ascii
    Invoke-MrCabTool 'makecab.exe' @('/F','package.ddf')
    return Get-Item -LiteralPath (Join-Path $work 'payload.cab')
}

function Get-MrProductIcon {
    # Bind the Installed apps icon to the same pinned source as the GUI.
    $archive = [IO.Compression.ZipFile]::OpenRead($sourceZip)
    try {
        $icon = $archive.GetEntry('rust/resources/res/100.ico')
        if (!$icon -or $icon.Length -lt 6 -or $icon.Length -gt 1MB) { throw 'Missing or invalid application icon' }
        $path = Join-Path $work 'MemReduct.ico'
        [IO.Compression.ZipFileExtensions]::ExtractToFile($icon,$path)
        return [IO.FileInfo]::new($path)
    } finally { $archive.Dispose() }
}

function Write-MrDatabase([string]$Path) {
    $db = [MemReduct.Preview.Database]::new($Path,$true)
    try {
        foreach ($item in $layout.summary.GetEnumerator()) { $db.SetSummary($item.Key,$item.Value) }
        foreach ($item in $layout.tables.Values) {
            $db.Execute($item.create,$null)
            foreach ($row in $item.rows) { $db.Execute($item.insert,$row) }
        }
        $db.Execute('INSERT INTO `_Streams` (`Name`,`Data`) VALUES (?,?)',@('payload.cab',[IO.FileInfo]::new($cab.FullName)))
        $db.Commit()
    } finally { $db.Dispose() }
    [MemReduct.Preview.Database]::NormalizeRootTimestamp($Path)
}

function Assert-MrRows([string]$Table, $Actual, $Expected) {
    $left = @(foreach ($row in $Actual) { ConvertTo-Json -InputObject ([string[]]$row) -Compress })
    $right = @(foreach ($row in $Expected) { ConvertTo-Json -InputObject ([string[]]$row) -Compress })
    [array]::Sort($left,[StringComparer]::Ordinal)
    [array]::Sort($right,[StringComparer]::Ordinal)
    if (($left -join '|') -cne ($right -join '|')) { throw "MSI table mismatch in $Table" }
}

function Assert-MrDatabase([string]$Path) {
    $db = [MemReduct.Preview.Database]::new($Path,$false)
    try {
        foreach ($item in $layout.summary.GetEnumerator()) {
            if ($db.GetSummary($item.Key) -cne [string]$item.Value) { throw "Unexpected MSI summary item $($item.Key)" }
        }
        Assert-MrRows '_Tables' ($db.ReadRows('SELECT `Name` FROM `_Tables`')) $layout.tables.Keys
        Assert-MrRows '_Streams' ($db.ReadRows('SELECT `Name` FROM `_Streams`')) @('payload.cab','Icon.MemReduct.ico',([char]5+'SummaryInformation'))
        foreach ($name in $layout.tables.Keys) {
            if ($name -ceq 'Icon') {
                Assert-MrRows 'Icon' ($db.ReadRows('SELECT `Name` FROM `Icon`')) @('MemReduct.ico')
                $iconData = [IO.MemoryStream]::new($db.ReadIcon())
                try {
                    if ((Get-FileHash -InputStream $iconData).Hash -ine (Get-MrSha256 $productIcon.FullName)) {
                        throw 'MSI icon mismatch'
                    }
                } finally { $iconData.Dispose() }
                continue
            }
            Assert-MrRows $name ($db.ReadRows(('SELECT * FROM `{0}`' -f $name))) $layout.tables[$name].rows
        }
        $embedded = Join-Path $work 'embedded.cab'
        [IO.File]::WriteAllBytes($embedded,$db.ReadCabinet())
    } finally { $db.Dispose() }
    if ((Get-MrSha256 $embedded) -cne $cabHash) { throw 'MSI cabinet mismatch' }
    $expanded = Join-Path $work 'expanded'
    $null = New-Item -ItemType Directory -Path $expanded
    Invoke-MrCabTool 'expand.exe' @('embedded.cab','-F:*','expanded')
    if (@(Get-ChildItem -LiteralPath $expanded -Force).Count -ne $layout.payload.Count) { throw 'Unexpected cabinet entries' }
    foreach ($id in $layout.payload.Keys) {
        $name = ($layout.payload[$id] -split '\|')[-1]
        $source = $manifest.files | Where-Object path -CEQ "app/$name"
        if ((Get-MrSha256 (Join-Path $expanded $id)) -cne $source.sha256) { throw "Cabinet file mismatch $id" }
    }
}

try {
    if (!$VerifyOnly) {
        $output = Get-MrCanonicalPath $OutputDirectory
        if (!(Test-MrChildPath $output $tempRoot) -or (Test-Path -LiteralPath $output) -or
            $output.Substring($tempRoot.Length) -match '[:*?\[\]]|[. ](?:[\\/]|$)') {
            throw 'OutputDirectory must be a new directory under TEMP'
        }
    }
    $appZip = Open-MrPinnedFile $PackagePath $PackageSha256 'Application ZIP'
    if ($appZip -cnotmatch '\.zip$' -or $appZip -match '-source\.zip$') { throw 'Expected an application ZIP' }
    $sourceZip = Open-MrPinnedFile ($appZip -creplace '\.zip$','-source.zip') $SourceSha256 'Source ZIP'
    $appHash = $PackageSha256.ToLowerInvariant()
    if ($VerifyOnly) {
        $msi = Open-MrPinnedFile $MsiPath $MsiSha256 'MSI'
        if ($msi -notmatch '\.msi$') { throw 'Expected an MSI file' }
    }
    $validator = Join-Path $PSScriptRoot 'package-rust-preview.ps1'
    $checks = @{ Architecture=$arch; Version=$version; PackagePath=$appZip; SourcePath=$sourceZip }
    if ((Get-Command $validator).Parameters.ContainsKey('AllowHistoricalSources')) { $checks.AllowHistoricalSources = $true }
    $manifest = & $validator -VerifyOnly -PassThru @checks
    if ($manifest.schema -ne 2 -or $manifest.kind -cne 'memreduct-rs-package' -or
        $manifest.channel -cne 'release-unsigned' -or $manifest.profileMode -cne 'isolated-portable' -or
        $manifest.sourceArchive.name -cne (Split-Path -Leaf $sourceZip) -or
        $manifest.sourceArchive.sha256 -ine $SourceSha256 -or $manifest.gitHead -cnotmatch '^[a-f0-9]{40}$') {
        throw 'Expected a matching schema-2 Rust release, isolated profile and source provenance'
    }
    $null = New-Item -ItemType Directory -Path $work
    $layout = New-MrPreviewLayout $manifest $appHash ''
    $cab = New-MrCabinet $layout.payload
    $cabHash = Get-MrSha256 $cab.FullName
    $productIcon = Get-MrProductIcon
    $layout = New-MrPreviewLayout $manifest $appHash $cabHash $productIcon
    $reference = Join-Path $work 'reference.msi'
    Write-MrDatabase $reference
    $digest = Get-MrSha256 $reference
    if ($VerifyOnly -and $MsiSha256 -ine $digest) { throw 'MSI differs from reproducible unsigned release' }
    if (!$VerifyOnly) { $msi = $reference }
    Assert-MrDatabase $msi
    if (!$VerifyOnly) {
        $null = New-Item -ItemType Directory -Path $output
        if ((Get-MrCanonicalPath $output) -cne $output) { throw 'OutputDirectory changed' }
        $msi = Join-Path $output "MemReduct-$version-$arch-unsigned.msi"
        [IO.File]::Copy($reference,$msi,$false)
        if ((Get-MrSha256 $msi) -cne $digest) { throw 'Published MSI differs from verified database' }
    }
    $receipt = [pscustomobject][ordered]@{
        schema='memreduct-rust-msi/1'; architecture=$arch; version=$version; gitHead=$manifest.gitHead
        gitDirty=$manifest.gitDirty; packageSha256=$appHash; sourceSha256=$SourceSha256.ToLowerInvariant()
        sourceInventorySha256=$manifest.sourceSha256; msiPath=$msi; msiSha256=$digest
        cabinetSha256=$cabHash; productCode=$layout.productCode; packageCode=$layout.packageCode
        upgradeCode=$layout.upgradeCode; directory=$layout.directory; tableCount=$layout.tables.Count
        menuDirectory=$layout.menuDirectory; shortcutName=$layout.shortcutName; markerKey=$layout.markerKey
        files=@($manifest.files | Where-Object path -CLike 'app/*')
        signed=$false; productionReady=$false; autoUpdate=$false
    }
    Write-Host "Verified unsigned $arch MSI $msi (SHA-256 $digest)"
    if ($PassThru) { $receipt }
} finally {
    foreach ($lock in $locks) { $lock.Dispose() }
    if ((Test-Path -LiteralPath $work) -and (Get-MrCanonicalPath $work) -ceq $work -and
        (Test-MrChildPath $work $tempRoot) -and (Split-Path -Leaf $work) -cmatch '^memreduct-msi-build-[a-f0-9]{32}$') {
        Remove-Item -LiteralPath $work -Force -Recurse
    }
}
