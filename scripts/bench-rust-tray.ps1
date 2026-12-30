#Requires -Version 7.0
<#
.SYNOPSIS
    Compare Release tray updates on deterministic samples, without starting the app.
.DESCRIPTION
    Runs a console benchmark against the local Rust library. An optional -Library
    points to the rust folder of another trusted checkout. Binaries and raw
    counts stay in a fresh directory under TEMP. No Shell, cleanup or real clock
    scheduling is used. Compare the trace and send counts before comparing time.
#>
[CmdletBinding()]
param(
    [string]$Library = (Join-Path $PSScriptRoot '../rust'),
    [string]$OutputDirectory = (Join-Path ([IO.Path]::GetTempPath()) ('memreduct-replay-' + [guid]::NewGuid().ToString('N'))),
    [ValidateRange(1,50)][int]$Runs=5,
    [switch]$UseInheritedToolchain
)
Set-StrictMode -Version Latest
$ErrorActionPreference='Stop'
. (Join-Path $PSScriptRoot 'memreduct-paths.ps1')
$dir=Get-MrCanonicalPath $OutputDirectory
if (!(Test-MrChildPath $dir (Get-MrCanonicalPath ([IO.Path]::GetTempPath()))) -or (Test-Path -LiteralPath $dir)) {
    throw 'Expected a new directory under TEMP'
}
$replaySource=(Resolve-Path -LiteralPath $Library).ProviderPath.Replace('\','/')
if ($replaySource -match '["\x00-\x1f]' -or !(Test-Path -LiteralPath "$replaySource/Cargo.toml" -PathType Leaf)) {
    throw 'Invalid source root'
}
. (Join-Path $PSScriptRoot 'rust-env.ps1') -Architecture x64 -UseInheritedToolchain:$UseInheritedToolchain
$info=Get-RustEnvInfo
$null=New-Item -ItemType Directory -Path $dir
[IO.File]::Copy((Resolve-Path -LiteralPath "$PSScriptRoot/../tests/tray_replay.rs").ProviderPath,"$dir/replay.rs",$false)
@"
[package]
name = "tray-replay"
edition = "2024"
version = "0.0.0"
publish = false
[workspace]
[features]
count = []
[dependencies]
memreduct_core = { package = "memreduct-rs", path = "$replaySource" }
[[bin]]
name = "tray-replay"
path = "replay.rs"
[profile.release]
codegen-units = 1
panic = "abort"
"@ | Set-Content -LiteralPath "$dir/Cargo.toml" -Encoding utf8NoBOM
$trace=$null
foreach ($kind in 'count','time') {
    $cargoArgs=@('build','--release','--offline','--target','x86_64-pc-windows-msvc','--target-dir',"$dir/target",'--manifest-path',"$dir/Cargo.toml")
    if ($kind -eq 'count') { $cargoArgs+=@('--features','count') }
    & $info.CargoExe @cargoArgs
    if ($LASTEXITCODE) {throw 'Failed to build the replay harness'}
    $file=Join-Path $dir "$kind.exe"
    [IO.File]::Copy("$dir/target/x86_64-pc-windows-msvc/release/tray-replay.exe",$file,$false)
    $repeat=if ($kind -eq 'count') {1} else {$Runs}
    foreach ($run in 1..$repeat) {
        $log=@(& $file)
        if ($LASTEXITCODE -or $log.Count -ne 4 -or $log[0] -cnotmatch '^trace,[0-9a-f]{16}$') {throw 'Invalid trace'}
        if ($trace -and $trace -cne $log[0]) {throw 'Timing and counter builds differed'}
        $trace=$log[0]
        foreach($i in 0..2) {
            $name=@('stable','moving','stale')[$i]
            $fields=if ($kind -eq 'count') {4} else {3}
            if ($log[1+$i] -cnotmatch "^$kind,$name,24000(,[0-9]+){$fields}$") {
                throw 'Missing or malformed replay result'
            }
        }
        $log | Set-Content -LiteralPath "$dir/$kind-$run.csv" -Encoding utf8NoBOM
        $log
    }
}
Write-Host "Raw records and benchmark executables in $dir"
