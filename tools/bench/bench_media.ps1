# 媒体基准（M0-07，B 档）：最小画面配方 320x180@2fps 单路的资源曲线。
#
# 只采样已运行进程的 CPU / 内存，不负责启动服务，也不修改项目 data/。
# B 档结论（并发增长曲线）只能测形状与瓶颈位置，绝对上限不可外推。
#
# 用法：
#   powershell -ExecutionPolicy Bypass -File tools\bench\bench_media.ps1 -DryRun
#   powershell -ExecutionPolicy Bypass -File tools\bench\bench_media.ps1 -ProcessName fireguardd -DurationSec 15
param(
    [string]$ProcessName = "fireguardd",
    [int]$DurationSec = 15,
    [int]$SampleMs = 1000,
    [int]$Width = 320,
    [int]$Height = 180,
    [int]$Fps = 2,
    [string]$OutDir,
    [switch]$DryRun
)

$ErrorActionPreference = "Stop"
$scriptDir = $PSScriptRoot
if (-not $OutDir) { $OutDir = Join-Path $scriptDir "out" }
if (-not (Test-Path $OutDir)) { New-Item -ItemType Directory -Path $OutDir -Force | Out-Null }

function Write-BenchReport([string]$name, $report) {
    $ts = (Get-Date).ToString("yyyyMMdd-HHmmss")
    $jsonPath = Join-Path $OutDir "report-$name-$ts.json"
    $mdPath = Join-Path $OutDir "report-$name-$ts.md"
    [System.IO.File]::WriteAllText($jsonPath, ($report | ConvertTo-Json -Depth 10), (New-Object System.Text.UTF8Encoding($false)))

    $sb = New-Object System.Text.StringBuilder
    [void]$sb.AppendLine("# FireGuard 基准报告：$name")
    [void]$sb.AppendLine("")
    [void]$sb.AppendLine("- 档位：$($report.tier)；模式：$($report.mode)；状态：$($report.status)")
    [void]$sb.AppendLine("- 配方：$($report.params.width)x$($report.params.height)@$($report.params.fps)fps")
    [void]$sb.AppendLine("")
    [void]$sb.AppendLine("> 只报告不判定；B 档只反映增长曲线形状，绝对上限不可外推。")
    [void]$sb.AppendLine("")
    if ($report.results.Count -gt 0) {
        [void]$sb.AppendLine("| 指标 | 值 | 单位 | kind | tier | 备注 |")
        [void]$sb.AppendLine("|---|---|---|---|---|---|")
        foreach ($r in $report.results) {
            [void]$sb.AppendLine("| $($r.metric) | $($r.value) | $($r.unit) | $($r.kind) | $($r.tier) | $($r.note) |")
        }
        [void]$sb.AppendLine("")
    }
    if ($report.samples.Count -gt 0) {
        [void]$sb.AppendLine("## 采样序列")
        [void]$sb.AppendLine("")
        [void]$sb.AppendLine("| t(s) | CPU% | RSS(MB) |")
        [void]$sb.AppendLine("|---|---|---|")
        foreach ($s in $report.samples) {
            [void]$sb.AppendLine("| $($s.t_sec) | $($s.cpu_pct) | $($s.rss_mb) |")
        }
        [void]$sb.AppendLine("")
    }
    if ($report.limitations.Count -gt 0) {
        [void]$sb.AppendLine("## 局限性")
        foreach ($l in $report.limitations) { [void]$sb.AppendLine("- $l") }
    }
    [System.IO.File]::WriteAllText($mdPath, $sb.ToString(), (New-Object System.Text.UTF8Encoding($false)))
    Write-Host "报告：$jsonPath" -ForegroundColor Green
    Write-Host "报告：$mdPath" -ForegroundColor Green
}

$results = New-Object System.Collections.Generic.List[object]
$samples = New-Object System.Collections.Generic.List[object]
$limitations = New-Object System.Collections.Generic.List[string]
$cores = [Environment]::ProcessorCount
$status = "ok"

if ($DryRun) {
    $mode = "dry-run"
    $t = 0
    while ($t -lt $DurationSec) {
        $cpu = [math]::Round(4.0 + 1.5 * [math]::Sin($t / 2.0), 1)
        $rss = [math]::Round(120 + 3.0 * $t, 1)
        $samples.Add([ordered]@{ t_sec = $t; cpu_pct = $cpu; rss_mb = $rss })
        $t += [math]::Max(1, [int]($SampleMs / 1000))
    }
    $results.Add([ordered]@{ metric = "cpu_avg"; value = 4.0; unit = "%"; kind = "extrapolated"; tier = "B"; note = "DryRun 占位" })
    $results.Add([ordered]@{ metric = "rss_growth"; value = 3.0; unit = "MB/s"; kind = "extrapolated"; tier = "B"; note = "DryRun 占位" })
    $limitations.Add("DryRun：曲线为占位样例，不可用于验收。")
} else {
    $mode = "real"
    $proc = Get-Process -Name $ProcessName -ErrorAction SilentlyContinue | Select-Object -First 1
    if (-not $proc) {
        $status = "skipped"
        $limitations.Add("未找到进程 '$ProcessName'；请先启动服务并建立一个最小配方任务。")
        $limitations.Add("最小画面配方：STREAM_FRAME_WIDTH=320；STREAM_FRAME_HEIGHT=180；ANNOTATED_HLS_FPS=2；DETECTION_FPS_STREAM=2。")
    } else {
        $prevCpu = $proc.TotalProcessorTime
        $prevAt = Get-Date
        $t0 = Get-Date
        $rssMin = $proc.WorkingSet64 / 1MB
        $rssMax = $rssMin
        $cpuSum = 0.0
        $n = 0
        while (((Get-Date) - $t0).TotalSeconds -lt $DurationSec) {
            Start-Sleep -Milliseconds $SampleMs
            try { $proc.Refresh() } catch { break }
            $now = Get-Date
            $dt = ($now - $prevAt).TotalSeconds
            $dCpu = ($proc.TotalProcessorTime - $prevCpu).TotalSeconds
            $cpuPct = if ($dt -gt 0) { [math]::Round(100.0 * $dCpu / ($dt * $cores), 1) } else { 0 }
            $rssMb = [math]::Round($proc.WorkingSet64 / 1MB, 1)
            $elapsed = [math]::Round(($now - $t0).TotalSeconds, 1)
            $samples.Add([ordered]@{ t_sec = $elapsed; cpu_pct = $cpuPct; rss_mb = $rssMb })
            $cpuSum += $cpuPct; $n++
            if ($rssMb -lt $rssMin) { $rssMin = $rssMb }
            if ($rssMb -gt $rssMax) { $rssMax = $rssMb }
            $prevCpu = $proc.TotalProcessorTime
            $prevAt = $now
        }
        $cpuAvg = if ($n -gt 0) { [math]::Round($cpuSum / $n, 1) } else { 0 }
        $growth = if ($DurationSec -gt 0) { [math]::Round(($rssMax - $rssMin) / $DurationSec, 2) } else { 0 }
        $results.Add([ordered]@{ metric = "cpu_avg"; value = $cpuAvg; unit = "%"; kind = "measured"; tier = "B"; note = "单路单流，$DurationSec s" })
        $results.Add([ordered]@{ metric = "rss_min"; value = $rssMin; unit = "MB"; kind = "measured"; tier = "B"; note = "WorkingSet" })
        $results.Add([ordered]@{ metric = "rss_max"; value = $rssMax; unit = "MB"; kind = "measured"; tier = "B"; note = "WorkingSet" })
        $results.Add([ordered]@{ metric = "rss_growth"; value = $growth; unit = "MB/s"; kind = "measured"; tier = "B"; note = "(max-min)/duration" })
    }
}

$report = [ordered]@{
    schema      = "fg-bench/1.0"
    benchmark   = "media"
    tier        = "B"
    mode        = $mode
    status      = $status
    dry_run     = [bool]$DryRun
    environment = [ordered]@{ hostname = $env:COMPUTERNAME; cpu_cores = $cores; timestamp = (Get-Date).ToString("o") }
    params      = [ordered]@{ process = $ProcessName; duration_sec = $DurationSec; sample_ms = $SampleMs; width = $Width; height = $Height; fps = $Fps }
    results     = $results
    samples     = $samples
    limitations = $limitations
}

Write-BenchReport "media" $report
