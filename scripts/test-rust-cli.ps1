#Requires -Version 7.0
<#
.SYNOPSIS
    Safe CLI smoke test for the Mem Reduct Rust pilot executable.

.DESCRIPTION
    Runs only read-only CLI commands against -Exe:
      --help, --version, --status, --status --json, cleanup plans, invalid arguments,
      and (only with -Clean) the non-elevated --clean/--clean:full refusal.

    Checks performed:
      * exit codes (0 for help/version/status, 2 for invalid command lines,
        3 for clean without administrator rights);
      * stdout/stderr separation and strict UTF-8 validity of the captured
        byte streams (the output is redirected, not a console);
      * JSON parsing (ConvertFrom-Json), field names, integer types and
        values for --status --json;
      * a closed stdout (broken pipe) for --help: expected exit code 1 and no panic.

    -Clean is guarded: if the current process is elevated the script throws
    immediately, before starting the executable. Without -Clean the script
    passes --clean/--clean:full only with --dry-run under a non-elevated token. It never requests
    UAC, never starts the GUI and never performs a real memory cleanup.

    -PlanOnly runs just the nine portable preview plan cases on the standalone
    CLI and emits a path-free JSON receipt. It cannot be combined with -Clean.

    Assertions are accumulated: every check is printed as [PASS] or [FAIL],
    all are still attempted where possible, and the script exits 1 if any
    check failed. A missing executable or an elevated -Clean run throws
    instead of being reported as an ordinary check.
#>
[CmdletBinding(DefaultParameterSetName='Smoke')]
param(
    [Parameter(Mandatory)][string]$Exe,
    [Parameter(ParameterSetName='Smoke')][switch]$Clean,
    [Parameter(ParameterSetName='Plan')][switch]$PlanOnly,
    [int]$TimeoutMs = 30000
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if (Test-Path variable:PSNativeCommandUseErrorActionPreference) {
    $PSNativeCommandUseErrorActionPreference = $false
}

function Test-MrElevated {
    $identity = [System.Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = [System.Security.Principal.WindowsPrincipal]::new($identity)
    return $principal.IsInRole([System.Security.Principal.WindowsBuiltInRole]::Administrator)
}

# The guard MUST fire before any invocation of the executable.
$elevatedAtStart = Test-MrElevated
if ($Clean -and $elevatedAtStart) {
    throw 'Refusing -Clean: CLI clean smoke tests require a non-elevated process. Close the elevated shell and rerun. No process was started.'
}

if (-not (Test-Path -LiteralPath $Exe -PathType Leaf)) {
    throw "Executable not found: $Exe"
}
$exeFull = (Resolve-Path -LiteralPath $Exe).Path
$exeDirectory = Split-Path -Parent $exeFull

$repoRoot = Split-Path -Parent $PSScriptRoot
$packageVersion = $null
$cargoToml = Join-Path $repoRoot 'rust\Cargo.toml'
if (Test-Path -LiteralPath $cargoToml -PathType Leaf) {
    $tomlText = Get-Content -LiteralPath $cargoToml -Raw
    if ($tomlText -match '(?ms)^\[package\].*?^\s*version\s*=\s*"([^"]+)"') {
        $packageVersion = $Matches[1]
    }
}

if (!$PlanOnly) {
    Write-Host ("CLI smoke: exe={0}; elevated={1}; -Clean={2}" -f $exeFull, $elevatedAtStart, [bool]$Clean)
}

$script:Checks = [System.Collections.Generic.List[object]]::new()
$utf8Strict = [System.Text.UTF8Encoding]::new($false, $true)

function Get-MrPreview {
    param([AllowNull()][string]$Text, [int]$MaxLength = 240)
    if ($null -eq $Text) { return '<null>' }
    $flat = ($Text -replace "`r", '' -replace "`n", '\n').Trim()
    if ($flat.Length -gt $MaxLength) { return $flat.Substring(0, $MaxLength) + '...' }
    return $flat
}

function Add-MrCheck {
    param([string]$Name, [bool]$Passed, [string]$Detail = '')
    $script:Checks.Add([pscustomobject]@{ Name = $Name; Passed = $Passed; Detail = $Detail })
    if ($Passed) {
        Write-Host ("[PASS] {0}" -f $Name)
    }
    else {
        Write-Host ("[FAIL] {0} - {1}" -f $Name, $Detail) -ForegroundColor Red
    }
}

function Invoke-MrCaptured {
    param(
        [Parameter(Mandatory)][string]$FilePath,
        [string[]]$Arguments = @(),
        [int]$TimeoutMilliseconds = 30000
    )

    $startInfo = [System.Diagnostics.ProcessStartInfo]::new()
    $startInfo.FileName = $FilePath
    $startInfo.WorkingDirectory = Split-Path -Parent $FilePath
    $startInfo.UseShellExecute = $false
    $startInfo.CreateNoWindow = $true
    $startInfo.RedirectStandardOutput = $true
    $startInfo.RedirectStandardError = $true
    $startInfo.RedirectStandardInput = $true
    foreach ($argument in $Arguments) { $startInfo.ArgumentList.Add($argument) }

    $process = [System.Diagnostics.Process]::new()
    $process.StartInfo = $startInfo
    if (-not $process.Start()) { throw "Could not start $FilePath" }
    $process.StandardInput.Close()

    $stdoutStream = [System.IO.MemoryStream]::new()
    $stderrStream = [System.IO.MemoryStream]::new()
    $stdoutTask = $process.StandardOutput.BaseStream.CopyToAsync($stdoutStream)
    $stderrTask = $process.StandardError.BaseStream.CopyToAsync($stderrStream)

    $timedOut = $false
    if (-not $process.WaitForExit($TimeoutMilliseconds)) {
        $timedOut = $true
        try { $process.Kill($true) } catch { }
        $process.WaitForExit()
    }
    try { $null = $stdoutTask.GetAwaiter().GetResult() } catch { }
    try { $null = $stderrTask.GetAwaiter().GetResult() } catch { }

    $exitCode = if ($timedOut) { $null } else { $process.ExitCode }
    $stdoutBytes = $stdoutStream.ToArray()
    $stderrBytes = $stderrStream.ToArray()
    $process.Dispose()

    $stdoutValidUtf8 = $true
    $stderrValidUtf8 = $true
    try { $stdoutText = $utf8Strict.GetString($stdoutBytes) }
    catch { $stdoutValidUtf8 = $false; $stdoutText = [System.Text.Encoding]::UTF8.GetString($stdoutBytes) }
    try { $stderrText = $utf8Strict.GetString($stderrBytes) }
    catch { $stderrValidUtf8 = $false; $stderrText = [System.Text.Encoding]::UTF8.GetString($stderrBytes) }

    return [pscustomobject]@{
        ExitCode          = $exitCode
        TimedOut          = $timedOut
        Stdout            = $stdoutText
        Stderr            = $stderrText
        StdoutBytes       = $stdoutBytes
        StderrBytes       = $stderrBytes
        StdoutValidUtf8   = $stdoutValidUtf8
        StderrValidUtf8   = $stderrValidUtf8
        StdoutHasBom      = ($stdoutBytes.Length -ge 3 -and $stdoutBytes[0] -eq 0xEF -and $stdoutBytes[1] -eq 0xBB -and $stdoutBytes[2] -eq 0xBF)
    }
}

function Get-MrRunDetail {
    param($Result)
    return ("exit={0}; timedOut={1}; stdoutUtf8={2}; stderrUtf8={3}; stdout='{4}'; stderr='{5}'" -f `
            $Result.ExitCode, $Result.TimedOut, $Result.StdoutValidUtf8, $Result.StderrValidUtf8, `
            (Get-MrPreview $Result.Stdout), (Get-MrPreview $Result.Stderr))
}

function Test-MrJsonProperty {
    param($Object, [string]$Name)
    return $null -ne $Object.PSObject.Properties[$Name]
}

function Get-MrJsonProperty {
    param($Object, [string]$Name)
    $property = $Object.PSObject.Properties[$Name]
    if ($null -eq $property) { return $null }
    return $property.Value
}

function Test-MrIntegerValue {
    param($Value)
    if ($null -eq $Value) { return $false }
    if ($Value -is [bool]) { return $false }
    if ($Value -is [int] -or $Value -is [long] -or $Value -is [double] -or $Value -is [decimal]) {
        return ([double]$Value -eq [math]::Truncate([double]$Value))
    }
    return $false
}

function Remove-MrPlanFixture([string]$Directory, [string[]]$Files) {
    # Windows can hold the recently executed image briefly after exit.
    # Only delete our known files. Unexpected files must fail cleanup.
    $wait = [Diagnostics.Stopwatch]::StartNew()
    do {
        try {
            foreach ($path in $Files) { [IO.File]::Delete($path) }
            [IO.Directory]::Delete($Directory)
            break
        }
        catch [IO.IOException], [UnauthorizedAccessException] {
            if ($wait.ElapsedMilliseconds -ge 3000) { throw }
            Start-Sleep -Milliseconds 50
        }
    } while ($true)
}

function Get-MrPlanSnapshot([string]$Directory) {
    $hashes = [ordered]@{}
    foreach ($item in (Get-ChildItem -LiteralPath $Directory -Force | Sort-Object Name)) {
        if ($item.PSIsContainer -or ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -or
            $item.Name -cnotin 'memreduct-rs.exe','portable.dat','memreduct-rs-preview.ini') {
            throw 'Unexpected entry in portable plan fixture'
        }
        $hashes[$item.Name] = (Get-FileHash -LiteralPath $item.FullName).Hash.ToLowerInvariant()
    }
    return $hashes
}

function Read-MrPlanJson([string]$Json) {
    # Keep a one-element array distinguishable from its enclosed plan.
    $plan = ConvertFrom-Json -InputObject $Json -AsHashtable -NoEnumerate -ErrorAction Stop
    if ($plan -isnot [Collections.IDictionary]) { throw 'Expected a single JSON plan object' }
    return $plan
}

function Invoke-MrPreviewPlans {
    # Reuse only the read-only TokenElevation probe. A restricted administrator
    # can have an elevated token even when the Administrators role is disabled.
    . "$PSScriptRoot/gui-desktop-probes.ps1"
    $current = [Diagnostics.Process]::GetCurrentProcess()
    try {
        if ($elevatedAtStart -or [MemReductDesktopTest]::IsElevated($current.SafeHandle)) {
            throw 'Portable plans require a non-elevated token'
        }
    } finally { $current.Dispose() }
    $cliHash = (Get-FileHash -LiteralPath $exeFull).Hash.ToLowerInvariant()
    $default = 'workingSet,systemFileCache,modifiedFileCache,standbyPriority0List,registryCache,combineMemoryLists'
    $full = 'workingSet,systemFileCache,modifiedFileCache,modifiedPageList,standbyList,standbyPriority0List,registryCache,combineMemoryLists'
    # ID, ReductMask2 text, configured, effective, unknown bits, fallback, ordered regions.
    $cases = @(
        @('profile-missing', $null, 0xE7, 0xE7, 0, $false, $default),
        @('explicit-zero', '0', 0, 0xE7, 0, $true, $default),
        @('empty-value', '', 0xE7, 0xE7, 0, $false, $default),
        @('malformed-value', 'invalid', 0, 0xE7, 0, $true, $default),
        @('only-unknown-bits', '0x100', 0x100, 0xE7, 0x100, $true, $default),
        @('working-set-with-unknown-bit', '0x101', 0x101, 1, 0x100, $false, 'workingSet'),
        @('standby-manual-with-auto-exclusion', '0x08', 8, 8, 0, $false, 'standbyList'),
        @('volume-flush-only', '0x80', 0x80, 0x80, 0, $false, 'modifiedFileCache'),
        @('full-overrides-profile', '1', 1, 0xFF, 0, $false, $full)
    )
    $pending = [Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
    if ($cases.Count -ne 9) { throw 'Expected nine portable plan cases' }
    foreach ($case in $cases) {
        if ([string]::IsNullOrWhiteSpace($case[0]) -or !$pending.Add($case[0])) {
            throw 'Missing or duplicate portable plan case ID'
        }
    }
    $outcomes = @(foreach ($case in $cases) {
        $id, $value, $configured, $effective, $unknown, $fallback, $regions = $case
        $explicitFull = $id -ceq 'full-overrides-profile'
        $command = if ($explicitFull) { '--clean:full' } else { '--clean' }
        $flags = @($command, '--dry-run', '--json', '--portable')
        $expected = [ordered]@{
            command='clean-plan'; dryRun=$true; requestedMask=$(if ($explicitFull) { 255 } else { 0 })
            configuredMask=$configured; effectiveMask=$effective; unknownBits=$unknown
            zeroMaskFallback=$fallback; regions=@($regions -split ',')
        }
        $dir = Join-Path ([IO.Path]::GetTempPath()) ('memreduct-cli-plan-' + [guid]::NewGuid().ToString('N'))
        $exeCopy = Join-Path $dir 'memreduct-rs.exe'
        $ini = Join-Path $dir 'memreduct-rs-preview.ini'
        $marker = Join-Path $dir 'portable.dat'
        $null = New-Item -ItemType Directory -Path $dir
        try {
            [IO.File]::Copy($exeFull,$exeCopy)
            [IO.File]::WriteAllText($marker,'MemReduct.RustPreview.Profile.v1',[Text.Encoding]::ASCII)
            if ($null -ne $value) {
                $text = "[memreduct]`r`nReductMask2=$value`r`n"
                if ($id -ceq 'standby-manual-with-auto-exclusion') { $text += "IsAllowStandbyListCleanup=0`r`n" }
                [IO.File]::WriteAllText($ini,$text,[Text.Encoding]::Unicode)
            }
            $before = Get-MrPlanSnapshot $dir
            if ($before['memreduct-rs.exe'] -cne $cliHash -or (Test-MrElevated)) {
                throw 'Unexpected CLI copy or elevated process'
            }
            $run = Invoke-MrCaptured -FilePath $exeCopy -Arguments $flags -TimeoutMilliseconds $TimeoutMs
            $after = Get-MrPlanSnapshot $dir
            if ($run.TimedOut -or $run.ExitCode -ne 0 -or !$run.StdoutValidUtf8 -or $run.StdoutHasBom -or
                $run.StderrBytes.Length -or ($before | ConvertTo-Json -Compress) -cne ($after | ConvertTo-Json -Compress)) {
                throw "Portable plan $id failed or changed files"
            }
            $actual = Read-MrPlanJson $run.Stdout
            if ($actual.psbase.Count -ne $expected.Count) {
                throw "Unexpected plan fields for $id"
            }
            foreach ($key in $expected.Keys) {
                if ((ConvertTo-Json -InputObject $actual[$key] -Compress) -cne
                    (ConvertTo-Json -InputObject $expected[$key] -Compress)) { throw "Unexpected $key for plan $id" }
            }
            [ordered]@{ case=$id; flags=$flags; result=$actual; filesUnchanged=$true; filesSha256=$before }
        } finally { Remove-MrPlanFixture $dir @($exeCopy,$ini,$marker) }
    })
    # Missing and empty profiles legitimately have the same plan. Match by ID.
    if ($outcomes.Count -ne $cases.Count) { throw 'Incomplete portable plan results' }
    foreach ($outcome in $outcomes) {
        if ($outcome -isnot [Collections.IDictionary] -or $outcome.result -isnot [Collections.IDictionary] -or
            !$pending.Remove($outcome.case)) { throw 'Invalid, unexpected or duplicate portable plan result' }
    }
    [ordered]@{
        cliSha256=$cliHash; scriptSha256=(Get-FileHash -LiteralPath $PSCommandPath).Hash.ToLowerInvariant()
        osBuild=[Environment]::OSVersion.Version.Build; tokenIsAdministrator=$false; tokenElevated=$false
        fixtureProfilesAreSynthetic=$true; outcomes=$outcomes
    }
}

if ($PlanOnly) {
    if ([IO.Path]::GetFileName($exeFull) -ine 'memreduct-rs.exe') { throw '-PlanOnly requires the standalone CLI' }
    Invoke-MrPreviewPlans | ConvertTo-Json -Depth 7
    exit 0
}

# ---- --help ---------------------------------------------------------------
$helpResult = Invoke-MrCaptured -FilePath $exeFull -Arguments @('--help') -TimeoutMilliseconds $TimeoutMs
$helpOk = (-not $helpResult.TimedOut) -and $helpResult.ExitCode -eq 0 -and
    $helpResult.StdoutValidUtf8 -and $helpResult.StderrValidUtf8 -and
    ($helpResult.Stderr.Trim().Length -eq 0) -and
    ($helpResult.Stdout -match '(?i)usage') -and
    ($helpResult.Stdout -match '--status') -and
    ($helpResult.Stdout -match '--clean')
Add-MrCheck '--help: exit 0, help on stdout (UTF-8), stderr empty' $helpOk (Get-MrRunDetail $helpResult)

# ---- --version ------------------------------------------------------------
$versionResult = Invoke-MrCaptured -FilePath $exeFull -Arguments @('--version') -TimeoutMilliseconds $TimeoutMs
$versionText = $versionResult.Stdout.Trim()
$versionOk = (-not $versionResult.TimedOut) -and $versionResult.ExitCode -eq 0 -and
    $versionResult.StdoutValidUtf8 -and ($versionResult.Stderr.Trim().Length -eq 0) -and
    ($versionText -match '\d+\.\d+\.\d+')
$versionDetail = Get-MrRunDetail $versionResult
if ($versionOk -and $packageVersion -and -not $versionText.Contains($packageVersion)) {
    $versionOk = $false
    $versionDetail += "; expected rust/Cargo.toml version '$packageVersion'"
}
Add-MrCheck '--version: exit 0, version on stdout (UTF-8), stderr empty, package version reported' $versionOk $versionDetail

# ---- --status (human) ------------------------------------------------------
$statusResult = Invoke-MrCaptured -FilePath $exeFull -Arguments @('--status') -TimeoutMilliseconds $TimeoutMs
$statusLower = $statusResult.Stdout.ToLowerInvariant()
$statusOk = (-not $statusResult.TimedOut) -and $statusResult.ExitCode -eq 0 -and
    $statusResult.StdoutValidUtf8 -and $statusResult.StderrValidUtf8 -and
    ($statusResult.Stderr.Trim().Length -eq 0) -and
    $statusLower.Contains('memory status') -and $statusLower.Contains('total') -and $statusLower.Contains('available')
Add-MrCheck '--status: exit 0, human-readable memory status on stdout, stderr empty' $statusOk (Get-MrRunDetail $statusResult)

# ---- --status --json -------------------------------------------------------
$jsonResult = Invoke-MrCaptured -FilePath $exeFull -Arguments @('--status', '--json') -TimeoutMilliseconds $TimeoutMs
$jsonBaseOk = (-not $jsonResult.TimedOut) -and $jsonResult.ExitCode -eq 0 -and
    $jsonResult.StdoutValidUtf8 -and $jsonResult.StderrValidUtf8 -and
    ($jsonResult.Stderr.Trim().Length -eq 0) -and ($jsonResult.Stdout.Trim().Length -gt 0)
Add-MrCheck '--status --json: exit 0, JSON on stdout (strict UTF-8), stderr empty' $jsonBaseOk (Get-MrRunDetail $jsonResult)

$jsonObject = $null
$jsonParsed = $false
if ($jsonBaseOk) {
    try {
        $jsonObject = ConvertFrom-Json -InputObject $jsonResult.Stdout.Trim() -ErrorAction Stop
        $jsonParsed = ($null -ne $jsonObject) -and ($jsonObject -isnot [array])
    }
    catch {
        $jsonParsed = $false
    }
}
Add-MrCheck '--status --json: stdout is one JSON object (ConvertFrom-Json)' $jsonParsed (Get-MrRunDetail $jsonResult)

$schemaProblems = [System.Collections.Generic.List[string]]::new()
if ($jsonParsed) {
    foreach ($field in @('command', 'totalBytes', 'usedBytes', 'availableBytes', 'usagePercent', 'elevated')) {
        if (-not (Test-MrJsonProperty -Object $jsonObject -Name $field)) { $schemaProblems.Add("missing $field") }
    }
    if ($schemaProblems.Count -eq 0) {
        if ((Get-MrJsonProperty $jsonObject 'command') -cne 'status') {
            $schemaProblems.Add("command is not 'status': $(Get-MrJsonProperty $jsonObject 'command')")
        }
        $total = Get-MrJsonProperty $jsonObject 'totalBytes'
        $used = Get-MrJsonProperty $jsonObject 'usedBytes'
        $available = Get-MrJsonProperty $jsonObject 'availableBytes'
        $percent = Get-MrJsonProperty $jsonObject 'usagePercent'
        $elevated = Get-MrJsonProperty $jsonObject 'elevated'
        foreach ($pair in @(@('totalBytes', $total), @('usedBytes', $used), @('availableBytes', $available), @('usagePercent', $percent))) {
            if (-not (Test-MrIntegerValue $pair[1])) {
                $schemaProblems.Add("$($pair[0]) is not an integer JSON number: '$($pair[1])'")
            }
        }
        if ((Test-MrIntegerValue $total) -and (Test-MrIntegerValue $used) -and (Test-MrIntegerValue $available)) {
            if ([double]$total -le 0) { $schemaProblems.Add("totalBytes must be positive: $total") }
            if ([double]$used -lt 0 -or [double]$used -gt [double]$total) { $schemaProblems.Add("usedBytes out of range: $used") }
            if ([double]$available -lt 0 -or [double]$available -gt [double]$total) { $schemaProblems.Add("availableBytes out of range: $available") }
            if ([double]$used + [double]$available -ne [double]$total) {
                $schemaProblems.Add("usedBytes + availableBytes != totalBytes ($used + $available != $total)")
            }
        }
        if ((Test-MrIntegerValue $percent) -and ([double]$percent -lt 0 -or [double]$percent -gt 100)) {
            $schemaProblems.Add("usagePercent out of range: $percent")
        }
        if ($elevated -isnot [bool]) {
            $schemaProblems.Add("elevated is not a JSON boolean: '$elevated'")
        }
        elseif ($elevated -ne $elevatedAtStart) {
            $schemaProblems.Add("elevated=$elevated but the test process elevated=$elevatedAtStart")
        }
    }
}
else {
    $schemaProblems.Add('JSON did not parse')
}
Add-MrCheck '--status --json: fields, integer types, ranges, used+available=total, elevated match' `
    ($jsonParsed -and $schemaProblems.Count -eq 0) ($schemaProblems -join '; ')
if ($Clean -and -not ($jsonBaseOk -and $jsonParsed -and $schemaProblems.Count -eq 0)) {
    throw 'Refusing clean-refusal cases without a successful non-elevated status probe.'
}

# ---- invalid command lines ------------------------------------------------
foreach ($caseName in @('unknown option', '--status --json --quiet')) {
    if ($caseName -eq 'unknown option') { $arguments = @('--definitely-not-a-memreduct-option') }
    else { $arguments = @('--status', '--json', '--quiet') }
    $result = Invoke-MrCaptured -FilePath $exeFull -Arguments $arguments -TimeoutMilliseconds $TimeoutMs
    $invalidOk = (-not $result.TimedOut) -and $result.ExitCode -eq 2 -and
        $result.StdoutValidUtf8 -and $result.StderrValidUtf8 -and
        ($result.Stdout.Trim().Length -eq 0) -and ($result.Stderr.Trim().Length -gt 0)
    Add-MrCheck ("invalid args ({0}): exit 2, error on stderr, stdout empty" -f $caseName) $invalidOk (Get-MrRunDetail $result)
}

# ---- closed stdout ---------------------------------------------------------
if (-not ('MemReductClosedStdoutRunner' -as [type])) {
    Add-Type -Language CSharp -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Text;

public static class MemReductClosedStdoutRunner
{
    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    private struct STARTUPINFO
    {
        public int cb;
        public string lpReserved;
        public string lpDesktop;
        public string lpTitle;
        public int dwX, dwY, dwXSize, dwYSize, dwXCountChars, dwYCountChars, dwFillAttribute, dwFlags;
        public short wShowWindow, cbReserved2;
        public IntPtr lpReserved2, hStdInput, hStdOutput, hStdError;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct PROCESS_INFORMATION
    {
        public IntPtr hProcess, hThread;
        public int dwProcessId, dwThreadId;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct SECURITY_ATTRIBUTES
    {
        public int nLength;
        public IntPtr lpSecurityDescriptor;
        [MarshalAs(UnmanagedType.Bool)] public bool bInheritHandle;
    }

    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern bool CreateProcessW(string lpApplicationName, StringBuilder lpCommandLine,
        IntPtr lpProcessAttributes, IntPtr lpThreadAttributes, bool bInheritHandles, uint dwCreationFlags,
        IntPtr lpEnvironment, string lpCurrentDirectory, [In] ref STARTUPINFO lpStartupInfo,
        out PROCESS_INFORMATION lpProcessInformation);

    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern IntPtr CreateFileW(string lpFileName, uint dwDesiredAccess, uint dwShareMode,
        ref SECURITY_ATTRIBUTES lpSecurityAttributes, uint dwCreationDisposition,
        uint dwFlagsAndAttributes, IntPtr hTemplateFile);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool CreatePipe(out IntPtr hReadPipe, out IntPtr hWritePipe,
        ref SECURITY_ATTRIBUTES lpPipeAttributes, uint nSize);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool SetHandleInformation(IntPtr hObject, uint dwMask, uint dwFlags);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern uint ResumeThread(IntPtr hThread);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern uint WaitForSingleObject(IntPtr hHandle, uint dwMilliseconds);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool GetExitCodeProcess(IntPtr hProcess, out uint lpExitCode);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool TerminateProcess(IntPtr hProcess, uint uExitCode);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool CloseHandle(IntPtr hObject);

    public static int Run(string exe, string arguments, string workingDirectory, string stderrPath,
        int timeoutMs, out bool timedOut)
    {
        timedOut = false;
        IntPtr invalid = new IntPtr(-1);
        IntPtr stderrHandle = invalid;
        IntPtr pipeRead = IntPtr.Zero;
        IntPtr pipeWrite = IntPtr.Zero;
        PROCESS_INFORMATION pi = new PROCESS_INFORMATION();
        try
        {
            SECURITY_ATTRIBUTES sa = new SECURITY_ATTRIBUTES();
            sa.nLength = Marshal.SizeOf(typeof(SECURITY_ATTRIBUTES));
            sa.bInheritHandle = true;
            stderrHandle = CreateFileW(stderrPath, 0x40000000u, 0x00000003u, ref sa, 2u, 0x80u, IntPtr.Zero);
            if (stderrHandle == invalid) throw new Win32Exception(Marshal.GetLastWin32Error());

            // Stdout is the write end of a pipe whose read end the parent closes
            // before the child is resumed. Only the write end is inheritable, so
            // the child cannot hold its own reader and every write gets
            // ERROR_BROKEN_PIPE - a deterministic "closed stdout".
            SECURITY_ATTRIBUTES pipeSa = new SECURITY_ATTRIBUTES();
            pipeSa.nLength = Marshal.SizeOf(typeof(SECURITY_ATTRIBUTES));
            pipeSa.bInheritHandle = false;
            if (!CreatePipe(out pipeRead, out pipeWrite, ref pipeSa, 0))
                throw new Win32Exception(Marshal.GetLastWin32Error());
            if (!SetHandleInformation(pipeWrite, 0x00000001u, 0x00000001u))
                throw new Win32Exception(Marshal.GetLastWin32Error());

            STARTUPINFO si = new STARTUPINFO();
            si.cb = Marshal.SizeOf(typeof(STARTUPINFO));
            si.dwFlags = 0x00000100; // STARTF_USESTDHANDLES
            si.hStdInput = IntPtr.Zero;
            si.hStdOutput = pipeWrite;
            si.hStdError = stderrHandle;

            StringBuilder commandLine = new StringBuilder();
            commandLine.Append('"').Append(exe).Append('"');
            if (!string.IsNullOrEmpty(arguments)) commandLine.Append(' ').Append(arguments);

            // CREATE_SUSPENDED | CREATE_NO_WINDOW
            if (!CreateProcessW(exe, commandLine, IntPtr.Zero, IntPtr.Zero, true, 0x00000004u | 0x08000000u,
                IntPtr.Zero, workingDirectory, ref si, out pi))
                throw new Win32Exception(Marshal.GetLastWin32Error());

            CloseHandle(pipeRead); pipeRead = IntPtr.Zero;
            CloseHandle(pipeWrite); pipeWrite = IntPtr.Zero;

            if (ResumeThread(pi.hThread) == 0xFFFFFFFFu)
            {
                int resumeError = Marshal.GetLastWin32Error();
                TerminateProcess(pi.hProcess, 1);
                throw new Win32Exception(resumeError);
            }

            uint wait = WaitForSingleObject(pi.hProcess, (uint)timeoutMs);
            if (wait == 0x00000102u) // WAIT_TIMEOUT
            {
                timedOut = true;
                TerminateProcess(pi.hProcess, 1);
                WaitForSingleObject(pi.hProcess, 5000);
            }
            uint exitCode;
            if (!GetExitCodeProcess(pi.hProcess, out exitCode))
                throw new Win32Exception(Marshal.GetLastWin32Error());
            return (int)exitCode;
        }
        finally
        {
            if (pipeRead != IntPtr.Zero) CloseHandle(pipeRead);
            if (pipeWrite != IntPtr.Zero) CloseHandle(pipeWrite);
            if (pi.hThread != IntPtr.Zero) CloseHandle(pi.hThread);
            if (pi.hProcess != IntPtr.Zero) CloseHandle(pi.hProcess);
            if (stderrHandle != invalid && stderrHandle != IntPtr.Zero) CloseHandle(stderrHandle);
        }
    }
}
'@
}

$closedStderrPath = Join-Path ([System.IO.Path]::GetTempPath()) ("memreduct-cli-smoke-{0}.stderr" -f [guid]::NewGuid().ToString('N'))
$closedTimedOut = $false
$closedExit = $null
$closedStderrText = ''
$closedStderrValidUtf8 = $true
$closedError = $null
try {
    $closedExit = [MemReductClosedStdoutRunner]::Run($exeFull, '--help', $exeDirectory, $closedStderrPath, $TimeoutMs, [ref]$closedTimedOut)
    if (Test-Path -LiteralPath $closedStderrPath -PathType Leaf) {
        $bytes = [System.IO.File]::ReadAllBytes($closedStderrPath)
        try { $closedStderrText = $utf8Strict.GetString($bytes) }
        catch { $closedStderrValidUtf8 = $false; $closedStderrText = [System.Text.Encoding]::UTF8.GetString($bytes) }
    }
}
catch {
    $closedError = $_.Exception.Message
}
finally {
    if (Test-Path -LiteralPath $closedStderrPath -PathType Leaf) {
        Remove-Item -LiteralPath $closedStderrPath -Force -ErrorAction SilentlyContinue
    }
}
$closedOk = ($null -eq $closedError) -and (-not $closedTimedOut) -and ($closedExit -eq 1) -and
    $closedStderrValidUtf8 -and ($closedStderrText -notmatch '(?i)panicked')
$closedDetail = "exit=$closedExit; timedOut=$closedTimedOut; stderr='$(Get-MrPreview $closedStderrText)'; error=$closedError"
if (-not $helpOk) {
    # A stub that exits 1 for every argument would pass the exit-code check
    # without handling a closed pipe at all. Require a working --help baseline.
    $closedOk = $false
    $closedDetail += '; baseline --help failed, so exit 1 is not evidence of closed-stdout handling'
}
Add-MrCheck 'closed stdout (--help): exit 1, no panic' $closedOk $closedDetail

# ---- stderr with absent stdin ---------------------------------------------
$absentInputTimedOut = $false
try {
    $invalidArgument = '--definitely-not-a-memreduct-option'
    $absentInputExit = [MemReductClosedStdoutRunner]::Run(
        $exeFull, $invalidArgument, $exeDirectory, $closedStderrPath, $TimeoutMs, [ref]$absentInputTimedOut)
    $stderr = $utf8Strict.GetString([IO.File]::ReadAllBytes($closedStderrPath))
    $absentInputOk = -not $absentInputTimedOut -and $absentInputExit -eq 2 -and
        -not [string]::IsNullOrWhiteSpace($stderr) -and $stderr -notmatch '(?i)panicked'
    $absentInputDetail = "exit=$absentInputExit; timedOut=$absentInputTimedOut; stderr='$(Get-MrPreview $stderr)'"
}
catch {
    $absentInputOk = $false
    $absentInputDetail = $_.Exception.Message
}
finally {
    if (Test-Path -LiteralPath $closedStderrPath -PathType Leaf) {
        Remove-Item -LiteralPath $closedStderrPath -Force -ErrorAction SilentlyContinue
    }
}
Add-MrCheck 'absent stdin (invalid args): exit 2 and error on redirected stderr' $absentInputOk $absentInputDetail

# ---- read-only cleanup plans using isolated portable profiles -------------
if ($elevatedAtStart) {
    Write-Host '[SKIP] cleanup plan cases require a non-elevated token'
}
else {
    $planDirectory = Join-Path ([IO.Path]::GetTempPath()) ("memreduct-cli-plan-" + [guid]::NewGuid().ToString('N'))
    $null = [IO.Directory]::CreateDirectory($planDirectory)
    $planExe = Join-Path $planDirectory ([IO.Path]::GetFileName($exeFull))
    $pilotIni = Join-Path $planDirectory 'memreduct.ini'
    $previewIni = Join-Path $planDirectory 'memreduct-rs-preview.ini'
    try {
        Copy-Item -LiteralPath $exeFull -Destination $planExe
        [IO.File]::WriteAllText($pilotIni, "[memreduct]`r`nReductMask2=0x181`r`n", [Text.Encoding]::Unicode)
        [IO.File]::WriteAllText($previewIni, "[memreduct]`r`nReductMask2=0x182`r`n", [Text.Encoding]::Unicode)
        $iniBefore = (Get-FileHash -LiteralPath $pilotIni, $previewIni).Hash -join ','
        $isDesktopExe = $helpResult.Stdout -match 'Mem Reduct \(Rust Preview\)'
        $configuredMask = if ($isDesktopExe) { 0x182 } else { 0x181 }
        $firstRegion = if ($isDesktopExe) { 'systemFileCache' } else { 'workingSet' }
        $result = Invoke-MrCaptured -FilePath $planExe -Arguments @('/PoRtAbLe', '-clean', '--dry-run', '--json') -TimeoutMilliseconds $TimeoutMs
        $configuredPlanOk = $false
        try {
            $plan = Read-MrPlanJson $result.Stdout
            $configuredPlanOk = -not $result.TimedOut -and $result.ExitCode -eq 0 -and
                $result.StdoutValidUtf8 -and $result.Stderr.Length -eq 0 -and
                $plan.command -ceq 'clean-plan' -and $plan.dryRun -eq $true -and
                $plan.configuredMask -eq $configuredMask -and $plan.requestedMask -eq 0 -and
                $plan.effectiveMask -eq ($configuredMask -band 0xFF) -and $plan.unknownBits -eq 0x100 -and
                ($plan.regions -join ',') -ceq "$firstRegion,modifiedFileCache" -and
                -not $plan.Contains('success')
        }
        catch { }
        Add-MrCheck 'dry-run configured: exit 0, selected portable profile, ordered regions, no execution result' $configuredPlanOk (Get-MrRunDetail $result)

        $result = Invoke-MrCaptured -FilePath $planExe -Arguments @('--portable', '--clean:full', '--dry-run') -TimeoutMilliseconds $TimeoutMs
        $fullPlanOk = -not $result.TimedOut -and $result.ExitCode -eq 0 -and
            $result.StdoutValidUtf8 -and $result.Stderr.Length -eq 0 -and
            $result.Stdout.Contains('no operations performed') -and $result.Stdout.Contains('Effective mask: 0xFF') -and
            ([regex]::Matches($result.Stdout, '(?m)^  0x[0-9A-F]{2} ').Count -eq 8)
        Add-MrCheck 'dry-run full: exit 0, candidate plan with all eight regions' $fullPlanOk (Get-MrRunDetail $result)

        $iniAfter = (Get-FileHash -LiteralPath $pilotIni, $previewIni).Hash -join ','
        Add-MrCheck 'dry-run preserves both INI files' ($iniBefore -ceq $iniAfter)
    }
    finally {
        Remove-MrPlanFixture $planDirectory @($planExe,$pilotIni,$previewIni)
    }
    if (!$isDesktopExe) {
        $plans = Invoke-MrPreviewPlans
        Add-MrCheck 'portable preview: nine read-only JSON plans' ($plans.outcomes.Count -eq 9)
    }
}

# ---- non-elevated clean refusal (opt-in, guarded) --------------------------
if ($Clean) {
    foreach ($case in @(@('--clean'), @('-clean'), @('--clean:full'))) {
        if (Test-MrElevated) {
            throw 'Refusing clean smoke: the process became elevated. No clean command was started.'
        }
        $result = Invoke-MrCaptured -FilePath $exeFull -Arguments $case -TimeoutMilliseconds $TimeoutMs
        $cleanOk = (-not $result.TimedOut) -and $result.ExitCode -eq 3 -and
            $result.StdoutValidUtf8 -and $result.StderrValidUtf8 -and
            ($result.Stdout.Trim().Length -eq 0) -and
            ($result.Stderr -match '(?i)administrator privileges are required')
        Add-MrCheck ("clean non-admin ({0}): exit 3, refusal on stderr, nothing cleaned" -f ($case -join ' ')) $cleanOk (Get-MrRunDetail $result)
    }
}

$failed = @($script:Checks | Where-Object { -not $_.Passed })
$passedCount = $script:Checks.Count - $failed.Count
Write-Host ''
Write-Host ("CLI smoke summary: {0} passed, {1} failed, {2} total" -f $passedCount, $failed.Count, $script:Checks.Count)
if ($failed.Count -gt 0) {
    foreach ($item in $failed) { Write-Host ("FAILED: {0} - {1}" -f $item.Name, $item.Detail) -ForegroundColor Red }
    exit 1
}
exit 0
