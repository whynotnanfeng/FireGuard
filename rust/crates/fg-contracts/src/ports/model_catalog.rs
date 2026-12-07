//! 模型目录端口：注册、校验、版本、许可证、健康与灰度。
//!
//! 注册元数据是硬门槛：缺少必填字段或字段为空时不得接入融合链路。
//! 本地实现是“目录 + SQLite”，中心版是模型注册中心（对象存储 + PostgreSQL）。

use async_trait::async_trait;
use fg_domain::provenance::BackendKind;
use fg_domain::result::OutputKind;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::events::HealthStatus;

/// 输入 schema 声明：模态、分辨率、通道、采样率与归一化方式。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InputSchema {
    /// 输入模态（`rgb` / `ir` / `dual` / `audio` / `sensor` / `text`）。
    pub modalities: Vec<String>,
    #[serde(default)]
    pub width: Option<u32>,
    #[serde(default)]
    pub height: Option<u32>,
    #[serde(default)]
    pub channels: Option<u8>,
    #[serde(default)]
    pub sample_rate_hz: Option<f64>,
    /// 归一化方式（如 `scale_0_1`、`imagenet`）。
    #[serde(default)]
    pub normalization: Option<String>,
}

/// 输出 schema 声明；`output_kind` 必须与模型元数据一致。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutputSchema {
    pub output_kind: OutputKind,
    /// 输出字段名，用于文档与前端展示；不得为空。
    pub fields: Vec<String>,
}

/// 许可证信息（SPDX 标识 + 权重来源说明）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LicenseInfo {
    pub spdx_id: String,
    /// 权重来源说明（官方发布 / 自训练 / 第三方授权）。
    pub source: String,
}

/// 资源画像：显存、耗时与推荐批大小。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResourceProfile {
    pub recommended_batch_size: u32,
    #[serde(default)]
    pub peak_gpu_memory_mb: Option<u32>,
    #[serde(default)]
    pub typical_latency_ms: Option<f32>,
}

/// 健康探测方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthProbeKind {
    Http,
    Grpc,
    Process,
    Passive,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthProbe {
    pub kind: HealthProbeKind,
    #[serde(default)]
    pub interval_ms: Option<u64>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

/// 模型注册元数据。
///
/// 所有字段都是接入前的硬门槛；省略必填字段会在反序列化阶段失败，
/// 字段存在但为空由 `validate` 拒绝。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelMetadata {
    pub model_id: String,
    pub version: String,
    pub output_kind: OutputKind,
    pub input_schema: InputSchema,
    pub output_schema: OutputSchema,
    pub class_names: Vec<String>,
    /// 类别别名/展示名映射，可选。
    #[serde(default)]
    pub label_config: std::collections::BTreeMap<String, String>,
    pub license: LicenseInfo,
    pub resource_profile: ResourceProfile,
    pub backend: BackendKind,
    pub execution_provider: String,
    pub health_probe: HealthProbe,
}

impl ModelMetadata {
    /// 校验必填字段，返回全部问题（而非首个），便于注册接口一次性提示。
    pub fn validate(&self) -> Vec<String> {
        let mut issues = Vec::new();
        if self.model_id.trim().is_empty() {
            issues.push("model_id 不能为空".to_string());
        }
        if self.version.trim().is_empty() {
            issues.push("version 不能为空".to_string());
        }
        if self.input_schema.modalities.is_empty() {
            issues.push("input_schema.modalities 不能为空".to_string());
        }
        if self.output_schema.fields.is_empty() {
            issues.push("output_schema.fields 不能为空".to_string());
        }
        if self.output_schema.output_kind != self.output_kind {
            issues.push("output_schema.output_kind 与 output_kind 不一致".to_string());
        }
        if self.class_names.is_empty() {
            issues.push("class_names 不能为空".to_string());
        }
        if self.license.spdx_id.trim().is_empty() {
            issues.push("license.spdx_id 不能为空".to_string());
        }
        if self.license.source.trim().is_empty() {
            issues.push("license.source 不能为空".to_string());
        }
        if self.execution_provider.trim().is_empty() {
            issues.push("execution_provider 不能为空".to_string());
        }
        if self.resource_profile.recommended_batch_size == 0 {
            issues.push("resource_profile.recommended_batch_size 必须大于 0".to_string());
        }
        issues
    }
}

/// 注册成功后的回执。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRegistration {
    pub model_id: String,
    pub version: String,
    pub registered_at_ms: i64,
}

/// 校验报告。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidationReport {
    pub model_id: String,
    pub version: String,
    pub ok: bool,
    pub issues: Vec<String>,
}

/// 灰度状态：`percent` 为 0–100 的流量百分比。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanaryState {
    pub model_id: String,
    pub version: String,
    pub percent: u8,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum CatalogError {
    #[error("模型不存在：{0}")]
    NotFound(String),
    #[error("元数据非法：{0:?}")]
    InvalidMetadata(Vec<String>),
    #[error("模型版本已存在：{0}")]
    AlreadyExists(String),
    #[error("模型目录不可用：{0}")]
    Unavailable(String),
}

#[async_trait]
pub trait ModelCatalog: Send + Sync {
    /// 注册新模型版本；元数据校验不通过时返回 `InvalidMetadata`。
    async fn register(&self, metadata: ModelMetadata) -> Result<ModelRegistration, CatalogError>;
    /// 重新校验已注册版本（如权重文件变更后）。
    async fn validate(
        &self,
        model_id: &str,
        version: &str,
    ) -> Result<ValidationReport, CatalogError>;
    /// 列出某个模型的全部版本。
    async fn list_versions(&self, model_id: &str) -> Result<Vec<String>, CatalogError>;
    async fn license(&self, model_id: &str, version: &str) -> Result<LicenseInfo, CatalogError>;
    async fn health(&self, model_id: &str, version: &str) -> Result<HealthStatus, CatalogError>;
    /// 设置灰度比例；超过 100 视为非法元数据。
    async fn set_canary(
        &self,
        model_id: &str,
        version: &str,
        percent: u8,
    ) -> Result<CanaryState, CatalogError>;
}
