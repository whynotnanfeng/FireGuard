param(
    [ValidateSet("build", "test", "run", "release", "check")]
    [string]$Action = "build"
)

$ErrorActionPreference = "Stop"
$toolchain = Join-Path $env:USERPROFILE ".rustup\toolchains\stable-x86_64-pc-windows-gnu"
$root = $PSScriptRoot
$manifest = Join-Path $root "Cargo.toml"

if (Test-Path (Join-Path $toolchain "bin\rustc.exe")) {
    # The GNU target needs dlltool/as from the bundled binutils when building windows-sys.
    # MinGW-w64 provides gcc for C dependencies (sqlite, ring, ...).
    $cargoBin = Join-Path $env:USERPROFILE ".cargo\bin"
    $mingw = "C:\Users\$env:USERNAME\.mingw64\mingw64\bin"
    $extraPath = "$cargoBin;$toolchain\bin"
    if (Test-Path (Join-Path $mingw "gcc.exe")) {
        $extraPath = "$mingw;$extraPath"
    }
    $env:PATH = "$extraPath;$env:PATH"
    $env:RUSTC = Join-Path $toolchain "bin\rustc.exe"
    $cargo = Join-Path $toolchain "bin\cargo.exe"
} else {
    # CI / 其他机器没有本地 GNU 工具链时，退回 PATH 里的 cargo（通常是 MSVC stable）。
    $cargo = "cargo"
}

# cargo 把编译进度写到 stderr。PowerShell 5 在 $ErrorActionPreference="Stop" 下会把
# 重定向进来的 stderr 当成 NativeCommandError 直接终止脚本，而实际编译仍在正常进行。
# 因此调用期间临时切到 Continue，把两条流合并后逐行输出，并原样透传退出码。
function Invoke-Cargo {
    param([string[]]$CargoArgs)
    $previous = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    & $cargo @CargoArgs 2>&1 | ForEach-Object { Write-Host $_ }
    $code = $LASTEXITCODE
    $ErrorActionPreference = $previous
    return $code
}

$code = switch ($Action) {
    "build" { Invoke-Cargo @("build", "--manifest-path", $manifest) }
    "release" { Invoke-Cargo @("build", "--release", "--manifest-path", $manifest) }
    "test" { Invoke-Cargo @("test", "--manifest-path", $manifest) }
    "check" { Invoke-Cargo @("check", "--manifest-path", $manifest) }
    "run" { Invoke-Cargo @("run", "--manifest-path", $manifest) }
}
exit $code
