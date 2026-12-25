<#
.SYNOPSIS
    Verifies the pinned dependency checkouts and the memreduct base commit.

.DESCRIPTION
    Required lock entries: routine, builder and memreduct. Their values must
    have the exact URL@<40 lowercase hex commit> form (memreduct may omit the
    URL). For routine and builder the working tree must be a git checkout whose
    HEAD equals the pin. A missing DEPS.lock, a missing/malformed entry, an
    unreadable revision or a mismatch is a hard failure (exit code 1).

    memreduct policy: its lock entry is always required and validated. When the
    source tree has git metadata, the pinned commit must exist and be an
    ancestor of or equal to HEAD. An exported source snapshot (no .git, for
    example the temporary G0 build copy) is accepted, but the skipped ancestry
    check is reported explicitly. G0 records the observed HEAD and source
    file hashes separately. Pass -RequireMemreductGit to forbid the no-git
    case. -MemreductOnly validates the lock and source relationship without
    requiring the sibling checkouts to be at their pins, and returns source
    metadata for the G0 snapshot.

    Comment and blank lines in DEPS.lock are ignored. Unknown entries are
    reported and ignored. The check inspects HEAD only. The C build stages
    pinned sources and applies the SDK patch inside the build directory.

.EXAMPLE
    pwsh -NoProfile -File scripts/verify-pins.ps1
#>
[CmdletBinding()]
param(
    [string]$RepoRoot = (Split-Path -Parent $PSScriptRoot),

    [string]$DepsRoot = '',

    [switch]$RequireMemreductGit,

    [switch]$MemreductOnly
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if (Test-Path variable:PSNativeCommandUseErrorActionPreference) {
    $PSNativeCommandUseErrorActionPreference = $false
}

# The host injects GIT_CONFIG_COUNT/GIT_CONFIG_KEY_i/GIT_CONFIG_VALUE_i without
# matching keys; git then fails before reading repository config. Clear them
# only for this process while calling git, then restore them.
$script:GitConfigNames = @('GIT_CONFIG_COUNT')
for ($i = 0; $i -lt 64; $i++) {
    $script:GitConfigNames += "GIT_CONFIG_KEY_$i"
    $script:GitConfigNames += "GIT_CONFIG_VALUE_$i"
}

function Invoke-Git([string]$Path, [string[]]$Arguments) {
    $saved = @{}
    foreach ($name in $script:GitConfigNames) {
        $saved[$name] = [Environment]::GetEnvironmentVariable($name, 'Process')
        [Environment]::SetEnvironmentVariable($name, $null, 'Process')
    }
    try {
        $output = & git -C $Path @Arguments 2>$null
        return [pscustomobject]@{ ExitCode = $LASTEXITCODE; Output = @($output) }
    }
    finally {
        foreach ($name in $script:GitConfigNames) {
            [Environment]::SetEnvironmentVariable($name, $saved[$name], 'Process')
        }
    }
}

function Get-GitHead([string]$Name, [string]$Path) {
    if (-not (Test-Path -LiteralPath $Path -PathType Container)) {
        throw "$Name checkout not found: $Path"
    }
    $resolved = (Resolve-Path -LiteralPath $Path).Path.TrimEnd('\', '/')
    if (-not (Test-Path -LiteralPath (Join-Path $resolved '.git'))) {
        throw "$Name checkout is not a git worktree (no .git): $resolved"
    }

    # Verify the checkout is the worktree root without comparing path strings:
    # Windows may hand us an 8.3 short path while git reports the long path.
    # --show-prefix is empty only at the top level of the worktree.
    $prefix = Invoke-Git $resolved @('rev-parse', '--show-prefix')
    if ($prefix.ExitCode -ne 0) {
        throw "${Name}: cannot read the git worktree at $resolved (unreadable revision)"
    }
    $prefixText = ($prefix.Output -join "`n").Trim()
    if ($prefixText -ne '') {
        throw "${Name}: '$resolved' is not the git worktree root (prefix '$prefixText')"
    }

    $headResult = Invoke-Git $resolved @('rev-parse', '--verify', 'HEAD^{commit}')
    if ($headResult.ExitCode -ne 0) {
        throw "${Name}: cannot read HEAD at $resolved (unreadable revision)"
    }
    $head = ($headResult.Output -join "`n").Trim()
    if ($head -cnotmatch '^[0-9a-f]{40}$') {
        throw "${Name}: git returned an invalid HEAD revision '$head' at $resolved"
    }
    return $head
}

function Assert-MemreductBase([string]$Path, [string]$Pin, [string]$Head) {
    $commit = Invoke-Git $Path @('rev-parse', '--verify', "${Pin}^{commit}")
    if ($commit.ExitCode -ne 0 -or ($commit.Output -join "`n").Trim() -cne $Pin) {
        throw "memreduct base $Pin from DEPS.lock is not a readable commit at $Path"
    }

    $ancestry = Invoke-Git $Path @('merge-base', '--is-ancestor', $Pin, $Head)
    if ($ancestry.ExitCode -eq 1) {
        throw "memreduct HEAD $Head does not descend from DEPS.lock base $Pin"
    }
    if ($ancestry.ExitCode -ne 0) {
        throw "Cannot verify memreduct ancestry from $Pin to HEAD $Head (git exit code $($ancestry.ExitCode))"
    }
}

try {
    if (-not (Test-Path -LiteralPath $RepoRoot -PathType Container)) {
        throw "Repository root not found: $RepoRoot"
    }
    $RepoRoot = (Resolve-Path -LiteralPath $RepoRoot).Path
    if ([string]::IsNullOrWhiteSpace($DepsRoot)) {
        $DepsRoot = Split-Path -Parent $RepoRoot
    }
    if (-not $MemreductOnly) {
        if (-not (Test-Path -LiteralPath $DepsRoot -PathType Container)) {
            throw "Dependencies root not found: $DepsRoot"
        }
        $DepsRoot = (Resolve-Path -LiteralPath $DepsRoot).Path
    }

    $lockPath = Join-Path $RepoRoot 'DEPS.lock'
    if (-not (Test-Path -LiteralPath $lockPath -PathType Leaf)) {
        throw "DEPS.lock not found: $lockPath"
    }

    $lines = @(Get-Content -LiteralPath $lockPath -ErrorAction Stop)
    $entries = @{}
    for ($n = 0; $n -lt $lines.Count; $n++) {
        $line = ([string]$lines[$n]).Trim()
        if ($line -eq '' -or $line.StartsWith('#')) { continue }
        if ($line -notmatch '^([A-Za-z0-9_.-]+)=(.*)$') {
            throw "DEPS.lock line $($n + 1) is malformed: '$line'"
        }
        $key = $Matches[1]
        $value = $Matches[2].Trim()
        if ($entries.ContainsKey($key)) {
            throw "DEPS.lock has duplicate entry '$key'"
        }
        $entries[$key] = $value
        if ($key -in @('routine', 'builder')) {
            if ($value -cnotmatch '^(https?://[^\s@]+)@([0-9a-f]{40})$') {
                throw "DEPS.lock entry '$key' must be URL@<40 lowercase hex>; got '$value'"
            }
        }
        elseif ($key -eq 'memreduct') {
            if ($value -cnotmatch '^(?:(https?://[^\s@]+)@)?([0-9a-f]{40})$') {
                throw "DEPS.lock entry 'memreduct' must be <40 lowercase hex> or URL@<40 lowercase hex>; got '$value'"
            }
        }
        else {
            Write-Host "NOTE: ignoring unknown DEPS.lock entry '$key'."
        }
    }

    $required = @('routine', 'builder', 'memreduct')
    foreach ($name in $required) {
        if (-not $entries.ContainsKey($name)) {
            throw "DEPS.lock has no '$name' entry"
        }
    }

    $pins = @{}
    foreach ($name in $required) {
        $value = [string]$entries[$name]
        if ($value -match '@([0-9a-f]{40})$') { $pins[$name] = $Matches[1] }
        else { $pins[$name] = $value }
    }

    $versions = [ordered]@{}
    if (-not $MemreductOnly) {
        foreach ($name in @('routine', 'builder')) {
            $path = Join-Path $DepsRoot $name
            $head = Get-GitHead $name $path
            if ($head -cne $pins[$name]) {
                throw "$name is at $head, but DEPS.lock pins $($pins[$name]). Check out the pinned revision first."
            }
            $versions[$name] = [ordered]@{ head = $head; pin = $pins[$name]; path = (Resolve-Path -LiteralPath $path).Path; source = 'git HEAD' }
        }
    }

    $memPath = $RepoRoot
    if (Test-Path -LiteralPath (Join-Path $RepoRoot '.git')) {
        $head = Get-GitHead 'memreduct' $memPath
        Assert-MemreductBase $memPath $pins['memreduct'] $head
        $status = Invoke-Git $memPath @('status', '--porcelain')
        $dirty = if ($status.ExitCode -eq 0) { @($status.Output).Count -gt 0 } else { $null }
        $versions['memreduct'] = [ordered]@{ head = $head; pin = $pins['memreduct']; path = $memPath; source = 'git HEAD'; worktreeDirty = $dirty }
    }
    elseif ($RequireMemreductGit) {
        throw "memreduct source tree has no .git and -RequireMemreductGit was specified: $memPath"
    }
    else {
        Write-Host "NOTE: exported memreduct snapshot without .git; base ancestry cannot be checked here. Identify the snapshot by file hashes."
        $versions['memreduct'] = [ordered]@{ head = $null; pin = $pins['memreduct']; path = $memPath; source = 'exported snapshot (git metadata absent)' }
    }

    Write-Host 'Pins verified:'
    foreach ($name in $versions.Keys) {
        $v = $versions[$name]
        if ($null -ne $v.head) {
            $extra = if ($v.Contains('worktreeDirty') -and $v.worktreeDirty) { ' [worktree has uncommitted changes]' } else { '' }
            Write-Host ("  {0,-9} {1}  ({2}){3}" -f $name, $v.head, $v.path, $extra)
        }
        else {
            Write-Host ("  {0,-9} HEAD unavailable ({1}; exported snapshot)" -f $name, $v.path)
        }
        if ($name -eq 'memreduct') {
            Write-Host "  memreduct base: $($v.pin)"
        }
    }
    if ($MemreductOnly) { [pscustomobject]$versions['memreduct'] }
    exit 0
}
catch {
    Write-Host ("FAIL: {0}" -f $_.Exception.Message) -ForegroundColor Red
    exit 1
}
