# 许可证扫描与 SBOM 生成（M0-05 / P-A11）。
#
# 覆盖：
#   - Rust workspace 依赖：cargo metadata（含传递依赖），按 license 字段分组。
#   - 前端依赖：frontend/package-lock.json（lockfileVersion 3 自带 license 字段）。
#
# 输出：
#   - SBOM（SPDX 2.3 简化结构，packages + relationships 最小合规字段）
#   - Markdown 许可证清单（按许可证分组）
#
# 用法：
#   powershell -ExecutionPolicy Bypass -File tools\license-scan\scan.ps1
#   powershell -ExecutionPolicy Bypass -File tools\license-scan\scan.ps1 -Check
#   powershell -ExecutionPolicy Bypass -File tools\license-scan\scan.ps1 -Offline      # 离线（registry 缓存已就绪）
#   powershell -ExecutionPolicy Bypass -File tools\license-scan\scan.ps1 -MetadataFile <cargo-metadata.json>  # 无 cargo 时读预生成元数据
#   powershell -ExecutionPolicy Bypass -File tools\license-scan\scan.ps1 -OutFile my-sbom.json -MarkdownFile my.md
#
# 退出码：0 成功；1 工具/文件缺失；2 -Check 发现与基线差异。
param(
    [string]$OutFile,
    [string]$MarkdownFile,
    [string]$MetadataFile,
    [switch]$Check,
    [switch]$Offline
)

$ErrorActionPreference = "Stop"

$scriptDir = $PSScriptRoot
# 逐级取父目录，避免在 Linux 上把 "..\.." 当成字面量。
$repoRoot = Split-Path -Parent (Split-Path -Parent $scriptDir)
if (-not $OutFile) { $OutFile = [System.IO.Path]::Combine($repoRoot, "SBOM.json") }
if (-not $MarkdownFile) { $MarkdownFile = [System.IO.Path]::Combine($scriptDir, "out", "THIRD_PARTY_LICENSES.generated.md") }

# 允许通过环境变量在无网 CI 中强制离线。
if ($env:LICENSE_SCAN_OFFLINE -eq "1") { $Offline = $true }

function Fail([string]$message) {
    Write-Host "ERROR: $message" -ForegroundColor Red
    exit 1
}

function Resolve-Cargo {
    $cmd = Get-Command cargo -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }
    $toolchain = Join-Path $env:USERPROFILE ".rustup\toolchains\stable-x86_64-pc-windows-gnu"
    $exe = Join-Path $toolchain "bin\cargo.exe"
    if (Test-Path $exe) { return $exe }
    Fail "未找到 cargo（PATH 与 rustup toolchain 均不可用）。请安装 Rust 1.92+ 后重试。"
}

function New-SpdxId([string]$ecosystem, [string]$name, [string]$version) {
    $raw = "$ecosystem-$name-$version"
    $safe = [regex]::Replace($raw, '[^A-Za-z0-9.\-]', '-')
    return "SPDXRef-Package-$safe"
}

function Read-FrontendPackages([string]$lockPath) {
    if (-not (Test-Path $lockPath)) {
        Write-Host "WARN: 未找到 $lockPath，前端依赖将从 SBOM 中排除（口径见 README）。" -ForegroundColor Yellow
        return @()
    }
    $result = New-Object System.Collections.Generic.List[object]

    if ($PSVersionTable.PSEdition -eq "Core") {
        # package-lock 的 packages 含空字符串键（根包），ConvertFrom-Json 默认拒绝，
        # 必须用 -AsHashtable（PowerShell 6+ 支持）。
        $lock = Get-Content $lockPath -Raw -Encoding UTF8 | ConvertFrom-Json -AsHashtable
        $packages = $lock["packages"]
        if ($null -eq $packages) { Fail "package-lock.json 缺少 packages 字段（需要 lockfileVersion 3）。" }
        foreach ($entry in $packages.GetEnumerator()) {
            $key = [string]$entry.Key
            if ($key -eq "") { continue }  # 根包
            $meta = $entry.Value
            if (-not $meta["version"]) { continue }  # 目录型条目（如 link）
            $license = if ($meta["license"]) { [string]$meta["license"] } else { "NOASSERTION" }
            $result.Add([pscustomobject]@{
                Ecosystem = "npm"
                Name      = ($key -replace '^.*node_modules/', '')
                Version   = [string]$meta["version"]
                License   = $license
            })
        }
    } else {
        # PowerShell 5 的 ConvertFrom-Json 在 package-lock 上会失败（含特殊键），
        # 改用 .NET 的 JavaScriptSerializer，行为稳定。
        Add-Type -AssemblyName System.Web.Extensions
        $ser = New-Object System.Web.Script.Serialization.JavaScriptSerializer
        $ser.MaxJsonLength = 128MB
        $lock = $ser.DeserializeObject((Get-Content $lockPath -Raw -Encoding UTF8))
        $packages = $lock["packages"]
        if ($null -eq $packages) { Fail "package-lock.json 缺少 packages 字段（需要 lockfileVersion 3）。" }
        foreach ($entry in $packages.GetEnumerator()) {
            $key = [string]$entry.Key
            if ($key -eq "") { continue }
            $meta = $entry.Value
            if (-not $meta["version"]) { continue }
            $license = if ($meta["license"]) { [string]$meta["license"] } else { "NOASSERTION" }
            $result.Add([pscustomobject]@{
                Ecosystem = "npm"
                Name      = ($key -replace '^.*node_modules/', '')
                Version   = [string]$meta["version"]
                License   = $license
            })
        }
    }
    return $result.ToArray()
}

function New-Markdown([object[]]$packages) {
    $sb = New-Object System.Text.StringBuilder
    [void]$sb.AppendLine("# 生成式许可证清单（自动产出，勿手改）")
    [void]$sb.AppendLine("")
    [void]$sb.AppendLine("> 由 ``tools/license-scan/scan.ps1`` 生成。Rust 覆盖整个 workspace 的传递依赖；")
    [void]$sb.AppendLine("> 前端覆盖 ``frontend/package-lock.json`` 的全部依赖。手工组件见 ``THIRD_PARTY_LICENSES.md``。")
    [void]$sb.AppendLine("")
    [void]$sb.AppendLine("| 生态 | 包数 |")
    [void]$sb.AppendLine("|---|---|")
    [void]$sb.AppendLine("| Rust | $(($packages | Where-Object { $_.Ecosystem -eq 'rust' }).Count) |")
    [void]$sb.AppendLine("| npm | $(($packages | Where-Object { $_.Ecosystem -eq 'npm' }).Count) |")
    [void]$sb.AppendLine("")

    $groups = $packages | Group-Object License | Sort-Object Name
    foreach ($g in $groups) {
        [void]$sb.AppendLine("## $($g.Name)")
        [void]$sb.AppendLine("")
        [void]$sb.AppendLine("| 包 | 版本 | 生态 |")
        [void]$sb.AppendLine("|---|---|---|")
        foreach ($p in ($g.Group | Sort-Object Name, Version)) {
            [void]$sb.AppendLine("| $($p.Name) | $($p.Version) | $($p.Ecosystem) |")
        }
        [void]$sb.AppendLine("")
    }
    return $sb.ToString()
}

# ---------------------------------------------------------------- Rust 依赖
$manifest = [System.IO.Path]::Combine($repoRoot, "rust", "Cargo.toml")
if (-not (Test-Path $manifest)) { Fail "缺少 $manifest" }

if ($MetadataFile) {
    if (-not (Test-Path $MetadataFile)) { Fail "未找到 -MetadataFile：$MetadataFile" }
    $metaJson = Get-Content $MetadataFile -Raw -Encoding UTF8
    Write-Host "读取预生成 cargo metadata：$MetadataFile" -ForegroundColor Cyan
} else {
    $cargo = Resolve-Cargo
    $metadataArgs = @("metadata", "--format-version", "1", "--manifest-path", $manifest)
    if ($Offline) { $metadataArgs += "--offline" }

    Write-Host "运行 cargo $([string]::Join(' ', $metadataArgs)) ..." -ForegroundColor Cyan
    # 用 Start-Process 分离 stdout/stderr：cargo 的进度信息走 stderr，不能污染 JSON，
    # 也不能在 $ErrorActionPreference=Stop 下被误判为致命错误。
    $argString = 'metadata --format-version 1 --manifest-path "' + $manifest + '"'
    if ($Offline) { $argString += " --offline" }
    $tmpOut = [System.IO.Path]::GetTempFileName()
    $tmpErr = [System.IO.Path]::GetTempFileName()
    try {
        $proc = Start-Process -FilePath $cargo -ArgumentList $argString -NoNewWindow -Wait -PassThru `
            -RedirectStandardOutput $tmpOut -RedirectStandardError $tmpErr
        $metaJson = Get-Content $tmpOut -Raw -Encoding UTF8
        if ($proc.ExitCode -ne 0 -or [string]::IsNullOrWhiteSpace($metaJson)) {
            $errText = Get-Content $tmpErr -Raw -Encoding UTF8
            Fail "cargo metadata 失败（退出码 $($proc.ExitCode)）：$errText"
        }
    } finally {
        if (Test-Path $tmpOut) { [System.IO.File]::Delete($tmpOut) }
        if (Test-Path $tmpErr) { [System.IO.File]::Delete($tmpErr) }
    }
}
try {
    $meta = $metaJson | ConvertFrom-Json
} catch {
    Fail "无法解析 cargo metadata 输出：$($_.Exception.Message)"
}

$members = $meta.workspace_members
$rustPackages = @($meta.packages |
    Where-Object { $members -notcontains $_.id } |
    ForEach-Object {
        [pscustomobject]@{
            Ecosystem = "rust"
            Name      = $_.name
            Version   = $_.version
            License   = if ($_.license) { $_.license } else { "NOASSERTION" }
        }
    })

# ---------------------------------------------------------------- 前端依赖
$frontendPackages = Read-FrontendPackages ([System.IO.Path]::Combine($repoRoot, "frontend", "package-lock.json"))

$all = @($rustPackages) + @($frontendPackages)
$all = $all | Sort-Object Ecosystem, Name, Version

# ---------------------------------------------------------------- -Check 差异
if ($Check) {
    if (-not (Test-Path $OutFile)) {
        Fail "基线 $OutFile 不存在，无法做差异检查。请先不带 -Check 生成基线。"
    }
    $baseline = Get-Content $OutFile -Raw -Encoding UTF8 | ConvertFrom-Json
    $baselineKeys = @($baseline.packages |
        Where-Object { $_.PSObject.Properties.Name -contains 'ecosystem' } |
        ForEach-Object { "$($_.ecosystem)|$($_.name)@$($_.versionInfo)" })
    $currentKeys = @($all | ForEach-Object { "$($_.Ecosystem)|$($_.Name)@$($_.Version)" })

    $added = @($currentKeys | Where-Object { $baselineKeys -notcontains $_ } | Sort-Object -Unique)
    $removed = @($baselineKeys | Where-Object { $currentKeys -notcontains $_ } | Sort-Object -Unique)
    if ($added.Count -gt 0 -or $removed.Count -gt 0) {
        Write-Host "SBOM 与基线存在差异：" -ForegroundColor Yellow
        foreach ($a in $added) { Write-Host "  + $a" -ForegroundColor Yellow }
        foreach ($r in $removed) { Write-Host "  - $r" -ForegroundColor Yellow }
        Write-Host "请重新生成并提交 SBOM.json（去掉 -Check 运行一次）。" -ForegroundColor Yellow
        exit 2
    }
    Write-Host "SBOM 与基线一致（Rust $($rustPackages.Count) 包 / npm $($frontendPackages.Count) 包）。" -ForegroundColor Green
}

# ---------------------------------------------------------------- 生成 SPDX
$docNamespace = "https://fireguard.local/spdx/" + ([guid]::NewGuid().ToString())
$created = [DateTime]::UtcNow.ToString("yyyy-MM-ddTHH:mm:ssZ")

$spdxPackages = New-Object System.Collections.Generic.List[object]
$relationships = New-Object System.Collections.Generic.List[object]

$rootId = "SPDXRef-Package-fireguard"
$spdxPackages.Add([ordered]@{
    SPDXID           = $rootId
    name             = "FireGuard"
    versionInfo      = "3.0.0"
    downloadLocation = "NOASSERTION"
    filesAnalyzed    = $false
    licenseConcluded = "MIT"
    licenseDeclared  = "MIT"
    supplier         = "Organization: FireGuard Contributors"
})
$relationships.Add([ordered]@{
    spdxElementId      = "SPDXRef-DOCUMENT"
    relationshipType   = "DESCRIBES"
    relatedSpdxElement = $rootId
})

foreach ($p in $all) {
    $id = New-SpdxId $p.Ecosystem $p.Name $p.Version
    $entry = [ordered]@{
        SPDXID           = $id
        name             = $p.Name
        versionInfo      = $p.Version
        downloadLocation = "NOASSERTION"
        filesAnalyzed    = $false
        licenseConcluded = $p.License
        licenseDeclared  = $p.License
        supplier         = "NOASSERTION"
        # 非 SPDX 标准字段，便于 -Check 与人工核对生态来源。
        ecosystem        = $p.Ecosystem
    }
    $spdxPackages.Add($entry)
    $relationships.Add([ordered]@{
        spdxElementId      = $rootId
        relationshipType   = "DEPENDS_ON"
        relatedSpdxElement = $id
    })
}

$sbom = [ordered]@{
    spdxVersion       = "SPDX-2.3"
    dataLicense       = "CC0-1.0"
    SPDXID            = "SPDXRef-DOCUMENT"
    name              = "FireGuard-SBOM"
    documentNamespace = $docNamespace
    creationInfo      = [ordered]@{
        created  = $created
        creators = @("Tool: tools/license-scan/scan.ps1")
    }
    # PS 5 的 [ordered]@{} 对 @($genericList) 有类型不匹配的怪癖，直接赋 List 即可。
    packages          = $spdxPackages
    relationships     = $relationships
}

# ---------------------------------------------------------------- 写文件
$outDir = Split-Path -Parent $OutFile
if ($outDir -and -not (Test-Path $outDir)) { New-Item -ItemType Directory -Path $outDir -Force | Out-Null }
$mdDir = Split-Path -Parent $MarkdownFile
if ($mdDir -and -not (Test-Path $mdDir)) { New-Item -ItemType Directory -Path $mdDir -Force | Out-Null }

$json = $sbom | ConvertTo-Json -Depth 8
[System.IO.File]::WriteAllText($OutFile, $json, (New-Object System.Text.UTF8Encoding($false)))
[System.IO.File]::WriteAllText($MarkdownFile, (New-Markdown $all), (New-Object System.Text.UTF8Encoding($false)))

Write-Host "SBOM 已写入 $OutFile（$($all.Count) 个包）" -ForegroundColor Green
Write-Host "Markdown 已写入 $MarkdownFile" -ForegroundColor Green
