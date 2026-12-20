# 中心 / 平台版部署

本文是中心版的对外部署入口。按规模选型：

| 规模 | 路数 | 方式 | 步骤 |
|---|---|---|---|
| S | ≤50 | docker compose | [本文「S 档」](#s-档docker-compose) |
| M | 50–500 | Kubernetes + Helm | [deploy/helm/README.md](../../deploy/helm/README.md) |
| 边缘节点 | 单点位 | systemd / 容器 | [deploy/systemd/README.md](../../deploy/systemd/README.md)、[边缘版](../portable/README.md) |

## 前置条件

- Linux x86_64 / arm64（容器镜像按 `TARGETARCH` 选择 MediaMTX 与 ONNX Runtime）
- Docker 24+ 与 Docker Compose v2（S 档）；Kubernetes 1.28+ 与 Helm 3（M 档）
- 至少 8 核 / 16 GB 内存 / 100 GB 磁盘起步（S 档单机，非容量承诺）
- 构建镜像的机器能访问 GitHub Releases 与 crates.io（构建参数可固定依赖版本；
  气隙/国内网络可用 `MEDIAMTX_URL` / `ONNXRUNTIME_URL` 与
  `CARGO_REGISTRY_MIRROR=sparse+https://rsproxy.cn/index/` 指向内部镜像）
- ONNX Runtime 固定 **1.31.0**（与 `ort 2.0` 官方版本映射一致），不要单独升级构建参数
- 模型权重（`.onnx`）由管理员在控制面上传，不打进镜像

## S 档：docker compose

```bash
# 1. 构建前端（镜像只复制 frontend/dist）
cd frontend && npm ci && npm run build && cd ..

# 2. 启动控制面 + 媒体/推理 worker + PostgreSQL + Redis + MinIO
cd deploy/compose
docker compose up -d --build

# 3. 检查三角色就绪
curl -fsS http://127.0.0.1:8000/api/health/ready
docker compose exec -T fireguard-media-worker curl -fsS http://127.0.0.1:8081/health/ready
docker compose exec -T fireguard-inference-worker curl -fsS http://127.0.0.1:8082/health/ready
```

首次启动会自动创建内置超级管理员 `fireadmin`（初始密码 `fireadmin`，仅首次缺失时创建）；其余账号通过 `POST /api/auth/register` 自助注册（默认角色「操作员」）。

worker 的 `/health/ready` 只有在「角色依赖齐全 + 分发已配置」时才返回 200。
compose 已注入 `FIREGUARD_DISPATCH_MODE=worker` 与共享的
`FIREGUARD_DISPATCH_SECRET`（默认占位符，生产必须覆盖）。随后需注册 worker 地址，
控制面调度器才会把任务派发过去：

```bash
TOKEN=$(curl -sS -X POST http://127.0.0.1:8000/api/auth/login \
  -H 'Content-Type: application/json' \
  -d '{"username":"admin","password":"<密码>"}' | jq -r .access_token)

curl -sS -X POST http://127.0.0.1:8000/api/workers \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"worker_id":"media-1","address":"http://fireguard-media-worker:8081"}'
curl -sS -X POST http://127.0.0.1:8000/api/workers \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"worker_id":"inference-1","address":"http://fireguard-inference-worker:8082"}'
```

一键冒烟（构建 → 就绪 → 注册 → 清理，失败保留现场）：

```powershell
powershell -ExecutionPolicy Bypass -File scripts\smoke_deploy.ps1
```

详细参数、端口与已知限制见 [deploy/compose/README.md](../../deploy/compose/README.md)。

## M 档：Helm

```bash
kubectl create namespace fireguard
kubectl -n fireguard create secret generic fireguard-secrets \
  --from-literal=FIREGUARD_DATABASE_URL='postgresql://user:pass@pg:5432/fireguard' \
  --from-literal=FIREGUARD_REDIS_URL='redis://redis:6379/0' \
  --from-literal=FIREGUARD_DISPATCH_SECRET='<至少 16 字符>' \
  --from-literal=FIREGUARD_S3_ACCESS_KEY='...' \
  --from-literal=FIREGUARD_S3_SECRET_KEY='...'

helm upgrade --install fireguard deploy/helm/fireguard -n fireguard
kubectl -n fireguard get pods
```

调度器状态目前是进程内的，`control.replicas` 必须保持 1；GPU 节点需要 NVIDIA
device plugin。完整 values 说明与已知限制见 [deploy/helm/README.md](../../deploy/helm/README.md)。

## 启动后检查

| 检查项 | 方法 | 期望 |
|---|---|---|
| 控制面就绪 | `GET /api/health/ready` | 200，`checks.database=true` |
| 媒体 worker 就绪 | `GET :8081/health/ready` | 200，`role=media-worker` |
| 推理 worker 就绪 | `GET :8082/health/ready` | 200，`role=inference-worker` |
| 依赖能力 | `GET :8081/role`、`:8082/role` | `capabilities` 含 ffmpeg / onnxruntime 路径 |
| 任务派发 | `POST /api/workers` 后 `GET /api/workers` | 两个 worker 均在线 |

常见未就绪原因：

- `role_dependencies_missing`：媒体 worker 缺 ffmpeg，或推理 worker 缺 onnxruntime；
  检查镜像是否为当前版本（运行依赖已内置到 `/usr/local/bin` 与 `/app/lib`）。
- `dispatcher_not_configured`：`FIREGUARD_DISPATCH_MODE` 不是 `worker`，或 secret 缺失/过短
  （至少 16 字符），或 control 与 worker 使用的 secret 不一致。
- control 的 `database_unavailable` / `data_dir_not_writable`：PostgreSQL 连接串错误，
  或 `/data` 卷没挂上/无写权限。

## 数据与升级

- 业务数据在 PostgreSQL；对象存储在 MinIO/S3；HLS 与结果目录在 control 的 `/data` 卷。
- `docker compose down` 不删除卷；`down -v` 会清空 PG/Redis/MinIO 与录像，仅用于重置环境。
- 升级前先停止任务并备份 PostgreSQL 与 `/data`；worker 可与 control 独立滚动升级。

## 参考

- [compose 部署说明](../../deploy/compose/README.md)
- [Helm Chart](../../deploy/helm/README.md)
- [systemd 边缘部署](../../deploy/systemd/README.md)
- [API 参考](../reference/api.md)
