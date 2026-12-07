# systemd 部署（边缘常驻 profile）

对应开发计划 5.4：便携/边缘版需要 7×24 常驻、看门狗自重启、开机自启、无 UI 运行。
文件：[`fireguard-edge.service`](./fireguard-edge.service)。

## 与容器的关系（二选一）

边缘设备部署方式**二选一**，不要同时启用：

| 方式 | 守护者 | 说明 |
|---|---|---|
| systemd | systemd | 直接运行 `fireguardd`，由 `Restart=always` 拉起 |
| 容器 | Docker/编排 | 见 `deploy/Dockerfile.edge` |

同时启用会争抢 8000 / 8554 / 8888 / 9997 等端口，表现为后启动者失败。

## 安装

```bash
# 目录约定（可按实际安装位置修改 unit）
sudo install -d -o fireguard -g fireguard /opt/fireguard /var/lib/fireguard
sudo cp -r dist/FireGuard/* /opt/fireguard/          # 二进制、frontend/dist、lib
sudo cp deploy/systemd/fireguard-edge.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now fireguard-edge
journalctl -u fireguard-edge -f
```

## 关键配置

| 项 | 值 | 说明 |
|---|---|---|
| `FIREGUARD_PROFILE` | `portable-edge` | 常驻、不启用"关浏览器即退出" |
| `FIREGUARD_KEEP_ALIVE` | `1` | 与 `--keep-alive` 同义；unit 同时显式传参，避免脚本差异 |
| `FIREGUARD_DATA_DIR` | `/var/lib/fireguard` | 唯一可写目录（`ReadWritePaths`） |
| `FIREGUARD_RESOURCE_DIR` | `/opt/fireguard` | `frontend/dist`、`bin/` 所在目录 |
| `ONNXRUNTIME_DLL` | `/opt/fireguard/lib/libonnxruntime.so` | Linux 运行时路径（变量名沿用 DLL，实际可为 `.so`） |
| `Restart` | `always` | 崩溃/异常退出 5 秒后重启（看门狗） |
| `KillSignal` / `TimeoutStopSec` | `SIGTERM` / 30s | 交给进程优雅关闭任务与 MediaMTX |

## 看门狗说明

- **当前**：由 `Restart=always` 承担"进程挂了自动拉起"。
- **不要启用 `WatchdogSec`**：进程尚未实现 `sd_notify`，启用后 systemd 会按超时
  反复判死重启。等进程接入 `sd_notify` 再打开（任务留待 edge 增强阶段）。

## 日志

- 默认写 journald：`journalctl -u fireguard-edge -f`，`SyslogIdentifier=fireguard-edge`。
- 需要文件日志时，在设备上配置 logrotate 后改用应用的日志文件；
  远程上报（边缘 → 中心）属于后续任务，本 unit 不包含。

## 远程升级与回滚

unit 只负责运行，不包含升级逻辑。建议流程：新版本解压到
`/opt/fireguard-<version>` → 切换软链接 → `systemctl restart fireguard-edge`
→ 健康检查 `/api/health/ready` 失败则切回旧版本。数据目录 `/var/lib/fireguard`
保持不变。

## 已知限制

1. edge 的断网缓存与补传、配置下发、指标上报尚未实现（后续任务）。
2. 无 UI 运行时仍会托管前端静态资源，只是不自动打开浏览器。
3. 模型权重需随安装包或运维流程下发到 `/var/lib/fireguard/models`，
   unit 不做下载。

## 参考

- edge profile 能力清单：`docs/development/development-plan.md` 5.4
- 生命周期 profile 化：P-C04
- 容器变体：`deploy/Dockerfile.edge`
