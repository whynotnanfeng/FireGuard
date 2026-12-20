# FireGuard 回归用例 TC-RGBIR-01：双光双模型融合视频流
#
# 一次跑完：启动服务 -> 注册 -> 上传两个模型 -> 推两路 RTSP -> 建任务 -> 执行
#          -> 采集性能指标 -> 判定检测/融合 -> 停止并清理。
#
# 检查四类：性能（P1-P4/P7）、检测（D1-D5/D9-D11）、融合（F1-F3/F7）、证据导出；
# P5/P6、D6-D8、F4-F6 需人工目视。
#
# 用法：
#   powershell -ExecutionPolicy Bypass -File scripts\test_rgbir_case.ps1
#   powershell -ExecutionPolicy Bypass -File scripts\test_rgbir_case.ps1 -KeepData
#   powershell -ExecutionPolicy Bypass -File scripts\test_rgbir_case.ps1 -SkipStreams
#
# 退出码：0 = 自动判定项全部通过，1 = 有失败项。
#
# 推流拓扑：脚本用 bin\mediamtx.exe 另起一个测试实例（8555/9996，仅本机、允许匿名发布），
# 绑定本机内网 IPv4 并把该地址作为任务源。后端自带实例带随机凭据且拒绝 loopback 源。

param(
    [string]$Exe = "",
    [string]$RgbVideo = "",
    [string]$IrVideo = "",
    [string]$RgbModel = "",
    [string]$IrModel = "",
    [string]$Ffmpeg = "",
    # 测试专用 MediaMTX（8555/9996，允许匿名发布）。默认取 exe 同目录的 bin\mediamtx.exe。
    [string]$Mediamtx = "",
    # 推流监听/源地址使用的内网 IPv4；留空自动选第一个 RFC1918 地址。
    # 后端出站策略拒绝 loopback，内网地址与真实摄像头场景一致。
    [string]$StreamHost = "",
    [int]$Port = 8090,
    [double]$Threshold = 0.45,
    [int]$WaitSeconds = 90,
    # 性能阈值：超过即判失败（GPU 基线 82-86ms，CPU 基线 190-235ms）
    [double]$MaxInferMs = 400,
    [double]$MaxFirstFrameSec = 40,
    # 复用 8554 上已有的 tc_rgb / tc_ir 两路流，不自己推流
    [switch]$SkipStreams,
    # 保留数据目录（日志、录像、抽帧），便于排查
    [switch]$KeepData
)

$ErrorActionPreference = "Stop"
$repo = Split-Path -Parent $PSScriptRoot
if (-not $Exe)      { $Exe      = Join-Path $repo "dist\FireGuard\FireGuard.exe" }
if (-not $RgbVideo) { $RgbVideo = Join-Path $repo "testdata\video\video2_RGB.MP4" }
if (-not $IrVideo)  { $IrVideo  = Join-Path $repo "testdata\video\video2_T.mp4" }
if (-not $RgbModel) { $RgbModel = Join-Path $repo "testdata\model\yolo11rgb.onnx" }
if (-not $IrModel)  { $IrModel  = Join-Path $repo "testdata\model\rgbir_model.onnx" }
if (-not $Ffmpeg)   { $Ffmpeg   = Join-Path $repo "bin\ffmpeg.exe" }
$baseUrl = "http://127.0.0.1:$Port"
# 推流走测试自带的 MediaMTX（8555/9996）：后端实例已启用随机凭据的 internal 鉴权，
# 匿名发布会被拒绝；模拟器拓扑同样是独立实例，这里与之一致。
# 源地址必须是内网 IPv4：后端出站策略拒绝 loopback（与真实摄像头场景一致）。
function Get-LanIPv4 {
    $isPrivate = {
        param($ip)
        $o = $ip.Split(".")
        ($o[0] -eq "10") -or
            ($o[0] -eq "192" -and $o[1] -eq "168") -or
            ($o[0] -eq "172" -and [int]$o[1] -ge 16 -and [int]$o[1] -le 31)
    }
    # 优先带默认网关的已连接网卡，避免选中 WSL/MEmu 这类虚拟交换机地址。
    $connected = Get-NetIPConfiguration -ErrorAction SilentlyContinue |
        Where-Object { $_.IPv4Address -and $_.IPv4DefaultGateway }
    foreach ($c in $connected) {
        $ip = $c.IPv4Address.IPAddress
        if (& $isPrivate $ip) { return $ip }
    }
    $addrs = Get-NetIPAddress -AddressFamily IPv4 -ErrorAction SilentlyContinue |
        Where-Object {
            $_.IPAddress -notlike "127.*" -and $_.IPAddress -notlike "169.254.*" -and
            $_.AddressState -eq "Preferred"
        }
    foreach ($a in $addrs) {
        if (& $isPrivate $a.IPAddress) { return $a.IPAddress }
    }
    return $null
}
if (-not $StreamHost) { $StreamHost = Get-LanIPv4 }
if (-not $StreamHost) { throw "找不到可用的内网 IPv4，请用 -StreamHost 指定推流地址" }
$rtspBase = "rtsp://${StreamHost}:8555"
$mtxApi = "http://127.0.0.1:9996"
$stamp = Get-Date -Format "MMdd-HHmmss"
$dataDir = Join-Path $env:TEMP "fg-tc-rgbir-$stamp"

$results = New-Object System.Collections.ArrayList
$streamProcs = @()
$serverProc = $null
$mtxProc = $null
$token = $null
$taskId = $null
$oldDataDir = $env:FIREGUARD_DATA_DIR
$oldPort = $env:FIREGUARD_PORT
$oldRaw = $env:RECORD_RAW_HLS
# 本用例要覆盖原始证据通道（P7/D9/D9b），而产品默认已关闭原始录制
# （观看走烧框流）。这里显式开启，避免"默认配置下用例恒失败"被误判为回归。
$env:RECORD_RAW_HLS = "1"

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
        # 追加给 curl 的参数：JSON 用 -H/-d，multipart 用 -F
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

function Wait-Health([int]$TimeoutSec = 20) {
    $deadline = (Get-Date).AddSeconds($TimeoutSec)
    while ((Get-Date) -lt $deadline) {
        try {
            $resp = & curl.exe -s -m 2 "$baseUrl/api/health"
            if ($LASTEXITCODE -eq 0 -and $resp -match '"status":"ok"') { return $true }
        } catch { }
        Start-Sleep -Milliseconds 500
    }
    return $false
}

function Wait-RtspPath([string]$Name, [int]$TimeoutSec = 25) {
    $deadline = (Get-Date).AddSeconds($TimeoutSec)
    do {
        $paths = & curl.exe -s -m 2 "$mtxApi/v3/paths/list"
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
    $dir = Join-Path $dataDir "video_storage\$TaskId"
    $m3u8 = Join-Path $dir "stream_$Channel.m3u8"
    if (-not (Test-Path $m3u8)) { return [pscustomobject]@{ Exists = $false; Segments = 0 } }
    $segments = @(Select-String -Path $m3u8 -Pattern '\.ts$').Count
    return [pscustomobject]@{ Exists = $true; Segments = $segments }
}

# 播放列表总时长（秒）：媒体时间漂移的对照基准
function Get-PlaylistSeconds([string]$TaskId, [string]$Channel) {
    $dir = Join-Path $dataDir "video_storage\$TaskId"
    $m3u8 = Join-Path $dir "stream_$Channel.m3u8"
    if (-not (Test-Path $m3u8)) { return -1 }
    $text = Get-Content $m3u8 -Raw -ErrorAction SilentlyContinue
    if (-not $text) { return -1 }
    $sum = 0.0
    foreach ($m in [regex]::Matches($text, '#EXTINF:([\d.]+)')) {
        $sum += [double]$m.Groups[1].Value
    }
    return $sum
}

function Get-ServerLog {
    $logDir = Join-Path $dataDir "logs"
    if (-not (Test-Path $logDir)) { return "" }
    # 优先 fireguardd.log*：logs 下还有 mediamtx_internal.log，按时间取最新会选错文件
    $f = Get-ChildItem $logDir -File -Filter "fireguardd.log*" -ErrorAction SilentlyContinue |
        Sort-Object LastWriteTime | Select-Object -Last 1
    if (-not $f) {
        $f = Get-ChildItem $logDir -File -ErrorAction SilentlyContinue |
            Sort-Object LastWriteTime | Select-Object -Last 1
    }
    if (-not $f) {
        $names = (Get-ChildItem $logDir -File -ErrorAction SilentlyContinue |
            ForEach-Object { "$($_.Name):$($_.Length)" }) -join ", "
        Write-Host "  [warn] logs 目录没有可用日志: $names" -ForegroundColor DarkYellow
        return ""
    }
    # 日志是 UTF-8 无 BOM；5.1 的 Get-Content 默认按 ANSI 读，中文会乱码导致正则失效
    $text = Get-Content $f.FullName -Raw -Encoding UTF8 -ErrorAction SilentlyContinue
    if (-not $text) {
        Write-Host "  [warn] 日志读不到（被占用或为空）: $($f.Name) $($f.Length) 字节" -ForegroundColor DarkYellow
    }
    return $text
}

# 取日志中最后一次匹配的数字（如平均推理耗时）
function Get-LastNumber([string]$Text, [string]$Pattern) {
    $m = [regex]::Matches($Text, $Pattern)
    if ($m.Count -eq 0) { return $null }
    return [double]$m[$m.Count - 1].Groups[1].Value
}

# 同一时刻、同一类别、IoU 超过阈值的框对数量：融合没合并时会明显 > 0
function Measure-SameClassOverlap($records, [double]$IouThreshold = 0.55) {
    $pairs = 0
    $maxIou = 0.0
    $groups = @($records | Group-Object timestamp_ms)
    foreach ($g in $groups) {
        $items = @($g.Group | Where-Object { $_.box -and $_.box.Count -ge 4 })
        for ($i = 0; $i -lt $items.Count; $i++) {
            for ($j = $i + 1; $j -lt $items.Count; $j++) {
                if ($items[$i].class_name -ne $items[$j].class_name) { continue }
                $a = $items[$i].box
                $b = $items[$j].box
                $x1 = [Math]::Max($a[0], $b[0]); $y1 = [Math]::Max($a[1], $b[1])
                $x2 = [Math]::Min($a[2], $b[2]); $y2 = [Math]::Min($a[3], $b[3])
                $iw = [Math]::Max(0, $x2 - $x1); $ih = [Math]::Max(0, $y2 - $y1)
                if ($iw -le 0 -or $ih -le 0) { continue }
                $inter = [double]$iw * $ih
                $areaA = [double]([Math]::Max(0, $a[2] - $a[0])) * [Math]::Max(0, $a[3] - $a[1])
                $areaB = [double]([Math]::Max(0, $b[2] - $b[0])) * [Math]::Max(0, $b[3] - $b[1])
                $union = $areaA + $areaB - $inter
                if ($union -le 0) { continue }
                $iou = $inter / $union
                if ($iou -gt $maxIou) { $maxIou = $iou }
                if ($iou -gt $IouThreshold) { $pairs++ }
            }
        }
    }
    return [pscustomobject]@{ Pairs = $pairs; MaxIou = $maxIou; Frames = $groups.Count }
}

# 抽一帧给人工确认画面里的框（D6-D8 / F4 / F6）
function Export-Frame([string]$TaskId, [string]$Channel, [string]$OutFile) {
    $dir = Join-Path $dataDir "video_storage\$TaskId"
    $segs = Get-ChildItem -Path $dir -Filter "stream_${Channel}*.ts" -ErrorAction SilentlyContinue
    if (-not $segs) { return $false }
    $last = $segs |
        Sort-Object { [int]([regex]::Match($_.BaseName, '(\d+)$').Groups[1].Value) } |
        Select-Object -Last 1
    & $Ffmpeg -hide_banner -loglevel error -y -i $last.FullName -frames:v 1 -vf "scale=800:-1" $OutFile
    return (Test-Path $OutFile)
}

Write-Host ""
Write-Host "== FireGuard TC-RGBIR-01 双光双模型融合 ==" -ForegroundColor Cyan
Write-Host "  服务: $baseUrl   数据: $dataDir"

try {
    foreach ($p in @($Exe, $RgbModel, $IrModel)) {
        if (-not (Test-Path $p)) { throw "缺少文件: $p（先跑 packaging\build_rust.ps1 生成便携包）" }
    }
    if (-not $SkipStreams) {
        foreach ($p in @($Ffmpeg, $RgbVideo, $IrVideo)) {
            if (-not (Test-Path $p)) { throw "缺少文件: $p" }
        }
    }

    $probe = & curl.exe -s -m 2 "$baseUrl/api/health"
    if ($LASTEXITCODE -eq 0 -and $probe) { throw "端口 $Port 已有服务在跑，请先停止或换 -Port" }

    New-Item -ItemType Directory -Force -Path $dataDir | Out-Null

    Write-Host "`n[1/7] 启动服务"
    $env:FIREGUARD_DATA_DIR = $dataDir
    $env:FIREGUARD_PORT = "$Port"
    $serverProc = Start-Process -FilePath $Exe -ArgumentList "--no-open", "--keep-alive" -PassThru -WindowStyle Hidden
    if (-not (Wait-Health 25)) { throw "服务启动失败，检查 $dataDir\logs\fireguardd.log" }
    Add-Result "基础" "服务启动" $true "port=$Port"

    Write-Host "`n[2/7] 注册与登录"
    $user = "tc_$stamp"
    # 5.1 把内联 JSON 传给原生 curl 会剥掉双引号，统一写成文件用 -d @file
    $authFile = Join-Path $dataDir "auth.json"
    Set-Content -Path $authFile -Value (@{ username = $user; password = "tc123456" } | ConvertTo-Json -Compress) -Encoding ascii
    $null = Invoke-Api "POST" "/api/auth/register" @("-H", "Content-Type: application/json", "-d", "@$authFile")
    $login = Invoke-Api "POST" "/api/auth/login" @("-H", "Content-Type: application/json", "-d", "@$authFile") | ConvertFrom-Json
    $token = $login.access_token
    Add-Result "基础" "账号可用" ($null -ne $token)

    Write-Host "`n[3/7] 上传模型"
    $typesDual = Join-Path $dataDir "types_dual.json"
    Set-Content -Path $typesDual -Value '["rgb","ir"]' -Encoding ascii
    $typesRgb = Join-Path $dataDir "types_rgb.json"
    Set-Content -Path $typesRgb -Value '["rgb"]' -Encoding ascii
    $rgbir = Invoke-Api "POST" "/api/models" @(
        "-F", "file=@$IrModel;type=application/octet-stream",
        "-F", "name=RGBIR-双光模型",
        "-F", "input_types=<$typesDual",
        "-F", "description=TC-RGBIR-01"
    ) | ConvertFrom-Json
    $single = Invoke-Api "POST" "/api/models" @(
        "-F", "file=@$RgbModel;type=application/octet-stream",
        "-F", "name=YOLO11-RGB",
        "-F", "input_types=<$typesRgb",
        "-F", "description=TC-RGBIR-01"
    ) | ConvertFrom-Json
    $rgbirClasses = @($rgbir.class_names)
    $singleClasses = @($single.class_names)
    Add-Result "融合" "模型类别可解析" (($rgbirClasses.Count -gt 0) -and ($singleClasses.Count -gt 0)) `
        "rgbir=[$($rgbirClasses -join ',')] rgb=[$($singleClasses -join ',')]"

    Write-Host "`n[4/7] 推流"
    if ($SkipStreams) {
        if (-not (Wait-MtxApi)) {
            throw "复用模式需要 $mtxApi 上已有测试 MediaMTX 与 tc_rgb/tc_ir 两路流"
        }
        Add-Result "基础" "复用已有视频流" $true "$rtspBase/tc_rgb; $rtspBase/tc_ir"
    } else {
        if (-not $Mediamtx) { $Mediamtx = Join-Path (Split-Path $Exe -Parent) "bin\mediamtx.exe" }
        if (-not (Test-Path $Mediamtx)) { throw "缺少文件: $Mediamtx（先跑 packaging\build_rust.ps1 生成便携包）" }
        $busy = (& netstat -ano | Select-String ":8555 .*LISTENING|:9996 .*LISTENING") -join "; "
        if ($busy) { throw "测试 MediaMTX 端口已被占用（8555/9996）: $busy" }
        # 仅本机、仅测试：开放匿名发布，避免依赖后端实例随机生成的 API 凭据。
        $mtxCfg = Join-Path $dataDir "mediamtx_test.yaml"
        @(
            "logLevel: warn",
            "rtspTransports: [tcp]",
            "rtspAddress: ${StreamHost}:8555",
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
        if (-not (Wait-MtxApi)) { throw "测试 MediaMTX 启动失败（检查 $Mediamtx 与 8555/9996 端口）" }
        # 参数顺序很关键：-f rtsp / -rtsp_transport 是输出选项，必须在 -i 之后。
        # 放在 -i 前面会被当成输入格式，ffmpeg 直接读不了 MP4。
        # GOP=1s：原始通道是 -c:v copy，HLS 只能按关键帧切分。GOP 过长会让
        # P7（原始分片增长）在短采样窗口内看起来停滞，与真实摄像头 1–2s GOP 也不符。
        $enc = @("-an", "-c:v", "libx264", "-preset", "ultrafast", "-tune", "zerolatency",
            "-g", "15", "-pix_fmt", "yuv420p", "-f", "rtsp", "-rtsp_transport", "tcp")
        # 不用 -RedirectStandardError：PS 5.1 在同时存在 HTTPS_PROXY/https_proxy 时
        # 会抛"字典中的关键字已添加"，这是它的已知缺陷。
        $streamProcs += Start-Process -FilePath $Ffmpeg -PassThru -WindowStyle Hidden `
            -ArgumentList (@("-hide_banner", "-loglevel", "error", "-re", "-stream_loop", "-1", "-i", $RgbVideo) + $enc + @("$rtspBase/tc_rgb"))
        $streamProcs += Start-Process -FilePath $Ffmpeg -PassThru -WindowStyle Hidden `
            -ArgumentList (@("-hide_banner", "-loglevel", "error", "-re", "-stream_loop", "-1", "-i", $IrVideo) + $enc + @("$rtspBase/tc_ir"))
        $ready = (Wait-RtspPath "tc_rgb") -and (Wait-RtspPath "tc_ir")
        Add-Result "基础" "两路 RTSP 就绪" $ready
        if (-not $ready) {
            $portOwner = (& netstat -ano | Select-String ":8555 .*LISTENING") -join "; "
            $exited = @($streamProcs | Where-Object { $_.HasExited } | ForEach-Object { $_.ExitCode }) -join ","
            throw "RTSP 未就绪（8555 占用: $portOwner；ffmpeg 退出码: $exited）"
        }
    }

    Write-Host "`n[5/7] 创建任务"
    $modelIds = @(
        @{ model_id = $rgbir.id; weight = 1.0; enabled_classes = @(); per_class_thresholds = @{} },
        @{ model_id = $single.id; weight = 1.0; enabled_classes = @(); per_class_thresholds = @{} }
    ) | ConvertTo-Json -Depth 6 -Compress
    $modelIdsFile = Join-Path $dataDir "model_ids.json"
    Set-Content -Path $modelIdsFile -Value $modelIds -Encoding ascii
    $fusionFile = Join-Path $dataDir "fusion.json"
    Set-Content -Path $fusionFile -Value '{"wbf_iou_threshold":0.55}' -Encoding ascii
    # curl 的 -F 把 ";" 当属性分隔符，两路地址必须从文件读，否则只剩第一段
    $srcFile = Join-Path $dataDir "source_url.txt"
    Set-Content -Path $srcFile -Value "$rtspBase/tc_rgb;$rtspBase/tc_ir" -Encoding ascii

    $taskJson = Invoke-Api "POST" "/api/tasks" @(
        "-F", "name=TC-RGBIR-01 双光双模型 $stamp",
        "-F", "task_type=stream",
        "-F", "input_types=<$typesDual",
        "-F", "source_type=rtsp",
        "-F", "source_url=<$srcFile",
        "-F", "model_id=$($rgbir.id)",
        "-F", "model_ids=<$modelIdsFile",
        "-F", "fusion_config=<$fusionFile",
        "-F", "threshold=$Threshold",
        "-F", "use_gpu=true",
        "-F", "record_retention_days=30",
        "-F", "video_retention_hours=12",
        "-F", "description=自动回归用例"
    ) | ConvertFrom-Json
    $taskId = $taskJson.id
    Add-Result "基础" "任务创建" ([bool]$taskId) "id=$taskId"

    Write-Host "`n[6/8] 执行并采集指标（P1/P3/P4）"
    $execStart = Get-Date
    $null = Invoke-Api "POST" "/api/tasks/$taskId/execute" @() @(200)
    $deadline = $execStart.AddSeconds($WaitSeconds)
    $rgb = $null; $ir = $null; $rawRgb = $null; $rawIr = $null; $task = $null; $firstFrameSec = -1
    do {
        Start-Sleep -Seconds 2
        $task = Invoke-Api "GET" "/api/tasks/$taskId" | ConvertFrom-Json
        $rgb = Get-M3u8Info $taskId "annotated"
        $ir = Get-M3u8Info $taskId "ir_annotated"
        $rawRgb = Get-M3u8Info $taskId "rgb"
        $rawIr = Get-M3u8Info $taskId "ir"
        if ($task.status -eq "running" -and $rgb.Segments -gt 0 -and $ir.Segments -gt 0) {
            $firstFrameSec = ((Get-Date) - $execStart).TotalSeconds
            break
        }
    } while ((Get-Date) -lt $deadline)

    Add-Result "检测" "D1 任务运行中" ($task.status -eq "running") "status=$($task.status) err=$($task.error_msg)"
    Add-Result "检测" "D2 RGB 标注流" ($rgb.Exists -and $rgb.Segments -gt 0) "分片=$($rgb.Segments)"
    Add-Result "检测" "D3 IR 标注流" ($ir.Exists -and $ir.Segments -gt 0) "分片=$($ir.Segments)"
    # 观看通道默认走原始流 + 前端叠框；原始分片缺失说明回退到了烧框流。
    Add-Result "检测" "D9 原始观看流（RGB）" ($rawRgb.Exists -and $rawRgb.Segments -gt 0) "分片=$($rawRgb.Segments)"
    Add-Result "检测" "D9b 原始观看流（IR）" ($rawIr.Exists -and $rawIr.Segments -gt 0) "分片=$($rawIr.Segments)"
    Add-Result "性能" "P1 首次出画面 ≤ ${MaxFirstFrameSec}s" `
        ($firstFrameSec -ge 0 -and $firstFrameSec -le $MaxFirstFrameSec) `
        $(if ($firstFrameSec -ge 0) { ("{0:N1}s" -f $firstFrameSec) } else { "超时未出片" })

    if ($firstFrameSec -ge 0) {
        $seg1 = (Get-M3u8Info $taskId "annotated").Segments
        Start-Sleep -Seconds 5
        $seg2 = (Get-M3u8Info $taskId "annotated").Segments
        $rate = ($seg2 - $seg1) / 5.0
        Add-Result "性能" "P4 分片持续增长 ≥ 0.5/s" ($rate -ge 0.5) ("{0:N1} 片/秒（{1}→{2}）" -f $rate, $seg1, $seg2)

        $raw1 = (Get-M3u8Info $taskId "rgb").Segments
        Start-Sleep -Seconds 3
        $raw2 = (Get-M3u8Info $taskId "rgb").Segments
        $rawRate = ($raw2 - $raw1) / 3.0
        Add-Result "性能" "P7 原始观看流持续增长 ≥ 0.5/s" ($rawRate -ge 0.5) ("{0:N1} 片/秒（{1}→{2}）" -f $rawRate, $raw1, $raw2)
    }

    # 让跟踪器积累事件，再统一判定
    Start-Sleep -Seconds 10

    $log = Get-ServerLog
    $inferMs = Get-LastNumber $log '\[Infer\] 平均单帧耗时 ([\d.]+)ms'
    $frames0 = Get-LastNumber $log '\[Stream\] 采集通道 0 已处理 (\d+) 帧'
    $frames1 = Get-LastNumber $log '\[Stream\] 采集通道 1 已处理 (\d+) 帧'
    $modelLoads = @([regex]::Matches($log, '\[Infer\] 使用 (?:DirectML|CUDA) 推理: (\S+)') |
        ForEach-Object { $_.Groups[1].Value } | Sort-Object -Unique)

    Add-Result "性能" "P2 推理耗时 ≤ ${MaxInferMs}ms" `
        ($null -ne $inferMs -and $inferMs -le $MaxInferMs) `
        $(if ($null -ne $inferMs) { ("{0:N1} ms/帧" -f $inferMs) } else { "日志里没有 [Infer] 记录" })
    Add-Result "性能" "P3 采集帧数 ≥ 100/路" `
        (($frames0 -ge 100) -and ($frames1 -ge 100)) `
        "通道0=$frames0 通道1=$frames1"
    Add-Result "融合" "F3 双模型已加载" ($modelLoads.Count -ge 2) ("{0} 个: {1}" -f $modelLoads.Count, (($modelLoads | ForEach-Object { Split-Path $_ -Leaf }) -join ", "))

    $events = (Invoke-Api "GET" "/api/tasks/$taskId/detection-events?limit=100" | ConvertFrom-Json)
    $summary = (Invoke-Api "GET" "/api/tasks/$taskId/detection-events/summary" | ConvertFrom-Json)
    $classNames = @($events.events | ForEach-Object { $_.class_name } | Sort-Object -Unique)
    $badClass = @($classNames | Where-Object { $_ -match '^Class\s*\d+$' })
    Add-Result "融合" "F1 类别名对齐" ($badClass.Count -eq 0) "类别=[$($classNames -join ',')]"
    Add-Result "检测" "D4 类别名合法" ($badClass.Count -eq 0)
    Add-Result "检测" "D5a 事件总数 ≥ 3" ($events.total -ge 3) "total=$($events.total)"
    Add-Result "检测" "D5b 存在活跃目标" ($summary.active_targets -ge 1) "active=$($summary.active_targets)（含 2.5s 容忍窗口）"

    $recs = (Invoke-Api "GET" "/api/tasks/$taskId/detection-records?limit=300" | ConvertFrom-Json).records
    $overlap = Measure-SameClassOverlap $recs 0.55
    Add-Result "融合" "F2 同类框已融合" ($overlap.Pairs -eq 0) `
        ("同帧同类 IoU>0.55 的对数={0}，最大 IoU={1:N2}，样本帧={2}" -f $overlap.Pairs, $overlap.MaxIou, $overlap.Frames)

    # F7：逐模型溯源必须随检测记录落库（model_id/version/backend 非空），
    # 融合框的 model_id 是逗号连接的参与模型列表。
    $modelsSeen = @($recs | ForEach-Object { $_.model_id } | Where-Object { $_ } | Sort-Object -Unique)
    $fullyTagged = @($recs | Where-Object {
        $_.model_id -and $_.model_version -and $_.backend -and $_.output_kind
    })
    $multiSource = @($recs | Where-Object { $_.model_id -and $_.model_id -like "*,*" })
    Add-Result "融合" "F7 逐模型溯源落库" (($recs.Count -gt 0) -and ($fullyTagged.Count -eq $recs.Count)) `
        ("记录={0} 带溯源={1} 多模型来源={2} 模型=[{3}]" -f $recs.Count, $fullyTagged.Count, $multiSource.Count, ($modelsSeen -join ";"))

    # D10：检测记录的媒体时间必须与画面播放列表保持同一时间线（漂移过大即失步）。
    $annotatedSec = Get-PlaylistSeconds $taskId "annotated"
    $maxPts = ($recs | Where-Object { $_.media_pts_ms -ne $null } |
        Measure-Object -Property media_pts_ms -Maximum).Maximum
    $drift = -1
    if ($annotatedSec -gt 0 -and $maxPts -ne $null) {
        $drift = [Math]::Abs(($maxPts / 1000.0) - $annotatedSec)
    }
    Add-Result "检测" "D10 媒体时间与画面同步（漂移 ≤ 10s）" ($drift -ge 0 -and $drift -le 10) `
        $(if ($drift -ge 0) { "记录末点={0:N1}s 播放列表={1:N1}s 差={2:N1}s" -f ($maxPts / 1000.0), $annotatedSec, $drift } else { "缺少记录或播放列表" })

    Write-Host "`n[7/8] 停止任务并导出证据"
    $null = Invoke-Api "POST" "/api/tasks/$taskId/stop" @() @(200)
    $stopDeadline = (Get-Date).AddSeconds(20)
    do {
        Start-Sleep -Milliseconds 800
        $task = Invoke-Api "GET" "/api/tasks/$taskId" | ConvertFrom-Json
    } while (($task.status -eq "running" -or $task.status -eq "initializing") -and (Get-Date) -lt $stopDeadline)
    Add-Result "基础" "任务已停止（可导出证据）" ($task.status -ne "running" -and $task.status -ne "initializing") "status=$($task.status)"

    $zipPath = Join-Path $dataDir "evidence.zip"
    $zipCode = & curl.exe -s -o $zipPath -w "%{http_code}" -H "Authorization: Bearer $token" "$baseUrl/api/tasks/$taskId/download"
    $manifestOk = $false
    $segCount = 0
    if ($zipCode -eq "200" -and (Test-Path $zipPath) -and (Get-Item $zipPath).Length -gt 0) {
        try {
            Add-Type -AssemblyName System.IO.Compression.FileSystem
            $archive = [System.IO.Compression.ZipFile]::OpenRead($zipPath)
            $names = @($archive.Entries | ForEach-Object { $_.FullName })
            $manifestOk = $names -contains "evidence_manifest.json"
            $segCount = @($names | Where-Object { $_ -like "*.ts" }).Count
            $archive.Dispose()
        } catch {
            $manifestOk = $false
        }
    }
    $d11Detail = "http=$zipCode 分片=$segCount"
    if ($zipCode -ne "200" -and (Test-Path $zipPath)) {
        $body = Get-Content $zipPath -Raw -ErrorAction SilentlyContinue
        if ($body) { $d11Detail += " body=" + $body.Substring(0, [Math]::Min(160, $body.Length)) }
    }
    Add-Result "检测" "D11 证据包含清单与分片" ($manifestOk -and $segCount -gt 0) $d11Detail

    Write-Host "`n[8/8] 抽帧供人工确认（P5/P6、D6-D8、F4/F6）"
    $rgbPng = Join-Path $dataDir "frame_rgb.png"
    $irPng = Join-Path $dataDir "frame_ir.png"
    $okRgb = Export-Frame $taskId "annotated" $rgbPng
    $okIr = Export-Frame $taskId "ir_annotated" $irPng
    if ($okRgb) { Write-Host "  RGB 抽帧: $rgbPng" }
    if ($okIr) { Write-Host "  IR  抽帧: $irPng" }
    Write-Host "  人工确认："
    Write-Host "   · 两帧都有 '#ID CLASS conf' 标签条（D8），明显的火/烟都有框（D6），无明显大面积误检（D7）"
    Write-Host "   · IR 上的框与热源位置基本吻合（F6），IR 能检到 RGB 看不清的目标（F4）"
    Write-Host "   · 播放 30 秒无周期性卡顿（P5）；长跑 30 分钟无自停/涨内存（P6）"
}
catch {
    Write-Host "`n执行中断: $($_.Exception.Message)" -ForegroundColor Red
    [void]$results.Add([pscustomobject]@{ Group = "基础"; Item = "执行流程"; Ok = $false; Detail = $_.Exception.Message })
}
finally {
    Write-Host "`n清理"
    if ($taskId -and $token) {
        try { $null = Invoke-Api "POST" "/api/tasks/$taskId/stop" @() @(200) } catch { }
    }
    foreach ($p in $streamProcs) {
        if ($p -and -not $p.HasExited) { Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue }
    }
    if ($mtxProc -and -not $mtxProc.HasExited) {
        Stop-Process -Id $mtxProc.Id -Force -ErrorAction SilentlyContinue
    }
    if ($serverProc -and -not $serverProc.HasExited) {
        Stop-Process -Id $serverProc.Id -Force -ErrorAction SilentlyContinue
    }
    Start-Sleep -Seconds 1

    $env:FIREGUARD_DATA_DIR = $oldDataDir
    $env:FIREGUARD_PORT = $oldPort
    $env:RECORD_RAW_HLS = $oldRaw

    if ($KeepData) {
        Write-Host "  数据已保留: $dataDir"
    } else {
        try { if (Test-Path $dataDir) { [System.IO.Directory]::Delete($dataDir, $true) } } catch { }
        Write-Host "  已删除临时数据目录"
    }
}

Write-Host "`n== 结果 ==" -ForegroundColor Cyan
foreach ($grp in @("基础", "性能", "检测", "融合")) {
    $rows = @($results | Where-Object { $_.Group -eq $grp })
    if ($rows.Count -eq 0) { continue }
    Write-Host "`n[$grp]" -ForegroundColor Yellow
    $rows | Format-Table -Property Item, @{ n = "结果"; e = { if ($_.Ok) { "PASS" } else { "FAIL" } } }, Detail -AutoSize |
        Out-String | Write-Host
}
$failed = @($results | Where-Object { -not $_.Ok })
if ($failed.Count -eq 0) {
    Write-Host "TC-RGBIR-01: PASS（自动判定项全部通过，仍需人工看两张抽帧）" -ForegroundColor Green
    exit 0
} else {
    Write-Host ("TC-RGBIR-01: FAIL（{0} 项失败）" -f $failed.Count) -ForegroundColor Red
    exit 1
}
