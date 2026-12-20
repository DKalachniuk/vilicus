# Build the desktop binary with neutral Rust source paths, or check an existing binary.
# With no -Target, Cargo builds for the native host. The only output is the checked path.
[CmdletBinding(DefaultParameterSetName='Build')]
param(
    [Parameter(ParameterSetName='Build')][string]$Target,
    [Parameter(Mandatory, ParameterSetName='Check')][string]$Check
)
$ErrorActionPreference = 'Stop'
$checkPath = if ($Check) { (Resolve-Path -LiteralPath $Check).Path }
$root = Split-Path -Parent $PSScriptRoot
$profileDir = [Environment]::GetFolderPath('UserProfile')
$cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $profileDir '.cargo' }
$rustupHome = if ($env:RUSTUP_HOME) { $env:RUSTUP_HOME } else { Join-Path $profileDir '.rustup' }

function Assert-ReleasePaths([string]$file, $roots) {
    $bytes = [IO.File]::ReadAllBytes($file)
    if (!$bytes.Length) { throw 'Empty release binary' }
    $text = [Text.Encoding]::Latin1.GetString($bytes)
    # Check both slash styles, including UTF-16LE paths in Windows resources and debug data.
    foreach ($path in $roots) {
        foreach ($separator in '/', '\') {
            $prefix = $path.Replace('\', $separator).Replace('/', $separator).TrimEnd($separator)
            if (!$prefix -or $prefix -match '^[A-Za-z]:$') { continue }
            foreach ($encoding in [Text.Encoding]::UTF8, [Text.Encoding]::Unicode) {
                $needle = [Text.Encoding]::Latin1.GetString($encoding.GetBytes($prefix + $separator))
                if ($text.Contains($needle, [StringComparison]::OrdinalIgnoreCase)) {
                    throw "Release path check failed for $(Split-Path -Leaf $file): embedded build directory"
                }
            }
        }
    }
    # Also catch a different builder's home directory when checking an older download.
    # LLVM-MinGW's prebuilt ARM64 unwinder embeds this public CI filename. Ignore only
    # the complete NUL-terminated filename, after checking this builder's actual roots.
    $upstreamFile = '/home/runner/work/llvm-mingw/llvm-mingw/llvm-project/libunwind/src/Registers.hpp'
    $text = $text.Replace($upstreamFile + [char]0, [string][char]0)
    $homePattern = '(?i)(?:[a-z]:[\\/]users[\\/]|/(?:home|Users)/)[^\\/\x00-\x1f]{1,128}[\\/]'
    if ($text -match $homePattern) { throw 'Release path check failed: embedded user profile' }
    foreach ($hint in '\Users\', '/Users/', '/home/') {
        $wideHint = [Text.Encoding]::Latin1.GetString([Text.Encoding]::Unicode.GetBytes($hint))
        if ($text.Contains($wideHint, [StringComparison]::OrdinalIgnoreCase)) {
            # Embedded strings are not necessarily aligned on a two-byte boundary.
            foreach ($offset in 0, 1) {
                if ([Text.Encoding]::Unicode.GetString($bytes, $offset, $bytes.Length - $offset) -match $homePattern) {
                    throw 'Release path check failed: embedded UTF-16 user profile'
                }
            }
            break
        }
    }
}

$savedFlags = $env:CARGO_ENCODED_RUSTFLAGS
Push-Location $root
try {
    $roots = [ordered]@{}
    foreach ($entry in @(
        @($profileDir, '/build/profile'), @($cargoHome, '/build/cargo'),
        @($rustupHome, '/build/rustup'), @($root, '/build/vilicus')
    )) { $roots[[IO.Path]::GetFullPath($entry[0])] = $entry[1] }
    if ($env:CARGO_TARGET_DIR) { $roots[[IO.Path]::GetFullPath($env:CARGO_TARGET_DIR)] = '/build/target' }

    if ($checkPath) {
        $file = $checkPath
    } else {
        $metadata = cargo metadata --format-version 1 --no-deps --locked
        if ($LASTEXITCODE) { throw 'cargo metadata failed' }
        $targetDir = ($metadata | ConvertFrom-Json).target_directory
        $roots[$targetDir] = '/build/target'
        $flags = @()
        if ($savedFlags) { $flags += $savedFlags.Split([char]31) }
        elseif ($env:RUSTFLAGS) { $flags += $env:RUSTFLAGS -split '\s+' | Where-Object { $_ } }
        # rustc applies the last matching prefix. Put nested paths after their parents.
        foreach ($path in $roots.Keys | Sort-Object Length) {
            foreach ($variant in @($path, $path.Replace('\','/')) | Select-Object -Unique) {
                $flags += "--remap-path-prefix=$variant=$($roots[$path])"
            }
        }
        $flags += '-Cstrip=symbols'
        $env:CARGO_ENCODED_RUSTFLAGS = $flags -join [char]31
        $targetArgs = @()
        if ($Target) { $targetArgs = @('--target', $Target) }
        $file = cargo build --locked --release -p vilicus --bin vilicus @targetArgs --message-format=json-render-diagnostics |
            ForEach-Object {
                $message = $_ | ConvertFrom-Json
                if ($message.reason -eq 'compiler-artifact' -and $message.target.name -eq 'vilicus' -and $message.executable) {
                    $message.executable
                }
            }
        if ($LASTEXITCODE) { throw 'Release build failed' }
        if (@($file).Count -ne 1 -or !$file) { throw 'Cargo did not report the Vilicus executable' }
    }
    Assert-ReleasePaths $file $roots.Keys
    $file
} finally {
    [Environment]::SetEnvironmentVariable('CARGO_ENCODED_RUSTFLAGS', $savedFlags, 'Process')
    Pop-Location
}
