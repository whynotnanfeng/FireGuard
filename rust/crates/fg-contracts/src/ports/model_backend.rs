//! 模型后端端口（M1-06）：进程内 / sidecar / 远程 / 容器任务 / 边缘五种形态共用同一接口。
//!
//! 业务层只依赖本 trait，具体实现按 profile 装配注入。远程形态是唯一允许数据
//! 出域的路径，实现方必须显式配置白名单、审计、配额与降级策略；本契约只定义
//! 边界，不承载任何具体传输或凭据。

use async_trait::async_trait;
use fg_domain::provenance::BackendKind;
use fg_domain::result::InferenceOutput;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::events::HealthStatus;
use crate::ports::inference_runtime::{InferenceRequest, LoadedModel, RuntimeModelSpec};

/// 数据出域等级，随能力声明一起上抛，供上层策略与审计判断。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EgressClass {
    /// 数据不出本机（进程内、同机 sidecar）。
    None,
    /// 数据离开本机但仍在组织边界内（边缘盒、私有集群）。
    OrgBoundary,
    /// 数据发往第三方服务，需要全局开关、白名单与脱敏。
    ThirdParty,
}

/// 后端健康快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackendHealth {
    pub status: HealthStatus,
    #[serde(default)]
    pub detail: Option<String>,
}

impl BackendHealth {
    pub fn healthy() -> Self {
        Self {
            status: HealthStatus::Healthy,
            detail: None,
        }
    }

    pub fn degraded(detail: impl Into<String>) -> Self {
        Self {
            status: HealthStatus::Degraded,
            detail: Some(detail.into()),
        }
    }

    pub fn unhealthy(detail: impl Into<String>) -> Self {
        Self {
            status: HealthStatus::Unhealthy,
            detail: Some(detail.into()),
        }
    }
}

/// 后端能力声明：是否支持批处理、动态 shape、可用执行提供器与出域等级。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BackendCapabilities {
    pub supports_batching: bool,
    pub max_batch: u32,
    pub supports_dynamic_shape: bool,
    pub execution_providers: Vec<String>,
    pub backends: Vec<BackendKind>,
    pub egress: EgressClass,
}

/// 模型后端错误。
///
/// `Display` 文本只描述类别，不得携带凭据、完整 URL 查询串或远端堆栈；
/// 远端状态码与脱敏后的原因短语放在 `Remote` 变体内。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum BackendError {
    #[error("模型后端已禁用")]
    Disabled,
    #[error("未授权或数据出域被拒绝")]
    Unauthorized,
    #[error("请求超时")]
    Timeout,
    #[error("传输失败")]
    Transport(String),
    #[error("远端返回错误（状态码 {status}）：{message}")]
    Remote { status: u16, message: String },
    #[error("调用被限流")]
    RateLimited,
    #[error("调用配额已用尽")]
    QuotaExceeded,
    #[error("输入或响应非法：{0}")]
    InvalidResponse(String),
    #[error("模型加载失败：{0}")]
    LoadFailed(String),
    #[error("后端不可用：{0}")]
    Unavailable(String),
}

impl BackendError {
    /// 只有可能瞬时恢复的错误才值得重试。
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Timeout | Self::Transport(_) => true,
            Self::Remote { status, .. } => *status >= 500,
            _ => false,
        }
    }

    /// 远程暂时不可用时允许按配置降级；配置/鉴权/协议错误必须显式暴露。
    pub fn is_degradable(&self) -> bool {
        matches!(
            self,
            Self::Timeout | Self::Transport(_) | Self::Unavailable(_)
        ) || matches!(self, Self::Remote { status, .. } if *status >= 500)
    }
}

#[async_trait]
pub trait ModelBackend: Send + Sync {
    /// 本实现对应的部署形态。
    fn kind(&self) -> BackendKind;

    /// 健康快照；实现内部错误应映射为 `Unhealthy` / `Degraded`，不得 panic。
    async fn health(&self) -> BackendHealth;

    /// 加载模型；远程形态下由远端服务负责真正的会话创建。
    async fn load(&self, spec: &RuntimeModelSpec) -> Result<LoadedModel, BackendError>;

    /// 执行一次推理；返回的每个输出必须携带完整溯源信息。
    async fn infer(&self, request: InferenceRequest) -> Result<Vec<InferenceOutput>, BackendError>;

    /// 卸载模型。
    async fn unload(&self, model_id: &str, version: &str) -> Result<(), BackendError>;

    /// 能力声明。
    async fn capabilities(&self) -> BackendCapabilities;
}
