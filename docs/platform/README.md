# 中心 / 平台版

## 定位

多站点集中监测、7×24、水平扩展、政企合规可验收。

## 使用场景

- 集团 / 园区多站点汇聚（几十到几百路）
- 政府监管平台（区域汇聚、上级级联、视图库对接）
- 大型单体高并发（电厂、港口、机场）
- 私有化数据中心 / 气隙环境

## 部署形态与规模分档

| 档 | 路数 | 形态 |
|---|---|---|
| S | ≤50 | docker-compose：控制面 + 1~2 worker + PostgreSQL / MinIO / Redis 单实例 |
| **M（一期承诺）** | 50–500 | K8s + Helm：控制面多副本 + worker 独立扩缩 + GPU 感知调度 + 动态批处理 + PG 主从 + MinIO 分层 |
| L | 500+ | Operator、Kafka、多集群、级联、跨机房容灾（后续） |

## 部署

部署入口见 [deploy.md](./deploy.md)：

- **S 档（≤50 路）**：docker compose，一条命令起控制面 + worker + PostgreSQL/Redis/MinIO；
  可用 `scripts/smoke_deploy.ps1` 做构建、就绪与 worker 注册的冒烟验证。
- **M 档（50–500 路）**：Kubernetes + Helm，见 [deploy/helm/README.md](../../deploy/helm/README.md)。
- **边缘节点**：systemd 或容器，见 [deploy/systemd/README.md](../../deploy/systemd/README.md)。

镜像已内置 MediaMTX 与 ONNX Runtime；模型权重由控制面上传，不入镜像。

## 分层与单元

| 层 | 单元 | 扩缩依据 |
|---|---|---|
| 接入网关 | GB28181 信令 + 媒体网关、ONVIF、RTSP/RTMP、边缘盒回传、文件 | 连接数 / 带宽 |
| 控制面（无状态多副本） | API、身份与权限、模型注册中心、Recipe 编排、调度器、审计 | 请求量 |
| 数据面 | `media-worker`、`inference-worker`、`fusion-rule-worker`、`recorder`、`notifier` | 流数 / GPU / IO |
| 基础设施 | PostgreSQL、MinIO、Redis Streams（→ L 档 Kafka）、OTel + Prometheus + Loki、配置与密钥管理 | — |

## 相对便携版新增的能力

组织树与数据范围、SSO（OIDC/LDAP）、三员分立、审计留存、GB28181 接入与级联、对象存储与生命周期、跨进程事件总线、GPU 感知调度、动态批处理、水平扩展、大屏与跨点位检索。

## 与边缘版的关系

边缘 → 中心：点位注册与心跳、任务状态、检测事件（含断网缓存补传）、告警、录像按需回传、指标与日志。
中心 → 边缘：模型与版本、Recipe 与融合策略、阈值与规则、配置、升级指令。

要求：断网自治（边缘不依赖中心可用性）、幂等与去重、契约版本兼容矩阵、传输加密与设备身份认证。

---

> 改造任务清单见内部开发文档（不入库，向团队索取）。
