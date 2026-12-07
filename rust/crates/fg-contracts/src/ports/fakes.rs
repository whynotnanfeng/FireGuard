//! 六个端口的内存实现，仅供单元测试与装配占位，不用于生产。
//!
//! 这些实现必须能通过行为测试（发布/订阅/重放、可见性过滤、分片上传、
//! 假推理、注册校验、策略分派），以便上层在没有真实后端时也能写单测。

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use fg_domain::provenance::BackendKind;
use fg_domain::result::{InferenceOutput, OutputKind};
use fg_domain::time::now_epoch_ms;
use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};

use crate::events::{Event, HealthStatus};
use crate::ports::blob_store::{
    BlobMeta, BlobStore, BlobStoreError, MultipartUpload, PartInfo, PresignedUrl,
};
use crate::ports::event_bus::{EventBus, EventBusError, EventSubscription, Offset};
use crate::ports::fusion_policy::{FusionError, FusionParams, FusionPolicy};
use crate::ports::inference_runtime::{
    InferenceRequest, InferenceRuntime, LoadedModel, RuntimeCapabilities, RuntimeError,
    RuntimeModelSpec,
};
use crate::ports::model_catalog::{
    CanaryState, CatalogError, LicenseInfo, ModelCatalog, ModelMetadata, ModelRegistration,
    ValidationReport,
};
use crate::ports::repository::{
    Entity, ListFilter, Repository, RepositoryError, RepositoryTransaction, ViewerContext,
};

/// 统一处理 Mutex 中毒：测试替身不应因单条断言失败而级联 panic。
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

// ---------------------------------------------------------------- EventBus

struct LoggedEvent {
    topic: String,
    offset: Offset,
    event: Event,
}

struct Subscriber {
    topic: String,
    tx: UnboundedSender<Event>,
}

#[derive(Default)]
struct BusState {
    next_offset: u64,
    log: Vec<LoggedEvent>,
    subscribers: Vec<Subscriber>,
}

/// 进程内事件总线替身：同一主题全量扇出，offset 单调递增，支持重放。
#[derive(Default)]
pub struct InMemoryEventBus {
    state: Mutex<BusState>,
}

impl InMemoryEventBus {
    pub fn new() -> Self {
        Self::default()
    }

    /// 已记录的事件条数（用于断言重放与扇出）。
    pub fn history_len(&self) -> usize {
        lock(&self.state).log.len()
    }

    pub fn is_empty(&self) -> bool {
        self.history_len() == 0
    }
}

#[async_trait]
impl EventBus for InMemoryEventBus {
    async fn publish(&self, topic: &str, event: Event) -> Result<Offset, EventBusError> {
        if topic.trim().is_empty() {
            return Err(EventBusError::InvalidTopic(topic.to_string()));
        }
        let mut state = lock(&self.state);
        state.next_offset = state.next_offset.saturating_add(1);
        let offset = Offset(state.next_offset);
        state.log.push(LoggedEvent {
            topic: topic.to_string(),
            offset,
            event: event.clone(),
        });
        // 发送失败说明接收端已关闭，顺手丢弃该订阅，避免无界队列持续积压。
        state
            .subscribers
            .retain(|sub| sub.topic != topic || sub.tx.send(event.clone()).is_ok());
        Ok(offset)
    }

    async fn subscribe(
        &self,
        topic: &str,
        group: Option<&str>,
    ) -> Result<EventSubscription, EventBusError> {
        if topic.trim().is_empty() {
            return Err(EventBusError::InvalidTopic(topic.to_string()));
        }
        let (tx, rx) = unbounded_channel();
        lock(&self.state).subscribers.push(Subscriber {
            topic: topic.to_string(),
            tx,
        });
        Ok(EventSubscription::new(topic, group.map(str::to_string), rx))
    }

    async fn replay(
        &self,
        topic: &str,
        from: Offset,
        limit: usize,
    ) -> Result<Vec<Event>, EventBusError> {
        let state = lock(&self.state);
        Ok(state
            .log
            .iter()
            .filter(|entry| entry.topic == topic && entry.offset.0 > from.0)
            .take(limit)
            .map(|entry| entry.event.clone())
            .collect())
    }
}

// ------------------------------------------------------------- Repository

/// 进程内仓储替身：每个实体类型一份 `Arc<Mutex<...>>` 存储。
pub struct InMemoryRepository<T: Entity> {
    rows: Arc<Mutex<HashMap<String, T>>>,
}

impl<T: Entity> Default for InMemoryRepository<T> {
    fn default() -> Self {
        Self {
            rows: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}

impl<T: Entity> InMemoryRepository<T> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn row_count(&self) -> usize {
        lock(&self.rows).len()
    }
}

#[async_trait]
impl<T: Entity> Repository<T> for InMemoryRepository<T> {
    async fn get(&self, id: &str) -> Result<Option<T>, RepositoryError> {
        Ok(lock(&self.rows).get(id).cloned())
    }

    async fn insert(&self, entity: &T) -> Result<(), RepositoryError> {
        let id = entity.entity_id().to_string();
        let mut rows = lock(&self.rows);
        if rows.contains_key(&id) {
            return Err(RepositoryError::Conflict(id));
        }
        rows.insert(id, entity.clone());
        Ok(())
    }

    async fn update(&self, entity: &T) -> Result<(), RepositoryError> {
        let id = entity.entity_id().to_string();
        let mut rows = lock(&self.rows);
        if !rows.contains_key(&id) {
            return Err(RepositoryError::NotFound(id));
        }
        rows.insert(id, entity.clone());
        Ok(())
    }

    async fn delete(&self, id: &str) -> Result<bool, RepositoryError> {
        Ok(lock(&self.rows).remove(id).is_some())
    }

    async fn list_visible(
        &self,
        viewer: &ViewerContext,
        filter: &ListFilter,
    ) -> Result<Vec<T>, RepositoryError> {
        let rows = lock(&self.rows);
        let mut items: Vec<T> = rows
            .values()
            .filter(|entity| viewer.can_view(*entity))
            .filter(|entity| filter.matches(*entity))
            .cloned()
            .collect();
        // 固定按 id 排序，让分页与断言不依赖 HashMap 的迭代顺序。
        items.sort_by(|a, b| a.entity_id().cmp(b.entity_id()));
        Ok(items
            .into_iter()
            .skip(filter.offset)
            .take(filter.limit.unwrap_or(usize::MAX))
            .collect())
    }

    async fn begin(&self) -> Result<Box<dyn RepositoryTransaction<T>>, RepositoryError> {
        Ok(Box::new(InMemoryTransaction {
            rows: Arc::clone(&self.rows),
            ops: Vec::new(),
            finished: false,
        }))
    }
}

enum TxOp<T> {
    Insert(T),
    Delete(String),
}

struct InMemoryTransaction<T: Entity> {
    rows: Arc<Mutex<HashMap<String, T>>>,
    ops: Vec<TxOp<T>>,
    finished: bool,
}

#[async_trait]
impl<T: Entity> RepositoryTransaction<T> for InMemoryTransaction<T> {
    async fn insert(&mut self, entity: T) -> Result<(), RepositoryError> {
        if self.finished {
            return Err(RepositoryError::Conflict("事务已结束".to_string()));
        }
        self.ops.push(TxOp::Insert(entity));
        Ok(())
    }

    async fn delete(&mut self, id: &str) -> Result<bool, RepositoryError> {
        if self.finished {
            return Err(RepositoryError::Conflict("事务已结束".to_string()));
        }
        let exists = lock(&self.rows).contains_key(id);
        if exists {
            self.ops.push(TxOp::Delete(id.to_string()));
        }
        Ok(exists)
    }

    async fn commit(mut self: Box<Self>) -> Result<(), RepositoryError> {
        if self.finished {
            return Err(RepositoryError::Conflict("事务已结束".to_string()));
        }
        {
            let mut rows = lock(&self.rows);
            for op in self.ops.drain(..) {
                match op {
                    TxOp::Insert(entity) => {
                        rows.insert(entity.entity_id().to_string(), entity);
                    }
                    TxOp::Delete(id) => {
                        rows.remove(&id);
                    }
                }
            }
        }
        self.finished = true;
        Ok(())
    }

    async fn rollback(mut self: Box<Self>) -> Result<(), RepositoryError> {
        self.ops.clear();
        self.finished = true;
        Ok(())
    }
}

// -------------------------------------------------------------- BlobStore

#[derive(Default)]
struct PendingUpload {
    key: String,
    parts: BTreeMap<u32, Vec<u8>>,
}

#[derive(Default)]
struct BlobState {
    objects: HashMap<String, Vec<u8>>,
    uploads: HashMap<String, PendingUpload>,
}

/// 进程内对象存储替身：分片上传完成时按分片号顺序拼接。
#[derive(Default)]
pub struct InMemoryBlobStore {
    state: Mutex<BlobState>,
    upload_seq: AtomicU64,
}

impl InMemoryBlobStore {
    pub fn new() -> Self {
        Self::default()
    }
}

fn blob_meta(key: &str, size_bytes: u64) -> BlobMeta {
    BlobMeta {
        key: key.to_string(),
        size_bytes,
        content_type: None,
        updated_at_ms: Some(now_epoch_ms()),
    }
}

#[async_trait]
impl BlobStore for InMemoryBlobStore {
    async fn put(&self, key: &str, bytes: &[u8]) -> Result<BlobMeta, BlobStoreError> {
        if key.trim().is_empty() {
            return Err(BlobStoreError::Backend("key 不能为空".to_string()));
        }
        lock(&self.state)
            .objects
            .insert(key.to_string(), bytes.to_vec());
        Ok(blob_meta(key, bytes.len() as u64))
    }

    async fn get(&self, key: &str) -> Result<Vec<u8>, BlobStoreError> {
        lock(&self.state)
            .objects
            .get(key)
            .cloned()
            .ok_or_else(|| BlobStoreError::NotFound(key.to_string()))
    }

    /// 删除是幂等的：对象不存在也视为成功，与 S3 语义一致。
    async fn delete(&self, key: &str) -> Result<(), BlobStoreError> {
        lock(&self.state).objects.remove(key);
        Ok(())
    }

    async fn list(&self, prefix: &str) -> Result<Vec<BlobMeta>, BlobStoreError> {
        let state = lock(&self.state);
        let mut metas: Vec<BlobMeta> = state
            .objects
            .iter()
            .filter(|(key, _)| key.starts_with(prefix))
            .map(|(key, bytes)| blob_meta(key, bytes.len() as u64))
            .collect();
        metas.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(metas)
    }

    async fn create_multipart(&self, key: &str) -> Result<MultipartUpload, BlobStoreError> {
        let seq = self.upload_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let upload_id = format!("upload-{seq}");
        lock(&self.state).uploads.insert(
            upload_id.clone(),
            PendingUpload {
                key: key.to_string(),
                parts: BTreeMap::new(),
            },
        );
        Ok(MultipartUpload {
            upload_id,
            key: key.to_string(),
            created_at_ms: now_epoch_ms(),
        })
    }

    async fn upload_part(
        &self,
        upload_id: &str,
        part_number: u32,
        bytes: &[u8],
    ) -> Result<PartInfo, BlobStoreError> {
        if part_number == 0 {
            return Err(BlobStoreError::InvalidPart(
                "分片号必须从 1 开始".to_string(),
            ));
        }
        let mut state = lock(&self.state);
        let upload = state
            .uploads
            .get_mut(upload_id)
            .ok_or_else(|| BlobStoreError::NotFound(upload_id.to_string()))?;
        upload.parts.insert(part_number, bytes.to_vec());
        Ok(PartInfo {
            part_number,
            size_bytes: bytes.len() as u64,
            // 替身不做真实摘要，仅保证同一分片参数稳定可断言。
            etag: format!("part-{part_number}-{}", bytes.len()),
        })
    }

    async fn complete_multipart(&self, upload_id: &str) -> Result<BlobMeta, BlobStoreError> {
        let mut state = lock(&self.state);
        let upload = state
            .uploads
            .remove(upload_id)
            .ok_or_else(|| BlobStoreError::NotFound(upload_id.to_string()))?;
        let mut merged = Vec::new();
        for (index, (number, part)) in upload.parts.iter().enumerate() {
            let expected = index as u32 + 1;
            if *number != expected {
                return Err(BlobStoreError::InvalidPart(format!(
                    "分片号不连续：期望 {expected}，实际 {number}"
                )));
            }
            merged.extend_from_slice(part);
        }
        let size_bytes = merged.len() as u64;
        state.objects.insert(upload.key.clone(), merged);
        Ok(blob_meta(&upload.key, size_bytes))
    }

    async fn set_lifecycle(
        &self,
        _rule: crate::ports::blob_store::LifecycleRule,
    ) -> Result<(), BlobStoreError> {
        // 本地/内存实现没有对象存储的生命周期能力。
        Err(BlobStoreError::Unsupported("lifecycle"))
    }

    async fn presign_get(
        &self,
        key: &str,
        _ttl_seconds: u64,
    ) -> Result<PresignedUrl, BlobStoreError> {
        Ok(PresignedUrl {
            url: format!("/storage/{key}"),
            expires_at_ms: now_epoch_ms(),
        })
    }
}

// -------------------------------------------------------- InferenceRuntime

#[derive(Default)]
struct FakeRuntimeState {
    loaded: Vec<LoadedModel>,
    outputs: Vec<InferenceOutput>,
    failure: Option<String>,
}

/// 假推理运行时：返回预置输出，用于验证上层对结果的处理。
#[derive(Default)]
pub struct FakeInferenceRuntime {
    state: Mutex<FakeRuntimeState>,
}

impl FakeInferenceRuntime {
    pub fn new() -> Self {
        Self::default()
    }

    /// 预置每次 `infer` 返回的输出。
    pub fn with_outputs(outputs: Vec<InferenceOutput>) -> Self {
        let runtime = Self::default();
        lock(&runtime.state).outputs = outputs;
        runtime
    }

    /// 注入失败，验证上层错误处理。
    pub fn set_failure(&self, message: impl Into<String>) {
        lock(&self.state).failure = Some(message.into());
    }

    pub fn loaded_count(&self) -> usize {
        lock(&self.state).loaded.len()
    }
}

#[async_trait]
impl InferenceRuntime for FakeInferenceRuntime {
    async fn load(&self, spec: RuntimeModelSpec) -> Result<LoadedModel, RuntimeError> {
        let loaded = LoadedModel {
            model_id: spec.model_id,
            version: spec.version,
            backend: spec.backend,
            loaded_at_ms: now_epoch_ms(),
        };
        lock(&self.state).loaded.push(loaded.clone());
        Ok(loaded)
    }

    async fn infer(&self, request: InferenceRequest) -> Result<Vec<InferenceOutput>, RuntimeError> {
        let state = lock(&self.state);
        if let Some(message) = &state.failure {
            return Err(RuntimeError::InferenceFailed(message.clone()));
        }
        let loaded = state.loaded.iter().any(|model| {
            model.model_id == request.model_id && model.version == request.model_version
        });
        if !loaded {
            return Err(RuntimeError::NotFound(format!(
                "{}@{}",
                request.model_id, request.model_version
            )));
        }
        Ok(state.outputs.clone())
    }

    async fn unload(&self, model_id: &str, version: &str) -> Result<(), RuntimeError> {
        let mut state = lock(&self.state);
        let before = state.loaded.len();
        state
            .loaded
            .retain(|model| !(model.model_id == model_id && model.version == version));
        if state.loaded.len() == before {
            return Err(RuntimeError::NotFound(format!("{model_id}@{version}")));
        }
        Ok(())
    }

    async fn capabilities(&self) -> Result<RuntimeCapabilities, RuntimeError> {
        Ok(RuntimeCapabilities {
            supports_batching: true,
            max_batch: 8,
            supports_dynamic_shape: true,
            execution_providers: vec!["cpu".to_string()],
            backends: vec![BackendKind::InProcess],
        })
    }

    async fn health(&self) -> Result<HealthStatus, RuntimeError> {
        Ok(HealthStatus::Healthy)
    }
}

// -------------------------------------------------------------- ModelCatalog

#[derive(Default)]
struct CatalogState {
    models: HashMap<(String, String), ModelMetadata>,
    canary: HashMap<(String, String), u8>,
}

/// 内存模型目录替身：注册校验规则与生产实现保持一致。
#[derive(Default)]
pub struct InMemoryModelCatalog {
    state: Mutex<CatalogState>,
}

impl InMemoryModelCatalog {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn model_count(&self) -> usize {
        lock(&self.state).models.len()
    }

    /// 查询灰度比例，供测试与装配校验。
    pub fn canary_of(&self, model_id: &str, version: &str) -> Option<u8> {
        lock(&self.state)
            .canary
            .get(&key_of(model_id, version))
            .copied()
    }
}

fn key_of(model_id: &str, version: &str) -> (String, String) {
    (model_id.to_string(), version.to_string())
}

#[async_trait]
impl ModelCatalog for InMemoryModelCatalog {
    async fn register(&self, metadata: ModelMetadata) -> Result<ModelRegistration, CatalogError> {
        let issues = metadata.validate();
        if !issues.is_empty() {
            return Err(CatalogError::InvalidMetadata(issues));
        }
        let key = key_of(&metadata.model_id, &metadata.version);
        let mut state = lock(&self.state);
        if state.models.contains_key(&key) {
            return Err(CatalogError::AlreadyExists(format!(
                "{}@{}",
                metadata.model_id, metadata.version
            )));
        }
        let registration = ModelRegistration {
            model_id: metadata.model_id.clone(),
            version: metadata.version.clone(),
            registered_at_ms: now_epoch_ms(),
        };
        state.models.insert(key, metadata);
        Ok(registration)
    }

    async fn validate(
        &self,
        model_id: &str,
        version: &str,
    ) -> Result<ValidationReport, CatalogError> {
        let state = lock(&self.state);
        let metadata = state
            .models
            .get(&key_of(model_id, version))
            .ok_or_else(|| CatalogError::NotFound(format!("{model_id}@{version}")))?;
        let issues = metadata.validate();
        Ok(ValidationReport {
            model_id: model_id.to_string(),
            version: version.to_string(),
            ok: issues.is_empty(),
            issues,
        })
    }

    async fn list_versions(&self, model_id: &str) -> Result<Vec<String>, CatalogError> {
        let state = lock(&self.state);
        let mut versions: Vec<String> = state
            .models
            .keys()
            .filter(|(id, _)| id == model_id)
            .map(|(_, version)| version.clone())
            .collect();
        versions.sort();
        Ok(versions)
    }

    async fn license(&self, model_id: &str, version: &str) -> Result<LicenseInfo, CatalogError> {
        let state = lock(&self.state);
        state
            .models
            .get(&key_of(model_id, version))
            .map(|metadata| metadata.license.clone())
            .ok_or_else(|| CatalogError::NotFound(format!("{model_id}@{version}")))
    }

    async fn health(&self, model_id: &str, version: &str) -> Result<HealthStatus, CatalogError> {
        let state = lock(&self.state);
        if !state.models.contains_key(&key_of(model_id, version)) {
            return Err(CatalogError::NotFound(format!("{model_id}@{version}")));
        }
        Ok(HealthStatus::Healthy)
    }

    async fn set_canary(
        &self,
        model_id: &str,
        version: &str,
        percent: u8,
    ) -> Result<CanaryState, CatalogError> {
        if percent > 100 {
            return Err(CatalogError::InvalidMetadata(vec![
                "灰度比例必须在 0-100".to_string()
            ]));
        }
        let mut state = lock(&self.state);
        if !state.models.contains_key(&key_of(model_id, version)) {
            return Err(CatalogError::NotFound(format!("{model_id}@{version}")));
        }
        state.canary.insert(key_of(model_id, version), percent);
        Ok(CanaryState {
            model_id: model_id.to_string(),
            version: version.to_string(),
            percent,
        })
    }
}

// ------------------------------------------------------------- FusionPolicy

/// 直通策略：原样返回输入，用于验证注册表分派与输入校验。
pub struct PassthroughFusionPolicy {
    kind: OutputKind,
}

impl PassthroughFusionPolicy {
    pub fn new(kind: OutputKind) -> Self {
        Self { kind }
    }
}

impl FusionPolicy for PassthroughFusionPolicy {
    fn kind(&self) -> OutputKind {
        self.kind
    }

    fn fuse(
        &self,
        inputs: &[InferenceOutput],
        _params: &FusionParams,
    ) -> Result<Vec<InferenceOutput>, FusionError> {
        Ok(inputs.to_vec())
    }
}
