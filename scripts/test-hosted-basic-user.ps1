#Requires -Version 7.0
<#
    Test an actual standard user on a disposable hosted desktop. A restricted
    admin token can retain TokenElevation even after losing its admin role.
    Do not use that as evidence for a non-elevated user.
#>
[CmdletBinding()]
param([switch]$Worker)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
# Only a single push from this parent can test the current native build.
# Neither the controller nor its worker rebuilds the application.
$base = '8294df64c633bd5e9b260eb19ca2eb461eb5a797'
if (!$IsWindows -or $env:GITHUB_ACTIONS -cne 'true' -or $env:MR_HOST_TYPE -cne 'github-hosted' -or
    $env:MR_STANDARD_USER_TEST -cne 'once' -or $env:GITHUB_REPOSITORY -cne 'MrRazull/memreduct' -or
    $env:GITHUB_EVENT_NAME -cne 'push' -or $env:GITHUB_RUN_ATTEMPT -cne '1' -or
    $env:GITHUB_SHA -cnotmatch '^[a-f0-9]{40}$' -or $env:GITHUB_SHA -ceq $base -or
    $env:GITHUB_RUN_ID -cnotmatch '^[1-9][0-9]+$' -or
    $env:MR_PUSH_BASE -cne $base -or $env:RUNNER_OS -cne 'Windows' -or
    $env:RUNNER_ARCH -cnotin 'X64','ARM64' -or $env:RUNNER_ARCH -ine $env:MR_ARCH -or
    $env:RUNNER_ARCH -ine [Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString() -or
    $env:RUNNER_ARCH -ine [Runtime.InteropServices.RuntimeInformation]::ProcessArchitecture.ToString() -or
    $env:GITHUB_REF -cne 'refs/heads/codex/rust-windows-preview') {
    throw 'Only supported on GitHub-hosted Windows runners'
}
# Pins come from independent native, approval and reference step outputs.
# Pass only verified hashes and staged names to the one-use worker.
$required = if ($Worker) { $env:MR_APP_SHA,$env:MR_MSI_SHA } else { $env:MR_PACKAGE_SHA,$env:MR_PE_SHA }
foreach ($digest in @($env:MR_SOURCE_SHA,$env:MR_CLI_SHA,$env:MR_GUI_SHA,$env:MR_REFERENCE_SHA) + $required) {
    if ($digest -notmatch '\A[a-f0-9]{64}\z') { throw 'Missing or invalid hosted build pin' }
}
. (Join-Path $PSScriptRoot 'memreduct-paths.ps1')
$root = Get-MrCanonicalPath $env:RUNNER_TEMP
if ((Get-MrCanonicalPath ([IO.Path]::GetTempPath())).TrimEnd('\') -ine $root.TrimEnd('\')) {
    throw 'Expected the isolated runner temp directory'
}
if ($Worker) {
    if ((Split-Path -Leaf $root) -cnotmatch '^mr-user-[a-f0-9]{32}$' -or
        (Get-MrCanonicalPath $PSScriptRoot) -ine (Join-Path $root 'scripts')) {
        throw 'Unexpected standard-user fixture'
    }
} elseif ((Split-Path -Leaf $root) -cne '_temp' -or $env:MR_TEST_SID -or
    (Get-MrCanonicalPath $PSScriptRoot) -ine (Join-Path (Get-MrCanonicalPath $env:GITHUB_WORKSPACE) 'scripts')) {
    throw 'Unexpected hosted owner workspace'
}
$package = Get-MrCanonicalPath (Join-Path $root 'memreduct-rs-preview-package')
$gui = Get-MrCanonicalPath (Join-Path $root 'memreduct-rs-build/gui/memreduct-rs-gui.exe')
$cli = Get-MrCanonicalPath (Join-Path $root 'memreduct-rs-build/cli/memreduct-rs.exe')
foreach ($file in $package,$gui,$cli) {
    if (!(Test-MrChildPath $file $root) -or !(Test-Path -LiteralPath $file)) { throw 'Expected a fresh hosted build' }
}
function Assert-MrUserImages {
    if ((Get-FileHash -LiteralPath $cli).Hash -ine $env:MR_CLI_SHA -or
        (Get-FileHash -LiteralPath $gui).Hash -ine $env:MR_GUI_SHA -or
        (Get-FileHash -LiteralPath "$root/native-reference/reference.json").Hash -ine $env:MR_REFERENCE_SHA) {
        throw 'User test inputs differ from the approved native builds'
    }
}
Assert-MrUserImages
$locales = Join-Path $package 'desktop-locales-basic.json'
$uia = Join-Path $package 'desktop-uia-basic.json'
$result = Join-Path $package 'desktop-basic.json'
foreach ($file in $locales,$uia,$result,"$result.tmp") {
    if (Test-Path -LiteralPath $file) { throw 'Refusing to reuse a previous desktop result' }
}

if ($Worker) {
    $report = [ordered]@{
        schema='memreduct-hosted-standard/1'; stage='token'; passed=$false
        packageCommit=$env:GITHUB_SHA; packageRun=$env:GITHUB_RUN_ID; testCommit=$env:GITHUB_SHA; testRun=$env:GITHUB_RUN_ID
        os=[string][Runtime.InteropServices.RuntimeInformation]::OSArchitecture
        elevated=$null; administrator=$null; system=$null; expectedIdentity=$false
        suites=@()
        guiSha256=(Get-FileHash -LiteralPath $gui).Hash
        cliSha256=(Get-FileHash -LiteralPath $cli).Hash
    }
    try {
        . (Join-Path $PSScriptRoot 'gui-desktop-probes.ps1')
        $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
        $current = [Diagnostics.Process]::GetCurrentProcess()
        try {
            $report.elevated = [MemReductDesktopTest]::IsElevated($current.SafeHandle)
            $report.expectedIdentity = ($identity.User.Value -ceq $env:MR_TEST_SID)
            $report.system = $identity.IsSystem
            $report.administrator = ([Security.Principal.WindowsPrincipal]::new($identity)).IsInRole(
                [Security.Principal.WindowsBuiltInRole]::Administrator)
        } finally { $identity.Dispose(); $current.Dispose() }
        if (!$report.expectedIdentity -or $report.elevated -or $report.administrator -or $report.system) {
            throw 'Windows did not provide the requested standard user token'
        }
        $report.stage = 'locales'
        $workerApp = Join-Path $package $env:MR_APP_ZIP
        if ((Get-MrCanonicalPath $workerApp) -ine $workerApp -or
            (Split-Path -Parent $workerApp) -ine $package -or $workerApp -cnotmatch '\.zip$' -or
            (Get-FileHash -LiteralPath $workerApp).Hash -ine $env:MR_APP_SHA -or
            (Get-FileHash -LiteralPath ($workerApp -creplace '\.zip$','-source.zip')).Hash -ine $env:MR_SOURCE_SHA) {
            throw 'Unexpected standard-user application or sources'
        }
        $localeArgs = @{ Exe=$gui; ReportPath=$locales; PackagePath=$workerApp; Commit=$env:GITHUB_SHA }
        & (Join-Path $PSScriptRoot 'test-rust-desktop-locales.ps1') @localeArgs
        $report.stage = 'uia'
        & (Join-Path $PSScriptRoot 'test-rust-uia-isolated.ps1') -Exe $gui -ReportPath $uia
        if ($LASTEXITCODE) { throw 'Isolated UIA probe failed' }
        foreach ($binary in $cli,$gui) {
            # -Clean tests refusal only, after independently verifying both
            # the caller's role and the EXE's non-elevated --status response.
            $report.stage = 'refusal-' + (Split-Path -Leaf $binary)
            $lines = @(& (Join-Path $PSScriptRoot 'test-rust-cli.ps1') -Exe $binary -Clean 6>&1)
            $code = $LASTEXITCODE
            $refusals = @($lines | Where-Object { "$_" -match '^\[PASS\] clean non-admin' }).Count
            $report.suites += @{ binary=(Split-Path -Leaf $binary); exitCode=$code; refusals=$refusals }
            if ($code -or $refusals -ne 3) { throw 'CLI refusal test failed' }
        }
        $report.stage = 'C reference'
        Assert-MrUserImages
        $native = Join-Path $root 'native-reference'
        $ref = Get-Content -Raw -LiteralPath "$native/reference.json" | ConvertFrom-Json
        $cExe = Join-Path $native 'memreduct.exe'
        $timer = Join-Path $native 'cli_pairs.exe'
        if ($ref.arch -ine $report.os -or $ref.cBuilds.Count -ne 2 -or $ref.cBuilds[0] -cne $ref.cBuilds[1] -or
            $ref.cBuilds[0] -ine (Get-FileHash $cExe).Hash -or $ref.timer -ine (Get-FileHash $timer).Hash) {
            throw 'Mismatched C reference or native timer'
        }
        # Without app.h the contract silently omits the version/help comparison.
        if ($ref.sources.'src/app.h' -ine (Get-FileHash -LiteralPath "$root/src/app.h").Hash) {
            throw 'C version header mismatch'
        }
        $contract = (& "$root/tests/cli-contract.ps1" -Exe $cExe) -join "`n" | ConvertFrom-Json
        if ($LASTEXITCODE -or $contract.failedChecks -or $contract.failedCases -or $contract.cases -ne 17 -or
            $contract.checks -ne 263 -or $contract.exeSha256 -ine $ref.cBuilds[0]) {
            throw "C CLI contract failed, cases=$($contract.cases) checks=$($contract.checks) failed=$($contract.failedChecks)"
        }
        $report.cCases=$contract.cases
        $report.cChecks=$contract.checks
        $report.cSha256=$ref.cBuilds[0]
        $report.stage = 'CLI pairs'
        & "$PSScriptRoot/test-native-cli-pairs.ps1" -CExe $cExe -RustExe $cli -Harness $timer -OutputDirectory "$package/pairs"
        $report.stage = 'MSI'
        $msiArgs = @{
            Architecture=$report.os.ToLowerInvariant()
            PackagePath=$workerApp
            PackageSha256=$env:MR_APP_SHA
            SourceSha256=$env:MR_SOURCE_SHA
            MsiPath=(Join-Path $package $env:MR_MSI_FILE)
            MsiSha256=$env:MR_MSI_SHA
        }
        & "$PSScriptRoot/test-rust-msi-hosted.ps1" @msiArgs
        Assert-MrUserImages
        $report.stage = 'finished'
        $report.passed = $true
    } catch {
        $report.error = "$($_.InvocationInfo.ScriptName | Split-Path -Leaf):$($_.InvocationInfo.ScriptLineNumber) $($_.Exception.Message)"
        throw
    } finally {
        $report | ConvertTo-Json | Set-Content -LiteralPath "$result.tmp" -Encoding utf8NoBOM
        [IO.File]::Move("$result.tmp",$result)
    }
    exit 0
}

$push = Get-Content -Raw -LiteralPath $env:GITHUB_EVENT_PATH | ConvertFrom-Json
$head = git rev-parse HEAD
$parents = @((git cat-file -p HEAD) -cmatch '^parent [0-9a-f]{40}$')
if ($LASTEXITCODE -or $head -cne $env:GITHUB_SHA -or $push.after -cne $head -or $env:MR_PUSH_BASE -cne $base -or
    $push.before -cne $base -or $push.ref -cne $env:GITHUB_REF -or $push.forced -or $push.created -or $push.deleted -or
    $parents.Count -ne 1 -or $parents[0] -cne "parent $base" -or
    $env:RUNNER_ARCH -cnotin 'X64','ARM64' -or
    $env:RUNNER_ARCH -ine [Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString() -or
    $env:RUNNER_ARCH -ine [Runtime.InteropServices.RuntimeInformation]::ProcessArchitecture.ToString()) {
    throw 'Unexpected revision or runner'
}
. "$PSScriptRoot/rust-preview-artifacts.ps1"
$checkout = Split-Path -Parent $PSScriptRoot
$sourceSet = @(Get-MrRustSources $checkout)
$zip = @(Get-ChildItem -LiteralPath $package -File -Filter '*.zip' | Where-Object Name -NotLike '*-source.zip')
if ($zip.Count -ne 1) {throw 'Expected one native preview archive'}
$app = $zip[0]
$source = Get-Item -LiteralPath ($app.FullName -creplace '\.zip$','-source.zip')
$arch = $env:RUNNER_ARCH.ToLowerInvariant()
$checkPins = @{
    Architecture=$arch; Commit=$head; BuildDirectory=Join-Path $root 'memreduct-rs-build'
    PackageDirectory=$package; PackageSha256=$env:MR_PACKAGE_SHA; SourceSha256=$env:MR_SOURCE_SHA
    PeSha256=$env:MR_PE_SHA
}
$verified = & "$PSScriptRoot/test-rust-ci-pins.ps1" @checkPins
if ($verified.cliSha256 -ine $env:MR_CLI_SHA -or $verified.guiSha256 -ine $env:MR_GUI_SHA) {
    throw 'Staged images do not match the original package'
}
$pins = @{
    Architecture=$arch; PackagePath=$app.FullName; PackageSha256=$env:MR_PACKAGE_SHA
    SourceSha256=$env:MR_SOURCE_SHA
}
$built = & "$PSScriptRoot/package-rust-msi.ps1" @pins -OutputDirectory "$root/native-msi" -PassThru
if ($built.msiSha256 -notmatch '\A[a-f0-9]{64}\z' -or $built.gitDirty -or $built.gitHead -cne $head -or
    $built.sourceInventorySha256 -cne (Get-MrSourceHash $sourceSet) -or $built.packageSha256 -ine $verified.PackageSha256 -or
    $built.sourceSha256 -ine $verified.SourceSha256) { throw 'MSI source or package differs from the native checkout' }
$msi = Get-Item -LiteralPath $built.msiPath
# Smoke needs the same Windows identity as the taskbar. The standard desktop,
# UIA, CLI and per-user MSI probes use the separate account below.
& "$PSScriptRoot/test-rust-worker-latency.ps1" -Exe $gui -ReportPath "$package/worker-latency.json" -HostedOwner
$latency = Get-Content -Raw -LiteralPath "$package/worker-latency.json" | ConvertFrom-Json
if (!$latency.passed -or !$latency.hostedOwner -or !$latency.elevated -or $latency.count -ne 45 -or
    $latency.p95Ms -ge 100 -or $latency.exeSha256 -ine (Get-FileHash $gui).Hash -or $latency.architecture -ine $arch -or
    $latency.scriptSha256 -ine (Get-FileHash "$PSScriptRoot/test-rust-worker-latency.ps1").Hash) {
    throw 'Missing or inconsistent busy worker results'
}
$nonce = [Guid]::NewGuid().ToString('N')
$name = 'mrtest' + $nonce.Substring(0,10)
$homeDir = Join-Path $root "mr-user-$nonce"
$scratch = Join-Path $homeDir 'memreduct-rs-preview-package'
foreach ($dir in 'scripts','bin','rust','tests','native-reference','packaging/rust-msi','memreduct-rs-build/gui','memreduct-rs-build/cli','memreduct-rs-preview-package') {
    $null = New-Item -ItemType Directory -Path (Join-Path $homeDir $dir)
}
foreach ($script in 'test-hosted-basic-user.ps1','test-rust-desktop-locales.ps1','test-rust-cli.ps1',
    'test-rust-uia-isolated.ps1','test-rust-uia.ps1','gui-desktop-probes.ps1','memreduct-paths.ps1',
    'test-native-cli-pairs.ps1','package-rust-msi.ps1','test-rust-msi-hosted.ps1') {
    Copy-Item -LiteralPath (Join-Path $PSScriptRoot $script) -Destination (Join-Path $homeDir 'scripts')
}
$files = @($sourceSet.path) + @('src/app.h','tests/cli-contract.ps1','packaging/rust-msi/Database.cs','packaging/rust-msi/Layout.ps1')
foreach ($file in $files) {
    $target = Join-Path $homeDir $file
    $null = [IO.Directory]::CreateDirectory((Split-Path -Parent $target))
    Copy-Item -LiteralPath (Join-Path $checkout $file) -Destination $target
}
foreach ($file in 'first/memreduct.exe','reference.json','cli_pairs.exe') {
    Copy-Item -LiteralPath "$root/native-reference/$file" -Destination "$homeDir/native-reference"
}
foreach ($f in $app,$source,$msi) {
    Copy-Item -LiteralPath $f.FullName -Destination $scratch
}
foreach ($file in 'gui/memreduct-rs-gui.exe','cli/memreduct-rs.exe') {
    $rel = "memreduct-rs-build/$file"
    Copy-Item -LiteralPath (Join-Path $root $rel) -Destination (Join-Path $homeDir $rel)
}

# Keep the one-use credential in memory only. Give the user write access
# to its private TEMP fixture, never the build, checkout or artifact folder.
$password = [Security.SecureString]::new()
$user = $null
$child = $null
try {
    foreach ($alphabet in 'ABCDEFGHIJKLMNOPQRSTUVWXYZ','abcdefghijklmnopqrstuvwxyz','0123456789','!@#$%&*-+=') {
        for ($i=0; $i -lt 9; $i++) {
            $password.AppendChar($alphabet[[Security.Cryptography.RandomNumberGenerator]::GetInt32($alphabet.Length)])
        }
    }
    $password.MakeReadOnly()
    $user = New-LocalUser -Name $name -Password $password -Description 'Disposable Mem Reduct desktop check'
    $users = [Security.Principal.SecurityIdentifier]::new('S-1-5-32-545')
    if ($user.SID.Value -notin (Get-LocalGroupMember -SID $users).SID.Value) {
        Add-LocalGroupMember -SID $users -Member $user
    }
    $acl = Get-Acl -LiteralPath $homeDir
    $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new(
        $user.SID,'Modify','ContainerInherit,ObjectInherit','None','Allow'))
    Set-Acl -LiteralPath $homeDir -AclObject $acl
    $start = [Diagnostics.ProcessStartInfo]::new((Join-Path $PSHOME 'pwsh.exe'))
    $start.UseShellExecute = $false
    $start.WindowStyle = [Diagnostics.ProcessWindowStyle]::Hidden
    $start.WorkingDirectory = $homeDir
    $start.UserName = $name
    $start.Domain = '.'
    $start.Password = $password
    $start.LoadUserProfile = $true
    foreach ($arg in '-NoLogo','-NoProfile','-NonInteractive','-File',(Join-Path $homeDir 'scripts/test-hosted-basic-user.ps1'),'-Worker') {
        $start.ArgumentList.Add($arg)
    }
    $start.Environment.Clear()
    foreach ($key in 'SystemRoot','windir','ComSpec','SystemDrive','ProgramData','ProgramFiles','OS','PROCESSOR_ARCHITECTURE',
        'GITHUB_ACTIONS','MR_HOST_TYPE','MR_STANDARD_USER_TEST','GITHUB_REPOSITORY','GITHUB_REF','GITHUB_EVENT_NAME','GITHUB_RUN_ATTEMPT',
        'GITHUB_SHA','GITHUB_RUN_ID','MR_PUSH_BASE','MR_ARCH','MR_CLI_SHA','MR_GUI_SHA','MR_REFERENCE_SHA',
        'RUNNER_TRACKING_ID','RUNNER_ARCH','RUNNER_OS') {
        $start.Environment[$key] = [Environment]::GetEnvironmentVariable($key)
    }
    $start.Environment['PATH'] = "$PSHOME;$([Environment]::SystemDirectory);$env:SystemRoot"
    $start.Environment['MR_TEST_SID'] = $user.SID.Value
    foreach ($key in 'TEMP','TMP','RUNNER_TEMP') { $start.Environment[$key] = $homeDir }
    $start.Environment['MR_APP_ZIP'] = $app.Name
    $start.Environment['MR_MSI_FILE'] = $msi.Name
    $start.Environment['MR_APP_SHA'] = $pins.PackageSha256
    $start.Environment['MR_SOURCE_SHA'] = $pins.SourceSha256
    $start.Environment['MR_MSI_SHA'] = $built.msiSha256
    $child = [Diagnostics.Process]::Start($start)
    if (!$child.WaitForExit(570000)) {
        $child.Kill($true)
        if (!$child.WaitForExit(10000)) { throw 'Timed-out test worker did not exit' }
        throw 'Standard user tests timed out'
    }
    $exitCode = $child.ExitCode
} finally {
    try {
        if ($null -ne $user) {
            Remove-LocalUser -SID $user.SID
            if (Get-LocalUser | Where-Object SID -eq $user.SID) { throw 'Temporary user still exists' }
            Write-Host 'Temporary local user removed and absence verified'
        }
    } finally {
        if ($child) { $child.Dispose() }
        $password.Dispose()
    }
}
$receipt = Join-Path $scratch 'desktop-basic.json'
Assert-MrUserImages
if (!(Test-Path -LiteralPath $receipt)) { throw "No standard user report (exit $exitCode)" }
$check = Get-Content -Raw -LiteralPath $receipt | ConvertFrom-Json
Write-Host ($check | Select-Object os,elevated,administrator,system,expectedIdentity,stage,suites,passed |
    ConvertTo-Json -Depth 4 -Compress)
if ($exitCode -or !$check.passed -or !$check.expectedIdentity -or $check.stage -cne 'finished' -or $check.elevated -ne $false -or
    $check.packageCommit -cne $head -or $check.packageRun -cne $env:GITHUB_RUN_ID -or
    $check.testCommit -cne $head -or $check.testRun -cne $env:GITHUB_RUN_ID -or
    $check.system -ne $false -or $check.administrator -ne $false -or $check.suites.Count -ne 2 -or
    $check.guiSha256 -ine (Get-FileHash -LiteralPath $gui).Hash -or
    $check.cliSha256 -ine (Get-FileHash -LiteralPath $cli).Hash) {
    if ($check.PSObject.Properties['error']) { Write-Host $check.error }
    throw "Standard user failed at $($check.stage), elevated=$($check.elevated), admin=$($check.administrator)"
}
foreach ($file in $locales,$uia,$result) {
    Copy-Item -LiteralPath (Join-Path $scratch (Split-Path -Leaf $file)) -Destination $file
}
$install = Get-Content -Raw -LiteralPath "$scratch/msi-basic.json" | ConvertFrom-Json
Copy-Item -LiteralPath "$scratch/msi-basic.json","$root/native-reference/reference.json",$msi.FullName -Destination $package
if ($install.policyRejected) {
    # Server 2022 may prohibit an unmanaged standard-user install. Preserve
    # the rejection separately. A client job must complete as a standard user.
    if ($arch -cne 'x64' -or [Environment]::OSVersion.Version.Build -ne 20348 -or !$install.server2022 -or
        $install.hostedOwner -or $install.elevated -or !$install.markerKeyInitiallyAbsent -or !$install.markerKeyAbsent -or
        $install.stage -cne 'policyRejected' -or !$install.standardUser -or $install.exit_i -ne 1625 -or
        $install.passed -or $install.installed -or $install.removed -or $install.statuses.Count -or $null -ne $install.guiLaunch -or
        !$install.registrationAbsent -or !$install.directoryAbsent -or !$install.shortcutRemoved -or
        $install.msiSha256 -ine $built.msiSha256 -or $install.gitHead -cne $head -or
        $install.packageSha256 -ine $pins.PackageSha256 -or $install.sourceSha256 -ine $pins.SourceSha256) {
        throw 'Unexpected MSI policy rejection'
    }
    Write-Host 'Server 2022 refused unmanaged installation (1625). Testing the original disposable owner separately.'
    $ownerMsi = Join-Path $package $msi.Name
    & "$PSScriptRoot/test-rust-msi-hosted.ps1" @pins -MsiPath $ownerMsi -MsiSha256 $built.msiSha256 -HostedOwner
    $install = Get-Content -Raw -LiteralPath "$package/msi-owner.json" | ConvertFrom-Json
    if ($install.standardUser -or $install.policyRejected -or !$install.hostedOwner -or !$install.elevated -or
        !$install.server2022) { throw 'Invalid owner receipt' }
} elseif (!$install.standardUser -or $install.elevated -or $install.hostedOwner) { throw 'Expected a standard-user installation' }
if (!$install.passed -or !$install.installed -or !$install.removed -or $install.stage -cne 'finished' -or
    !$install.registrationAbsent -or !$install.directoryAbsent -or $install.exit_i -ne 0 -or $install.exit_x -ne 0 -or
    !$install.profilePreserved -or !$install.occupiedRejected -or !$install.fixtureRemoved -or
    !$install.shortcutVerified -or !$install.shortcutRemoved -or !$install.foreignShortcutPreserved -or
    !$install.markerKeyInitiallyAbsent -or !$install.markersVerified -or !$install.markerKeyAbsent -or
    !$install.occupiedReasonVerified -or !$install.menuReasonVerified -or
    @($install.statuses | Where-Object { $_.exitCode -ne 0 -or $_.elevated -ne $install.elevated }).Count -or
    $install.exit_menu_i -ne 1603 -or
    $install.exit_profile_i -ne 0 -or $install.exit_profile_x -ne 0 -or $install.exit_occupied_i -ne 1603 -or
    !$install.upgraded -or !$install.previousProductRemoved -or !$install.downgradeRejected -or
    !$install.downgradeReasonVerified -or !$install.userFilesPreserved -or !$install.reinstallPreserved -or
    $install.exit_previous_i -ne 0 -or $install.exit_upgrade_i -ne 0 -or $install.exit_downgrade_i -ne 1603 -or
    $install.exit_upgrade_x -ne 0 -or $install.exit_reinstall_i -ne 0 -or $install.exit_reinstall_x -ne 0 -or
    $install.profileSha256 -notmatch '^[a-f0-9]{64}$' -or $install.gitHead -cne $head -or
    $install.architecture -ine $arch -or $install.statuses.Count -ne 2 -or $install.msiSha256 -ine $built.msiSha256 -or
    $install.packageSha256 -ine $pins.PackageSha256 -or $install.sourceSha256 -ine $pins.SourceSha256) {
    throw 'Missing MSI installation, status or removal evidence'
}
$opened = $install.guiLaunch
if (!$opened.passed -or $opened.pid -le 0 -or !$opened.imageVerified -or !$opened.tokenVerified -or
    $opened.elevated -ne $install.elevated -or $opened.imageSha256 -ine $check.guiSha256 -or
    !$opened.noArguments -or !$opened.mainVisible -or !$opened.wmNull -or !$opened.f2Settings -or
    $opened.settingsTabs -ne 5 -or !$opened.settingsClosed -or $opened.exitCode -ne 0 -or
    $opened.forcedStop -or !$opened.filesUnchanged -or !$opened.noProfileOrLog) {
    throw 'Incomplete installed GUI launch, settings, exit or preservation check'
}
Write-Host "PASS installed GUI, main window, F2, five settings tabs and normal exit (elevated=$($opened.elevated))"
Write-Host "PASS MSI upgrade from synthetic $($install.previousVersion) to $($built.version), downgrade blocked, user files survived removal and reinstall"
$msiSource = & "$PSScriptRoot/export-rust-msi-source.ps1" @pins -MsiPath $msi.FullName -MsiSha256 $built.msiSha256 -OutputDirectory $package -PassThru
if (!$msiSource.reproduced -or $msiSource.rebuiltSha256 -ine $built.msiSha256 -or
    $msiSource.gitHead -cne $head -or $msiSource.architecture -ine $arch -or
    $msiSource.packageSha256 -ine $pins.PackageSha256 -or $msiSource.sourceSha256 -ine $pins.SourceSha256 -or
    $msiSource.msiSha256 -ine $built.msiSha256 -or $msiSource.sourcePath -notlike '*-msi-source.zip' -or
    $msiSource.sha256 -ine (Get-FileHash -LiteralPath $msiSource.sourcePath).Hash) {
    throw 'Invalid MSI build source or non-reproducible MSI'
}
$msiSource | Select-Object gitHead,architecture,packageSha256,sourceSha256,msiSha256,rebuiltSha256,reproduced,fileCount,sha256 |
    ConvertTo-Json | Set-Content -LiteralPath "$package/msi-source.json" -Encoding utf8NoBOM
$pairs = Join-Path $package 'pairs'
$null = New-Item -ItemType Directory -Path $pairs
foreach ($file in 'manifest','stand-noise-v1','thresholds-v1','c-rust') {
    Copy-Item -LiteralPath "$scratch/pairs/$file.json" -Destination $pairs
}
$trial = Get-Content -Raw -LiteralPath "$pairs/c-rust.json" | ConvertFrom-Json
$pairInfo = Get-Content -Raw -LiteralPath "$pairs/manifest.json" | ConvertFrom-Json
if ($trial.count -ne 80 -or $pairInfo.rust -ine $check.cliSha256 -or $pairInfo.c -ine $check.cSha256 -or
    $check.cCases -ne 17 -or $check.cChecks -ne 263 -or $trial.thresholdsSha256 -ine (Get-FileHash "$pairs/thresholds-v1.json").Hash) {
    throw 'Incomplete native measurements'
}
Write-Host "C p95 $($trial.aP95Ms) ms, Rust p95 $($trial.bP95Ms) ms. MSI installed and removed."
$language = Get-Content -Raw -LiteralPath $locales | ConvertFrom-Json
$fields = Get-Content -Raw -LiteralPath $uia | ConvertFrom-Json
if ($language.elevated -ne $false -or !$language.passed -or $language.cases.Count -ne 33 -or
    @($language.cases | Where-Object { !$_.passed }).Count -or $language.executableSha256 -ine $check.guiSha256 -or
    !$fields.passed -or !$fields.isolatedDesktop -or $fields.fields.Count -ne 20 -or
    $fields.exeSha256 -ine $check.guiSha256) { throw 'Incomplete standard user reports' }
Write-Host "PASS $($check.os) standard user, 33 locale cases, 20 UIA observations, both CLI refusal suites"
Assert-MrUserImages
$null = & "$PSScriptRoot/test-rust-ci-pins.ps1" @checkPins -Hosted
"MsiSha256=$($built.msiSha256)" >> $env:GITHUB_OUTPUT
"RecipeSha256=$($msiSource.sha256)" >> $env:GITHUB_OUTPUT
