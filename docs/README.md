# 文档中心 (Documentation Center)

欢迎使用 **火灾监测系统 (FireGuard)**。本目录收录对外文档。

## 两个发行版

FireGuard 提供两个发行版，**共用一份内核**；能力集、安全基线、数据模型与 API 一致，差异只在装配形态与规模。

| 发行版 | 定位 | 文档 |
|---|---|---|
| 便携 / 边缘版 | 单机单点位、离线可用、零外部依赖；也可作为中心版的边缘节点 | [portable/](./portable/) |
| 中心 / 平台版 | 多站点集中监测、7×24、水平扩展、政企合规可验收 | [platform/](./platform/) |

## 文档结构

```
docs/
├── README.md                        本文件
├── usage-and-deployment.md          使用与部署指南（双版本 + WSL2 本机测试）
├── portable/                        便携 / 边缘版
│   ├── README.md                    定位、场景、交付、profile、能力边界
│   └── quickstart.md                部署与启动（v3.0.0 现状，待按双版本重写）
├── platform/                        中心 / 平台版
│   ├── README.md                    定位、场景、部署导航、规模分档、分层单元
│   └── deploy.md                    部署步骤（compose / Helm / systemd 选型与检查）
├── reference/                       跨版本共用参考
│   ├── api.md                       API（v3.0.0 现状，契约化后重写）
│   ├── database.md                  SQLite schema（迁移 PostgreSQL 后重写）
│   ├── frontend.md                  前端结构（播放层重构后更新）
│   ├── onnx-export.md               模型导出与元数据注入
│   ├── test-cases.md                回归用例（需扩展多路 / 跨进程 / 边缘上行）
│   └── test-scenarios-migration.md  原 Python 110 个测试场景（Rust 迁移依据）
└── simulator.md                     流模拟控制台（独立项目）
```

## 文档状态

| 文档 | 状态 |
|---|---|
| `usage-and-deployment.md` | 双版本使用与部署入口（含 WSL2 本机测试中心版） |
| `portable/README.md`、`platform/README.md` | 按双版本设计编写 |
| `platform/deploy.md` | 中心版部署入口（compose / Helm / systemd 选型与就绪检查） |
| `reference/onnx-export.md`、`reference/test-cases.md`、`simulator.md` | 长期有效 |
| `reference/test-scenarios-migration.md` | 原 Python 测试场景清单，作为 Rust 测试迁移依据 |
| `portable/quickstart.md`、`reference/api.md`、`reference/database.md`、`reference/frontend.md` | **描述 v3.0.0 单进程现状**，随双版本改造重写 |

历史文档（v3.0.0 架构描述、重构方案、验收记录、架构对比、项目概览与总结）已于 2026-12-07 清理。

## 核心技术栈

| 模块 | 技术选型 |
|---|---|
| **生产运行时** | Rust：axum + sqlx + ort + FFmpeg/MediaMTX 编排（`rust/fireguardd`） |
| **前端** | Vue 3 + Ant Design Vue 4 + Vite + Pinia + hls.js |
| **AI 推理** | ONNX Runtime（DirectML 开箱即用；可选 CUDA 运行时包） |
| **事件总线** | 进程内 broadcast（无 Redis 依赖） |
| **视频交付** | HLS 标注通道 + 历史快照播放列表 |
| **流媒体网关** | MediaMTX v1.18.1 (RTSP/HLS/WebRTC) |
| **视频采集器** | FFmpeg 子进程采集（真实 PTS + MediaClock） |
| **数据存储** | SQLite (WAL)，仓储层 `fg-store` |

Python 后端已于 2026-12-07 清理，不参与生产。

## 内部文档（不入库）

以下文档仅供内部开发使用，**不进入仓库**，需向团队索取：

| 文档 | 用途 |
|---|---|
| `docs/development/development-plan.md` | 执行版开发文档：72 个编号任务、契约落成可编译接口的交付物、安全网做法、目录骨架、Onboarding、FAQ |
| `.trae/documents/dual-edition-design-plan.md` | 设计与论证：八维评估、决策依据 |
| `CLAUDE.md` | 项目约定与运维经验 |

## 口径变更（2026-12-07）

| 变更 | 状态 |
|---|---|
| Python 后端清理；110 个测试场景提取为 `reference/test-scenarios-migration.md` | 已完成 |
| `rust/` 入库、历史清空为单提交、dev 成为唯一事实源 | 已完成 |
| 四版手工同步废弃 | 已完成 |
| MSRV 更正为 **1.92**（`ort 2.0.0-rc.15` 要求） | 已完成 |
| 依赖门禁将新增 `fg-remote-infer` 与 `fg-server` 规则 | 待执行（P-C06） |

变更日志见仓库根 [CHANGELOG.md](../CHANGELOG.md)。
