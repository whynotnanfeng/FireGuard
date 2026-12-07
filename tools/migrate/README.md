# 数据库迁移工具

> 由任务 **M0-04** 创建，实现位于 `rust/crates/fg-store/src/migrate.rs`（P-C07）。
> 本文档目录只保留说明与脚本位置，迁移定义不放在这里。

## 用途

替换早期启动时 16 项 `ensure_column` 幂等补列的做法，改为带版本表的迁移：

- `schema_migrations(version, applied_at, description)` 记录已应用版本；
- 全新库建表后盖基线版本 **v1**；
- v3.0.0 旧库（有业务表、无版本表）先复用 `ensure_column` 逻辑把结构规范化，
  再盖基线 v1，之后只按版本递增执行增量；
- 迁移失败中止启动并给出明确错误，不静默跳过。

## 版本清单

| 版本 | 说明 | 可回滚 |
|---|---|---|
| 1 | 基线：v3.0.0 全部业务表、索引与后补列（`baseline v3.0.0 schema`） | 否（回滚等于删除全部业务表） |
| 2 | 新增 `audit_logs` 表与 `occurred_at_ms` 索引（P-A07 审计存储） | 是 |

后续迁移只允许新增表/索引/列；破坏性变更（如 P-B11 删除 `tasks.model_id`）
必须拆成“新增 → 回填 → 删除”两步并另开版本。

## 用法

CLI 位于 `rust/crates/fg-store/examples/migrate.rs`，不修改 workspace 根 `Cargo.toml`。

```powershell
cd rust
# 查看当前版本与全部迁移状态（只读，不改库）
cargo run -p fg-store --example migrate -- --db ..\data\fireguard.db --status

# 升级到最新（默认行为）
cargo run -p fg-store --example migrate -- --db ..\data\fireguard.db --to latest

# 升级到指定版本
cargo run -p fg-store --example migrate -- --db ..\data\fireguard.db --to 1

# 回滚 n 个版本（仅对提供 down 的迁移生效）
cargo run -p fg-store --example migrate -- --db ..\data\fireguard.db --down 1
```

参数：

| 参数 | 说明 |
|---|---|
| `--db <path>` | SQLite 文件路径（必填） |
| `--status` | 只打印版本状态，不执行迁移 |
| `--to <version\|latest>` | 正向升级到指定版本；省略时默认 `latest` |
| `--down <n>` | 从当前版本回滚 n 个版本；目标不得低于 v1 |

常规服务启动（`fg-store::db::init_pool`）内部会自动执行 `run_migrations`，
启动日志会打印 `[DB] schema 当前版本 X（最新 Y）`，通常不需要手工跑 CLI。

## 约束

- 所有 SQL 仍只允许出现在 `fg-store`。
- 迁移不得隐式删除数据；破坏性变更需分两步（新增 → 回填 → 删除）。
- 迁移失败必须中止启动并给出明确错误，不得静默跳过。
- 每个增量在独立事务内执行并写入版本行，避免“版本推进了但结构只改一半”。

## 参考

- M0-04：内部开发文档第 6 章（不入库，向团队索取）
- 存储 schema 重构：0.5 A 类第 4 项
- 数据库文档：`docs/reference/database.md`（描述 v3.0.0 现状，迁移后重写）
