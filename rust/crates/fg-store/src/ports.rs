//! 六个端口的便携版实现（P-C01）：SQLite 仓储、本地文件对象存储与模型目录。
//!
//! 业务层只依赖 `fg-contracts::ports` 中的 trait；本模块是便携版的装配实现，
//! 中心版会换成 PostgreSQL / MinIO / 模型注册中心，不需要改动业务代码。
//!
//! 取舍：
//! - SQL 直接写在本文件，且只使用 `tasks` / `model_catalog_entries` 的显式列，
//!   不依赖 `models::TaskRow` 的字段（该行结构仍在演进中）；
//! - 本地对象存储的键只接受相对路径，拒绝绝对路径、`..` 与盘符前缀；
//! - 分片上传的临时文件保存在主根目录的 `.multipart/` 下，列举时自动跳过。

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use async_trait::async_trait;
use fg_contracts::events::HealthStatus;
use fg_contracts::ports::blob_store::{
    BlobMeta, BlobStore, BlobStoreError, MultipartUpload, PartInfo, PresignedUrl,
};
use fg_contracts::ports::model_catalog::{
    CanaryState, CatalogError, LicenseInfo, ModelCatalog, ModelMetadata, ModelRegistration,
    ValidationReport,
};
use fg_contracts::ports::repository::{
    Entity, EntityKind, ListFilter, Repository, RepositoryError, RepositoryTransaction,
    ViewerContext,
};
use fg_domain::time::{fmt_db, now_beijing, now_epoch_ms};

use crate::DbPool;

// --------------------------------------------------------------- Repository

/// 任务实体的端口视图。
///
/// `tasks` 表当前没有组织列，`org_id` 恒为 `None`；可见性因此退化为
/// “管理员全可见 / 属主可见”，与端口契约中的组织规则保持兼容。
#[derive(Debug, Clone, PartialEq)]
pub struct TaskEntity {
    pub id: String,
    pub user_id: String,
    pub org_id: Option<String>,
    pub name: String,
    pub status: String,
    pub task_type: String,
}

impl Entity for TaskEntity {
    fn entity_id(&self) -> &str {
        &self.id
    }

    fn kind(&self) -> EntityKind {
        EntityKind::Task
    }

    fn org_id(&self) -> Option<&str> {
        self.org_id.as_deref()
    }

    fn owner_user_id(&self) -> Option<&str> {
        Some(&self.user_id)
    }
}

#[derive(Debug, Clone, sqlx::FromRow)]
struct TaskEntityRow {
    id: String,
    user_id: String,
    name: String,
    status: String,
    task_type: String,
}

impl From<TaskEntityRow> for TaskEntity {
    fn from(row: TaskEntityRow) -> Self {
        Self {
            id: row.id,
            user_id: row.user_id,
            org_id: None,
            name: row.name,
            status: row.status,
            task_type: row.task_type,
        }
    }
}

const TASK_COLUMNS: &str = "id, user_id, name, status, task_type";

// v3 迁移后主模型只存在 `task_models` junction，`tasks` 表不再有 `model_id` 列。
const INSERT_TASK_SQL: &str = "INSERT INTO tasks \
    (id, user_id, name, task_type, input_types, source_type, status, \
     description, detection_config, created_at, updated_at) \
    VALUES (?, ?, ?, ?, 'rgb', 'upload', ?, '', '{}', ?, ?)";

const UPDATE_TASK_SQL: &str =
    "UPDATE tasks SET name = ?, status = ?, task_type = ?, updated_at = ? WHERE id = ?";

fn backend_error(err: sqlx::Error) -> RepositoryError {
    RepositoryError::Backend(err.to_string())
}

/// SQLite 任务仓储：实现端口 `Repository<TaskEntity>`。
#[derive(Clone)]
pub struct SqliteTaskRepository {
    pool: DbPool,
}

impl SqliteTaskRepository {
    pub fn new(pool: DbPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl Repository<TaskEntity> for SqliteTaskRepository {
    async fn get(&self, id: &str) -> Result<Option<TaskEntity>, RepositoryError> {
        let sql = format!("SELECT {TASK_COLUMNS} FROM tasks WHERE id = ?");
        let row = sqlx::query_as::<_, TaskEntityRow>(&sql)
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(backend_error)?;
        Ok(row.map(TaskEntity::from))
    }

    async fn insert(&self, entity: &TaskEntity) -> Result<(), RepositoryError> {
        let now = fmt_db(now_beijing());
        sqlx::query(INSERT_TASK_SQL)
            .bind(&entity.id)
            .bind(&entity.user_id)
            .bind(&entity.name)
            .bind(&entity.task_type)
            .bind(&entity.status)
            .bind(&now)
            .bind(&now)
            .execute(&self.pool)
            .await
            .map_err(backend_error)?;
        Ok(())
    }

    async fn update(&self, entity: &TaskEntity) -> Result<(), RepositoryError> {
        let affected = sqlx::query(UPDATE_TASK_SQL)
            .bind(&entity.name)
            .bind(&entity.status)
            .bind(&entity.task_type)
            .bind(fmt_db(now_beijing()))
            .bind(&entity.id)
            .execute(&self.pool)
            .await
            .map_err(backend_error)?
            .rows_affected();
        if affected == 0 {
            return Err(RepositoryError::NotFound(entity.id.clone()));
        }
        Ok(())
    }

    async fn delete(&self, id: &str) -> Result<bool, RepositoryError> {
        let affected = sqlx::query("DELETE FROM tasks WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(backend_error)?
            .rows_affected();
        Ok(affected > 0)
    }

    async fn list_visible(
        &self,
        viewer: &ViewerContext,
        filter: &ListFilter,
    ) -> Result<Vec<TaskEntity>, RepositoryError> {
        // `tasks` 没有组织列：显式按组织过滤时不可能有命中，直接返回空，
        // 避免把“无组织”错误地当成“匹配任意组织”。
        if filter.org_id.is_some() {
            return Ok(Vec::new());
        }

        let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new(format!(
            "SELECT {TASK_COLUMNS} FROM tasks WHERE 1 = 1"
        ));
        // 非管理员在 SQL 层就按属主收窄，避免把全库任务读进内存再过滤。
        if !viewer.is_admin {
            query
                .push(" AND user_id = ")
                .push_bind(viewer.user_id.clone());
        }
        if let Some(owner) = &filter.owner_user_id {
            query.push(" AND user_id = ").push_bind(owner.clone());
        }
        query.push(" ORDER BY created_at DESC");
        query.push(" LIMIT ").push_bind(limit_to_i64(filter.limit));
        query
            .push(" OFFSET ")
            .push_bind(i64::try_from(filter.offset).unwrap_or(i64::MAX));

        let rows = query
            .build_query_as::<TaskEntityRow>()
            .fetch_all(&self.pool)
            .await
            .map_err(backend_error)?;

        Ok(rows
            .into_iter()
            .map(TaskEntity::from)
            .filter(|entity| viewer.can_view(entity) && filter.matches(entity))
            .collect())
    }

    async fn begin(&self) -> Result<Box<dyn RepositoryTransaction<TaskEntity>>, RepositoryError> {
        Ok(Box::new(SqliteTaskTransaction {
            pool: self.pool.clone(),
            ops: Vec::new(),
            finished: false,
        }))
    }
}

fn limit_to_i64(limit: Option<usize>) -> i64 {
    match limit {
        // SQLite 约定 LIMIT -1 表示不限制。
        None => -1,
        Some(value) => i64::try_from(value).unwrap_or(i64::MAX),
    }
}

enum TxOp {
    Insert(TaskEntity),
    Delete(String),
}

/// 任务仓储事务：写入在 `commit` 前只缓冲，提交时在一个 SQLite 事务里落盘。
struct SqliteTaskTransaction {
    pool: DbPool,
    ops: Vec<TxOp>,
    finished: bool,
}

#[async_trait]
impl RepositoryTransaction<TaskEntity> for SqliteTaskTransaction {
    async fn insert(&mut self, entity: TaskEntity) -> Result<(), RepositoryError> {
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
        self.ops.push(TxOp::Delete(id.to_string()));
        Ok(true)
    }

    async fn commit(mut self: Box<Self>) -> Result<(), RepositoryError> {
        if self.finished {
            return Err(RepositoryError::Conflict("事务已结束".to_string()));
        }
        let ops = std::mem::take(&mut self.ops);
        let now = fmt_db(now_beijing());
        let mut tx = self.pool.begin().await.map_err(backend_error)?;
        for op in ops {
            match op {
                TxOp::Insert(entity) => {
                    sqlx::query(INSERT_TASK_SQL)
                        .bind(&entity.id)
                        .bind(&entity.user_id)
                        .bind(&entity.name)
                        .bind(&entity.task_type)
                        .bind(&entity.status)
                        .bind(&now)
                        .bind(&now)
                        .execute(&mut *tx)
                        .await
                        .map_err(backend_error)?;
                }
                TxOp::Delete(id) => {
                    sqlx::query("DELETE FROM tasks WHERE id = ?")
                        .bind(&id)
                        .execute(&mut *tx)
                        .await
                        .map_err(backend_error)?;
                }
            }
        }
        tx.commit().await.map_err(backend_error)?;
        self.finished = true;
        Ok(())
    }

    async fn rollback(mut self: Box<Self>) -> Result<(), RepositoryError> {
        self.ops.clear();
        self.finished = true;
        Ok(())
    }
}

// ---------------------------------------------------------------- BlobStore

/// 本地文件对象存储：键是相对路径，主根目录负责写入，其余根目录只参与读取。
///
/// 便携版的数据分两处：任务结果在 `results_dir`，录像在 `video_storage_dir`。
/// 写入统一落到主根目录，读取/列举遍历全部根目录，避免调用方关心物理布局。
#[derive(Clone)]
pub struct LocalBlobStore {
    roots: Vec<PathBuf>,
    temp_root: PathBuf,
}

impl LocalBlobStore {
    /// 以结果目录为主根、录像目录为附加根构造。
    ///
    /// 分片上传的临时文件放在主根的 `.multipart/` 下，与业务对象隔离且随数据目录一起清理。
    pub fn new(results_dir: PathBuf, video_storage_dir: PathBuf) -> Self {
        let temp_root = results_dir.join(".multipart");
        Self {
            roots: vec![results_dir, video_storage_dir],
            temp_root,
        }
    }

    fn primary(&self) -> &Path {
        // 构造时保证至少一个根目录。
        &self.roots[0]
    }
}

/// 校验业务键：只允许普通相对路径段，拒绝绝对路径、盘符与父目录跳转。
fn safe_relative(key: &str) -> Result<PathBuf, BlobStoreError> {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return Err(BlobStoreError::Backend("key 不能为空".to_string()));
    }
    let path = Path::new(trimmed);
    if path.is_absolute() {
        return Err(BlobStoreError::Backend(format!("拒绝绝对路径: {key}")));
    }
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(segment) => out.push(segment),
            Component::CurDir => {}
            _ => return Err(BlobStoreError::Backend(format!("拒绝越界路径: {key}"))),
        }
    }
    if out.as_os_str().is_empty() {
        return Err(BlobStoreError::Backend("key 不能为空".to_string()));
    }
    // 分片暂存区是内部实现细节，不允许业务键读写或预签名暴露。
    let normalized = normalize_key(&out);
    if normalized == ".multipart" || normalized.starts_with(".multipart/") {
        return Err(BlobStoreError::Backend(format!(
            "拒绝访问内部暂存路径: {key}"
        )));
    }
    Ok(out)
}

fn normalize_key(relative: &Path) -> String {
    relative.to_string_lossy().replace('\\', "/")
}

fn modified_ms(meta: &std::fs::Metadata) -> Option<i64> {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|elapsed| elapsed.as_millis() as i64)
}

fn meta_of(key: &str, meta: &std::fs::Metadata) -> BlobMeta {
    BlobMeta {
        key: key.to_string(),
        size_bytes: meta.len(),
        content_type: None,
        updated_at_ms: modified_ms(meta),
    }
}

/// 稳定的非加密分片标识：同一分片内容产生同一 etag，便于测试与断点续传比对。
fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn collect_files(dir: &Path, root: &Path, out: &mut Vec<BlobMeta>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_files(&path, root, out);
            continue;
        }
        if !path.is_file() {
            continue;
        }
        let Ok(relative) = path.strip_prefix(root) else {
            continue;
        };
        let key = normalize_key(relative);
        // 分片暂存目录不是业务对象，列举时必须跳过。
        if key == ".multipart" || key.starts_with(".multipart/") {
            continue;
        }
        if let Ok(meta) = entry.metadata() {
            out.push(meta_of(&key, &meta));
        }
    }
}

#[async_trait]
impl BlobStore for LocalBlobStore {
    async fn put(&self, key: &str, bytes: &[u8]) -> Result<BlobMeta, BlobStoreError> {
        let relative = safe_relative(key)?;
        let target = self.primary().join(&relative);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|err| BlobStoreError::Backend(err.to_string()))?;
        }
        std::fs::write(&target, bytes).map_err(|err| BlobStoreError::Backend(err.to_string()))?;
        let meta =
            std::fs::metadata(&target).map_err(|err| BlobStoreError::Backend(err.to_string()))?;
        Ok(meta_of(&normalize_key(&relative), &meta))
    }

    async fn get(&self, key: &str) -> Result<Vec<u8>, BlobStoreError> {
        let relative = safe_relative(key)?;
        for root in &self.roots {
            let path = root.join(&relative);
            if path.is_file() {
                return std::fs::read(&path)
                    .map_err(|err| BlobStoreError::Backend(err.to_string()));
            }
        }
        Err(BlobStoreError::NotFound(key.to_string()))
    }

    async fn delete(&self, key: &str) -> Result<(), BlobStoreError> {
        let relative = safe_relative(key)?;
        for root in &self.roots {
            let path = root.join(&relative);
            if path.is_file() {
                std::fs::remove_file(&path)
                    .map_err(|err| BlobStoreError::Backend(err.to_string()))?;
            }
        }
        // 与 S3 语义一致：对象不存在也视为删除成功。
        Ok(())
    }

    async fn list(&self, prefix: &str) -> Result<Vec<BlobMeta>, BlobStoreError> {
        let trimmed = prefix.trim();
        let normalized = if trimmed.is_empty() {
            String::new()
        } else {
            normalize_key(&safe_relative(trimmed)?)
        };
        let mut by_key: BTreeMap<String, BlobMeta> = BTreeMap::new();
        for root in &self.roots {
            let mut items = Vec::new();
            collect_files(root, root, &mut items);
            for item in items {
                if !item.key.starts_with(&normalized) {
                    continue;
                }
                // 同一键可能同时存在于多个根目录，以最后写入（updated_at 最大）为准。
                match by_key.get(&item.key) {
                    Some(existing)
                        if existing.updated_at_ms.unwrap_or_default()
                            >= item.updated_at_ms.unwrap_or_default() => {}
                    _ => {
                        by_key.insert(item.key.clone(), item);
                    }
                }
            }
        }
        Ok(by_key.into_values().collect())
    }

    async fn create_multipart(&self, key: &str) -> Result<MultipartUpload, BlobStoreError> {
        let relative = safe_relative(key)?;
        let normalized = normalize_key(&relative);
        let upload_id = uuid::Uuid::new_v4().to_string();
        let dir = self.temp_root.join(&upload_id);
        std::fs::create_dir_all(&dir).map_err(|err| BlobStoreError::Backend(err.to_string()))?;
        // 分片完成后要靠 key 才能拼出最终对象，随会话一起落盘比放在内存更可靠
        // （进程重启后仍可完成未结束的上传）。
        std::fs::write(dir.join("key"), normalized.as_bytes())
            .map_err(|err| BlobStoreError::Backend(err.to_string()))?;
        Ok(MultipartUpload {
            upload_id,
            key: normalized,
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
        let safe_id = safe_relative(upload_id)?;
        let dir = self.temp_root.join(safe_id);
        if !dir.is_dir() {
            return Err(BlobStoreError::NotFound(upload_id.to_string()));
        }
        let part_path = dir.join(format!("part-{part_number}"));
        std::fs::write(&part_path, bytes)
            .map_err(|err| BlobStoreError::Backend(err.to_string()))?;
        Ok(PartInfo {
            part_number,
            size_bytes: bytes.len() as u64,
            etag: format!("{:016x}", fnv1a(bytes)),
        })
    }

    async fn complete_multipart(&self, upload_id: &str) -> Result<BlobMeta, BlobStoreError> {
        let safe_id = safe_relative(upload_id)?;
        let dir = self.temp_root.join(safe_id);
        if !dir.is_dir() {
            return Err(BlobStoreError::NotFound(upload_id.to_string()));
        }
        let key = std::fs::read_to_string(dir.join("key"))
            .map_err(|err| BlobStoreError::Backend(err.to_string()))?;
        let relative = safe_relative(key.trim())?;

        let mut parts: Vec<(u32, PathBuf)> = Vec::new();
        let entries =
            std::fs::read_dir(&dir).map_err(|err| BlobStoreError::Backend(err.to_string()))?;
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if let Some(number) = name
                .strip_prefix("part-")
                .and_then(|value| value.parse::<u32>().ok())
            {
                parts.push((number, entry.path()));
            }
        }
        if parts.is_empty() {
            return Err(BlobStoreError::InvalidPart("没有已上传分片".to_string()));
        }
        parts.sort_by_key(|(number, _)| *number);
        for (index, (number, _)) in parts.iter().enumerate() {
            let expected = index as u32 + 1;
            if *number != expected {
                return Err(BlobStoreError::InvalidPart(format!(
                    "分片号不连续：期望 {expected}，实际 {number}"
                )));
            }
        }

        let target = self.primary().join(&relative);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|err| BlobStoreError::Backend(err.to_string()))?;
        }
        // 流式拼接，避免把大对象整体读进内存。
        let mut output = std::fs::File::create(&target)
            .map_err(|err| BlobStoreError::Backend(err.to_string()))?;
        for (_, part_path) in &parts {
            let mut input = std::fs::File::open(part_path)
                .map_err(|err| BlobStoreError::Backend(err.to_string()))?;
            std::io::copy(&mut input, &mut output)
                .map_err(|err| BlobStoreError::Backend(err.to_string()))?;
        }
        drop(output);

        let meta =
            std::fs::metadata(&target).map_err(|err| BlobStoreError::Backend(err.to_string()))?;
        std::fs::remove_dir_all(&dir).map_err(|err| BlobStoreError::Backend(err.to_string()))?;
        Ok(meta_of(&normalize_key(&relative), &meta))
    }

    async fn presign_get(
        &self,
        key: &str,
        ttl_seconds: u64,
    ) -> Result<PresignedUrl, BlobStoreError> {
        // 本地文件系统没有签名能力，返回受鉴权保护的相对访问路径；
        // 调用方仍需携带登录 Cookie/票据，不能据此绕过鉴权。
        let relative = safe_relative(key)?;
        let ttl_ms = ttl_seconds.min(i64::MAX as u64 / 1000).saturating_mul(1000) as i64;
        Ok(PresignedUrl {
            url: format!("/storage/{}", normalize_key(&relative)),
            expires_at_ms: now_epoch_ms().saturating_add(ttl_ms),
        })
    }
}

// -------------------------------------------------------------- ModelCatalog

/// SQLite 模型目录：完整契约元数据存在 `model_catalog_entries`。
///
/// `detection_models` 只保存任务侧需要的运行字段（文件路径、类别名、阈值），
/// 缺少许可证、输出 schema、灰度等契约字段；这里用一张独立表承载完整元数据，
/// 注册校验规则与端口契约一致，避免把两套语义混在一行里。
#[derive(Clone)]
pub struct SqliteModelCatalog {
    pool: DbPool,
}

const CREATE_CATALOG_SQL: &str = "CREATE TABLE IF NOT EXISTS model_catalog_entries (\
    model_id TEXT NOT NULL, \
    version TEXT NOT NULL, \
    metadata TEXT NOT NULL, \
    registered_at_ms INTEGER NOT NULL, \
    canary INTEGER NOT NULL DEFAULT 0, \
    PRIMARY KEY (model_id, version))";

impl SqliteModelCatalog {
    pub fn new(pool: DbPool) -> Self {
        Self { pool }
    }

    async fn ensure_table(&self) -> Result<(), CatalogError> {
        sqlx::query(CREATE_CATALOG_SQL)
            .execute(&self.pool)
            .await
            .map_err(|err| CatalogError::Unavailable(err.to_string()))?;
        Ok(())
    }

    async fn load_metadata(
        &self,
        model_id: &str,
        version: &str,
    ) -> Result<ModelMetadata, CatalogError> {
        self.ensure_table().await?;
        let raw: Option<(String,)> = sqlx::query_as(
            "SELECT metadata FROM model_catalog_entries WHERE model_id = ? AND version = ?",
        )
        .bind(model_id)
        .bind(version)
        .fetch_optional(&self.pool)
        .await
        .map_err(|err| CatalogError::Unavailable(err.to_string()))?;
        let (raw,) = raw.ok_or_else(|| CatalogError::NotFound(format!("{model_id}@{version}")))?;
        serde_json::from_str(&raw).map_err(|err| CatalogError::Unavailable(err.to_string()))
    }
}

#[async_trait]
impl ModelCatalog for SqliteModelCatalog {
    async fn register(&self, metadata: ModelMetadata) -> Result<ModelRegistration, CatalogError> {
        let issues = metadata.validate();
        if !issues.is_empty() {
            return Err(CatalogError::InvalidMetadata(issues));
        }
        self.ensure_table().await?;
        let exists: Option<(i64,)> = sqlx::query_as(
            "SELECT 1 FROM model_catalog_entries WHERE model_id = ? AND version = ?",
        )
        .bind(&metadata.model_id)
        .bind(&metadata.version)
        .fetch_optional(&self.pool)
        .await
        .map_err(|err| CatalogError::Unavailable(err.to_string()))?;
        if exists.is_some() {
            return Err(CatalogError::AlreadyExists(format!(
                "{}@{}",
                metadata.model_id, metadata.version
            )));
        }
        let serialized = serde_json::to_string(&metadata)
            .map_err(|err| CatalogError::Unavailable(err.to_string()))?;
        let registered_at_ms = now_epoch_ms();
        sqlx::query(
            "INSERT INTO model_catalog_entries \
             (model_id, version, metadata, registered_at_ms, canary) VALUES (?, ?, ?, ?, 0)",
        )
        .bind(&metadata.model_id)
        .bind(&metadata.version)
        .bind(serialized)
        .bind(registered_at_ms)
        .execute(&self.pool)
        .await
        .map_err(|err| CatalogError::Unavailable(err.to_string()))?;
        Ok(ModelRegistration {
            model_id: metadata.model_id,
            version: metadata.version,
            registered_at_ms,
        })
    }

    async fn validate(
        &self,
        model_id: &str,
        version: &str,
    ) -> Result<ValidationReport, CatalogError> {
        let metadata = self.load_metadata(model_id, version).await?;
        let issues = metadata.validate();
        Ok(ValidationReport {
            model_id: model_id.to_string(),
            version: version.to_string(),
            ok: issues.is_empty(),
            issues,
        })
    }

    async fn list_versions(&self, model_id: &str) -> Result<Vec<String>, CatalogError> {
        self.ensure_table().await?;
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT version FROM model_catalog_entries WHERE model_id = ? ORDER BY version",
        )
        .bind(model_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|err| CatalogError::Unavailable(err.to_string()))?;
        Ok(rows.into_iter().map(|(version,)| version).collect())
    }

    async fn license(&self, model_id: &str, version: &str) -> Result<LicenseInfo, CatalogError> {
        Ok(self.load_metadata(model_id, version).await?.license)
    }

    async fn health(&self, model_id: &str, version: &str) -> Result<HealthStatus, CatalogError> {
        // 本地目录没有独立健康探测端点；能读到注册信息即视为健康。
        self.load_metadata(model_id, version).await?;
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
        self.load_metadata(model_id, version).await?;
        sqlx::query(
            "UPDATE model_catalog_entries SET canary = ? WHERE model_id = ? AND version = ?",
        )
        .bind(i64::from(percent))
        .bind(model_id)
        .bind(version)
        .execute(&self.pool)
        .await
        .map_err(|err| CatalogError::Unavailable(err.to_string()))?;
        Ok(CanaryState {
            model_id: model_id.to_string(),
            version: version.to_string(),
            percent,
        })
    }
}
