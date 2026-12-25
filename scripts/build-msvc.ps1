<#
.SYNOPSIS
    Builds the Mem Reduct C executable without Visual Studio or MSBuild.

.DESCRIPTION
    Reproducible x64 (default) or ARM64 Release build using command-line
    MSVC. By default the script uses the portable toolchain installed under
    %LOCALAPPDATA%\MemReductToolchain. Pass -UseInheritedToolchain to use
    cl.exe/rc.exe/link.exe and INCLUDE/LIB from an existing VS Developer
    environment (for example ilammy/msvc-dev-cmd in CI).

    The routine and builder repositories are expected next to this repository,
    as referenced by .gitmodules. The script validates the pinned commits in
    DEPS.lock through scripts/verify-pins.ps1 (strict: a missing lock entry,
    unreadable revision or mismatch stops the build) and applies
    patches/routine-winsdk-28000.patch to a build-local source copy when the
    checked out routine still has the old Windows SDK assertions.

    The script NEVER runs the application. Build outputs stay outside the
    source tree unless -OutputDirectory points elsewhere.

    -ProfileReadback builds console probes with the same C INI parser, with
    and without the application manifest. They read explicit TEMP fixtures.
#>
param(
    [ValidateSet('x64', 'arm64')]
    [string]$Architecture = 'x64',

    [string]$OutputDirectory = (Join-Path $env:TEMP 'memreduct-msvc'),

    [string]$ToolchainRoot = (Join-Path $env:LOCALAPPDATA 'MemReductToolchain'),

    [switch]$UseInheritedToolchain,

    [switch]$SkipPinCheck,

    [switch]$ProfileReadback
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'memreduct-paths.ps1')
$OutputDirectory = Get-MrCanonicalPath $OutputDirectory

$repoRoot = Split-Path -Parent $PSScriptRoot
$depsRoot = Split-Path -Parent $repoRoot
$routineRoot = Join-Path $depsRoot 'routine'
$builderRoot = Join-Path $depsRoot 'builder'
if ($Architecture -eq 'arm64' -and -not $PSBoundParameters.ContainsKey('OutputDirectory')) {
    $OutputDirectory = Join-Path $env:TEMP 'memreduct-msvc-arm64'
}
$logDirectory = Join-Path $OutputDirectory 'logs'

function Invoke-CheckedTool([string]$Tool, [string[]]$Arguments, [string]$LogName) {
    $logPath = Join-Path $logDirectory $LogName
    # Record the exact invocation even when the tool is silent (/NOLOGO).
    Set-Content -LiteralPath $logPath -Value ("COMMAND: {0} {1}" -f $Tool, ($Arguments -join ' ')) -Encoding utf8NoBOM
    & $Tool @Arguments 2>&1 | Tee-Object -FilePath $logPath -Append
    if ($LASTEXITCODE -ne 0) {
        throw "$Tool exited with code $LASTEXITCODE (see $logPath)"
    }
}

function Invoke-GitApply([string]$Repository, [string]$PatchFile, [switch]$CheckOnly) {
    # The DSH host exports GIT_CONFIG_COUNT/GIT_CONFIG_KEY_i/VALUE_i. They make
    # git fail with "empty config key" in child processes; clear them only
    # around this call and restore the caller's environment afterwards.
    $names = @('GIT_CONFIG_COUNT')
    for ($i = 0; $i -lt 64; $i++) {
        $names += "GIT_CONFIG_KEY_$i"
        $names += "GIT_CONFIG_VALUE_$i"
    }
    $saved = @{}
    foreach ($name in $names) {
        $saved[$name] = [Environment]::GetEnvironmentVariable($name, 'Process')
        [Environment]::SetEnvironmentVariable($name, $null, 'Process')
    }
    try {
        if ($CheckOnly) {
            & git -C $Repository apply --check $PatchFile
        }
        else {
            & git -C $Repository apply $PatchFile
        }
        return $LASTEXITCODE
    }
    finally {
        foreach ($name in $names) {
            [Environment]::SetEnvironmentVariable($name, $saved[$name], 'Process')
        }
    }
}

if (-not (Test-Path -LiteralPath $repoRoot -PathType Container)) { throw "Repository root not found: $repoRoot" }
if (-not (Test-Path -LiteralPath (Join-Path $routineRoot 'src\routine.c'))) { throw "routine checkout not found next to the repository: $routineRoot" }
if (-not (Test-Path -LiteralPath (Join-Path $builderRoot 'README.md'))) { throw "builder checkout not found next to the repository: $builderRoot" }

if (-not $SkipPinCheck) {
    $verifyPins = Join-Path $PSScriptRoot 'verify-pins.ps1'
    if (-not (Test-Path -LiteralPath $verifyPins -PathType Leaf)) {
        throw "Pin verification script not found: $verifyPins"
    }
    & $verifyPins -RepoRoot $repoRoot -DepsRoot $depsRoot
    if ($LASTEXITCODE -ne 0) {
        throw "Dependency pins were not verified (scripts/verify-pins.ps1 exit code $LASTEXITCODE). Fix DEPS.lock or the checkouts; pass -SkipPinCheck only to explicitly skip this check."
    }
}

if (-not $UseInheritedToolchain) {
    $msvcRoot = Join-Path $ToolchainRoot 'msvc\VC\Tools\MSVC'
    if (-not (Test-Path -LiteralPath $msvcRoot)) { throw "MSVC not found under $msvcRoot. Pass -UseInheritedToolchain or install the portable toolchain." }
    $msvcVersion = Get-ChildItem -LiteralPath $msvcRoot -Directory | Sort-Object Name -Descending | Select-Object -First 1
    $msvc = Join-Path $msvcVersion.FullName ''
    $sdkC = Join-Path $ToolchainRoot 'microsoft.windows.sdk.cpp\c'
    $sdkArchDirectory = if ($Architecture -eq 'arm64') { 'microsoft.windows.sdk.cpp.arm64\c' } else { 'microsoft.windows.sdk.cpp.x64\c' }
    $sdkTarget = Join-Path $ToolchainRoot $sdkArchDirectory
    $sdkVersion = Get-ChildItem -LiteralPath (Join-Path $sdkC 'Include') -Directory | Sort-Object Name -Descending | Select-Object -First 1
    if (-not $sdkVersion) { throw 'Windows SDK headers were not found in the portable toolchain.' }
    $sdk = $sdkVersion.Name

    $msvcBin = Join-Path $msvc "bin\Hostx64\$Architecture"
    $msvcLib = Join-Path $msvc "lib\$Architecture"
    if (-not (Test-Path -LiteralPath (Join-Path $msvcBin 'cl.exe') -PathType Leaf)) {
        throw "MSVC $Architecture compiler not found: $msvcBin\cl.exe. Install the $Architecture MSVC tools into the portable toolchain."
    }
    if (-not (Test-Path -LiteralPath $msvcLib -PathType Container)) {
        throw "MSVC $Architecture libraries not found: $msvcLib. Install the $Architecture MSVC CRT into the portable toolchain."
    }
    $env:INCLUDE = "$msvc\include;$sdkC\Include\$sdk\ucrt;$sdkC\Include\$sdk\um;$sdkC\Include\$sdk\shared"
    $env:LIB = "$msvcLib;$sdkTarget\ucrt\$Architecture;$sdkTarget\um\$Architecture"
    $env:PATH = "$msvcBin;$sdkC\bin\$sdk\x64;$env:PATH"
}
else {
    if ($Architecture -eq 'arm64' -and
        ($env:VSCMD_ARG_TGT_ARCH -ine 'arm64' -or
         [Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString() -ine 'arm64' -or
         [Runtime.InteropServices.RuntimeInformation]::ProcessArchitecture.ToString() -ine 'arm64')) {
        throw 'Inherited ARM64 tools require a native ARM64 Windows session and the ARM64 developer environment.'
    }
    foreach ($tool in @('cl.exe', 'rc.exe', 'link.exe')) {
        if (-not (Get-Command $tool -ErrorAction SilentlyContinue)) { throw "$tool was not found in PATH. Initialize the MSVC developer environment first." }
    }
}

New-Item -ItemType Directory -Force -Path $OutputDirectory, $logDirectory | Out-Null

# Stage the pinned dependency tree so edits in the adjacent checkout cannot
# change the baseline. -SkipPinCheck explicitly builds the working sources.
$routineBuild = Join-Path $OutputDirectory ('routine-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $routineBuild | Out-Null
if ($SkipPinCheck) {
    Copy-Item -LiteralPath (Join-Path $routineRoot 'src') -Destination $routineBuild -Recurse
}
else {
    $lock = Get-Content -LiteralPath (Join-Path $repoRoot 'DEPS.lock') -Raw
    if ($lock -notmatch '(?m)^routine=[^\r\n]+@([0-9a-f]{40})\s*$') { throw 'No routine pin in DEPS.lock' }
    $pin = $Matches[1]
    $sourceZip = Join-Path $routineBuild 'sources.zip'
    $savedGitConfigCount = [Environment]::GetEnvironmentVariable('GIT_CONFIG_COUNT', 'Process')
    try {
        Remove-Item -LiteralPath Env:GIT_CONFIG_COUNT -ErrorAction SilentlyContinue
        & git -C $routineRoot archive --format=zip "--output=$sourceZip" $pin src
        if ($LASTEXITCODE -ne 0) { throw "Could not export pinned routine $pin" }
    }
    finally { [Environment]::SetEnvironmentVariable('GIT_CONFIG_COUNT', $savedGitConfigCount, 'Process') }
    Expand-Archive -LiteralPath $sourceZip -DestinationPath $routineBuild
}

# The patch updates the Windows SDK 10.0.28000 XSTATE assertions.
$ntapiText = Get-Content -LiteralPath (Join-Path $routineBuild 'src\ntapi.h') -Raw
if ($ntapiText -notmatch 'FeatureConfigurationChangeStamp\) == 0x720 \|\|') {
    $patchPath = Join-Path $repoRoot 'patches\routine-winsdk-28000.patch'
    Write-Host "Applying patches/routine-winsdk-28000.patch to staged routine sources: $routineBuild"
    if ((Invoke-GitApply $routineBuild $patchPath -CheckOnly) -ne 0) { throw 'routine patch does not apply cleanly.' }
    if ((Invoke-GitApply $routineBuild $patchPath) -ne 0) { throw 'Failed to apply the routine compatibility patch.' }
}

$common = @(
    '/nologo', '/c', '/std:clatest', '/W3', '/WX', '/O2', '/MT', '/utf-8',
    '/DUNICODE', '/D_UNICODE', '/DWIN32_LEAN_AND_MEAN',
    '/DAPP_HAVE_AUTORUN', '/DAPP_HAVE_SKIPUAC', '/DAPP_HAVE_TRAY', '/DAPP_HAVE_UPDATES',
    '/DNDEBUG', '/DMICROSOFT_WINDOWS_WINBASE_H_DEFINE_INTERLOCKED_CPLUSPLUS_OVERLOADS=0',
    "/I$(Join-Path $routineBuild 'src')", "/I$(Join-Path $repoRoot 'src')",
    "/Fo$OutputDirectory\"
)

Write-Host 'Compiling src\main.c...'
Invoke-CheckedTool 'cl.exe' ($common + "$repoRoot\src\main.c") 'main.build.log'

Write-Host 'Compiling src\core.c...'
Invoke-CheckedTool 'cl.exe' ($common + "$repoRoot\src\core.c") 'core.build.log'

Write-Host 'Checking the C reference layouts and constants...'
Invoke-CheckedTool 'cl.exe' ($common + "$repoRoot\tests\win_abi.c") 'win-abi.check.log'

Write-Host 'Compiling routine\src\rapp.c...'
Invoke-CheckedTool 'cl.exe' ($common + "$routineBuild\src\rapp.c") 'rapp.build.log'

Write-Host 'Compiling routine\src\routine.c...'
Invoke-CheckedTool 'cl.exe' ($common + "$routineBuild\src\routine.c") 'routine.build.log'

Write-Host 'Compiling resource script...'
Invoke-CheckedTool 'rc.exe' @('/nologo', '/fo', "$OutputDirectory\resource.res", '/d', '_UNICODE', '/d', 'UNICODE', '/d', '_WIN64', '/i', "$routineBuild\src", '/i', "$repoRoot\src", "$repoRoot\src\resource.rc") 'rc.build.log'

# The upstream vcxproj relies on Visual Studio's inherited default library list.
$libs = @(
    'kernel32.lib', 'user32.lib', 'gdi32.lib', 'winspool.lib', 'comdlg32.lib',
    'advapi32.lib', 'shell32.lib', 'ole32.lib', 'oleaut32.lib', 'uuid.lib',
    'odbc32.lib', 'odbccp32.lib', 'crypt32.lib', 'secur32.lib', 'rstrtmgr.lib',
    'ntdll.lib', 'userenv.lib', 'netapi32.lib', 'wtsapi32.lib'
)
$exePath = Join-Path $OutputDirectory 'memreduct.exe'
$linkMachine = if ($Architecture -eq 'arm64') { '/MACHINE:ARM64' } else { '/MACHINE:X64' }
Write-Host 'Linking memreduct.exe...'
Invoke-CheckedTool 'link.exe' (@(
    '/NOLOGO', "/OUT:$exePath", '/SUBSYSTEM:WINDOWS', $linkMachine,
    '/DEPENDENTLOADFLAG:0x800', '/BREPRO', "/PDB:$(Join-Path $OutputDirectory 'memreduct.pdb')",
    "$OutputDirectory\main.obj", "$OutputDirectory\core.obj", "$OutputDirectory\rapp.obj", "$OutputDirectory\routine.obj",
    "$OutputDirectory\resource.res"
) + $libs) 'link.build.log'

$file = Get-Item -LiteralPath $exePath
$hash = Get-FileHash -LiteralPath $exePath -Algorithm SHA256
Write-Host ("Built: {0} ({1} bytes)" -f $file.FullName, $file.Length)
Write-Host ("SHA256: {0}" -f $hash.Hash)

if ($ProfileReadback) {
    Invoke-CheckedTool 'cl.exe' ($common + "$repoRoot\tests\profile_readback.c") 'profile-readback.build.log'
    $probePath = Join-Path $OutputDirectory 'profile_readback.exe'
    $legacyProbePath = Join-Path $OutputDirectory 'profile_readback_legacy.exe'
    $manifest = Join-Path $repoRoot 'src\res\manifest.xml'
    $probeLink = @(
        '/NOLOGO', '/SUBSYSTEM:CONSOLE', $linkMachine, '/OPT:REF',
        '/DEPENDENTLOADFLAG:0x800', '/BREPRO',
        "$OutputDirectory\profile_readback.obj", "$OutputDirectory\rapp.obj", "$OutputDirectory\routine.obj"
    ) + $libs
    Invoke-CheckedTool 'link.exe' ($probeLink + @(
        "/OUT:$probePath", '/MANIFEST:EMBED', '/MANIFESTUAC:NO', "/MANIFESTINPUT:$manifest"
    )) 'profile-readback.link.log'
    Invoke-CheckedTool 'link.exe' ($probeLink + @("/OUT:$legacyProbePath")) 'profile-readback-legacy.link.log'
    Write-Host "Built profile readback: $probePath and $legacyProbePath"
}
