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
> worker 已接入任务分发与健康就绪检查（依赖数据库/对象存储），不再固定返回 503。
> 镜像仍**不含** MediaMTX 二进制、模型权重与 ONNX Runtime 动态库，需按下文挂载。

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
（开发库已清理，不存在内置账号）。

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

MediaMTX 的 Linux 二进制不在镜像内。需要时把 Linux 版 `mediamtx` 挂载到容器
`/usr/local/bin/mediamtx`（在 PATH 上，且可执行）；也可让 control 复用宿主机上
已运行的实例（日志会提示租约复用，需自行确认鉴权与 paths 白名单）。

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
5. **密钥管理**：`POSTGRES_PASSWORD` / `MINIO_ROOT_PASSWORD` 默认值是占位符，
   必须在 `.env` 或编排平台的 secret 中覆盖；不要提交真实凭据。
6. 镜像不含模型权重与用户数据，模型需通过控制面上传或另行挂载。
7. 镜像不含 onnxruntime 动态库；inference-worker 需要挂载 `libonnxruntime.so`
   （放到 `ONNXRUNTIME_LIB` 或镜像内的库搜索路径），否则 readiness 会报告依赖缺失。

## 参考

- 规模分档：`docs/development/development-plan.md` 2.4
- 容器镜像约定：9.3
- role 进程：M1-03（`rust/fg-platformd`）
- 适配器接入：M1-05
