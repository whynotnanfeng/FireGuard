//! 审计日志存储（P-A07 仓库层）。
//!
//! 本轮只提供写入/查询/清理能力；登录、导出、配置变更、模型上传、远程调用
//! 等路由接线由后续任务完成，因此这里不依赖 HTTP 类型。

use serde::{Deserialize, Serialize};
use sqlx::{FromRow, SqlitePool};

/// 一条审计记录；字段与 `audit_logs` 表一一对应。
#[derive(Debug, Clone, Default, Serialize, Deserialize, FromRow)]
pub struct AuditEntry {
    pub id: String,
    pub occurred_at_ms: i64,
    pub user_id: String,
    pub username: String,
    pub action: String,
    pub resource: String,
    pub detail: String,
    pub ip: String,
    pub result: String,
}

#[derive(Clone)]
pub struct AuditRepository {
    pool: SqlitePool,
}

impl AuditRepository {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    pub async fn insert(&self, entry: &AuditEntry) -> sqlx::Result<()> {
        sqlx::query(
            "INSERT INTO audit_logs (id, occurred_at_ms, user_id, username, action, resource, detail, ip, result) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&entry.id)
        .bind(entry.occurred_at_ms)
        .bind(&entry.user_id)
        .bind(&entry.username)
        .bind(&entry.action)
        .bind(&entry.resource)
        .bind(&entry.detail)
        .bind(&entry.ip)
        .bind(&entry.result)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// 按时间倒序分页读取，供审计查询页使用。
    pub async fn list(&self, limit: i64, offset: i64) -> sqlx::Result<Vec<AuditEntry>> {
        sqlx::query_as::<_, AuditEntry>(
            "SELECT id, occurred_at_ms, user_id, username, action, resource, detail, ip, result \
             FROM audit_logs ORDER BY occurred_at_ms DESC, id ASC LIMIT ? OFFSET ?",
        )
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await
    }

    /// 清理早于 `epoch_ms` 的记录（轮转/保留策略），返回删除行数。
    pub async fn purge_before(&self, epoch_ms: i64) -> sqlx::Result<u64> {
        let affected = sqlx::query("DELETE FROM audit_logs WHERE occurred_at_ms < ?")
            .bind(epoch_ms)
            .execute(&self.pool)
            .await?
            .rows_affected();
        Ok(affected)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use tempfile::TempDir;

    async fn temp_pool() -> (TempDir, SqlitePool) {
        let dir = tempfile::tempdir().expect("创建临时目录");
        let pool = db::init_pool(&dir.path().join("store.db"))
            .await
            .expect("初始化数据库");
        (dir, pool)
    }

    fn entry(id: &str, occurred_at_ms: i64) -> AuditEntry {
        AuditEntry {
            id: id.to_string(),
            occurred_at_ms,
            user_id: "u1".to_string(),
            username: "alice".to_string(),
            action: "login".to_string(),
            resource: "session".to_string(),
            detail: String::new(),
            ip: "127.0.0.1".to_string(),
            result: "success".to_string(),
        }
    }

    #[tokio::test]
    async fn insert_and_list_orders_by_time_desc() {
        let (_dir, pool) = temp_pool().await;
        let repo = AuditRepository::new(pool);
        for (id, ts) in [("a", 100), ("b", 300), ("c", 200)] {
            repo.insert(&entry(id, ts)).await.expect("写入审计");
        }

        let all = repo.list(10, 0).await.expect("查询审计");
        let ids: Vec<&str> = all.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(ids, vec!["b", "c", "a"]);

        let page = repo.list(1, 1).await.expect("分页查询");
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].id, "c");
    }

    #[tokio::test]
    async fn purge_before_removes_old_entries() {
        let (_dir, pool) = temp_pool().await;
        let repo = AuditRepository::new(pool);
        for (id, ts) in [("a", 100), ("b", 200), ("c", 300)] {
            repo.insert(&entry(id, ts)).await.expect("写入审计");
        }

        let deleted = repo.purge_before(200).await.expect("清理审计");
        assert_eq!(deleted, 1);
        let remaining = repo.list(10, 0).await.expect("查询剩余");
        let ids: Vec<&str> = remaining.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(ids, vec!["c", "b"]);
    }
}
