# systemd 部署（边缘常驻 profile）

> **骨架目录。** 由任务 **P-C04** 创建。

## 用途

便携/边缘版的 `portable-edge` profile 需要 7×24 常驻，systemd unit 提供进程守护与开机自启。

## 需要的单元

| 单元 | 说明 |
|---|---|
| `fireguard.service` | 主进程，常驻（忽略心跳）、崩溃自动重启（看门狗） |
| 环境文件 | `FIREGUARD_DATA_DIR`、`FIREGUARD_RESOURCE_DIR`、`ONNXRUNTIME_DLL`、`FIREGUARD_IDLE_TIMEOUT` 等 |
| 日志 | 轮转与上报（边缘 → 中心） |

## 约束

- 桌面 profile（`portable-desktop`）的"关闭浏览器约 15 秒后退出"行为**必须关闭**，使用 edge profile。
- 支持远程升级与回滚（差分或整包）。
- 断网自治：中心不可达时本地检测与录像照常。

## 参考

- edge profile 能力清单：内部开发文档 5.4（不入库，向团队索取）
- 生命周期 profile 化：P-C04
- 边缘↔中心协议：2.5
