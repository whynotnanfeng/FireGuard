//! PostgreSQL 任务仓储（中心版）。
//!
//! `tasks` 表当前没有组织列，因此 `list_visible` 的可见性退化为
//! “管理员全可见 / 属主可见”；显式按组织过滤时直接返回空集，
//! 避免把“无组织”误当成“匹配任意组织”。

use async_trait::async_trait;
use fg_contracts::ports::repository::{
    Entity, EntityKind, ListFilter, Repository, RepositoryError, RepositoryTransaction,
    ViewerContext,
};
use sqlx::postgres::PgPoolOptions;
use sqlx::{PgPool, Postgres, QueryBuilder};

/// PostgreSQL 连接配置。
///
/// 刻意手写 `Debug`：连接串里可能带密码，日志与错误信息不得原样输出。
#[derive(Clone)]
pub struct PgConfig {
    pub url: String,
    pub max_connections: u32,
}

impl std::fmt::Debug for PgConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PgConfig")
            .field("url", &"<redacted>")
            .field("max_connections", &self.max_connections)
            .finish()
    }
}

impl PgConfig {
    /// 从 `FIREGUARD_PG_URL` 读取连接串，连接池大小由 `FIREGUARD_PG_MAX_CONNECTIONS` 控制。
    pub fn from_env() -> Result<Self, RepositoryError> {
        let url = std::env::var("FIREGUARD_PG_URL")
            .map_err(|_| RepositoryError::Backend("未设置 FIREGUARD_PG_URL".to_string()))?;
        let max_connections = std::env::var("FIREGUARD_PG_MAX_CONNECTIONS")
            .ok()
            .and_then(|value| value.parse::<u32>().ok())
            .unwrap_or(8);
        Ok(Self {
            url,
            max_connections,
        })
    }
}

/// 建立连接池；结构演进请随后调用 [`ensure_schema`]。
pub async fn connect(config: &PgConfig) -> Result<PgPool, RepositoryError> {
    PgPoolOptions::new()
        .max_connections(config.max_connections.max(1))
        .connect(&config.url)
        .await
        .map_err(backend_error)
}

/// 任务实体的端口视图。
///
/// 与 `fg-store` 的 SQLite 实现保持等价字段：`tasks` 无组织列，
/// `org_id` 在映射时恒为 `None`。
#[derive(Debug, Clone, PartialEq, Eq)]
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
struct TaskRow {
    id: String,
    user_id: String,
    name: String,
    status: String,
    task_type: String,
}

impl From<TaskRow> for TaskEntity {
    fn from(row: TaskRow) -> Self {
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

const GET_TASK_SQL: &str = "SELECT id, user_id, name, status, task_type FROM tasks WHERE id = $1";

const INSERT_TASK_SQL: &str = "INSERT INTO tasks \
    (id, user_id, name, task_type, status, input_types, source_type) \
    VALUES ($1, $2, $3, $4, $5, 'rgb', 'upload')";

const UPDATE_TASK_SQL: &str = "UPDATE tasks \
    SET name = $1, status = $2, task_type = $3, updated_at = now() WHERE id = $4";

const DELETE_TASK_SQL: &str = "DELETE FROM tasks WHERE id = $1";

fn backend_error(err: sqlx::Error) -> RepositoryError {
    RepositoryError::Backend(err.to_string())
}

fn limit_to_i64(limit: Option<usize>) -> i64 {
    match limit {
        // PostgreSQL 没有 SQLite 的 `LIMIT -1` 约定，用 i64::MAX 表示不限制。
        None => i64::MAX,
        Some(value) => i64::try_from(value).unwrap_or(i64::MAX),
    }
}

/// 生成表结构与索引（幂等）。
///
/// 字段与 SQLite 的 `tasks` 对齐，额外保留 `config_version` 作为配置变更版本号；
/// 旧库缺少该列时用 `ADD COLUMN IF NOT EXISTS` 补齐。
pub async fn ensure_schema(pool: &PgPool) -> Result<(), RepositoryError> {
    let statements = [
        r#"CREATE TABLE IF NOT EXISTS tasks (
            id TEXT PRIMARY KEY,
            user_id TEXT NOT NULL,
            name TEXT NOT NULL,
            task_type TEXT NOT NULL,
            input_types TEXT NOT NULL DEFAULT 'rgb',
            source_path TEXT NOT NULL DEFAULT '',
            source_type TEXT NOT NULL DEFAULT 'upload',
            status TEXT NOT NULL DEFAULT 'pending',
            progress INTEGER NOT NULL DEFAULT 0,
            error_msg TEXT NOT NULL DEFAULT '',
            detection_config TEXT NOT NULL DEFAULT '{}',
            use_gpu BOOLEAN NOT NULL DEFAULT FALSE,
            has_history BOOLEAN NOT NULL DEFAULT FALSE,
            cumulative_running_seconds DOUBLE PRECISION NOT NULL DEFAULT 0.0,
            session_start_time TIMESTAMPTZ,
            session_count INTEGER NOT NULL DEFAULT 0,
            first_session_start_time TIMESTAMPTZ,
            config_version INTEGER NOT NULL DEFAULT 0,
            created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
            updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
        )"#,
        r#"CREATE TABLE IF NOT EXISTS detection_models (
            id TEXT PRIMARY KEY,
            user_id TEXT NOT NULL,
            name TEXT NOT NULL,
            format TEXT NOT NULL,
            input_types TEXT NOT NULL,
            file_path TEXT NOT NULL,
            description TEXT NOT NULL DEFAULT '',
            status TEXT NOT NULL,
            label_config TEXT,
            default_threshold DOUBLE PRECISION NOT NULL DEFAULT 0.25,
            class_names TEXT NOT NULL DEFAULT '[]',
            created_at TIMESTAMPTZ NOT NULL DEFAULT now()
        )"#,
        r#"CREATE TABLE IF NOT EXISTS task_models (
            id TEXT PRIMARY KEY,
            task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
            model_id TEXT NOT NULL REFERENCES detection_models(id),
            weight DOUBLE PRECISION NOT NULL DEFAULT 1.0,
            per_class_thresholds TEXT NOT NULL DEFAULT '{}',
            enabled_classes TEXT NOT NULL DEFAULT '[]',
            order_index INTEGER NOT NULL DEFAULT 0,
            created_at TIMESTAMPTZ NOT NULL DEFAULT now()
        )"#,
        "CREATE INDEX IF NOT EXISTS ix_tasks_user_id ON tasks(user_id)",
        "CREATE INDEX IF NOT EXISTS ix_tasks_created_at ON tasks(created_at DESC)",
        "CREATE INDEX IF NOT EXISTS ix_detection_models_user_id ON detection_models(user_id)",
        "CREATE INDEX IF NOT EXISTS ix_task_models_task_id ON task_models(task_id)",
        "CREATE INDEX IF NOT EXISTS ix_task_models_model_id ON task_models(model_id)",
    ];
    for statement in statements {
        sqlx::query(statement)
            .execute(pool)
            .await
            .map_err(backend_error)?;
    }
    // 旧库可能没有配置版本列；CREATE TABLE IF NOT EXISTS 不会补列，这里显式补齐。
    sqlx::query(
        "ALTER TABLE tasks ADD COLUMN IF NOT EXISTS config_version INTEGER NOT NULL DEFAULT 0",
    )
    .execute(pool)
    .await
    .map_err(backend_error)?;
    Ok(())
}

/// 构造列表查询（可见性谓词在 SQL 层收窄，避免把全库任务读进内存）。
///
/// 单独抽出来便于单元测试 SQL 生成，不需要真实数据库。
fn build_list_query<'a>(
    viewer: &'a ViewerContext,
    filter: &'a ListFilter,
) -> QueryBuilder<'a, Postgres> {
    let mut query =
        QueryBuilder::<Postgres>::new(format!("SELECT {TASK_COLUMNS} FROM tasks WHERE 1 = 1"));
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
    query
}

/// PostgreSQL 任务仓储：实现端口 `Repository<TaskEntity>`。
#[derive(Clone)]
pub struct PgTaskRepository {
    pool: PgPool,
}

impl PgTaskRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl Repository<TaskEntity> for PgTaskRepository {
    async fn get(&self, id: &str) -> Result<Option<TaskEntity>, RepositoryError> {
        let row = sqlx::query_as::<_, TaskRow>(GET_TASK_SQL)
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(backend_error)?;
        Ok(row.map(TaskEntity::from))
    }

    async fn insert(&self, entity: &TaskEntity) -> Result<(), RepositoryError> {
        if entity.id.trim().is_empty() || entity.id.chars().any(char::is_whitespace) {
            return Err(RepositoryError::InvalidFilter(format!(
                "任务 id 非法: {}",
                entity.id
            )));
        }
        sqlx::query(INSERT_TASK_SQL)
            .bind(&entity.id)
            .bind(&entity.user_id)
            .bind(&entity.name)
            .bind(&entity.task_type)
            .bind(&entity.status)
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
        let affected = sqlx::query(DELETE_TASK_SQL)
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
        // `tasks` 没有组织列：显式按组织过滤时不可能命中。
        if filter.org_id.is_some() {
            return Ok(Vec::new());
        }
        let rows = build_list_query(viewer, filter)
            .build_query_as::<TaskRow>()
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
        Ok(Box::new(PgTaskTransaction {
            pool: self.pool.clone(),
            ops: Vec::new(),
            finished: false,
        }))
    }
}

enum TxOp {
    Insert(TaskEntity),
    Delete(String),
}

/// 任务仓储事务：写入先缓冲，`commit` 时在一个 PostgreSQL 事务里落盘。
struct PgTaskTransaction {
    pool: PgPool,
    ops: Vec<TxOp>,
    finished: bool,
}

#[async_trait]
impl RepositoryTransaction<TaskEntity> for PgTaskTransaction {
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
                        .execute(&mut *tx)
                        .await
                        .map_err(backend_error)?;
                }
                TxOp::Delete(id) => {
                    sqlx::query(DELETE_TASK_SQL)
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

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::Execute;

    fn viewer(user_id: &str, is_admin: bool) -> ViewerContext {
        ViewerContext {
            user_id: user_id.to_string(),
            org_id: None,
            is_admin,
        }
    }

    #[test]
    fn task_row_maps_without_org() {
        let entity = TaskEntity::from(TaskRow {
            id: "t1".to_string(),
            user_id: "u1".to_string(),
            name: "任务".to_string(),
            status: "pending".to_string(),
            task_type: "stream".to_string(),
        });
        assert_eq!(entity.org_id, None);
        assert_eq!(entity.owner_user_id(), Some("u1"));
        assert_eq!(entity.kind(), EntityKind::Task);
    }

    #[test]
    fn admin_query_has_no_owner_predicate() {
        let viewer = viewer("u1", true);
        let filter = ListFilter::default();
        let mut builder = build_list_query(&viewer, &filter);
        let query = builder.build();
        assert!(!query.sql().contains("user_id ="));
        assert!(query.sql().contains("ORDER BY created_at DESC"));
    }

    #[test]
    fn non_admin_query_narrows_by_owner() {
        let viewer = viewer("u1", false);
        let filter = ListFilter {
            owner_user_id: None,
            ..ListFilter::default()
        };
        let mut builder = build_list_query(&viewer, &filter);
        let query = builder.build();
        assert!(query.sql().contains("user_id ="));
    }

    #[test]
    fn limit_and_offset_map() {
        assert_eq!(limit_to_i64(None), i64::MAX);
        assert_eq!(limit_to_i64(Some(10)), 10);
    }

    #[test]
    fn invalid_task_id_rejected_without_db() {
        // 只验证前置校验分支不会触碰连接池：空 id 在进入 SQL 前就被拒绝。
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("创建测试运行时");
        runtime.block_on(async {
            let repo = PgTaskRepository::new(
                PgPoolOptions::new()
                    .max_connections(1)
                    .connect_lazy("postgres://invalid:invalid@127.0.0.1:1/none")
                    .expect("lazy pool 不应建立真实连接"),
            );
            let entity = TaskEntity {
                id: "bad id".to_string(),
                user_id: "u1".to_string(),
                org_id: None,
                name: "任务".to_string(),
                status: "pending".to_string(),
                task_type: "stream".to_string(),
            };
            let result = repo.insert(&entity).await;
            assert!(matches!(result, Err(RepositoryError::InvalidFilter(_))));
        });
    }

    #[tokio::test]
    #[ignore = "需要设置 FIREGUARD_TEST_PG_URL 指向可用 PostgreSQL"]
    async fn pg_task_repository_roundtrip() {
        let Ok(url) = std::env::var("FIREGUARD_TEST_PG_URL") else {
            eprintln!("未设置 FIREGUARD_TEST_PG_URL，跳过集成测试");
            return;
        };
        let pool = PgPoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await
            .expect("连接 PostgreSQL 失败");
        ensure_schema(&pool).await.expect("建表失败");

        let repo = PgTaskRepository::new(pool);
        let id = format!("test-{}", uuid::Uuid::new_v4());
        let entity = TaskEntity {
            id: id.clone(),
            user_id: "user-it".to_string(),
            org_id: None,
            name: "集成测试任务".to_string(),
            status: "pending".to_string(),
            task_type: "stream".to_string(),
        };
        repo.insert(&entity).await.expect("插入失败");
        assert_eq!(repo.get(&id).await.unwrap(), Some(entity.clone()));

        let visible = repo
            .list_visible(
                &viewer("user-it", false),
                &ListFilter {
                    owner_user_id: Some("user-it".to_string()),
                    ..ListFilter::default()
                },
            )
            .await
            .expect("列表查询失败");
        assert!(visible.iter().any(|task| task.id == id));

        assert!(repo.delete(&id).await.expect("删除失败"));
        assert_eq!(repo.get(&id).await.unwrap(), None);
    }
}
