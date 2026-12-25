#Requires -Version 7.0
<#
  Hosted native C baseline. No binaries from forks or releases are downloaded.
  Build the reviewed source twice, run core tests, and compile the read-only
  status timer. The CLI comparison itself runs later as a standard user.
#>
[CmdletBinding()]
param([Parameter(Mandatory)][ValidateSet('x64','arm64')][string]$Architecture)
Set-StrictMode -Version Latest
$ErrorActionPreference='Stop'
if (!$IsWindows -or $env:GITHUB_ACTIONS -cne 'true' -or $env:MR_HOST_TYPE -cne 'github-hosted' -or
    $env:RUNNER_ARCH -ine $Architecture -or $env:GITHUB_REPOSITORY -cne 'MrRazull/memreduct' -or
    $env:GITHUB_REF -cne 'refs/heads/codex/rust-windows-preview' -or $env:GITHUB_EVENT_NAME -cne 'push' -or
    $env:GITHUB_RUN_ATTEMPT -cne '1' -or $Architecture -ine [Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString() -or
    $Architecture -ine [Runtime.InteropServices.RuntimeInformation]::ProcessArchitecture.ToString()) {
    throw 'Only the reviewed native hosted Windows job can build the reference'
}
$checkout=Split-Path -Parent $PSScriptRoot
$parent=Split-Path -Parent $checkout
$output=Join-Path $env:RUNNER_TEMP 'native-reference'
$null=New-Item -ItemType Directory -Path $output
$pins=Get-Content -LiteralPath (Join-Path $checkout 'DEPS.lock')
$versions=[ordered]@{}
foreach($name in 'builder','routine') {
    $line=@($pins | Where-Object { $_.StartsWith("$name=") })
    if ($line.Count -ne 1 -or $line[0] -cnotmatch "^$name=https://github\.com/henrypp/$name\.git@([0-9a-f]{40})$") {
        throw "Unexpected source pin for $name"
    }
    $revision=$Matches[1]
    $dir=Join-Path $parent $name
    if (Test-Path -LiteralPath $dir) {throw "Dependency folder $name already exists"}
    git init --quiet $dir
    if ($LASTEXITCODE) {throw 'Could not create dependency checkout'}
    git -C $dir fetch --quiet --no-tags --depth=1 "https://github.com/henrypp/$name.git" $revision
    if ($LASTEXITCODE) {throw "Download failed for $name"}
    git -C $dir -c core.autocrlf=false checkout --detach --quiet $revision
    if ($LASTEXITCODE -or (git -C $dir rev-parse HEAD) -cne $revision) {throw "Unexpected $name revision"}
    $versions[$name]=$revision
}
& "$PSScriptRoot/verify-pins.ps1" -RequireMemreductGit
if ($LASTEXITCODE) {throw 'Unverified C reference'}
& "$PSScriptRoot/test-core.ps1" -UseInheritedToolchain -OutputDirectory (Join-Path $output 'core')
if ($LASTEXITCODE) {throw 'C core tests failed'}
$builds=foreach($slot in 'first','second') {
    $dir=Join-Path $output $slot
    & "$PSScriptRoot/build-msvc.ps1" -Architecture $Architecture -UseInheritedToolchain -OutputDirectory $dir | Out-Host
    if ($LASTEXITCODE) {throw "C reference build $slot failed"}
    (Get-FileHash -LiteralPath (Join-Path $dir 'memreduct.exe')).Hash.ToLowerInvariant()
}
if ($builds.Count -ne 2 -or $builds[0] -cne $builds[1]) {throw 'Non-reproducible C reference'}
$timer=Join-Path $output 'cli_pairs.exe'
rustc --edition 2024 -D warnings -O (Join-Path $checkout 'tests/cli_pairs.rs') -o $timer
if ($LASTEXITCODE) {throw 'Native CLI timer build failed'}
$sources=[ordered]@{}
foreach($file in 'src/main.c','src/main.h','src/core.c','src/core.h','src/resource.rc',
    'src/resource.h','src/app.h','src/res/100.ico','src/res/manifest.xml',
    'scripts/build-hosted-reference.ps1','scripts/test-core.ps1','scripts/verify-pins.ps1','tests/cli-contract.ps1',
    'DEPS.lock','scripts/build-msvc.ps1','patches/routine-winsdk-28000.patch',
    'tests/win_abi.c','tests/core_tests.c','tests/cli_pairs.rs','scripts/test-native-cli-pairs.ps1') {
    $sources[$file]=(Get-FileHash -LiteralPath (Join-Path $checkout $file)).Hash.ToLowerInvariant()
}
$result=[ordered]@{
    os=[Environment]::OSVersion.Version.ToString(); arch=$Architecture; commit=$env:GITHUB_SHA
    dependencies=$versions; sources=$sources; cBuilds=$builds
    msvc=$env:VCToolsVersion; sdk=$env:WindowsSDKVersion; rustc=(rustc --version)
    timer=(Get-FileHash $timer).Hash.ToLowerInvariant()
}
$result | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath (Join-Path $output 'reference.json') -Encoding utf8NoBOM
Write-Host "Native $Architecture C reference reproducible: $($builds[0])"
