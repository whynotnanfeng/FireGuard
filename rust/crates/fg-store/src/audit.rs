//! 审计日志存储（P-A07 / M5-04）。
//!
//! 写入采用“追加哈希链”：每条记录在事务内读取链尾 `(seq, hash)`，用
//! [`fg_contracts::audit_chain`] 计算 `prev_hash / hash / entry_digest` 后插入。
//! SQLite 用 `BEGIN IMMEDIATE` 串行化写者，PostgreSQL 用事务级 advisory lock
//! 串行化多副本追加，保证并发插入不会产生重复 `seq` 或分叉链。
//!
//! 保留清理只允许删除链首的连续前缀，并把被删段最后一条 `(seq, hash)` 写入
//! `audit_chain_anchors`；验证时从锚点续验，避免“删旧记录必然断链”。
//!
//! 本模块不依赖 HTTP 类型；路由接线由 `fg-server` 负责。

use serde::{Deserialize, Serialize};
use sqlx::FromRow;

use crate::backend::{BindValue, RepoPool};
use crate::Database;
use fg_contracts::audit_chain::{next_link, AuditLink, GENESIS_HASH};
use fg_domain::time::now_epoch_ms;

/// 一条审计记录；字段与 `audit_logs` 表一一对应。
///
/// 链字段（`seq` / `prev_hash` / `hash` / `entry_digest`）由 [`AuditRepository::insert`]
/// 填写；读取旧数据或调用方构造入参时可省略，serde 默认值为 0 / 空串。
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
    #[serde(default)]
    pub seq: i64,
    #[serde(default)]
    pub prev_hash: String,
    #[serde(default)]
    pub hash: String,
    #[serde(default)]
    pub entry_digest: String,
}

/// 链锚点：被清理段最后一条记录的序号与哈希。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChainAnchor {
    pub seq: u64,
    pub hash: String,
}

#[derive(Debug, Clone, FromRow)]
struct AnchorRow {
    seq: i64,
    hash: String,
}

/// 链路校验读取的行（含用于重算摘要的条目字段）。
#[derive(Debug, Clone, FromRow)]
struct ChainRow {
    id: String,
    occurred_at_ms: i64,
    user_id: String,
    username: String,
    action: String,
    resource: String,
    detail: String,
    ip: String,
    result: String,
    seq: i64,
    prev_hash: String,
    hash: String,
    entry_digest: String,
}

impl ChainRow {
    fn payload(&self) -> serde_json::Value {
        audit_payload(
            &self.id,
            self.occurred_at_ms,
            &self.user_id,
            &self.username,
            &self.action,
            &self.resource,
            &self.detail,
            &self.ip,
            &self.result,
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn audit_payload(
    id: &str,
    occurred_at_ms: i64,
    user_id: &str,
    username: &str,
    action: &str,
    resource: &str,
    detail: &str,
    ip: &str,
    result: &str,
) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "occurred_at_ms": occurred_at_ms,
        "user_id": user_id,
        "username": username,
        "action": action,
        "resource": resource,
        "detail": detail,
        "ip": ip,
        "result": result,
    })
}

impl AuditEntry {
    fn payload(&self) -> serde_json::Value {
        audit_payload(
            &self.id,
            self.occurred_at_ms,
            &self.user_id,
            &self.username,
            &self.action,
            &self.resource,
            &self.detail,
            &self.ip,
            &self.result,
        )
    }
}

/// 链尾：(seq, hash)；空表返回 `None`。
fn link_tail(last: Option<(i64, String)>) -> (u64, Option<String>) {
    match last {
        Some((seq, hash)) => (seq.max(0) as u64 + 1, Some(hash)),
        None => (0, None),
    }
}

fn prev_link(seq: u64, hash: Option<String>) -> Option<AuditLink> {
    hash.map(|hash| AuditLink {
        seq: seq.saturating_sub(1),
        prev_hash: String::new(),
        hash,
        entry_digest: String::new(),
        occurred_at_ms: 0,
    })
}

#[derive(Clone)]
pub struct AuditRepository {
    pool: RepoPool,
}

impl AuditRepository {
    /// 便携版构造器。
    pub fn new(pool: crate::DbPool) -> Self {
        Self {
            pool: RepoPool::Sqlite(pool),
        }
    }

    /// 双后端构造器。
    pub fn from_database(database: Database) -> Self {
        Self {
            pool: database.into_repo_pool(),
        }
    }

    /// 追加一条审计并计算链字段；旧调用签名保持不变。
    pub async fn insert(&self, entry: &AuditEntry) -> sqlx::Result<()> {
        let payload = entry.payload();
        match &self.pool {
            RepoPool::Sqlite(pool) => {
                let mut conn = pool.acquire().await?;
                // BEGIN IMMEDIATE 在事务开始即拿写锁：并发追加会在这里排队，
                // 后续“读链尾 → 插入”不会被另一个写者插入中间。
                sqlx::query("BEGIN IMMEDIATE").execute(&mut *conn).await?;
                let outcome = async {
                    let last: Option<(i64, String)> = sqlx::query_as(
                        "SELECT seq, hash FROM audit_logs ORDER BY seq DESC LIMIT 1",
                    )
                    .fetch_optional(&mut *conn)
                    .await?;
                    let (seq, prev_hash) = link_tail(last);
                    let link = next_link(
                        prev_link(seq, prev_hash).as_ref(),
                        seq,
                        entry.occurred_at_ms,
                        &payload,
                    );
                    sqlx::query(
                        "INSERT INTO audit_logs (id, occurred_at_ms, user_id, username, action, \
                         resource, detail, ip, result, seq, prev_hash, hash, entry_digest) \
                         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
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
                    .bind(link.seq as i64)
                    .bind(&link.prev_hash)
                    .bind(&link.hash)
                    .bind(&link.entry_digest)
                    .execute(&mut *conn)
                    .await?;
                    Ok::<(), sqlx::Error>(())
                }
                .await;
                match outcome {
                    Ok(()) => {
                        sqlx::query("COMMIT").execute(&mut *conn).await?;
                        Ok(())
                    }
                    Err(err) => {
                        let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
                        Err(err)
                    }
                }
            }
            #[cfg(feature = "postgres")]
            RepoPool::Postgres(pool) => {
                let mut tx = pool.begin().await?;
                // PostgreSQL 占位符是 $1；? 只适用于走 RepoPool 翻译层的查询。
                sqlx::query("SELECT pg_advisory_xact_lock($1)")
                    .bind(crate::migrate::AUDIT_CHAIN_LOCK)
                    .execute(&mut *tx)
                    .await?;
                let last: Option<(i64, String)> =
                    sqlx::query_as("SELECT seq, hash FROM audit_logs ORDER BY seq DESC LIMIT 1")
                        .fetch_optional(&mut *tx)
                        .await?;
                let (seq, prev_hash) = link_tail(last);
                let link = next_link(
                    prev_link(seq, prev_hash).as_ref(),
                    seq,
                    entry.occurred_at_ms,
                    &payload,
                );
                sqlx::query(
                    "INSERT INTO audit_logs (id, occurred_at_ms, user_id, username, action, \
                     resource, detail, ip, result, seq, prev_hash, hash, entry_digest) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)",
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
                .bind(link.seq as i64)
                .bind(&link.prev_hash)
                .bind(&link.hash)
                .bind(&link.entry_digest)
                .execute(&mut *tx)
                .await?;
                tx.commit().await
            }
        }
    }

    /// 按时间倒序分页读取，供审计查询页使用；返回链字段供前端/导出展示。
    pub async fn list(&self, limit: i64, offset: i64) -> sqlx::Result<Vec<AuditEntry>> {
        self.pool
            .fetch_all_as(
                "SELECT id, occurred_at_ms, user_id, username, action, resource, detail, ip, \
                 result, seq, prev_hash, hash, entry_digest \
                 FROM audit_logs ORDER BY occurred_at_ms DESC, id ASC LIMIT ? OFFSET ?",
                &[BindValue::Int(limit), BindValue::Int(offset)],
            )
            .await
    }

    /// 从锚点（或创世）开始验证链，返回不一致位置（相对本次读取的 0 基下标）。
    ///
    /// - `from_seq = None`：从最后一个锚点续验；没有锚点时从创世（seq 0）起验。
    /// - `from_seq = Some(s)`：若 `s` 处有锚点则从 `s+1` 续验；否则从 `s` 起验，
    ///   且把 `s` 处记录的 `prev_hash` 作为信任起点（用于外部提供已校验边界）。
    ///
    /// 空结果表示通过。
    pub async fn verify_chain(&self, from_seq: Option<u64>) -> sqlx::Result<Vec<usize>> {
        let (start_seq, mut expected_prev) = match from_seq {
            Some(s) => match self.anchor_for(s).await? {
                Some(anchor) => (anchor.seq + 1, Some(anchor.hash)),
                None if s == 0 => (0, Some(GENESIS_HASH.to_string())),
                None => (s, None),
            },
            None => match self.last_anchor().await? {
                Some(anchor) => (anchor.seq + 1, Some(anchor.hash)),
                None => (0, Some(GENESIS_HASH.to_string())),
            },
        };

        let rows = self
            .pool
            .fetch_all_as::<ChainRow>(
                "SELECT id, occurred_at_ms, user_id, username, action, resource, detail, ip, \
                 result, seq, prev_hash, hash, entry_digest \
                 FROM audit_logs WHERE seq >= ? ORDER BY seq ASC",
                &[BindValue::Int(start_seq as i64)],
            )
            .await?;

        let mut mismatches: Vec<usize> = Vec::new();
        for (expected_seq, (index, row)) in (start_seq..).zip(rows.iter().enumerate()) {
            let mut inconsistent = row.seq < 0 || row.seq as u64 != expected_seq;
            let prev_for_recompute = match &expected_prev {
                Some(expected) => {
                    if row.prev_hash != *expected {
                        inconsistent = true;
                    }
                    expected.clone()
                }
                // 未锚定的首行（外部指定边界）：把它自身的 prev_hash 作为信任起点。
                None => row.prev_hash.clone(),
            };
            let seq = row.seq.max(0) as u64;
            let link = next_link(
                Some(&AuditLink {
                    seq,
                    prev_hash: prev_for_recompute.clone(),
                    hash: prev_for_recompute,
                    entry_digest: String::new(),
                    occurred_at_ms: row.occurred_at_ms,
                }),
                seq,
                row.occurred_at_ms,
                &row.payload(),
            );
            if link.hash != row.hash || link.entry_digest != row.entry_digest {
                inconsistent = true;
            }
            if inconsistent {
                mismatches.push(index);
            }
            // 下一行以本条“重算出的正确哈希”为期望：单点篡改不会级联误报后续行。
            expected_prev = Some(link.hash);
        }
        Ok(mismatches)
    }

    /// 清理早于 `epoch_ms` 的记录，返回删除行数。
    ///
    /// 只删除链首连续前缀：边界取“已过期记录中的最大 seq”，保证剩余记录仍是
    /// 连续链尾。删除前把边界 `(seq, hash)` 写入锚点表，后续验证可从该处续验。
    pub async fn purge_before(&self, epoch_ms: i64) -> sqlx::Result<u64> {
        let mut tx = self.pool.begin().await?;
        let boundary_seq = tx
            .fetch_one_scalar::<i64>(
                "SELECT COALESCE(MAX(seq), -1) FROM audit_logs WHERE occurred_at_ms < ?",
                &[epoch_ms.into()],
            )
            .await?;
        if boundary_seq < 0 {
            tx.commit().await?;
            return Ok(0);
        }
        let boundary_hash = tx
            .fetch_one_scalar::<String>(
                "SELECT hash FROM audit_logs WHERE seq = ?",
                &[boundary_seq.into()],
            )
            .await?;
        tx.execute(
            "INSERT INTO audit_chain_anchors (seq, hash, created_at_ms) VALUES (?, ?, ?)",
            &[
                boundary_seq.into(),
                boundary_hash.into(),
                now_epoch_ms().into(),
            ],
        )
        .await?;
        let deleted = tx
            .execute(
                "DELETE FROM audit_logs WHERE seq <= ?",
                &[boundary_seq.into()],
            )
            .await?;
        tx.commit().await?;
        Ok(deleted)
    }

    /// 指定序号的锚点（精确匹配）。
    pub async fn anchor_for(&self, seq: u64) -> sqlx::Result<Option<ChainAnchor>> {
        let row = self
            .pool
            .fetch_optional_as::<AnchorRow>(
                "SELECT seq, hash FROM audit_chain_anchors WHERE seq = ? ORDER BY id DESC LIMIT 1",
                &[(seq as i64).into()],
            )
            .await?;
        Ok(row.map(|row| ChainAnchor {
            seq: row.seq.max(0) as u64,
            hash: row.hash,
        }))
    }

    /// 最后一个锚点（链首清理边界）。
    pub async fn last_anchor(&self) -> sqlx::Result<Option<ChainAnchor>> {
        let row = self
            .pool
            .fetch_optional_as::<AnchorRow>(
                "SELECT seq, hash FROM audit_chain_anchors ORDER BY seq DESC, id DESC LIMIT 1",
                &[],
            )
            .await?;
        Ok(row.map(|row| ChainAnchor {
            seq: row.seq.max(0) as u64,
            hash: row.hash,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use sqlx::SqlitePool;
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
            ..Default::default()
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
        // 链字段按插入顺序分配，与查询排序无关。
        let by_id = |id: &str| all.iter().find(|row| row.id == id).unwrap();
        assert_eq!(by_id("a").seq, 0);
        assert_eq!(by_id("b").seq, 1);
        assert_eq!(by_id("c").seq, 2);
        assert!(all.iter().all(|row| row.hash.len() == 64));
        assert!(all.iter().all(|row| row.entry_digest.len() == 64));

        let page = repo.list(1, 1).await.expect("分页查询");
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].id, "c");
    }

    #[tokio::test]
    async fn append_chain_produces_contiguous_seq_and_verifies() {
        let (_dir, pool) = temp_pool().await;
        let repo = AuditRepository::new(pool);
        for index in 0..5 {
            repo.insert(&entry(&format!("e{index}"), 1_000 + index))
                .await
                .expect("写入审计");
        }
        assert!(
            repo.verify_chain(None).await.expect("验证链").is_empty(),
            "连续追加的链必须通过验证"
        );
        let rows = repo.list(10, 0).await.expect("查询");
        let mut seqs: Vec<i64> = rows.iter().map(|row| row.seq).collect();
        seqs.sort_unstable();
        assert_eq!(seqs, vec![0, 1, 2, 3, 4]);
        // 第一条创世记录的 prev_hash 为全零。
        let genesis = rows.iter().find(|row| row.seq == 0).unwrap();
        assert_eq!(genesis.prev_hash, GENESIS_HASH);
    }

    #[tokio::test]
    async fn verify_detects_tampered_hash() {
        let (_dir, pool) = temp_pool().await;
        let repo = AuditRepository::new(pool.clone());
        for index in 0..3 {
            repo.insert(&entry(&format!("e{index}"), 1_000 + index))
                .await
                .expect("写入审计");
        }
        sqlx::query("UPDATE audit_logs SET hash = 'deadbeef' WHERE seq = 1")
            .execute(&pool)
            .await
            .expect("篡改哈希");
        let mismatches = repo.verify_chain(None).await.expect("验证链");
        assert_eq!(mismatches, vec![1], "应定位到被篡改的链位置");
    }

    #[tokio::test]
    async fn verify_detects_tampered_entry() {
        let (_dir, pool) = temp_pool().await;
        let repo = AuditRepository::new(pool.clone());
        for index in 0..3 {
            repo.insert(&entry(&format!("e{index}"), 1_000 + index))
                .await
                .expect("写入审计");
        }
        sqlx::query("UPDATE audit_logs SET entry_digest = 'deadbeef' WHERE seq = 2")
            .execute(&pool)
            .await
            .expect("篡改摘要");
        let mismatches = repo.verify_chain(None).await.expect("验证链");
        assert_eq!(mismatches, vec![2]);
    }

    #[tokio::test]
    async fn purge_writes_anchor_and_chain_continues() {
        let (_dir, pool) = temp_pool().await;
        let repo = AuditRepository::new(pool);
        for (index, ts) in [(0, 100), (1, 200), (2, 300), (3, 400)] {
            repo.insert(&entry(&format!("e{index}"), ts))
                .await
                .expect("写入审计");
        }

        let deleted = repo.purge_before(250).await.expect("清理审计");
        assert_eq!(deleted, 2, "只删除 seq 前缀");
        let anchor = repo
            .last_anchor()
            .await
            .expect("读取锚点")
            .expect("锚点存在");
        assert_eq!(anchor.seq, 1);
        assert_eq!(
            repo.anchor_for(1).await.expect("按序号取锚点"),
            Some(anchor)
        );

        assert!(
            repo.verify_chain(None)
                .await
                .expect("从锚点续验")
                .is_empty(),
            "清理后从锚点续验应通过"
        );
        assert!(repo
            .verify_chain(Some(1))
            .await
            .expect("指定锚点续验")
            .is_empty());

        // 清理后仍可继续追加，序号从链尾继续。
        repo.insert(&entry("e4", 500)).await.expect("追加审计");
        assert!(repo.verify_chain(None).await.expect("再次验证").is_empty());
        let rows = repo.list(10, 0).await.expect("查询剩余");
        assert_eq!(rows.len(), 3);
    }

    #[tokio::test]
    async fn purge_with_nothing_expired_is_noop() {
        let (_dir, pool) = temp_pool().await;
        let repo = AuditRepository::new(pool);
        repo.insert(&entry("a", 1_000)).await.expect("写入审计");
        assert_eq!(repo.purge_before(10).await.expect("清理"), 0);
        assert!(repo.last_anchor().await.expect("读取锚点").is_none());
    }

    #[tokio::test]
    async fn verify_from_zero_without_anchor_matches_full_chain() {
        let (_dir, pool) = temp_pool().await;
        let repo = AuditRepository::new(pool);
        for index in 0..2 {
            repo.insert(&entry(&format!("e{index}"), 1_000 + index))
                .await
                .expect("写入审计");
        }
        assert!(repo.anchor_for(0).await.expect("无锚点").is_none());
        assert!(repo
            .verify_chain(Some(0))
            .await
            .expect("从创世验证")
            .is_empty());
    }

    #[tokio::test]
    async fn concurrent_inserts_produce_single_chain() {
        let (_dir, pool) = temp_pool().await;
        let repo = AuditRepository::new(pool.clone());
        let mut handles = Vec::new();
        for index in 0..8 {
            let repo = repo.clone();
            handles.push(tokio::spawn(async move {
                repo.insert(&entry(&format!("c{index}"), 2_000 + index))
                    .await
                    .expect("并发写入");
            }));
        }
        for handle in handles {
            handle.await.expect("等待写入任务");
        }
        let mut seqs: Vec<i64> = sqlx::query_scalar("SELECT seq FROM audit_logs")
            .fetch_all(&pool)
            .await
            .expect("读取序号");
        seqs.sort_unstable();
        assert_eq!(seqs, (0..8).collect::<Vec<i64>>(), "并发追加不得重复序号");
        assert!(repo.verify_chain(None).await.expect("验证链").is_empty());
    }
}
