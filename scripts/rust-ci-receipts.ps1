#Requires -Version 7.0
# Pure readers for signed and unsigned measurements in CI artifacts. This
# script does not invoke an application, a package or a Windows installer.
# Preserve JSON type, array shape and exact property names. ConvertFrom-Json
# silently keeps only the last occurrence of a duplicate property. The live
# report also contains signed deltas, unlike the unsigned cleanup inventory.
function ConvertFrom-MrCiElement([System.Text.Json.JsonElement]$Element) {
    switch ($Element.ValueKind) {
        'Object' {
            $map = [hashtable]::new([StringComparer]::Ordinal)
            foreach ($item in $Element.EnumerateObject()) {
                if ($map.ContainsKey($item.Name)) { throw "Duplicate JSON property: $($item.Name)" }
                $map.Add($item.Name, (ConvertFrom-MrCiElement $item.Value))
            }
            return $map
        }
        'Array' {
            $values = [Collections.Generic.List[object]]::new()
            foreach ($item in $Element.EnumerateArray()) { $values.Add((ConvertFrom-MrCiElement $item)) }
            return ,$values.ToArray()
        }
        'Number' { return $Element.GetInt64() }
        'String' { return $Element.GetString() }
        'True'   { return $true }
        'False'  { return $false }
        'Null'   { return $null }
        default  { throw 'Unknown JSON token' }
    }
}

function Read-MrCiObject([string]$Path, [switch]$LocaleReport) {
    $file = Get-Item -LiteralPath $Path -Force
    if ($file.PSIsContainer -or !$file.Length -or ($file.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        throw "Expected a regular receipt file in $Path"
    }
    $bytes = [IO.File]::ReadAllBytes($file.FullName)
    # A full locale matrix contains thousands of nested tray entries. When
    # available, use the runtime's duplicate-key rejection and bulk deserializer
    # for this report. Older PowerShell keeps the same strict recursive reader.
    $options = [System.Text.Json.JsonDocumentOptions]::new()
    $bulk = $LocaleReport -and $PSVersionTable.PSVersion -ge [version]'7.5' -and
        $null -ne $options.PSObject.Properties['AllowDuplicateProperties']
    if ($bulk) { $options.AllowDuplicateProperties = $false }
    $doc = [System.Text.Json.JsonDocument]::Parse([ReadOnlyMemory[byte]]::new($bytes),$options)
    try {
        if ($doc.RootElement.ValueKind -ne 'Object') { throw "Expected JSON object in $Path" }
        if ($bulk) {
            return ConvertFrom-Json -InputObject $doc.RootElement.GetRawText() -AsHashtable -NoEnumerate -DateKind String
        }
        return ConvertFrom-MrCiElement $doc.RootElement
    } finally { $doc.Dispose() }
}

function Test-MrReceiptInteger($Value, [int]$Expected) {
    # The left operand controls PowerShell coercion: $false -eq 0 and
    # '0' -eq 0 both succeed. JSON integers deserialize as Int32 or Int64.
    return ($Value -is [int] -or $Value -is [long]) -and $Value -eq $Expected
}

# Interpret the standard-user and hosted-owner receipts identically in
# the job summary and in the final, separately pinned upload verification.
function Get-MrMsiOutcome($receipt, [string]$Architecture, [bool]$Owner) {
    if ($receipt -isnot [Collections.IDictionary]) { return 'FAIL' }
    foreach ($flag in 'standardUser','hostedOwner','elevated','server2022','policyRejected','passed','installed','removed') {
        if ($receipt[$flag] -isnot [bool]) { return 'FAIL' }
    }
    if ($receipt['schema'] -isnot [string] -or $receipt['schema'] -cne 'memreduct-hosted-msi/1' -or
        $receipt['architecture'] -isnot [string] -or $receipt['architecture'] -ine $Architecture -or
        $receipt['stage'] -isnot [string] -or $receipt.Contains('error') -or
        $receipt.standardUser -eq $Owner -or $receipt.hostedOwner -ne $Owner -or $receipt.elevated -ne $Owner -or
        $receipt.server2022 -ne ($Architecture -eq 'x64') -or
        ($receipt['osBuild'] -isnot [int] -and $receipt['osBuild'] -isnot [long]) -or $receipt.osBuild -le 0 -or
        ($receipt.server2022 -and !(Test-MrReceiptInteger $receipt['osBuild'] 20348)) -or
        $receipt['cleanupErrors'] -isnot [array] -or $receipt.cleanupErrors.Count -ne 0 -or
        $receipt['statuses'] -isnot [array] -or !$receipt.Contains('guiLaunch')) { return 'FAIL' }

    # Both branches of test-rust-msi-hosted.ps1 must prove the final state.
    foreach ($flag in 'registrationAbsent','directoryAbsent','shortcutRemoved','markerKeyInitiallyAbsent','markerKeyAbsent') {
        if ($receipt[$flag] -isnot [bool] -or !$receipt[$flag]) { return 'FAIL' }
    }
    # These exercises run only after the first successful install and removal.
    foreach ($flag in 'profilePreserved','occupiedRejected','fixtureRemoved','shortcutVerified',
        'foreignShortcutPreserved','markersVerified','occupiedReasonVerified','menuReasonVerified',
        'upgraded','downgradeRejected','downgradeReasonVerified',
        'reinstallPreserved','userFilesPreserved','previousProductRemoved') {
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
    if ($receipt['profileSha256'] -isnot [string] -or $receipt.profileSha256 -notmatch '\A[0-9a-f]{64}\z' -or
        $receipt.guiLaunch['imageSha256'] -isnot [string] -or $receipt.guiLaunch.imageSha256 -notmatch '\A[0-9a-f]{64}\z') {
        return 'FAIL'
    }
    foreach ($key in 'exit_i','exit_x','exit_profile_i','exit_profile_x','exit_previous_i','exit_upgrade_i',
        'exit_upgrade_x','exit_reinstall_i','exit_reinstall_x') {
        if (!(Test-MrReceiptInteger $receipt[$key] 0)) { return 'FAIL' }
    }
    foreach ($key in 'exit_occupied_i','exit_menu_i','exit_downgrade_i') {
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

# The Settings probe has five phases. Plan, diagnostics and keyboard probes
# have other contracts and cannot substitute for these observations.
function Assert-MrCiDesktopEvidence(
    [string]$LocalesPath, [string]$UiaPath, [string]$Architecture,
    [string]$GuiSha256, [string]$CatalogSha256, [string]$PackageCommit
) {
    $uia = Read-MrCiObject $UiaPath
    if (![object]::Equals($uia['schema'],'memreduct-uia/1') -or ![object]::Equals($uia['passed'],$true) -or
        !$uia.ContainsKey('error') -or $null -ne $uia.error -or ![object]::Equals($uia['isolatedDesktop'],$true) -or
        $uia['immediateEdit'] -isnot [hashtable] -or ![object]::Equals($uia.immediateEdit['native'],$true) -or
        ![object]::Equals($uia.immediateEdit['automation'],$true) -or $uia['descendants'] -isnot [long] -or
        $uia.descendants -le 0 -or $uia['fields'] -isnot [array] -or $uia.fields.Count -ne 20) {
        throw 'Incomplete isolated Settings UIA evidence'
    }
    foreach ($key in 'exeSha256','catalogSha256') {
        if ($uia[$key] -isnot [string] -or $uia[$key] -notmatch '\A[0-9a-f]{64}\z') { throw "Invalid UIA $key" }
    }
    if (($GuiSha256 -and $uia.exeSha256 -ine $GuiSha256) -or ($CatalogSha256 -and $uia.catalogSha256 -ine $CatalogSha256)) {
        throw 'UIA executable or catalog does not match the preview'
    }
    $phases = 'initial','applied','edited','edited-via-uia','reopened'
    $ids = 2303L,2313L,2315L,2317L
    $roles = 'ComboBox','Edit','Edit','Custom'
    for ($i=0; $i -lt $phases.Count; $i++) {
        $language = if (!$i) { 'English' } else { 'Русский' }
        $values = $language,(@('90','90','85','84','90')[$i]),'30','624'
        for ($j=0; $j -lt $ids.Count; $j++) {
            $field = $uia.fields[4*$i+$j]
            if ($field -isnot [hashtable] -or ![object]::Equals($field['phase'],$phases[$i]) -or
                ![object]::Equals($field['id'],$ids[$j]) -or ![object]::Equals($field['value'],$values[$j]) -or
                $field['name'] -isnot [string] -or [string]::IsNullOrWhiteSpace($field.name) -or
                ![object]::Equals($field['uiaType'],"ControlType.$($roles[$j])") -or
                ![object]::Equals($field['visible'],$true) -or ![object]::Equals($field['offscreen'],$false) -or
                ![object]::Equals($field['uiaFocusable'],$true) -or $field['valuePattern'] -isnot [bool] -or
                ($roles[$j] -ceq 'Edit' -and !$field.valuePattern)) { throw "Invalid UIA field $i.$j" }
        }
    }

    $locales = Read-MrCiObject $LocalesPath -LocaleReport
    if (![object]::Equals($locales['schema'],'memreduct-desktop-locales/3') -or ![object]::Equals($locales['passed'],$true) -or
        !$locales.ContainsKey('error') -or $null -ne $locales.error -or ![object]::Equals($locales['elevated'],$false) -or
        ![object]::Equals($locales['profile'],'Release') -or ![object]::Equals($locales['target'],(Get-MrRustTarget $Architecture)) -or
        $locales['executableSha256'] -isnot [string] -or $locales.executableSha256 -ine $uia.exeSha256 -or
        $locales['localeSha256'] -isnot [string] -or $locales.localeSha256 -ine $uia.catalogSha256 -or
        ($PackageCommit -and ![object]::Equals($locales['packageCommit'],$PackageCommit)) -or
        $locales['comboItems'] -isnot [array] -or $locales.comboItems.Count -ne 32 -or
        $locales['cases'] -isnot [array] -or $locales.cases.Count -ne 33) { throw 'Incomplete or mismatched locale evidence' }
    $remaining = [Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
    foreach ($item in $locales.comboItems) {
        if ($item -isnot [string] -or [string]::IsNullOrWhiteSpace($item) -or !$remaining.Add($item)) {
            throw 'Invalid or duplicate locale in language list'
        }
    }
    if (!$remaining.Remove('Default (English)')) { throw 'Missing default locale' }
    $previousRtl = $false
    for ($i=0; $i -lt $locales.cases.Count; $i++) {
        $row = $locales.cases[$i]
        if ($row -isnot [hashtable] -or ![object]::Equals($row['passed'],$true) -or $row['language'] -isnot [string] -or
            $row['failedFields'] -isnot [array] -or $row.failedFields.Count -or
            $row['expected'] -isnot [hashtable] -or $row['actual'] -isnot [hashtable]) { throw "Invalid locale case $i" }
        $rtl = $row.language -cin 'العربية','עברית','فارسی'
        $phase = if (!$i) { 'UnknownLanguageFallback' } elseif ($i -eq 32) { 'ApplyDefault' }
                 elseif ($previousRtl -and !$rtl) { 'ApplyReturnToLtr' } else { 'Apply' }
        $previousRtl = $rtl
        $style = if ($rtl) { 0x00402000L } else { 0L }
        $saved = if (!$i) { 'unknown-desktop-test-language' } elseif ($i -eq 32) { '' } else { $row.language }
        if (![object]::Equals($row['phase'],$phase) -or ($i -in 0,31,32 -and $row.language -cne 'English') -or
            ($i -gt 0 -and $i -lt 32 -and !$remaining.Remove($row.language)) -or
            ![object]::Equals($row.actual['mainRtlStyle'],$style) -or ![object]::Equals($row.actual['settingsRtlStyle'],$style) -or
            ![object]::Equals($row.actual['saved'],$saved) -or $row.actual['memoryGroups'] -isnot [array] -or
            $row.actual.memoryGroups.Count -ne 4 -or $row.actual['trayPopup'] -isnot [array] -or !$row.actual.trayPopup.Count) {
            throw "Inconsistent locale phase or controls $i"
        }
        foreach ($key in 'elevate','apply','settings','settingsWindowCaption') {
            if ($row.actual[$key] -isnot [string] -or !$row.actual[$key]) { throw "Missing locale caption $i.$key" }
        }
        # The producer compares the entire nested tray and dashboard, including
        # exact Unicode labels. A stale passed=true must not override a difference.
        $expected = ConvertTo-Json -InputObject $row.expected -Depth 10 -Compress
        $actual = ConvertTo-Json -InputObject $row.actual -Depth 10 -Compress
        if (![string]::Equals($expected,$actual,[StringComparison]::Ordinal)) { throw "Mismatched locale controls $i" }
    }
}
