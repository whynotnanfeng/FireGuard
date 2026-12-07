//! 存储层：SQLite 连接/事务、数据行模型与保留清理。
//!
//! 依赖规则：不启动 FFmpeg/MediaMTX，不持有任务状态机，不依赖 HTTP 框架。

pub mod audit;
pub mod db;
pub mod migrate;
pub mod models;
pub mod ports;
pub mod repo;

/// 业务层唯一可见的连接池类型。
///
/// `fg-app` / `fg-server` 不再直接引用 `sqlx::SqlitePool`：连接池的构造、
/// 迁移与 SQL 都收敛在本 crate，端口实现（`ports`）也以该别名声明依赖。
pub type DbPool = sqlx::SqlitePool;

/// 业务层唯一可见的数据库错误类型。
///
/// `fg-server` 用它实现 `ApiError` 映射，避免在接口层出现 `sqlx::` 路径；
/// 仓储方法仍返回 `sqlx::Result`，两者是同一底层类型，`?` 可直接转换。
pub use sqlx::Error as DbError;
