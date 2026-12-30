#Requires -Version 7.0
<#
    Offline MSI self-test. No msiexec, installed product lookup or payload execution.
    Fixtures are private copies under TEMP. Uses the caller's independent ZIP pins.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)][ValidateSet('x64','arm64')][string]$Architecture,
    [Parameter(Mandatory)][string]$PackagePath,
    [Parameter(Mandatory)][string]$PackageSha256,
    [Parameter(Mandatory)][string]$SourceSha256
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'memreduct-paths.ps1')
. (Join-Path $PSScriptRoot '../packaging/rust-msi/Layout.ps1')
$builder = Join-Path $PSScriptRoot 'package-rust-msi.ps1'
$tempRoot = Get-MrCanonicalPath ([IO.Path]::GetTempPath())
$root = Join-Path $tempRoot ('memreduct-rs-msi-test-' + [guid]::NewGuid().ToString('N'))
$inputPair = @{
    Architecture=$Architecture; PackagePath=(Get-MrCanonicalPath $PackagePath)
    PackageSha256=$PackageSha256; SourceSha256=$SourceSha256
}
$rejected = [Collections.Generic.List[string]]::new()

function Assert-MrRejected([string]$Case, [hashtable]$Options, [string]$Expected) {
    $message = ''
    try { $null = & $builder @Options } catch { $message = $_.Exception.Message }
    if (!$message.Contains($Expected)) { throw "Expected $Case rejection '$Expected', got '$message'" }
    $rejected.Add($Case)
    Write-Host "PASS rejected $Case"
}

function Assert-MrMarkerSchema($Receipt) {
    # Inspect the actual MSI independently of the layout builder. No HKCU
    # access. Check the registry KeyPath requirements of ICE38 and ICE43,
    # including the owner of the non-advertised .lnk.
    $key = 'Software\MemReductRust-' + $Receipt.upgradeCode.Trim('{}')
    if ($Receipt.markerKey -cne $key) { throw 'Unexpected marker path' }
    $db = [MemReduct.Preview.Database]::new($Receipt.msiPath,$false)
    try {
        $components = $db.ReadRows('SELECT `Component`,`Attributes`,`KeyPath` FROM `Component`')
        $registry = $db.ReadRows('SELECT `Registry`,`Root`,`Key`,`Name`,`Value`,`Component_` FROM `Registry`')
        $locators = $db.ReadRows('SELECT `Signature_`,`Root`,`Key`,`Name`,`Type` FROM `RegLocator`')
        $search = $db.ReadRows('SELECT `Property`,`Signature_` FROM `AppSearch`')
        $links = $db.ReadRows('SELECT `Component_`,`Target` FROM `Shortcut`')
        $tables = $db.ReadRows('SELECT `Name` FROM `_Tables`')
        $actions = $db.ReadRows('SELECT `Action`,`Sequence` FROM `InstallExecuteSequence`')
        $conditions = $db.ReadRows('SELECT `Condition` FROM `LaunchCondition`')
    } finally { $db.Dispose() }
    if ($components.Length -ne 5 -or $registry.Length -ne 5 -or $locators.Length -ne 6 -or
        $links.Length -ne 1 -or $links[0][0] -cne 'gui' -or $links[0][1] -cne '[#gui]' -or
        @($tables | Where-Object { $_[0] -in 'RemoveRegistry','CustomAction' }).Count -or
        @($actions | Where-Object { $_[0] -ceq 'RemoveRegistryValues' -and $_[1] -eq '2600' }).Count -ne 1 -or
        @($actions | Where-Object { $_[0] -ceq 'WriteRegistryValues' -and $_[1] -eq '5000' }).Count -ne 1) {
        throw 'Unexpected MSI marker schema, shortcut or registry action'
    }
    $properties = foreach ($id in 'default','cli','gui','lang','license','portable') {
        $name = if ($id -ne 'default') { $id } else { '' }
        $prop = 'MRKEY' + $id.ToUpperInvariant()
        if (@($locators | Where-Object {
                $_[0] -ceq "Existing_$id" -and $_[1] -eq '1' -and $_[2] -ceq $key -and
                $_[3] -ceq $name -and $_[4] -eq '18'
            }).Count -ne 1 -or @($search | Where-Object {
                $_[0] -ceq $prop -and $_[1] -ceq "Existing_$id"
            }).Count -ne 1) {
            throw "Missing HKCU collision check for $id"
        }
        if ($name -and (@($components | Where-Object {
                $_[0] -ceq $id -and $_[1] -eq '260' -and $_[2] -ceq "Marker_$id"
            }).Count -ne 1 -or @($registry | Where-Object {
                $_[0] -ceq "Marker_$id" -and $_[1] -eq '1' -and $_[2] -ceq $key -and
                $_[3] -ceq $id -and $_[4] -ceq '#1' -and $_[5] -ceq $id
            }).Count -ne 1)) {
            throw "Invalid HKCU component KeyPath for $id"
        }
        $prop
    }
    $expected = "Installed OR MROLDPRODUCTS OR MRNEWERPRODUCTS OR NOT ($($properties -join ' OR '))"
    if (@($conditions | Where-Object { $_[0] -ceq $expected }).Count -ne 1) {
        throw 'Missing registry collision launch condition'
    }
    Write-Host 'PASS five HKCU DWORD KeyPaths, GUI link ownership and six collision searches'
}

function Assert-MrUpgradeSchema($Receipt) {
    # Read the persisted database, including the upgrade flags and their
    # transaction boundary, independently from the layout's exact row check.
    $db = [MemReduct.Preview.Database]::new($Receipt.msiPath,$false)
    try {
        $upgrade = $db.ReadRows('SELECT `UpgradeCode`,`VersionMin`,`VersionMax`,`Language`,`Attributes`,`Remove`,`ActionProperty` FROM `Upgrade`')
        $props = @{}
        foreach ($row in $db.ReadRows('SELECT `Property`,`Value` FROM `Property`')) { $props[$row[0]] = $row[1] }
        $sequence = @{}
        foreach ($row in $db.ReadRows('SELECT `Action`,`Sequence`,`Condition` FROM `InstallExecuteSequence`')) {
            $sequence[$row[0]] = [int]$row[1]
            if ($row[0] -ceq 'RemoveExistingProducts' -and $row[2] -cne 'MROLDPRODUCTS AND NOT Installed') {
                throw 'Expected a removal limited to an upgrade'
            }
        }
        $guards = @($db.ReadRows('SELECT `Condition` FROM `LaunchCondition`') | ForEach-Object { $_[0] })
        $removals = $db.ReadRows('SELECT `FileName`,`DirProperty`,`InstallMode` FROM `RemoveFile`')
        $signatures = $db.ReadRows('SELECT `FileName` FROM `Signature`')
        $dialogs = $db.ReadRows('SELECT `Dialog`,`Attributes`,`Control_First`,`Control_Default`,`Control_Cancel` FROM `Dialog`')
        $buttons = $db.ReadRows('SELECT `Dialog_`,`Control`,`Control_Next` FROM `Control` WHERE `Type` = ''PushButton''')
        $events = $db.ReadRows('SELECT `Dialog_`,`Control_`,`Event`,`Argument` FROM `ControlEvent`')
        $ui = @{}
        foreach ($row in $db.ReadRows('SELECT `Action`,`Sequence` FROM `InstallUISequence`')) { $ui[$row[0]] = [int]$row[1] }
        $link = $db.ReadRows('SELECT `Name`,`Arguments`,`WkDir` FROM `Shortcut`')
        if ($db.GetSummary(15) -cne '10') { throw 'MSI requests elevation or lacks its cabinet' }
    } finally { $db.Dispose() }
    $name = if ($Receipt.architecture -ceq 'arm64') { 'Mem Reduct Rust ARM64' } else { 'Mem Reduct Rust x64' }
    if ($props.ProductName -cne $name -or $props.ProductVersion -cne $Receipt.version -or
        $Receipt.directory -cne $name -or $Receipt.menuDirectory -cne $name -or $Receipt.shortcutName -cne "$name.lnk" -or
        $link[0][0] -cne "MRGUI|$name" -or $link[0][1] -or $link[0][2] -cne 'MrRustDirectory' -or
        $props.ARPPRODUCTICON -cne 'MemReduct.ico' -or
        $props.ContainsKey('ALLUSERS') -or $guards -cnotcontains 'NOT ALLUSERS') { throw 'Unexpected per-user MSI identity' }
    if ($upgrade.Length -ne 2 -or $props.UpgradeCode -cne $Receipt.upgradeCode -or
        $props.ProductCode -cne $Receipt.productCode -or $guards -cnotcontains 'Installed OR NOT MRNEWERPRODUCTS') {
        throw 'Missing MSI downgrade guard'
    }
    foreach ($row in $upgrade) {
        if ($row[0] -cne $Receipt.upgradeCode -or $row[3] -or $row[5] -or
            $row[6] -cnotin ($props.SecureCustomProperties -split ';')) { throw 'Unexpected upgrade scope' }
        if ($row[6] -ceq 'MROLDPRODUCTS' -and $row[1] -ceq '0.0.0' -and
            $row[2] -ceq $Receipt.version -and $row[4] -eq '256') { continue }
        if ($row[6] -ceq 'MRNEWERPRODUCTS' -and $row[1] -ceq $Receipt.version -and
            !$row[2] -and $row[4] -eq '258') { continue }
        throw 'Unexpected MSI upgrade range or detection flags'
    }
    $last = 0
    foreach ($action in 'FindRelatedProducts','AppSearch','LaunchConditions','InstallValidate','InstallInitialize',
        'RemoveExistingProducts','ProcessComponents','InstallFiles','InstallFinalize') {
        if ($sequence[$action] -le $last) { throw "Missing or out-of-order action $action" }
        $last = $sequence[$action]
    }
    if ($removals.Length -ne 2 -or @($removals | Where-Object {
        $_[0] -or $_[1] -cnotin 'MrRustDirectory','MrRustMenu' -or $_[2] -ne '2'
    }).Count) { throw 'Only removal of empty installation and menu directories is permitted' }
    $targets = @($signatures | ForEach-Object { ($_[0] -split '\|')[-1] })
    if ($targets.Count -ne 6 -or $targets -cnotcontains "$name.lnk") { throw 'Missing Start menu collision guard' }
    foreach ($file in $Receipt.files) {
        if ($targets -cnotcontains (Split-Path -Leaf $file.path)) { throw "Missing collision guard for $($file.path)" }
    }
    if ($dialogs.Length -ne 7 -or $ui.InstallDlg -ne 1200 -or $ui.UpgradeDlg -ne 1210 -or
        $ui.MaintenanceDlg -ne 1220 -or $ui.ProgressDlg -ne 1280 -or $ui.ExecuteAction -ne 1300 -or
        $ui.CompleteDlg -ne -1 -or $ui.CanceledDlg -ne -2 -or $ui.FailedDlg -ne -3 -or
        @($events | Where-Object { $_[2] -cnotin 'EndDialog','ReinstallMode','Reinstall','Remove' }).Count) {
        throw 'Missing installer UI or an unexpected control event'
    }
    foreach ($dialog in $dialogs) {
        $id = $dialog[0]
        $tabs = @{}
        foreach ($button in $buttons) {
            if ($button[0] -cne $id) { continue }
            $tabs[$button[1]] = $button[2]
            $result = if ($button[1] -ceq 'Cancel') { 'Exit' } else { 'Return' }
            if (@($events | Where-Object {
                $_[0] -ceq $id -and $_[1] -ceq $button[1] -and $_[2] -ceq 'EndDialog' -and $_[3] -ceq $result
            }).Count -ne 1) { throw "Invalid navigation for $id/$($button[1])" }
        }
        $expected = if ($id -ceq 'ProgressDlg') { '5' } else { '7' }
        if (!$ui.ContainsKey($id) -or $dialog[1] -cne $expected -or !$tabs.ContainsKey($dialog[4]) -or
            ($dialog[3] -and !$tabs.ContainsKey($dialog[3]))) { throw "Invalid MSI dialog $id" }
        $current = $dialog[2]
        while ($tabs.Count) {
            if (!$tabs.ContainsKey($current)) { throw "Incomplete keyboard navigation in $id" }
            $next = $tabs[$current]
            $tabs.Remove($current)
            $current = $next
        }
        if ($current -cne $dialog[2]) { throw "Broken tab order in $id" }
    }
    Write-Host 'PASS stable per-user product, exclusive upgrade, inclusive downgrade detection, rollback sequence and file ownership'
}

function Assert-MrFamily($Receipt) {
    $inputManifest = @{
        architecture=$Receipt.architecture; version=$Receipt.version; files=$Receipt.files
        sourceArchive=@{sha256=$Receipt.sourceSha256}
    }
    $build = New-MrPreviewLayout $inputManifest $Receipt.packageSha256 $Receipt.cabinetSha256
    $rebuild = New-MrPreviewLayout $inputManifest ('f' * 64) $Receipt.cabinetSha256
    $inputManifest.version = if ($Receipt.version -ceq '1.0.0') { '2.0.0' } else { '1.0.0' }
    $other = New-MrPreviewLayout $inputManifest $Receipt.packageSha256 $Receipt.cabinetSha256
    foreach ($release in $other,$rebuild) {
        if ($release.productCode -ceq $Receipt.productCode -or $release.packageCode -ceq $Receipt.packageCode -or
            $release.upgradeCode -cne $Receipt.upgradeCode -or $release.markerKey -cne $Receipt.markerKey -or
            (ConvertTo-Json $release.tables.Component.rows -Compress) -cne (ConvertTo-Json $build.tables.Component.rows -Compress)) {
            throw 'Unexpected product, package, family or component identity across releases'
        }
    }
    $inputManifest.version = $Receipt.version
    $inputManifest.architecture = if ($Receipt.architecture -ceq 'arm64') { 'x64' } else { 'arm64' }
    $other = New-MrPreviewLayout $inputManifest $Receipt.packageSha256 $Receipt.cabinetSha256
    if ($other.upgradeCode -ceq $Receipt.upgradeCode -or $other.productCode -ceq $Receipt.productCode -or
        $other.directory -ceq $Receipt.directory -or $other.markerKey -ceq $Receipt.markerKey -or
        $other.menuDirectory -ceq $Receipt.menuDirectory) { throw 'Architecture families overlap' }
    foreach ($invalid in '03.6.0','3.6','3.6.0-preview.1','3.6.0.1','256.0.0','0.256.0','0.0.65536',"3.6.0`n") {
        $inputManifest.version = $invalid
        try { $null = New-MrPreviewLayout $inputManifest $Receipt.packageSha256 $Receipt.cabinetSha256 }
        catch { if ($_.Exception.Message -like 'Expected an MSI-compatible release*') { continue }; throw }
        throw "Accepted an invalid MSI version $invalid"
    }
    Write-Host 'PASS stable family and components, distinct rebuild/architecture identities and strict version bounds'
}

$null = New-Item -ItemType Directory -Path $root
try {
    $out = Join-Path $root 'unsigned release'
    $baseline = & $builder @inputPair -OutputDirectory $out -PassThru
    $verify = $inputPair + @{ VerifyOnly=$true; MsiPath=$baseline.msiPath; MsiSha256=$baseline.msiSha256 }
    $check = & $builder @verify -PassThru
    if ($check.msiSha256 -cne $baseline.msiSha256 -or $check.signed -or $check.productionReady -or
        $check.files.Count -ne 5 -or $check.architecture -ine $Architecture -or $check.autoUpdate) {
        throw 'Unexpected MSI verification receipt'
    }
    Assert-MrMarkerSchema $check
    Assert-MrUpgradeSchema $check
    Assert-MrFamily $check

    $rejectOutput = Join-Path $root 'must-not-exist'
    $build = $inputPair + @{ OutputDirectory=$rejectOutput }
    foreach ($case in 'PackageSha256','SourceSha256','MsiSha256') {
        $test = $verify.Clone()
        $test[$case] = '0' * 64
        $label = @{ PackageSha256='Application ZIP'; SourceSha256='Source ZIP'; MsiSha256='MSI' }[$case]
        Assert-MrRejected $case $test "$label SHA-256 mismatch"
    }
    $test = $build.Clone()
    $test.Architecture = if ($Architecture -eq 'x64') { 'arm64' } else { 'x64' }
    Assert-MrRejected 'wrong architecture' $test 'does not match requested architecture'
    $test = $build.Clone()
    $test.OutputDirectory = $out
    Assert-MrRejected 'existing output directory' $test 'new directory under TEMP'
    $test.OutputDirectory = $tempRoot
    Assert-MrRejected 'TEMP root as output' $test 'new directory under TEMP'

    $copy = Join-Path $root (Split-Path -Leaf $inputPair.PackagePath)
    $source = $copy -replace '\.zip$','-source.zip'
    [IO.File]::Copy($inputPair.PackagePath,$copy)
    [IO.File]::Copy(($inputPair.PackagePath -replace '\.zip$','-source.zip'),$source)
    [IO.File]::AppendAllText($source,'changed')
    $test = $build.Clone()
    $test.PackagePath = $copy
    $test.SourceSha256 = (Get-FileHash -LiteralPath $source).Hash
    Assert-MrRejected 'changed source with regenerated pin' $test 'Source archive hash mismatch'
    if (Test-Path -LiteralPath $rejectOutput) { throw 'Failure produced an MSI output directory' }

    # Even granting the caller an updated MSI hash must not permit alternate
    # installation paths, actions, metadata or a replacement cabinet.
    foreach ($needle in 'LocalAppDataFolder','InstallFiles','Rust contributors','MSCF','[#gui]','ProgramMenuFolder',
        'MemReductRust-','Marker_gui','WriteRegistryValues','RemoveRegistryValues','Existing_default',
        'RemoveExistingProducts','MRNEWERPRODUCTS','MROLDPRODUCTS','ExecuteAction','MemReduct.ico','InstallDlg') {
        $bytes = [IO.File]::ReadAllBytes($baseline.msiPath)
        $offset = [Text.Encoding]::ASCII.GetString($bytes).IndexOf($needle,[StringComparison]::Ordinal)
        if ($offset -lt 0) { throw "Fixture marker missing $needle" }
        $bytes[$offset] = $bytes[$offset] -bxor 1
        $copy = Join-Path $root "$needle.msi"
        [IO.File]::WriteAllBytes($copy,$bytes)
        $test = $verify.Clone()
        $test.MsiPath = $copy
        $test.MsiSha256 = (Get-FileHash -LiteralPath $copy).Hash
        Assert-MrRejected "regenerated MSI pin with altered $needle" $test 'differs from reproducible unsigned release'
    }
    Write-Host "MSI SELF-TEST PASSED $Architecture SHA-256 $($baseline.msiSha256), $($rejected.Count) expected rejections"
} finally {
    if ((Get-MrCanonicalPath $root) -ceq $root -and (Test-MrChildPath $root $tempRoot) -and
        (Split-Path -Leaf $root) -cmatch '^memreduct-rs-msi-test-[a-f0-9]{32}$') {
        Remove-Item -LiteralPath $root -Recurse -Force
    }
}
