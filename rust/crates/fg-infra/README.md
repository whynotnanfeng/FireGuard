# fg-infra：中心版基础设施适配器

本 crate 只提供 **中心/平台版** 的三个基础设施实现，全部通过 `fg-contracts::ports` 的 trait
暴露：

| 端口 | 实现 | feature |
|---|---|---|
| `Repository<TaskEntity>` | `PgTaskRepository`（PostgreSQL） | `postgres` |
| `EventBus` | `RedisEventBus`（Redis Streams 消费者组） | `redis-streams` |
| `BlobStore` | `S3BlobStore`（S3 / MinIO） | `object-store` |

业务层（`fg-app` / `fg-server`）**只能依赖 `fg-contracts::ports` 的 trait**，不得直接引用
本 crate 的具体类型、`sqlx`、`redis` 或 `aws-sdk-s3`。装配根按 profile 决定注入便携版
（`fg-store` 的 SQLite / 本地文件）还是本 crate 的中心版实现。

默认构建不编译任何后端客户端：

```powershell
cargo check -p fg-infra
cargo check -p fg-infra --features postgres,redis-streams,object-store
```

## 1. PostgreSQL 仓储（`postgres`）

### 启动数据库

```powershell
docker run --rm -p 5432:5432 `
  -e POSTGRES_PASSWORD=fireguard `
  -e POSTGRES_DB=fireguard `
  --name fg-pg postgres:16
```

### 环境变量

| 变量 | 说明 |
|---|---|
| `FIREGUARD_PG_URL` | 连接串，例如 `postgres://postgres:fireguard@127.0.0.1:5432/fireguard` |
| `FIREGUARD_PG_MAX_CONNECTIONS` | 连接池上限，默认 `8` |

### 使用方式

```rust
use fg_infra::{connect, ensure_schema, PgConfig, PgTaskRepository};

let config = PgConfig::from_env()?;
let pool = connect(&config).await?;
ensure_schema(&pool).await?;
let repo = PgTaskRepository::new(pool);
```

`ensure_schema` 幂等创建 `tasks` / `detection_models` / `task_models` 与索引，字段与 SQLite
对齐；旧库缺少 `config_version` 时用 `ALTER TABLE ... ADD COLUMN IF NOT EXISTS` 补齐。

### 可见性语义

`list_visible` 先在 SQL 层按 viewer 收窄（非管理员限定 `user_id`），再应用
`ListFilter`。`tasks` 目前没有组织列，因此：

- 管理员：全部可见；
- 普通用户：属主可见；
- 显式传 `filter.org_id`：直接返回空集（不存在组织列，不能把“无组织”当作匹配任意组织）。

### 集成测试

```powershell
$env:FIREGUARD_TEST_PG_URL = "postgres://postgres:fireguard@127.0.0.1:5432/fireguard"
cargo test -p fg-infra --features postgres -- --ignored pg_task_repository_roundtrip
```

## 2. Redis Streams 事件总线（`redis-streams`）

### 启动 Redis

```powershell
docker run --rm -p 6379:6379 --name fg-redis redis:7
```

### 环境变量

| 变量 | 说明 |
|---|---|
| `FIREGUARD_REDIS_URL` | 连接串，默认 `redis://127.0.0.1:6379` |
| `FIREGUARD_REDIS_PREFIX` | 键前缀，默认 `fg:` |
| `FIREGUARD_REDIS_MAXLEN` | 单 Stream 近似长度上限，默认 `100000`，`0` 表示不限 |
| `FIREGUARD_REDIS_READ_BATCH` | 每次 `XREADGROUP` 条数，默认 `64` |
| `FIREGUARD_REDIS_BLOCK_MS` | 阻塞读取毫秒数，默认 `1000` |
| `FIREGUARD_REDIS_CHANNEL_CAPACITY` | 订阅端有界缓冲容量，默认 `256` |
| `FIREGUARD_REDIS_MAX_DELIVERIES` | 最大投递次数，超过进 DLQ，默认 `5`，`0` 表示不启用 |
| `FIREGUARD_REDIS_RETRY_PAUSE_MS` | pending 重投间隔，默认 `200` |

### 键与语义

| 概念 | 规则 |
|---|---|
| Stream 键 | `{prefix}{topic}`，如 `fg:task.42.status` |
| offset 计数键 | `{prefix}offset.{topic}` |
| DLQ 键 | `{prefix}dlq.{topic}` |
| 消费者组 | 显式组名 → `{prefix}{group}`；未指定 → `{prefix}{topic}.default` |
| Offset | 发布用 Lua 原子执行 `INCR` + `XADD {offset}-0`，Stream ID 的毫秒段即端口 `Offset`，全主题单调递增 |
| `replay` | `XRANGE` 从 `(offset-0`（不含起点）向后读取，`Offset(0)` 表示从头开始 |
| 重试 | 订阅端先读本 consumer 的 pending（ID `0`），再读新消息（`>`）；未确认消息保留在 PEL |
| DLQ | 反序列化失败、缺少 `event` 字段、或投递超过 `max_deliveries` 次时 `XADD` 到 DLQ 并 `XACK` |
| 积压/背压 | Stream 用 `MAXLEN ~` 截断；订阅端有界缓冲满时计数并暂缓确认，消息留在 PEL 等待重投，达到次数上限进入 DLQ |

> 端口 `EventSubscription` 固定使用 `tokio::sync::mpsc::UnboundedReceiver`，因此进程内最终
> 交付队列仍是无界的。本实现用内部有界缓冲承接读取端：缓冲满时暂缓投递（不丢弃 Redis 消息），
> 并通过 `MAXLEN` 限制 Stream 本身；业务消费端应保持足够的消费速度。订阅缓冲满的次数可通过
> `RedisEventBus::dropped_total()` 观测，进入 DLQ 的条数通过 `dead_lettered_total()` 观测。

### 集成测试

```powershell
$env:FIREGUARD_TEST_REDIS_URL = "redis://127.0.0.1:6379"
cargo test -p fg-infra --features redis-streams -- --ignored redis_event_bus_roundtrip
```

测试使用随机主题，建议指向一次性 Redis 实例。

## 3. 对象存储 BlobStore（`object-store`）

### 启动 MinIO

```powershell
docker run --rm -p 9000:9000 -p 9001:9001 `
  -e MINIO_ROOT_USER=minioadmin `
  -e MINIO_ROOT_PASSWORD=minioadmin `
  --name fg-minio pgsty/minio:RELEASE.2026-08-04T00-00-00Z server /data --console-address ":9001"
```

MinIO 控制台在 <http://127.0.0.1:9001>，用上面的账号创建桶。

### 环境变量

| 变量 | 说明 |
|---|---|
| `FIREGUARD_S3_ENDPOINT` | 端点，如 `http://127.0.0.1:9000` |
| `FIREGUARD_S3_ACCESS_KEY` | 访问密钥 |
| `FIREGUARD_S3_SECRET_KEY` | 秘密密钥 |
| `FIREGUARD_S3_BUCKET` | 桶名 |
| `FIREGUARD_S3_REGION` | 区域，默认 `us-east-1` |

凭据只保存在内存中；`S3Config` 的 `Debug` 会隐藏访问密钥与秘密密钥，错误日志不会输出凭据。

### 语义与限制

- `put/get/delete/list` 直接映射 S3；`delete` 与 S3 一致，对象不存在也返回成功；
- `list` 自动翻页（`continuation_token`），`updated_at_ms` 来自 `LastModified`；
- 分片上传：端口的 `upload_part` / `complete_multipart` 只带 `upload_id`，因此对象键与分片
  列表保存在进程内。**进程重启后未完成的分片上传无法继续**，需要重新发起；
- `set_lifecycle` **只记录规则**到进程内并打印告警，实际过期由桶生命周期策略执行；
- `presign_get` 使用 SigV4 预签名；TTL 为 0 时按 1 秒处理。

### 集成测试

```powershell
$env:FIREGUARD_TEST_S3_ENDPOINT = "http://127.0.0.1:9000"
$env:FIREGUARD_TEST_S3_ACCESS_KEY = "minioadmin"
$env:FIREGUARD_TEST_S3_SECRET_KEY = "minioadmin"
$env:FIREGUARD_TEST_S3_BUCKET = "fireguard-test"
cargo test -p fg-infra --features object-store -- --ignored s3_blob_store_roundtrip
```

测试会尝试创建桶（已存在则忽略）。

## 4. 质量门禁

```powershell
cargo fmt -p fg-infra -- --check
cargo clippy -p fg-infra --all-features --all-targets -- -D warnings
cargo test -p fg-infra
cargo test -p fg-infra --features postgres,redis-streams,object-store
```

- 本 crate 不依赖 `axum` / `tower` / `ort` / `fg-app` / `fg-server`；
  默认构建不引入 `sqlx` / `redis` / `aws-sdk-s3`。
- SQL 只允许出现在两个持久化适配层：`fg-store`（SQLite/通用仓储）与
  `fg-infra/src/postgres.rs`（PostgreSQL 适配器）；`check-deps` 的 G1 规则扫描
  其余 crate 与两个 bin，出现 `sqlx::` 或 SQL 字面量即失败。
- `check-deps` 已覆盖 `fg-infra`：禁止依赖 `axum`、`fg-app`、`fg-server`、
  `fg-infer`、`fg-media`，允许 `sqlx` / `redis` / `aws-sdk-s3`。

## 5. 未实现 / 待评估

- Redis 订阅端因端口使用无界通道，无法在最终交付队列上做“满即丢弃”；当前策略是暂缓投递 +
  PEL 重投 + 次数上限进 DLQ（见上文）。
- S3 生命周期只记录不生效，需要部署侧配置桶策略。
- S3 分片上传会话保存在内存，不支持跨进程/重启续传。
- PostgreSQL `ensure_schema` 只补 `config_version` 列；更早的结构差异需要走正式迁移工具
  （M0-04 / P-C07）。
