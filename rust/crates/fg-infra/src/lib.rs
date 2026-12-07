//! 中心版基础设施适配器（M1-05）。
//!
//! 三个后端分别由 feature 开关控制，默认构建不引入任何外部客户端：
//! - `postgres`：`Repository` 的 PostgreSQL 实现（中心版持久化）；
//! - `redis-streams`：`EventBus` 的 Redis Streams 实现（消费者组/重放/DLQ）；
//! - `object-store`：`BlobStore` 的 S3/MinIO 实现（分片上传/预签名/生命周期记录）。
//!
//! 业务层只能通过 `fg_contracts::ports` 的 trait 使用这些实现，
//! 不得直接依赖本 crate 的具体类型；装配根负责按 profile 选择实现。

pub mod common;

#[cfg(feature = "object-store")]
pub mod object_store;
#[cfg(feature = "postgres")]
pub mod postgres;
#[cfg(feature = "redis-streams")]
pub mod redis_bus;

#[cfg(feature = "postgres")]
pub use postgres::{connect, ensure_schema, PgConfig, PgTaskRepository, TaskEntity};

#[cfg(feature = "redis-streams")]
pub use redis_bus::{RedisBusConfig, RedisEventBus};

#[cfg(feature = "object-store")]
pub use object_store::{S3BlobStore, S3Config};
