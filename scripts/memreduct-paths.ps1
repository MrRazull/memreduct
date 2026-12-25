function Get-MrCanonicalPath {
    param([Parameter(Mandatory)][string]$Path)

    $full = [IO.Path]::GetFullPath($Path, (Get-Location).ProviderPath)
    $root = [IO.Path]::GetPathRoot($full)
    $current = $root
    foreach ($segment in ($full.Substring($root.Length) -split '[\\/]')) {
        if ($segment.Length -eq 0) { continue }
        $current = Join-Path $current $segment
        $item = Get-Item -LiteralPath $current -Force -ErrorAction SilentlyContinue
        if ($null -ne $item -and ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            $target = $item.ResolveLinkTarget($true)
            if ($null -eq $target -or -not $target.Exists) {
                throw "Cannot resolve reparse point: $current"
            }
            $current = [IO.Path]::GetFullPath($target.FullName)
        }
    }
    return $current
}

function Test-MrChildPath {
    param([Parameter(Mandatory)][string]$Path, [Parameter(Mandatory)][string]$Root)

    $prefix = $Root.TrimEnd('\', '/') + [IO.Path]::DirectorySeparatorChar
    return $Path.StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase)
}
