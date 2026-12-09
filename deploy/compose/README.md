# docker-compose 部署（S 档，≤50 路）

对应开发计划 2.4：控制面 + 1~2 个 worker + PostgreSQL + MinIO + Redis（单实例）。
文件：[`docker-compose.yml`](./docker-compose.yml)。

## 当前状态（务必先读）

> **可用于单机 S 档验证。** control 与 worker 通过 `FIREGUARD_*` 环境变量装配共享后端：
>
> - `FIREGUARD_DATABASE_URL`：PostgreSQL（本文件已指向 `postgres` 服务）；
> - `FIREGUARD_BUS_BACKEND=redis` + `FIREGUARD_REDIS_URL`：Redis Streams 跨进程事件；
> - `FIREGUARD_BLOB_BACKEND=s3` + `FIREGUARD_S3_*`：MinIO 对象存储；
> - 未设置这些变量时自动回退 SQLite / 进程内总线 / 本地磁盘（便携语义）。
>
> worker 已接入任务分发与健康就绪检查（角色依赖 + 分发配置），`/health/ready` 为 200
> 才算可用。镜像**已内置** MediaMTX Linux 二进制与 ONNX Runtime（`libonnxruntime.so`，
> 见 `deploy/Dockerfile` 的 `rtdeps` 阶段）；模型权重仍不入镜像，由控制面上传。
>
> **ONNX Runtime 固定 1.31.0**：与 `ort 2.0.0-rc.15` 的官方版本映射一致
> （2.0 ships with ONNX Runtime 1.31），不要单独升级 `ONNXRUNTIME_VERSION`。
> 2026-12-09 已用镜像内 `/app/lib/libonnxruntime.so.1.31.0` 验证：
> `OrtGetApi(24)` 可用 → 加载 ONNX 模型 → `OrtRun` 输出 `[1,5,8400]`（真实推理通过）；
> compose 三角色 `/health/ready` 均 200、worker 注册成功（`scripts/smoke_deploy.ps1` PASS）。
> CI 的 `container` job 会用 `deploy/ort-probe/` 的探针与极小模型重跑真实推理，
> 版本漂移会直接失败。

## 一键启动

```bash
# 1. 先构建前端（镜像只复制 frontend/dist）
cd frontend && npm ci && npm run build && cd ..

# 2. 启动（在 deploy/compose 目录；构建上下文是仓库根）
cd deploy/compose
docker compose up -d --build

# 3. 观察
docker compose ps
docker compose logs -f fireguard-control
curl -fsS http://127.0.0.1:8000/api/health/ready
```

首次启动数据库为空，需要通过 `/api/auth/register` 或首启向导创建管理员账号
（开发库已清理，不存在内置账号）。之后为 worker 注册地址（control 调度器据此派发）：

```bash
TOKEN=$(curl -sS -X POST http://127.0.0.1:8000/api/auth/login \
  -H 'Content-Type: application/json' \
  -d '{"username":"admin","password":"<你的密码>"}' | jq -r .access_token)

curl -sS -X POST http://127.0.0.1:8000/api/workers \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"worker_id":"media-1","address":"http://fireguard-media-worker:8081"}'
curl -sS -X POST http://127.0.0.1:8000/api/workers \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"worker_id":"inference-1","address":"http://fireguard-inference-worker:8082"}'
```

也可以用冒烟脚本自动完成“构建 → 就绪 → 注册 → 清理”：

```powershell
powershell -ExecutionPolicy Bypass -File scripts\smoke_deploy.ps1
```

## 组件与端口

| 服务 | 端口 | 说明 |
|---|---|---|
| fireguard-control | 8000 | Web 控制面 + API（同时托管前端静态资源） |
| fireguard-control | 8554 / 8888 / 8889 / 9997 | MediaMTX RTSP / HLS / WebRTC / API |
| fireguard-media-worker | 8081（仅容器网络） | 媒体 worker 健康端点 |
| fireguard-inference-worker | 8082（仅容器网络） | 推理 worker 健康端点 |
| postgres | 5432（仅容器网络） | control/worker 共享业务库 |
| redis | 6379（仅容器网络） | 跨进程事件总线（Redis Streams） |
| minio | 9000 / 9001 | 对象存储 API / 控制台 |

MediaMTX 与 ONNX Runtime 已随镜像内置：`mediamtx` 安装到 `/usr/local/bin`（PATH 可解析），
`libonnxruntime.so` 安装到 `/app/lib` 并设置 `ONNXRUNTIME_LIB`。模型权重仍需用户在
控制面上传；inference-worker 通过共享卷/对象存储获取模型。

## 资源建议（S 档起步值，非实测容量结论）

| 组件 | CPU | 内存 | 备注 |
|---|---|---|---|
| control | 2 核 | 2 GB | 含 SQLite、HLS 与静态资源 |
| media-worker | 4 核 | 4 GB | FFmpeg 转码是 CPU 大户，编码器回退 libx264 时更高 |
| inference-worker | 4 核 | 8 GB | CPU 推理；有 GPU 时取消 compose 中的 nvidia 预留 |
| postgres / redis / minio | 各 1–2 核 | 各 2 GB | 单实例 |

实际容量需要按 M0 基准外推，不要直接用上表做 50 路承诺。

## 已知限制

1. **调度器状态在进程内**：control 多副本时各自维护分配表，暂不支持多 control 共享调度状态；S 档保持单 control。
2. **媒体仍落本地卷**：HLS/结果目录在 `/data`，对象存储用于回传副本；control 容器重建必须保留 `fireguard-data` 卷。
3. **worker 需显式共享数据库**：遗漏 `FIREGUARD_DATABASE_URL` 会让 worker 回退到自己的 SQLite，任务状态与控制面不一致。
4. **无 TLS/反向代理**：生产部署应在前面加 Nginx/Traefik，并只暴露 443。
5. **密钥管理**：`POSTGRES_PASSWORD` / `MINIO_ROOT_PASSWORD` /
   `FIREGUARD_DISPATCH_SECRET` 默认值是占位符，必须在 `.env` 或编排平台的 secret 中覆盖；
   不要提交真实凭据。
6. 镜像不含模型权重与用户数据，模型需通过控制面上传或另行挂载。
7. worker 的 `/health/ready` 要求 `FIREGUARD_DISPATCH_MODE=worker` 且
   `FIREGUARD_DISPATCH_SECRET` 与 control 一致（compose 已通过锚点注入，默认值是占位符，
   生产必须覆盖）。
8. 镜像构建阶段需要访问 GitHub Releases 下载 MediaMTX 与 ONNX Runtime
   （`MEDIAMTX_VERSION` / `ONNXRUNTIME_VERSION` 构建参数可覆盖版本，气隙环境可用
   `MEDIAMTX_URL` / `ONNXRUNTIME_URL` 指向内部镜像）；ONNX Runtime 版本必须与
   `ort` 的官方映射一致（当前 1.31.0），升级前必须重跑真实推理验证。
   构建阶段还需访问 crates.io，国内/气隙网络可传
   `CARGO_REGISTRY_MIRROR=sparse+https://rsproxy.cn/index/` 加速依赖下载。

## 参考

- 规模分档：`docs/development/development-plan.md` 2.4
- 容器镜像约定：9.3
- role 进程：M1-03（`rust/fg-platformd`）
- 适配器接入：M1-05
