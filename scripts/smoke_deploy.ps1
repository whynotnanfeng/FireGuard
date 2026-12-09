# FireGuard 部署冒烟测试
#
# 一条命令验证 S 档 compose 部署：
#   1. docker compose up -d --build（可用 -SkipBuild 跳过重建）
#   2. 轮询 control /api/health/ready（宿主机 8000）
#   3. 轮询 media / inference worker 的 /health/ready（容器内 curl）
#   4. 首启注册管理员（已存在则登录），注册两个 worker 并回查
#   5. 成功时 down -v 清理；失败时保留现场并打印日志
#
# 用法：
#   powershell -ExecutionPolicy Bypass -File scripts\smoke_deploy.ps1
#   powershell -ExecutionPolicy Bypass -File scripts\smoke_deploy.ps1 -SkipBuild -KeepRunning
#
# 退出码：0 = 全部通过，1 = 有失败项。

param(
    [string]$ComposeFile = "",
    # 可选覆盖文件（本地用 S3 替代品/Mock 时传入；CI 使用真实 MinIO 时留空）
    [string]$ComposeOverride = "",
    # 单个就绪探测阶段（control / media-worker / inference-worker 各自）的最长等待秒数，
    # 不是整个脚本上限；脚本总时长由调用方的 job 级 timeout 控制。
    [int]$TimeoutSec = 300,
    # 复用已有镜像，不重新构建
    [switch]$SkipBuild,
    # 成功后保留容器，便于继续观察
    [switch]$KeepRunning,
    [string]$AdminUser = "smoke_admin",
    [string]$AdminPassword = "smoke123456"
)

$ErrorActionPreference = "Stop"

if (-not $ComposeFile) {
    $ComposeFile = [System.IO.Path]::GetFullPath(
        (Join-Path $PSScriptRoot "../deploy/compose/docker-compose.yml"))
}
if (-not (Test-Path $ComposeFile)) { throw "找不到 compose 文件: $ComposeFile" }
$composeFiles = @("-f", $ComposeFile)
if ($ComposeOverride) {
    if (-not (Test-Path $ComposeOverride)) { throw "找不到覆盖文件: $ComposeOverride" }
    $composeFiles += @("-f", $ComposeOverride)
}

$composeDir = Split-Path $ComposeFile -Parent
$results = New-Object System.Collections.ArrayList
$token = $null
$smokeFailed = $false

function Add-Result([string]$Item, [bool]$Ok, [string]$Detail = "") {
    [void]$results.Add([pscustomobject]@{ Item = $Item; Ok = $Ok; Detail = $Detail })
    $tag = if ($Ok) { "PASS" } else { "FAIL" }
    $color = if ($Ok) { "Green" } else { "Red" }
    Write-Host ("  [{0}] {1}{2}" -f $tag, $Item, $(if ($Detail) { " — $Detail" })) -ForegroundColor $color
}

function Invoke-Compose {
    param([string[]]$Arguments)
    & docker compose @composeFiles @Arguments
}

# worker 的端口没有发布到宿主机，只能进容器探测；返回 body 与退出码。
function Get-ContainerReady([string]$Service, [int]$Port) {
    $raw = & docker compose @composeFiles exec -T $Service curl -sS "http://127.0.0.1:$Port/health/ready" 2>&1
    $code = $LASTEXITCODE
    return [pscustomobject]@{ Code = $code; Body = (($raw | Out-String).Trim()) }
}

function Wait-Until([scriptblock]$Probe, [int]$Seconds, [int]$IntervalMs = 2000) {
    $deadline = (Get-Date).AddSeconds($Seconds)
    do {
        try {
            $result = & $Probe
            if ($result.Ok) { return $result }
        } catch { }
        Start-Sleep -Milliseconds $IntervalMs
    } while ((Get-Date) -lt $deadline)
    return $result
}

function Invoke-ControlApi {
    param(
        [string]$Method,
        [string]$Path,
        [object]$Body = $null,
        [int[]]$Accept = @(200, 201)
    )
    $headers = @{ "Content-Type" = "application/json" }
    if ($token) { $headers["Authorization"] = "Bearer $token" }
    $request = @{
        Method = $Method
        Uri = "http://127.0.0.1:8000$Path"
        Headers = $headers
        TimeoutSec = 10
    }
    if ($null -ne $Body) {
        $request["Body"] = ($Body | ConvertTo-Json -Compress -Depth 8)
    }
    try {
        $response = Invoke-WebRequest @request -UseBasicParsing
        $status = [int]$response.StatusCode
        if ($Accept -notcontains $status) {
            throw "接口返回 ${status}: $Method $Path"
        }
        return [pscustomobject]@{ Status = $status; Body = $response.Content }
    } catch {
        $status = 0
        if ($_.Exception.Response) {
            $status = [int]$_.Exception.Response.StatusCode
        }
        return [pscustomobject]@{ Status = $status; Body = $_.Exception.Message }
    }
}

Write-Host ""
Write-Host "== FireGuard 部署冒烟 ==" -ForegroundColor Cyan
Write-Host "  compose: $ComposeFile"

try {
    $null = & docker info 2>&1
    if ($LASTEXITCODE -ne 0) { throw "Docker daemon 不可用，请先启动 Docker Desktop / dockerd" }
    Add-Result "Docker 可用" $true

    Write-Host "`n[1/5] 构建并启动（首次构建需要下载依赖，时间较长）"
    $upArgs = @("up", "-d")
    if (-not $SkipBuild) { $upArgs += "--build" }
    Invoke-Compose -Arguments $upArgs | ForEach-Object { Write-Host "  $_" }
    if ($LASTEXITCODE -ne 0) { throw "docker compose up 失败" }
    Add-Result "compose 启动" $true

    Write-Host "`n[2/5] 等待 control 就绪（宿主机 :8000）"
    $control = Wait-Until {
        try {
            $resp = Invoke-WebRequest -Uri "http://127.0.0.1:8000/api/health/ready" `
                -UseBasicParsing -TimeoutSec 5
            [pscustomobject]@{ Ok = ($resp.StatusCode -eq 200); Detail = $resp.Content }
        } catch {
            [pscustomobject]@{ Ok = $false; Detail = $_.Exception.Message }
        }
    } $TimeoutSec
    Add-Result "control /api/health/ready" ([bool]$control.Ok) $control.Detail

    Write-Host "`n[3/5] 等待两个 worker 就绪（容器内 /health/ready）"
    $media = Wait-Until {
        $probe = Get-ContainerReady "fireguard-media-worker" 8081
        $ok = $probe.Code -eq 0 -and $probe.Body -match '"ready"\s*:\s*true'
        [pscustomobject]@{ Ok = $ok; Detail = $probe.Body }
    } $TimeoutSec
    Add-Result "media-worker /health/ready" ([bool]$media.Ok) $media.Detail

    $infer = Wait-Until {
        $probe = Get-ContainerReady "fireguard-inference-worker" 8082
        $ok = $probe.Code -eq 0 -and $probe.Body -match '"ready"\s*:\s*true'
        [pscustomobject]@{ Ok = $ok; Detail = $probe.Body }
    } $TimeoutSec
    Add-Result "inference-worker /health/ready" ([bool]$infer.Ok) $infer.Detail

    Write-Host "`n[4/5] 初始化管理员并注册 worker"
    $register = Invoke-ControlApi "POST" "/api/auth/register" `
        @{ username = $AdminUser; password = $AdminPassword }
    if ($register.Status -eq 201) {
        Add-Result "首启管理员创建" $true $AdminUser
    } elseif ($register.Status -eq 403) {
        Add-Result "首启管理员已存在（改用登录）" $true $AdminUser
    } else {
        Add-Result "首启管理员创建" $false "http=$($register.Status) $($register.Body)"
    }

    $login = Invoke-ControlApi "POST" "/api/auth/login" `
        @{ username = $AdminUser; password = $AdminPassword }
    if ($login.Status -eq 200) {
        $token = ($login.Body | ConvertFrom-Json).access_token
        Add-Result "管理员登录" ([bool]$token)
    } else {
        Add-Result "管理员登录" $false "http=$($login.Status) $($login.Body)"
    }

    if ($token) {
        $workers = @(
            @{ worker_id = "smoke-media-1"; address = "http://fireguard-media-worker:8081" },
            @{ worker_id = "smoke-inference-1"; address = "http://fireguard-inference-worker:8082" }
        )
        $allRegistered = $true
        foreach ($worker in $workers) {
            $resp = Invoke-ControlApi "POST" "/api/workers" $worker
            if ($resp.Status -ne 200 -and $resp.Status -ne 201) {
                $allRegistered = $false
                Add-Result "注册 $($worker.worker_id)" $false "http=$($resp.Status) $($resp.Body)"
            }
        }
        if ($allRegistered) { Add-Result "worker 注册" $true "2 个" }

        $listed = Invoke-ControlApi "GET" "/api/workers"
        $registeredOk = $false
        if ($listed.Status -eq 200) {
            $registeredOk = ($listed.Body -match "smoke-media-1") -and ($listed.Body -match "smoke-inference-1")
        }
        Add-Result "worker 列表可查询" $registeredOk "http=$($listed.Status)"
    }

    Write-Host "`n[5/5] 汇总"
    $failed = @($results | Where-Object { -not $_.Ok })
    $smokeFailed = $failed.Count -gt 0
}
catch {
    Write-Host "`n执行中断: $($_.Exception.Message)" -ForegroundColor Red
    [void]$results.Add([pscustomobject]@{ Item = "执行流程"; Ok = $false; Detail = $_.Exception.Message })
    $smokeFailed = $true
}
finally {
    if ($smokeFailed) {
        Write-Host "`n== 失败现场 ==" -ForegroundColor Yellow
        Invoke-Compose -Arguments @("ps") | ForEach-Object { Write-Host "  $_" }
        Invoke-Compose -Arguments @("logs", "--tail", "80") | ForEach-Object { Write-Host "  $_" }
        Write-Host "`n现场已保留；排查后执行：docker compose $($composeFiles -join ' ') down -v" -ForegroundColor Yellow
    } elseif ($KeepRunning) {
        Write-Host "`n容器保持运行（-KeepRunning）；停止：docker compose $($composeFiles -join ' ') down -v"
    } else {
        Write-Host "`n清理容器与卷"
        Invoke-Compose -Arguments @("down", "-v", "--remove-orphans") | ForEach-Object { Write-Host "  $_" }
    }
}

Write-Host "`n== 结果 ==" -ForegroundColor Cyan
$results | Format-Table -Property Item, @{ n = "结果"; e = { if ($_.Ok) { "PASS" } else { "FAIL" } } }, Detail -AutoSize |
    Out-String | Write-Host
$failed = @($results | Where-Object { -not $_.Ok })
if ($failed.Count -eq 0) {
    Write-Host "部署冒烟: PASS" -ForegroundColor Green
    exit 0
}
Write-Host ("部署冒烟: FAIL（{0} 项失败）" -f $failed.Count) -ForegroundColor Red
exit 1
