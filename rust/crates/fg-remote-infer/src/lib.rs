//! 受控远程模型后端（M1-06）。
//!
//! 这是唯一允许发起网络请求的推理模块；`fg-infer` / `fg-media` 的禁止网络规则不变。
//! 远程形态默认关闭，开启后必须经过出域白名单、审计、限流/配额与显式降级策略。

pub mod audit;
pub mod edge;
pub mod remote;
pub mod sidecar;
mod transport;

pub use audit::{AuditResult, AuditSink, MemoryAudit, RemoteAction, RemoteAudit};
pub use edge::EdgeBackend;
pub use remote::{
    BreakerConfig, DataEgressPolicy, DegradationPolicy, Quota, RateLimitConfig, RemoteAuth,
    RemoteBackend, RemoteBackendConfig,
};
pub use sidecar::SidecarBackend;
