<#
.SYNOPSIS
    Builds and runs the portable C core unit tests with MSVC x64.

.DESCRIPTION
    Uses the same portable toolchain location as build-msvc.ps1 by default.
    Pass -UseInheritedToolchain to reuse cl.exe/link.exe and INCLUDE/LIB from
    an initialized Visual Studio developer environment.

    All build artifacts stay in -OutputDirectory (outside the source tree by
    default). The script does not run memreduct.exe and never cleans memory.
#>
param(
    [string]$OutputDirectory = (Join-Path $env:TEMP 'memreduct-core-tests'),

    [string]$ToolchainRoot = (Join-Path $env:LOCALAPPDATA 'MemReductToolchain'),

    [switch]$UseInheritedToolchain
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$repoRoot = Split-Path -Parent $PSScriptRoot

if (-not $UseInheritedToolchain) {
    $msvcRoot = Join-Path $ToolchainRoot 'msvc\VC\Tools\MSVC'
    if (-not (Test-Path -LiteralPath $msvcRoot)) { throw "MSVC not found under $msvcRoot. Pass -UseInheritedToolchain or install the portable toolchain." }
    $msvcVersion = Get-ChildItem -LiteralPath $msvcRoot -Directory | Sort-Object Name -Descending | Select-Object -First 1
    $msvc = Join-Path $msvcVersion.FullName ''
    $sdkC = Join-Path $ToolchainRoot 'microsoft.windows.sdk.cpp\c'
    $sdkX64 = Join-Path $ToolchainRoot 'microsoft.windows.sdk.cpp.x64\c'
    $sdkVersion = Get-ChildItem -LiteralPath (Join-Path $sdkC 'Include') -Directory | Sort-Object Name -Descending | Select-Object -First 1
    if (-not $sdkVersion) { throw 'Windows SDK headers were not found in the portable toolchain.' }
    $sdk = $sdkVersion.Name

    $env:INCLUDE = "$msvc\include;$sdkC\Include\$sdk\ucrt;$sdkC\Include\$sdk\um;$sdkC\Include\$sdk\shared"
    $env:LIB = "$msvc\lib\x64;$sdkX64\ucrt\x64;$sdkX64\um\x64"
    $env:PATH = "$msvc\bin\Hostx64\x64;$sdkC\bin\$sdk\x64;$env:PATH"
}
else {
    foreach ($tool in @('cl.exe', 'link.exe')) {
        if (-not (Get-Command $tool -ErrorAction SilentlyContinue)) { throw "$tool was not found in PATH. Initialize the MSVC developer environment first." }
    }
}

New-Item -ItemType Directory -Force -Path $OutputDirectory | Out-Null
$OutputDirectory = (Resolve-Path -LiteralPath $OutputDirectory).Path

function Invoke-CheckedTool([string]$Tool, [string[]]$Arguments) {
    & $Tool @Arguments
    if ($LASTEXITCODE -ne 0) { throw "$Tool exited with code $LASTEXITCODE" }
}

$common = @(
    '/nologo', '/c', '/std:clatest', '/W4', '/WX', '/O2', '/MT', '/utf-8',
    '/DUNICODE', '/D_UNICODE', "/I$(Join-Path $repoRoot 'src')", "/Fo$OutputDirectory\"
)

Write-Host 'Compiling src\core.c...'
Invoke-CheckedTool 'cl.exe' ($common + (Join-Path $repoRoot 'src\core.c'))

Write-Host 'Compiling tests\core_tests.c...'
Invoke-CheckedTool 'cl.exe' ($common + (Join-Path $repoRoot 'tests\core_tests.c'))

$testExe = Join-Path $OutputDirectory 'core_tests.exe'
Write-Host 'Linking core_tests.exe...'
Invoke-CheckedTool 'link.exe' @(
    '/NOLOGO', '/SUBSYSTEM:CONSOLE', "/OUT:$testExe",
    "$OutputDirectory\core_tests.obj", "$OutputDirectory\core.obj"
)

Write-Host 'Running core_tests.exe...'
& $testExe
if ($LASTEXITCODE -ne 0) { throw "core_tests.exe failed with exit code $LASTEXITCODE" }
