# FireGuard 端到端验收：多模态 / 单模态（视频流 + 图片）+ 低延迟观看 + 配准 + 退出
#
# 前置：testdata 下双模态视频/图片与模型（含 MCDF 的 lhrf/vlfire/rgbir_model）；脚本自行拉起测试 MediaMTX + FFmpeg 推流。
# 用法：
#   powershell -ExecutionPolicy Bypass -File scripts\test_modalities.ps1
#   powershell -ExecutionPolicy Bypass -File scripts\test_modalities.ps1 -Exe ".\dist\FireGuard\FireGuard.exe" -KeepData
#
# 覆盖：
#   M1 多模态双源三模型（MCDF：rgbir_model + lhrf + vlfire）：RGB/IR 双 HLS 录像、融合无重复框、事件与溯源、
#      低延迟 WS-fMP4 直播（RGB + IR 两路）、HLS 历史汇总
#   M2 多模态 + 单应配准矩阵（IR→主路）：任务带 homography 正常运行、日志确认启用配准
#   S1 单模态 RGB（yolo11rgb 单源）
#   S2 单模态 IR（yolo11ir 单源，热成像画面）
#   I1/I2 图片单模态（yolo11rgb + RGB 图 / yolo11ir + IR 图）
#   X1 端口占用诊断（重复启动给出明确提示而非静默失败）
#   X2 显式退出接口 /api/system/shutdown（释放端口、进程退出）
#
# 退出码 0 = 全部通过，1 = 有失败项。

param(
    [string]$Exe = "",
    [int]$Port = 8091,
    [string]$DataDir = "",
    [string]$Ffmpeg = "",
    [string]$Mediamtx = "",
    [string]$ResourceDir = "",
    [switch]$KeepData,
    [switch]$SkipBrowserCheck,
    [int]$WaitSeconds = 90,
    [double]$Threshold = 0.45
)

$ErrorActionPreference = "Stop"
# 接口响应含中文（角色名等）：统一按 UTF-8 解码 curl 输出，避免 PS 5.1 控制台编码把 JSON 解坏。
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
$OutputEncoding = [System.Text.Encoding]::UTF8
$repo = Split-Path -Parent $PSScriptRoot
if (-not $Exe) { $Exe = Join-Path $repo "dist\FireGuard\FireGuard.exe" }
if (-not $Ffmpeg) { $Ffmpeg = Join-Path $repo "bin\ffmpeg.exe" }
if (-not $Mediamtx) { $Mediamtx = Join-Path $repo "bin\mediamtx.exe" }
if (-not $ResourceDir) { $ResourceDir = $repo }
$RgbVideo = Join-Path $repo "testdata\video\video2_RGB.MP4"
$IrVideo = Join-Path $repo "testdata\video\video2_T.mp4"
$RgbImage = Join-Path $repo "testdata\image\rgb\video2_frame_00380.jpg"
$IrImage = Join-Path $repo "testdata\image\ir\video2_frame_00380.jpg"
$ModelDir = Join-Path $repo "testdata\model"
$WsCheck = Join-Path $repo "scripts\check_live_ws.mjs"
$BrowserCheck = Join-Path $repo "scripts\check_live_browser.mjs"

$baseUrl = "http://127.0.0.1:$Port"
$mtxApi = "http://127.0.0.1:9996"
$stamp = Get-Date -Format "MMdd-HHmmss"
if (-not $DataDir) { $DataDir = Join-Path $env:TEMP "fg-tc-mod-$stamp" }

$results = New-Object System.Collections.ArrayList
$streamProcs = @()
$serverProc = $null
$mtxProc = $null
$token = $null
$models = @{}

$savedEnv = @{}
foreach ($key in @("FIREGUARD_DATA_DIR", "FIREGUARD_PORT", "FIREGUARD_RESOURCE_DIR", "ONNXRUNTIME_DLL", "LIVE_LOW_LATENCY", "IR_HOMOGRAPHY", "RECORD_RAW_HLS", "FIREGUARD_DISPATCH_MODE", "RATELIMIT_UPLOAD_BURST", "RATELIMIT_UPLOAD_PER_MIN")) {
    $val = [Environment]::GetEnvironmentVariable($key, "Process")
    if ($null -ne $val) { $savedEnv[$key] = $val }
}

function Add-Result([string]$Group, [string]$Name, [bool]$Ok, [string]$Detail = "") {
    [void]$results.Add([pscustomobject]@{ Group = $Group; Item = $Name; Ok = $Ok; Detail = $Detail })
    $tag = if ($Ok) { "PASS" } else { "FAIL" }
    $color = if ($Ok) { "Green" } else { "Red" }
    Write-Host ("  [{0}] {1}{2}" -f $tag, $Name, $(if ($Detail) { " — $Detail" } else { "" })) -ForegroundColor $color
}

function Invoke-Api {
    param(
        [string]$Method,
        [string]$Path,
        [string[]]$Extra = @(),
        [int[]]$Accept = @(200, 201)
    )
    $args = @("-s", "-S", "-X", $Method, "$baseUrl$Path", "-w", '\n%{http_code}')
    if ($token) { $args += @("-H", "Authorization: Bearer $token") }
    $args += $Extra
    $raw = & curl.exe @args
    if ($LASTEXITCODE -ne 0) { throw "curl 调用失败: $Method $Path" }
    $text = ($raw -join "`n")
    $idx = $text.LastIndexOf("`n")
    $code = [int]$text.Substring($idx + 1).Trim()
    $body = if ($idx -gt 0) { $text.Substring(0, $idx) } else { "" }
    if ($Accept -notcontains $code) {
        throw "接口返回 ${code}: $Method $Path`n$body"
    }
    return $body
}

function To-JsonArray([string[]]$Items) {
    # PS 5.1 的 ConvertTo-Json 对单元素数组会退化成字符串，必须手工拼 JSON 数组。
    return "[" + (($Items | ForEach-Object { '"' + ($_ -replace '"', '\"') + '"' }) -join ",") + "]"
}

function Write-JsonFile([string]$Name, [string]$Content) {
    $path = Join-Path $DataDir $Name
    Set-Content -Path $path -Value $Content -Encoding ascii -NoNewline
    return $path
}

function Wait-Health([int]$TimeoutSec = 25) {
    $deadline = (Get-Date).AddSeconds($TimeoutSec)
    while ((Get-Date) -lt $deadline) {
        try {
            $resp = & curl.exe -s -m 2 "$baseUrl/api/health"
            if ($LASTEXITCODE -eq 0 -and ($resp -join "") -match '"status":"ok"') { return $true }
        } catch { }
        Start-Sleep -Milliseconds 400
    }
    return $false
}

function Wait-RtspPath([string]$Name, [int]$TimeoutSec = 30) {
    $deadline = (Get-Date).AddSeconds($TimeoutSec)
    do {
        $paths = (& curl.exe -s -m 2 "$mtxApi/v3/paths/list") -join ""
        if ($LASTEXITCODE -eq 0 -and $paths -match ('"name":"' + $Name + '"')) { return $true }
        Start-Sleep -Milliseconds 800
    } while ((Get-Date) -lt $deadline)
    return $false
}

function Wait-MtxApi([int]$TimeoutSec = 15) {
    $deadline = (Get-Date).AddSeconds($TimeoutSec)
    do {
        $null = & curl.exe -s -m 2 "$mtxApi/v3/paths/list"
        if ($LASTEXITCODE -eq 0) { return $true }
        Start-Sleep -Milliseconds 400
    } while ((Get-Date) -lt $deadline)
    return $false
}

function Get-M3u8Info([string]$TaskId, [string]$Channel) {
    $dir = Join-Path $DataDir "video_storage\$TaskId"
    $m3u8 = Join-Path $dir "stream_$Channel.m3u8"
    if (-not (Test-Path $m3u8)) { return [pscustomobject]@{ Exists = $false; Segments = 0 } }
    $segments = @(Select-String -Path $m3u8 -Pattern '\.ts$').Count
    return [pscustomobject]@{ Exists = $true; Segments = $segments }
}

function Get-ServerLog {
    $logDir = Join-Path $DataDir "logs"
    if (-not (Test-Path $logDir)) { return "" }
    $f = Get-ChildItem $logDir -File -Filter "fireguardd.log*" -ErrorAction SilentlyContinue |
        Sort-Object LastWriteTime | Select-Object -Last 1
    if (-not $f) { return "" }
    return (Get-Content $f.FullName -Raw -Encoding UTF8 -ErrorAction SilentlyContinue)
}

function Measure-SameClassOverlap($records, [double]$IouThreshold = 0.55) {
    $pairs = 0
    $groups = @($records | Group-Object timestamp_ms)
    foreach ($g in $groups) {
        $items = @($g.Group | Where-Object { $_.box -and $_.box.Count -ge 4 })
        for ($i = 0; $i -lt $items.Count; $i++) {
            for ($j = $i + 1; $j -lt $items.Count; $j++) {
                if ($items[$i].class_name -ne $items[$j].class_name) { continue }
                $a = $items[$i].box; $b = $items[$j].box
                $x1 = [Math]::Max($a[0], $b[0]); $y1 = [Math]::Max($a[1], $b[1])
                $x2 = [Math]::Min($a[2], $b[2]); $y2 = [Math]::Min($a[3], $b[3])
                $iw = [Math]::Max(0, $x2 - $x1); $ih = [Math]::Max(0, $y2 - $y1)
                if ($iw -le 0 -or $ih -le 0) { continue }
                $inter = [double]$iw * $ih
                $areaA = [double]([Math]::Max(0, $a[2] - $a[0])) * [Math]::Max(0, $a[3] - $a[1])
                $areaB = [double]([Math]::Max(0, $b[2] - $b[0])) * [Math]::Max(0, $b[3] - $b[1])
                $union = $areaA + $areaB - $inter
                if ($union -le 0) { continue }
                if (($inter / $union) -gt $IouThreshold) { $pairs++ }
            }
        }
    }
    return $pairs
}

function Get-ModelId([string]$Key) { return $models[$Key] }

function New-StreamTask {
    param(
        [string]$Name,
        [string[]]$InputTypes,
        [string[]]$ModelKeys,
        [string[]]$Sources,
        [string]$Homography = "",
        [string]$Description = ""
    )
    $typeFile = Write-JsonFile "types_$($Name -replace '[^a-zA-Z0-9]', '_').json" (To-JsonArray $InputTypes)
    $modelBindings = @()
    foreach ($k in $ModelKeys) {
        $modelBindings += @{ model_id = (Get-ModelId $k); weight = 1.0; enabled_classes = @(); per_class_thresholds = @{} }
    }
    $modelIdsFile = Write-JsonFile "models_$($Name -replace '[^a-zA-Z0-9]', '_').json" (ConvertTo-Json -InputObject $modelBindings -Depth 6 -Compress)
    $fusionFile = Write-JsonFile "fusion_$($Name -replace '[^a-zA-Z0-9]', '_').json" '{"wbf_iou_threshold":0.55}'
    $srcFile = Write-JsonFile "src_$($Name -replace '[^a-zA-Z0-9]', '_').txt" ($Sources -join ";")
    $form = @(
        "-F", "name=$Name",
        "-F", "task_type=stream",
        "-F", "input_types=<$typeFile",
        "-F", "source_type=rtsp",
        "-F", "source_url=<$srcFile",
        "-F", "model_id=$((Get-ModelId $ModelKeys[0]))",
        "-F", "model_ids=<$modelIdsFile",
        "-F", "fusion_config=<$fusionFile",
        "-F", "threshold=$Threshold",
        "-F", "use_gpu=false",
        "-F", "record_retention_days=30",
        "-F", "video_retention_hours=1",
        "-F", "description=$Description"
    )
    if ($Homography) { $form += @("-F", "homography=$Homography") }
    return (Invoke-Api "POST" "/api/tasks" $form | ConvertFrom-Json)
}

function Check-LiveWatch([string]$TaskId, [string]$Channel, [string]$Label) {
    $outFile = Join-Path $DataDir "live_$($Channel)_$($TaskId.Substring(0,6)).json"
    $raw = & node $WsCheck $baseUrl $TaskId $token $Channel 6000 2>&1
    $code = $LASTEXITCODE
    $text = ($raw -join "`n")
    Set-Content -Path $outFile -Value $text -Encoding ascii
    $json = $null
    try { $json = $text | ConvertFrom-Json } catch { }
    if (-not $json) {
        Add-Result "低延迟" "$Label 协议检查" $false "输出不是 JSON: $text"
        return
    }
    $detail = ("分片={0} 元数据={1} 延迟P50={2}ms 平均={3}ms 媒体跨度={4}ms 墙钟={5}ms 错误={6}" -f `
        $json.fragments, $json.metas, $json.latencyP50Ms, $json.latencyAvgMs, $json.mediaSpanMs, $json.wallSpanMs, ($json.errors -join ";"))
    Add-Result "低延迟" "$Label 协议+延迟" ([bool]$json.ok -and $code -eq 0) $detail
}

function Run-StreamCase {
    param(
        [string]$CaseId,
        [string]$Label,
        [string[]]$InputTypes,
        [string[]]$ModelKeys,
        [string[]]$Sources,
        [string]$Homography = "",
        [switch]$Dual
    )
    Write-Host "`n[$CaseId] $Label" -ForegroundColor Cyan
    $task = New-StreamTask -Name "$CaseId $Label $stamp" -InputTypes $InputTypes -ModelKeys $ModelKeys -Sources $Sources -Homography $Homography -Description "自动化验收 $CaseId"
    $taskId = $task.id
    Add-Result $CaseId "任务创建" ([bool]$taskId) "id=$taskId"
    if ($Homography) {
        $cfg = $task.detection_config
        $hasH = $null -ne $cfg -and $null -ne $cfg.homography -and $cfg.homography.ir_to_primary.Count -eq 9
        Add-Result $CaseId "配准矩阵写入任务配置" $hasH "homography=$($cfg.homography.ir_to_primary -join ',')"
    }

    $execStart = Get-Date
    $null = Invoke-Api "POST" "/api/tasks/$taskId/execute" @() @(200)
    $deadline = $execStart.AddSeconds($WaitSeconds)
    $status = ""; $rgb = $null; $ir = $null; $firstFrameSec = -1; $row = $null
    do {
        Start-Sleep -Seconds 2
        $row = Invoke-Api "GET" "/api/tasks/$taskId" | ConvertFrom-Json
        $status = $row.status
        $rgb = Get-M3u8Info $taskId "annotated"
        $ir = Get-M3u8Info $taskId "ir_annotated"
        $ready = ($status -eq "running") -and ($rgb.Segments -gt 0) -and ((-not $Dual) -or $ir.Segments -gt 0)
        if ($ready) { $firstFrameSec = ((Get-Date) - $execStart).TotalSeconds; break }
    } while ((Get-Date) -lt $deadline)

    Add-Result $CaseId "任务运行中" ($status -eq "running") "status=$status err=$($row.error_msg)"
    Add-Result $CaseId "HLS 录像（主路 annotated）" ($rgb.Exists -and $rgb.Segments -gt 0) "分片=$($rgb.Segments)"
    if ($Dual) {
        Add-Result $CaseId "HLS 录像（副路 ir_annotated）" ($ir.Exists -and $ir.Segments -gt 0) "分片=$($ir.Segments)"
    }

    if ($status -ne "running") { return }

    # 等目标事件/记录积累
    Start-Sleep -Seconds 14
    $log = Get-ServerLog

    if ($CaseId -eq "M1") {
        # 告警证据时间线（同目标隔间隔截图）+ 处置流程 + 并发冲突
        $alert = $null
        $alertDeadline = (Get-Date).AddSeconds(25)
        do {
            $alertsResp = Invoke-Api "GET" "/api/alerts?task_id=$taskId&limit=20" | ConvertFrom-Json
            if ($alertsResp.total -ge 1) {
                $cand = $alertsResp.alerts[0]
                # 等待异步落库的证据截图补齐（同目标每 5s 截一张）；只拿到告警骨架时继续轮询。
                if (-not $alert) { $alert = $cand }
                if (@($cand.evidence_timeline).Count -ge 1) { $alert = $cand; break }
            }
            Start-Sleep -Seconds 2
        } while ((Get-Date) -lt $alertDeadline)
        # 脚本 if 语句会展开数组：单元素数组被解包成对象后 .Count 为 null；
        # 先在 if 外初始化为数组，再用直接赋值保留数组语义。
        $shots = @()
        if ($alert -and $alert.evidence_timeline) { $shots = @($alert.evidence_timeline) }
        Add-Result $CaseId "告警产生并含证据截图时间线" (($null -ne $alert) -and ($shots.Count -ge 1)) ("alert={0} 截图={1} 命中={2}" -f $(if ($alert) { $alert.id } else { "-" }), $shots.Count, $(if ($alert) { $alert.hit_count } else { 0 }))
        if ($alert) {
            if ($shots.Count -ge 1) {
                $shotUrl = $shots[0].image_url
                $imgOut = Join-Path $DataDir "shot_$($alert.id -replace '[^a-zA-Z0-9]', '_').jpg"
                $code = (& curl.exe -s -m 5 -o $imgOut -w "%{http_code}" -H "Authorization: Bearer $token" "$baseUrl$shotUrl")
                $imgLen = if (Test-Path $imgOut) { (Get-Item $imgOut).Length } else { 0 }
                Add-Result $CaseId "证据截图可访问（JPEG）" (($code -eq "200") -and ($imgLen -gt 2000)) "url=$shotUrl bytes=$imgLen code=$code"
            }
            $stale = [long]$alert.updated_at_ms - 1
            $staleFile = Write-JsonFile "alert_stale.json" (@{ note = "过期操作"; expected_updated_at_ms = $stale } | ConvertTo-Json -Compress)
            $staleCode = & curl.exe -s -o "$DataDir\stale.json" -w "%{http_code}" -X POST "$baseUrl/api/alerts/$($alert.id)/ack" -H "Authorization: Bearer $token" -H "Content-Type: application/json" -d "@$staleFile"
            Add-Result $CaseId "告警并发编辑冲突返回 409" ($staleCode -eq "409") "code=$staleCode"
            $last = $alert
            $ackFile = Write-JsonFile "alert_ack.json" (@{ note = "值班员认领"; expected_updated_at_ms = $last.updated_at_ms } | ConvertTo-Json -Compress)
            $last = Invoke-Api "POST" "/api/alerts/$($alert.id)/ack" @("-H", "Content-Type: application/json", "-d", "@$ackFile") | ConvertFrom-Json
            $prog1File = Write-JsonFile "alert_p1.json" (@{ note = "已通知现场核查"; expected_updated_at_ms = $last.updated_at_ms } | ConvertTo-Json -Compress)
            $last = Invoke-Api "POST" "/api/alerts/$($alert.id)/investigate" @("-H", "Content-Type: application/json", "-d", "@$prog1File") | ConvertFrom-Json
            $prog2File = Write-JsonFile "alert_p2.json" (@{ note = "现场确认焊接火花，无明火"; expected_updated_at_ms = $last.updated_at_ms } | ConvertTo-Json -Compress)
            $last = Invoke-Api "POST" "/api/alerts/$($alert.id)/investigate" @("-H", "Content-Type: application/json", "-d", "@$prog2File") | ConvertFrom-Json
            $resFile = Write-JsonFile "alert_resolve.json" (@{ disposition = "false_alarm"; note = "现场核查为焊接作业火花，误报"; expected_updated_at_ms = $last.updated_at_ms } | ConvertTo-Json -Compress)
            $last = Invoke-Api "POST" "/api/alerts/$($alert.id)/resolve" @("-H", "Content-Type: application/json", "-d", "@$resFile") | ConvertFrom-Json
            $tl = @($last.timeline)
            Add-Result $CaseId "告警处置流程（认领→进展→办结）" (($last.status -eq "resolved") -and ($last.disposition -eq "false_alarm") -and ($tl.Count -ge 4)) ("status={0} 结论={1} 处置记录={2}" -f $last.status, $last.disposition, $tl.Count)
        }
    }
    if ($Homography) {
        $hasReg = $log -match '已启用 IR→主路单应配准'
        Add-Result $CaseId "配准在运行期生效" $hasReg
    }

    # 低延迟观看通道（主路 + 双光副路）
    Check-LiveWatch $taskId "rgb" "$CaseId 主路"
    if ($Dual) { Check-LiveWatch $taskId "ir" "$CaseId IR 副路" }

    # 真浏览器验收（仅 M1 跑一次）：监控看板应走 MSE 低延迟播放并把框画到 canvas 上
    if ($CaseId -eq "M1" -and (-not $SkipBrowserCheck)) {
        $raw = & node $BrowserCheck $baseUrl $token 2>&1
        $code = $LASTEXITCODE
        $text = ($raw -join "`n")
        $bj = $null
        try { $bj = $text | ConvertFrom-Json } catch { }
        if (-not $bj) {
            Add-Result "低延迟" "浏览器看板 MSE 播放+叠框" $false "浏览器检查输出异常: $text"
        } elseif ($bj.skipped) {
            Add-Result "低延迟" "浏览器看板 MSE 播放+叠框" $true "本机无 Chrome/Edge，跳过"
        } else {
            $v = @($bj.videos)[0]
            $detail = "src=$($v.src) ready=$($v.readyState) 尺寸=$($v.videoWidth)x$($v.videoHeight) 2秒前进=$([Math]::Round($bj.timeAdvanced,2))s canvas像素=$($bj.canvasPixels) 错误=$($bj.errors -join ';')"
            Add-Result "低延迟" "浏览器看板 MSE 播放+叠框" ([bool]$bj.ok -and $code -eq 0) $detail
        }
    }

    if ($CaseId -eq "M1") {
        $uiCheck = Join-Path $repo "scripts\check_ui_pages.mjs"
        $uiRaw = & node $uiCheck $baseUrl $token 2>&1
        $uiCode = $LASTEXITCODE
        $uiText = ($uiRaw -join "`n")
        $uj = $null
        try { $uj = $uiText | ConvertFrom-Json } catch { }
        if (-not $uj) {
            Add-Result "界面" "UI 验收（全屏/弹窗/角色/用户/告警/小字）" $false "输出异常: $uiText"
        } elseif ($uj.skipped) {
            Add-Result "界面" "UI 验收（全屏/弹窗/角色/用户/告警/小字）" $true "本机无 Chrome/Edge，跳过"
        } else {
            $failedKeys = @($uj.checks.PSObject.Properties | Where-Object { -not $_.Value } | ForEach-Object { $_.Name })
            Add-Result "界面" "UI 验收（全屏/弹窗/角色/用户/告警/小字）" ([bool]$uj.ok -and $uiCode -eq 0 -and $failedKeys.Count -eq 0) ("checks={0} failed=[{1}] errors=[{2}]" -f (@($uj.checks.PSObject.Properties).Count), ($failedKeys -join ','), ((@($uj.errors) + @($uj.exceptions)) -join ';'))
        }
    }

    $events = Invoke-Api "GET" "/api/tasks/$taskId/detection-events?limit=100" | ConvertFrom-Json
    $summary = Invoke-Api "GET" "/api/tasks/$taskId/detection-events/summary" | ConvertFrom-Json
    $classNames = @($events.events | ForEach-Object { $_.class_name } | Sort-Object -Unique)
    $badClass = @($classNames | Where-Object { $_ -match '^Class\s*\d+$' })
    Add-Result $CaseId "事件与合法类别" (($events.total -ge 1) -and ($badClass.Count -eq 0)) ("total={0} active={1} 类别=[{2}]" -f $events.total, $summary.active_targets, ($classNames -join ","))

    $recs = (Invoke-Api "GET" "/api/tasks/$taskId/detection-records?limit=300" | ConvertFrom-Json).records
    $tagged = @($recs | Where-Object { $_.model_id -and $_.model_version -and $_.backend -and $_.output_kind })
    Add-Result $CaseId "检测记录落库/溯源" (($recs.Count -gt 0) -and ($tagged.Count -eq $recs.Count)) ("记录={0} 带溯源={1}" -f $recs.Count, $tagged.Count)
    if ($Dual) {
        $pairs = Measure-SameClassOverlap $recs 0.55
        Add-Result $CaseId "融合去重（同类 IoU>0.55 对数=0）" ($pairs -eq 0) "对数=$pairs 样本=$($recs.Count)"
        $multi = @($recs | Where-Object { $_.model_id -like "*,*" })
        Add-Result $CaseId "多模型共同贡献（MCDF 融合框溯源）" ($multi.Count -ge 1) "多模型来源记录=$($multi.Count)"
    }

    # 停止任务：HLS 历史仍可汇总（HLS 承担录像回放）
    $null = Invoke-Api "POST" "/api/tasks/$taskId/stop" @() @(200)
    Start-Sleep -Seconds 2
    $videos = Invoke-Api "GET" "/api/tasks/$taskId/videos?channel=annotated" | ConvertFrom-Json
    Add-Result $CaseId "停止后历史录像可回放（HLS 汇总）" ($videos.total -gt 0 -and $videos.total_duration -gt 0) ("分片={0} 时长={1:N1}s" -f $videos.total, $videos.total_duration)

    if ($CaseId -eq "M1") {
        $stopped = Invoke-Api "GET" "/api/tasks/$taskId" | ConvertFrom-Json
        $baseCum = [double]$stopped.cumulative_running_seconds
        Add-Result $CaseId "停止后累计本轮运行时长（续存进度条基准）" ($baseCum -gt 5) ("cumulative={0:N1}s" -f $baseCum)
        $null = Invoke-Api "POST" "/api/tasks/$taskId/execute" @() @(200)
        $resumeDeadline = (Get-Date).AddSeconds(25)
        $resumed = $null
        do {
            Start-Sleep -Seconds 2
            $resumed = Invoke-Api "GET" "/api/tasks/$taskId" | ConvertFrom-Json
            if ($resumed.status -eq "running") { break }
        } while ((Get-Date) -lt $resumeDeadline)
        Add-Result $CaseId "续存再执行保持历史累计" (($resumed.status -eq "running") -and ([double]$resumed.cumulative_running_seconds -ge ($baseCum - 0.5))) ("status={0} cumulative={1:N1}s session_start={2}" -f $resumed.status, [double]$resumed.cumulative_running_seconds, $resumed.session_start_time)
        Start-Sleep -Seconds 3
        $null = Invoke-Api "POST" "/api/tasks/$taskId/stop" @() @(200)
        Start-Sleep -Seconds 2
    }
}

function Run-ImageCase {
    param(
        [string]$CaseId,
        [string]$Label,
        [string[]]$InputTypes,
        [string[]]$ModelKeys,
        [string]$RgbImagePath,
        [string]$IrImagePath = "",
        [string]$Homography = ""
    )
    Write-Host "`n[$CaseId] $Label" -ForegroundColor Cyan
    $typeFile = Write-JsonFile "types_$CaseId.json" (To-JsonArray $InputTypes)
    $modelBindings = @()
    foreach ($k in $ModelKeys) {
        $modelBindings += @{ model_id = (Get-ModelId $k); weight = 1.0; enabled_classes = @(); per_class_thresholds = @{} }
    }
    $modelIdsFile = Write-JsonFile "models_$CaseId.json" (ConvertTo-Json -InputObject $modelBindings -Depth 6 -Compress)
    $fusionFile = Write-JsonFile "fusion_$CaseId.json" '{"wbf_iou_threshold":0.55}'
    $form = @(
        "-F", "name=$CaseId $Label $stamp",
        "-F", "task_type=image",
        "-F", "input_types=<$typeFile",
        "-F", "source_type=upload",
        "-F", "model_id=$((Get-ModelId $ModelKeys[0]))",
        "-F", "model_ids=<$modelIdsFile",
        "-F", "fusion_config=<$fusionFile",
        "-F", "threshold=$Threshold",
        "-F", "use_gpu=false",
        "-F", "record_retention_days=30",
        "-F", "description=自动化验收 $CaseId"
    )
    if ($RgbImagePath) { $form += @("-F", "rgb_files=@$RgbImagePath;type=image/jpeg") }
    if ($IrImagePath) { $form += @("-F", "ir_files=@$IrImagePath;type=image/jpeg") }
    if ($Homography) { $form += @("-F", "homography=$Homography") }
    try {
        $task = Invoke-Api "POST" "/api/tasks" $form | ConvertFrom-Json
    } catch {
        Add-Result $CaseId "图片任务创建" $false "$_"
        return
    }
    $taskId = $task.id
    Add-Result $CaseId "图片任务创建" ([bool]$taskId) "id=$taskId"
    $null = Invoke-Api "POST" "/api/tasks/$taskId/execute" @() @(200)
    $deadline = (Get-Date).AddSeconds(120)
    $status = ""
    do {
        Start-Sleep -Seconds 2
        $row = Invoke-Api "GET" "/api/tasks/$taskId" | ConvertFrom-Json
        $status = $row.status
        if ($status -eq "completed" -or $status -eq "failed" -or $status -eq "exception") { break }
    } while ((Get-Date) -lt $deadline)
    Add-Result $CaseId "图片任务完成" ($status -eq "completed") "status=$status err=$($row.error_msg)"
    if ($status -eq "completed") {
        $res = Invoke-Api "GET" "/api/tasks/$taskId/result" | ConvertFrom-Json
        $urlOk = @($res.urls | Where-Object { $_ }).Count -ge 1
        $detCount = 0
        if ($res.detections) {
            foreach ($p in $res.detections.PSObject.Properties) { $detCount += @($p.Value).Count }
        }
        Add-Result $CaseId "图片结果产出" $urlOk ("结果文件={0} IR结果={1} 检测框总数={2}" -f @($res.urls).Count, @($res.ir_urls).Count, $detCount)
        if ($InputTypes -contains "ir" -and $InputTypes -contains "rgb") {
            Add-Result $CaseId "图片双光 IR 标注结果产出" (@($res.ir_urls).Count -ge 1) ("ir_urls={0}" -f @($res.ir_urls).Count)
        }
        $recs = (Invoke-Api "GET" "/api/tasks/$taskId/detection-records?limit=300" | ConvertFrom-Json).records
        Add-Result $CaseId "图片检测记录落库/溯源" (@($recs).Count -ge 1) ("记录={0}" -f @($recs).Count)
        if ($ModelKeys.Count -gt 1) {
            $multi = @($recs | Where-Object { $_.model_id -like "*,*" })
            Add-Result $CaseId "图片多模型共同贡献（MCDF 融合框溯源）" ($multi.Count -ge 1) "多模型来源记录=$($multi.Count)"
        }
    }
}

function Run-VideoCase {
    param(
        [string]$CaseId,
        [string]$Label,
        [string[]]$InputTypes,
        [string[]]$ModelKeys,
        [string]$RgbVideoPath,
        [string]$IrVideoPath = "",
        [string]$Homography = ""
    )
    Write-Host "`n[$CaseId] $Label" -ForegroundColor Cyan
    $typeFile = Write-JsonFile "types_$CaseId.json" (To-JsonArray $InputTypes)
    $modelBindings = @()
    foreach ($k in $ModelKeys) {
        $modelBindings += @{ model_id = (Get-ModelId $k); weight = 1.0; enabled_classes = @(); per_class_thresholds = @{} }
    }
    $modelIdsFile = Write-JsonFile "models_$CaseId.json" (ConvertTo-Json -InputObject $modelBindings -Depth 6 -Compress)
    $fusionFile = Write-JsonFile "fusion_$CaseId.json" '{"wbf_iou_threshold":0.55}'
    $form = @(
        "-F", "name=$CaseId $Label $stamp",
        "-F", "task_type=video",
        "-F", "input_types=<$typeFile",
        "-F", "source_type=upload",
        "-F", "model_id=$((Get-ModelId $ModelKeys[0]))",
        "-F", "model_ids=<$modelIdsFile",
        "-F", "fusion_config=<$fusionFile",
        "-F", "threshold=$Threshold",
        "-F", "use_gpu=false",
        "-F", "record_retention_days=30",
        "-F", "description=自动化验收 $CaseId"
    )
    if ($RgbVideoPath) { $form += @("-F", "rgb_files=@$RgbVideoPath;type=video/mp4") }
    if ($IrVideoPath) { $form += @("-F", "ir_files=@$IrVideoPath;type=video/mp4") }
    if ($Homography) { $form += @("-F", "homography=$Homography") }
    try {
        $task = Invoke-Api "POST" "/api/tasks" $form | ConvertFrom-Json
    } catch {
        Add-Result $CaseId "视频任务创建" $false "$_"
        return
    }
    $taskId = $task.id
    Add-Result $CaseId "视频任务创建" ([bool]$taskId) "id=$taskId"
    $null = Invoke-Api "POST" "/api/tasks/$taskId/execute" @() @(200)
    $deadline = (Get-Date).AddSeconds(240)
    $status = ""
    do {
        Start-Sleep -Seconds 3
        $row = Invoke-Api "GET" "/api/tasks/$taskId" | ConvertFrom-Json
        $status = $row.status
        if ($status -eq "completed" -or $status -eq "failed" -or $status -eq "exception") { break }
    } while ((Get-Date) -lt $deadline)
    Add-Result $CaseId "视频任务完成" ($status -eq "completed") "status=$status err=$($row.error_msg)"
    if ($status -eq "completed") {
        $res = Invoke-Api "GET" "/api/tasks/$taskId/result" | ConvertFrom-Json
        $urlOk = @($res.urls | Where-Object { $_ }).Count -ge 1
        Add-Result $CaseId "视频结果产出" $urlOk ("结果文件={0} IR结果={1}" -f @($res.urls).Count, @($res.ir_urls).Count)
        if ($InputTypes -contains "ir" -and $InputTypes -contains "rgb") {
            Add-Result $CaseId "视频双光 IR 标注结果产出" (@($res.ir_urls).Count -ge 1) ("ir_urls={0}" -f @($res.ir_urls).Count)
        }
        $recs = (Invoke-Api "GET" "/api/tasks/$taskId/detection-records?limit=300" | ConvertFrom-Json).records
        Add-Result $CaseId "视频检测记录落库/溯源" (@($recs).Count -ge 1) ("记录={0}" -f @($recs).Count)
        if ($ModelKeys.Count -gt 1) {
            $multi = @($recs | Where-Object { $_.model_id -like "*,*" })
            Add-Result $CaseId "视频多模型共同贡献（MCDF 融合框溯源）" ($multi.Count -ge 1) "多模型来源记录=$($multi.Count)"
        }
    }
}

Write-Host ""
Write-Host "== FireGuard 端到端验收：多模态 / 单模态 / 低延迟观看 / 配准 / 退出 ==" -ForegroundColor Cyan
Write-Host "  Exe: $Exe"
Write-Host "  数据: $DataDir"

try {
    foreach ($p in @($Exe, $Ffmpeg, $Mediamtx, $RgbVideo, $IrVideo, $RgbImage, $IrImage, $WsCheck)) {
        if (-not (Test-Path $p)) { throw "缺少文件: $p" }
    }
    foreach ($m in @("rgbir_model.onnx", "yolo11rgb.onnx", "yolo11ir.onnx", "lhrf.onnx", "vlfire.onnx")) {
        if (-not (Test-Path (Join-Path $ModelDir $m))) { throw "缺少模型: $m" }
    }
    $probe = & curl.exe -s -m 2 "$baseUrl/api/health"
    if ($LASTEXITCODE -eq 0 -and ($probe -join "")) { throw "端口 $Port 已有服务在跑，请先停止或换 -Port" }
    $busy = (& netstat -ano | Select-String ":8555 .*LISTENING|:9996 .*LISTENING") -join "; "
    if ($busy) { throw "测试 MediaMTX 端口已被占用（8555/9996）: $busy" }

    New-Item -ItemType Directory -Force -Path $DataDir | Out-Null

    Write-Host "`n[基础] 启动服务" -ForegroundColor Yellow
    $env:FIREGUARD_DATA_DIR = $DataDir
    $env:FIREGUARD_PORT = "$Port"
    $env:FIREGUARD_RESOURCE_DIR = $ResourceDir
    # ONNX Runtime 动态库：优先使用便携包里的运行时（与 onnxruntime_providers_shared.dll 同目录）
    $ortDll = Join-Path $repo "dist\FireGuard\onnxruntime.dll"
    if (-not (Test-Path $ortDll)) {
        $ortDll = Join-Path (Split-Path $Exe -Parent) "onnxruntime.dll"
    }
    if (Test-Path $ortDll) { $env:ONNXRUNTIME_DLL = $ortDll }
    $ortDir = Split-Path $ortDll -Parent
    if (Test-Path $ortDir) { $env:PATH = "$ortDir;$env:PATH" }
    $env:RECORD_RAW_HLS = "0"
    # 验收在数秒内连续上传 3 个模型 + 1 次幂等重试（共 4 次 POST /models），高于默认突发 3；
    # 仅放宽压测所需的上传桶，登录/注册/日志限流仍按默认策略生效。
    $env:RATELIMIT_UPLOAD_BURST = "20"
    $env:RATELIMIT_UPLOAD_PER_MIN = "60"

    $serverProc = Start-Process -FilePath $Exe -ArgumentList "--no-open", "--keep-alive" -PassThru -WindowStyle Hidden
    if (-not (Wait-Health 30)) { throw "服务启动失败，检查 $DataDir\logs\fireguardd.log" }
    Add-Result "基础" "服务启动" $true "port=$Port"

    # X1：重复启动应明确提示已运行（非交互模式不弹框，直接报错退出）
    $dupOut = Join-Path $DataDir "dup_start.txt"
    $dupArgs = @("--no-open", "--keep-alive")
    $dup = Start-Process -FilePath $Exe -ArgumentList $dupArgs -PassThru -WindowStyle Hidden -RedirectStandardError $dupOut -RedirectStandardOutput (Join-Path $DataDir "dup_out.txt")
    $dupExited = $dup.WaitForExit(12000)
    $dupText = if (Test-Path $dupOut) { ((Get-Content $dupOut -Encoding UTF8 -ErrorAction SilentlyContinue) -join " ").Trim() } else { "" }
    Add-Result "退出" "X1 重复启动提示已在运行" ($dupExited -and ($dupText -match "已在运行|占用")) ("exited={0} msg={1}" -f $dupExited, ($dupText -replace "\s+", " "))
    if (-not $dupExited) { try { $dup.Kill() } catch { } }

    Write-Host "`n[基础] 管理员登录（内置 fireadmin）" -ForegroundColor Yellow
    $authFile = Write-JsonFile "auth_admin.json" (@{ username = "fireadmin"; password = "fireadmin" } | ConvertTo-Json -Compress)
    $login = Invoke-Api "POST" "/api/auth/login" @("-H", "Content-Type: application/json", "-d", "@$authFile") | ConvertFrom-Json
    $token = $login.access_token
    $me = Invoke-Api "GET" "/api/auth/me" | ConvertFrom-Json
    Add-Result "基础" "内置超管登录" (($null -ne $token) -and (@($me.roles) -contains "system_admin")) "roles=$($me.roles -join ',')"

    Write-Host "`n[基础] 上传模型" -ForegroundColor Yellow
    $typesDual = Write-JsonFile "types_model_dual.json" '["rgb","ir"]'
    $typesRgb = Write-JsonFile "types_model_rgb.json" '["rgb"]'
    $typesIr = Write-JsonFile "types_model_ir.json" '["ir"]'
    $mDual = Invoke-Api "POST" "/api/models" @(
        "-F", "file=@$(Join-Path $ModelDir 'rgbir_model.onnx');type=application/octet-stream",
        "-F", "name=RGBIR-双光模型", "-F", "input_types=<$typesDual", "-F", "description=TC-modalities"
    ) | ConvertFrom-Json
    $mRgb = Invoke-Api "POST" "/api/models" @(
        "-F", "file=@$(Join-Path $ModelDir 'yolo11rgb.onnx');type=application/octet-stream",
        "-F", "name=YOLO11-RGB", "-F", "input_types=<$typesRgb", "-F", "description=TC-modalities"
    ) | ConvertFrom-Json
    $mIr = Invoke-Api "POST" "/api/models" @(
        "-F", "file=@$(Join-Path $ModelDir 'yolo11ir.onnx');type=application/octet-stream",
        "-F", "name=YOLO11-IR", "-F", "input_types=<$typesIr", "-F", "description=TC-modalities"
    ) | ConvertFrom-Json
    $mLhrf = Invoke-Api "POST" "/api/models" @(
        "-F", "file=@$(Join-Path $ModelDir 'lhrf.onnx');type=application/octet-stream",
        "-F", "name=LHRF-YOLO", "-F", "input_types=<$typesRgb", "-F", "description=TC-modalities"
    ) | ConvertFrom-Json
    $mVlfire = Invoke-Api "POST" "/api/models" @(
        "-F", "file=@$(Join-Path $ModelDir 'vlfire.onnx');type=application/octet-stream",
        "-F", "name=MVLFireNet", "-F", "input_types=<$typesRgb", "-F", "description=TC-modalities"
    ) | ConvertFrom-Json
    $models["rgbir"] = $mDual.id; $models["rgb"] = $mRgb.id; $models["ir"] = $mIr.id
    $models["lhrf"] = $mLhrf.id; $models["vlfire"] = $mVlfire.id
    Add-Result "基础" "五个模型上传成功" ([bool]$mDual.id -and [bool]$mRgb.id -and [bool]$mIr.id -and [bool]$mLhrf.id -and [bool]$mVlfire.id) `
        ("rgbir={0} rgb={1} ir={2} lhrf={3} vlfire={4}" -f (@($mDual.class_names) -join ","), (@($mRgb.class_names) -join ","), (@($mIr.class_names) -join ","), (@($mLhrf.class_names) -join ","), (@($mVlfire.class_names) -join ","))

    # 模型上传幂等：同一 upload_id 重复提交（模拟服务端已保存但响应丢失后重试）只创建一个模型
    $idemId = [guid]::NewGuid().ToString()
    $idemFile = Write-JsonFile "types_idem.json" '["rgb"]'
    $idem1 = Invoke-Api "POST" "/api/models" @(
        "-F", "file=@$(Join-Path $ModelDir 'yolo11rgb.onnx');type=application/octet-stream",
        "-F", "name=幂等测试模型", "-F", "input_types=<$idemFile", "-F", "upload_id=$idemId"
    ) | ConvertFrom-Json
    $idem2 = Invoke-Api "POST" "/api/models" @(
        "-F", "file=@$(Join-Path $ModelDir 'yolo11rgb.onnx');type=application/octet-stream",
        "-F", "name=幂等测试模型", "-F", "input_types=<$idemFile", "-F", "upload_id=$idemId"
    ) @(200) | ConvertFrom-Json
    Add-Result "基础" "模型上传幂等（同 upload_id 重复提交不重复创建）" (($idem1.id -eq $idem2.id) -and [bool]$idem1.id) "id=$($idem1.id)"
    $null = Invoke-Api "DELETE" "/api/models/$($idem1.id)" @() @(200)

    Write-Host "`n[基础] 启动测试 MediaMTX 并推两路 RTSP" -ForegroundColor Yellow
    # 优先用内网 IPv4：后端出站策略默认拒绝 loopback（避免 SSRF 探测本机）；若没有可用内网地址则退回 loopback（测试环境允许）。
    $streamHost = $null
    $connected = Get-NetIPConfiguration -ErrorAction SilentlyContinue | Where-Object { $_.IPv4Address -and $_.IPv4DefaultGateway }
    foreach ($c in $connected) {
        $ip = $c.IPv4Address.IPAddress
        if ($ip -notlike "127.*" -and $ip -notlike "169.254.*") { $streamHost = $ip; break }
    }
    if (-not $streamHost) { $streamHost = "127.0.0.1" }
    $rtspBase = "rtsp://${streamHost}:8555"
    $mtxCfg = Join-Path $DataDir "mediamtx_test.yaml"
    @(
        "logLevel: warn",
        "rtspTransports: [tcp]",
        "rtspAddress: ${streamHost}:8555",
        "api: yes",
        "apiAddress: 127.0.0.1:9996",
        "rtmp: no",
        "srt: no",
        "hls: no",
        "webrtc: no",
        "paths:",
        "  all:",
        "    source: publisher"
    ) | Set-Content -Path $mtxCfg -Encoding ascii
    $mtxProc = Start-Process -FilePath $Mediamtx -ArgumentList $mtxCfg -PassThru -WindowStyle Hidden
    if (-not (Wait-MtxApi)) { throw "测试 MediaMTX 启动失败" }

    $enc = @("-an", "-c:v", "libx264", "-preset", "ultrafast", "-tune", "zerolatency",
        "-g", "15", "-pix_fmt", "yuv420p", "-f", "rtsp", "-rtsp_transport", "tcp")
    # 视频源按 320x180 缩放输出，降低推流与测试开销（与检测配方一致）；双光配准与分辨率无关（都归一到检测帧坐标系）。
    # 从 testdata 长视频里截取一段 16 秒（9s~25s，包含第 12.6s 的烟雾/火焰画面）做循环推流：
    # 这样无论哪个用例何时开始，十几秒内都会稳定经过有目标的画面，避免判分受长视频进度影响。
    $rgbClip = Join-Path $DataDir "clip_rgb.mp4"
    $irClip = Join-Path $DataDir "clip_ir.mp4"
    & $Ffmpeg -hide_banner -loglevel error -y -ss 9 -t 16 -i $RgbVideo -vf "scale=640:360" -r 15 -c:v libx264 -preset ultrafast -g 15 -pix_fmt yuv420p -an $rgbClip
    if ($LASTEXITCODE -ne 0) { throw "截取 RGB 测试片段失败" }
    & $Ffmpeg -hide_banner -loglevel error -y -ss 9 -t 16 -i $IrVideo -vf "scale=640:360" -r 15 -c:v libx264 -preset ultrafast -g 15 -pix_fmt yuv420p -an $irClip
    if ($LASTEXITCODE -ne 0) { throw "截取 IR 测试片段失败" }
    $streamProcs += Start-Process -FilePath $Ffmpeg -PassThru -WindowStyle Hidden `
        -ArgumentList (@("-hide_banner", "-loglevel", "error", "-re", "-stream_loop", "-1", "-i", $rgbClip) + $enc + @("$rtspBase/tc_rgb"))
    $streamProcs += Start-Process -FilePath $Ffmpeg -PassThru -WindowStyle Hidden `
        -ArgumentList (@("-hide_banner", "-loglevel", "error", "-re", "-stream_loop", "-1", "-i", $irClip) + $enc + @("$rtspBase/tc_ir"))
    $ready = (Wait-RtspPath "tc_rgb") -and (Wait-RtspPath "tc_ir")
    Add-Result "基础" "两路 RTSP 推流就绪（$rtspBase）" $ready
    if (-not $ready) { throw "RTSP 未就绪" }

    Write-Host "`n[基础] 创建告警规则（供告警证据/处置流程验收）" -ForegroundColor Yellow
    $ruleFile = Write-JsonFile "rule_fire.json" '{"rules":[{"id":"tc-fire-alert","name":"验收-火焰告警","enabled":true,"target_classes":["fire"],"min_duration_ms":0,"min_count":1,"debounce_ms":1000,"severity":"warning"}]}'
    $ruleResp = Invoke-Api "POST" "/api/rules" @("-H", "Content-Type: application/json", "-d", "@$ruleFile") | ConvertFrom-Json
    Add-Result "基础" "创建火焰告警规则" ([bool]$ruleResp.created) "created=$($ruleResp.created)"

    # ---------- 流任务用例 ----------
    Run-StreamCase -CaseId "M1" -Label "多模态双源三模型（MCDF：rgbir + lhrf + vlfire）" -InputTypes @("rgb", "ir") -ModelKeys @("rgbir", "lhrf", "vlfire") -Sources @("$rtspBase/tc_rgb", "$rtspBase/tc_ir") -Dual
    Run-StreamCase -CaseId "M2" -Label "多模态双源 + 单应配准（IR→主路）" -InputTypes @("rgb", "ir") -ModelKeys @("rgbir", "rgb") -Sources @("$rtspBase/tc_rgb", "$rtspBase/tc_ir") -Homography "1.02,0,6,0,1.02,-4,0,0" -Dual
    Run-StreamCase -CaseId "S1" -Label "单模态 RGB（yolo11rgb）" -InputTypes @("rgb") -ModelKeys @("rgb") -Sources @("$rtspBase/tc_rgb")
    Run-StreamCase -CaseId "S2" -Label "单模态 IR（yolo11ir）" -InputTypes @("ir") -ModelKeys @("ir") -Sources @("$rtspBase/tc_ir")

    # ---------- 图片用例 ----------
    Run-ImageCase -CaseId "I1" -Label "单模态图片 RGB（yolo11rgb）" -InputTypes @("rgb") -ModelKeys @("rgb") -RgbImagePath $RgbImage
    Run-ImageCase -CaseId "I2" -Label "单模态图片 IR（yolo11ir）" -InputTypes @("ir") -ModelKeys @("ir") -IrImagePath $IrImage
    Run-ImageCase -CaseId "MI1" -Label "多模态图片三模型（MCDF：rgbir + lhrf + vlfire）" -InputTypes @("rgb", "ir") -ModelKeys @("rgbir", "lhrf", "vlfire") -RgbImagePath $RgbImage -IrImagePath $IrImage

    # ---------- 视频用例（取 3 秒片段控制耗时；双光视频按 RGB+IR 成对输入） ----------
    $vRgbClip = Join-Path $DataDir "video_rgb_3s.mp4"
    $vIrClip = Join-Path $DataDir "video_ir_3s.mp4"
    & $Ffmpeg -hide_banner -loglevel error -y -ss 9 -t 3 -i $RgbVideo -vf "scale=640:360" -r 15 -c:v libx264 -preset ultrafast -pix_fmt yuv420p -an $vRgbClip
    & $Ffmpeg -hide_banner -loglevel error -y -ss 9 -t 3 -i $IrVideo -vf "scale=640:360" -r 15 -c:v libx264 -preset ultrafast -pix_fmt yuv420p -an $vIrClip
    Run-VideoCase -CaseId "V1" -Label "单模态视频 RGB（yolo11rgb）" -InputTypes @("rgb") -ModelKeys @("rgb") -RgbVideoPath $vRgbClip
    Run-VideoCase -CaseId "MV1" -Label "多模态视频三模型（MCDF：rgbir + lhrf + vlfire）" -InputTypes @("rgb", "ir") -ModelKeys @("rgbir", "lhrf", "vlfire") -RgbVideoPath $vRgbClip -IrVideoPath $vIrClip

    # ---------- 权限与组织共享 ----------
    Write-Host "`n[RBAC] 角色自动编号 / 组织共享任务" -ForegroundColor Cyan
    $autoRoleFile = Write-JsonFile "role_auto.json" '{"name":"验收自动编号角色","description":"","actions":["task_read"],"data_scope":"org_self"}'
    $autoRole = Invoke-Api "POST" "/api/roles" @("-H", "Content-Type: application/json", "-d", "@$autoRoleFile") | ConvertFrom-Json
    Add-Result "RBAC" "新建角色自动生成角色代码" ($autoRole.code -like "role_*") "code=$($autoRole.code)"
    $null = Invoke-Api "DELETE" "/api/roles/$($autoRole.code)" @() @(200)

    $orgFile = Write-JsonFile "org_auto.json" '{"name":"验收共享组织"}'
    $org = Invoke-Api "POST" "/api/organizations" @("-H", "Content-Type: application/json", "-d", "@$orgFile") | ConvertFrom-Json
    Add-Result "RBAC" "新建组织自动生成组织 ID" ($org.id -like "org_*") "id=$($org.id)"
    # 父组织留空：自动挂到隐藏默认根组织，不再因“已有根节点”被拒绝。
    $rootOrgFile = Write-JsonFile "org_root_child.json" '{"name":"验收顶级组织"}'
    $rootOrg = Invoke-Api "POST" "/api/organizations" @("-H", "Content-Type: application/json", "-d", "@$rootOrgFile") | ConvertFrom-Json
    $orgList = Invoke-Api "GET" "/api/organizations" | ConvertFrom-Json
    $orgItems = @($orgList.items)
    $hasHiddenRoot = (@($orgItems | Where-Object { $_.id -eq "org_root" }).Count -eq 0)
    Add-Result "RBAC" "父组织留空默认挂到隐藏根组织（列表不返回 org_root）" (($null -ne $rootOrg.id) -and $hasHiddenRoot) ("id=$($rootOrg.id) hiddenRoot=$hasHiddenRoot count=$($orgItems.Count)")
    # 组织下有成员时禁止删除（避免删除后成员页残留孤立组织 ID）。
    $delOrgCode = & curl.exe -s -o "$DataDir\del_org.json" -w "%{http_code}" -X DELETE "$baseUrl/api/organizations/$($rootOrg.id)" -H "Authorization: Bearer $token"
    Add-Result "RBAC" "删除空组织（无成员无任务）成功" ($delOrgCode -eq "200") "code=$delOrgCode"
    $adminAccessFile = Write-JsonFile "admin_org.json" (@{ org_id = $org.id; roles = @("system_admin") } | ConvertTo-Json -Compress)
    $adminUpdated = Invoke-Api "PUT" "/api/users/builtin-fireadmin/access" @("-H", "Content-Type: application/json", "-d", "@$adminAccessFile") | ConvertFrom-Json
    Add-Result "RBAC" "内置超管可设置所属组织且角色固定" (($adminUpdated.org_id -eq $org.id) -and (@($adminUpdated.roles) -join ',') -eq "system_admin") "org=$($adminUpdated.org_id) roles=$(@($adminUpdated.roles) -join ',')"
    $delBusyCode = & curl.exe -s -o "$DataDir\del_busy.json" -w "%{http_code}" -X DELETE "$baseUrl/api/organizations/$($org.id)" -H "Authorization: Bearer $token"
    Add-Result "RBAC" "组织下有成员时删除返回 409（不残留孤立组织 ID）" ($delBusyCode -eq "409") "code=$delBusyCode"

    $shareUser = "share_$stamp"
    $regFile = Write-JsonFile "reg_share.json" (@{ username = $shareUser; password = "secret123" } | ConvertTo-Json -Compress)
    $reg = Invoke-Api "POST" "/api/auth/register" @("-H", "Content-Type: application/json", "-d", "@$regFile") | ConvertFrom-Json
    $shareAccessFile = Write-JsonFile "share_access.json" (@{ org_id = $org.id; roles = @("operator") } | ConvertTo-Json -Compress)
    $null = Invoke-Api "PUT" "/api/users/$($reg.id)/access" @("-H", "Content-Type: application/json", "-d", "@$shareAccessFile") | ConvertFrom-Json
    $loginFile = Write-JsonFile "login_share.json" (@{ username = $shareUser; password = "secret123" } | ConvertTo-Json -Compress)
    $oldToken = $token
    $token = $null
    $shareLogin = Invoke-Api "POST" "/api/auth/login" @("-H", "Content-Type: application/json", "-d", "@$loginFile") | ConvertFrom-Json
    $token = $shareLogin.access_token
    $shareTasks = Invoke-Api "GET" "/api/tasks?limit=20" | ConvertFrom-Json
    $shareCount = @($shareTasks.items).Count
    Add-Result "RBAC" "同组织新账号可见超管创建的任务" ($shareCount -ge 1) "count=$shareCount total=$($shareTasks.total)"
    $shareToken = $shareLogin.access_token
    $wsTaskId = @($shareTasks.items)[0].id
    $token = $oldToken
    # 同组织成员共享任务的 WS 鉴权：/ws/stream 必须与 REST/HLS 一致（按数据范围可见），
    # 否则同组织成员画面正常但 WS 一直 403，播放器停在“网络不稳定，尝试重连中”。
    $outOrgFile = Write-JsonFile "org_out.json" '{"name":"验收外部组织"}'
    $outOrg = Invoke-Api "POST" "/api/organizations" @("-H", "Content-Type: application/json", "-d", "@$outOrgFile") | ConvertFrom-Json
    $outUser = "out_$stamp"
    $outRegFile = Write-JsonFile "reg_out.json" (@{ username = $outUser; password = "secret123" } | ConvertTo-Json -Compress)
    $outReg = Invoke-Api "POST" "/api/auth/register" @("-H", "Content-Type: application/json", "-d", "@$outRegFile") | ConvertFrom-Json
    $outAccessFile = Write-JsonFile "out_access.json" (@{ org_id = $outOrg.id; roles = @("operator") } | ConvertTo-Json -Compress)
    $null = Invoke-Api "PUT" "/api/users/$($outReg.id)/access" @("-H", "Content-Type: application/json", "-d", "@$outAccessFile") | ConvertFrom-Json
    $outLoginFile = Write-JsonFile "login_out.json" (@{ username = $outUser; password = "secret123" } | ConvertTo-Json -Compress)
    $outLogin = Invoke-Api "POST" "/api/auth/login" @("-H", "Content-Type: application/json", "-d", "@$outLoginFile") | ConvertFrom-Json
    $wsCheckScript = Join-Path $repo "scripts\check_ws_shared.mjs"
    $wsRaw = & node $wsCheckScript $baseUrl $oldToken $shareToken $outLogin.access_token $wsTaskId 2>&1
    $wsCode = $LASTEXITCODE
    $wsText = ($wsRaw -join "`n")
    $wsJson = $null
    try { $wsJson = $wsText | ConvertFrom-Json } catch { }
    Add-Result "RBAC" "同组织成员可建立任务 WS（属主/成员 101，外部组织拒绝）" ([bool]$wsJson.ok -and $wsCode -eq 0) $wsText
    # 多角色权限取并集：审计管理员 + 操作员可并存，不再按“冲突”拦截。
    $unionAccessFile = Write-JsonFile "union_roles.json" (@{ org_id = $org.id; roles = @("audit_admin", "operator") } | ConvertTo-Json -Compress)
    $unionUpdated = Invoke-Api "PUT" "/api/users/$($reg.id)/access" @("-H", "Content-Type: application/json", "-d", "@$unionAccessFile") | ConvertFrom-Json
    $unionRoles = @($unionUpdated.roles) -join ","
    Add-Result "RBAC" "多角色权限取并集（审计管理员+操作员并存不报冲突）" ($unionRoles -eq "audit_admin,operator") "roles=$unionRoles"

    # ---------- 显式退出 ----------
    Write-Host "`n[X2] 显式退出接口" -ForegroundColor Cyan
    $shutdownResp = Invoke-Api "POST" "/api/system/shutdown" @("-H", "Origin: $baseUrl") @(200)
    $exited = $serverProc.WaitForExit(12000)
    $deadline = (Get-Date).AddSeconds(6)
    $stillAlive = $true
    while ((Get-Date) -lt $deadline) {
        $h = & curl.exe -s -m 1 "$baseUrl/api/health"
        if ($LASTEXITCODE -ne 0) { $stillAlive = $false; break }
        Start-Sleep -Milliseconds 300
    }
    Add-Result "退出" "X2 /api/system/shutdown 进程退出并释放端口" ($exited -and (-not $stillAlive)) ("exit={0} portReleased={1}" -f $exited, (-not $stillAlive))
} catch {
    Add-Result "异常" "脚本中断" $false "$_"
} finally {
    # 清理：服务优雅退出 → 强杀兜底；推流与测试 MediaMTX 关闭；临时目录删除
    try {
        if ($serverProc -and -not $serverProc.HasExited) {
            & curl.exe -s -m 2 -X POST "$baseUrl/api/system/shutdown" -H "Origin: $baseUrl" | Out-Null
            if (-not $serverProc.WaitForExit(8000)) { try { $serverProc.Kill() } catch { } }
        }
    } catch { }
    foreach ($p in $streamProcs) { try { if ($p -and -not $p.HasExited) { $p.Kill() } } catch { } }
    try { if ($mtxProc -and -not $mtxProc.HasExited) { $mtxProc.Kill() } } catch { }
    Start-Sleep -Milliseconds 500
    # 兜底清理本脚本数据目录下的残留子进程（按命令行包含数据目录匹配）
    if (-not $KeepData) {
        Start-Sleep -Milliseconds 500
        if (Test-Path $DataDir) {
            try { [System.IO.Directory]::Delete($DataDir, $true) } catch { }
        }
    }
    foreach ($key in @("FIREGUARD_DATA_DIR", "FIREGUARD_PORT", "FIREGUARD_RESOURCE_DIR", "ONNXRUNTIME_DLL", "RECORD_RAW_HLS", "LIVE_LOW_LATENCY", "IR_HOMOGRAPHY", "FIREGUARD_DISPATCH_MODE", "RATELIMIT_UPLOAD_BURST", "RATELIMIT_UPLOAD_PER_MIN")) {
        if ($savedEnv.ContainsKey($key)) { [Environment]::SetEnvironmentVariable($key, $savedEnv[$key], "Process") }
        else { [Environment]::SetEnvironmentVariable($key, $null, "Process") }
    }
}

Write-Host ""
$total = $results.Count
$failed = @($results | Where-Object { -not $_.Ok })
Write-Host "== 汇总：$($total - $failed.Count)/$total 通过 ==" -ForegroundColor $(if ($failed.Count -eq 0) { "Green" } else { "Red" })
if ($failed.Count -gt 0) {
    foreach ($f in $failed) { Write-Host ("  FAIL [{0}] {1} — {2}" -f $f.Group, $f.Item, $f.Detail) -ForegroundColor Red }
    exit 1
}
exit 0
