//! 双后端执行层：同一套仓储 SQL 在 SQLite（便携版）与 PostgreSQL（中心版）上执行。
//!
//! 设计要点：
//! - 仓储方法只写一份 SQL，占位符统一用 `?`；PostgreSQL 分支在执行前由
//!   [`to_pg_sql`] 改写为 `$1..$n`，并展开 `SELECT *` 为显式列名。
//! - 行结构（`models::TaskRow` 等）两种后端共用：时间列仍存 TEXT，数值列在 PG
//!   侧使用 `BIGINT` / `DOUBLE PRECISION`，避免 SQLite 的 `INTEGER` 语义漂移。
//! - 不引入 `sqlx::query!` 宏（需要离线元数据），所有 SQL 都是运行期字符串。

#[cfg(feature = "postgres")]
use sqlx::postgres::{PgPool, PgRow};
use sqlx::sqlite::{SqlitePool, SqliteRow};
#[cfg(feature = "postgres")]
use sqlx::Postgres;
use sqlx::Sqlite;

/// 仓储底层连接池；由 [`crate::Database`] 转换而来。
#[derive(Clone)]
pub enum RepoPool {
    Sqlite(SqlitePool),
    #[cfg(feature = "postgres")]
    Postgres(PgPool),
}

/// 查询绑定值。
///
/// 仓储 SQL 的参数类型只有文本、整数与浮点三类（含可空变体），集中成枚举后
/// 同一份绑定序列可以在两种后端上复用。
#[derive(Debug, Clone)]
pub enum BindValue {
    Text(String),
    OptText(Option<String>),
    Int(i64),
    OptInt(Option<i64>),
    Real(f64),
    OptReal(Option<f64>),
}

impl From<&str> for BindValue {
    fn from(value: &str) -> Self {
        Self::Text(value.to_string())
    }
}

impl From<String> for BindValue {
    fn from(value: String) -> Self {
        Self::Text(value)
    }
}

impl From<i64> for BindValue {
    fn from(value: i64) -> Self {
        Self::Int(value)
    }
}

impl From<f64> for BindValue {
    fn from(value: f64) -> Self {
        Self::Real(value)
    }
}

impl From<Option<&str>> for BindValue {
    fn from(value: Option<&str>) -> Self {
        Self::OptText(value.map(str::to_string))
    }
}

impl From<Option<String>> for BindValue {
    fn from(value: Option<String>) -> Self {
        Self::OptText(value)
    }
}

impl From<Option<i64>> for BindValue {
    fn from(value: Option<i64>) -> Self {
        Self::OptInt(value)
    }
}

/// 行类型约束：默认构建只要求 SQLite 的 `FromRow`，开启 `postgres` 后两种后端都必须可映射。
#[cfg(not(feature = "postgres"))]
pub trait RepoRow: for<'r> sqlx::FromRow<'r, SqliteRow> + Send + Unpin {}
#[cfg(not(feature = "postgres"))]
impl<T> RepoRow for T where T: for<'r> sqlx::FromRow<'r, SqliteRow> + Send + Unpin {}

/// 行类型约束：开启 `postgres` 后同时要求两种后端的 `FromRow`。
#[cfg(feature = "postgres")]
pub trait RepoRow:
    for<'r> sqlx::FromRow<'r, SqliteRow> + for<'r> sqlx::FromRow<'r, PgRow> + Send + Unpin
{
}
#[cfg(feature = "postgres")]
impl<T> RepoRow for T where
    T: for<'r> sqlx::FromRow<'r, SqliteRow> + for<'r> sqlx::FromRow<'r, PgRow> + Send + Unpin
{
}

/// 标量类型约束（`COUNT(*)`、`MAX(...)`、单列查询）。
#[cfg(not(feature = "postgres"))]
pub trait RepoValue: for<'r> sqlx::Decode<'r, Sqlite> + sqlx::Type<Sqlite> + Send + Unpin {}
#[cfg(not(feature = "postgres"))]
impl<T> RepoValue for T where T: for<'r> sqlx::Decode<'r, Sqlite> + sqlx::Type<Sqlite> + Send + Unpin
{}

/// 标量类型约束：两种后端都必须可解码。
#[cfg(feature = "postgres")]
pub trait RepoValue:
    for<'r> sqlx::Decode<'r, Sqlite>
    + sqlx::Type<Sqlite>
    + for<'r> sqlx::Decode<'r, Postgres>
    + sqlx::Type<Postgres>
    + Send
    + Unpin
{
}
#[cfg(feature = "postgres")]
impl<T> RepoValue for T where
    T: for<'r> sqlx::Decode<'r, Sqlite>
        + sqlx::Type<Sqlite>
        + for<'r> sqlx::Decode<'r, Postgres>
        + sqlx::Type<Postgres>
        + Send
        + Unpin
{
}

/// 单条 `SELECT *` 展开用的显式列名。
///
/// PostgreSQL 侧不使用 `SELECT *`：列序或后补列变化会让位置映射漂移，
/// 显式列出列名后 `FromRow` 按名取值，两种后端行为一致。
#[cfg(feature = "postgres")]
pub(crate) const TASK_SELECT_COLUMNS: &str = "id, user_id, name, task_type, input_types, \
    source_path, source_type, description, status, progress, error_msg, detection_config, \
    use_gpu, has_history, cumulative_running_seconds, session_start_time, resolution_width, \
    resolution_height, first_session_start_time, session_count, config_version, org_id, \
    tenant_id, session_id, session_owner, created_at, updated_at";

#[cfg(feature = "postgres")]
pub(crate) const MODEL_SELECT_COLUMNS: &str = "id, user_id, name, format, input_types, \
    file_path, description, status, label_config, default_threshold, class_names, created_at";

#[cfg(feature = "postgres")]
pub(crate) const TASK_MODEL_SELECT_COLUMNS: &str =
    "model_id, weight, per_class_thresholds, enabled_classes, order_index";

#[cfg(feature = "postgres")]
pub(crate) const RECORD_SELECT_COLUMNS: &str = "id, class_name, confidence, box, detected_at, \
    abs_ms, media_pts_ms, model_id, model_version, modality, backend, output_kind";

#[cfg(feature = "postgres")]
pub(crate) const EVENT_SELECT_COLUMNS: &str = "id, track_id, event_type, class_name, \
    confidence, box, entered_at, left_at, duration_ms, max_confidence, avg_confidence, \
    update_count, model_id, model_version, modality, backend, output_kind, models";

#[cfg(feature = "postgres")]
pub(crate) const USER_SELECT_COLUMNS: &str =
    "id, username, password_hash, created_at, org_id, roles";

/// 把 SQLite 风格 SQL 改写为 PostgreSQL 风格。
///
/// 只做两件事：展开固定表的 `SELECT *`，把 `?` 顺序编号为 `$1..$n`。
/// 仓储 SQL 不使用字符串内占位符，因此不需要词法分析。
#[cfg(feature = "postgres")]
pub(crate) fn to_pg_sql(sql: &str) -> String {
    let mut expanded = sql.to_string();
    for (table, columns) in [
        ("tasks", TASK_SELECT_COLUMNS),
        ("detection_models", MODEL_SELECT_COLUMNS),
        ("task_models", TASK_MODEL_SELECT_COLUMNS),
        ("detection_records", RECORD_SELECT_COLUMNS),
        ("detection_events", EVENT_SELECT_COLUMNS),
        ("users", USER_SELECT_COLUMNS),
    ] {
        let from = format!("SELECT * FROM {table}");
        if expanded.contains(&from) {
            expanded = expanded.replace(&from, &format!("SELECT {columns} FROM {table}"));
        }
    }
    let mut out = String::with_capacity(expanded.len() + 8);
    let mut index = 0usize;
    for ch in expanded.chars() {
        if ch == '?' {
            index += 1;
            out.push('$');
            out.push_str(&index.to_string());
        } else {
            out.push(ch);
        }
    }
    out
}

/// 把绑定值顺序附加到查询上。
macro_rules! apply_binds {
    ($query:expr, $binds:expr) => {{
        let mut query = $query;
        for value in $binds {
            query = match value {
                BindValue::Text(v) => query.bind(v),
                BindValue::OptText(v) => query.bind(v),
                BindValue::Int(v) => query.bind(v),
                BindValue::OptInt(v) => query.bind(v),
                BindValue::Real(v) => query.bind(v),
                BindValue::OptReal(v) => query.bind(v),
            };
        }
        query
    }};
}

impl RepoPool {
    /// 是否运行在 PostgreSQL 后端；用于少量必须分叉的语句（如 `SUM` 类型转换）。
    pub(crate) fn is_postgres(&self) -> bool {
        #[cfg(feature = "postgres")]
        {
            matches!(self, Self::Postgres(_))
        }
        #[cfg(not(feature = "postgres"))]
        {
            false
        }
    }

    /// 仅 SQLite 可用的连接池；PRAGMA 等 SQLite 专属操作通过它执行。
    pub(crate) fn as_sqlite(&self) -> Result<&SqlitePool, sqlx::Error> {
        match self {
            Self::Sqlite(pool) => Ok(pool),
            #[cfg(feature = "postgres")]
            Self::Postgres(_) => Err(sqlx::Error::Configuration(
                "当前为 PostgreSQL 后端，不支持 SQLite 专属操作".into(),
            )),
        }
    }

    /// 执行写语句并返回受影响行数。
    pub(crate) async fn execute(&self, sql: &str, binds: &[BindValue]) -> sqlx::Result<u64> {
        match self {
            Self::Sqlite(pool) => {
                let query = apply_binds!(sqlx::query(sql), binds);
                Ok(query.execute(pool).await?.rows_affected())
            }
            #[cfg(feature = "postgres")]
            Self::Postgres(pool) => {
                let pg_sql = to_pg_sql(sql);
                let query = apply_binds!(sqlx::query(&pg_sql), binds);
                Ok(query.execute(pool).await?.rows_affected())
            }
        }
    }

    pub(crate) async fn fetch_optional_as<T: RepoRow>(
        &self,
        sql: &str,
        binds: &[BindValue],
    ) -> sqlx::Result<Option<T>> {
        match self {
            Self::Sqlite(pool) => {
                let query = apply_binds!(sqlx::query_as::<Sqlite, T>(sql), binds);
                query.fetch_optional(pool).await
            }
            #[cfg(feature = "postgres")]
            Self::Postgres(pool) => {
                let pg_sql = to_pg_sql(sql);
                let query = apply_binds!(sqlx::query_as::<Postgres, T>(&pg_sql), binds);
                query.fetch_optional(pool).await
            }
        }
    }

    pub(crate) async fn fetch_all_as<T: RepoRow>(
        &self,
        sql: &str,
        binds: &[BindValue],
    ) -> sqlx::Result<Vec<T>> {
        match self {
            Self::Sqlite(pool) => {
                let query = apply_binds!(sqlx::query_as::<Sqlite, T>(sql), binds);
                query.fetch_all(pool).await
            }
            #[cfg(feature = "postgres")]
            Self::Postgres(pool) => {
                let pg_sql = to_pg_sql(sql);
                let query = apply_binds!(sqlx::query_as::<Postgres, T>(&pg_sql), binds);
                query.fetch_all(pool).await
            }
        }
    }

    pub(crate) async fn fetch_optional_scalar<T: RepoValue>(
        &self,
        sql: &str,
        binds: &[BindValue],
    ) -> sqlx::Result<Option<T>> {
        match self {
            Self::Sqlite(pool) => {
                let query = apply_binds!(sqlx::query_scalar::<Sqlite, T>(sql), binds);
                query.fetch_optional(pool).await
            }
            #[cfg(feature = "postgres")]
            Self::Postgres(pool) => {
                let pg_sql = to_pg_sql(sql);
                let query = apply_binds!(sqlx::query_scalar::<Postgres, T>(&pg_sql), binds);
                query.fetch_optional(pool).await
            }
        }
    }

    pub(crate) async fn fetch_one_scalar<T: RepoValue>(
        &self,
        sql: &str,
        binds: &[BindValue],
    ) -> sqlx::Result<T> {
        match self {
            Self::Sqlite(pool) => {
                let query = apply_binds!(sqlx::query_scalar::<Sqlite, T>(sql), binds);
                query.fetch_one(pool).await
            }
            #[cfg(feature = "postgres")]
            Self::Postgres(pool) => {
                let pg_sql = to_pg_sql(sql);
                let query = apply_binds!(sqlx::query_scalar::<Postgres, T>(&pg_sql), binds);
                query.fetch_one(pool).await
            }
        }
    }

    /// 开启事务；调用方用 [`RepoTransaction`] 在两种后端上执行同一组语句。
    pub(crate) async fn begin(&self) -> sqlx::Result<RepoTransaction> {
        match self {
            Self::Sqlite(pool) => Ok(RepoTransaction::Sqlite(pool.begin().await?)),
            #[cfg(feature = "postgres")]
            Self::Postgres(pool) => Ok(RepoTransaction::Postgres(pool.begin().await?)),
        }
    }
}

/// 跨后端事务句柄。
pub(crate) enum RepoTransaction {
    Sqlite(sqlx::Transaction<'static, Sqlite>),
    #[cfg(feature = "postgres")]
    Postgres(sqlx::Transaction<'static, Postgres>),
}

impl RepoTransaction {
    pub(crate) fn is_postgres(&self) -> bool {
        #[cfg(feature = "postgres")]
        {
            matches!(self, Self::Postgres(_))
        }
        #[cfg(not(feature = "postgres"))]
        {
            false
        }
    }

    pub(crate) async fn execute(&mut self, sql: &str, binds: &[BindValue]) -> sqlx::Result<u64> {
        match self {
            Self::Sqlite(tx) => {
                let query = apply_binds!(sqlx::query(sql), binds);
                Ok(query.execute(&mut **tx).await?.rows_affected())
            }
            #[cfg(feature = "postgres")]
            Self::Postgres(tx) => {
                let pg_sql = to_pg_sql(sql);
                let query = apply_binds!(sqlx::query(&pg_sql), binds);
                Ok(query.execute(&mut **tx).await?.rows_affected())
            }
        }
    }

    pub(crate) async fn fetch_one_scalar<T: RepoValue>(
        &mut self,
        sql: &str,
        binds: &[BindValue],
    ) -> sqlx::Result<T> {
        match self {
            Self::Sqlite(tx) => {
                let query = apply_binds!(sqlx::query_scalar::<Sqlite, T>(sql), binds);
                query.fetch_one(&mut **tx).await
            }
            #[cfg(feature = "postgres")]
            Self::Postgres(tx) => {
                let pg_sql = to_pg_sql(sql);
                let query = apply_binds!(sqlx::query_scalar::<Postgres, T>(&pg_sql), binds);
                query.fetch_one(&mut **tx).await
            }
        }
    }

    pub(crate) async fn commit(self) -> sqlx::Result<()> {
        match self {
            Self::Sqlite(tx) => tx.commit().await,
            #[cfg(feature = "postgres")]
            Self::Postgres(tx) => tx.commit().await,
        }
    }
}

/// 单行写入的失败隔离。
///
/// SQLite 中语句失败不会中止事务，可以继续写后续行；PostgreSQL 一旦报错会把
/// 事务置为 aborted，后续语句全部被拒绝。这里在 PG 侧为每行包一层
/// `SAVEPOINT`，失败时回滚到该点，从而保持与 SQLite 相同的
/// “坏行跳过、好行提交、向上返回首个错误”语义。
pub(crate) async fn write_row(
    tx: &mut RepoTransaction,
    sql: &str,
    binds: &[BindValue],
) -> sqlx::Result<u64> {
    if !tx.is_postgres() {
        return tx.execute(sql, binds).await;
    }
    tx.execute("SAVEPOINT fg_row", &[]).await?;
    match tx.execute(sql, binds).await {
        Ok(affected) => {
            tx.execute("RELEASE SAVEPOINT fg_row", &[]).await?;
            Ok(affected)
        }
        Err(err) => {
            // 回滚到保存点后事务恢复可用，再释放该保存点避免泄漏。
            tx.execute("ROLLBACK TO SAVEPOINT fg_row", &[]).await?;
            let _ = tx.execute("RELEASE SAVEPOINT fg_row", &[]).await;
            Err(err)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "postgres")]
    #[test]
    fn placeholders_are_renumbered() {
        let sql = to_pg_sql("SELECT id FROM tasks WHERE id = ? AND status = ?");
        assert_eq!(sql, "SELECT id FROM tasks WHERE id = $1 AND status = $2");
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn select_star_expands_to_explicit_columns() {
        let sql = to_pg_sql(
            "SELECT * FROM tasks WHERE user_id = ? ORDER BY created_at DESC LIMIT ? OFFSET ?",
        );
        assert!(sql.starts_with("SELECT id, user_id, name"));
        assert!(!sql.contains("SELECT *"));
        assert!(sql.ends_with("LIMIT $2 OFFSET $3"));
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn count_star_is_preserved() {
        let sql = to_pg_sql("SELECT COUNT(*) FROM detection_events WHERE task_id = ?");
        assert_eq!(
            sql,
            "SELECT COUNT(*) FROM detection_events WHERE task_id = $1"
        );
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn detection_select_star_expands_without_touching_task_models() {
        let records = to_pg_sql("SELECT * FROM detection_records WHERE task_id = ?");
        assert!(records.contains("model_version"));
        assert!(!records.contains("SELECT *"));
        let binding = to_pg_sql("SELECT * FROM task_models WHERE task_id = ?");
        assert!(binding.contains("order_index"));
        assert!(!binding.contains("SELECT *"));
    }

    #[test]
    fn bind_values_convert_from_common_types() {
        assert!(matches!(BindValue::from("x"), BindValue::Text(v) if v == "x"));
        assert!(matches!(BindValue::from(7_i64), BindValue::Int(7)));
        assert!(matches!(
            BindValue::from(None::<&str>),
            BindValue::OptText(None)
        ));
    }
}
