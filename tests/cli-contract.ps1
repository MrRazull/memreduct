<#
.SYNOPSIS
    Non-destructive contract checks for the Mem Reduct C command line.

.DESCRIPTION
    Runs the supplied memreduct.exe only from a non-elevated process. The
    script refuses to start if it is elevated, because a valid -clean would
    then perform a real cleanup. The cleanup cases therefore verify only the
    non-elevated exit code 3 contract.

    Every invocation uses ProcessStartInfo with UseShellExecute=false,
    CreateNoWindow=true and redirected stdout/stderr, decoded with a strict
    UTF-8 decoder. No window or UAC prompt is expected: each process must exit
    on its own within -TimeoutSeconds.

    Build the executable outside the repository first, for example:
        & .\scripts\build-msvc.ps1
        & .\tests\cli-contract.ps1 -Exe (Join-Path $env:TEMP 'memreduct-msvc\memreduct.exe')

    Captured output, a JSON summary and raw stdout/stderr files are written to
    a new directory under %TEMP%. Nothing is written into the repository.

.PARAMETER Exe
    Path to the memreduct.exe under test. Required: the script never guesses
    which build to test. Build it with scripts\build-msvc.ps1 if missing.

.PARAMETER TimeoutSeconds
    Maximum time for one CLI invocation to exit. Default: 15 seconds.
#>
[CmdletBinding()]
param(
    [string]$Exe,

    [ValidateRange(1, 120)]
    [int]$TimeoutSeconds = 15
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

# ---------------------------------------------------------------------------
# Safety: refuse to run elevated BEFORE any process is started. -clean from an
# elevated token would clean memory for real.
# ---------------------------------------------------------------------------
$identity = [System.Security.Principal.WindowsIdentity]::GetCurrent()
$principal = [System.Security.Principal.WindowsPrincipal]::new($identity)
$inAdministratorsRole = $principal.IsInRole([System.Security.Principal.WindowsBuiltInRole]::Administrator)

if (-not ('MrCliContractElevation' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;

public static class MrCliContractElevation
{
    [DllImport("advapi32.dll", SetLastError = true)]
    private static extern bool OpenProcessToken(IntPtr process, uint access, out IntPtr token);

    [DllImport("advapi32.dll", SetLastError = true)]
    private static extern bool GetTokenInformation(IntPtr token, int infoClass, IntPtr info, int length, out int returnLength);

    [DllImport("kernel32.dll")]
    private static extern IntPtr GetCurrentProcess();

    [DllImport("kernel32.dll")]
    private static extern bool CloseHandle(IntPtr handle);

    public static bool IsElevated()
    {
        IntPtr token;
        if (!OpenProcessToken(GetCurrentProcess(), 0x0008, out token))
            throw new Win32Exception(Marshal.GetLastWin32Error());

        try
        {
            int needed = 0;
            GetTokenInformation(token, 20, IntPtr.Zero, 0, out needed);
            if (needed <= 0)
                throw new Win32Exception(Marshal.GetLastWin32Error());

            IntPtr buffer = Marshal.AllocHGlobal(needed);
            try
            {
                if (!GetTokenInformation(token, 20, buffer, needed, out needed))
                    throw new Win32Exception(Marshal.GetLastWin32Error());

                return Marshal.ReadInt32(buffer) != 0;
            }
            finally
            {
                Marshal.FreeHGlobal(buffer);
            }
        }
        finally
        {
            CloseHandle(token);
        }
    }
}
'@
}

$tokenElevated = [MrCliContractElevation]::IsElevated()

if ($inAdministratorsRole -or $tokenElevated) {
    throw ("cli-contract.ps1 must run from a non-elevated process: -clean would perform a real cleanup. " +
        "(Administrators role: {0}; token elevation: {1})" -f $inAdministratorsRole, $tokenElevated)
}

# ---------------------------------------------------------------------------
# Inputs and output directory.
# ---------------------------------------------------------------------------
if ([string]::IsNullOrWhiteSpace($Exe)) {
    $buildHint = "Build it first: & .\scripts\build-msvc.ps1; then run: & .\tests\cli-contract.ps1 -Exe (Join-Path `$env:TEMP 'memreduct-msvc\memreduct.exe')"
    throw "No -Exe was supplied. $buildHint"
}

if (-not (Test-Path -LiteralPath $Exe -PathType Leaf)) {
    $buildHint = "Build it first: & .\scripts\build-msvc.ps1; then run: & .\tests\cli-contract.ps1 -Exe (Join-Path `$env:TEMP 'memreduct-msvc\memreduct.exe')"
    throw "Executable not found: $Exe. $buildHint"
}

$exePath = (Resolve-Path -LiteralPath $Exe).Path
$exeItem = Get-Item -LiteralPath $exePath
$exeSha256 = (Get-FileHash -LiteralPath $exePath -Algorithm SHA256).Hash
$repoRoot = Split-Path -Parent $PSScriptRoot

$expectedVersion = $null
$appHeader = Join-Path $repoRoot 'src\app.h'
if (Test-Path -LiteralPath $appHeader -PathType Leaf) {
    $versionMatch = Select-String -LiteralPath $appHeader -Pattern '#define\s+APP_VERSION\s+L"([^"]+)"' | Select-Object -First 1
    if ($versionMatch) {
        $expectedVersion = $versionMatch.Matches[0].Groups[1].Value
    }
}

$runId = Get-Date -Format 'yyyyMMdd-HHmmss-fff'
$outputDirectory = Join-Path $env:TEMP "memreduct-cli-contract-$runId"
New-Item -ItemType Directory -Force -Path $outputDirectory | Out-Null

$strictUtf8 = [System.Text.UTF8Encoding]::new($false, $true)
$utf8NoBom = [System.Text.UTF8Encoding]::new($false)

$script:checksTotal = 0
$script:checksFailed = 0

function Add-Check {
    param(
        [Parameter(Mandatory = $true)] $Case,
        [Parameter(Mandatory = $true)][string]$Name,
        [Parameter(Mandatory = $true)][bool]$Condition,
        [string]$Detail = ''
    )

    $script:checksTotal++

    $entry = [pscustomobject]@{
        name = $Name
        ok = $Condition
        detail = $Detail
    }

    $Case.checks = @($Case.checks) + $entry

    if (-not $Condition) {
        $script:checksFailed++
        $Case.passed = $false
        $Case.errors = @($Case.errors) + $(if ($Detail) { "$Name ($Detail)" } else { $Name })
    }
}

function Invoke-CliCase {
    param(
        [Parameter(Mandatory = $true)][string]$Id,
        [Parameter(Mandatory = $true)][string[]]$Arguments,
        [Parameter(Mandatory = $true)][int]$ExpectedExitCode
    )

    $case = [pscustomobject]@{
        id = $Id
        arguments = @($Arguments)
        expectedExitCode = $ExpectedExitCode
        exitCode = $null
        durationMs = $null
        selfExited = $false
        stdout = ''
        stderr = ''
        checks = @()
        errors = @()
        passed = $true
    }

    $psi = [System.Diagnostics.ProcessStartInfo]::new()
    $psi.FileName = $exePath
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.StandardOutputEncoding = $strictUtf8
    $psi.StandardErrorEncoding = $strictUtf8

    if ($psi.PSObject.Properties['ArgumentList']) {
        foreach ($argument in $Arguments) {
            [void]$psi.ArgumentList.Add($argument)
        }
    }
    else {
        $psi.Arguments = (@($Arguments) -join ' ')
    }

    $startedAt = Get-Date
    $process = [System.Diagnostics.Process]::Start($psi)
    $stdoutTask = $process.StandardOutput.ReadToEndAsync()
    $stderrTask = $process.StandardError.ReadToEndAsync()

    $exited = $process.WaitForExit($TimeoutSeconds * 1000)
    $elapsedMs = ((Get-Date) - $startedAt).TotalMilliseconds

    if (-not $exited) {
        try { $process.Kill() } catch { }
        throw "Case '$Id' did not exit within $TimeoutSeconds seconds (arguments: $($Arguments -join ' '))."
    }

    # Drain redirected streams completely before reading the decoded results.
    $process.WaitForExit()
    $case.durationMs = [math]::Round($elapsedMs)
    $case.selfExited = $process.HasExited
    $case.exitCode = $process.ExitCode

    $decodeOk = $true
    $decodeError = ''
    try {
        $case.stdout = $stdoutTask.GetAwaiter().GetResult()
        $case.stderr = $stderrTask.GetAwaiter().GetResult()
    }
    catch {
        $decodeOk = $false
        $decodeError = $_.Exception.Message
    }

    Add-Check $case 'self-exited' $case.selfExited 'process did not exit on its own'
    Add-Check $case 'exit-code' ($case.exitCode -eq $ExpectedExitCode) "actual $($case.exitCode), expected $ExpectedExitCode"
    Add-Check $case 'stdout-valid-utf8' $decodeOk "strict UTF-8 decoding failed: $decodeError"
    Add-Check $case 'stderr-valid-utf8' $decodeOk "strict UTF-8 decoding failed: $decodeError"

    $bom = [string][char]0xFEFF
    $replacement = [string][char]0xFFFD
    # StartsWith(string) is culture-sensitive and ignores U+FEFF, so use the
    # ordinal overload for this and the other byte-exact prefix checks.
    Add-Check $case 'stdout-no-bom' (-not $case.stdout.StartsWith($bom, [System.StringComparison]::Ordinal)) 'stdout starts with U+FEFF'
    Add-Check $case 'stderr-no-bom' (-not $case.stderr.StartsWith($bom, [System.StringComparison]::Ordinal)) 'stderr starts with U+FEFF'
    Add-Check $case 'stdout-no-replacement-char' (-not $case.stdout.Contains($replacement)) 'stdout contains U+FFFD'
    Add-Check $case 'stderr-no-replacement-char' (-not $case.stderr.Contains($replacement)) 'stderr contains U+FFFD'

    return $case
}

function Test-IntegerType {
    param($Value)
    return ($Value -is [int]) -or ($Value -is [long])
}

# ---------------------------------------------------------------------------
# Help and version.
# ---------------------------------------------------------------------------
$helpCases = @()
$helpSpecs = @(
    @{ id = 'help-long'; args = @('--help') },
    @{ id = 'help-short'; args = @('-help') },
    @{ id = 'help-slash'; args = @('/?') }
)

foreach ($spec in $helpSpecs) {
    $case = Invoke-CliCase -Id $spec.id -Arguments $spec.args -ExpectedExitCode 0
    $helpCases += $case

    $text = $case.stdout
    $versionPrefix = if ($expectedVersion) { "Mem Reduct $expectedVersion`r`n" } else { $null }

    Add-Check $case 'help-nonempty' ($text.Length -gt 0) 'stdout is empty'
    Add-Check $case 'help-stderr-empty' ($case.stderr.Length -eq 0) "stderr: $($case.stderr)"
    if ($versionPrefix) {
        Add-Check $case 'help-version-line' ($text.StartsWith($versionPrefix, [System.StringComparison]::Ordinal)) "stdout does not start with '$versionPrefix'"
    }
    else {
        Add-Check $case 'help-version-line' ([regex]::IsMatch($text, '^Mem Reduct \d+\.\d+\.\d+\r\n')) 'stdout has no version line'
    }
    Add-Check $case 'help-usage' ($text.Contains('Usage: memreduct.exe [command] [options]')) 'usage line is missing'
    Add-Check $case 'help-clean' ([regex]::IsMatch($text, '-clean, --clean\s+Clean the regions configured for cleanup\.')) 'clean command description is missing'
    Add-Check $case 'help-clean-full' ([regex]::IsMatch($text, '-clean:full, --clean:full\s+Clean all supported regions\.')) 'clean:full command description is missing'
    Add-Check $case 'help-status' ([regex]::IsMatch($text, '-status, --status\s+Show physical memory usage\.')) 'status command description is missing'
    Add-Check $case 'help-help' ([regex]::IsMatch($text, '-help, --help, /\?\s+Show this help\.')) 'help command description is missing'
    Add-Check $case 'help-version' ([regex]::IsMatch($text, '-version, --version\s+Show the version\.')) 'version command description is missing'
    Add-Check $case 'help-json-option' ($text.Contains('--json')) 'json option is missing'
    Add-Check $case 'help-quiet-option' ([regex]::IsMatch($text, '-q, --quiet\s+Suppress success output \(clean only\)\.')) 'quiet option is missing'
    Add-Check $case 'help-exit-0' ([regex]::IsMatch($text, '(?m)^  0  success\r?$')) 'exit code 0 is missing'
    Add-Check $case 'help-exit-1' ([regex]::IsMatch($text, '(?m)^  1  cleanup failed or internal error\r?$')) 'exit code 1 is missing'
    Add-Check $case 'help-exit-2' ([regex]::IsMatch($text, '(?m)^  2  invalid command line\r?$')) 'exit code 2 is missing'
    Add-Check $case 'help-exit-3' ([regex]::IsMatch($text, '(?m)^  3  administrator privileges are required\r?$')) 'exit code 3 is missing'
    Add-Check $case 'help-no-gui' ($text.Contains('Command-line cleanup never prompts for elevation and never starts the GUI.')) 'non-GUI statement is missing'
    Add-Check $case 'help-crlf' ($text.EndsWith("`r`n", [System.StringComparison]::Ordinal)) 'help does not end with CRLF'

    # Keep the full output for the summary report.
    $case | Add-Member -NotePropertyName 'kind' -NotePropertyValue 'help'
}

Add-Check $helpCases[0] 'help-alias-short-identical' ($helpCases[0].stdout -eq $helpCases[1].stdout -and $helpCases[0].stdout.Length -gt 0) '-help differs from --help'
Add-Check $helpCases[0] 'help-alias-slash-identical' ($helpCases[0].stdout -eq $helpCases[2].stdout -and $helpCases[0].stdout.Length -gt 0) '/? differs from --help'

$versionCase = Invoke-CliCase -Id 'version' -Arguments @('--version') -ExpectedExitCode 0
$versionCase | Add-Member -NotePropertyName 'kind' -NotePropertyValue 'version'

Add-Check $versionCase 'version-stderr-empty' ($versionCase.stderr.Length -eq 0) "stderr: $($versionCase.stderr)"
if ($expectedVersion) {
    Add-Check $versionCase 'version-text' ($versionCase.stdout -eq "Mem Reduct $expectedVersion`r`n") "stdout: $($versionCase.stdout)"
    Add-Check $versionCase 'version-matches-help' ($helpCases[0].stdout.StartsWith("Mem Reduct $expectedVersion`r`n", [System.StringComparison]::Ordinal)) 'help and version use different versions'
}
else {
    Add-Check $versionCase 'version-text' ([regex]::IsMatch($versionCase.stdout, '^Mem Reduct \d+\.\d+\.\d+\r\n$')) "stdout: $($versionCase.stdout)"
}

# ---------------------------------------------------------------------------
# Status, text and JSON.
# ---------------------------------------------------------------------------
$statusTextCase = Invoke-CliCase -Id 'status-text' -Arguments @('--status') -ExpectedExitCode 0
$statusTextCase | Add-Member -NotePropertyName 'kind' -NotePropertyValue 'status'
$statusText = $statusTextCase.stdout
Add-Check $statusTextCase 'status-stderr-empty' ($statusTextCase.stderr.Length -eq 0) "stderr: $($statusTextCase.stderr)"

$statusLines = @($statusText.TrimEnd("`r", "`n") -split "`r`n")
Add-Check $statusTextCase 'status-line-count' ($statusLines.Count -eq 5) "expected 5 lines, got $($statusLines.Count)"

$statusMathChecked = $false
if ($statusLines.Count -eq 5) {
    $percentMatch = [regex]::Match($statusLines[0], '^Memory status: (\d+)% used$')
    $totalMatch = [regex]::Match($statusLines[1], '^Total: (\d+) bytes$')
    $usedMatch = [regex]::Match($statusLines[2], '^Used: (\d+) bytes$')
    $availableMatch = [regex]::Match($statusLines[3], '^Available: (\d+) bytes$')
    $elevatedMatch = [regex]::Match($statusLines[4], '^Elevated: (yes|no)$')

    Add-Check $statusTextCase 'status-percent-line' $percentMatch.Success "line: $($statusLines[0])"
    Add-Check $statusTextCase 'status-total-line' $totalMatch.Success "line: $($statusLines[1])"
    Add-Check $statusTextCase 'status-used-line' $usedMatch.Success "line: $($statusLines[2])"
    Add-Check $statusTextCase 'status-available-line' $availableMatch.Success "line: $($statusLines[3])"
    Add-Check $statusTextCase 'status-elevated-line' $elevatedMatch.Success "line: $($statusLines[4])"

    if ($percentMatch.Success -and $totalMatch.Success -and $usedMatch.Success -and $availableMatch.Success -and $elevatedMatch.Success) {
        $statusMathChecked = $true
        $statusPercent = [int]$percentMatch.Groups[1].Value
        $statusTotal = [uint64]$totalMatch.Groups[1].Value
        $statusUsed = [uint64]$usedMatch.Groups[1].Value
        $statusAvailable = [uint64]$availableMatch.Groups[1].Value

        Add-Check $statusTextCase 'status-total-positive' ($statusTotal -gt 0) "totalBytes=$statusTotal"
        Add-Check $statusTextCase 'status-used-available-sum' (($statusUsed + $statusAvailable) -eq $statusTotal) "used=$statusUsed available=$statusAvailable total=$statusTotal"
        Add-Check $statusTextCase 'status-percent-range' (($statusPercent -ge 0) -and ($statusPercent -le 100)) "usagePercent=$statusPercent"
        $statusExpectedPercent = 100.0 * [double]$statusUsed / [double]$statusTotal
        Add-Check $statusTextCase 'status-percent-math' ([math]::Abs([double]$statusPercent - $statusExpectedPercent) -le 2.0) "usagePercent=$statusPercent computed=$([math]::Round($statusExpectedPercent, 2))"
        Add-Check $statusTextCase 'status-elevated-no' ($elevatedMatch.Groups[1].Value -eq 'no') "Elevated: $($elevatedMatch.Groups[1].Value)"
    }
}
Add-Check $statusTextCase 'status-math-evaluated' $statusMathChecked 'status fields could not be parsed'

$statusJsonCase = Invoke-CliCase -Id 'status-json' -Arguments @('--status', '--json') -ExpectedExitCode 0
$statusJsonCase | Add-Member -NotePropertyName 'kind' -NotePropertyValue 'status-json'
Add-Check $statusJsonCase 'status-json-stderr-empty' ($statusJsonCase.stderr.Length -eq 0) "stderr: $($statusJsonCase.stderr)"
$statusJsonTrimmed = $statusJsonCase.stdout.Trim()
Add-Check $statusJsonCase 'status-json-single-object' ($statusJsonTrimmed.StartsWith('{', [System.StringComparison]::Ordinal) -and $statusJsonTrimmed.EndsWith('}', [System.StringComparison]::Ordinal)) 'stdout is not one JSON object'
Add-Check $statusJsonCase 'status-json-crlf' ($statusJsonCase.stdout.EndsWith("`r`n", [System.StringComparison]::Ordinal)) 'stdout does not end with CRLF'

$statusJson = $null
try {
    $statusJson = $statusJsonTrimmed | ConvertFrom-Json -ErrorAction Stop
    Add-Check $statusJsonCase 'status-json-parses' ($null -ne $statusJson) 'ConvertFrom-Json returned null'
}
catch {
    Add-Check $statusJsonCase 'status-json-parses' $false "ConvertFrom-Json failed: $($_.Exception.Message)"
}

if ($null -ne $statusJson) {
    $statusJsonNames = @($statusJson.PSObject.Properties.Name)
    $requiredStatusFields = @('command', 'totalBytes', 'usedBytes', 'availableBytes', 'usagePercent', 'elevated')
    $missingStatusFields = @($requiredStatusFields | Where-Object { $statusJsonNames -notcontains $_ })
    Add-Check $statusJsonCase 'status-json-fields' ($missingStatusFields.Count -eq 0) "missing: $($missingStatusFields -join ', ')"

    if ($missingStatusFields.Count -eq 0) {
        Add-Check $statusJsonCase 'status-json-command' (($statusJson.command -is [string]) -and ($statusJson.command -eq 'status')) "command=$($statusJson.command)"
        Add-Check $statusJsonCase 'status-json-total-type' (Test-IntegerType $statusJson.totalBytes) "totalBytes type=$($statusJson.totalBytes.GetType().FullName)"
        Add-Check $statusJsonCase 'status-json-used-type' (Test-IntegerType $statusJson.usedBytes) "usedBytes type=$($statusJson.usedBytes.GetType().FullName)"
        Add-Check $statusJsonCase 'status-json-available-type' (Test-IntegerType $statusJson.availableBytes) "availableBytes type=$($statusJson.availableBytes.GetType().FullName)"
        Add-Check $statusJsonCase 'status-json-percent-type' (Test-IntegerType $statusJson.usagePercent) "usagePercent type=$($statusJson.usagePercent.GetType().FullName)"
        Add-Check $statusJsonCase 'status-json-elevated-type' ($statusJson.elevated -is [bool]) "elevated type=$($statusJson.elevated.GetType().FullName)"
        Add-Check $statusJsonCase 'status-json-elevated-false' (($statusJson.elevated -is [bool]) -and ($statusJson.elevated -eq $false)) "elevated=$($statusJson.elevated)"

        if ((Test-IntegerType $statusJson.totalBytes) -and (Test-IntegerType $statusJson.usedBytes) -and
            (Test-IntegerType $statusJson.availableBytes) -and (Test-IntegerType $statusJson.usagePercent)) {
            $jsonTotal = [uint64]$statusJson.totalBytes
            $jsonUsed = [uint64]$statusJson.usedBytes
            $jsonAvailable = [uint64]$statusJson.availableBytes
            $jsonPercent = [int]$statusJson.usagePercent

            Add-Check $statusJsonCase 'status-json-total-positive' ($jsonTotal -gt 0) "totalBytes=$jsonTotal"
            Add-Check $statusJsonCase 'status-json-sum' (($jsonUsed + $jsonAvailable) -eq $jsonTotal) "used=$jsonUsed available=$jsonAvailable total=$jsonTotal"
            Add-Check $statusJsonCase 'status-json-difference' (($jsonTotal - $jsonAvailable) -eq $jsonUsed) "used=$jsonUsed total-available=$($jsonTotal - $jsonAvailable)"
            Add-Check $statusJsonCase 'status-json-used-not-over-total' ($jsonUsed -le $jsonTotal) "used=$jsonUsed total=$jsonTotal"
            Add-Check $statusJsonCase 'status-json-percent-range' (($jsonPercent -ge 0) -and ($jsonPercent -le 100)) "usagePercent=$jsonPercent"
            $jsonExpectedPercent = 100.0 * [double]$jsonUsed / [double]$jsonTotal
            Add-Check $statusJsonCase 'status-json-percent-math' ([math]::Abs([double]$jsonPercent - $jsonExpectedPercent) -le 2.0) "usagePercent=$jsonPercent computed=$([math]::Round($jsonExpectedPercent, 2))"
        }
        else {
            Add-Check $statusJsonCase 'status-json-math-evaluated' $false 'numeric fields have unexpected types'
        }
    }
}

# ---------------------------------------------------------------------------
# Invalid command lines: exit code 2 and the exact usage error on stderr.
# ---------------------------------------------------------------------------
$usageError = "Error: invalid command line.`r`nRun memreduct.exe --help for usage.`r`n"
$invalidSpecs = @(
    @{ id = 'invalid-status-help'; args = @('--status', '--help') },
    @{ id = 'invalid-status-quiet'; args = @('--status', '--quiet') },
    @{ id = 'invalid-json-only'; args = @('--json') },
    @{ id = 'invalid-unknown-flag'; args = @('--bogus') },
    @{ id = 'invalid-quiet-json'; args = @('--clean', '--quiet', '--json') },
    @{ id = 'invalid-two-actions'; args = @('--help', '--version') }
)

$invalidCases = @()
foreach ($spec in $invalidSpecs) {
    $case = Invoke-CliCase -Id $spec.id -Arguments $spec.args -ExpectedExitCode 2
    $case | Add-Member -NotePropertyName 'kind' -NotePropertyValue 'invalid'
    $invalidCases += $case

    Add-Check $case 'invalid-stdout-empty' ($case.stdout.Length -eq 0) "stdout: $($case.stdout)"
    Add-Check $case 'invalid-stderr-exact' ($case.stderr -eq $usageError) "stderr: $($case.stderr)"
}

# ---------------------------------------------------------------------------
# Cleanup commands. The script is non-elevated (checked above), so every
# valid cleanup command must stop at the privilege gate with exit code 3 and
# must not attempt any region.
# ---------------------------------------------------------------------------
$cleanError = "Error: administrator privileges are required.`r`n"
$cleanJsonError = 'Administrator privileges are required.'

$cleanPlainCases = @()
foreach ($spec in @(
        @{ id = 'clean'; args = @('-clean') },
        @{ id = 'clean-full'; args = @('--clean:full') },
        @{ id = 'clean-quiet'; args = @('-clean', '--quiet') }
    )) {
    $case = Invoke-CliCase -Id $spec.id -Arguments $spec.args -ExpectedExitCode 3
    $case | Add-Member -NotePropertyName 'kind' -NotePropertyValue 'clean'
    $cleanPlainCases += $case

    if ($spec.id -eq 'clean-quiet') {
        Add-Check $case 'clean-quiet-stdout-empty' ($case.stdout.Length -eq 0) "stdout: $($case.stdout)"
        Add-Check $case 'clean-quiet-stderr-empty' ($case.stderr.Length -eq 0) "stderr: $($case.stderr)"
    }
    else {
        Add-Check $case 'clean-stdout-empty' ($case.stdout.Length -eq 0) "stdout: $($case.stdout)"
        Add-Check $case 'clean-stderr-exact' ($case.stderr -eq $cleanError) "stderr: $($case.stderr)"
    }
}

$cleanJsonCases = @()
foreach ($spec in @(
        @{ id = 'clean-json'; args = @('-clean', '--json') },
        @{ id = 'clean-full-json'; args = @('--clean:full', '--json') }
    )) {
    $case = Invoke-CliCase -Id $spec.id -Arguments $spec.args -ExpectedExitCode 3
    $case | Add-Member -NotePropertyName 'kind' -NotePropertyValue 'clean-json'
    $cleanJsonCases += $case

    Add-Check $case 'clean-json-stderr-empty' ($case.stderr.Length -eq 0) "stderr: $($case.stderr)"

    $trimmed = $case.stdout.Trim()
    Add-Check $case 'clean-json-single-object' ($trimmed.StartsWith('{', [System.StringComparison]::Ordinal) -and $trimmed.EndsWith('}', [System.StringComparison]::Ordinal)) 'stdout is not one JSON object'

    $json = $null
    try {
        $json = $trimmed | ConvertFrom-Json -ErrorAction Stop
        Add-Check $case 'clean-json-parses' ($null -ne $json) 'ConvertFrom-Json returned null'
    }
    catch {
        Add-Check $case 'clean-json-parses' $false "ConvertFrom-Json failed: $($_.Exception.Message)"
    }

    if ($null -ne $json) {
        $names = @($json.PSObject.Properties.Name)
        $requiredCleanFields = @('command', 'success', 'exitCode', 'error', 'regions')
        $missingCleanFields = @($requiredCleanFields | Where-Object { $names -notcontains $_ })
        Add-Check $case 'clean-json-fields' ($missingCleanFields.Count -eq 0) "missing: $($missingCleanFields -join ', ')"

        if ($missingCleanFields.Count -eq 0) {
            Add-Check $case 'clean-json-command' (($json.command -is [string]) -and ($json.command -eq 'clean')) "command=$($json.command)"
            Add-Check $case 'clean-json-success-false' (($json.success -is [bool]) -and ($json.success -eq $false)) "success=$($json.success)"
            Add-Check $case 'clean-json-exit-code' ((Test-IntegerType $json.exitCode) -and ($json.exitCode -eq 3)) "exitCode=$($json.exitCode)"
            Add-Check $case 'clean-json-error' (($json.error -is [string]) -and ($json.error -eq $cleanJsonError)) "error=$($json.error)"
            Add-Check $case 'clean-json-regions-array' ($json.regions -is [array]) "regions type=$($json.regions.GetType().FullName)"
            Add-Check $case 'clean-json-regions-empty' (($json.regions -is [array]) -and ($json.regions.Count -eq 0)) "regions count=$(@($json.regions).Count)"
            Add-Check $case 'clean-json-no-cleanup-result' (($names -notcontains 'succeededCount') -and ($names -notcontains 'bytesBefore')) 'cleanup result fields are present despite the privilege gate'
        }
    }
}

# ---------------------------------------------------------------------------
# Summary.
# ---------------------------------------------------------------------------
$allCases = @()
$allCases += $helpCases
$allCases += $versionCase
$allCases += $statusTextCase
$allCases += $statusJsonCase
$allCases += $invalidCases
$allCases += $cleanPlainCases
$allCases += $cleanJsonCases

$failedCases = @($allCases | Where-Object { -not $_.passed })

$summary = [pscustomobject]@{
    schemaVersion = 1
    generatedAt = (Get-Date).ToString('o')
    result = $(if ($failedCases.Count -eq 0) { 'PASS' } else { 'FAIL' })
    exe = $exePath
    exeSha256 = $exeSha256
    exeBytes = $exeItem.Length
    elevated = $false
    elevationCheck = [pscustomobject]@{
        administratorsRole = $inAdministratorsRole
        tokenElevation = $tokenElevated
    }
    launchMode = [pscustomobject]@{
        useShellExecute = $false
        createNoWindow = $true
        redirectStandardOutput = $true
        redirectStandardError = $true
        stdoutEncoding = 'UTF-8 (strict)'
        stderrEncoding = 'UTF-8 (strict)'
        timeoutSeconds = $TimeoutSeconds
    }
    expectedVersion = $expectedVersion
    outputDirectory = $outputDirectory
    cases = @($allCases)
    totals = [pscustomobject]@{
        cases = $allCases.Count
        passedCases = $allCases.Count - $failedCases.Count
        failedCases = $failedCases.Count
        checks = $script:checksTotal
        failedChecks = $script:checksFailed
    }
}

foreach ($case in $allCases) {
    [System.IO.File]::WriteAllText((Join-Path $outputDirectory "$($case.id).stdout.txt"), [string]$case.stdout, $utf8NoBom)
    [System.IO.File]::WriteAllText((Join-Path $outputDirectory "$($case.id).stderr.txt"), [string]$case.stderr, $utf8NoBom)
}

$summaryPath = Join-Path $outputDirectory 'summary.json'
[System.IO.File]::WriteAllText($summaryPath, ($summary | ConvertTo-Json -Depth 12), $utf8NoBom)

Write-Host ("CLI contract: {0}" -f $summary.result)
Write-Host ("Exe: {0} ({1} bytes)" -f $exePath, $summary.exeBytes)
Write-Host ("SHA256: {0}" -f $exeSha256)
Write-Host ("Elevation: role={0} token={1} (must both be False)" -f $inAdministratorsRole, $tokenElevated)
Write-Host ''
Write-Host ("{0,-26} {1,5} {2,8} {3,7} {4}" -f 'case', 'exit', 'expected', 'checks', 'result')
$rule = '{0} {1} {2} {3} {4}' -f ('-' * 26), ('-' * 5), ('-' * 8), ('-' * 7), ('-' * 6)
Write-Host $rule

foreach ($case in $allCases) {
    $caseResult = if ($case.passed) { 'PASS' } else { 'FAIL' }
    Write-Host ("{0,-26} {1,5} {2,8} {3,7} {4}" -f $case.id, $case.exitCode, $case.expectedExitCode, @($case.checks).Count, $caseResult)
}

Write-Host ''
Write-Host ("Totals: cases={0} passed={1} failed={2}; checks={3} failed={4}" -f `
        $summary.totals.cases, $summary.totals.passedCases, $summary.totals.failedCases, $summary.totals.checks, $summary.totals.failedChecks)

if ($failedCases.Count -gt 0) {
    Write-Host ''
    foreach ($case in $failedCases) {
        foreach ($errorText in $case.errors) {
            Write-Host ("FAIL {0}: {1}" -f $case.id, $errorText)
        }
    }
}

Write-Host ("Summary JSON: {0}" -f $summaryPath)
Write-Host ("Raw outputs:  {0}" -f $outputDirectory)

$compact = [pscustomobject]@{
    result = $summary.result
    cases = $summary.totals.cases
    passedCases = $summary.totals.passedCases
    failedCases = $summary.totals.failedCases
    checks = $summary.totals.checks
    failedChecks = $summary.totals.failedChecks
    exe = $exePath
    exeSha256 = $exeSha256
    summaryPath = $summaryPath
}
Write-Output ($compact | ConvertTo-Json -Depth 4)

if ($failedCases.Count -gt 0) {
    exit 1
}
exit 0
