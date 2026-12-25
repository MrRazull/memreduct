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
if (!$IsWindows -or $env:GITHUB_ACTIONS -cne 'true' -or $env:MR_HOST_TYPE -cne 'github-hosted' -or
    $env:MR_STANDARD_USER_TEST -cne 'once' -or $env:GITHUB_REPOSITORY -cne 'MrRazull/memreduct' -or
    $env:GITHUB_EVENT_NAME -cne 'push' -or $env:GITHUB_RUN_ATTEMPT -cne '1' -or
    $env:GITHUB_REF -cne 'refs/heads/codex/rust-windows-preview') {
    throw 'Only supported on GitHub-hosted Windows runners'
}
. (Join-Path $PSScriptRoot 'memreduct-paths.ps1')
$root = Get-MrCanonicalPath $env:RUNNER_TEMP
if ((Get-MrCanonicalPath ([IO.Path]::GetTempPath())).TrimEnd('\') -ine $root.TrimEnd('\')) {
    throw 'Expected the isolated runner temp directory'
}
$package = Get-MrCanonicalPath (Join-Path $root 'memreduct-rs-preview-package')
$gui = Get-MrCanonicalPath (Join-Path $root 'memreduct-rs-build/gui/memreduct-rs-gui.exe')
$cli = Get-MrCanonicalPath (Join-Path $root 'memreduct-rs-build/cli/memreduct-rs.exe')
foreach ($file in $package,$gui,$cli) {
    if (!(Test-MrChildPath $file $root) -or !(Test-Path -LiteralPath $file)) { throw 'Expected a fresh hosted build' }
}
$locales = Join-Path $package 'desktop-locales-basic.json'
$uia = Join-Path $package 'desktop-uia-basic.json'
$result = Join-Path $package 'desktop-basic.json'
foreach ($file in $locales,$uia,$result,"$result.tmp") {
    if (Test-Path -LiteralPath $file) { throw 'Refusing to reuse a previous desktop result' }
}

if ($Worker) {
    $report = [ordered]@{
        schema='memreduct-hosted-standard/1'; stage='token'; passed=$false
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
        & (Join-Path $PSScriptRoot 'test-rust-desktop-locales.ps1') -Exe $gui -ReportPath $locales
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
        $report.stage = 'finished'
        $report.passed = $true
    } catch {
        $report.error = $_.Exception.Message
        throw
    } finally {
        $report | ConvertTo-Json | Set-Content -LiteralPath "$result.tmp" -Encoding utf8NoBOM
        [IO.File]::Move("$result.tmp",$result)
    }
    exit 0
}

$base = 'dee5fdf910b57ae16c98e6b3e307c459a6772f23'
$push = Get-Content -Raw -LiteralPath $env:GITHUB_EVENT_PATH | ConvertFrom-Json
$head = git rev-parse HEAD
$parents = @((git cat-file -p HEAD) -cmatch '^parent [0-9a-f]{40}$')
if ($LASTEXITCODE -or $head -cne $env:GITHUB_SHA -or $push.after -cne $head -or
    $push.before -cne $base -or $push.ref -cne $env:GITHUB_REF -or $push.forced -or
    $parents.Count -ne 1 -or $parents[0] -cne "parent $base" -or
    $env:RUNNER_ARCH -cnotin 'X64','ARM64' -or
    $env:RUNNER_ARCH -ine [Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString() -or
    $env:RUNNER_ARCH -ine [Runtime.InteropServices.RuntimeInformation]::ProcessArchitecture.ToString()) {
    throw 'Unexpected revision or runner'
}
$nonce = [Guid]::NewGuid().ToString('N')
$name = 'mrtest' + $nonce.Substring(0,10)
$homeDir = Join-Path $root "mr-user-$nonce"
$scratch = Join-Path $homeDir 'memreduct-rs-preview-package'
foreach ($dir in 'scripts','bin','rust','local','roaming','memreduct-rs-build/gui','memreduct-rs-build/cli','memreduct-rs-preview-package') {
    $null = New-Item -ItemType Directory -Path (Join-Path $homeDir $dir)
}
foreach ($script in 'test-hosted-basic-user.ps1','test-rust-desktop-locales.ps1','test-rust-cli.ps1',
    'test-rust-uia-isolated.ps1','test-rust-uia.ps1','gui-desktop-probes.ps1','memreduct-paths.ps1') {
    Copy-Item -LiteralPath (Join-Path $PSScriptRoot $script) -Destination (Join-Path $homeDir 'scripts')
}
foreach ($file in 'bin/memreduct.lng','rust/Cargo.toml') {
    Copy-Item -LiteralPath (Join-Path $PSScriptRoot "../$file") -Destination (Join-Path $homeDir $file)
}
foreach ($file in 'gui/memreduct-rs-gui.exe','gui/build-info.json','cli/memreduct-rs.exe') {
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
    $start.LoadUserProfile = $false
    foreach ($arg in '-NoLogo','-NoProfile','-NonInteractive','-File',(Join-Path $homeDir 'scripts/test-hosted-basic-user.ps1'),'-Worker') {
        $start.ArgumentList.Add($arg)
    }
    $start.Environment.Clear()
    foreach ($key in 'SystemRoot','windir','ComSpec','SystemDrive','ProgramData','ProgramFiles','OS','PROCESSOR_ARCHITECTURE',
        'GITHUB_ACTIONS','MR_HOST_TYPE','MR_STANDARD_USER_TEST','GITHUB_REPOSITORY','GITHUB_REF','GITHUB_EVENT_NAME','GITHUB_RUN_ATTEMPT',
        'RUNNER_TRACKING_ID') {
        $start.Environment[$key] = [Environment]::GetEnvironmentVariable($key)
    }
    $start.Environment['PATH'] = "$PSHOME;$([Environment]::SystemDirectory);$env:SystemRoot"
    $start.Environment['MR_TEST_SID'] = $user.SID.Value
    foreach ($key in 'TEMP','TMP','RUNNER_TEMP','USERPROFILE') { $start.Environment[$key] = $homeDir }
    $start.Environment['LOCALAPPDATA'] = Join-Path $homeDir 'local'
    $start.Environment['APPDATA'] = Join-Path $homeDir 'roaming'
    $child = [Diagnostics.Process]::Start($start)
    if (!$child.WaitForExit(210000)) {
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
if (!(Test-Path -LiteralPath $receipt)) { throw "No standard user report (exit $exitCode)" }
$check = Get-Content -Raw -LiteralPath $receipt | ConvertFrom-Json
Write-Host ($check | Select-Object os,elevated,administrator,system,expectedIdentity,stage,suites,passed |
    ConvertTo-Json -Depth 4 -Compress)
if ($exitCode -or !$check.passed -or !$check.expectedIdentity -or $check.stage -cne 'finished' -or $check.elevated -ne $false -or
    $check.system -ne $false -or $check.administrator -ne $false -or $check.suites.Count -ne 2 -or
    $check.guiSha256 -ine (Get-FileHash -LiteralPath $gui).Hash -or
    $check.cliSha256 -ine (Get-FileHash -LiteralPath $cli).Hash) {
    if ($check.PSObject.Properties['error']) { Write-Host $check.error }
    throw "Standard user failed at $($check.stage), elevated=$($check.elevated), admin=$($check.administrator)"
}
foreach ($file in $locales,$uia,$result) {
    Copy-Item -LiteralPath (Join-Path $scratch (Split-Path -Leaf $file)) -Destination $file
}
$language = Get-Content -Raw -LiteralPath $locales | ConvertFrom-Json
$fields = Get-Content -Raw -LiteralPath $uia | ConvertFrom-Json
if ($language.elevated -ne $false -or !$language.passed -or $language.cases.Count -ne 33 -or
    @($language.cases | Where-Object { !$_.passed }).Count -or $language.executableSha256 -ine $check.guiSha256 -or
    !$fields.passed -or !$fields.isolatedDesktop -or $fields.fields.Count -ne 20 -or
    $fields.exeSha256 -ine $check.guiSha256) { throw 'Incomplete standard user reports' }
Write-Host "PASS $($check.os) standard user, 33 locale cases, 20 UIA observations, both CLI refusal suites"
