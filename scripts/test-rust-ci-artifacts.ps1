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

function Test-MrReceiptInteger($Value, [int]$Expected) {
    # The left operand controls PowerShell coercion: $false -eq 0 and
    # '0' -eq 0 both succeed. JSON integers deserialize as Int32 or Int64.
    return ($Value -is [int] -or $Value -is [long]) -and $Value -eq $Expected
}

function Get-MrInstallResult([string]$Name, [bool]$Owner) {
    $file = Get-MrRequiredArtifact $Name
    if (!$file) { return 'MISSING' }
    try { $receipt = Get-Content -LiteralPath $file.FullName -Raw | ConvertFrom-Json -AsHashtable -NoEnumerate }
    catch { return 'FAIL' }
    if ($receipt -isnot [Collections.IDictionary]) { return 'FAIL' }
    foreach ($flag in 'standardUser','hostedOwner','elevated','server2022','policyRejected','passed','installed','removed') {
        if ($receipt[$flag] -isnot [bool]) { return 'FAIL' }
    }
    if ($receipt['schema'] -isnot [string] -or $receipt['schema'] -cne 'memreduct-hosted-msi/1' -or
        $receipt['architecture'] -isnot [string] -or $receipt['architecture'] -ine $Architecture -or
        $receipt['stage'] -isnot [string] -or $receipt.Contains('error') -or
        $receipt.standardUser -eq $Owner -or $receipt.hostedOwner -ne $Owner -or $receipt.elevated -ne $Owner -or
        $receipt.server2022 -ne ($Architecture -eq 'x64') -or
        ($receipt.server2022 -and !(Test-MrReceiptInteger $receipt['osBuild'] 20348)) -or
        $receipt['cleanupErrors'] -isnot [array] -or $receipt.cleanupErrors.Count -ne 0 -or
        $receipt['statuses'] -isnot [array] -or !$receipt.Contains('guiLaunch')) { return 'FAIL' }

    # Both branches of test-rust-msi-hosted.ps1 must prove the final state.
    foreach ($flag in 'registrationAbsent','directoryAbsent','shortcutRemoved','markerKeyInitiallyAbsent','markerKeyAbsent') {
        if ($receipt[$flag] -isnot [bool] -or !$receipt[$flag]) { return 'FAIL' }
    }
    # These exercises run only after the first successful install and removal.
    foreach ($flag in 'profilePreserved','occupiedRejected','fixtureRemoved','shortcutVerified',
        'foreignShortcutPreserved','markersVerified','occupiedReasonVerified','menuReasonVerified') {
        if ($receipt[$flag] -isnot [bool] -or $receipt[$flag] -eq $receipt.policyRejected) { return 'FAIL' }
    }
    if ($receipt.policyRejected) {
        # A policy refusal stops at the initial /i. Even a null exit_x
        # contradicts the producer's evidence that /x was never called.
        if ($Owner -or !$receipt.server2022 -or $receipt.stage -cne 'policyRejected' -or
            !(Test-MrReceiptInteger $receipt['exit_i'] 1625) -or $receipt.passed -or
            $receipt.installed -or $receipt.removed -or $receipt.statuses.Count -or $null -ne $receipt.guiLaunch -or
            @($receipt.Keys | Where-Object { $_ -like 'exit_*' -and $_ -cne 'exit_i' }).Count) { return 'FAIL' }
        return 'POLICY_REJECTED (1625)'
    }

    if (!$receipt.passed -or $receipt.stage -cne 'finished' -or !$receipt.installed -or !$receipt.removed -or
        $receipt.statuses.Count -ne 2 -or $receipt.guiLaunch -isnot [Collections.IDictionary]) { return 'FAIL' }
    foreach ($key in 'exit_i','exit_x','exit_profile_i','exit_profile_x') {
        if (!(Test-MrReceiptInteger $receipt[$key] 0)) { return 'FAIL' }
    }
    foreach ($key in 'exit_occupied_i','exit_menu_i') {
        if (!(Test-MrReceiptInteger $receipt[$key] 1603)) { return 'FAIL' }
    }
    $binaries = [Collections.Generic.HashSet[string]]::new([string[]]@('memreduct-rs.exe','memreduct-rs-gui.exe'))
    foreach ($probe in $receipt.statuses) {
        if ($probe -isnot [Collections.IDictionary] -or $probe['binary'] -isnot [string] -or
            !$binaries.Remove($probe.binary) -or $probe['command'] -isnot [string] -or $probe.command -cne 'status' -or
            $probe['elevated'] -isnot [bool] -or $probe.elevated -ne $Owner -or
            !(Test-MrReceiptInteger $probe['exitCode'] 0)) { return 'FAIL' }
    }
    $gui = $receipt.guiLaunch
    foreach ($flag in 'passed','imageVerified','tokenVerified','noArguments','mainVisible','wmNull',
        'f2Settings','settingsClosed','filesUnchanged','noProfileOrLog') {
        if ($gui[$flag] -isnot [bool] -or !$gui[$flag]) { return 'FAIL' }
    }
    if ($gui['forcedStop'] -isnot [bool] -or $gui.forcedStop -or
        $gui['elevated'] -isnot [bool] -or $gui.elevated -ne $Owner -or
        ($gui['pid'] -isnot [int] -and $gui['pid'] -isnot [long]) -or $gui.pid -le 0 -or
        !(Test-MrReceiptInteger $gui['settingsTabs'] 5) -or !(Test-MrReceiptInteger $gui['exitCode'] 0)) { return 'FAIL' }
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
            $checks[$desktop] = 'PASS'
            foreach ($suite in 'locales','uia') {
                if (!(Get-MrRequiredArtifact "Native $suite" "desktop-$suite-$('?' * 32).json")) { $checks[$desktop] = 'FAIL' }
            }
        }
    }
    if ($checks.restricted -eq 'PASS') { $null = Get-MrRequiredArtifact 'desktop-restricted.json' }
    if ($checks.isolated -eq 'PASS') {
        # test-hosted-basic-user.ps1 copies reference.json here after the C step.
        foreach ($name in 'desktop-basic.json','desktop-locales-basic.json','desktop-uia-basic.json',
            'worker-latency.json','reference.json','pairs/manifest.json','pairs/stand-noise-v1.json',
            'pairs/thresholds-v1.json','pairs/c-rust.json','msi-source.json',"$base-unsigned.msi","$base-msi-source.zip") {
            $null = Get-MrRequiredArtifact $name
        }
        $checks['MSI standard user'] = Get-MrInstallResult 'msi-basic.json' $false
        $checks['MSI hosted owner'] = if ($checks['MSI standard user'] -eq 'POLICY_REJECTED (1625)') {
            Get-MrInstallResult 'msi-owner.json' $true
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
