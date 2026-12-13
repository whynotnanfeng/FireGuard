# 使用与部署指南（双版本）

> 适用版本：FireGuard 3.0.0（2026-12-13）。
> 本文覆盖：便携/边缘版的使用、中心/平台版的容器部署，以及 **WSL2 本机测试中心版** 的完整步骤。
> 更细的部署参数见 [platform/deploy.md](./platform/deploy.md) 与 [deploy/compose/README.md](../deploy/compose/README.md)。

---

## 0. 先选版本

| | 便携 / 边缘版 | 中心 / 平台版 |
|---|---|---|
| 定位 | 单机单点位、离线、零外部依赖 | 多站点集中监测、多角色、水平扩展 |
| 运行形态 | Windows 原生 `fireguardd`（便携 zip / 安装包） | Linux 容器：`fireguard-control` + media/inference worker |
| 外部依赖 | 无（SQLite + 本地磁盘 + 进程内总线） | PostgreSQL + Redis + S3（compose 已带 MinIO） |
| 适用场景 | 现场布控、演示、算法验证、边缘盒 | 园区/集团汇聚、机房部署、7×24 |
| 本机测试 | Windows 双击即用 | Linux 服务器，或 **WSL2 / Docker Desktop** |

> **服务器版需要 Linux**：官方镜像是 Linux（Debian bookworm），生产环境应部署在 Linux 主机
> （或支持 Linux 容器的宿主机）。Windows 上可以通过 **WSL2 + Docker** 或 **Docker Desktop**
> 运行同一套 compose 做测试——容器内部仍是 Linux，见第 3 节。

---

## 1. 便携 / 边缘版（Windows）

### 1.1 启动

1. 解压 `FireGuard-Portable.zip`（当前产物约 108 MB）。
2. 双击 `FireGuard.exe`。
3. 启动后自动用默认浏览器打开 `http://localhost:8000`。

首次启动数据库为空，没有内置账号：

- 通过界面首启向导创建管理员；或
- 调用 `POST /api/auth/register`，**第一个注册账号自动成为 `system_admin`**。

数据默认保存在程序目录 `data\`（便携包内含 `portable.txt`）；日志在
`data\logs\fireguardd.log`。

### 1.2 使用流程

1. **模型库**：上传 `.onnx` 模型，填写类别、阈值等元数据（模型权重不随安装包分发）。
2. **新建任务**：支持图片、视频文件、视频流（RTSP / RTMP / HTTP / 上传）。
3. **监控**：实时画面 + 检测框 + 检测事件；支持历史回放、录像与结果导出。
4. 需要模拟 RTSP 流时，使用独立项目 `simulator/`（见 [simulator.md](./simulator.md)）。

### 1.3 启动参数与退出

| 操作 | 说明 |
|---|---|
| `FireGuard.exe --no-open` | 不自动打开浏览器 |
| `FireGuard.exe --console` | 附着控制台，实时看 stdout 日志 |
| `FireGuard.exe --keep-alive` | 常驻模式，忽略浏览器心跳（开机自启/服务化） |
| 关闭浏览器 | 默认约 15 秒后自动退出；**有任务运行时不退出**，任务结束后退出 |
| `FireGuard.exe stop` | 停止后台服务（或双击 `StopFireGuard.bat`） |
| `FIREGUARD_DATA_DIR` | 覆盖数据目录（默认程序目录下 `data\`） |

---

## 2. 中心 / 平台版（Linux 容器）

### 2.1 前置条件

- Linux x86_64 / arm64；Docker 24+、Docker Compose v2。
- S 档起步建议：8 核 / 16 GB 内存 / 100 GB 磁盘（非容量承诺）。
- 构建机需能访问 GitHub Releases（MediaMTX / ONNX Runtime）与 crates.io；
  国内/气隙网络可用构建参数指向镜像：
  `MEDIAMTX_URL`、`ONNXRUNTIME_URL`、`CARGO_REGISTRY_MIRROR`。
- 模型权重不入镜像，由管理员在控制面上传。

### 2.2 一键启动

```bash
# 1. 构建前端（镜像只复制 frontend/dist）
cd frontend
npm ci
npm run build
cd ..

# 2. 启动控制面 + 两个 worker + PostgreSQL + Redis + MinIO
cd deploy/compose
docker compose up -d --build
```

生产部署必须覆盖默认占位凭据（在 `deploy/compose/.env` 或编排平台 secret 中）：

```bash
POSTGRES_PASSWORD=<强密码>
MINIO_ROOT_PASSWORD=<强密码>
FIREGUARD_DISPATCH_SECRET=<至少 16 字符，control 与 worker 必须一致>
```

### 2.3 就绪检查

```bash
curl -fsS http://127.0.0.1:8000/api/health/ready

docker compose exec -T fireguard-media-worker \
  curl -fsS http://127.0.0.1:8081/health/ready
docker compose exec -T fireguard-inference-worker \
  curl -fsS http://127.0.0.1:8082/health/ready
```

三个接口都返回 200 且 `"ready":true` 才算可用。

### 2.4 首次初始化

```bash
# 创建管理员（第一个账号自动成为 system_admin）
curl -sS -X POST http://127.0.0.1:8000/api/auth/register \
  -H 'Content-Type: application/json' \
  -d '{"username":"admin","password":"<你的密码>"}'

# 登录拿 token
TOKEN=$(curl -sS -X POST http://127.0.0.1:8000/api/auth/login \
  -H 'Content-Type: application/json' \
  -d '{"username":"admin","password":"<你的密码>"}' | jq -r .access_token)

# 注册 worker（不注册则控制面不会派发任务）
curl -sS -X POST http://127.0.0.1:8000/api/workers \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"worker_id":"media-1","address":"http://fireguard-media-worker:8081"}'
curl -sS -X POST http://127.0.0.1:8000/api/workers \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"worker_id":"inference-1","address":"http://fireguard-inference-worker:8082"}'
```

之后浏览器访问 `http://<主机>:8000`，按“上传模型 → 新建任务 → 监控”使用。

### 2.5 端口

| 端口 | 服务 | 说明 |
|---|---|---|
| 8000 | control | Web 界面 + API |
| 8554 / 8888 / 8889 / 9997 | MediaMTX | RTSP / HLS / WebRTC / 管理 API |
| 9000 / 9001 | MinIO | S3 API / 控制台（镜像为社区分支 `pgsty/minio`） |
| 5432 / 6379 | PostgreSQL / Redis | 默认仅容器网络内可见 |

### 2.6 运维

```bash
docker compose ps
docker compose logs -f fireguard-control
docker compose restart fireguard-control

# 停止但保留数据（PG / Redis / MinIO / 录像卷）
docker compose down

# 清空所有数据（仅用于重置测试环境）
docker compose down -v
```

- 数据位置：PostgreSQL、Redis、MinIO 使用命名卷；HLS/结果在 control 的 `/data` 卷。
- 升级：先停止任务并备份 PostgreSQL 与 `/data`，再 `docker compose up -d --build`。
- GPU 推理：取消 `fireguard-inference-worker` 中 NVIDIA reservation 的注释，
  宿主安装 NVIDIA Container Toolkit（默认 CPU 推理）。
- MinIO 说明：上游已下架官方社区镜像，compose 固定使用社区 drop-in 分支
  `pgsty/minio:RELEASE.2026-08-04T00-00-00Z`（AGPL-3.0，见 `THIRD_PARTY_LICENSES.md`）。

### 2.7 一键冒烟（可选）

Windows / 带 PowerShell 的环境：

```powershell
powershell -ExecutionPolicy Bypass -File scripts\smoke_deploy.ps1 -SkipBuild
```

脚本会完成“启动 → 三角色就绪 → 创建管理员 → 注册 worker”，成功自动清理。

---

## 3. 用 WSL2 本机测试中心版

**可以。** 中心版是 Linux 容器，WSL2 提供 Linux 内核与 Docker，和真实 Linux 服务器行为一致。
两种方式任选：

### 方式 A：Docker Desktop + WSL Integration（最省事）

1. Windows 安装并启动 Docker Desktop（Linux containers 模式）。
2. `Settings → Resources → WSL Integration`，启用你的 WSL 发行版。
3. 在 WSL 终端确认：

```bash
docker version
docker compose version
```

之后按第 2.2 节启动即可。

### 方式 B：WSL2 内原生 Docker Engine

```bash
sudo apt update
sudo apt install -y docker.io docker-compose-v2   # Ubuntu 24.04
# 若 22.04 没有 docker-compose-v2，可加 Docker 官方 apt 源安装 docker-compose-plugin
sudo service docker start
sudo usermod -aG docker "$USER"                   # 重新登录后生效
docker run --rm hello-world
```

### 3.1 代码与前端产物

- 建议把仓库放在 WSL 文件系统（如 `~/FireGuard`）而不是 `/mnt/e/...`，避免 9p 文件系统性能问题；
  至少确保 `frontend/dist/index.html` 存在（镜像只复制该目录）。
- 如果 `frontend/dist` 不存在：在 WSL 内 `cd frontend && npm ci && npm run build`
  （需要 Node 20），或在 Windows 构建后把 `frontend/dist` 复制过去。

### 3.2 启动与访问

```bash
cd ~/FireGuard/deploy/compose
docker compose up -d --build
curl -fsS http://127.0.0.1:8000/api/health/ready
```

Windows 浏览器访问 `http://localhost:8000` 即可（WSL2 默认开启 localhost 转发）。
首次初始化与 worker 注册见 2.4。

### 3.3 WSL2 资源与注意事项

建议在 Windows 用户目录的 `.wslconfig` 限制资源后 `wsl --shutdown` 重启：

```ini
[wsl2]
memory=12GB
processors=8
swap=4GB
```

限制与排查：

1. **端口冲突**：Windows 上已有便携版或其它服务占用 8000/8554/8888 时，先停掉再启动 compose。
2. **WebRTC**：WSL2 是 NAT，TCP 端口转发正常；UDP 8189 可能不通。测试建议用 **HLS（8888）**，
   WebRTC 需要额外端口转发/桥接，不作为 WSL2 验收项。
3. **磁盘**：镜像与卷存放在 WSL2 虚拟磁盘（`ext4.vhdx`）；`docker system df` 查看占用，
   测试后可 `docker compose down -v` 清理。
4. **冒烟脚本**：`smoke_deploy.ps1` 需要 `pwsh`。WSL 未安装时按 2.3/2.4 手工 curl 验证即可。
5. **生产边界**：WSL2 仅用于本机测试；生产请用原生 Linux + Docker/Compose、K8s 或 systemd。

### 3.4 WSL2 最小验收清单

- [ ] `docker compose ps`：control / media-worker / inference-worker / postgres / redis / minio 均 `healthy`
- [ ] control `/api/health/ready` 返回 200
- [ ] 两个 worker `/health/ready` 返回 200（`role_ready=true`）
- [ ] `POST /api/workers` 注册后 `GET /api/workers` 能看到两个 worker
- [ ] 浏览器登录，上传一个 `.onnx` 模型并创建一个图片/视频任务，能看到检测结果

---

## 4. 相关文档

| 文档 | 内容 |
|---|---|
| [platform/deploy.md](./platform/deploy.md) | 中心版部署入口（compose / Helm / systemd、启动后检查、升级） |
| [deploy/compose/README.md](../deploy/compose/README.md) | compose 细节、端口、资源建议、已知限制、MinIO/ORT 说明 |
| [portable/README.md](./portable/README.md) | 便携/边缘版定位、交付形式、profile 与能力边界 |
| [portable/quickstart.md](./portable/quickstart.md) | 便携版启动（v3.0.0 现状，历史参考） |
| [simulator.md](./simulator.md) | 独立 RTSP 推流模拟器（测试用） |
| [reference/api.md](./reference/api.md) | API 参考 |
| [development/delivery-report-2026-12-13.md](./development/delivery-report-2026-12-13.md) | 本次交付报告（内部，仅本地） |

## 5. 常见问题

**Q：服务器版必须在 Linux 上跑吗？**
A：生产环境建议原生 Linux（容器或 systemd）。Windows 上可以用 WSL2 或 Docker Desktop
运行同一套 Linux 容器做测试；Windows 原生的 `FireGuard.exe` 是便携/边缘版，不是中心版。

**Q：WSL2 跑得动吗？**
A：可以。S 档 compose 建议给 WSL2 至少 8 核 / 12–16 GB 内存；用 `.wslconfig` 调整。
首次构建镜像需要下载依赖，时间取决于网络。

**Q：MinIO 镜像拉不到？**
A：上游官方 `minio/minio` 社区镜像已下架。compose 使用 `pgsty/minio` 社区分支；
本机 Docker 若无法直连 Docker Hub，可用可用镜像源拉取后重新打 tag：

```bash
docker pull docker.1ms.run/pgsty/minio:RELEASE.2026-08-04T00-00-00Z
docker tag docker.1ms.run/pgsty/minio:RELEASE.2026-08-04T00-00-00Z \
  pgsty/minio:RELEASE.2026-08-04T00-00-00Z
```

**Q：本地模拟器的 `rtsp://127.0.0.1:8555/...` 能用吗？**
A：可以。RTSP/RTMP 媒体源允许 loopback（本机模拟器、本地转流）；HTTP/HTTPS 的 loopback
仍被 SSRF 防护拒绝，避免任务源被用于探测本地 Web 服务。

**Q：没有 GPU 能用吗？**
A：可以，默认 CPU 推理。GPU 需取消 compose 中 inference-worker 的 NVIDIA reservation
并安装 NVIDIA Container Toolkit。

**Q：忘记管理员密码 / 想重置测试环境？**
A：测试环境可 `docker compose down -v` 清空后重新注册；生产环境不要清卷，按运维流程重置账号。
