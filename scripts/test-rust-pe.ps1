#Requires -Version 7.0
<#
.SYNOPSIS
    Inspects CLI and GUI Release images and PDBs without starting either exe.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$CliExe,
    [Parameter(Mandatory)][string]$GuiExe,
    [ValidateSet('x64', 'arm64')][string]$Architecture = 'x64',
    [string]$ToolchainRoot = (Join-Path $env:LOCALAPPDATA 'MemReductToolchain'),
    [switch]$UseInheritedToolchain,
    [string]$ReportPath
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if (Test-Path variable:PSNativeCommandUseErrorActionPreference) {
    $PSNativeCommandUseErrorActionPreference = $false
}
. (Join-Path $PSScriptRoot 'memreduct-paths.ps1')
. (Join-Path $PSScriptRoot 'rust-preview-artifacts.ps1')
. (Join-Path $PSScriptRoot 'rust-env.ps1') -Architecture $Architecture -ToolchainRoot $ToolchainRoot -UseInheritedToolchain:$UseInheritedToolchain
$environment = Get-RustEnvInfo
$version = Get-MrRustVersion (Split-Path -Parent $PSScriptRoot)
$mt = (Get-Command mt.exe -CommandType Application | Select-Object -First 1).Source
$temp = Get-MrCanonicalPath ([IO.Path]::GetTempPath())
if (-not $ReportPath) { $ReportPath = Join-Path $temp "memreduct-rs-pe-$Architecture.json" }
$report = Get-MrCanonicalPath $ReportPath
if (-not (Test-MrChildPath -Path $report -Root $temp)) { throw 'ReportPath must be under OS temp' }
if (-not (Test-Path -LiteralPath (Split-Path -Parent $report) -PathType Container)) {
    throw "ReportPath parent must be an existing directory: $report"
}

function Invoke-PeDump([string]$Path, [string]$Switch) {
    $output = & $environment.LinkExe /dump $Switch $Path 2>&1
    if ($LASTEXITCODE -ne 0) { throw "link.exe $Switch failed on $Path" }
    return ($output -join [Environment]::NewLine)
}

$images = foreach ($entry in @(@('cli', $CliExe), @('gui', $GuiExe))) {
    $component, $file = $entry
    $exe = Get-MrCanonicalPath $file
    $pe = Get-MrPeHeader $exe
    if ($pe.architecture -cne $Architecture -or $pe.subsystem -cne 'WindowsGui' -or
        -not ($pe.resources -and $pe.aslr -and $pe.dep -and $pe.cfg)) {
        throw "Unexpected PE machine, subsystem, resources or mitigation flags: $exe"
    }
    $versionInfo = [Diagnostics.FileVersionInfo]::GetVersionInfo($exe)
    $fixedFile = @($versionInfo.FileMajorPart, $versionInfo.FileMinorPart,
        $versionInfo.FileBuildPart, $versionInfo.FilePrivatePart) -join '.'
    $fixedProduct = @($versionInfo.ProductMajorPart, $versionInfo.ProductMinorPart,
        $versionInfo.ProductBuildPart, $versionInfo.ProductPrivatePart) -join '.'
    if ($versionInfo.FileVersion -cne $version -or $versionInfo.ProductVersion -cne $version -or
        $fixedFile -cne "$version.0" -or $fixedProduct -cne "$version.0" -or
        $versionInfo.IsPreRelease -or $versionInfo.IsPatched) {
        throw "Release version resource does not match Cargo.toml: $exe"
    }
    $internalName = if ($component -eq 'gui') { 'memreduct-rs-gui' } else { 'memreduct-rs' }
    if ($versionInfo.ProductName -cne 'Mem Reduct' -or
        $versionInfo.CompanyName -cne 'Mem Reduct Rust contributors' -or
        $versionInfo.InternalName -cne $internalName -or $versionInfo.OriginalFilename -cne "$internalName.exe") {
        throw "Version resource identity does not match $internalName.exe: $exe"
    }
    $cfgFlags = [regex]::Match((Invoke-PeDump $exe '/loadconfig'), '(?im)^\s*([0-9a-f]{8})\s+Guard Flags\s*$')
    if (-not $cfgFlags.Success -or ([Convert]::ToInt32($cfgFlags.Groups[1].Value, 16) -band 0x500) -ne 0x500) {
        throw "PE load config lacks CFG instrumentation or function table: $exe"
    }
    $imports = @([regex]::Matches((Invoke-PeDump $exe '/dependents'), '(?im)^\s*([a-z0-9._-]+\.dll)\s*$') |
        ForEach-Object { $_.Groups[1].Value } | Sort-Object -Unique)
    if ($imports.Count -eq 0 -or ($imports -match '^(?:vcruntime|msvcp|msvcrt|ucrtbase|api-ms-win-crt|winhttp|wininet|ws2_32)')) {
        throw "Unexpected CRT or networking imports in ${exe}: $($imports -join ', ')"
    }

    $manifestPath = Join-Path $temp ('memreduct-rs-pe-' + [guid]::NewGuid().ToString('N') + '.manifest')
    try {
        & $mt /nologo "-inputresource:$exe;#1" "-out:$manifestPath" | Out-Null
        if ($LASTEXITCODE -ne 0) { throw "Cannot extract RT_MANIFEST from $exe" }
        $xml = [xml](Get-Content -LiteralPath $manifestPath -Raw)
        # Select the application itself, never a dependency such as Common Controls.
        $identity = $xml.SelectSingleNode("/*[local-name()='assembly']/*[local-name()='assemblyIdentity']")
        if ($null -eq $identity -or $identity.GetAttribute('name') -cne $internalName -or
            $identity.GetAttribute('version') -cne "$version.0") {
            throw "Manifest identity does not match $internalName and Cargo.toml: $exe"
        }
        $execution = $xml.SelectSingleNode("//*[local-name()='requestedExecutionLevel']")
        $dpi = $xml.SelectSingleNode("//*[local-name()='dpiAwareness']")
        if ($null -eq $execution -or $execution.GetAttribute('level') -cne 'asInvoker' -or
            $execution.GetAttribute('uiAccess') -cne 'false' -or $null -eq $dpi -or
            (($dpi.InnerText -split ',')[0]).Trim() -cne 'PerMonitorV2') {
            throw "Unexpected execution level or DPI manifest in $exe"
        }
    }
    finally {
        if (Test-Path -LiteralPath $manifestPath -PathType Leaf) { Remove-Item -LiteralPath $manifestPath }
    }

    $directory = Split-Path -Parent $exe
    $info = Get-Content -LiteralPath (Join-Path $directory 'build-info.json') -Raw | ConvertFrom-Json
    $pdb = Get-MrCanonicalPath $info.symbols.path
    if (-not (Test-MrChildPath -Path $pdb -Root $directory) -or
        $info.artifact.sha256 -cne (Get-MrSha256 $exe) -or $info.symbols.sha256 -cne (Get-MrSha256 $pdb)) {
        throw "Release EXE/PDB do not match build-info.json: $exe"
    }
    $resolvedPdb = [regex]::Match((Invoke-PeDump $exe '/PDBPATH:VERBOSE'), "(?im)^\s*PDB file found at '(.+)'\s*$")
    if (-not $resolvedPdb.Success -or (Get-MrCanonicalPath $resolvedPdb.Groups[1].Value) -ine $pdb) {
        throw "MSVC could not match the adjacent PDB to the PE's CodeView record: $exe"
    }

    [ordered]@{
        component = $component
        image = $exe
        sha256 = $info.artifact.sha256
        bytes = (Get-Item -LiteralPath $exe).Length
        pe = $pe
        cfgFlags = $cfgFlags.Groups[1].Value
        version = $version
        fixedFileVersion = $fixedFile
        fixedProductVersion = $fixedProduct
        manifestVersion = $identity.GetAttribute('version')
        internalName = $versionInfo.InternalName
        originalFilename = $versionInfo.OriginalFilename
        executionLevel = $execution.GetAttribute('level')
        uiAccess = $execution.GetAttribute('uiAccess')
        dpiAwareness = $dpi.InnerText
        imports = $imports
        pdb = $pdb
        pdbSha256 = $info.symbols.sha256
    }
    Write-Host "PASS $Architecture $component PE resources, version, ASLR, DEP, CFG, imports, and PDB"
}

[ordered]@{
    schema = 'memreduct-rust-pe/1'
    architecture = $Architecture
    hostArchitecture = [string][Runtime.InteropServices.RuntimeInformation]::OSArchitecture
    images = @($images)
} | ConvertTo-Json -Depth 8 | Set-Content -LiteralPath $report -Encoding utf8NoBOM
Write-Host "PE report: $report"
exit 0
