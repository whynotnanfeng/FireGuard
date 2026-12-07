//! 六个端口抽象：业务层只依赖这些 trait，具体实现由 profile 装配注入。
//!
//! 统一约定：
//! - 所有 trait 都是 `Send + Sync`，可以放进 `Arc<dyn ...>` 跨任务共享；
//! - 异步方法统一使用 `async-trait`（全仓择一，保证 dyn 兼容）；
//! - 每个端口定义自己的 `thiserror` 错误枚举，禁止用 `anyhow` 跨越端口边界；
//! - `fakes` 中的内存实现只用于单元测试，不得在生产装配中引用。

pub mod blob_store;
pub mod event_bus;
pub mod fakes;
pub mod fusion_policy;
pub mod inference_runtime;
pub mod model_backend;
pub mod model_catalog;
pub mod repository;

pub use blob_store::{
    BlobMeta, BlobStore, BlobStoreError, LifecycleRule, MultipartUpload, PartInfo, PresignedUrl,
};
pub use event_bus::{EventBus, EventBusError, EventSubscription, Offset};
pub use fusion_policy::{FusionError, FusionParams, FusionPolicy, FusionPolicyRegistry};
pub use inference_runtime::{
    FrameInput, InferenceRequest, InferenceRuntime, LoadedModel, RuntimeCapabilities, RuntimeError,
    RuntimeModelSpec,
};
pub use model_backend::{
    BackendCapabilities, BackendError, BackendHealth, EgressClass, ModelBackend,
};
pub use model_catalog::{
    CanaryState, CatalogError, HealthProbe, HealthProbeKind, InputSchema, LicenseInfo,
    ModelCatalog, ModelMetadata, ModelRegistration, OutputSchema, ResourceProfile,
    ValidationReport,
};
pub use repository::{
    Entity, EntityKind, ListFilter, Repository, RepositoryError, RepositoryTransaction,
    ViewerContext,
};
