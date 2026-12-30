# Names and sequences here form the exact allow-list, including at verification.
# One standard Start menu link and one private HKCU key with five values.
# No CustomAction, service, Run entry, scheduled task or updater.
function Get-MrPreviewGuid([string]$Identity) {
    # A separate namespace keeps both architectures independent of Preview and upstream.
    $stream = [IO.MemoryStream]::new([Text.Encoding]::UTF8.GetBytes("MemReduct.RustStable.MSI/$Identity"))
    try { $hex = (Get-FileHash -InputStream $stream -Algorithm SHA256).Hash }
    finally { $stream.Dispose() }
    # RFC 9562 UUIDv8 (application-defined payload, standard variant bits).
    $id = $hex.Substring(0,12) + '8' + $hex.Substring(13,3) + '8' + $hex.Substring(17,15)
    return ([guid]$id).ToString('B').ToUpperInvariant()
}

function New-MrPreviewLayout($Manifest, [string]$AppHash, [string]$CabinetHash, [IO.FileInfo]$ProductIcon) {
    $arch = $Manifest.architecture
    $version = $Manifest.version
    if ($arch -cnotin 'x64','arm64') { throw 'Unsupported MSI architecture' }
    if ($version -isnot [string] -or $version -cnotmatch '\A(0|[1-9][0-9]{0,2})\.(0|[1-9][0-9]{0,2})\.(0|[1-9][0-9]{0,4})\z' -or
        [int]$Matches[1] -gt 255 -or [int]$Matches[2] -gt 255 -or [int]$Matches[3] -gt 65535) {
        throw 'Expected an MSI-compatible release version (major.minor.patch)'
    }
    $numeric = $version
    $platform = if ($arch -ceq 'arm64') { 'Arm64' } else { 'x64' }
    $directory = if ($arch -ceq 'arm64') { 'Mem Reduct Rust ARM64' } else { 'Mem Reduct Rust x64' }
    $short = if ($arch -ceq 'arm64') { 'MRRSARM' } else { 'MRRSX64' }
    $menu = $product = $directory
    $maker = 'Mem Reduct Rust contributors'
    # Bump the recipe on MSI changes. Same-version rebuilds are distinct products
    # and are rejected by the inclusive upper upgrade range below.
    $packageCode = Get-MrPreviewGuid "recipe-1/$arch/$version/$AppHash/$CabinetHash"
    $productCode = Get-MrPreviewGuid "product/$arch/$version/$AppHash"
    $upgradeCode = Get-MrPreviewGuid "family/$arch"
    $markerKey = 'Software\MemReductRust-' + $upgradeCode.Trim('{}')
    $summary = [ordered]@{
        1 = 1252; 2 = 'Installation Database'; 3 = $product; 4 = $maker
        7 = "$platform;1033"; 9 = $packageCode; 14 = 500
        15 = 10 # compressed (2) + no elevation requested (8)
        18 = 'Mem Reduct Rust MSI builder'; 19 = 2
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
    # A previous removal can leave a profile, logs or unrelated files.
    # Only detect collisions at the exact six destinations this MSI owns.
    $signatures = [Collections.Generic.List[object]]::new()
    $directories = [Collections.Generic.List[object]]::new()
    $occupied = foreach ($id in $payload.Keys) {
        $property = 'MRFILE' + $id.ToUpperInvariant()
        $search.Add(@($property,"File_$id"))
        $signatures.Add(@("File_$id",$payload[$id],$null,$null,$null,$null,$null,$null,$null))
        $directories.Add(@("File_$id",$null,"[LocalAppDataFolder]$directory",0))
        $property
    }
    $search.Add(@('MRMENUOCCUPIED','ExistingMenu'))
    $signatures.Add(@('ExistingMenu',"MRGUI.LNK|$directory.lnk",$null,$null,$null,$null,$null,$null,$null))
    $directories.Add(@('ExistingMenu',$null,"[ProgramMenuFolder]$menu",0))
    $locator = [Collections.Generic.List[object]]::new()
    $markerProperties = foreach ($id in @('default') + @($payload.Keys)) {
        $property = 'MRKEY' + $id.ToUpperInvariant()
        $valueName = if ($id -ne 'default') { $id }
        $search.Add(@($property,"Existing_$id"))
        $locator.Add(@("Existing_$id",1,$markerKey,$valueName,18)) # raw, 64-bit HKCU
        $property
    }
    $hidden = ($markerProperties + $occupied + 'MRMENUOCCUPIED') -join ';'
    Add-MrTable Property '`Property` CHAR(72) NOT NULL, `Value` CHAR(0) NOT NULL LOCALIZABLE PRIMARY KEY `Property`' @(
        @('ProductCode',$productCode), @('UpgradeCode',$upgradeCode), @('ProductName',$product),
        @('Manufacturer',$maker), @('ProductVersion',$numeric), @('ProductLanguage','1033'),
        @('DefaultUIFont','Normal'), @('SecureCustomProperties',"MROLDPRODUCTS;MRNEWERPRODUCTS;$hidden"),
        @('MsiHiddenProperties',$hidden),
        @('MrRustVersion',$version), @('MrRustZipSha256',$AppHash),
        @('MrRustSourceSha256',$Manifest.sourceArchive.sha256)
    )
    # The first pass only needs payload names. A real package includes the
    # application's icon in Installed apps without adding a sixth disk file.
    if ($ProductIcon) {
        $tables.Property.rows += ,@('ARPPRODUCTICON','MemReduct.ico')
        Add-MrTable Icon '`Name` CHAR(72) NOT NULL, `Data` OBJECT NOT NULL PRIMARY KEY `Name`' (,@('MemReduct.ico',$ProductIcon))
    }
    Add-MrTable Directory '`Directory` CHAR(72) NOT NULL, `Directory_Parent` CHAR(72), `DefaultDir` CHAR(255) NOT NULL LOCALIZABLE PRIMARY KEY `Directory`' @(
        @('TARGETDIR',$null,'SourceDir'), @('LocalAppDataFolder','TARGETDIR','.'),
        @('MrRustDirectory','LocalAppDataFolder',"$short|$directory"),
        @('ProgramMenuFolder','TARGETDIR','.'), @('MrRustMenu','ProgramMenuFolder',"$short|$menu")
    )
    Add-MrTable Feature '`Feature` CHAR(38) NOT NULL, `Feature_Parent` CHAR(38), `Title` CHAR(64) LOCALIZABLE, `Description` CHAR(255) LOCALIZABLE, `Display` SHORT, `Level` SHORT NOT NULL, `Directory_` CHAR(72), `Attributes` SHORT NOT NULL PRIMARY KEY `Feature`' (,@(
        'Program',$null,$product,$null,1,1,'MrRustDirectory',24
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
        $guid = Get-MrPreviewGuid "marker/$upgradeCode/$name"
        $components.Add(@($id,$guid,'MrRustDirectory',260,$null,"Marker_$id")) # 64-bit | RegistryKeyPath
        # Named DWORD only. Never use -, * or RemoveRegistry to delete a tree.
        $markers.Add(@("Marker_$id",1,$markerKey,$id,'#1',$id))
        $links.Add(@('Program',$id))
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
        'StartProgram','MrRustMenu',"MRGUI|$directory",'gui','[#gui]',$null,$product,
        $null,$null,$null,1,'MrRustDirectory',$null,$null,$null,$null
    ))
    Add-MrTable CreateFolder '`Directory_` CHAR(72) NOT NULL, `Component_` CHAR(72) NOT NULL PRIMARY KEY `Directory_`, `Component_`' (,@('MrRustMenu','gui'))
    # A null FileName only removes the directory if empty, never an INI or unknown file.
    Add-MrTable RemoveFile '`FileKey` CHAR(72) NOT NULL, `Component_` CHAR(72) NOT NULL, `FileName` CHAR(255) LOCALIZABLE, `DirProperty` CHAR(72) NOT NULL, `InstallMode` SHORT NOT NULL PRIMARY KEY `FileKey`' @(
        @('RemoveEmptyProgram','cli',$null,'MrRustDirectory',2),
        @('RemoveEmptyMenu','gui',$null,'MrRustMenu',2)
    )
    # The lower interval includes 0.0.0 and excludes this release. The other
    # row only detects products >= this release, including a different build
    # with the same version. Null Remove means remove all installed features.
    Add-MrTable Upgrade '`UpgradeCode` CHAR(38) NOT NULL, `VersionMin` CHAR(20), `VersionMax` CHAR(20), `Language` CHAR(255), `Attributes` LONG NOT NULL, `Remove` CHAR(255), `ActionProperty` CHAR(72) NOT NULL PRIMARY KEY `UpgradeCode`, `VersionMin`, `VersionMax`, `Language`, `Attributes`' @(
        @($upgradeCode,'0.0.0',$numeric,$null,256,$null,'MROLDPRODUCTS'),
        @($upgradeCode,$numeric,$null,$null,258,$null,'MRNEWERPRODUCTS')
    )
    Add-MrTable Signature '`Signature` CHAR(72) NOT NULL, `FileName` CHAR(255) NOT NULL, `MinVersion` CHAR(20), `MaxVersion` CHAR(20), `MinSize` LONG, `MaxSize` LONG, `MinDate` LONG, `MaxDate` LONG, `Languages` CHAR(255) PRIMARY KEY `Signature`' $signatures.ToArray()
    Add-MrTable AppSearch '`Property` CHAR(72) NOT NULL, `Signature_` CHAR(72) NOT NULL PRIMARY KEY `Property`, `Signature_`' $search.ToArray()
    Add-MrTable RegLocator '`Signature_` CHAR(72) NOT NULL, `Root` SHORT NOT NULL, `Key` CHAR(255) NOT NULL, `Name` CHAR(255), `Type` SHORT PRIMARY KEY `Signature_`' $locator.ToArray()
    Add-MrTable DrLocator '`Signature_` CHAR(72) NOT NULL, `Parent` CHAR(72), `Path` CHAR(255), `Depth` SHORT PRIMARY KEY `Signature_`, `Parent`, `Path`' $directories.ToArray()
    # LaunchConditions has no guaranteed row order. A newer product owns
    # these same paths, so report only the version conflict in that case.
    $owned = 'Installed OR MROLDPRODUCTS OR MRNEWERPRODUCTS'
    Add-MrTable LaunchCondition '`Condition` CHAR(255) NOT NULL, `Description` CHAR(255) NOT NULL LOCALIZABLE PRIMARY KEY `Condition`' @(
        @('NOT ALLUSERS','Only per-user installation is supported.'),
        @('Installed OR NOT MRNEWERPRODUCTS','A newer or identical version of Mem Reduct Rust is already installed.'),
        @('Installed OR NOT MROLDPRODUCTS OR NOT (RollbackDisabled OR DISABLEROLLBACK)','Windows Installer rollback must be enabled to upgrade Mem Reduct Rust.'),
        @("$owned OR NOT ($($markerProperties -join ' OR '))",'The Mem Reduct Rust registry markers already exist.'),
        @("$owned OR NOT MRMENUOCCUPIED",'The Mem Reduct Rust Start menu shortcut already exists.'),
        @("$owned OR NOT ($($occupied -join ' OR '))",'A file already occupies a Mem Reduct Rust installation path.')
    )
    Add-MrTable InstallExecuteSequence '`Action` CHAR(72) NOT NULL, `Condition` CHAR(255), `Sequence` SHORT PRIMARY KEY `Action`' @(
        @('FindRelatedProducts',$null,25), @('AppSearch',$null,50), @('LaunchConditions',$null,100),
        @('CostInitialize',$null,800), @('FileCost',$null,900), @('CostFinalize',$null,1000),
        @('InstallValidate',$null,1400), @('InstallInitialize',$null,1500),
        # Removal runs within the transaction, before InstallScript generation.
        # If the new install fails, Windows Installer restores the previous one.
        @('RemoveExistingProducts','MROLDPRODUCTS AND NOT Installed',1550),
        @('ProcessComponents',$null,1600), @('UnpublishFeatures',$null,1800),
        @('RemoveRegistryValues',$null,2600),
        @('RemoveShortcuts',$null,3200), @('RemoveFiles',$null,3500), @('RemoveFolders',$null,3600),
        @('CreateFolders',$null,3700), @('InstallFiles',$null,4000), @('CreateShortcuts',$null,4500),
        @('WriteRegistryValues',$null,5000),
        @('RegisterUser',$null,6000), @('RegisterProduct',$null,6100),
        @('PublishFeatures',$null,6300), @('PublishProduct',$null,6400), @('InstallFinalize',$null,6600)
    )
    Add-MrInstallerUi
    return [pscustomobject]@{
        tables=$tables; summary=$summary; productCode=$productCode; upgradeCode=$upgradeCode
        packageCode=$packageCode; directory=$directory; payload=$payload; numericVersion=$numeric
        menuDirectory=$menu; shortcutName="$directory.lnk"; markerKey=$markerKey
    }
}

# Standard Windows Installer controls only. /quiet and /passive continue to use
# the execute sequence independently. Never launch either executable from setup.
function Add-MrInstallerUi {
    $sequence = '`Action` CHAR(72) NOT NULL, `Condition` CHAR(255), `Sequence` SHORT PRIMARY KEY `Action`'
    Add-MrTable InstallUISequence $sequence @(
        @('FindRelatedProducts',$null,25), @('AppSearch',$null,50), @('LaunchConditions',$null,100),
        @('CostInitialize',$null,800), @('FileCost',$null,900), @('CostFinalize',$null,1000),
        @('InstallDlg','NOT Installed AND NOT MROLDPRODUCTS',1200),
        @('UpgradeDlg','NOT Installed AND MROLDPRODUCTS',1210),
        @('MaintenanceDlg','Installed AND NOT (REMOVE OR REINSTALL OR RESUME)',1220),
        @('ProgressDlg',$null,1280), @('ExecuteAction',$null,1300),
        @('CompleteDlg',$null,-1), @('CanceledDlg',$null,-2), @('FailedDlg',$null,-3)
    )
    Add-MrTable TextStyle '`TextStyle` CHAR(72) NOT NULL, `FaceName` CHAR(32) NOT NULL LOCALIZABLE, `Size` SHORT NOT NULL, `Color` LONG, `StyleBits` SHORT PRIMARY KEY `TextStyle`' @(
        @('Normal','Segoe UI',9,$null,0), @('Heading','Segoe UI',13,$null,1)
    )
    $dialogs = [Collections.Generic.List[object]]::new()
    $controls = [Collections.Generic.List[object]]::new()
    $events = [Collections.Generic.List[object]]::new()
    function Add-MrDialog($Id,$Heading,$Body,$Buttons,[switch]$Progress,[switch]$ShowPath) {
        # Attributes 7 = visible, modal and minimizable. Progress is modeless.
        $attributes = if ($Progress) { 5 } else { 7 }
        $first = $Buttons[0][0]
        $default = if (!$Progress) { $first }
        $dialogs.Add(@($Id,50,50,340,175,$attributes,'[ProductName] Setup',$first,$default,$Buttons[-1][0]))
        $controls.Add(@($Id,'Heading','Text',16,13,310,25,3,$null,"{\Heading}$Heading",$null,$null))
        $controls.Add(@($Id,'Body','Text',16,44,308,40,3,$null,$Body,$null,$null))
        if ($ShowPath) {
            $controls.Add(@($Id,'Path','Text',16,90,308,40,3,$null,'[MrRustDirectory]',$null,$null))
        }
        if ($Progress) {
            $controls.Add(@($Id,'Action','Text',16,82,308,20,3,$null,'Preparing...',$null,$null))
            $controls.Add(@($Id,'Bar','ProgressBar',16,104,308,12,65539,$null,$null,$null,$null))
        }
        $controls.Add(@($Id,'Line','Line',0,134,340,1,1,$null,$null,$null,$null))
        for ($i = 0; $i -lt $Buttons.Count; $i++) {
            $button = $Buttons[$i]
            $next = $Buttons[($i+1) % $Buttons.Count][0]
            $left = 330 - (74 * ($Buttons.Count-$i))
            $controls.Add(@($Id,$button[0],'PushButton',$left,144,68,20,3,$null,$button[1],$next,$null))
            $events.Add(@($Id,$button[0],'EndDialog',$button[2],'1',3))
        }
    }
    $cancel = @('Cancel','Cancel','Exit')
    $close = ,@('Close','&Close','Return')
    Add-MrDialog InstallDlg 'Install [ProductName]' 'Version [ProductVersion] will be installed for your Windows account. Open the app from the Start menu after setup.' @(
        @('Install','&Install','Return'), $cancel
    ) -ShowPath
    Add-MrDialog UpgradeDlg 'Update [ProductName]' 'Close the app before continuing. Setup will replace the previous version with [ProductVersion] and keep your settings.' @(
        @('Upgrade','&Update','Return'), $cancel
    ) -ShowPath
    Add-MrDialog MaintenanceDlg 'Manage [ProductName]' 'Repair missing or damaged program files, or remove the app from your account. Your settings will be kept.' @(
        @('Repair','&Repair','Return'), @('Remove','&Remove','Return'), $cancel
    ) -ShowPath
    $events.Add(@('MaintenanceDlg','Repair','ReinstallMode','amus','1',1))
    $events.Add(@('MaintenanceDlg','Repair','Reinstall','ALL','1',2))
    $events.Add(@('MaintenanceDlg','Remove','Remove','ALL','1',1))
    Add-MrDialog ProgressDlg 'Applying changes' 'Windows Installer is updating [ProductName].' (,$cancel) -Progress
    Add-MrDialog CompleteDlg 'Setup completed' 'Windows Installer finished applying changes to [ProductName].' $close
    Add-MrDialog CanceledDlg 'Setup canceled' 'Setup was canceled. Run the installer again to make changes.' $close
    Add-MrDialog FailedDlg 'Setup failed' 'Windows Installer could not complete setup. Close the app and check the installation folder before trying again.' $close
    Add-MrTable Dialog '`Dialog` CHAR(72) NOT NULL, `HCentering` SHORT NOT NULL, `VCentering` SHORT NOT NULL, `Width` SHORT NOT NULL, `Height` SHORT NOT NULL, `Attributes` LONG, `Title` CHAR(128) LOCALIZABLE, `Control_First` CHAR(50) NOT NULL, `Control_Default` CHAR(50), `Control_Cancel` CHAR(50) PRIMARY KEY `Dialog`' $dialogs.ToArray()
    Add-MrTable Control '`Dialog_` CHAR(72) NOT NULL, `Control` CHAR(50) NOT NULL, `Type` CHAR(20) NOT NULL, `X` SHORT NOT NULL, `Y` SHORT NOT NULL, `Width` SHORT NOT NULL, `Height` SHORT NOT NULL, `Attributes` LONG, `Property` CHAR(50), `Text` CHAR(0) LOCALIZABLE, `Control_Next` CHAR(50), `Help` CHAR(50) LOCALIZABLE PRIMARY KEY `Dialog_`, `Control`' $controls.ToArray()
    Add-MrTable ControlEvent '`Dialog_` CHAR(72) NOT NULL, `Control_` CHAR(50) NOT NULL, `Event` CHAR(50) NOT NULL, `Argument` CHAR(255) NOT NULL, `Condition` CHAR(255), `Ordering` SHORT PRIMARY KEY `Dialog_`, `Control_`, `Event`, `Argument`, `Condition`' $events.ToArray()
    Add-MrTable EventMapping '`Dialog_` CHAR(72) NOT NULL, `Control_` CHAR(50) NOT NULL, `Event` CHAR(50) NOT NULL, `Attribute` CHAR(50) NOT NULL PRIMARY KEY `Dialog_`, `Control_`, `Event`' @(
        @('ProgressDlg','Bar','SetProgress','Progress'), @('ProgressDlg','Action','ActionText','Text')
    )
    Add-MrTable ActionText '`Action` CHAR(72) NOT NULL, `Description` CHAR(0) LOCALIZABLE, `Template` CHAR(0) LOCALIZABLE PRIMARY KEY `Action`' @(
        @('RemoveExistingProducts','Removing the previous version',$null),
        @('RemoveFiles','Removing program files',$null), @('InstallFiles','Copying program files',$null),
        @('CreateShortcuts','Creating the Start menu shortcut',$null),
        @('RegisterProduct','Registering the app for this account',$null),
        @('InstallFinalize','Finishing setup',$null)
    )
}
