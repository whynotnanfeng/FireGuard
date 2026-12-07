# 存储基准（M0-07，A/B 档）：SQLite / MinIO 单节点写入与磁盘 IOPS。
#
# 硬约束（项目测试卫生 + 8.2）：
#   - 只写 %TEMP%\fg-bench-*，不写项目 data/ 或根目录。
#   - 单次写入 <= 256MB（超过会被钳制并记录）。
#   - WriteThrough 可选，否则测不到真实落盘速度。
#   - 清理一律用 [System.IO.File]::Delete / [System.IO.Directory]::Delete，
#     不用 Remove-Item（会被重定向到回收站，空间不释放）。
#
# 用法：
#   powershell -ExecutionPolicy Bypass -File tools\bench\bench_storage.ps1 -DryRun
#   powershell -ExecutionPolicy Bypass -File tools\bench\bench_storage.ps1 -Target disk -WriteThrough
#   powershell -ExecutionPolicy Bypass -File tools\bench\bench_storage.ps1 -Target sqlite
param(
    [ValidateSet("disk", "sqlite", "minio", "all")]
    [string]$Target = "disk",
    [int]$MaxBytesMB = 256,
    [int]$ChunkKB = 4096,
    [int]$SmallFiles = 500,
    [int]$Records = 5000,
    [string]$MinioAlias,
    [string]$MinioBucket = "fg-bench",
    [string]$OutDir,
    [switch]$WriteThrough,
    [switch]$DryRun
)

$ErrorActionPreference = "Stop"
$scriptDir = $PSScriptRoot
if (-not $OutDir) { $OutDir = Join-Path $scriptDir "out" }
if (-not (Test-Path $OutDir)) { New-Item -ItemType Directory -Path $OutDir -Force | Out-Null }

# 单次写盘上限 256MB（开发文档测试卫生）。
$HardCapMB = 256
$effectiveMB = [math]::Min($MaxBytesMB, $HardCapMB)
$clamped = $MaxBytesMB -gt $HardCapMB

function Write-BenchReport([string]$name, $report) {
    $ts = (Get-Date).ToString("yyyyMMdd-HHmmss")
    $jsonPath = Join-Path $OutDir "report-$name-$ts.json"
    $mdPath = Join-Path $OutDir "report-$name-$ts.md"
    [System.IO.File]::WriteAllText($jsonPath, ($report | ConvertTo-Json -Depth 10), (New-Object System.Text.UTF8Encoding($false)))

    $sb = New-Object System.Text.StringBuilder
    [void]$sb.AppendLine("# FireGuard 基准报告：$name")
    [void]$sb.AppendLine("")
    [void]$sb.AppendLine("- 档位：$($report.tier)；模式：$($report.mode)；状态：$($report.status)")
    [void]$sb.AppendLine("- 目标：$($report.params.target)；单次上限：$($report.params.max_bytes_mb)MB；WriteThrough：$($report.params.write_through)")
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

function New-TempWorkDir {
    $dir = Join-Path $env:TEMP ("fg-bench-" + [guid]::NewGuid().ToString("N"))
    New-Item -ItemType Directory -Path $dir -Force | Out-Null
    return $dir
}

function Remove-TempWorkDir([string]$dir) {
    if (-not $dir -or -not (Test-Path $dir)) { return }
    try { [System.IO.Directory]::Delete($dir, $true) } catch { Write-Host "WARN: 临时目录清理失败：$dir" -ForegroundColor Yellow }
}

function Invoke-DiskBench([string]$workDir) {
    $result = New-Object System.Collections.Generic.List[object]
    $path = Join-Path $workDir "seq.bin"
    $chunkBytes = $ChunkKB * 1024
    $totalBytes = $effectiveMB * 1MB
    $chunks = [math]::Max(1, [int]($totalBytes / $chunkBytes))
    $opts = [System.IO.FileOptions]::SequentialScan
    if ($WriteThrough) { $opts = [System.IO.FileOptions]::WriteThrough }
    $buf = New-Object byte[] $chunkBytes
    ([System.Random]::new(42)).NextBytes($buf)

    $fs = New-Object System.IO.FileStream($path, [System.IO.FileMode]::Create, [System.IO.FileAccess]::Write, [System.IO.FileShare]::None, 4096, $opts)
    try {
        $sw = [System.Diagnostics.Stopwatch]::StartNew()
        for ($i = 0; $i -lt $chunks; $i++) { $fs.Write($buf, 0, $chunkBytes) }
        $fs.Flush($true)
        $sw.Stop()
    } finally {
        $fs.Dispose()
    }
    $sec = [math]::Max($sw.Elapsed.TotalSeconds, 0.001)
    $writtenMB = [math]::Round(($chunks * $chunkBytes) / 1MB, 1)
    $result.Add([ordered]@{ metric = "seq_write_throughput"; value = [math]::Round($writtenMB / $sec, 1); unit = "MB/s"; kind = "measured"; tier = "B"; note = "写入 $writtenMB MB, writeThrough=$WriteThrough" })
    $result.Add([ordered]@{ metric = "seq_write_iops"; value = [math]::Round($chunks / $sec, 1); unit = "ops/s"; kind = "measured"; tier = "B"; note = "chunk=${ChunkKB}KB" })

    # 小文件 IOPS
    $sfDir = Join-Path $workDir "small"
    New-Item -ItemType Directory -Path $sfDir -Force | Out-Null
    $smallBuf = New-Object byte[] 4096
    $sw2 = [System.Diagnostics.Stopwatch]::StartNew()
    for ($i = 0; $i -lt $SmallFiles; $i++) {
        $fp = Join-Path $sfDir ("f$i.dat")
        [System.IO.File]::WriteAllBytes($fp, $smallBuf)
    }
    $sw2.Stop()
    $sec2 = [math]::Max($sw2.Elapsed.TotalSeconds, 0.001)
    $result.Add([ordered]@{ metric = "small_file_iops"; value = [math]::Round($SmallFiles / $sec2, 1); unit = "files/s"; kind = "measured"; tier = "B"; note = "$SmallFiles x 4KB" })
    foreach ($f in (Get-ChildItem $sfDir -File)) { [System.IO.File]::Delete($f.FullName) }
    [System.IO.File]::Delete($path)
    return ,$result
}

function Invoke-SqliteBench([string]$workDir) {
    $result = New-Object System.Collections.Generic.List[object]
    $sqlite = Get-Command sqlite3 -ErrorAction SilentlyContinue
    if (-not $sqlite) {
        $result.Add([ordered]@{ metric = "sqlite"; value = 0; unit = "n/a"; kind = "measured"; tier = "A"; note = "skipped: 未找到 sqlite3" })
        return ,$result
    }
    $db = Join-Path $workDir "bench.db"
    $sql = Join-Path $workDir "bench.sql"
    $lines = New-Object System.Collections.Generic.List[string]
    $lines.Add("PRAGMA journal_mode=WAL;")
    $lines.Add("CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT);")
    $lines.Add("BEGIN;")
    for ($i = 0; $i -lt $Records; $i++) { $lines.Add("INSERT INTO t(v) VALUES('x$i');") }
    $lines.Add("COMMIT;")
    [System.IO.File]::WriteAllLines($sql, $lines)

    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $p = Start-Process -FilePath $sqlite.Source -ArgumentList "`"$db`"" -RedirectStandardInput $sql -NoNewWindow -Wait -PassThru
    $sw.Stop()
    if ($p.ExitCode -ne 0) { throw "sqlite3 退出码 $($p.ExitCode)" }
    $sec = [math]::Max($sw.Elapsed.TotalSeconds, 0.001)
    $result.Add([ordered]@{ metric = "sqlite_insert_throughput"; value = [math]::Round($Records / $sec, 1); unit = "rows/s"; kind = "measured"; tier = "A"; note = "$Records rows, WAL" })
    foreach ($f in (Get-ChildItem $workDir -Filter "bench.db*" -File)) { [System.IO.File]::Delete($f.FullName) }
    [System.IO.File]::Delete($sql)
    return ,$result
}

function Invoke-MinioBench([string]$workDir) {
    $result = New-Object System.Collections.Generic.List[object]
    $mc = Get-Command mc -ErrorAction SilentlyContinue
    if (-not $mc -or -not $MinioAlias) {
        $result.Add([ordered]@{ metric = "minio"; value = 0; unit = "n/a"; kind = "measured"; tier = "A"; note = "skipped: 需要 mc 与 -MinioAlias" })
        return ,$result
    }
    $payloadMB = [math]::Min(32, $effectiveMB)
    $payload = Join-Path $workDir "payload.bin"
    $buf = New-Object byte[] (1MB)
    $fs = New-Object System.IO.FileStream($payload, [System.IO.FileMode]::Create, [System.IO.FileAccess]::Write)
    try { for ($i = 0; $i -lt $payloadMB; $i++) { $fs.Write($buf, 0, $buf.Length) } } finally { $fs.Dispose() }
    $dest = "$MinioAlias/$MinioBucket/fg-bench.bin"
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $p = Start-Process -FilePath $mc.Source -ArgumentList "cp `"$payload`" `"$dest`"" -NoNewWindow -Wait -PassThru
    $sw.Stop()
    if ($p.ExitCode -ne 0) {
        $result.Add([ordered]@{ metric = "minio_put"; value = 0; unit = "n/a"; kind = "measured"; tier = "A"; note = "failed: mc 退出码 $($p.ExitCode)" })
    } else {
        $sec = [math]::Max($sw.Elapsed.TotalSeconds, 0.001)
        $result.Add([ordered]@{ metric = "minio_put_throughput"; value = [math]::Round($payloadMB / $sec, 2); unit = "MB/s"; kind = "measured"; tier = "A"; note = "$payloadMB MB -> $dest" })
    }
    [System.IO.File]::Delete($payload)
    return ,$result
}

$results = New-Object System.Collections.Generic.List[object]
$limitations = New-Object System.Collections.Generic.List[string]
$status = "ok"

if ($DryRun) {
    $mode = "dry-run"
    $results.Add([ordered]@{ metric = "seq_write_throughput"; value = 480.0; unit = "MB/s"; kind = "extrapolated"; tier = "B"; note = "DryRun 占位" })
    $results.Add([ordered]@{ metric = "seq_write_iops"; value = 120.0; unit = "ops/s"; kind = "extrapolated"; tier = "B"; note = "DryRun 占位" })
    $results.Add([ordered]@{ metric = "small_file_iops"; value = 900.0; unit = "files/s"; kind = "extrapolated"; tier = "B"; note = "DryRun 占位" })
    $results.Add([ordered]@{ metric = "sqlite_insert_throughput"; value = 25000.0; unit = "rows/s"; kind = "extrapolated"; tier = "A"; note = "DryRun 占位" })
    $limitations.Add("DryRun：数值为占位样例，不可用于验收。")
} else {
    $mode = "real"
    $workDir = New-TempWorkDir
    try {
        $targets = if ($Target -eq "all") { @("disk", "sqlite", "minio") } else { @($Target) }
        foreach ($t in $targets) {
            switch ($t) {
                "disk" { foreach ($r in (Invoke-DiskBench $workDir)) { $results.Add($r) } }
                "sqlite" { foreach ($r in (Invoke-SqliteBench $workDir)) { $results.Add($r) } }
                "minio" { foreach ($r in (Invoke-MinioBench $workDir)) { $results.Add($r) } }
            }
        }
    } finally {
        Remove-TempWorkDir $workDir
    }
    $limitations.Add("磁盘吞吐受文件系统缓存影响；WriteThrough 才能反映真实落盘。")
}

if ($clamped) { $limitations.Add("MaxBytesMB=$MaxBytesMB 超过硬上限，已钳制为 $HardCapMB MB。") }

$report = [ordered]@{
    schema      = "fg-bench/1.0"
    benchmark   = "storage"
    tier        = "A/B"
    mode        = $mode
    status      = $status
    dry_run     = [bool]$DryRun
    environment = [ordered]@{ hostname = $env:COMPUTERNAME; temp = $env:TEMP; timestamp = (Get-Date).ToString("o") }
    params      = [ordered]@{ target = $Target; max_bytes_mb = $effectiveMB; chunk_kb = $ChunkKB; small_files = $SmallFiles; records = $Records; write_through = [bool]$WriteThrough }
    results     = $results
    limitations = $limitations
}

Write-BenchReport "storage" $report
