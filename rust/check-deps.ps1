# 分层依赖门禁（G1）：纯领域层不得依赖任何框架、数据库或推理运行时。
# 用法：powershell -ExecutionPolicy Bypass -File rust\check-deps.ps1
#
# 规则依据见 docs/development/development-plan.md 3.3 / 3.4。
# 只看直接依赖（cargo tree --depth 1）：传递依赖（如 reqwest 带入 hyper）不参与分层判定。
# Linux 等价实现见 rust/check-deps.sh。
$ErrorActionPreference = "Stop"
$root = $PSScriptRoot
$manifest = Join-Path $root "Cargo.toml"
$cratesRoot = Join-Path $root "crates"
$toolchain = Join-Path $env:USERPROFILE ".rustup\toolchains\stable-x86_64-pc-windows-gnu"

if (Test-Path (Join-Path $toolchain "bin\cargo.exe")) {
    $cargoBin = Join-Path $env:USERPROFILE ".cargo\bin"
    $mingw = "C:\Users\$env:USERNAME\.mingw64\mingw64\bin"
    $extraPath = "$cargoBin;$toolchain\bin"
    if (Test-Path (Join-Path $mingw "gcc.exe")) { $extraPath = "$mingw;$extraPath" }
    $env:PATH = "$extraPath;$env:PATH"
    $env:RUSTC = Join-Path $toolchain "bin\rustc.exe"
    $cargo = Join-Path $toolchain "bin\cargo.exe"
} else {
    $cargo = "cargo"
}

$script:g1Warnings = 0

function Get-DependencyNames([string]$package) {
    # 只看直接依赖：分层规则约束的是本 crate 的直接引用，
    # 传递依赖不应被误判为违反分层。
    $LASTEXITCODE = 0
    $tree = & $cargo tree --manifest-path $manifest -p $package --edges normal --depth 1 --prefix none --color never
    if ($LASTEXITCODE -ne 0) { throw "cargo tree -p $package 失败" }
    return @($tree |
        Where-Object { $_ -match '^\S' } |
        ForEach-Object { ($_ -split ' ')[0] } |
        Where-Object { $_ -and $_ -ne $package } |
        Sort-Object -Unique)
}

function Assert-NoForbidden([string]$package, [string[]]$forbidden) {
    $deps = Get-DependencyNames $package
    $bad = $deps | Where-Object { $forbidden -contains $_ }
    if ($bad) {
        throw "$package 依赖了禁止的 crate: $($bad -join ', ')"
    }
    Write-Host "G1 OK: $package 依赖 = $($deps -join ', ')" -ForegroundColor Green
}

function Get-SourceMatches([string]$crateName, [string]$pattern) {
    # 源码级检查：返回 crate 目录下所有匹配的行（用于仓库外的越界调用检测）。
    $crateDir = Join-Path $cratesRoot $crateName
    if (-not (Test-Path $crateDir)) { return @() }
    return @(Get-ChildItem -Path $crateDir -Recurse -Filter *.rs -File |
        Select-String -Pattern $pattern)
}

# fg-domain：禁止框架、数据库、推理运行时与网络库（直接依赖）。
$domainForbidden = @("axum", "tokio", "sqlx", "ort", "reqwest", "tower", "tower-http", "hyper", "sqlx-core")
Assert-NoForbidden "fg-domain" $domainForbidden

# fg-contracts：允许序列化/哈希，但仍然禁止 HTTP/DB/推理框架。
$contractForbidden = @("axum", "sqlx", "ort", "reqwest", "tower-http", "hyper")
Assert-NoForbidden "fg-contracts" $contractForbidden

# fg-infer：算法内核不得联网、不得依赖 HTTP/DB。
# 远程模型服务只能走独立的 fg-remote-infer（见下方规则），fg-infer 禁止 reqwest 保持不变。
$inferForbidden = @("axum", "sqlx", "reqwest", "tower-http", "hyper")
Assert-NoForbidden "fg-infer" $inferForbidden

# fg-media：媒体解析/标注/子进程编排；允许 HTTP 客户端（MediaMTX/ONVIF），
# 但不得依赖服务框架或数据库。
$mediaForbidden = @("axum", "sqlx", "tower-http", "tower")
Assert-NoForbidden "fg-media" $mediaForbidden

# fg-store：只做持久化，不得依赖 HTTP/推理/媒体编排。
$storeForbidden = @("axum", "tower-http", "tower", "reqwest", "ort", "fg-infer", "fg-media")
Assert-NoForbidden "fg-store" $storeForbidden

# fg-platform：最底层平台适配，禁止引入业务/框架依赖，保持可在任意 profile 复用。
$platformForbidden = @("axum", "sqlx", "ort", "reqwest", "tower", "tower-http", "hyper", "tokio", "fg-domain", "fg-contracts", "fg-store", "fg-app", "fg-infer", "fg-media", "fg-server")
Assert-NoForbidden "fg-platform" $platformForbidden

# fg-app：应用编排层不得依赖 HTTP/服务框架。
$appForbidden = @("axum", "tower-http", "tower", "reqwest", "hyper")
Assert-NoForbidden "fg-app" $appForbidden

# fg-infra：中心版基础设施适配器；允许 sqlx/redis/aws-sdk，但不得反向依赖业务编排/服务层。
$infraForbidden = @("axum", "fg-app", "fg-server", "fg-infer", "fg-media")
Assert-NoForbidden "fg-infra" $infraForbidden

# fg-server：接口层不得直接持有推理运行时（推理统一经 fg-infer），也不得引入 Redis。
# 说明（3.4）："禁止依赖 fg-media 内部实现细节" 无法用 cargo tree 自动判定，
# 作为 PR 评审项保留；此处只自动检查可判定的越界直接依赖。
$serverForbidden = @("ort", "redis")
Assert-NoForbidden "fg-server" $serverForbidden

# fg-remote-infer：唯一允许网络客户端（reqwest/hyper）的推理模块。
# crate 尚未创建时规则待命（出现即生效），避免门禁因 cargo tree -p 失败误红。
$remoteManifest = Join-Path $cratesRoot "fg-remote-infer\Cargo.toml"
if (Test-Path $remoteManifest) {
    $remoteForbidden = @("axum", "sqlx", "tower-http", "tower", "fg-store", "fg-media", "fg-app", "fg-server")
    Assert-NoForbidden "fg-remote-infer" $remoteForbidden
} else {
    Write-Host "G1 SKIP: fg-remote-infer 尚未创建（规则已就绪：唯一允许 reqwest/hyper 的推理模块）" -ForegroundColor DarkGray
}

# 所有非持久化 crate（含 fireguardd）的源码不得出现 sqlx:: 或 SQL 字面量。
# SQL 只允许出现在两个持久化适配层：fg-store（SQLite/通用仓储）与 fg-infra
# （PostgreSQL 适配器）；其余层直写 SQL 会绕过分层与可见性过滤。
$sqlTargets = @(
    @{ Name = "fg-app";  Dir = (Join-Path $cratesRoot "fg-app") },
    @{ Name = "fg-server"; Dir = (Join-Path $cratesRoot "fg-server") },
    @{ Name = "fg-infer"; Dir = (Join-Path $cratesRoot "fg-infer") },
    @{ Name = "fg-media"; Dir = (Join-Path $cratesRoot "fg-media") },
    @{ Name = "fg-contracts"; Dir = (Join-Path $cratesRoot "fg-contracts") },
    @{ Name = "fg-domain"; Dir = (Join-Path $cratesRoot "fg-domain") },
    @{ Name = "fg-platform"; Dir = (Join-Path $cratesRoot "fg-platform") },
    @{ Name = "fg-remote-infer"; Dir = (Join-Path $cratesRoot "fg-remote-infer") },
    @{ Name = "fireguardd"; Dir = (Join-Path $root "fireguardd") },
    @{ Name = "fg-platformd"; Dir = (Join-Path $root "fg-platformd") }
)
foreach ($target in $sqlTargets) {
    if (-not (Test-Path $target.Dir)) { continue }
    # 只扫描生产代码：tests/ 下的用例允许直写 SQL（如故意篡改审计行验证检测）。
    $hits = @(Get-ChildItem -Path $target.Dir -Recurse -Filter *.rs -File |
        Where-Object { $_.FullName -notmatch '[\\/]tests[\\/]' } |
        Select-String -CaseSensitive -Pattern 'sqlx::|"\s*(SELECT|INSERT INTO|UPDATE\s+[A-Za-z_]+\s+SET|DELETE FROM)')
    if ($hits.Count -gt 0) {
        foreach ($h in $hits) {
            $rel = $h.Path.Substring($root.Length).TrimStart('\', '/')
            Write-Host "    ${rel}:$($h.LineNumber): $($h.Line.Trim())" -ForegroundColor Yellow
        }
        throw "G1 失败：$($target.Name) 源码出现 SQL/sqlx::（SQL 只允许在 fg-store / fg-infra）"
    }
    Write-Host "G1 OK: $($target.Name) 源码无 SQL/sqlx:: 直接引用" -ForegroundColor Green
}

if ($script:g1Warnings -gt 0) {
    Write-Host "G1 完成：硬规则全部通过，$($script:g1Warnings) 条警告（见上）。" -ForegroundColor Yellow
} else {
    Write-Host "G1 完成：全部规则通过，无警告。" -ForegroundColor Green
}
