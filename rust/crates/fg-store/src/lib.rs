//! 存储层：SQLite / PostgreSQL 连接、数据行模型与保留清理。
//!
//! 依赖规则：不启动 FFmpeg/MediaMTX，不持有任务状态机，不依赖 HTTP 框架。
//!
//! 双后端：默认（便携版）使用 SQLite；打开 `postgres` feature 后，通过
//! [`Database`] 传入 `postgres://` 连接串即可切到中心版 PostgreSQL。
//! 业务层用 [`Database`] 装配仓储，SQL 全部收敛在本 crate。

#[cfg(feature = "postgres")]
use anyhow::Context;
use anyhow::Result;
use sqlx::SqlitePool;
use std::path::Path;

pub mod audit;
pub mod backend;
pub mod db;
pub mod migrate;
pub mod models;
pub mod ports;
pub mod repo;

/// 业务层唯一可见的 SQLite 连接池类型（便携版）。
///
/// `fg-app` / `fg-server` 不再直接引用 `sqlx::SqlitePool`：连接池的构造、
/// 迁移与 SQL 都收敛在本 crate，端口实现（`ports`）也以该别名声明依赖。
pub type DbPool = SqlitePool;

/// 业务层唯一可见的数据库错误类型。
///
/// `fg-server` 用它实现 `ApiError` 映射，避免在接口层出现 `sqlx::` 路径；
/// 仓储方法仍返回 `sqlx::Result`，两者是同一底层类型，`?` 可直接转换。
pub use sqlx::Error as DbError;

/// 数据库后端句柄：仓储的统一装配入口。
///
/// `TaskRepository::new(SqlitePool)` 等旧调用保持不变；中心版改用
/// `TaskRepository::from_database(Database::Postgres(pool))`（或直接
/// `Database::connect("postgres://...")`）即可让同一套业务代码跑在 PG 上。
#[derive(Clone)]
pub enum Database {
    Sqlite(SqlitePool),
    #[cfg(feature = "postgres")]
    Postgres(sqlx::PgPool),
}

impl Database {
    /// 按 URL 前缀选择后端：`postgres://` / `postgresql://` 走 PostgreSQL，
    /// 其余按 SQLite 文件路径处理（兼容 `sqlite:` / `sqlite://` 前缀）。
    ///
    /// 只建立连接，不执行迁移；需要建表时用 [`init_database`]。
    pub async fn connect(path_or_url: &str) -> Result<Self> {
        if is_postgres_url(path_or_url) {
            #[cfg(feature = "postgres")]
            {
                let pool = db::open_postgres(path_or_url).await?;
                return Ok(Self::Postgres(pool));
            }
            #[cfg(not(feature = "postgres"))]
            {
                anyhow::bail!(
                    "检测到 PostgreSQL 连接串，但 fg-store 未启用 postgres feature；\
                     请以 --features postgres 构建中心版"
                );
            }
        }
        let path = sqlite_path(path_or_url);
        let pool = db::open_pool(Path::new(path)).await?;
        Ok(Self::Sqlite(pool))
    }

    /// 是否为 PostgreSQL 后端。
    pub fn is_postgres(&self) -> bool {
        #[cfg(feature = "postgres")]
        {
            matches!(self, Self::Postgres(_))
        }
        #[cfg(not(feature = "postgres"))]
        {
            false
        }
    }

    /// 转为仓储内部使用的连接池枚举。
    pub(crate) fn into_repo_pool(self) -> backend::RepoPool {
        match self {
            Self::Sqlite(pool) => backend::RepoPool::Sqlite(pool),
            #[cfg(feature = "postgres")]
            Self::Postgres(pool) => backend::RepoPool::Postgres(pool),
        }
    }

    /// 连通性探测：供 readiness 探针使用，两种后端都执行 `SELECT 1`。
    pub async fn ping(&self) -> bool {
        match self {
            Self::Sqlite(pool) => sqlx::query("SELECT 1").fetch_one(pool).await.is_ok(),
            #[cfg(feature = "postgres")]
            Self::Postgres(pool) => sqlx::query("SELECT 1").fetch_one(pool).await.is_ok(),
        }
    }

    /// 仅 SQLite 后端可用的连接池；PRAGMA / VACUUM 等专属操作通过它执行。
    ///
    /// 中心版 PostgreSQL 没有等价语义（由数据库自身维护），调用方应跳过。
    pub fn as_sqlite(&self) -> Option<&SqlitePool> {
        match self {
            Self::Sqlite(pool) => Some(pool),
            #[cfg(feature = "postgres")]
            Self::Postgres(_) => None,
        }
    }

    /// 关闭底层连接池（测试收尾用）。
    pub async fn close(&self) {
        match self {
            Self::Sqlite(pool) => pool.close().await,
            #[cfg(feature = "postgres")]
            Self::Postgres(pool) => pool.close().await,
        }
    }
}

/// 连接并迁移到最新结构；中心版 / 便携版统一的启动入口。
///
/// SQLite 分支与 [`db::init_pool`] 等价（WAL + 版本化迁移）；PostgreSQL
/// 分支执行 [`migrate::run_migrations_pg`]。
pub async fn init_database(path_or_url: &str) -> Result<Database> {
    let database = Database::connect(path_or_url).await?;
    match &database {
        Database::Sqlite(pool) => {
            let status = migrate::run_migrations(pool).await?;
            tracing::info!(
                "[DB] SQLite schema 当前版本 {}（最新 {}）",
                status.current_version,
                status.latest_version
            );
        }
        #[cfg(feature = "postgres")]
        Database::Postgres(pool) => {
            let status = migrate::run_migrations_pg(pool)
                .await
                .context("PostgreSQL 迁移失败")?;
            tracing::info!(
                "[DB] PostgreSQL schema 当前版本 {}（最新 {}）",
                status.current_version,
                status.latest_version
            );
        }
    }
    Ok(database)
}

fn is_postgres_url(value: &str) -> bool {
    let trimmed = value.trim_start();
    trimmed.starts_with("postgres://") || trimmed.starts_with("postgresql://")
}

/// 去掉 SQLite URL 前缀，得到文件路径。
fn sqlite_path(value: &str) -> &str {
    let trimmed = value.trim();
    if let Some(rest) = trimmed.strip_prefix("sqlite:") {
        rest.trim_start_matches("//")
    } else {
        trimmed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlite_path_strips_url_prefix() {
        assert_eq!(sqlite_path("data/store.db"), "data/store.db");
        assert_eq!(sqlite_path("sqlite://data/store.db"), "data/store.db");
        assert_eq!(sqlite_path("sqlite:data/store.db"), "data/store.db");
    }

    #[test]
    fn postgres_urls_are_recognized() {
        assert!(is_postgres_url("postgres://u:p@localhost/fg"));
        assert!(is_postgres_url("postgresql://u:p@localhost/fg"));
        assert!(!is_postgres_url("data/store.db"));
    }

    #[tokio::test]
    async fn connect_routes_sqlite_path() {
        let dir = tempfile::tempdir().expect("创建临时目录");
        let path = dir.path().join("store.db");
        let database = Database::connect(&path.to_string_lossy())
            .await
            .expect("SQLite 连接");
        assert!(!database.is_postgres());
        assert!(matches!(database, Database::Sqlite(_)));
    }

    #[cfg(not(feature = "postgres"))]
    #[tokio::test]
    async fn postgres_url_without_feature_reports_clear_error() {
        let err = Database::connect("postgres://u:p@localhost/fg")
            .await
            .err()
            .expect("未启用 feature 时必须报错");
        let message = err.to_string();
        assert!(
            message.contains("postgres feature"),
            "错误必须指明缺少 feature，实际: {message}"
        );
    }

    #[cfg(feature = "postgres")]
    #[tokio::test]
    async fn postgres_url_with_feature_reports_connect_error() {
        // 不依赖真实数据库：连接一个不可达地址，验证路由进入 PG 分支并返回连接错误。
        // Windows 上拒绝连接可能等待较久，这里限制等待时间，超时同样说明已尝试 PG。
        let attempt = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            Database::connect("postgres://invalid:invalid@127.0.0.1:1/none"),
        )
        .await;
        match attempt {
            Ok(Ok(_)) => panic!("不可达地址不应连接成功"),
            Ok(Err(err)) => assert!(err.to_string().contains("PostgreSQL")),
            Err(_) => { /* 超时：连接已进入 PG 分支，符合预期 */ }
        }
    }
}
