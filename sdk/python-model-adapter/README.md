# Python Model Adapter SDK

> **骨架目录**：接口定义已就绪，实现待接入。

## 用途

让社区"带自己的模型来"：用 Python 生态训练/导出的模型通过统一契约接入平台，而不必修改 Rust 内核。Python **不参与生产运行时**，只在适配器内部。

## 接入形态

| 形态 | 说明 |
|---|---|
| `sidecar` | 同机或同 Pod 的 gRPC 推理服务 |
| `container` | 容器化模型服务 |
| `remote` | 第三方 HTTP/gRPC 服务（平台侧默认关闭，需出口白名单与出域管控） |

平台只消费契约，不关心实现语言。

## 必须遵守的契约

1. **注册元数据必填**：`output_kind`、输入 schema、输出 schema、类别表、许可证（SPDX）、权重来源、资源画像。
2. **输出必须是 `InferenceOutput` 信封**（见 `docs/reference/api.md`），携带溯源（`model_id` / `model_version` / `modality` / `backend` / `latency_ms`）。
3. **不得依赖平台内部类型**：适配器通过 gRPC/HTTP 契约通信，不链接 Rust 代码。
4. 远程形态必须支持超时、重试、熔断，并显式声明降级行为（跳过 / 回退本地 / 任务失败）。

## 参考

- 结果契约与 API：`docs/reference/api.md`
- 模型契约与 `ModelBackend`：`rust/crates/fg-contracts/src/ports/model_backend.rs`
- 推理端口抽象：`rust/crates/fg-infer/src/ports.rs`
