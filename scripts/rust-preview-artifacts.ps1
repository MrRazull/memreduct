function Get-MrRustTarget {
    param([Parameter(Mandatory)][ValidateSet('x64', 'arm64')][string]$Architecture)

    if ($Architecture -eq 'arm64') { return 'aarch64-pc-windows-msvc' }
    return 'x86_64-pc-windows-msvc'
}

function Get-MrRustVersion {
    param([Parameter(Mandatory)][string]$RepoRoot)

    $manifest = Get-Content -LiteralPath (Join-Path $RepoRoot 'rust\Cargo.toml') -Raw
    $match = [regex]::Match($manifest, '(?m)^version\s*=\s*"([^"\r\n]+)"')
    if (-not $match.Success) { throw 'Cannot read the Rust preview version from Cargo.toml' }
    return $match.Groups[1].Value
}

function Get-MrSha256 {
    param([Parameter(Mandatory)][string]$Path)

    return (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
}

function Get-MrRustSourceFiles {
    @('LICENSE', 'bin/memreduct.lng', 'rust/Cargo.toml', 'rust/Cargo.lock',
        'rust/build.rs', 'rust/rust-toolchain.toml', 'scripts/build-rust.ps1',
        'scripts/rust-env.ps1', 'scripts/rust-preview-artifacts.ps1', 'scripts/memreduct-paths.ps1',
        'scripts/package-rust-preview.ps1')
}

function Get-MrRustSources {
    param([Parameter(Mandatory)][string]$RepoRoot)

    $paths = @(Get-MrRustSourceFiles)
    foreach ($folder in @('rust/src', 'rust/resources')) {
        $paths += Get-ChildItem -LiteralPath (Join-Path $RepoRoot $folder) -Recurse -File | ForEach-Object {
            [IO.Path]::GetRelativePath($RepoRoot, $_.FullName).Replace('\', '/')
        }
    }

    [string[]]$paths = $paths
    [Array]::Sort($paths, [StringComparer]::Ordinal)
    foreach ($path in $paths) {
        $file = Get-Item -LiteralPath (Join-Path $RepoRoot $path) -Force
        if ($file.PSIsContainer -or ($file.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            throw "Expected a regular Rust source file: $path"
        }
        [pscustomobject]@{ path = $path; sha256 = Get-MrSha256 $file.FullName }
    }
}

function Get-MrSourceHash {
    param([Parameter(Mandatory)][object[]]$Files)

    $lines = $Files | ForEach-Object { "$($_.sha256) *$($_.path)" }
    $bytes = [Text.Encoding]::UTF8.GetBytes($lines -join "`n")
    $stream = [IO.MemoryStream]::new($bytes)
    try { return (Get-FileHash -InputStream $stream -Algorithm SHA256).Hash.ToLowerInvariant() }
    finally { $stream.Dispose() }
}

function Get-MrPeHeader {
    param([Parameter(Mandatory)][string]$Path)

    $stream = [IO.File]::OpenRead($Path)
    try {
        $reader = [System.Reflection.PortableExecutable.PEReader]::new($stream)
        try {
            $headers = $reader.PEHeaders
            $pe = $headers.PEHeader
            if ($null -eq $pe -or $pe.Magic -ne 'PE32Plus' -or -not $headers.IsExe) {
                throw "Expected a PE32+ executable: $Path"
            }
            return [pscustomobject]@{
                architecture = switch ($headers.CoffHeader.Machine) {
                    'Amd64' { 'x64' }
                    'Arm64' { 'arm64' }
                    default { throw "Unsupported PE machine $($headers.CoffHeader.Machine): $Path" }
                }
                machine = ('0x{0:X4}' -f [int]$headers.CoffHeader.Machine)
                subsystem = [string]$pe.Subsystem
                aslr = ($pe.DllCharacteristics.HasFlag([System.Reflection.PortableExecutable.DllCharacteristics]::DynamicBase) -and
                    $pe.DllCharacteristics.HasFlag([System.Reflection.PortableExecutable.DllCharacteristics]::HighEntropyVirtualAddressSpace))
                dep = $pe.DllCharacteristics.HasFlag([System.Reflection.PortableExecutable.DllCharacteristics]::NxCompatible)
                cfg = $pe.DllCharacteristics.HasFlag([System.Reflection.PortableExecutable.DllCharacteristics]::ControlFlowGuard)
                resources = ($pe.ResourceTableDirectory.Size -gt 0 -and $headers.SectionHeaders.Name -ccontains '.rsrc')
            }
        }
        finally { $reader.Dispose() }
    }
    finally { $stream.Dispose() }
}
