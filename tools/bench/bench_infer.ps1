# 推理基准（M0-07，A 档）：batch 1/2/4/8 的延迟 / 吞吐 / 显存采样。
#
# 设计原则（开发文档 8.2）：
#   - 只报告，不判定；外推数字不得写入验收标准。
#   - 每条结果标注 kind = measured | extrapolated 与 tier (A/B/C)。
#   - 参数化、可重复；产物只写 tools/bench/out/ 或指定 -OutDir。
#
# 用法：
#   powershell -ExecutionPolicy Bypass -File tools\bench\bench_infer.ps1 -DryRun
#   powershell -ExecutionPolicy Bypass -File tools\bench\bench_infer.ps1 -Runner .\some_runner.exe -ModelPath testdata\model\yolo11n.onnx
#
# 说明：本仓库没有独立的推理 CLI；真实测量需要一个能执行单次推理的 runner
# （例如后续 fg-remote-infer / bench harness）。未提供 -Runner 时脚本输出
# status=skipped 的报告，绝不伪造 measured 数据。
param(
    [int[]]$BatchSizes = @(1, 2, 4, 8),
    [int]$Iterations = 30,
    [int]$Warmup = 5,
    [string]$ModelPath,
    [string]$Runner,
    [string]$RunnerArgTemplate = "--batch {batch}",
    [string]$OutDir,
    [switch]$DryRun
)

$ErrorActionPreference = "Stop"
$scriptDir = $PSScriptRoot
if (-not $OutDir) { $OutDir = Join-Path $scriptDir "out" }
if (-not (Test-Path $OutDir)) { New-Item -ItemType Directory -Path $OutDir -Force | Out-Null }

function Get-EnvironmentInfo {
    $cpu = $null
    try { $cpu = (Get-CimInstance Win32_Processor | Select-Object -First 1).Name } catch { }
    $ramGb = [math]::Round((Get-CimInstance Win32_ComputerSystem).TotalPhysicalMemory / 1GB, 1)
    $gpu = $null
    try {
        $gpu = (nvidia-smi --query-gpu=name,memory.total --format=csv,noheader 2>$null | Select-Object -First 1)
    } catch { }
    return [ordered]@{
        hostname   = $env:COMPUTERNAME
        os         = [System.Environment]::OSVersion.VersionString
        cpu        = $cpu
        ram_gb     = $ramGb
        gpu        = $gpu
        powershell = $PSVersionTable.PSVersion.ToString()
        timestamp  = (Get-Date).ToString("o")
    }
}

function Get-GpuMemUsedMb {
    try {
        $v = nvidia-smi --query-gpu=memory.used --format=csv,noheader,nounits 2>$null | Select-Object -First 1
        if ($v) { return [double]$v.Trim() }
    } catch { }
    return $null
}

function Write-BenchReport([string]$name, $report) {
    $ts = (Get-Date).ToString("yyyyMMdd-HHmmss")
    $jsonPath = Join-Path $OutDir "report-$name-$ts.json"
    $mdPath = Join-Path $OutDir "report-$name-$ts.md"
    $json = $report | ConvertTo-Json -Depth 10
    [System.IO.File]::WriteAllText($jsonPath, $json, (New-Object System.Text.UTF8Encoding($false)))

    $sb = New-Object System.Text.StringBuilder
    [void]$sb.AppendLine("# FireGuard 基准报告：$name")
    [void]$sb.AppendLine("")
    [void]$sb.AppendLine("- 档位：$($report.tier)")
    [void]$sb.AppendLine("- 模式：$($report.mode)")
    [void]$sb.AppendLine("- 状态：$($report.status)")
    [void]$sb.AppendLine("- 时间：$($report.environment.timestamp)")
    [void]$sb.AppendLine("- 主机：$($report.environment.hostname) / $($report.environment.cpu) / RAM $($report.environment.ram_gb)GB / GPU $($report.environment.gpu)")
    [void]$sb.AppendLine("")
    [void]$sb.AppendLine("> 只报告不判定；extrapolated 数字不得写入验收标准。")
    [void]$sb.AppendLine("")
    if ($report.results.Count -gt 0) {
        [void]$sb.AppendLine("| 指标 | 值 | 单位 | kind | tier | 备注 |")
        [void]$sb.AppendLine("|---|---|---|---|---|---|")
        foreach ($r in $report.results) {
            [void]$sb.AppendLine("| $($r.metric) | $($r.value) | $($r.unit) | $($r.kind) | $($r.tier) | $($r.note) |")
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
$limitations = New-Object System.Collections.Generic.List[string]
$status = "ok"

if ($DryRun) {
    $mode = "dry-run"
    # 参考点：GTX 1060 Max-Q，720p 单模型约 30ms/帧（见项目 CLAUDE.md 实测记录）。
    $baseLatency = 30.0
    $baseVram = 900.0
    foreach ($b in $BatchSizes) {
        # 占位外推公式：延迟随 batch 次线性增长；吞吐 = batch / 延迟。
        $lat = [math]::Round($baseLatency * (1 + 0.55 * ($b - 1)), 1)
        $tput = [math]::Round(($b * 1000.0) / $lat, 2)
        $vram = [math]::Round($baseVram + 250.0 * ($b - 1), 0)
        $results.Add([ordered]@{ metric = "latency_b$b"; value = $lat; unit = "ms/batch"; kind = "extrapolated"; tier = "A"; note = "DryRun 占位公式 t=30*(1+0.55*(b-1))" })
        $results.Add([ordered]@{ metric = "throughput_b$b"; value = $tput; unit = "items/s"; kind = "extrapolated"; tier = "A"; note = "batch/latency" })
        $results.Add([ordered]@{ metric = "vram_b$b"; value = $vram; unit = "MB"; kind = "extrapolated"; tier = "A"; note = "DryRun 占位公式 900+250*(b-1)" })
    }
    $limitations.Add("DryRun：数值为占位样例，不可用于验收或容量规划。")
    $limitations.Add("真实测量需提供 -Runner（可执行单次推理的程序）与 -ModelPath。")
} elseif (-not $Runner) {
    $mode = "real"
    $status = "skipped"
    $limitations.Add("未提供 -Runner，跳过真实推理测量（不会伪造 measured 数据）。")
    $limitations.Add("建议实现一个最小 bench harness：加载 -ModelPath → 跑 N 次 forward → 输出耗时。")
} else {
    $mode = "real"
    if ($ModelPath -and -not (Test-Path $ModelPath)) {
        $status = "skipped"
        $limitations.Add("未找到模型文件：$ModelPath")
    }
    if ($status -eq "ok") {
        $tmpOut = [System.IO.Path]::GetTempFileName()
        $tmpErr = [System.IO.Path]::GetTempFileName()
        try {
            foreach ($b in $BatchSizes) {
                $argString = $RunnerArgTemplate -replace '\{batch\}', $b
                if ($ModelPath) { $argString = "$argString --model `"$ModelPath`"" }
                # 预热
                for ($i = 0; $i -lt $Warmup; $i++) {
                    Start-Process -FilePath $Runner -ArgumentList $argString -NoNewWindow -Wait -RedirectStandardOutput $tmpOut -RedirectStandardError $tmpErr | Out-Null
                }
                $memBefore = Get-GpuMemUsedMb
                $memPeak = $memBefore
                $total = 0.0
                for ($i = 0; $i -lt $Iterations; $i++) {
                    $sw = [System.Diagnostics.Stopwatch]::StartNew()
                    $proc = Start-Process -FilePath $Runner -ArgumentList $argString -NoNewWindow -Wait -PassThru -RedirectStandardOutput $tmpOut -RedirectStandardError $tmpErr
                    $sw.Stop()
                    if ($proc.ExitCode -ne 0) { throw "runner 退出码 $($proc.ExitCode)（batch=$b）" }
                    $total += $sw.Elapsed.TotalMilliseconds
                    $m = Get-GpuMemUsedMb
                    if ($m -and ($null -eq $memPeak -or $m -gt $memPeak)) { $memPeak = $m }
                }
                $avgLat = [math]::Round($total / $Iterations, 2)
                $tput = [math]::Round(($b * 1000.0) / $avgLat, 2)
                $results.Add([ordered]@{ metric = "latency_b$b"; value = $avgLat; unit = "ms/batch"; kind = "measured"; tier = "A"; note = "avg of $Iterations runs, warmup $Warmup" })
                $results.Add([ordered]@{ metric = "throughput_b$b"; value = $tput; unit = "items/s"; kind = "measured"; tier = "A"; note = "batch/avg_latency" })
                if ($memBefore -and $memPeak) {
                    $results.Add([ordered]@{ metric = "vram_delta_b$b"; value = [math]::Round($memPeak - $memBefore, 0); unit = "MB"; kind = "measured"; tier = "A"; note = "nvidia-smi peak - baseline" })
                }
            }
        } finally {
            if (Test-Path $tmpOut) { [System.IO.File]::Delete($tmpOut) }
            if (Test-Path $tmpErr) { [System.IO.File]::Delete($tmpErr) }
        }
    }
}

$report = [ordered]@{
    schema      = "fg-bench/1.0"
    benchmark   = "infer"
    tier        = "A"
    mode        = $mode
    status      = $status
    dry_run     = [bool]$DryRun
    environment = (Get-EnvironmentInfo)
    params      = [ordered]@{ batch_sizes = $BatchSizes; iterations = $Iterations; warmup = $Warmup; model = $ModelPath; runner = $Runner }
    results     = $results
    limitations = $limitations
}

Write-BenchReport "infer" $report
