#Requires -Version 7.0
<#
  Read-only G0/G1 process timing. Run the same C binary in two slots, then
  compare C to Rust. Same-host repeats cannot replace restored VM snapshots.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$CExe,
    [Parameter(Mandatory)][string]$RustExe,
    [Parameter(Mandatory)][string]$Harness,
    [Parameter(Mandatory)][string]$OutputDirectory
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
. "$PSScriptRoot/memreduct-paths.ps1"
. "$PSScriptRoot/gui-desktop-probes.ps1"
$current = [Diagnostics.Process]::GetCurrentProcess()
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
try {
    if ($identity.IsSystem -or [MemReductDesktopTest]::IsElevated($current.SafeHandle) -or
        ([Security.Principal.WindowsPrincipal]::new($identity)).IsInRole(
            [Security.Principal.WindowsBuiltInRole]::Administrator)) { throw 'A standard user is required' }
} finally { $current.Dispose(); $identity.Dispose() }
$folder = Get-MrCanonicalPath $OutputDirectory
if (!(Test-MrChildPath $folder (Get-MrCanonicalPath ([IO.Path]::GetTempPath()))) -or
    (Test-Path -LiteralPath $folder)) { throw 'Provide a new output directory under TEMP' }
$null = New-Item -ItemType Directory -Path $folder
$arch = [Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString().ToLowerInvariant()
if ($arch -notin 'x64','arm64' -or $arch -ine [Runtime.InteropServices.RuntimeInformation]::ProcessArchitecture.ToString()) {
    throw 'Native x64 or ARM64 required'
}
function Get-ImageDigest([string]$path) {
    $stream=[IO.File]::OpenRead((Get-MrCanonicalPath $path))
    try {
        $pe = [Reflection.PortableExecutable.PEReader]::new($stream)
        try {
            $machine = [int]$pe.PEHeaders.CoffHeader.Machine
            if (($arch -eq 'x64' -and $machine -ne 0x8664) -or ($arch -eq 'arm64' -and $machine -ne 0xaa64)) {
                throw 'Native architecture mismatch'
            }
        } finally { $pe.Dispose() }
    } finally { $stream.Dispose() }
    return (Get-FileHash -LiteralPath $path).Hash.ToLowerInvariant()
}
function Save-Record([string]$name,$data) {
    $file=Join-Path $folder "$name.json"
    $data | ConvertTo-Json -Depth 10 | Set-Content -LiteralPath $file -Encoding utf8NoBOM
    return (Get-FileHash $file).Hash.ToLowerInvariant()
}
$manifest=[ordered]@{
    schema='memreduct-cli-pairs/1'; os=[Environment]::OSVersion.Version.ToString(); arch=$arch
    scope='Same host, warm cache, alternating AB/BA. No snapshot reset or ETW. Diagnostic only.'
    totalCores=[Environment]::ProcessorCount; elevated=$false
    c=Get-ImageDigest $CExe; rust=Get-ImageDigest $RustExe; harness=Get-ImageDigest $Harness
    driver=(Get-FileHash -LiteralPath $PSCommandPath).Hash.ToLowerInvariant()
    command='--status --json'; warmupPairs=10; pairs=80; first='A'; resamples=10000
    statistic='A-B, paired percentile bootstrap for median of differences and difference of nearest-rank p95s'
    timed='Native process spawn through exit and capture of both streams, including error handling in the OS'
}
if ($manifest.c -ceq $manifest.rust) {throw 'Expected distinct C and Rust executables'}
$manifestHash=Save-Record 'manifest' $manifest
$seed=[int]([Convert]::ToUInt32($manifestHash.Substring(0,8),16) -band 0x7fffffff)
if (!('MrPairedSamples' -as [type])) {
Add-Type -TypeDefinition @'
using System;
public static class MrPairedSamples {
    public static double[] Interval(double[] a,double[] b,int seed) {
        if(a.Length != 80 || b.Length != 80) throw new ArgumentException("Expected 80 pairs");
        var rng=new Random(seed);
        var sample=new double[a.Length];
        var left=new double[a.Length];
        var right=new double[b.Length];
        var medians=new double[10000];
        var tails=new double[10000];
        for(int i=0;i<medians.Length;i++) {
            for(int j=0;j<sample.Length;j++) {
                int k=rng.Next(a.Length);
                left[j]=a[k];
                right[j]=b[k];
                sample[j]=a[k]-b[k];
            }
            Array.Sort(sample);
            Array.Sort(left);
            Array.Sort(right);
            medians[i]=(sample[sample.Length/2-1]+sample[sample.Length/2])/2;
            tails[i]=left[75]-right[75];
        }
        Array.Sort(medians);
        Array.Sort(tails);
        return new double[]{medians[249], medians[9749], tails[249], tails[9749]};
    }
}
'@
}
function Invoke-Series([string]$name,[string]$other,[string]$digest) {
    $dir=Join-Path $folder $name
    $null=New-Item -ItemType Directory -Path $dir
    Copy-Item -LiteralPath $CExe -Destination "$dir/A.exe"
    Copy-Item -LiteralPath $other -Destination "$dir/B.exe"
    if ((Get-ImageDigest "$dir/A.exe") -cne $manifest.c -or (Get-ImageDigest "$dir/B.exe") -cne $digest) {
        throw 'Test image differs from the manifest'
    }
    $launch=[Diagnostics.ProcessStartInfo]::new((Get-MrCanonicalPath $Harness))
    $launch.UseShellExecute=$false
    $launch.WorkingDirectory=$dir
    $launch.CreateNoWindow=$true
    $launch.RedirectStandardOutput=$true
    $launch.RedirectStandardError=$true
    $started=[DateTime]::UtcNow.ToString('o')
    $p=[Diagnostics.Process]::Start($launch)
    try {
        $stdout=$p.StandardOutput.ReadToEndAsync()
        $stderr=$p.StandardError.ReadToEndAsync()
        if (!$p.WaitForExit(120000)) {
            $p.Kill($true); $null=$p.WaitForExit(5000); throw 'Status measurement timed out'
        }
        $lines=@($stdout.GetAwaiter().GetResult().TrimEnd() -split '\r?\n')
        $errors=$stderr.GetAwaiter().GetResult()
        # Preserve the raw trace only in the private measurement directory.
        [IO.File]::WriteAllLines((Join-Path $dir 'samples.tsv'),[string[]]$lines)
        if ($p.ExitCode -or $errors.Length -or $lines.Count -ne 180) { throw "Bad $name run ($($p.ExitCode), $($lines.Count) observations): $errors" }
    } finally {$p.Dispose()}
    $rows=for ($i=0;$i -lt 180;$i+=2) {
        $pair=[int]($i/2)-9
        $order=if($pair % 2 -eq 0){'BA'}else{'AB'}
        $row=[ordered]@{pair=$pair; order=$order}
        foreach($k in 0,1) {
            $cols=$lines[$i+$k] -split "`t",4
            if ($cols.Count -ne 4 -or [int]$cols[0] -ne $pair -or $cols[1] -cne $order.Substring($k,1) -or [long]$cols[2] -le 0) {throw 'Bad sample order'}
            $status=$cols[3]|ConvertFrom-Json
            if ($status.command -cne 'status' -or $status.elevated -isnot [bool] -or $status.elevated -ne $false -or
                $status.usagePercent -lt 0 -or $status.usagePercent -gt 100 -or
                $status.totalBytes -le 0 -or $status.availableBytes -lt 0 -or $status.usedBytes -lt 0 -or
                ($status.availableBytes+$status.usedBytes) -ne $status.totalBytes) {throw 'Status contract violation'}
            $row[$cols[1]]=[long]$cols[2]/1000000.0
        }
        $row['diff']=$row.A-$row.B
        [pscustomobject]$row
    }
    if ((Get-ImageDigest "$dir/A.exe") -cne $manifest.c -or (Get-ImageDigest "$dir/B.exe") -cne $digest) {
        throw 'Image changed during measurement'
    }
    $post=@($rows | Where-Object pair -gt 0)
    $a=@($post.A|Sort-Object); $b=@($post.B|Sort-Object); $d=@($post.diff|Sort-Object)
    $interval=[MrPairedSamples]::Interval([double[]]$post.A,[double[]]$post.B,$seed)
    $summary=[ordered]@{
        name=$name; startedUtc=$started; manifestSha256=$manifestHash; seed=$seed
        count=$post.Count; aP95Ms=$a[75]; bP95Ms=$b[75]; aMedianMs=($a[39]+$a[40])/2; bMedianMs=($b[39]+$b[40])/2
        medianDiffMs=($d[39]+$d[40])/2; medianIntervalMs=$interval[0..1]
        p95DifferenceMs=$a[75]-$b[75]; p95IntervalMs=$interval[2..3]
        n95Ms=[Math]::Max([Math]::Abs($interval[2]),[Math]::Abs($interval[3]))
        aMaxMs=$a[-1]; bMaxMs=$b[-1]; samplesMs=$rows
    }
    return $summary
}
$noise=Invoke-Series 'same-c' $CExe $manifest.c
$noiseHash=Save-Record 'stand-noise-v1' $noise
$thresholds=[ordered]@{
    manifestSha256=$manifestHash; noiseSha256=$noiseHash; n95Ms=$noise.n95Ms
    p95Rule='Report --status separately. No release threshold is defined for this command.'
    restoredSnapshots=$false; releaseAcceptance=$false
}
$thresholdHash=Save-Record 'thresholds-v1' $thresholds
$trial=Invoke-Series 'c-rust' $RustExe $manifest.rust
$trial.thresholdsSha256=$thresholdHash
if ((Get-ImageDigest $CExe) -cne $manifest.c -or (Get-ImageDigest $RustExe) -cne $manifest.rust -or
    (Get-ImageDigest $Harness) -cne $manifest.harness) { throw 'Image changed during measurement' }
$null=Save-Record 'c-rust' $trial
Write-Host "Measured $arch CLI, C/C p95 N95 $($noise.n95Ms) ms, C p95 $($trial.aP95Ms), Rust p95 $($trial.bP95Ms)"
