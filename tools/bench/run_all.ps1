# 基准编排（M0-07）：依次运行 infer / media / storage 并汇总。
#
# 只报告不判定；外推数字不得写入验收标准。
#
# 用法：
#   powershell -ExecutionPolicy Bypass -File tools\bench\run_all.ps1 -DryRun
#   powershell -ExecutionPolicy Bypass -File tools\bench\run_all.ps1
#   powershell -ExecutionPolicy Bypass -File tools\bench\run_all.ps1 -SkipMedia
param(
    [string]$OutDir,
    [switch]$DryRun,
    [switch]$SkipMedia,
    [string]$ProcessName = "fireguardd",
    [int]$MediaDurationSec = 15
)

$ErrorActionPreference = "Stop"
$scriptDir = $PSScriptRoot
if (-not $OutDir) { $OutDir = Join-Path $scriptDir "out" }
if (-not (Test-Path $OutDir)) { New-Item -ItemType Directory -Path $OutDir -Force | Out-Null }

$startedAt = Get-Date
$components = New-Object System.Collections.Generic.List[object]
$limitations = New-Object System.Collections.Generic.List[string]

function Invoke-Bench([string]$name, [string[]]$extraArgs) {
    $scriptPath = Join-Path $scriptDir "bench_$name.ps1"
    if (-not (Test-Path $scriptPath)) {
        $limitations.Add("缺少脚本：$scriptPath")
        return
    }
    $argList = @("-ExecutionPolicy", "Bypass", "-File", $scriptPath, "-OutDir", $OutDir)
    if ($DryRun) { $argList += "-DryRun" }
    $argList += $extraArgs
    Write-Host "==> 运行 bench_$name ..." -ForegroundColor Cyan
    & powershell @argList
    if ($LASTEXITCODE -ne 0) { Write-Host "WARN: bench_$name 退出码 $LASTEXITCODE（继续汇总）" -ForegroundColor Yellow }

    $newest = Get-ChildItem $OutDir -Filter "report-$name-*.json" -File |
        Where-Object { $_.LastWriteTime -ge $startedAt } |
        Sort-Object LastWriteTime -Descending |
        Select-Object -First 1
    if (-not $newest) {
        $limitations.Add("bench_$name 未产出报告。")
        return
    }
    $obj = Get-Content $newest.FullName -Raw -Encoding UTF8 | ConvertFrom-Json
    $components.Add([ordered]@{
        benchmark   = $obj.benchmark
        tier        = $obj.tier
        status      = $obj.status
        mode        = $obj.mode
        report_file = $newest.FullName
        results     = $obj.results
    })
}

Invoke-Bench "infer" @()
if (-not $SkipMedia) {
    Invoke-Bench "media" @("-ProcessName", $ProcessName, "-DurationSec", [string]$MediaDurationSec)
}
Invoke-Bench "storage" @("-Target", "all")

# 汇总
$summary = New-Object System.Collections.Generic.List[object]
foreach ($c in $components) {
    foreach ($r in $c.results) {
        $summary.Add([ordered]@{
            benchmark = $c.benchmark
            tier      = $r.tier
            metric    = $r.metric
            value     = $r.value
            unit      = $r.unit
            kind      = $r.kind
            note      = $r.note
        })
    }
}

$ts = (Get-Date).ToString("yyyyMMdd-HHmmss")
$jsonPath = Join-Path $OutDir "report-all-$ts.json"
$mdPath = Join-Path $OutDir "report-all-$ts.md"

$report = [ordered]@{
    schema      = "fg-bench/1.0"
    benchmark   = "all"
    mode        = if ($DryRun) { "dry-run" } else { "real" }
    status      = "ok"
    dry_run     = [bool]$DryRun
    started_at  = $startedAt.ToString("o")
    finished_at = (Get-Date).ToString("o")
    environment = [ordered]@{ hostname = $env:COMPUTERNAME; powershell = $PSVersionTable.PSVersion.ToString() }
    components  = $components
    summary     = $summary
    limitations = $limitations
}

[System.IO.File]::WriteAllText($jsonPath, ($report | ConvertTo-Json -Depth 10), (New-Object System.Text.UTF8Encoding($false)))

$sb = New-Object System.Text.StringBuilder
[void]$sb.AppendLine("# FireGuard 基准汇总")
[void]$sb.AppendLine("")
[void]$sb.AppendLine("- 模式：$($report.mode)")
[void]$sb.AppendLine("- 开始：$($report.started_at)")
[void]$sb.AppendLine("- 结束：$($report.finished_at)")
[void]$sb.AppendLine("")
[void]$sb.AppendLine("> 只报告不判定；extrapolated 数字不得写入验收标准。")
[void]$sb.AppendLine("")
[void]$sb.AppendLine("## 组件状态")
[void]$sb.AppendLine("")
[void]$sb.AppendLine("| 组件 | 档位 | 状态 | 报告 |")
[void]$sb.AppendLine("|---|---|---|---|")
foreach ($c in $components) {
    [void]$sb.AppendLine("| $($c.benchmark) | $($c.tier) | $($c.status) | $(Split-Path $c.report_file -Leaf) |")
}
[void]$sb.AppendLine("")
[void]$sb.AppendLine("## 指标汇总")
[void]$sb.AppendLine("")
if ($summary.Count -gt 0) {
    [void]$sb.AppendLine("| 组件 | 指标 | 值 | 单位 | kind | tier | 备注 |")
    [void]$sb.AppendLine("|---|---|---|---|---|---|---|")
    foreach ($r in $summary) {
        [void]$sb.AppendLine("| $($r.benchmark) | $($r.metric) | $($r.value) | $($r.unit) | $($r.kind) | $($r.tier) | $($r.note) |")
    }
} else {
    [void]$sb.AppendLine("（无指标：各组件均 skipped 或未产出。）")
}
[void]$sb.AppendLine("")
if ($limitations.Count -gt 0) {
    [void]$sb.AppendLine("## 局限性与跳过项")
    foreach ($l in $limitations) { [void]$sb.AppendLine("- $l") }
}
[System.IO.File]::WriteAllText($mdPath, $sb.ToString(), (New-Object System.Text.UTF8Encoding($false)))

Write-Host "汇总：$jsonPath" -ForegroundColor Green
Write-Host "汇总：$mdPath" -ForegroundColor Green
