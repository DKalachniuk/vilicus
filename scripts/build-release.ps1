# Builds release executables into dist\<arch>\ (arm64 and, on an ARM64 machine, also x64).
# Run from anywhere: .\scripts\build-release.ps1 [-Publish [-SigningKeyFile FILE]]
# Every build is stamped with a build id (UTC time + commit, "-dirty" for uncommitted changes),
# the same for both processor types. -Publish requires a clean tree and marks a build as
# published. Automatic updates also require publishing the signed assets on GitHub Releases.
# After each copy into dist it checks the exe's PE machine and that its bytes carry the build
# stamp "VILICUS-STAMP-v1|<id>|1|END" with -Publish, "...|0|END" without (a byte scan, no
# process start), and throws otherwise.
# -Publish also signs a release manifest (vilicus-release.json, see docs\signed-updates.md) for
# the built exes with the publisher's secret key, from -SigningKeyFile or the environment variable
# VILICUS_SIGNING_KEY, and puts a copy next to each exe: a helper only installs a build whose
# manifest is signed by a key in crates\release\publisher-keys.txt. It throws before building
# when there is no key, and after signing when that key is not one the build trusts.
# Leaves the caller's environment variables and current directory as they were.
param([switch]$Publish, [string]$SigningKeyFile)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot

$x64Target = 'x86_64-pc-windows-gnullvm'
$machines = @{ arm64 = 0xAA64; x64 = 0x8664 }
$linkerVar = 'CARGO_TARGET_X86_64_PC_WINDOWS_GNULLVM_LINKER'

function Invoke-Native([string]$what, [scriptblock]$cmd) {
    & $cmd
    if ($LASTEXITCODE -ne 0) { throw "$what failed (exit code $LASTEXITCODE)" }
}

# The PE header's Machine field: 0xAA64 = ARM64, 0x8664 = x64.
function Get-PeMachine([string]$path) {
    $bytes = [System.IO.File]::ReadAllBytes((Resolve-Path $path))
    $pe = [BitConverter]::ToInt32($bytes, 0x3C)
    [BitConverter]::ToUInt16($bytes, $pe + 4)
}

# Throws unless the exe's PE machine is the one the folder name promises.
function Assert-PeMachine([string]$path, [int]$expected) {
    $actual = Get-PeMachine $path
    if ($actual -ne $expected) {
        throw ('{0}: PE machine 0x{1:X4}, expected 0x{2:X4}' -f $path, $actual, $expected)
    }
    '{0,-32} PE machine 0x{1:X4}' -f $path, $actual
}

# Throws unless the exe's bytes carry the build stamp for $buildId with the published flag of
# this run (the stamp is a text literal, "VILICUS-STAMP-v1|<id>|<0|1>|END", that only stays
# linked while the build id is read at run time).
function Assert-BuildStamp([string]$path, [string]$buildId, [bool]$published) {
    $flag = if ($published) { '1' } else { '0' }
    $needle = "VILICUS-STAMP-v1|$buildId|$flag|END"
    $text = [System.Text.Encoding]::Latin1.GetString([System.IO.File]::ReadAllBytes((Resolve-Path $path)))
    if ($text.IndexOf($needle, [StringComparison]::Ordinal) -lt 0) {
        $what = if ($published) { 'a published' } else { 'an unpublished' }
        throw "$path is not $what build $buildId (no stamp $needle)"
    }
}

# Makes room for a new vilicus.exe in $dist. Session hosts and the background part run from it
# and lock it: a locked copy is renamed aside (vilicus-old-<time>.exe) instead of deleted, and
# every old copy nothing runs from any more is deleted.
function Clear-Exe([string]$dist) {
    $exe = "$dist\vilicus.exe"
    if (Test-Path $exe) {
        try {
            Remove-Item -Force $exe -ErrorAction Stop
        } catch {
            $old = 'vilicus-old-{0}.exe' -f (Get-Date -Format 'yyyyMMdd-HHmmss')
            Rename-Item $exe $old -ErrorAction Stop
            "{0,-32} in use, renamed to {1}" -f $exe, $old
        }
    }
    Get-ChildItem $dist -Filter 'vilicus-old-*.exe' -ErrorAction SilentlyContinue | ForEach-Object {
        Remove-Item -Force $_.FullName -ErrorAction SilentlyContinue # in use: next time
    }
}

# Builds for one target (empty = the native one) and copies the exe to dist\<name>\.
function Build-Target([string]$target, [string]$name) {
    $binary = & "$PSScriptRoot\release-binary.ps1" -Target $target
    $dist = "dist\$name"
    [void](Assert-PeMachine $binary $machines[$name])
    Assert-BuildStamp $binary $buildId $Publish.IsPresent
    New-Item -ItemType Directory -Force $dist | Out-Null
    Clear-Exe $dist
    # A manifest of an earlier build; -Publish writes the new one after every build.
    Remove-Item "$dist\vilicus-release.json" -Force -ErrorAction SilentlyContinue
    foreach ($exe in 'vilicus.exe') {
        Copy-Item $binary "$dist\$exe" -Force
        Assert-PeMachine "$dist\$exe" $machines[$name]
        Assert-BuildStamp "$dist\$exe" $buildId $Publish.IsPresent
    }
    Copy-Item "$root\LICENSE" $dist -Force
    Copy-Item "$root\assets\fonts\Cascadia-LICENSE.txt" $dist -Force
    Copy-Item "$root\crates\web\static\vendor\LICENSE" "$dist\xterm-LICENSE.txt" -Force
}

# Builds the signing tool and returns its path.
function Build-Signer {
    $file = cargo build --locked -p vilicus-release --message-format=json-render-diagnostics |
        ForEach-Object { $_ | ConvertFrom-Json } |
        Where-Object { $_.reason -eq 'compiler-artifact' -and $_.target.name -eq 'vilicus-release' -and $_.executable } |
        ForEach-Object executable
    if ($LASTEXITCODE) { throw 'building vilicus-release failed' }
    if (@($file).Count -ne 1) { throw 'Cargo did not report the vilicus-release executable' }
    $file
}

# Environment this script touches (directly or through dev-env.ps1), restored at the end.
$saved = @{}
foreach ($n in 'Path', 'RUSTUP_TOOLCHAIN', 'NO_COLOR', 'VILICUS_BUILD', 'VILICUS_PUBLISHED', 'VILICUS_SIGNING_KEY', $linkerVar) {
    $saved[$n] = [Environment]::GetEnvironmentVariable($n, 'Process')
}
Push-Location $root
try {
    # Out of the environment while anything is built: a build runs code of every dependency.
    $signingKey = $env:VILICUS_SIGNING_KEY
    Remove-Item Env:VILICUS_SIGNING_KEY -ErrorAction SilentlyContinue
    $os = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture
    $proc = [System.Runtime.InteropServices.RuntimeInformation]::ProcessArchitecture
    if ($os -ne $proc) {
        throw "This PowerShell runs as $proc on a $os PC (emulated), so it would build the wrong architecture. Run it from a native $os PowerShell."
    }
    # The build id, the same for every processor type of this run. A dirty tree is refused for
    # -Publish here, before any build starts.
    $commit = git rev-parse --short=7 HEAD
    if ($LASTEXITCODE -ne 0) { throw 'git rev-parse failed' }
    $dirty = [bool](git status --porcelain)
    if ($LASTEXITCODE -ne 0) { throw 'git status failed' }
    if ($Publish -and $dirty) { throw '-Publish needs a clean tree: commit or stash first' }
    if ($Publish) {
        if ($SigningKeyFile) {
            if (-not (Test-Path -LiteralPath $SigningKeyFile -PathType Leaf)) { throw "No signing key at $SigningKeyFile" }
            $SigningKeyFile = (Resolve-Path -LiteralPath $SigningKeyFile).Path
        } elseif (-not $signingKey) {
            throw '-Publish signs the release manifest: give -SigningKeyFile or set VILICUS_SIGNING_KEY (docs\signed-updates.md)'
        }
    } elseif ($SigningKeyFile) {
        throw '-SigningKeyFile only goes with -Publish'
    }
    $stamp = (Get-Date).ToUniversalTime().ToString('yyyyMMddTHHmmssZ')
    $buildId = "$stamp-$commit" + $(if ($dirty) { '-dirty' } else { '' })
    $env:VILICUS_BUILD = $buildId
    if ($Publish) { $env:VILICUS_PUBLISHED = '1' } else { Remove-Item Env:VILICUS_PUBLISHED -ErrorAction SilentlyContinue }
    'build {0} ({1})' -f $buildId, $(if ($Publish) { 'published' } else { 'not published' })

    $arm = $os -eq [System.Runtime.InteropServices.Architecture]::Arm64
    if (-not $arm -and $os -ne [System.Runtime.InteropServices.Architecture]::X64) {
        throw "Unsupported architecture: $os"
    }

    . "$PSScriptRoot\dev-env.ps1"
    if ($arm) {
        Invoke-Native 'rustup target add' { rustup target add $x64Target --toolchain $env:RUSTUP_TOOLCHAIN }
        # The cross build links with LLVM-MinGW's x64 clang (on PATH via dev-env.ps1).
        $env:CARGO_TARGET_X86_64_PC_WINDOWS_GNULLVM_LINKER = 'x86_64-w64-mingw32-clang'
        Build-Target '' 'arm64'
        Build-Target $x64Target 'x64'
        $built = 'arm64', 'x64'
    } else {
        Build-Target '' 'x64'
        $built = @('x64')
    }

    if ($Publish) {
        # One manifest names every exe of this build; each dist folder gets a copy.
        $manifest = 'dist\vilicus-release.json'
        $files = foreach ($name in $built) { '--file'; "windows/$name=dist\$name\vilicus.exe" }
        $keyArgs = @(if ($SigningKeyFile) { '--key-file', $SigningKeyFile })
        $signer = Build-Signer
        # Only the signing tool sees the key.
        if (-not $SigningKeyFile) { $env:VILICUS_SIGNING_KEY = $signingKey }
        try {
            Invoke-Native 'signing the release manifest' {
                & $signer sign --build $buildId --out $manifest @keyArgs @files
            }
        } finally {
            Remove-Item Env:VILICUS_SIGNING_KEY -ErrorAction SilentlyContinue
        }
        # Checked against the publisher keys compiled into the build: a key that isn't one of
        # them signs a build nobody takes.
        Invoke-Native 'checking the release manifest against crates\release\publisher-keys.txt' {
            & $signer verify $manifest @files
        }
        foreach ($name in $built) { Copy-Item $manifest "dist\$name\vilicus-release.json" -Force }
        Remove-Item $manifest
    }
} finally {
    foreach ($n in $saved.Keys) {
        if ($null -eq $saved[$n]) {
            Remove-Item "Env:$n" -ErrorAction SilentlyContinue
        } else {
            [Environment]::SetEnvironmentVariable($n, $saved[$n], 'Process')
        }
    }
    Pop-Location
}
