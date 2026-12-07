# Helm 部署（M 档，50–500 路）

> **骨架目录。** 由任务 **M1–M4** 创建。

## 形态

控制面多副本 + 数据面 worker 独立扩缩容 + GPU 感知调度 + 动态批处理。

| 单元 | 扩缩依据 | 说明 |
|---|---|---|
| control | 请求量 | 无状态，可多副本 |
| media-worker | 流数 / 带宽 | 收流、抽帧、转码、录像 |
| inference-worker | GPU | `ModelBackend` 可插拔、动态批处理、GPU 感知调度 |
| fusion-rule-worker | CPU | 归一化 → 对齐 → 策略融合 → 事件合成 → 规则决策 |
| recorder / notifier | IO / 事件量 | 录像与证据、告警通知 |

## 基础设施

PostgreSQL（主从）、MinIO（多盘 + 冷热分层）、Redis Streams（消费者组 / 重放 / 背压）、
OpenTelemetry + Prometheus + Loki、配置与密钥管理。

## 约束

- worker 必须无状态、可重建；任务级重试。
- GPU 资源通过能力注册暴露（型号、显存、EP、已加载模型）。
- 优雅排水：排水期间不接新任务。
- L 档（500+）的 Operator、Kafka、多集群、级联不在一期范围。

## 参考

- 分层与单元：内部开发文档 2.4 / 6（不入库，向团队索取）
- 调度（M3）、批处理（M4）：第 6 章
- 规模分档：2.4
