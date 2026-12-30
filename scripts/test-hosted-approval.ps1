#Requires -Version 7.0
# Grant applies only to the initial, non-forced push of one child commit.
# This step runs before any hosted acceptance test. Never request elevation.
[CmdletBinding()]
param()
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$base = '4c0c6272ef4b4436729ff7e8be29dcef743ba99a'
if (!$IsWindows -or $env:GITHUB_ACTIONS -cne 'true' -or $env:MR_HOST_TYPE -cne 'github-hosted' -or
    $env:RUNNER_OS -cne 'Windows' -or $env:GITHUB_REPOSITORY -cne 'MrRazull/memreduct' -or
    $env:GITHUB_REF -cne 'refs/heads/codex/rust-windows-preview' -or $env:GITHUB_EVENT_NAME -cne 'push' -or
    $env:GITHUB_RUN_ATTEMPT -cne '1' -or $env:MR_PUSH_BASE -cne $base -or
    $env:RUNNER_ARCH -cnotin 'X64','ARM64' -or $env:RUNNER_ARCH -ine $env:MR_ARCH -or
    $env:RUNNER_ARCH -ine [Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString() -or
    $env:RUNNER_ARCH -ine [Runtime.InteropServices.RuntimeInformation]::ProcessArchitecture.ToString()) {
    throw 'Expected the approved native GitHub-hosted Windows job'
}
$push = Get-Content -Raw -LiteralPath $env:GITHUB_EVENT_PATH | ConvertFrom-Json
$head = git rev-parse --verify HEAD
$parents = @((git cat-file -p HEAD) -cmatch '^parent [0-9a-f]{40}$')
if ($LASTEXITCODE -or $head -cne $env:GITHUB_SHA -or $push.after -cne $head -or $push.before -cne $base -or
    $push.ref -cne $env:GITHUB_REF -or $push.forced -or $push.created -or $push.deleted -or
    $parents.Count -ne 1 -or $parents[0] -cne "parent $base") { throw 'Unexpected push or checkout' }
. "$PSScriptRoot/memreduct-paths.ps1"
. "$PSScriptRoot/gui-desktop-probes.ps1"
$root = (Get-MrCanonicalPath $env:RUNNER_TEMP).TrimEnd('\')
if ($root -ine (Get-MrCanonicalPath ([IO.Path]::GetTempPath())).TrimEnd('\') -or
    (Split-Path -Leaf $root) -cne '_temp' -or
    (Get-MrCanonicalPath $PSScriptRoot) -ine (Join-Path (Get-MrCanonicalPath $env:GITHUB_WORKSPACE) 'scripts')) {
    throw 'Unexpected hosted workspace or TEMP'
}
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$process = [Diagnostics.Process]::GetCurrentProcess()
try {
    if ($identity.IsSystem -or ![MemReductDesktopTest]::IsElevated($process.SafeHandle) -or
        !([Security.Principal.WindowsPrincipal]::new($identity)).IsInRole(
            [Security.Principal.WindowsBuiltInRole]::Administrator)) { throw 'Requires existing elevation' }
} finally { $process.Dispose(); $identity.Dispose() }

# The account and MSI controller owns preview-package. Its third ZIP and MSI
# must never enter the two-ZIP set used by the cleanup and diagnostic checks.
$native = Join-Path $root 'memreduct-rs-preview-package'
$snapshot = Join-Path $root 'memreduct-rs-cleanup-package'
$pins = @{
    Architecture=$env:MR_ARCH; Commit=$head; BuildDirectory=Join-Path $root 'memreduct-rs-build'
    PackageSha256=$env:MR_PACKAGE_SHA; SourceSha256=$env:MR_SOURCE_SHA; PeSha256=$env:MR_PE_SHA
}
$original = & "$PSScriptRoot/test-rust-ci-pins.ps1" @pins -PackageDirectory $native
$null = New-Item -ItemType Directory -Path $snapshot
$null = New-Item -ItemType Directory -Path (Join-Path $snapshot 'symbols')
$app = Get-Item -LiteralPath $original.PackagePath
foreach ($name in $app.Name,"$($app.BaseName)-source.zip",'pe-report.json',
    'symbols/memreduct_rs.pdb','symbols/memreduct_rs_gui.pdb') {
    Copy-Item -LiteralPath (Join-Path $native $name) -Destination (Join-Path $snapshot $name)
}
$null = & "$PSScriptRoot/test-rust-ci-pins.ps1" @pins -PackageDirectory $snapshot
"CliSha256=$($original.cliSha256)" >> $env:GITHUB_OUTPUT
"GuiSha256=$($original.guiSha256)" >> $env:GITHUB_OUTPUT
