#Requires -Version 7.0
<#
    Pre-upload check and GitHub job summary. The producing steps validate the
    contents. Check their outcomes separately from the files they must leave.
    No installer, desktop test or other payload is run here.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)][ValidateSet('x64','arm64')][string]$Architecture,
    [Parameter(Mandatory)][string]$PackageDirectory,
    [Parameter(Mandatory)][hashtable]$Outcomes,
    [bool]$Elevated,
    [switch]$RequireHosted
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
. "$PSScriptRoot/rust-preview-artifacts.ps1"
. "$PSScriptRoot/rust-ci-receipts.ps1"
if (!$PSBoundParameters.ContainsKey('Elevated')) {
    # Match the native/standard-token split in ci-rust.ps1 on this runner.
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    try {
        $principal = [Security.Principal.WindowsPrincipal]::new($identity)
        $Elevated = $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
    } finally { $identity.Dispose() }
}

$status = @{ success='PASS'; failure='FAIL'; cancelled='CANCELLED'; skipped='NOT_RUN' }
$scripts = [ordered]@{
    native='ci-rust.ps1'; offline='test-rust-msi.ps1'; approved='test-hosted-approval.ps1'
    cleanup='test-hosted-cleanup.ps1'; diagnostics='test-hosted-diagnostics.ps1'
    receipts='test-rust-ci-live.ps1'; liveUpload=$null; restricted='test-hosted-restricted.ps1'
    reference='build-hosted-reference.ps1'; isolated='test-hosted-basic-user.ps1'
}
$checks = [ordered]@{}
foreach ($step in $scripts.Keys) {
    $checks[$step] = $status[[string]$Outcomes[$step]] ?? 'UNKNOWN'
}
$desktop = 'Native standard-token CLI refusal, locales and UIA'
$checks[$desktop] = if ($Elevated -or $checks.native -eq 'NOT_RUN') { 'NOT_RUN' } else { 'UNVERIFIED' }
$checks['MSI standard user'] = if ($checks.isolated -eq 'NOT_RUN') { 'NOT_RUN' } else { 'UNVERIFIED' }
$checks['MSI hosted owner'] = $checks['MSI standard user']
if ($Architecture -eq 'x64') { $checks['MSI on client Windows x64'] = 'NOT_RUN' }
$files = [ordered]@{}

function Get-MrRequiredArtifact([string]$Name, [string]$Pattern = $Name) {
    $directory = $PackageDirectory
    $parent = Split-Path -Parent $Pattern
    if ($parent) { $directory = Join-Path $directory $parent }
    $leaf = Split-Path -Leaf $Pattern
    $items = @(Get-ChildItem -LiteralPath $directory -File -ErrorAction SilentlyContinue |
        Where-Object { $_.Name -clike $leaf -and ($Name -ne 'Application ZIP' -or $_.Name -notlike '*-source.zip') })
    if ($items.Count -ne 1 -or !$items[0].Length -or ($items[0].Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        $files[$Name] = if (!$items.Count) { 'MISSING' } else { 'INVALID' }
        return
    }
    $files[$Name] = Get-MrSha256 $items[0].FullName
    return $items[0]
}

function Get-MrInstallResult([string]$Name, [bool]$Owner) {
    $file = Get-MrRequiredArtifact $Name
    if (!$file) { return 'MISSING' }
    try { $receipt = Read-MrCiObject $file.FullName }
    catch { return 'FAIL' }
    return Get-MrMsiOutcome $receipt $Architecture $Owner
}

function Get-MrDesktopResult($Locales, $Uia) {
    if (!$Locales -or !$Uia) { return 'FAIL' }
    try { Assert-MrCiDesktopEvidence $Locales.FullName $Uia.FullName $Architecture }
    catch { return 'FAIL' }
    return 'PASS'
}

try {
    $base = "memreduct-rs-preview-$(Get-MrRustVersion (Split-Path -Parent $PSScriptRoot))-$Architecture"
    if ($checks.native -eq 'PASS') {
        $app = Get-MrRequiredArtifact 'Application ZIP' "$base-*.zip"
        if ($app) { $null = Get-MrRequiredArtifact 'Matching source ZIP' "$($app.BaseName)-source.zip" }
        foreach ($name in 'pe-report.json','symbols/memreduct_rs.pdb','symbols/memreduct_rs_gui.pdb') {
            $null = Get-MrRequiredArtifact $name
        }
        if (!$Elevated) {
            $locales = Get-MrRequiredArtifact 'Native locales' "desktop-locales-$('?' * 32).json"
            $uia = Get-MrRequiredArtifact 'Native uia' "desktop-uia-$('?' * 32).json"
            $checks[$desktop] = Get-MrDesktopResult $locales $uia
        }
    }
    if ($checks.restricted -eq 'PASS') { $null = Get-MrRequiredArtifact 'desktop-restricted.json' }
    if ($checks.isolated -eq 'PASS') {
        # test-hosted-basic-user.ps1 copies reference.json here after the C step.
        $locales = Get-MrRequiredArtifact 'desktop-locales-basic.json'
        $uia = Get-MrRequiredArtifact 'desktop-uia-basic.json'
        $checks['Isolated user locales and UIA'] = Get-MrDesktopResult $locales $uia
        foreach ($name in 'desktop-basic.json',
            'worker-latency.json','reference.json','pairs/manifest.json','pairs/stand-noise-v1.json',
            'pairs/thresholds-v1.json','pairs/c-rust.json','msi-source.json',"$base-unsigned.msi","$base-msi-source.zip") {
            $null = Get-MrRequiredArtifact $name
        }
        $checks['MSI standard user'] = Get-MrInstallResult 'msi-basic.json' $false
        $checks['MSI hosted owner'] = if ($checks['MSI standard user'] -eq 'POLICY_REJECTED (1625)') {
            Get-MrInstallResult 'msi-owner.json' $true
        } elseif (Test-Path -LiteralPath (Join-Path $PackageDirectory 'msi-owner.json')) {
            # A second receipt contradicts a successful standard-user installation.
            'FAIL'
        } else { 'NOT_RUN' }
    }
} finally {
    ''
    "Windows $([Environment]::OSVersion.Version), native runner elevated = $Elevated"
    ''
    '| Check | Result | Script SHA-256 |'
    '| --- | --- | --- |'
    foreach ($row in $checks.GetEnumerator()) {
        $script = $scripts[$row.Key]
        if ($script) { "| $script | $($row.Value) | $(Get-MrSha256 (Join-Path $PSScriptRoot $script)) |" }
        else { "| $($row.Key) | $($row.Value) | |" }
    }
    ''
    'Offline MSI inspection does not exercise installation. NOT_RUN and POLICY_REJECTED leave acceptance open.'
    if ($files.Count) {
        ''
        '| Required artifact | SHA-256 or error |'
        '| --- | --- |'
        foreach ($row in $files.GetEnumerator()) { "| $($row.Key) | $($row.Value) |" }
    }
}

# Every action must match the independently expected event. Ordinary pushes
# must skip all hosted operations, including the live artifact upload.
$expected = if ($RequireHosted) { 'PASS' } else { 'NOT_RUN' }
$unexpected = @($scripts.Keys | Where-Object { $_ -notin 'native','offline' -and $checks[$_] -ne $expected })
if ($checks.native -ne 'PASS' -or $checks.offline -ne 'PASS' -or
    $unexpected.Count -or
    @($checks.Values | Where-Object { $_ -notin 'PASS','NOT_RUN','POLICY_REJECTED (1625)' }).Count -or
    $files.Values -contains 'MISSING' -or $files.Values -contains 'INVALID') {
    throw 'Incomplete preview checks or required artifacts. See the job summary.'
}
