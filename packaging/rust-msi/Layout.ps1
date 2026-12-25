# Names and sequences here form the exact allow-list, including at verification.
# One standard Start menu link and one private HKCU key with five values.
# No CustomAction, service, Run entry, scheduled task or updater.
function Get-MrPreviewGuid([string]$Identity) {
    $stream = [IO.MemoryStream]::new([Text.Encoding]::UTF8.GetBytes("MemReduct.RustPreview.MSI/$Identity"))
    try { $hex = (Get-FileHash -InputStream $stream -Algorithm SHA256).Hash }
    finally { $stream.Dispose() }
    # RFC 9562 UUIDv8 (application-defined payload, standard variant bits).
    $id = $hex.Substring(0,12) + '8' + $hex.Substring(13,3) + '8' + $hex.Substring(17,15)
    return ([guid]$id).ToString('B').ToUpperInvariant()
}

function New-MrPreviewLayout($Manifest, [string]$AppHash, [string]$CabinetHash) {
    $arch = $Manifest.architecture
    $version = $Manifest.version
    if ($version -cnotmatch '^(\d{1,3})\.(\d{1,3})\.(\d{1,5})-preview\.(\d+)$' -or
        [int]$Matches[1] -gt 255 -or [int]$Matches[2] -gt 255 -or [int]$Matches[3] -gt 65535) {
        throw 'Expected an MSI-compatible Rust preview version'
    }
    $numeric = "$($Matches[1]).$($Matches[2]).$($Matches[3])"
    $platform = if ($arch -ceq 'arm64') { 'Arm64' } else { 'x64' }
    $directory = "Mem Reduct Rust Preview $arch"
    $short = if ($arch -ceq 'arm64') { 'MRRPARM' } else { 'MRRPX64' }
    # A private, versioned Programs subdirectory avoids the upstream app's
    # shortcuts. Refuse even a pre-existing empty directory on first install.
    $menu = "$directory $version $($AppHash.Substring(0,12))"
    $menuShort = 'MR' + $AppHash.Substring(0,6).ToUpperInvariant()
    $product = "$directory $version (unsigned)"
    $maker = 'Mem Reduct Rust Preview contributors'
    # Never service the C product or a different preview. Bump recipe on MSI changes.
    $packageCode = Get-MrPreviewGuid "recipe-4/$arch/$AppHash/$CabinetHash"
    $productCode = Get-MrPreviewGuid "product-with-markers/$arch/$AppHash"
    $upgradeCode = Get-MrPreviewGuid "family/$arch"
    $markerKey = 'Software\MemReductRustPreview-' + $productCode.Trim('{}')
    $summary = [ordered]@{
        1 = 1252; 2 = 'Installation Database'; 3 = $product; 4 = $maker
        7 = "$platform;1033"; 9 = $packageCode; 14 = 500
        15 = 10 # compressed (2) + no elevation requested (8)
        18 = 'Mem Reduct Rust preview MSI builder'; 19 = 2
    }
    $tables = [ordered]@{}
    function Add-MrTable([string]$Name, [string]$Definition, [object[]]$Rows) {
        $columns = @([regex]::Matches(($Definition -split ' PRIMARY KEY ')[0], '`[^`]+`') | ForEach-Object Value)
        $tables[$Name] = @{
            create = 'CREATE TABLE `{0}` ({1})' -f $Name,$Definition
            insert = ('INSERT INTO `{0}` ({1}) VALUES ({2})' -f $Name,($columns -join ','),(('?' * $columns.Count).ToCharArray() -join ','))
            rows = $Rows
        }
    }
    $payload = [ordered]@{
        cli = 'MRCLI.EXE|memreduct-rs.exe'
        gui = 'MRGUI.EXE|memreduct-rs-gui.exe'
        lang = 'MRLOC.LNG|memreduct.lng'
        license = 'LICENSE'
        portable = 'portable.dat'
    }
    # RegLocator can detect nonempty values, not the mere existence of
    # a key. The hosted preflight independently requires an absent key.
    $search = [Collections.Generic.List[object]]::new()
    $search.Add(@('MRPREVIEWOCCUPIED','ExistingDirectory'))
    $search.Add(@('MRMENUOCCUPIED','ExistingMenu'))
    $locator = [Collections.Generic.List[object]]::new()
    $markerProperties = foreach ($id in @('default') + @($payload.Keys)) {
        $property = 'MRKEY' + $id.ToUpperInvariant()
        $valueName = if ($id -ne 'default') { $id }
        $search.Add(@($property,"Existing_$id"))
        $locator.Add(@("Existing_$id",1,$markerKey,$valueName,18)) # raw, 64-bit HKCU
        $property
    }
    $hidden = $markerProperties -join ';'
    Add-MrTable Property '`Property` CHAR(72) NOT NULL, `Value` CHAR(0) NOT NULL LOCALIZABLE PRIMARY KEY `Property`' @(
        @('ProductCode',$productCode), @('UpgradeCode',$upgradeCode), @('ProductName',$product),
        @('Manufacturer',$maker), @('ProductVersion',$numeric), @('ProductLanguage','1033'),
        @('ARPNOMODIFY','1'), @('SecureCustomProperties',"MRPREVIEWRELATED;MRPREVIEWOCCUPIED;MRMENUOCCUPIED;$hidden"),
        @('MsiHiddenProperties',$hidden),
        @('MrPreviewVersion',$version), @('MrPreviewZipSha256',$AppHash),
        @('MrPreviewSourceSha256',$Manifest.sourceArchive.sha256)
    )
    Add-MrTable Directory '`Directory` CHAR(72) NOT NULL, `Directory_Parent` CHAR(72), `DefaultDir` CHAR(255) NOT NULL LOCALIZABLE PRIMARY KEY `Directory`' @(
        @('TARGETDIR',$null,'SourceDir'), @('LocalAppDataFolder','TARGETDIR','.'),
        @('MrPreviewDirectory','LocalAppDataFolder',"$short|$directory"),
        @('ProgramMenuFolder','TARGETDIR','.'), @('MrPreviewMenu','ProgramMenuFolder',"$menuShort|$menu")
    )
    Add-MrTable Feature '`Feature` CHAR(38) NOT NULL, `Feature_Parent` CHAR(38), `Title` CHAR(64) LOCALIZABLE, `Description` CHAR(255) LOCALIZABLE, `Display` SHORT, `Level` SHORT NOT NULL, `Directory_` CHAR(72), `Attributes` SHORT NOT NULL PRIMARY KEY `Feature`' (,@(
        'Preview',$null,'Rust Preview',$null,1,1,'MrPreviewDirectory',24
    ))
    $components = [Collections.Generic.List[object]]::new()
    $links = [Collections.Generic.List[object]]::new()
    $files = [Collections.Generic.List[object]]::new()
    $markers = [Collections.Generic.List[object]]::new()
    foreach ($id in $payload.Keys) {
        $name = ($payload[$id] -split '\|')[-1]
        $source = @($Manifest.files | Where-Object path -CEQ "app/$name")
        if ($source.Count -ne 1) { throw "Expected a unique verified payload file $name" }
        # A changed KeyPath needs a new component identity. ICE38 and ICE43
        # require a per-component HKCU marker for profile files and the link.
        $guid = Get-MrPreviewGuid "marker/$productCode/$name"
        $components.Add(@($id,$guid,'MrPreviewDirectory',260,$null,"Marker_$id")) # 64-bit | RegistryKeyPath
        # Named DWORD only. Never use -, * or RemoveRegistry to delete a tree.
        $markers.Add(@("Marker_$id",1,$markerKey,$id,'#1',$id))
        $links.Add(@('Preview',$id))
        $fileVersion = $language = $null
        if ($name.EndsWith('.exe')) { $fileVersion = "$numeric.0"; $language = '1033' }
        $files.Add(@($id,$id,$payload[$id],[int]$source[0].size,$fileVersion,$language,16896,($files.Count+1)))
    }
    Add-MrTable Component '`Component` CHAR(72) NOT NULL, `ComponentId` CHAR(38), `Directory_` CHAR(72) NOT NULL, `Attributes` SHORT NOT NULL, `Condition` CHAR(255), `KeyPath` CHAR(72) PRIMARY KEY `Component`' $components.ToArray()
    Add-MrTable Registry '`Registry` CHAR(72) NOT NULL, `Root` SHORT NOT NULL, `Key` CHAR(255) NOT NULL LOCALIZABLE, `Name` CHAR(255) LOCALIZABLE, `Value` CHAR(0) LOCALIZABLE, `Component_` CHAR(72) NOT NULL PRIMARY KEY `Registry`' $markers.ToArray()
    Add-MrTable FeatureComponents '`Feature_` CHAR(38) NOT NULL, `Component_` CHAR(72) NOT NULL PRIMARY KEY `Feature_`, `Component_`' $links.ToArray()
    Add-MrTable File '`File` CHAR(72) NOT NULL, `Component_` CHAR(72) NOT NULL, `FileName` CHAR(255) NOT NULL LOCALIZABLE, `FileSize` LONG NOT NULL, `Version` CHAR(72), `Language` CHAR(20), `Attributes` SHORT, `Sequence` SHORT NOT NULL PRIMARY KEY `File`' $files.ToArray()
    Add-MrTable Media '`DiskId` SHORT NOT NULL, `LastSequence` SHORT NOT NULL, `DiskPrompt` CHAR(64) LOCALIZABLE, `Cabinet` CHAR(255), `VolumeLabel` CHAR(32), `Source` CHAR(72) PRIMARY KEY `DiskId`' (,@(
        1,$files.Count,$null,'#payload.cab',$null,$null
    ))
    # A file reference creates a regular link, with no advertised feature or launch flags.
    Add-MrTable Shortcut '`Shortcut` CHAR(72) NOT NULL, `Directory_` CHAR(72) NOT NULL, `Name` CHAR(128) NOT NULL LOCALIZABLE, `Component_` CHAR(72) NOT NULL, `Target` CHAR(72) NOT NULL, `Arguments` CHAR(255), `Description` CHAR(255) LOCALIZABLE, `Hotkey` SHORT, `Icon_` CHAR(72), `IconIndex` SHORT, `ShowCmd` SHORT, `WkDir` CHAR(72), `DisplayResourceDLL` CHAR(255), `DisplayResourceId` SHORT, `DescriptionResourceDLL` CHAR(255), `DescriptionResourceId` SHORT PRIMARY KEY `Shortcut`' (,@(
        'StartPreview','MrPreviewMenu',"MRGUI|$directory",'gui','[#gui]',$null,$product,
        $null,$null,$null,1,'MrPreviewDirectory',$null,$null,$null,$null
    ))
    Add-MrTable CreateFolder '`Directory_` CHAR(72) NOT NULL, `Component_` CHAR(72) NOT NULL PRIMARY KEY `Directory_`, `Component_`' (,@('MrPreviewMenu','gui'))
    # A null FileName only removes the directory if empty, never an INI or unknown file.
    Add-MrTable RemoveFile '`FileKey` CHAR(72) NOT NULL, `Component_` CHAR(72) NOT NULL, `FileName` CHAR(255) LOCALIZABLE, `DirProperty` CHAR(72) NOT NULL, `InstallMode` SHORT NOT NULL PRIMARY KEY `FileKey`' @(
        @('RemoveEmptyPreview','cli',$null,'MrPreviewDirectory',2),
        @('RemoveEmptyMenu','gui',$null,'MrPreviewMenu',2)
    )
    Add-MrTable Upgrade '`UpgradeCode` CHAR(38) NOT NULL, `VersionMin` CHAR(20), `VersionMax` CHAR(20), `Language` CHAR(255), `Attributes` LONG NOT NULL, `Remove` CHAR(255), `ActionProperty` CHAR(72) NOT NULL PRIMARY KEY `UpgradeCode`, `VersionMin`, `VersionMax`, `Language`, `Attributes`' (,@(
        $upgradeCode,'0.0.0',$null,$null,2,$null,'MRPREVIEWRELATED'
    ))
    # AppSearch queries Signature even for directory-only searches. The
    # absence of a *row* directs DrLocator to find a directory, while a
    # missing table can fail the query itself with MSI error 2228.
    Add-MrTable Signature '`Signature` CHAR(72) NOT NULL, `FileName` CHAR(255) NOT NULL, `MinVersion` CHAR(20), `MaxVersion` CHAR(20), `MinSize` LONG, `MaxSize` LONG, `MinDate` LONG, `MaxDate` LONG, `Languages` CHAR(255) PRIMARY KEY `Signature`' @()
    Add-MrTable AppSearch '`Property` CHAR(72) NOT NULL, `Signature_` CHAR(72) NOT NULL PRIMARY KEY `Property`, `Signature_`' $search.ToArray()
    Add-MrTable RegLocator '`Signature_` CHAR(72) NOT NULL, `Root` SHORT NOT NULL, `Key` CHAR(255) NOT NULL, `Name` CHAR(255), `Type` SHORT PRIMARY KEY `Signature_`' $locator.ToArray()
    Add-MrTable DrLocator '`Signature_` CHAR(72) NOT NULL, `Parent` CHAR(72), `Path` CHAR(255), `Depth` SHORT PRIMARY KEY `Signature_`, `Parent`, `Path`' @(
        @('ExistingDirectory',$null,"[LocalAppDataFolder]$directory",0),
        @('ExistingMenu',$null,"[ProgramMenuFolder]$menu",0)
    )
    Add-MrTable LaunchCondition '`Condition` CHAR(255) NOT NULL, `Description` CHAR(255) NOT NULL LOCALIZABLE PRIMARY KEY `Condition`' @(
        @('NOT ALLUSERS','Only per-user installation is supported.'),
        @('Installed OR NOT MRPREVIEWRELATED','Remove the other Rust preview first.'),
        @("Installed OR NOT ($($markerProperties -join ' OR '))",'The Rust preview registry markers already exist.'),
        @('Installed OR NOT MRMENUOCCUPIED','The Rust preview Start menu directory already exists.'),
        @('Installed OR NOT MRPREVIEWOCCUPIED','Back up and move the existing Rust preview directory first.')
    )
    Add-MrTable InstallExecuteSequence '`Action` CHAR(72) NOT NULL, `Condition` CHAR(255), `Sequence` SHORT PRIMARY KEY `Action`' @(
        @('FindRelatedProducts',$null,25), @('AppSearch',$null,50), @('LaunchConditions',$null,100),
        @('CostInitialize',$null,800), @('FileCost',$null,900), @('CostFinalize',$null,1000),
        @('InstallValidate',$null,1400), @('InstallInitialize',$null,1500),
        @('ProcessComponents',$null,1600), @('UnpublishFeatures',$null,1800),
        @('RemoveRegistryValues',$null,2600),
        @('RemoveShortcuts',$null,3200), @('RemoveFiles',$null,3500), @('RemoveFolders',$null,3600),
        @('CreateFolders',$null,3700), @('InstallFiles',$null,4000), @('CreateShortcuts',$null,4500),
        @('WriteRegistryValues',$null,5000),
        @('RegisterUser',$null,6000), @('RegisterProduct',$null,6100),
        @('PublishFeatures',$null,6300), @('PublishProduct',$null,6400), @('InstallFinalize',$null,6600)
    )
    return [pscustomobject]@{
        tables=$tables; summary=$summary; productCode=$productCode; upgradeCode=$upgradeCode
        packageCode=$packageCode; directory=$directory; payload=$payload; numericVersion=$numeric
        menuDirectory=$menu; shortcutName="$directory.lnk"; markerKey=$markerKey
    }
}
