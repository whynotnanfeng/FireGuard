//! 同机 sidecar 后端：复用远程实现与 HTTP 传输，只放开 loopback 出域。
//!
//! sidecar 与远程后端的协议一致（`/v1/infer`、`/v1/health`、`/v1/models/*`），
//! 差别只在出域策略：sidecar 允许 `127.0.0.1` / `localhost`，数据不出本机。

use std::sync::Arc;

use async_trait::async_trait;
use fg_contracts::ports::inference_runtime::{InferenceRequest, LoadedModel, RuntimeModelSpec};
use fg_contracts::ports::model_backend::{
    BackendCapabilities, BackendError, BackendHealth, ModelBackend,
};
use fg_domain::provenance::BackendKind;
use fg_domain::result::InferenceOutput;

use crate::audit::AuditSink;
use crate::remote::{RemoteBackend, RemoteBackendConfig};

/// sidecar 后端骨架。
pub struct SidecarBackend {
    inner: RemoteBackend,
}

impl SidecarBackend {
    /// 便捷构造：默认指向本机 HTTP 服务，无凭据。
    pub fn new(endpoint: impl Into<String>, timeout_ms: u64) -> Self {
        Self::from_config(RemoteBackendConfig {
            endpoint: endpoint.into(),
            timeout_ms,
            ..Default::default()
        })
    }

    /// 从远程配置构造；强制启用并放开 loopback，其余策略（白名单、配额、降级）沿用。
    pub fn from_config(mut config: RemoteBackendConfig) -> Self {
        config.enabled = true;
        config.data_egress.allowed = true;
        config.data_egress.allow_loopback = true;
        Self {
            inner: RemoteBackend::new(config).with_kind(BackendKind::Sidecar),
        }
    }

    pub fn with_fallback(mut self, fallback: Arc<dyn ModelBackend>) -> Self {
        self.inner.set_fallback(fallback);
        self
    }

    pub fn with_audit(mut self, sink: Arc<dyn AuditSink>) -> Self {
        self.inner.set_audit(sink);
        self
    }
}

#[async_trait]
impl ModelBackend for SidecarBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Sidecar
    }

    async fn health(&self) -> BackendHealth {
        ModelBackend::health(&self.inner).await
    }

    async fn load(&self, spec: &RuntimeModelSpec) -> Result<LoadedModel, BackendError> {
        ModelBackend::load(&self.inner, spec).await
    }

    async fn infer(&self, request: InferenceRequest) -> Result<Vec<InferenceOutput>, BackendError> {
        ModelBackend::infer(&self.inner, request).await
    }

    async fn unload(&self, model_id: &str, version: &str) -> Result<(), BackendError> {
        ModelBackend::unload(&self.inner, model_id, version).await
    }

    async fn capabilities(&self) -> BackendCapabilities {
        ModelBackend::capabilities(&self.inner).await
    }
}
