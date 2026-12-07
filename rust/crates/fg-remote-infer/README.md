# fg-remote-infer

受控远程模型后端（M1-06）：实现 `fg_contracts::ports::model_backend::ModelBackend` 的
`remote` / `sidecar` / `edge` 三种形态。**这是唯一允许发起网络请求的推理模块**；
`fg-infer`、`fg-media` 的禁止网络/禁止 HTTP 客户端规则保持不变。

进程内形态（`in_process`）由 `fg-infer::ports::RuntimeAdapter` 实现，不在本 crate。

## 启用方式

远程后端**默认关闭**：`RemoteBackendConfig::default()` 的 `enabled = false`，
`data_egress.allowed = false`。此时所有 `infer` 返回 `BackendError::Disabled`，
不会静默返回空结果。

最小启用步骤（由装配层完成，crate 本身不读业务配置）：

```rust
use fg_remote_infer::{DataEgressPolicy, RemoteAuth, RemoteBackend, RemoteBackendConfig};

let config = RemoteBackendConfig {
    enabled: true,
    endpoint: "https://model.example.com".to_string(),
    auth: RemoteAuth::from_env("FIREGUARD_REMOTE_TOKEN"),
    timeout_ms: 5_000,
    max_retries: 2,
    allow_hosts: vec!["model.example.com".to_string()],
    data_egress: DataEgressPolicy {
        allowed: true,
        allow_loopback: false,
        mask_inputs: true,
    },
    ..Default::default()
};
let backend = RemoteBackend::new(config);
```

凭据只从构造参数或 `RemoteAuth::from_env(<变量名>)` 读取；`Debug` 输出固定为
`<redacted>`，日志与审计不会包含 token。

## 协议（骨架）

`endpoint` 视为基址，按以下路径拼接：

| 方法 | 路径 | 说明 |
|---|---|---|
| `POST` | `/v1/infer` | 请求体为 `InferenceRequest` JSON，响应为 `Vec<InferenceOutput>` JSON |
| `GET` | `/v1/health` | 2xx 视为健康 |
| `POST` | `/v1/models/load` | 请求体为 `RuntimeModelSpec`；响应可空或 `LoadedModel` |
| `POST` | `/v1/models/unload` | 请求体 `{ "model_id", "version" }` |

`mask_inputs = true` 时附加请求头 `x-fg-mask-inputs: 1`，由对端执行脱敏；
本地不修改画面字节。响应中的每个 `InferenceOutput` 必须通过
`output_kind == payload.kind()` 一致性校验，否则返回 `InvalidResponse`。

## 安全策略矩阵

| 维度 | 行为 |
|---|---|
| 默认状态 | `enabled=false` + `data_egress.allowed=false`，`infer` 返回 `Disabled` |
| 协议 | 仅 `http` / `https`；拒绝带 userinfo（`user:pass@`）的 URL |
| loopback | remote 默认拒绝；sidecar 强制允许（数据不出本机） |
| link-local / 未指定地址 | 拒绝（含 `169.254.0.0/16`、`fe80::/10`、`0.0.0.0`、`::`） |
| 云元数据地址 | 拒绝 `169.254.169.254`、`100.100.100.200`、`fd00:ec2::254` 与常见元数据主机名 |
| 主机白名单 | `allow_hosts` 非空时按主机名精确匹配；为空且未允许 loopback 时 **fail closed**（全部拒绝） |
| 鉴权 | Bearer token；401/403 映射为 `Unauthorized` |
| 重试 | 仅超时、传输失败与 5xx 指数退避重试；4xx/鉴权/协议错误不重试 |
| 熔断 | 连续失败达到阈值后打开，冷却期内直接返回 `Unavailable` |
| 限流 | `per_sec` / `per_min` 固定窗口；超限返回 `RateLimited` |
| 配额 | `max_calls` / `max_bytes`（请求体字节）；超限返回 `QuotaExceeded` |
| 审计 | `AuditSink::record(RemoteAudit)`；字段仅含动作、模型、`endpoint_host`、出域等级、耗时、结果类别与输出条数 |
| 降级 | `Skip` / `FallbackLocal` / `FailTask`，降级必须写审计与 warn 日志 |

`BackendError` 的 `Display` 不含完整 URL、请求体、凭据或远端堆栈；远端错误只保留
状态码与标准原因短语。

## 降级语义

只有超时、传输失败、`Unavailable` 与 5xx 会触发降级：

- `Skip`：返回空 `Vec`，写 `AuditResult::Degraded { policy: "skip" }` 与 warn 日志；
- `FallbackLocal`：调用 `with_fallback` 注入的本地 `ModelBackend`；未注入时返回显式
  `Unavailable`，不会伪装成功；
- `FailTask`（默认）：把原始错误上抛，由任务层标记失败。

限流、配额、鉴权、非法响应与配置错误不会降级，避免把策略拒绝误当成远端故障。

## sidecar / edge

- `SidecarBackend::new(endpoint, timeout_ms)`：同机 HTTP JSON 服务，复用远程传输层，
  强制 `allow_loopback = true`、`data_egress.allowed = true`；其余白名单、限流、
  配额与降级策略沿用配置。
- `EdgeBackend::new()`：M1 占位骨架，`load` / `infer` / `unload` 均返回
  `Unavailable("edge dispatcher not configured")`，不伪造结果；真正的边缘通道由后续任务接入。

## 与 M1-05 / M1-06 的接线点

- M1-06 契约：`fg-contracts::ports::model_backend::{ModelBackend, BackendError, BackendCapabilities}`。
- 进程内实现：`fg-infer::ports::RuntimeAdapter`（`kind = InProcess`，`egress = None`）。
- 中心版装配：在 profile 装配处按 `BackendKind` 选择 `RuntimeAdapter` / `RemoteBackend` /
  `SidecarBackend` / `EdgeBackend`，业务层只持有 `Arc<dyn ModelBackend>`。
- M1-05 存储/配置适配器负责持久化 `RemoteBackendConfig` 的非敏感部分；token 必须走
  环境变量或密钥托管，不得写进数据库明文或提交到仓库。
- 审计 sink 由上层注入（生产接数据库/日志系统，本 crate 只提供 `MemoryAudit`）。

## 已知限制

- 出域校验按 URL 字面量判断，未做 DNS 解析后的地址复检，DNS rebinding 仍可能绕过；
  政企场景应在网络层再加出口 ACL。
- sidecar 协议尚未与 `sdk/python-model-adapter/` 联调；当前仅为 HTTP JSON 骨架。
- 未实现 gRPC、代理配置、按模型/组织的细粒度出域策略与凭据轮换调度。
- `MemoryAudit` 仅用于测试与诊断，不提供持久化、防篡改与留存期管理。
- `load` / `unload` 的远端响应格式为占位约定，接入真实服务时需要按对端协议调整。
