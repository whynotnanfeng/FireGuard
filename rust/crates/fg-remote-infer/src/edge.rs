//! 边缘后端骨架：M1 只占位，真正的边缘通道由后续任务接入。
//!
//! 明确返回 `Unavailable("edge dispatcher not configured")`，不得伪造成功或空结果；
//! 上层据此显式降级或让任务失败。

use async_trait::async_trait;
use fg_contracts::ports::inference_runtime::{InferenceRequest, LoadedModel, RuntimeModelSpec};
use fg_contracts::ports::model_backend::{
    BackendCapabilities, BackendError, BackendHealth, EgressClass, ModelBackend,
};
use fg_domain::provenance::BackendKind;
use fg_domain::result::InferenceOutput;

const NOT_CONFIGURED: &str = "edge dispatcher not configured";

/// 边缘执行占位后端。
#[derive(Debug, Default)]
pub struct EdgeBackend;

impl EdgeBackend {
    pub fn new() -> Self {
        Self
    }

    fn not_configured() -> BackendError {
        BackendError::Unavailable(NOT_CONFIGURED.to_string())
    }
}

#[async_trait]
impl ModelBackend for EdgeBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Edge
    }

    async fn health(&self) -> BackendHealth {
        BackendHealth::unhealthy(NOT_CONFIGURED)
    }

    async fn load(&self, _spec: &RuntimeModelSpec) -> Result<LoadedModel, BackendError> {
        Err(Self::not_configured())
    }

    async fn infer(
        &self,
        _request: InferenceRequest,
    ) -> Result<Vec<InferenceOutput>, BackendError> {
        Err(Self::not_configured())
    }

    async fn unload(&self, _model_id: &str, _version: &str) -> Result<(), BackendError> {
        Err(Self::not_configured())
    }

    async fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            supports_batching: false,
            max_batch: 1,
            supports_dynamic_shape: true,
            execution_providers: Vec::new(),
            backends: vec![BackendKind::Edge],
            egress: EgressClass::OrgBoundary,
        }
    }
}
