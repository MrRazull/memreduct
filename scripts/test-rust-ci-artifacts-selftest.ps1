#Requires -Version 7.0
# Synthetic files only. No package builds, account changes or installer calls.
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
. "$PSScriptRoot/rust-preview-artifacts.ps1"
. "$PSScriptRoot/memreduct-paths.ps1"
$temp = Get-MrCanonicalPath ([IO.Path]::GetTempPath())
$root = Join-Path $temp ('mr-ci-evidence-' + [guid]::NewGuid().ToString('N'))
$version = Get-MrRustVersion (Split-Path -Parent $PSScriptRoot)
$steps = @{
    native='success'; offline='success'; restricted='skipped'; reference='skipped'; isolated='skipped'
    approved='skipped'; cleanup='skipped'; diagnostics='skipped'; receipts='skipped'; liveUpload='skipped'
}
$options = @{ Architecture='x64'; PackageDirectory=$root; Outcomes=$steps; Elevated=$true }

function Assert-MrSummary([string]$Expected, [switch]$Reject) {
    $lines = [Collections.Generic.List[string]]::new()
    $failed = $false
    try { & "$PSScriptRoot/test-rust-ci-artifacts.ps1" @options | ForEach-Object { $lines.Add($_) } }
    catch {
        if ($_.Exception.Message -notlike 'Incomplete preview checks*') { throw }
        $failed = $true
    }
    if ($failed -ne [bool]$Reject -or !($lines | Where-Object { $_.StartsWith("| $Expected |") })) {
        throw "Unexpected summary or exit status for $Expected"
    }
    Write-Host "PASS reject=$failed $Expected"
}

function Set-MrFixture([string]$Name, [string]$Text = '{}') {
    [IO.File]::WriteAllText((Join-Path $root $Name),$Text)
}

function Set-MrDesktopFixtures([string]$LocaleName, [string]$UiaName) {
    $uia = @{
        schema='memreduct-uia/1'; passed=$true; error=$null; isolatedDesktop=$true
        exeSha256=('a' * 64); catalogSha256=('b' * 64); descendants=25
        immediateEdit=@{native=$true; automation=$true}; fields=@()
    }
    foreach ($phase in 'initial','applied','edited','edited-via-uia','reopened') {
        $language = if ($phase -ceq 'initial') { 'English' } else { 'Русский' }
        $threshold = switch ($phase) { 'edited' { '85' } 'edited-via-uia' { '84' } default { '90' } }
        $values = $language,$threshold,'30','624'
        for ($i=0; $i -lt 4; $i++) {
            $uia.fields += @{
                phase=$phase; id=@(2303,2313,2315,2317)[$i]; value=$values[$i]; name="Field $i"
                uiaType='ControlType.' + @('ComboBox','Edit','Edit','Custom')[$i]
                visible=$true; offscreen=$false; uiaFocusable=$true; valuePattern=($i -in 1,2)
            }
        }
    }
    $languages = @('Русский','العربية','עברית','فارسی') + @(1..26 | ForEach-Object { "Fixture-$_" }) + 'English'
    $locales = @{
        schema='memreduct-desktop-locales/3'; passed=$true; error=$null; elevated=$false
        profile='Release'; target=(Get-MrRustTarget $options.Architecture)
        executableSha256=$uia.exeSha256; localeSha256=$uia.catalogSha256
        comboItems=(@('Default (English)') + $languages); cases=@()
    }
    $previousRtl = $false
    for ($i=0; $i -lt 33; $i++) {
        $language = if ($i -in 0,32) { 'English' } else { $languages[$i-1] }
        $rtl = $language -cin 'العربية','עברית','فارسی'
        $phase = if (!$i) { 'UnknownLanguageFallback' } elseif ($i -eq 32) { 'ApplyDefault' }
                 elseif ($previousRtl -and !$rtl) { 'ApplyReturnToLtr' } else { 'Apply' }
        $previousRtl = $rtl
        $style = if ($rtl) { 0x00402000 } else { 0 }
        $labels = @{
            elevate='Plan'; settings='Settings'; apply='Apply'; settingsWindowCaption='Preview'
            mainRtlStyle=$style; settingsRtlStyle=$style
            saved=if (!$i) { 'unknown-desktop-test-language' } elseif ($i -eq 32) { '' } else { $language }
            memoryGroups=@('Physical','Pagefile','Cache','Commit'); trayPopup=@(@{Id=164; Label='Show'})
        }
        $locales.cases += @{ language=$language; phase=$phase; passed=$true; failedFields=@(); expected=$labels; actual=$labels }
    }
    Set-MrFixture $LocaleName ($locales | ConvertTo-Json -Depth 10 -Compress)
    Set-MrFixture $UiaName ($uia | ConvertTo-Json -Depth 6 -Compress)
}

function Assert-MrInvalidReceipt([hashtable]$Receipt, [hashtable]$Changes, [switch]$Owner) {
    $changed = $Receipt.Clone()
    foreach ($key in $Changes.Keys) { $changed[$key] = $Changes[$key] }
    $name = if ($Owner) { 'msi-owner.json' } else { 'msi-basic.json' }
    $row = if ($Owner) { 'MSI hosted owner' } else { 'MSI standard user' }
    Set-MrFixture $name ($changed | ConvertTo-Json -Depth 6)
    Assert-MrSummary "$row | FAIL" -Reject
}

$null = New-Item -ItemType Directory -Path $root
try {
    $null = New-Item -ItemType Directory -Path "$root/symbols","$root/pairs"
    $base = "MemReduct-$version-x64"
    $zip = "$base-portable"
    foreach ($name in "$zip.zip",'pe-report.json','symbols/memreduct_rs.pdb','symbols/memreduct_rs_gui.pdb') {
        Set-MrFixture $name
    }
    Assert-MrSummary 'Matching source ZIP | MISSING' -Reject
    Set-MrFixture "$zip-source.zip"
    Assert-MrSummary 'MSI standard user | NOT_RUN'
    $options.RequireHosted = $true
    Assert-MrSummary 'test-hosted-basic-user.ps1 | NOT_RUN' -Reject
    $options.RequireHosted = $false
    Set-MrFixture 'symbols/memreduct_rs_gui.pdb' ''
    Assert-MrSummary 'symbols/memreduct_rs_gui.pdb | INVALID' -Reject
    Set-MrFixture 'symbols/memreduct_rs_gui.pdb'
    $options.Elevated = $false
    Assert-MrSummary 'Native locales | MISSING' -Reject
    $localeName = "desktop-locales-$('a' * 32).json"
    $uiaName = "desktop-uia-$('a' * 32).json"
    Set-MrFixture $localeName
    Set-MrFixture $uiaName
    Assert-MrSummary 'Native standard-token CLI refusal, locales and UIA | FAIL' -Reject
    Set-MrDesktopFixtures $localeName $uiaName
    Assert-MrSummary 'Native standard-token CLI refusal, locales and UIA | PASS'
    $options.Elevated = $true
    Remove-Item -LiteralPath "$root/$localeName","$root/$uiaName"
    $steps.offline = 'failure'
    Assert-MrSummary 'test-rust-msi.ps1 | FAIL' -Reject
    $steps.offline = 'skipped'
    Assert-MrSummary 'test-rust-msi.ps1 | NOT_RUN' -Reject
    $steps.offline = 'success'
    $steps.restricted = 'success'
    Set-MrFixture 'desktop-restricted.json'
    Assert-MrSummary 'test-hosted-basic-user.ps1 | NOT_RUN' -Reject
    $steps.reference = $steps.isolated = 'success'
    $live = 'approved','cleanup','diagnostics','receipts','liveUpload'
    foreach ($step in $live) { $steps[$step] = 'success' }
    $options.RequireHosted = $true
    foreach ($name in 'desktop-basic.json','desktop-locales-basic.json','desktop-uia-basic.json',
        'worker-latency.json','reference.json','pairs/manifest.json','pairs/stand-noise-v1.json',
        'pairs/thresholds-v1.json','pairs/c-rust.json','msi-source.json',"$base-unsigned.msi","$base-msi-source.zip") {
        Set-MrFixture $name
    }
    Set-MrDesktopFixtures 'desktop-locales-basic.json' 'desktop-uia-basic.json'
    Assert-MrSummary 'msi-basic.json | MISSING' -Reject
    $receipt = @{
        schema='memreduct-hosted-msi/1'
        architecture='x64'; standardUser=$true; hostedOwner=$false; elevated=$false; server2022=$true
        policyRejected=$true; passed=$false; installed=$false; removed=$false; stage='policyRejected'; exit_i=1625
        osBuild=20348; cleanupErrors=@(); statuses=@(); guiLaunch=$null
        registrationAbsent=$true; directoryAbsent=$true; shortcutRemoved=$true
        markerKeyInitiallyAbsent=$true; markerKeyAbsent=$true; markersVerified=$false
        profilePreserved=$false; occupiedRejected=$false; fixtureRemoved=$false; shortcutVerified=$false
        foreignShortcutPreserved=$false; occupiedReasonVerified=$false; menuReasonVerified=$false
        upgraded=$false; downgradeRejected=$false; downgradeReasonVerified=$false
        reinstallPreserved=$false; userFilesPreserved=$false; previousProductRemoved=$false
    }
    foreach ($bad in @(
        @{exit_i='1625'}, @{exit_i=1625.0}, @{exit_x=0}, @{exit_x=$null}, @{exit_profile_i=0},
        @{cleanupErrors=@('residue')}, @{cleanupErrors=$null}, @{cleanupErrors=@{}},
        @{markerKeyAbsent=$false}, @{markersVerified=$true}, @{registrationAbsent=$false},
        @{directoryAbsent=$false}, @{shortcutRemoved=$false}, @{osBuild=26200},
        @{statuses=@(@{exitCode=0})}, @{guiLaunch=@{passed=$true}}
    )) { Assert-MrInvalidReceipt $receipt $bad }
    Set-MrFixture 'msi-basic.json' ($receipt | ConvertTo-Json)
    Assert-MrSummary 'msi-owner.json | MISSING' -Reject
    $receipt.policyRejected = $receipt.standardUser = $false
    $receipt.installed = $receipt.removed = $receipt.passed = $receipt.elevated = $receipt.hostedOwner = $true
    $receipt.stage = 'finished'
    $receipt.exit_x = $receipt.exit_i = 0
    $receipt.exit_profile_i = $receipt.exit_profile_x = 0
    $receipt.exit_previous_i = $receipt.exit_upgrade_i = $receipt.exit_upgrade_x = 0
    $receipt.exit_reinstall_i = $receipt.exit_reinstall_x = 0
    $receipt.exit_menu_i = $receipt.exit_occupied_i = $receipt.exit_downgrade_i = 1603
    $receipt.profileSha256 = 'a' * 64
    foreach ($key in 'markersVerified','profilePreserved','occupiedRejected','fixtureRemoved',
        'shortcutVerified','foreignShortcutPreserved','occupiedReasonVerified','menuReasonVerified',
        'upgraded','downgradeRejected','downgradeReasonVerified',
        'reinstallPreserved','userFilesPreserved','previousProductRemoved') {
        $receipt[$key] = $true
    }
    $receipt.statuses = @(
        @{binary='memreduct-rs.exe'; command='status'; elevated=$true; exitCode=0}
        @{binary='memreduct-rs-gui.exe'; command='status'; elevated=$true; exitCode=0}
    )
    $receipt.guiLaunch = @{
        imageSha256='b' * 64
        passed=$true; pid=1234; imageVerified=$true; tokenVerified=$true; elevated=$true; noArguments=$true
        mainVisible=$true; wmNull=$true; f2Settings=$true; settingsTabs=5; settingsClosed=$true
        exitCode=0; forcedStop=$false; filesUnchanged=$true; noProfileOrLog=$true
    }
    $forced = $receipt.guiLaunch.Clone()
    $forced.forcedStop = $true
    foreach ($bad in @(
        @{exit_i=$false}, @{exit_i='0'}, @{exit_x=$false}, @{exit_x='0'}, @{exit_x=0.0}, @{exit_x=@(0)},
        @{cleanupErrors=@('cleanup failed')}, @{registrationAbsent=$false}, @{directoryAbsent='true'},
        @{profileSha256=$null}, @{profileSha256='not a digest'},
        @{markerKeyAbsent=$false}, @{fixtureRemoved=$false}, @{shortcutRemoved=$false},
        @{exit_menu_i='1603'}, @{exit_profile_x=$false}, @{statuses=@($receipt.statuses[0],$receipt.statuses[0])},
        @{upgraded=$false}, @{exit_upgrade_i=$null}, @{exit_upgrade_x=1}, @{exit_previous_i='0'},
        @{downgradeRejected=$false}, @{exit_downgrade_i=0}, @{downgradeReasonVerified=$false},
        @{reinstallPreserved=$false}, @{exit_reinstall_i=5}, @{exit_reinstall_x=$false},
        @{userFilesPreserved=$false}, @{previousProductRemoved=$false}, @{guiLaunch=$forced}
    )) { Assert-MrInvalidReceipt $receipt $bad -Owner }
    Set-MrFixture 'msi-owner.json' ($receipt | ConvertTo-Json -Depth 6)
    Set-MrFixture 'desktop-uia-basic.json' '{"passed":true}'
    Assert-MrSummary 'Isolated user locales and UIA | FAIL' -Reject
    Set-MrDesktopFixtures 'desktop-locales-basic.json' 'desktop-uia-basic.json'
    Assert-MrSummary 'Isolated user locales and UIA | PASS'
    Assert-MrSummary 'MSI standard user | POLICY_REJECTED (1625)'
    Assert-MrSummary 'MSI hosted owner | PASS'
    Assert-MrSummary 'MSI on client Windows x64 | NOT_RUN'
    foreach ($step in $live) {
        foreach ($outcome in 'skipped','failure','cancelled','') {
            $steps[$step] = $outcome
            Assert-MrSummary 'MSI hosted owner | PASS' -Reject
        }
        $steps[$step] = 'success'
    }
    $options.RequireHosted = $false
    Assert-MrSummary 'MSI hosted owner | PASS' -Reject
    $options.RequireHosted = $true
    Set-MrFixture 'msi-basic.json' ($receipt | ConvertTo-Json -Depth 6)
    Assert-MrSummary 'MSI standard user | FAIL' -Reject
    Set-MrFixture 'msi-basic.json' '{'
    Assert-MrSummary 'MSI standard user | FAIL' -Reject

    $options.Architecture = $receipt.architecture = 'arm64'
    Set-MrDesktopFixtures 'desktop-locales-basic.json' 'desktop-uia-basic.json'
    $receipt.hostedOwner = $receipt.elevated = $receipt.server2022 = $false
    $receipt.standardUser = $true
    $receipt.osBuild = 26200
    foreach ($binary in $receipt.statuses) { $binary.elevated = $false }
    $receipt.guiLaunch.elevated = $false
    Set-MrFixture 'msi-basic.json' ($receipt | ConvertTo-Json -Depth 6)
    Remove-Item -LiteralPath "$root/msi-owner.json","$root/$zip.zip","$root/$zip-source.zip","$root/$base-unsigned.msi","$root/$base-msi-source.zip"
    $base = "MemReduct-$version-arm64"
    $zip = "$base-portable"
    foreach ($name in "$zip.zip","$zip-source.zip","$base-unsigned.msi","$base-msi-source.zip") { Set-MrFixture $name }
    Assert-MrSummary 'MSI standard user | PASS'
    Assert-MrSummary 'MSI hosted owner | NOT_RUN'
    # ARM64 still has to report the Windows build as a positive JSON integer.
    foreach ($badBuild in $null,$false,'26200',0,-1,@(26200)) {
        Assert-MrInvalidReceipt $receipt @{osBuild=$badBuild}
    }
    Set-MrFixture 'msi-basic.json' ($receipt | ConvertTo-Json -Depth 6)
    # The owner fallback is allowed only after a Server 2022 policy refusal.
    Set-MrFixture 'msi-owner.json' ($receipt | ConvertTo-Json -Depth 6)
    Assert-MrSummary 'MSI hosted owner | FAIL' -Reject
    Remove-Item -LiteralPath "$root/msi-owner.json"
    Set-MrFixture 'msi-source.json' ''
    Assert-MrSummary 'msi-source.json | INVALID' -Reject

    # Dynamic total RAM: used grows despite an increase in available bytes.
    $snapshot = @{
        total_before=8; available_before=2; bytes_before=6
        total_after=10; available_after=3; bytes_after=7
        available_delta=1; bytes_released=0
    }
    foreach ($change in @(@{}, @{total_before=0}, @{available_after=11}, @{bytes_before=5},
        @{available_delta=-1}, @{bytes_released=1}, @{bytes_after=$null}, @{total_after='10'})) {
        $inputData = $snapshot.Clone()
        foreach ($key in $change.Keys) { $inputData[$key] = $change[$key] }
        $rejected = $false
        try {
            $sample = $inputData | ConvertTo-Json | ConvertFrom-Json
            & "$PSScriptRoot/test-rust-ci-memory.ps1" -Report $sample
        } catch { $rejected = $true }
        if ($rejected -ne [bool]$change.Count) { throw 'Incorrect diagnostic memory validation' }
        Write-Host "PASS reject=$rejected diagnostic memory $($change.Keys -join ',')"
    }
} finally {
    if ((Get-MrCanonicalPath $root) -ceq $root -and (Test-MrChildPath $root $temp) -and
        (Split-Path -Leaf $root) -cmatch '^mr-ci-evidence-[a-f0-9]{32}$') {
        Remove-Item -LiteralPath $root -Recurse -Force
    }
}
