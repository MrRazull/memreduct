#Requires -Version 7.0
<#
    Offline regression for the ordinary and hosted preview upload paths.
    Use the archived ZIPs, receipts and symbols. Only the repository's
    verifier runs. No EXE, MSI or script from an archive is ever invoked.
#>
[CmdletBinding()]
param([Parameter(Mandatory)][string]$Evidence)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
. "$PSScriptRoot/../scripts/memreduct-paths.ps1"
. "$PSScriptRoot/../scripts/rust-preview-artifacts.ps1"
$version = Get-MrRustVersion (Split-Path -Parent $PSScriptRoot)
$validator = Join-Path $PSScriptRoot '../scripts/test-rust-ci-pins.ps1'
$temp = Get-MrCanonicalPath ([IO.Path]::GetTempPath())
$root = Join-Path $temp ('mr-ci-pins-' + [guid]::NewGuid().ToString('N'))

function Copy-MrFixtureEntry($Zip, [string]$Name, [string]$Destination) {
    $entry = $Zip.GetEntry($Name)
    if (!$entry -or !$entry.Length -or $entry.Length -gt 8MB) { throw "Invalid fixture entry $Name" }
    [IO.Compression.ZipFileExtensions]::ExtractToFile($entry,$Destination,$false)
}

function Assert-MrPinsRejected([string]$Name, [string]$From, [string]$To, [string]$Reason) {
    $file = Join-Path $package $Name
    $existing = Test-Path -LiteralPath $file
    if ($existing) { $bytes = [IO.File]::ReadAllBytes($file) }
    try {
        if (!$existing) {
            # With hosted evidence the extra copy has the right provenance
            # but the wrong role. No MSI JSON is allowed on an ordinary build.
            if ($verify.ContainsKey('Hosted')) { [IO.File]::Copy((Join-Path $package 'msi-basic.json'), $file) }
            else { [IO.File]::WriteAllText($file,'{}') }
        } elseif (!$From) {
            [IO.File]::Delete($file)
        } else {
            $text = [Text.Encoding]::UTF8.GetString($bytes)
            $changed = [regex]::new($From).Replace($text,$To,1)
            if ($text -ceq $changed) { throw "Fixture did not match $Name ($From)" }
            [IO.File]::WriteAllText($file,$changed)
        }
        try { $null = & $validator @verify }
        catch {
            if ($_.Exception.Message -notmatch $Reason) { throw }
            Write-Output "PASS $arch rejected $Name ($From)"
            return
        }
        throw "Unexpected acceptance of $Name ($From)"
    } finally {
        if ($existing) { [IO.File]::WriteAllBytes($file,$bytes) }
        else { [IO.File]::Delete($file) }
    }
}

$null = New-Item -ItemType Directory -Path $root
try {
    foreach ($arch in 'x64','arm64') {
        foreach ($kind in 'ordinary','native') {
            $folder = Join-Path $Evidence $kind
            $commit = (Get-Content -Raw -LiteralPath "$folder/run.json" | ConvertFrom-Json).head_sha
            $package = Join-Path $root "$arch-$kind"
            $build = Join-Path $root "$arch-$kind-build"
            $null = New-Item -ItemType Directory -Path "$package/symbols","$build/cli","$build/gui"
            $base = "MemReduct-$version-$arch"
            $zip = [IO.Compression.ZipFile]::OpenRead((Convert-Path "$folder/memreduct-rs-preview-$arch.zip"))
            try {
                $apps = @($zip.Entries.FullName | Where-Object { $_ -cmatch ('\A' + [regex]::Escape($base) + '-portable\.zip\z') })
                if ($apps.Count -ne 1) { throw 'Expected one archived preview ZIP' }
                $app = $apps[0]
                foreach ($name in $app,($app -creplace '\.zip$','-source.zip'),'pe-report.json') {
                    Copy-MrFixtureEntry $zip $name (Join-Path $package $name)
                }
            } finally { $zip.Dispose() }
            $zip = [IO.Compression.ZipFile]::OpenRead((Convert-Path "$folder/memreduct-rs-symbols-$arch.zip"))
            try {
                foreach ($name in 'memreduct_rs.pdb','memreduct_rs_gui.pdb') {
                    Copy-MrFixtureEntry $zip $name (Join-Path $package "symbols/$name")
                }
            } finally { $zip.Dispose() }
            $zip = [IO.Compression.ZipFile]::OpenRead((Join-Path $package $app))
            try {
                Copy-MrFixtureEntry $zip 'app/memreduct-rs.exe' "$build/cli/memreduct-rs.exe"
                Copy-MrFixtureEntry $zip 'app/memreduct-rs-gui.exe' "$build/gui/memreduct-rs-gui.exe"
            } finally { $zip.Dispose() }
            $capture = @{ PackageDirectory=$package; BuildDirectory=$build; Architecture=$arch; Commit=$commit }
            $pins = & $validator @capture -Capture
            $verify = $capture.Clone()
            foreach ($key in 'PackageSha256','SourceSha256','PeSha256') { $verify[$key] = $pins.$key }
            $checked = & $validator @verify
            if ($checked.cliSha256 -cne $pins.cliSha256 -or $checked.guiSha256 -cne $pins.guiSha256 -or
                $checked.PSObject.Properties['MsiSha256']) { throw 'Invalid non-hosted pins' }
            Write-Output "PASS $arch $kind ZIP, source, PE and symbols without installation"
            if ($kind -ceq 'ordinary') {
                # The ordinary elevated runner deliberately skips the optional
                # desktop and live suites. A ZIP summary must not promote them.
                $steps = @{
                    native='success'; offline='success'; approved='skipped'; cleanup='skipped'; diagnostics='skipped'
                    receipts='skipped'; liveUpload='skipped'; restricted='skipped'; reference='skipped'; isolated='skipped'
                }
                $summary = & "$PSScriptRoot/../scripts/test-rust-ci-artifacts.ps1" -Architecture $arch -PackageDirectory $package -Outcomes $steps -Elevated $true
                if ($summary -notcontains '| MSI standard user | NOT_RUN | |' -or
                    $summary -notcontains '| MSI hosted owner | NOT_RUN | |') { throw 'Unexpected installation outcome on ZIP-only build' }
                Write-Output "PASS $arch ZIP-only summary"
                Assert-MrPinsRejected 'msi-owner.json' '' '' 'non-hosted build'
            }
        }

        # The hosted artifacts come from the same commit as the application.
        $zip = [IO.Compression.ZipFile]::OpenRead((Convert-Path "$Evidence/native/memreduct-rs-preview-$arch.zip"))
        try {
            # Exercise the optional standard-token path on the same GUI and
            # catalog before adding anything related to the hosted installer.
            $localeFile = Join-Path $package "desktop-locales-$('a' * 32).json"
            $uiaFile = Join-Path $package "desktop-uia-$('b' * 32).json"
            Copy-MrFixtureEntry $zip 'desktop-locales-basic.json' $localeFile
            Copy-MrFixtureEntry $zip 'desktop-uia-basic.json' $uiaFile
            $null = & $validator @verify
            Write-Output "PASS $arch optional native locale and UIA pair"
            Assert-MrPinsRejected (Split-Path -Leaf $uiaFile) '' '' 'native locale or UIA'
            [IO.File]::Delete($localeFile)
            [IO.File]::Delete($uiaFile)
            $extra = @("$base-unsigned.msi","$base-msi-source.zip",'msi-basic.json','msi-source.json','desktop-basic.json','reference.json')
            $extra += 'desktop-locales-basic.json','desktop-uia-basic.json'
            $hasOwner = $null -ne $zip.GetEntry('msi-owner.json')
            if ($hasOwner) { $extra += 'msi-owner.json' }
            foreach ($name in $extra) { Copy-MrFixtureEntry $zip $name (Join-Path $package $name) }
        } finally { $zip.Dispose() }
        $verify.Hosted = $true
        $result = & $validator @verify
        if ($result.MsiSha256 -cne (Get-FileHash "$package/$base-unsigned.msi").Hash.ToLowerInvariant() -or
            $result.RecipeSha256 -cne (Get-FileHash "$package/$base-msi-source.zip").Hash.ToLowerInvariant()) {
            throw 'Invalid hosted pins'
        }
        Write-Output "PASS $arch hosted package and receipts"
        $success = if ($hasOwner) { 'msi-owner.json' } else { 'msi-basic.json' }
        Assert-MrPinsRejected $success '"upgraded":\s*true' '"upgraded":false' 'MSI acceptance'
        Assert-MrPinsRejected $success '"downgradeRejected":\s*true' '"downgradeRejected":false' 'MSI acceptance'
        Assert-MrPinsRejected $success '"removed":\s*true' '"removed":false' 'MSI acceptance'
        Assert-MrPinsRejected $success '"forcedStop":\s*false' '"forcedStop":true' 'MSI acceptance'
        Assert-MrPinsRejected $success '"exit_x":\s*0' '"exit_x":"0"' 'MSI acceptance'
        Assert-MrPinsRejected $success '"osBuild":\s*\d+' '"osBuild":12345' 'MSI acceptance'
        Assert-MrPinsRejected $success '"productCode":\s*"[^"]+"' '"productCode":"{00000000-0000-0000-0000-000000000000}"' 'MSI acceptance'
        Assert-MrPinsRejected $success '"imageSha256":\s*"[0-9a-f]+"' ('"imageSha256":"' + $pins.cliSha256 + '"') 'imageSha256'
        Assert-MrPinsRejected $success '"passed":\s*true' '"passed":false,"passed":true' 'Duplicate'
        Assert-MrPinsRejected 'desktop-basic.json' '"elevated":\s*false' '"elevated":true' 'standard-user'
        Assert-MrPinsRejected 'reference.json' '"commit":\s*"[0-9a-f]+"' ('"commit":"' + ('0' * 40) + '"') 'reference'
        Assert-MrPinsRejected 'msi-owner.json' '' '' 'owner'
        if ($hasOwner) {
            Assert-MrPinsRejected 'msi-basic.json' '"exit_i":\s*1625' '"exit_i":0' 'MSI acceptance'
        }
        Assert-MrPinsRejected 'msi-source.json' '"reproduced":\s*true' '"reproduced":false' 'MSI reproduction'
        Assert-MrPinsRejected 'desktop-uia-basic.json' '"offscreen":\s*false' '"offscreen":true' 'UIA'
        Assert-MrPinsRejected 'desktop-uia-basic.json' '"value":\s*"84"' '"value":"85"' 'UIA'
        Assert-MrPinsRejected 'desktop-uia-basic.json' '"catalogSha256":\s*"[A-Fa-f0-9]+"' ('"catalogSha256":"' + $pins.guiSha256 + '"') 'UIA'
        Assert-MrPinsRejected 'desktop-locales-basic.json' '"failedFields":\s*\[\]' '"failedFields":["saved"]' 'locale'
        Assert-MrPinsRejected 'desktop-locales-basic.json' '"elevate":\s*"[^"]+"' '"elevate":"stale"' 'locale'
        $null = & $validator @verify
    }
} finally {
    if ((Get-MrCanonicalPath $root) -ceq $root -and (Test-MrChildPath $root $temp) -and
        (Split-Path -Leaf $root) -cmatch '^mr-ci-pins-[a-f0-9]{32}$') {
        Remove-Item -LiteralPath $root -Recurse -Force
    }
}
