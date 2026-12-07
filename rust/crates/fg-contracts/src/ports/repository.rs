//! 仓储端口：实体 CRUD、事务边界与可见性过滤入口。
//!
//! 取舍说明：这里采用“每实体一个泛型 trait 实例”（`Repository<T>`）而不是
//! 单个对象安全的非泛型 trait。原因：
//! 1. 领域实体字段差异大，塞进统一的 `EntityRecord` 信封会退化成弱类型字典；
//! 2. `dyn Repository<Task>` 仍是对象安全的，装配根可以持有 `Arc<dyn Repository<Task>>`；
//! 3. 新增实体只需实现 `Entity`，不会改动既有实现。
//!
//! 可见性规则（`list_visible`）由实现统一执行：
//! 1. `viewer.is_admin` 可见全部；
//! 2. 实体属主等于 viewer 用户可见；
//! 3. 实体组织与 viewer 组织相同可见；
//! 4. 既无组织也无属主的实体视为全局资源，所有登录用户可见。
//!
//! 其余一律不可见。

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// 实体类型标签，用于跨实体的审计与批量操作。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntityKind {
    Task,
    Model,
    User,
    DetectionRecord,
    DetectionEvent,
    Audit,
    /// 新增实体必须同时补 `Entity` 实现与对应仓储，避免静默落进未知类别。
    Other(String),
}

/// 仓储实体必须提供的身份与归属信息。
pub trait Entity: Send + Sync + Clone + 'static {
    fn entity_id(&self) -> &str;
    fn kind(&self) -> EntityKind;
    /// 所属组织；`None` 表示全局资源。
    fn org_id(&self) -> Option<&str> {
        None
    }
    /// 属主用户；`None` 表示无单独属主。
    fn owner_user_id(&self) -> Option<&str> {
        None
    }
}

/// 发起查询的调用者身份。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewerContext {
    pub user_id: String,
    #[serde(default)]
    pub org_id: Option<String>,
    #[serde(default)]
    pub is_admin: bool,
}

/// 列表过滤条件（在可见性规则之上再收窄）。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ListFilter {
    #[serde(default)]
    pub org_id: Option<String>,
    #[serde(default)]
    pub owner_user_id: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub offset: usize,
}

impl ListFilter {
    /// 判断实体是否满足显式过滤条件；可见性由 `list_visible` 单独处理。
    pub fn matches<T: Entity>(&self, entity: &T) -> bool {
        let org_ok = match self.org_id.as_deref() {
            Some(org) => entity.org_id() == Some(org),
            None => true,
        };
        let owner_ok = match self.owner_user_id.as_deref() {
            Some(owner) => entity.owner_user_id() == Some(owner),
            None => true,
        };
        org_ok && owner_ok
    }
}

impl ViewerContext {
    /// 该 viewer 能否看到实体。
    pub fn can_view<T: Entity>(&self, entity: &T) -> bool {
        if self.is_admin {
            return true;
        }
        if entity.owner_user_id() == Some(self.user_id.as_str()) {
            return true;
        }
        if let (Some(entity_org), Some(viewer_org)) = (entity.org_id(), self.org_id.as_deref()) {
            if entity_org == viewer_org {
                return true;
            }
        }
        entity.org_id().is_none() && entity.owner_user_id().is_none()
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum RepositoryError {
    #[error("实体不存在：{0}")]
    NotFound(String),
    #[error("实体冲突：{0}")]
    Conflict(String),
    #[error("过滤条件非法：{0}")]
    InvalidFilter(String),
    #[error("存储后端错误：{0}")]
    Backend(String),
}

/// 事务边界内可执行的操作；`commit` 成功后不可再用。
#[async_trait]
pub trait RepositoryTransaction<T: Entity>: Send + Sync {
    async fn insert(&mut self, entity: T) -> Result<(), RepositoryError>;
    async fn delete(&mut self, id: &str) -> Result<bool, RepositoryError>;
    async fn commit(self: Box<Self>) -> Result<(), RepositoryError>;
    async fn rollback(self: Box<Self>) -> Result<(), RepositoryError>;
}

#[async_trait]
pub trait Repository<T: Entity>: Send + Sync {
    async fn get(&self, id: &str) -> Result<Option<T>, RepositoryError>;
    async fn insert(&self, entity: &T) -> Result<(), RepositoryError>;
    async fn update(&self, entity: &T) -> Result<(), RepositoryError>;
    async fn delete(&self, id: &str) -> Result<bool, RepositoryError>;

    /// 唯一允许业务层读取集合的入口：先按 viewer 过滤，再应用显式条件。
    async fn list_visible(
        &self,
        viewer: &ViewerContext,
        filter: &ListFilter,
    ) -> Result<Vec<T>, RepositoryError>;

    /// 开启事务；事务内的写入在 `commit` 前不可见。
    async fn begin(&self) -> Result<Box<dyn RepositoryTransaction<T>>, RepositoryError>;
}
