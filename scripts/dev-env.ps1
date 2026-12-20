$env:Path = "$env:USERPROFILE\.cargo\bin;$env:Path"
if ($env:PROCESSOR_ARCHITECTURE -eq 'ARM64') {
    $env:RUSTUP_TOOLCHAIN = 'stable-aarch64-pc-windows-gnullvm'
    $bin = Get-ChildItem "$env:LOCALAPPDATA\Microsoft\WinGet\Packages\MartinStorsjo.LLVM-MinGW.UCRT_*\llvm-mingw-*-ucrt-aarch64\bin" -ErrorAction SilentlyContinue | Select-Object -First 1
} else {
    $bin = Get-ChildItem "$env:LOCALAPPDATA\Microsoft\WinGet\Packages\BrechtSanders.WinLibs.POSIX.MSVCRT_*\mingw64\bin" -ErrorAction SilentlyContinue | Select-Object -First 1
}
if ($bin) { $env:Path = "$($bin.FullName);$env:Path" }
Remove-Item Env:NO_COLOR -ErrorAction SilentlyContinue
