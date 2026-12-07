//! 推理运行时端口：模型加载、推理、卸载、能力声明与健康检查。
//!
//! 便携版是进程内 ort 会话池，中心版是推理 worker 池或远程后端；
//! 业务层只依赖本 trait，按 `BackendKind` 路由由具体实现负责。

use async_trait::async_trait;
use fg_domain::provenance::BackendKind;
use fg_domain::result::InferenceOutput;
use fg_domain::time::TimeAnchor;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::events::HealthStatus;
use crate::ports::model_catalog::ResourceProfile;

/// 加载模型所需的描述。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RuntimeModelSpec {
    pub model_id: String,
    pub version: String,
    /// 模型文件或制品地址；远程/容器后端可缺省。
    #[serde(default)]
    pub artifact_uri: Option<String>,
    pub backend: BackendKind,
    /// 执行提供器（`cpu` / `cuda` / `directml` / `tensorrt` 等）。
    pub execution_provider: String,
    #[serde(default)]
    pub resource_profile: Option<ResourceProfile>,
}

/// 已加载模型的句柄信息。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LoadedModel {
    pub model_id: String,
    pub version: String,
    pub backend: BackendKind,
    pub loaded_at_ms: i64,
}

/// 单帧输入。
///
/// 双光任务同时携带 rgb 与 ir；音频任务走 `audio`。字节内容由实现按
/// `ModelMetadata.input_schema` 解释，契约层不做编解码。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FrameInput {
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub rgb: Option<Vec<u8>>,
    #[serde(default)]
    pub ir: Option<Vec<u8>>,
    #[serde(default)]
    pub audio: Option<Vec<f32>>,
}

/// 一次推理请求，可含多帧（批处理由实现决定是否真正并行）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InferenceRequest {
    pub model_id: String,
    pub model_version: String,
    pub frames: Vec<FrameInput>,
    pub time: TimeAnchor,
}

/// 运行时能力声明。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RuntimeCapabilities {
    pub supports_batching: bool,
    pub max_batch: u32,
    pub supports_dynamic_shape: bool,
    pub execution_providers: Vec<String>,
    pub backends: Vec<BackendKind>,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum RuntimeError {
    #[error("模型未加载：{0}")]
    NotFound(String),
    #[error("请求非法：{0}")]
    InvalidRequest(String),
    #[error("推理后端不可用：{0}")]
    BackendUnavailable(String),
    #[error("推理失败：{0}")]
    InferenceFailed(String),
}

#[async_trait]
pub trait InferenceRuntime: Send + Sync {
    async fn load(&self, spec: RuntimeModelSpec) -> Result<LoadedModel, RuntimeError>;
    /// 执行推理；返回的每个 `InferenceOutput` 必须携带完整溯源信息。
    async fn infer(&self, request: InferenceRequest) -> Result<Vec<InferenceOutput>, RuntimeError>;
    async fn unload(&self, model_id: &str, version: &str) -> Result<(), RuntimeError>;
    async fn capabilities(&self) -> Result<RuntimeCapabilities, RuntimeError>;
    async fn health(&self) -> Result<HealthStatus, RuntimeError>;
}
