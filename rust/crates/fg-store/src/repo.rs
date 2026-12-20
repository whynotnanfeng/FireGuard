//! 任务仓储：集中任务/模型 SQL，避免路由与引擎各自拼接。
//!
//! 覆盖任务读写主路径；检测记录/事件的批量写入仍在引擎侧（有独立批量策略）。
//!
//! 双后端：`new(SqlitePool)` 保持便携版调用不变；中心版用
//! `from_database(Database)` 注入 PostgreSQL。SQL 只写一份（`?` 占位符），
//! PostgreSQL 分支由 [`crate::backend::RepoPool`] 改写成 `$n`。

use crate::backend::{BindValue, RepoPool};
use crate::Database;
use sqlx::SqlitePool;

use crate::models::{
    AlertRow, EventRow, ModelRow, OrgRow, RecordRow, RuleRow, TaskModelRow, TaskRow, UserRow,
};
use fg_domain::time::now_epoch_ms;

/// 任务列表筛选条件；字段与前端查询参数一一对应。
#[derive(Debug, Clone, Default)]
pub struct TaskFilter {
    pub status: Option<String>,
    pub search: Option<String>,
    pub task_type: Option<String>,
    pub model_id: Option<String>,
    pub description: Option<String>,
    /// 创建时间下界（UTC epoch 毫秒）。
    pub date_from: Option<i64>,
    /// 创建时间上界（UTC epoch 毫秒）。
    pub date_to: Option<i64>,
    /// 组织数据范围：`None` 不限制；`Some(vec)` 只返回 `org_id IN (...)`；
    /// `Some(空)` 只返回未归属组织（`org_id = ''`）的任务。
    pub org_ids: Option<Vec<String>>,
}

/// 新任务写入参数；字段与 `tasks` 表一一对应。
///
/// 模型绑定不再写 `tasks.model_id`，由调用方随后写
/// `task_models`；主模型 = `order_index` 最小的一条。
pub struct NewTask<'a> {
    pub id: &'a str,
    pub user_id: &'a str,
    pub name: &'a str,
    pub task_type: &'a str,
    pub input_types: &'a str,
    pub source_type: &'a str,
    pub description: &'a str,
    pub detection_config: &'a str,
    pub use_gpu: i64,
    /// 数据范围：任务所属组织；空字符串表示不归属任何组织。
    pub org_id: &'a str,
    /// 单租户预留字段；空字符串表示默认租户。
    pub tenant_id: &'a str,
    /// 创建时间（UTC epoch 毫秒）。
    pub created_at: i64,
}

/// 新模型写入参数；格式/状态/默认阈值由仓储统一填默认值。
pub struct NewModel<'a> {
    pub id: &'a str,
    pub user_id: &'a str,
    pub name: &'a str,
    pub input_types: &'a str,
    pub file_path: &'a str,
    pub description: &'a str,
    pub label_config: Option<&'a str>,
    pub class_names: &'a str,
    /// 创建时间（UTC epoch 毫秒）。
    pub created_at: i64,
}

/// `task_models` 的一条绑定（热变更整体替换时使用）。
///
/// 字段口径与 [`TaskRepository::insert_task_model`] 一致；`per_class_thresholds`
/// / `enabled_classes` 由调用方序列化成 JSON 字符串。
pub struct TaskModelEntry<'a> {
    pub model_id: &'a str,
    pub weight: f64,
    pub per_class_thresholds: &'a str,
    pub enabled_classes: &'a str,
    pub order_index: i64,
}

#[derive(Clone)]
pub struct TaskRepository {
    pool: RepoPool,
}

impl TaskRepository {
    /// 便携版构造器：保持现有调用方不变。
    pub fn new(pool: SqlitePool) -> Self {
        Self {
            pool: RepoPool::Sqlite(pool),
        }
    }

    /// 双后端构造器：按 [`Database`] 选择 SQLite / PostgreSQL。
    pub fn from_database(database: Database) -> Self {
        Self {
            pool: database.into_repo_pool(),
        }
    }

    pub async fn find(&self, task_id: &str) -> sqlx::Result<Option<TaskRow>> {
        self.pool
            .fetch_optional_as("SELECT * FROM tasks WHERE id = ?", &[task_id.into()])
            .await
    }

    /// 按属主读取任务；不存在与非属主统一返回 `None`，避免泄露任务存在性。
    pub async fn find_owned(&self, task_id: &str, user_id: &str) -> sqlx::Result<Option<TaskRow>> {
        Ok(self
            .find(task_id)
            .await?
            .filter(|row| row.user_id == user_id))
    }

    pub async fn list_tasks(
        &self,
        user_id: &str,
        filter: &TaskFilter,
        skip: i64,
        limit: i64,
    ) -> sqlx::Result<(i64, Vec<TaskRow>)> {
        let mut sql = String::from("SELECT * FROM tasks WHERE user_id = ?");
        let mut count_sql = String::from("SELECT COUNT(*) FROM tasks WHERE user_id = ?");
        let mut clauses: Vec<String> = Vec::new();
        if filter.status.is_some() {
            clauses.push("status = ?".into());
        }
        if filter.search.is_some() {
            clauses.push("name LIKE ?".into());
        }
        if filter.task_type.is_some() {
            clauses.push("task_type = ?".into());
        }
        if filter.model_id.is_some() {
            // 模型过滤走 junction：tasks 已不再保存 model_id。
            clauses.push("id IN (SELECT task_id FROM task_models WHERE model_id = ?)".into());
        }
        if filter.description.is_some() {
            clauses.push("description LIKE ?".into());
        }
        if filter.date_from.is_some() {
            clauses.push("created_at >= ?".into());
        }
        if filter.date_to.is_some() {
            clauses.push("created_at <= ?".into());
        }
        if let Some(org_ids) = &filter.org_ids {
            if org_ids.is_empty() {
                // 空集合表示“仅未归属组织”，不能退化成“不限制”。
                clauses.push("org_id = ''".into());
            } else {
                let placeholders = vec!["?"; org_ids.len()].join(", ");
                clauses.push(format!("org_id IN ({placeholders})"));
            }
        }
        if !clauses.is_empty() {
            let suffix = format!(" AND {}", clauses.join(" AND "));
            sql.push_str(&suffix);
            count_sql.push_str(&suffix);
        }
        sql.push_str(" ORDER BY created_at DESC LIMIT ? OFFSET ?");

        let mut binds: Vec<BindValue> = vec![user_id.into()];
        if let Some(v) = &filter.status {
            binds.push(v.clone().into());
        }
        if let Some(v) = &filter.search {
            binds.push(format!("%{v}%").into());
        }
        if let Some(v) = &filter.task_type {
            binds.push(v.clone().into());
        }
        if let Some(v) = &filter.model_id {
            binds.push(v.clone().into());
        }
        if let Some(v) = &filter.description {
            binds.push(format!("%{v}%").into());
        }
        if let Some(v) = &filter.date_from {
            binds.push((*v).into());
        }
        if let Some(v) = &filter.date_to {
            binds.push((*v).into());
        }
        if let Some(org_ids) = &filter.org_ids {
            for org in org_ids {
                binds.push(org.clone().into());
            }
        }
        let count_binds = binds.clone();
        let mut row_binds = binds;
        row_binds.push(limit.into());
        row_binds.push(skip.into());

        let rows = self.pool.fetch_all_as::<TaskRow>(&sql, &row_binds).await?;
        let total = self
            .pool
            .fetch_one_scalar::<i64>(&count_sql, &count_binds)
            .await?;
        Ok((total, rows))
    }

    /// 用户首次归属组织时，把其此前未绑定组织的任务一并归入该组织。
    ///
    /// 典型场景：先用内置超管创建任务，再创建组织并把超管与普通账号分配到同一组织；
    /// 之前 `org_id = ''` 的“游离”任务归入该组织后，同组织成员即可按数据范围看到。
    /// 仅迁移未绑定组织的任务，已归属其他组织的任务保持原组织不变。
    pub async fn assign_orphan_tasks_to_org(
        &self,
        user_id: &str,
        org_id: &str,
    ) -> sqlx::Result<u64> {
        self.pool
            .execute(
                "UPDATE tasks SET org_id = ? WHERE user_id = ? AND org_id = ''",
                &[org_id.into(), user_id.into()],
            )
            .await
    }

    pub async fn model(&self, model_id: &str) -> sqlx::Result<Option<ModelRow>> {
        self.pool
            .fetch_optional_as(
                "SELECT * FROM detection_models WHERE id = ?",
                &[model_id.into()],
            )
            .await
    }

    pub async fn model_owned(
        &self,
        model_id: &str,
        user_id: &str,
    ) -> sqlx::Result<Option<ModelRow>> {
        Ok(self
            .model(model_id)
            .await?
            .filter(|row| row.user_id == user_id))
    }

    pub async fn model_name(&self, model_id: &str) -> sqlx::Result<Option<String>> {
        self.pool
            .fetch_optional_scalar(
                "SELECT name FROM detection_models WHERE id = ?",
                &[model_id.into()],
            )
            .await
    }

    pub async fn task_models(&self, task_id: &str) -> sqlx::Result<Vec<TaskModelRow>> {
        self.pool
            .fetch_all_as(
                "SELECT * FROM task_models WHERE task_id = ? ORDER BY order_index ASC",
                &[task_id.into()],
            )
            .await
    }

    /// 模型关联 + 模型名称，供任务详情/列表直接映射 DTO。
    pub async fn task_models_with_names(
        &self,
        task_id: &str,
    ) -> sqlx::Result<Vec<(TaskModelRow, Option<String>)>> {
        let rows = self.task_models(task_id).await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let name = self.model_name(&row.model_id).await?;
            out.push((row, name));
        }
        Ok(out)
    }

    /// 主模型 id：`task_models` 中 `order_index` 最小的一条；无绑定返回 `None`。
    ///
    /// API 的 `model_id` 字段由这里派生，不再是 `tasks` 表上的列。
    pub async fn primary_model_id(&self, task_id: &str) -> sqlx::Result<Option<String>> {
        self.pool
            .fetch_optional_scalar(
                "SELECT model_id FROM task_models WHERE task_id = ? ORDER BY order_index ASC LIMIT 1",
                &[task_id.into()],
            )
            .await
    }

    /// 主模型名称；无绑定或模型已被删除时返回 `None`（调用方输出空名而不是报错）。
    pub async fn primary_model_name(&self, task_id: &str) -> sqlx::Result<Option<String>> {
        self.pool
            .fetch_optional_scalar(
                "SELECT m.name FROM task_models tm JOIN detection_models m ON m.id = tm.model_id \
                 WHERE tm.task_id = ? ORDER BY tm.order_index ASC LIMIT 1",
                &[task_id.into()],
            )
            .await
    }

    /// 运行中/初始化中/排队中的任务数；进程退出逻辑用它决定是否继续守护。
    pub async fn count_active(&self) -> sqlx::Result<i64> {
        self.pool
            .fetch_one_scalar(
                "SELECT COUNT(*) FROM tasks WHERE status IN ('running','initializing','queued')",
                &[],
            )
            .await
    }

    /// 续存时从历史最大 track_id 之后继续编号，避免新旧会话 ID 冲突。
    pub async fn max_track_id(&self, task_id: &str) -> sqlx::Result<i64> {
        self.pool
            .fetch_one_scalar(
                "SELECT COALESCE(MAX(track_id), 0) FROM detection_events WHERE task_id = ?",
                &[task_id.into()],
            )
            .await
    }

    pub async fn owner_id(&self, task_id: &str) -> sqlx::Result<Option<String>> {
        self.pool
            .fetch_optional_scalar("SELECT user_id FROM tasks WHERE id = ?", &[task_id.into()])
            .await
    }

    /// 原子抢占会话归属：仅当无人持有或已由同一 owner 持有时成功。
    ///
    /// 单条 `UPDATE ... WHERE (session_owner = '' OR session_owner = ?)` 完成
    /// 比较并交换（CAS），并发抢占只有一个能拿到 `true`，不需要先读后写。
    pub async fn claim_session(
        &self,
        task_id: &str,
        owner: &str,
        session_id: &str,
    ) -> sqlx::Result<bool> {
        let affected = self
            .pool
            .execute(
                "UPDATE tasks SET session_owner = ?, session_id = ? WHERE id = ? AND (session_owner = '' OR session_owner = ?)",
                &[
                    owner.into(),
                    session_id.into(),
                    task_id.into(),
                    owner.into(),
                ],
            )
            .await?;
        Ok(affected > 0)
    }

    /// 释放会话归属；只清除仍然由 `owner` 持有的会话，避免误清他人。
    pub async fn release_session(&self, task_id: &str, owner: &str) -> sqlx::Result<()> {
        self.pool
            .execute(
                "UPDATE tasks SET session_owner = '', session_id = '' WHERE id = ? AND session_owner = ?",
                &[task_id.into(), owner.into()],
            )
            .await?;
        Ok(())
    }

    /// 启动时清理上一个进程遗留的会话归属（跨进程续存）。
    ///
    /// 只清空非运行态任务：`open_database` 已把异常退出遗留的
    /// running/initializing/queued 标记为 failed，因此这些行会落在这里；
    /// 仍处于 running 的归属属于其他存活节点，不能抢。`own_owner` 是本进程
    /// 刚启动时使用的标识，排除它是为了避免清掉启动瞬间新 claim 的会话。
    pub async fn reconcile_stale_sessions(&self, own_owner: &str) -> sqlx::Result<u64> {
        self.pool
            .execute(
                "UPDATE tasks SET session_owner = '', session_id = '' \
                 WHERE session_owner <> '' AND session_owner <> ? \
                 AND status IN ('pending','failed','exception')",
                &[own_owner.into()],
            )
            .await
    }

    /// 当前会话持有者；任务不存在或无人持有时返回 `None`。
    pub async fn session_owner(&self, task_id: &str) -> sqlx::Result<Option<String>> {
        let owner = self
            .pool
            .fetch_optional_scalar::<String>(
                "SELECT session_owner FROM tasks WHERE id = ?",
                &[task_id.into()],
            )
            .await?;
        Ok(owner.filter(|value| !value.is_empty()))
    }

    /// 故障重派发前清掉死节点留下的运行态与会话归属。
    ///
    /// 控制面判定 worker 失联后调用：文件任务停在 `running` 会被
    /// `validate_executable` 拒绝，流任务残留的 `session_owner` 会让新节点
    /// `claim_session` 失败，两者都会让重派发永远失败。这里统一退回 `pending`、
    /// 清空会话归属，并把本次运行时长累加进 `cumulative_running_seconds`，
    /// 与原进程启动时的异常恢复语义保持一致。
    ///
    /// 返回是否命中并更新了任务：`pending`/已完成等状态不需要重置。
    pub async fn reset_for_redispatch(&self, task_id: &str, now_ms: i64) -> sqlx::Result<bool> {
        let Some((started_at, cumulative)) = self
            .pool
            .fetch_optional_as::<(Option<i64>, f64)>(
                "SELECT session_start_time, cumulative_running_seconds FROM tasks \
                 WHERE id = ? AND status IN ('running','initializing','queued')",
                &[task_id.into()],
            )
            .await?
        else {
            return Ok(false);
        };
        let extra = started_at
            .map(|started| (now_ms - started).max(0) as f64 / 1000.0)
            .unwrap_or(0.0);
        self.pool
            .execute(
                "UPDATE tasks SET status = 'pending', session_start_time = NULL, \
                 session_owner = '', session_id = '', cumulative_running_seconds = ?, \
                 updated_at = ? WHERE id = ? AND status IN ('running','initializing','queued')",
                &[(cumulative + extra).into(), now_ms.into(), task_id.into()],
            )
            .await?;
        Ok(true)
    }

    pub async fn status_meta(
        &self,
        task_id: &str,
    ) -> sqlx::Result<Option<(String, f64, Option<i64>)>> {
        self.pool
            .fetch_optional_as(
                "SELECT status, cumulative_running_seconds, session_start_time FROM tasks WHERE id = ?",
                &[task_id.into()],
            )
            .await
    }

    pub async fn list_retentions(&self) -> sqlx::Result<Vec<(String, String)>> {
        self.pool
            .fetch_all_as("SELECT id, detection_config FROM tasks", &[])
            .await
    }

    pub async fn insert_task(&self, task: &NewTask<'_>) -> sqlx::Result<()> {
        self.pool
            .execute(
                "INSERT INTO tasks (id, user_id, name, task_type, input_types, source_path, source_type, description, status, progress, error_msg, detection_config, use_gpu, has_history, cumulative_running_seconds, session_count, org_id, tenant_id, created_at, updated_at) VALUES (?, ?, ?, ?, ?, '', ?, ?, 'creating', 0, '', ?, ?, 0, 0.0, 0, ?, ?, ?, ?)",
                &[
                    task.id.into(),
                    task.user_id.into(),
                    task.name.into(),
                    task.task_type.into(),
                    task.input_types.into(),
                    task.source_type.into(),
                    task.description.into(),
                    task.detection_config.into(),
                    task.use_gpu.into(),
                    task.org_id.into(),
                    task.tenant_id.into(),
                    task.created_at.into(),
                    task.created_at.into(),
                ],
            )
            .await?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn insert_task_model(
        &self,
        id: &str,
        task_id: &str,
        model_id: &str,
        weight: f64,
        per_class_thresholds: &str,
        enabled_classes: &str,
        order_index: i64,
        created_at: i64,
    ) -> sqlx::Result<()> {
        self.pool
            .execute(
                "INSERT INTO task_models (id, task_id, model_id, weight, per_class_thresholds, enabled_classes, order_index, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                &[
                    id.into(),
                    task_id.into(),
                    model_id.into(),
                    weight.into(),
                    per_class_thresholds.into(),
                    enabled_classes.into(),
                    order_index.into(),
                    created_at.into(),
                ],
            )
            .await?;
        Ok(())
    }

    pub async fn update_source(
        &self,
        task_id: &str,
        source_path: &str,
        updated_at: i64,
    ) -> sqlx::Result<()> {
        self.pool
            .execute(
                "UPDATE tasks SET source_path = ?, status = 'pending', updated_at = ? WHERE id = ?",
                &[source_path.into(), updated_at.into(), task_id.into()],
            )
            .await?;
        Ok(())
    }

    pub async fn update_name_desc(
        &self,
        task_id: &str,
        name: &str,
        description: &str,
        updated_at: i64,
    ) -> sqlx::Result<()> {
        self.pool
            .execute(
                "UPDATE tasks SET name = ?, description = ?, updated_at = ? WHERE id = ?",
                &[
                    name.into(),
                    description.into(),
                    updated_at.into(),
                    task_id.into(),
                ],
            )
            .await?;
        Ok(())
    }

    /// 更新检测配置；不限任务状态（运行中允许热更），调用方负责版本自增与审计。
    pub async fn update_detection_config(
        &self,
        task_id: &str,
        detection_config: &str,
        updated_at: i64,
    ) -> sqlx::Result<()> {
        self.pool
            .execute(
                "UPDATE tasks SET detection_config = ?, updated_at = ? WHERE id = ?",
                &[detection_config.into(), updated_at.into(), task_id.into()],
            )
            .await?;
        Ok(())
    }

    /// 当前配置版本；任务不存在时返回 0，让热加载 watcher 安静退出而不是报错刷屏。
    pub async fn config_version(&self, task_id: &str) -> sqlx::Result<i64> {
        Ok(self
            .pool
            .fetch_optional_scalar::<i64>(
                "SELECT config_version FROM tasks WHERE id = ?",
                &[task_id.into()],
            )
            .await?
            .unwrap_or(0))
    }

    /// 原子自增配置版本并返回新值。
    ///
    /// UPDATE 已持有写锁，后续 SELECT 在同一事务里读到的一定是新值；
    /// 并发变更不会互相覆盖成同一个版本号。
    pub async fn bump_config_version(&self, task_id: &str) -> sqlx::Result<i64> {
        let now = now_epoch_ms();
        let mut tx = self.pool.begin().await?;
        tx.execute(
            "UPDATE tasks SET config_version = config_version + 1, updated_at = ? WHERE id = ?",
            &[now.into(), task_id.into()],
        )
        .await?;
        let version = tx
            .fetch_one_scalar::<i64>(
                "SELECT config_version FROM tasks WHERE id = ?",
                &[task_id.into()],
            )
            .await?;
        tx.commit().await?;
        Ok(version)
    }

    /// 整体替换任务的模型绑定：事务内 DELETE + INSERT，避免中途失败留下半个配置。
    pub async fn replace_task_models(
        &self,
        task_id: &str,
        entries: &[TaskModelEntry<'_>],
    ) -> sqlx::Result<()> {
        let created_at = now_epoch_ms();
        let mut tx = self.pool.begin().await?;
        tx.execute(
            "DELETE FROM task_models WHERE task_id = ?",
            &[task_id.into()],
        )
        .await?;
        for entry in entries {
            let id = uuid::Uuid::new_v4().to_string();
            tx.execute(
                "INSERT INTO task_models (id, task_id, model_id, weight, per_class_thresholds, enabled_classes, order_index, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                &[
                    id.into(),
                    task_id.into(),
                    entry.model_id.into(),
                    entry.weight.into(),
                    entry.per_class_thresholds.into(),
                    entry.enabled_classes.into(),
                    entry.order_index.into(),
                    created_at.into(),
                ],
            )
            .await?;
        }
        tx.commit().await
    }

    /// 删除任务及其关联数据；多表删除必须在同一事务内完成。
    pub async fn delete_cascade(&self, task_id: &str) -> sqlx::Result<()> {
        let mut tx = self.pool.begin().await?;
        for sql in [
            "DELETE FROM task_models WHERE task_id = ?",
            "DELETE FROM detection_records WHERE task_id = ?",
            "DELETE FROM detection_events WHERE task_id = ?",
            "DELETE FROM results WHERE task_id = ?",
            "DELETE FROM tasks WHERE id = ?",
        ] {
            tx.execute(sql, &[task_id.into()]).await?;
        }
        tx.commit().await
    }

    pub async fn begin_stream_session(
        &self,
        task_id: &str,
        session_start_time: i64,
        updated_at: i64,
    ) -> sqlx::Result<()> {
        self.pool
            .execute(
                "UPDATE tasks SET status = 'initializing', error_msg = '', session_start_time = ?, first_session_start_time = COALESCE(first_session_start_time, ?), updated_at = ? WHERE id = ?",
                &[
                    session_start_time.into(),
                    session_start_time.into(),
                    updated_at.into(),
                    task_id.into(),
                ],
            )
            .await?;
        Ok(())
    }

    pub async fn mark_stream_running(
        &self,
        task_id: &str,
        session_start_time: i64,
        updated_at: i64,
    ) -> sqlx::Result<()> {
        self.pool
            .execute(
                "UPDATE tasks SET status = 'running', session_start_time = ?, session_count = session_count + 1, has_history = 1, updated_at = ? WHERE id = ?",
                &[
                    session_start_time.into(),
                    updated_at.into(),
                    task_id.into(),
                ],
            )
            .await?;
        Ok(())
    }

    pub async fn mark_stream_exception(
        &self,
        task_id: &str,
        message: &str,
        updated_at: i64,
    ) -> sqlx::Result<()> {
        self.pool
            .execute(
                "UPDATE tasks SET status = 'exception', error_msg = ?, updated_at = ? WHERE id = ?",
                &[message.into(), updated_at.into(), task_id.into()],
            )
            .await?;
        Ok(())
    }

    pub async fn queue_file_task(&self, task_id: &str, updated_at: i64) -> sqlx::Result<()> {
        self.pool
            .execute(
                "UPDATE tasks SET status = 'queued', updated_at = ? WHERE id = ?",
                &[updated_at.into(), task_id.into()],
            )
            .await?;
        Ok(())
    }

    pub async fn mark_file_running(&self, task_id: &str, updated_at: i64) -> sqlx::Result<()> {
        self.pool
            .execute(
                "UPDATE tasks SET status = 'running', updated_at = ? WHERE id = ?",
                &[updated_at.into(), task_id.into()],
            )
            .await?;
        Ok(())
    }

    pub async fn mark_file_failed(
        &self,
        task_id: &str,
        message: &str,
        updated_at: i64,
    ) -> sqlx::Result<()> {
        self.pool
            .execute(
                "UPDATE tasks SET status = 'failed', error_msg = ?, updated_at = ? WHERE id = ?",
                &[message.into(), updated_at.into(), task_id.into()],
            )
            .await?;
        Ok(())
    }

    /// 状态守卫：停止后 pause 已把状态改回 pending，不能再写运行期状态。
    pub async fn mark_file_failed_guarded(
        &self,
        task_id: &str,
        message: &str,
        updated_at: i64,
    ) -> sqlx::Result<()> {
        self.pool
            .execute(
                "UPDATE tasks SET status = 'failed', error_msg = ?, updated_at = ? WHERE id = ? AND status IN ('running','initializing')",
                &[message.into(), updated_at.into(), task_id.into()],
            )
            .await?;
        Ok(())
    }

    /// 写结果与置完成之间可能被停止；返回 0 表示已被回退。
    pub async fn mark_file_completed(
        &self,
        task_id: &str,
        updated_at: i64,
        resolution: Option<(i64, i64)>,
    ) -> sqlx::Result<u64> {
        self.pool
            .execute(
                "UPDATE tasks SET status = 'completed', progress = 100, updated_at = ?, resolution_width = COALESCE(?, resolution_width), resolution_height = COALESCE(?, resolution_height) WHERE id = ? AND status IN ('running','initializing')",
                &[
                    updated_at.into(),
                    resolution.map(|r| r.0).into(),
                    resolution.map(|r| r.1).into(),
                    task_id.into(),
                ],
            )
            .await
    }

    pub async fn update_file_progress(
        &self,
        task_id: &str,
        progress: i64,
        updated_at: i64,
    ) -> sqlx::Result<()> {
        self.pool
            .execute(
                "UPDATE tasks SET progress = ?, updated_at = ? WHERE id = ? AND status IN ('running','initializing')",
                &[progress.into(), updated_at.into(), task_id.into()],
            )
            .await?;
        Ok(())
    }

    /// 停止流任务：把本次会话实际运行的秒数累加进 `cumulative_running_seconds`。
    ///
    /// 之前这里只清空 `session_start_time` 而不累计，导致停止后再次执行时
    /// 实时进度条从 0（仅新会话秒数）重新计时，而历史进度条右端是包含上一轮录像的
    /// 播放列表总时长——切换历史时时间基准突然变大。累计后两者口径一致。
    pub async fn stop_stream(&self, task_id: &str, updated_at: i64) -> sqlx::Result<()> {
        self.pool
            .execute(
                "UPDATE tasks SET status = 'pending', error_msg = '', \
                 cumulative_running_seconds = cumulative_running_seconds + \
                   CASE WHEN session_start_time IS NULL THEN 0.0 \
                        ELSE (CAST(? AS REAL) - CAST(session_start_time AS REAL)) / 1000.0 END, \
                 session_start_time = NULL, updated_at = ? WHERE id = ?",
                &[updated_at.into(), updated_at.into(), task_id.into()],
            )
            .await?;
        Ok(())
    }

    pub async fn stop_file_task(&self, task_id: &str, updated_at: i64) -> sqlx::Result<()> {
        self.pool
            .execute(
                "UPDATE tasks SET status = 'pending', progress = 0, error_msg = '', session_start_time = NULL, updated_at = ? WHERE id = ?",
                &[updated_at.into(), task_id.into()],
            )
            .await?;
        Ok(())
    }
}

#[derive(Clone)]
pub struct ModelRepository {
    pool: RepoPool,
}

impl ModelRepository {
    pub fn new(pool: SqlitePool) -> Self {
        Self {
            pool: RepoPool::Sqlite(pool),
        }
    }

    pub fn from_database(database: Database) -> Self {
        Self {
            pool: database.into_repo_pool(),
        }
    }

    pub async fn model(&self, model_id: &str) -> sqlx::Result<Option<ModelRow>> {
        self.pool
            .fetch_optional_as(
                "SELECT * FROM detection_models WHERE id = ?",
                &[model_id.into()],
            )
            .await
    }

    pub async fn list_models(
        &self,
        user_id: &str,
        skip: i64,
        limit: i64,
    ) -> sqlx::Result<(i64, Vec<ModelRow>)> {
        let items = self
            .pool
            .fetch_all_as::<ModelRow>(
                "SELECT * FROM detection_models WHERE user_id = ? ORDER BY created_at DESC LIMIT ? OFFSET ?",
                &[user_id.into(), limit.into(), skip.into()],
            )
            .await?;
        let total = self
            .pool
            .fetch_one_scalar::<i64>(
                "SELECT COUNT(*) FROM detection_models WHERE user_id = ?",
                &[user_id.into()],
            )
            .await?;
        Ok((total, items))
    }

    pub async fn insert_model(&self, model: &NewModel<'_>) -> sqlx::Result<()> {
        self.pool
            .execute(
                "INSERT INTO detection_models (id, user_id, name, format, input_types, file_path, description, status, label_config, default_threshold, class_names, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                &[
                    model.id.into(),
                    model.user_id.into(),
                    model.name.into(),
                    "onnx".into(),
                    model.input_types.into(),
                    model.file_path.into(),
                    model.description.into(),
                    "completed".into(),
                    model.label_config.into(),
                    0.25f64.into(),
                    model.class_names.into(),
                    model.created_at.into(),
                ],
            )
            .await?;
        Ok(())
    }

    pub async fn update_model(
        &self,
        model_id: &str,
        name: &str,
        description: &str,
        input_types: &str,
        label_config: Option<&str>,
        default_threshold: f64,
    ) -> sqlx::Result<()> {
        self.pool
            .execute(
                "UPDATE detection_models SET name = ?, description = ?, input_types = ?, label_config = ?, default_threshold = ? WHERE id = ?",
                &[
                    name.into(),
                    description.into(),
                    input_types.into(),
                    label_config.into(),
                    default_threshold.into(),
                    model_id.into(),
                ],
            )
            .await?;
        Ok(())
    }

    pub async fn delete_model(&self, model_id: &str) -> sqlx::Result<()> {
        self.pool
            .execute(
                "DELETE FROM detection_models WHERE id = ?",
                &[model_id.into()],
            )
            .await?;
        Ok(())
    }

    /// 模型删除守卫：任务的模型绑定只在 `task_models`（`tasks.model_id` 列已移除）。
    /// 多模型任务的第 2..N 个模型同样会命中。
    pub async fn tasks_referencing_model(&self, model_id: &str) -> sqlx::Result<Vec<String>> {
        let rows = self
            .pool
            .fetch_all_as::<(String,)>(
                "SELECT DISTINCT task_id FROM task_models WHERE model_id = ?",
                &[model_id.into()],
            )
            .await?;
        Ok(rows.into_iter().map(|row| row.0).collect())
    }
}

/// 规则定义写入参数。
///
/// `config_json` 由调用方把 `RuleDefinition` 序列化后传入（`fg-store` 不依赖
/// `fg-app`，保持依赖方向）；`enabled` 列与 JSON 内开关同步，读取时以列为准。
pub struct RuleRecord<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub enabled: bool,
    pub config_json: &'a str,
}

/// 规则定义仓储：只做持久化，规则求值在 `fg-app::rules`。
#[derive(Clone)]
pub struct RuleRepository {
    pool: RepoPool,
}

impl RuleRepository {
    pub fn new(pool: SqlitePool) -> Self {
        Self {
            pool: RepoPool::Sqlite(pool),
        }
    }

    pub fn from_database(database: Database) -> Self {
        Self {
            pool: database.into_repo_pool(),
        }
    }

    /// 列出规则；`enabled_only` 供流会话启动/热加载只取启用项。
    ///
    /// 使用显式列名而不是 `SELECT *`：新表不需要在 `backend::to_pg_sql`
    /// 里追加展开规则，两种后端行为一致。
    pub async fn list(&self, enabled_only: bool) -> sqlx::Result<Vec<RuleRow>> {
        let sql = if enabled_only {
            "SELECT id, name, enabled, config_json, created_at, updated_at FROM rule_definitions \
             WHERE enabled = 1 ORDER BY id ASC"
        } else {
            "SELECT id, name, enabled, config_json, created_at, updated_at FROM rule_definitions \
             ORDER BY id ASC"
        };
        self.pool.fetch_all_as(sql, &[]).await
    }

    pub async fn get(&self, id: &str) -> sqlx::Result<Option<RuleRow>> {
        self.pool
            .fetch_optional_as(
                "SELECT id, name, enabled, config_json, created_at, updated_at FROM rule_definitions \
                 WHERE id = ?",
                &[id.into()],
            )
            .await
    }

    /// 插入或覆盖规则；`created_at` 只在首次插入时写入，更新时保留原值。
    pub async fn upsert(&self, rule: &RuleRecord<'_>) -> sqlx::Result<()> {
        let now = now_epoch_ms();
        self.pool
            .execute(
                "INSERT INTO rule_definitions (id, name, enabled, config_json, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?) \
                 ON CONFLICT(id) DO UPDATE SET name = excluded.name, enabled = excluded.enabled, \
                 config_json = excluded.config_json, updated_at = excluded.updated_at",
                &[
                    rule.id.into(),
                    rule.name.into(),
                    if rule.enabled { 1i64 } else { 0i64 }.into(),
                    rule.config_json.into(),
                    now.into(),
                    now.into(),
                ],
            )
            .await?;
        Ok(())
    }

    /// 删除规则，返回受影响行数（0 表示不存在）。
    pub async fn delete(&self, id: &str) -> sqlx::Result<u64> {
        self.pool
            .execute("DELETE FROM rule_definitions WHERE id = ?", &[id.into()])
            .await
    }
}

/// 自定义角色定义写入参数。
#[derive(Debug, Clone)]
pub struct RoleRecord<'a> {
    pub code: &'a str,
    pub name: &'a str,
    pub description: &'a str,
    pub actions_json: &'a str,
    pub data_scope: &'a str,
    pub created_at: i64,
    pub updated_at: i64,
}

/// 自定义角色仓储：内置角色不落库，仅自定义角色持久化。
#[derive(Clone)]
pub struct RoleRepository {
    pool: RepoPool,
}

impl RoleRepository {
    pub fn from_database(database: Database) -> Self {
        Self {
            pool: database.into_repo_pool(),
        }
    }

    pub async fn list(&self) -> sqlx::Result<Vec<crate::models::RoleRow>> {
        self.pool
            .fetch_all_as(
                "SELECT code, name, description, actions_json, data_scope, created_at, updated_at \
                 FROM role_definitions ORDER BY created_at ASC, code ASC",
                &[],
            )
            .await
    }

    pub async fn get(&self, code: &str) -> sqlx::Result<Option<crate::models::RoleRow>> {
        self.pool
            .fetch_optional_as(
                "SELECT code, name, description, actions_json, data_scope, created_at, updated_at \
                 FROM role_definitions WHERE code = ?",
                &[code.into()],
            )
            .await
    }

    pub async fn upsert(&self, record: &RoleRecord<'_>) -> sqlx::Result<()> {
        self.pool
            .execute(
                "INSERT INTO role_definitions \
                 (code, name, description, actions_json, data_scope, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?) \
                 ON CONFLICT(code) DO UPDATE SET name = excluded.name, \
                 description = excluded.description, actions_json = excluded.actions_json, \
                 data_scope = excluded.data_scope, updated_at = excluded.updated_at",
                &[
                    record.code.into(),
                    record.name.into(),
                    record.description.into(),
                    record.actions_json.into(),
                    record.data_scope.into(),
                    record.created_at.into(),
                    record.updated_at.into(),
                ],
            )
            .await?;
        Ok(())
    }

    pub async fn delete(&self, code: &str) -> sqlx::Result<u64> {
        self.pool
            .execute(
                "DELETE FROM role_definitions WHERE code = ?",
                &[code.into()],
            )
            .await
    }
}

/// 一条告警的完整写入参数。
///
/// 字段与 `alerts` 表一一对应；`severity` / `status` 用 snake_case 文本，
/// `evidence_json` 是字符串数组 JSON，空串 / 0 表示未认领 / 未解决。
#[derive(Debug, Clone, Default)]
pub struct AlertRecord {
    pub id: String,
    pub dedupe_key: String,
    pub rule_id: String,
    pub task_id: String,
    pub severity: String,
    pub status: String,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub escalation_level: i64,
    pub hit_count: i64,
    pub evidence_json: String,
    pub acked_by: String,
    pub resolved_at_ms: i64,
}

/// 告警数据范围：按来源任务的属主/组织过滤。
#[derive(Debug, Clone, Default)]
pub struct AlertScope {
    /// 全部可见（All 范围）。
    pub all: bool,
    /// 当前用户 id（Own / 组织范围下“无组织任务仅属主可见”的兜底）。
    pub user_id: String,
    /// 可见组织 id 列表。
    pub org_ids: Vec<String>,
    /// 组织为空的任务是否允许属主本人查看（OrgSubtree 语义与任务可见性一致）。
    pub org_fallback_owner: bool,
}

fn alert_where_sql(
    status: Option<&str>,
    task_id: Option<&str>,
    rule_id: Option<&str>,
    scope: Option<&AlertScope>,
) -> (String, Vec<BindValue>) {
    let mut where_sql = String::new();
    let mut binds: Vec<BindValue> = Vec::new();
    let mut push = |sql: &str, value: BindValue| {
        where_sql.push_str(if where_sql.is_empty() {
            " WHERE "
        } else {
            " AND "
        });
        where_sql.push_str(sql);
        binds.push(value);
    };
    if let Some(status) = status {
        push("a.status = ?", status.into());
    }
    if let Some(task_id) = task_id {
        push("a.task_id = ?", task_id.into());
    }
    if let Some(rule_id) = rule_id {
        push("a.rule_id = ?", rule_id.into());
    }
    if let Some(scope) = scope {
        if !scope.all {
            if scope.org_ids.is_empty() {
                push("t.user_id = ?", scope.user_id.as_str().into());
            } else {
                let placeholders = vec!["?"; scope.org_ids.len()].join(", ");
                // 属主本人始终可见（与 `RbacPolicy::can_see_task` 一致），其余按可见组织。
                let _ = scope.org_fallback_owner;
                where_sql.push_str(" AND (t.user_id = ? OR t.org_id IN (");
                where_sql.push_str(&placeholders);
                where_sql.push_str("))");
                binds.push(scope.user_id.as_str().into());
                for org_id in &scope.org_ids {
                    binds.push(org_id.as_str().into());
                }
            }
        }
    }
    (where_sql, binds)
}

/// 告警仓储：支持创建/覆盖、状态流转、分页查询与过期清理。
#[derive(Clone)]
pub struct AlertRepository {
    pool: RepoPool,
}

impl AlertRepository {
    pub fn new(pool: SqlitePool) -> Self {
        Self {
            pool: RepoPool::Sqlite(pool),
        }
    }

    pub fn from_database(database: Database) -> Self {
        Self {
            pool: database.into_repo_pool(),
        }
    }

    /// 新建告警；主键冲突时返回错误（调用方应改用 [`Self::upsert`]）。
    pub async fn insert(&self, alert: &AlertRecord) -> sqlx::Result<()> {
        self.pool
            .execute(
                "INSERT INTO alerts (id, dedupe_key, rule_id, task_id, severity, status, \
                 created_at_ms, updated_at_ms, escalation_level, hit_count, evidence_json, \
                 acked_by, resolved_at_ms) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                &alert_binds(alert),
            )
            .await?;
        Ok(())
    }

    /// 创建或整行覆盖；`created_at_ms` 保留首次写入值，其余字段以最新为准。
    ///
    /// 去重合并（hit_count/evidence/severity）与升级都走这里，
    /// 保证内存状态与数据库最终一致。
    pub async fn upsert(&self, alert: &AlertRecord) -> sqlx::Result<()> {
        self.pool
            .execute(
                "INSERT INTO alerts (id, dedupe_key, rule_id, task_id, severity, status, \
                 created_at_ms, updated_at_ms, escalation_level, hit_count, evidence_json, \
                 acked_by, resolved_at_ms) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
                 ON CONFLICT(id) DO UPDATE SET dedupe_key = excluded.dedupe_key, \
                 rule_id = excluded.rule_id, task_id = excluded.task_id, \
                 severity = excluded.severity, \
                 status = CASE \
                   WHEN alerts.status = 'resolved' THEN alerts.status \
                   WHEN alerts.status IN ('acked','investigating') AND excluded.status IN ('new','acked','investigating') THEN alerts.status \
                   ELSE excluded.status END, \
                 updated_at_ms = excluded.updated_at_ms, \
                 escalation_level = excluded.escalation_level, hit_count = excluded.hit_count, \
                 evidence_json = excluded.evidence_json, \
                 acked_by = CASE WHEN excluded.acked_by != '' THEN excluded.acked_by ELSE alerts.acked_by END, \
                 resolved_at_ms = CASE WHEN excluded.resolved_at_ms > 0 THEN excluded.resolved_at_ms ELSE alerts.resolved_at_ms END",
                &alert_binds(alert),
            )
            .await?;
        Ok(())
    }

    /// 去重合并落库：只更新引擎侧统计（命中次数/严重度/证据），不触碰人工处置字段。
    ///
    /// 用 upsert 覆盖合并记录会把 API 已写入的 `acked_by`/`status` 打回 `new`，
    /// 因此合并证据（尤其是新截图）走这条定向更新；已办结告警不再追加证据。
    /// 不更新 `updated_at_ms`：该字段是人工处置接口的乐观锁版本，后台统计合并
    /// 不应让正在处置中的客户端被误判为「已被他人更新」。
    pub async fn update_merge_stats(
        &self,
        id: &str,
        severity: &str,
        escalation_level: i64,
        hit_count: i64,
        evidence_json: &str,
    ) -> sqlx::Result<u64> {
        self.pool
            .execute(
                "UPDATE alerts SET severity = ?, escalation_level = ?, hit_count = ?, \
                 evidence_json = ? WHERE id = ? AND status != 'resolved'",
                &[
                    severity.into(),
                    escalation_level.into(),
                    hit_count.into(),
                    evidence_json.into(),
                    id.into(),
                ],
            )
            .await
    }

    /// 更新处警状态；返回受影响行数（0 表示告警不存在）。
    pub async fn update_status(
        &self,
        id: &str,
        status: &str,
        acked_by: &str,
        resolved_at_ms: i64,
        updated_at_ms: i64,
    ) -> sqlx::Result<u64> {
        self.pool
            .execute(
                "UPDATE alerts SET status = ?, acked_by = ?, resolved_at_ms = ?, updated_at_ms = ? \
                 WHERE id = ?",
                &[
                    status.into(),
                    acked_by.into(),
                    resolved_at_ms.into(),
                    updated_at_ms.into(),
                    id.into(),
                ],
            )
            .await
    }

    pub async fn get(&self, id: &str) -> sqlx::Result<Option<AlertRow>> {
        self.pool
            .fetch_optional_as(
                "SELECT id, dedupe_key, rule_id, task_id, severity, status, created_at_ms, \
                 updated_at_ms, escalation_level, hit_count, evidence_json, acked_by, \
                 resolved_at_ms, disposition, resolution_note, resolved_by, ack_at_ms, \
                 timeline_json FROM alerts WHERE id = ?",
                &[id.into()],
            )
            .await
    }

    /// 认领：写入认领人、认领时间与处置时间线（`new → acked`）。
    ///
    /// `AND updated_at_ms = ?` 把「检查期望版本」与写入合并为一次原子 CAS，
    /// 两个并发请求都通过前置检查时只有一个能更新成功。
    pub async fn mark_acked(
        &self,
        id: &str,
        acked_by: &str,
        ack_at_ms: i64,
        timeline_json: &str,
        updated_at_ms: i64,
        expected_updated_at_ms: i64,
    ) -> sqlx::Result<u64> {
        self.pool
            .execute(
                "UPDATE alerts SET status = 'acked', acked_by = ?, ack_at_ms = ?, \
                 timeline_json = ?, updated_at_ms = ? WHERE id = ? AND updated_at_ms = ?",
                &[
                    acked_by.into(),
                    ack_at_ms.into(),
                    timeline_json.into(),
                    updated_at_ms.into(),
                    id.into(),
                    expected_updated_at_ms.into(),
                ],
            )
            .await
    }

    /// 进入处置：记录处置人与时间线（`acked → investigating`）；不覆盖认领人。
    pub async fn mark_investigating(
        &self,
        id: &str,
        timeline_json: &str,
        updated_at_ms: i64,
        expected_updated_at_ms: i64,
    ) -> sqlx::Result<u64> {
        self.pool
            .execute(
                "UPDATE alerts SET status = 'investigating', timeline_json = ?, \
                 updated_at_ms = ? WHERE id = ? AND updated_at_ms = ?",
                &[
                    timeline_json.into(),
                    updated_at_ms.into(),
                    id.into(),
                    expected_updated_at_ms.into(),
                ],
            )
            .await
    }

    /// 办结：必须带处置结论与说明，记录办结人与办结时间。
    #[allow(clippy::too_many_arguments)]
    pub async fn mark_resolved(
        &self,
        id: &str,
        resolved_by: &str,
        disposition: &str,
        resolution_note: &str,
        acked_by: &str,
        resolved_at_ms: i64,
        timeline_json: &str,
        expected_updated_at_ms: i64,
    ) -> sqlx::Result<u64> {
        self.pool
            .execute(
                "UPDATE alerts SET status = 'resolved', acked_by = ?, resolved_by = ?, \
                 disposition = ?, resolution_note = ?, resolved_at_ms = ?, timeline_json = ?, \
                 updated_at_ms = ? WHERE id = ? AND updated_at_ms = ?",
                &[
                    acked_by.into(),
                    resolved_by.into(),
                    disposition.into(),
                    resolution_note.into(),
                    resolved_at_ms.into(),
                    timeline_json.into(),
                    resolved_at_ms.into(),
                    id.into(),
                    expected_updated_at_ms.into(),
                ],
            )
            .await
    }

    /// 某任务已落库的告警 ID 列表。
    ///
    /// 任务续存（停止后再执行）会新建会话：告警编号若从 1 重新开始，会与上一轮
    /// 告警同 ID，`upsert` 将覆盖已办结告警的证据与命中次数。会话启动时用本方法
    /// 取历史最大序号，让新告警从其后继续编号。
    pub async fn alert_ids_for_task(&self, task_id: &str) -> sqlx::Result<Vec<String>> {
        let rows = self
            .pool
            .fetch_all_as::<(String,)>("SELECT id FROM alerts WHERE task_id = ?", &[task_id.into()])
            .await?;
        Ok(rows.into_iter().map(|row| row.0).collect())
    }

    /// 分页查询，返回 `(总数, 当前页)`；结果按更新时间倒序、同时间按 ID 升序。
    pub async fn list(
        &self,
        status: Option<&str>,
        task_id: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> sqlx::Result<(i64, Vec<AlertRow>)> {
        self.list_filtered(status, task_id, None, limit, offset)
            .await
    }

    /// 带规则筛选的分页查询（`status` / `task_id` / `rule_id` 均可选）。
    pub async fn list_filtered(
        &self,
        status: Option<&str>,
        task_id: Option<&str>,
        rule_id: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> sqlx::Result<(i64, Vec<AlertRow>)> {
        self.list_filtered_scoped(status, task_id, rule_id, None, limit, offset)
            .await
    }

    /// 带数据范围的分页查询：按告警来源任务的属主/组织过滤，保证跨组织不可见。
    pub async fn list_filtered_scoped(
        &self,
        status: Option<&str>,
        task_id: Option<&str>,
        rule_id: Option<&str>,
        scope: Option<&AlertScope>,
        limit: i64,
        offset: i64,
    ) -> sqlx::Result<(i64, Vec<AlertRow>)> {
        let (where_sql, binds) = alert_where_sql(status, task_id, rule_id, scope);
        let from_sql = if scope.is_some() {
            " FROM alerts a JOIN tasks t ON t.id = a.task_id"
        } else {
            " FROM alerts a"
        };
        let list_sql = format!(
            "SELECT a.id, a.dedupe_key, a.rule_id, a.task_id, a.severity, a.status, \
             a.created_at_ms, a.updated_at_ms, a.escalation_level, a.hit_count, \
             a.evidence_json, a.acked_by, a.resolved_at_ms, a.disposition, \
             a.resolution_note, a.resolved_by, a.ack_at_ms, a.timeline_json{from_sql}{where_sql} \
             ORDER BY a.updated_at_ms DESC, a.id ASC LIMIT ? OFFSET ?"
        );
        let count_sql = format!("SELECT COUNT(*){from_sql}{where_sql}");

        let mut row_binds = binds.clone();
        row_binds.push(limit.into());
        row_binds.push(offset.into());

        let rows = self
            .pool
            .fetch_all_as::<AlertRow>(&list_sql, &row_binds)
            .await?;
        let total = self
            .pool
            .fetch_one_scalar::<i64>(&count_sql, &binds)
            .await?;
        Ok((total, rows))
    }

    /// 按状态统计告警数量（待处置/已认领/处置中/已解决），供告警中心顶部概览。
    pub async fn count_by_status(&self) -> sqlx::Result<Vec<(String, i64)>> {
        self.count_by_status_scoped(None).await
    }

    /// 带数据范围的按状态统计（概览卡片与列表使用同一可见范围）。
    pub async fn count_by_status_scoped(
        &self,
        scope: Option<&AlertScope>,
    ) -> sqlx::Result<Vec<(String, i64)>> {
        let from_sql = if scope.is_some() {
            " FROM alerts a JOIN tasks t ON t.id = a.task_id"
        } else {
            " FROM alerts a"
        };
        let (where_sql, binds) = alert_where_sql(None, None, None, scope);
        let sql = format!("SELECT a.status, COUNT(*){from_sql}{where_sql} GROUP BY a.status");
        self.pool.fetch_all_as::<(String, i64)>(&sql, &binds).await
    }

    /// 删除创建时间早于 `cutoff_ms` 的告警，返回删除行数。
    pub async fn purge_before(&self, cutoff_ms: i64) -> sqlx::Result<u64> {
        self.pool
            .execute(
                "DELETE FROM alerts WHERE created_at_ms < ?",
                &[cutoff_ms.into()],
            )
            .await
    }
}

fn alert_binds(alert: &AlertRecord) -> [BindValue; 13] {
    [
        alert.id.clone().into(),
        alert.dedupe_key.clone().into(),
        alert.rule_id.clone().into(),
        alert.task_id.clone().into(),
        alert.severity.clone().into(),
        alert.status.clone().into(),
        alert.created_at_ms.into(),
        alert.updated_at_ms.into(),
        alert.escalation_level.into(),
        alert.hit_count.into(),
        alert.evidence_json.clone().into(),
        alert.acked_by.clone().into(),
        alert.resolved_at_ms.into(),
    ]
}

#[derive(Debug, Clone, Default)]
pub struct RecordQuery {
    /// 起始时间（UTC epoch 毫秒）。
    pub start_time: Option<i64>,
    /// 结束时间（UTC epoch 毫秒）。
    pub end_time: Option<i64>,
    pub order_asc: bool,
    pub limit: i64,
    pub skip: i64,
}

#[derive(Debug, Clone, Default)]
pub struct EventQuery<'a> {
    pub event_type: Option<&'a str>,
    pub class_name: Option<&'a str>,
    /// 历史回放时刻（UTC epoch 毫秒）。给出时按“该时刻之前已出现、
    /// 且当时尚未离开”还原目标状态，忽略之后才发生的变化。
    pub at_time: Option<i64>,
    pub order_asc: bool,
    pub limit: i64,
    pub skip: i64,
}

#[derive(Clone)]
pub struct RecordRepository {
    pool: RepoPool,
}

/// 一条检测记录（批量写库用）。
///
/// 溯源字段带默认值：旧调用方/测试可以只填检测本体，落库时得到空字符串。
#[derive(Debug, Clone, Default)]
pub struct DetectionWrite {
    pub task_id: String,
    pub id: String,
    pub class_name: String,
    pub confidence: f32,
    pub bbox_json: String,
    /// 检测时间（UTC epoch 毫秒）。
    pub detected_at: i64,
    pub abs_ms: i64,
    pub media_pts_ms: i64,
    pub model_id: String,
    pub model_version: String,
    pub modality: String,
    pub backend: String,
    pub output_kind: String,
}

/// 一条跟踪事件（Enter / Leave / update）。
#[derive(Debug, Clone, Default)]
pub struct TrackWrite {
    pub task_id: String,
    pub id: String,
    pub track_id: i64,
    pub event_type: String,
    pub class_name: String,
    pub confidence: f64,
    pub bbox_json: String,
    /// 进入时间（UTC epoch 毫秒）。
    pub entered_at: i64,
    /// 离开时间（UTC epoch 毫秒）；仍在画面内为 `None`。
    pub left_at: Option<i64>,
    pub duration_ms: i64,
    pub avg_confidence: f64,
    pub update_count: i64,
    pub model_id: String,
    pub model_version: String,
    pub modality: String,
    pub backend: String,
    pub output_kind: String,
    /// 参与该目标的模型 id 列表（逗号分隔）。
    pub models: String,
}

impl RecordRepository {
    pub fn new(pool: SqlitePool) -> Self {
        Self {
            pool: RepoPool::Sqlite(pool),
        }
    }

    pub fn from_database(database: Database) -> Self {
        Self {
            pool: database.into_repo_pool(),
        }
    }

    /// 批量写检测记录与跟踪事件：单事务提交，保留引擎侧 512 条/30ms 的批策略。
    ///
    /// 单行失败不丢整批：检测记录是高吞吐遥测，一条坏行（磁盘瞬时错误、
    /// 主键/约束冲突）不应让同批最多 512 条正常记录一起回滚。这里逐条记录
    /// 失败并跳过，事务提交成功后返回首个错误，上层据此计数告警。
    /// PostgreSQL 分支用保存点实现同样的“坏行跳过”语义（PG 语句失败会中止事务）。
    pub async fn write_batch(
        &self,
        detections: &[DetectionWrite],
        tracks: &[TrackWrite],
    ) -> sqlx::Result<()> {
        let mut tx = self.pool.begin().await?;
        let mut first_err: Option<sqlx::Error> = None;

        for row in detections {
            let binds: [BindValue; 13] = [
                row.id.clone().into(),
                row.task_id.clone().into(),
                row.class_name.clone().into(),
                f64::from(row.confidence).into(),
                row.bbox_json.clone().into(),
                row.detected_at.into(),
                row.abs_ms.into(),
                row.media_pts_ms.into(),
                row.model_id.clone().into(),
                row.model_version.clone().into(),
                row.modality.clone().into(),
                row.backend.clone().into(),
                row.output_kind.clone().into(),
            ];
            if let Err(err) = crate::backend::write_row(
                &mut tx,
                "INSERT INTO detection_records (id, task_id, class_name, confidence, box, detected_at, abs_ms, media_pts_ms, model_id, model_version, modality, backend, output_kind) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                &binds,
            )
            .await
            {
                tracing::warn!(
                    task_id = %row.task_id,
                    record_id = %row.id,
                    error = %err,
                    "[DB] 检测记录写入失败，跳过该行"
                );
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }

        for row in tracks {
            if row.event_type == "leave" {
                // Leave 只更新 Enter 建立的那一行，保持“一目标一行”。
                let binds: [BindValue; 10] = [
                    row.event_type.clone().into(),
                    row.class_name.clone().into(),
                    row.confidence.into(),
                    row.bbox_json.clone().into(),
                    row.left_at.into(),
                    row.duration_ms.into(),
                    row.confidence.into(),
                    row.avg_confidence.into(),
                    row.update_count.into(),
                    row.id.clone().into(),
                ];
                match crate::backend::write_row(
                    &mut tx,
                    "UPDATE detection_events SET event_type = ?, class_name = ?, confidence = ?, box = ?, left_at = ?, duration_ms = ?, max_confidence = ?, avg_confidence = ?, update_count = ? WHERE id = ?",
                    &binds,
                )
                .await
                {
                    Ok(0) => tracing::warn!(
                        task_id = %row.task_id,
                        event_id = %row.id,
                        track_id = row.track_id,
                        "[DB] Leave 更新未命中，目标行不存在"
                    ),
                    Ok(_) => {}
                    Err(err) => {
                        tracing::warn!(
                            task_id = %row.task_id,
                            event_id = %row.id,
                            track_id = row.track_id,
                            error = %err,
                            "[DB] Leave 更新失败，跳过该行"
                        );
                        if first_err.is_none() {
                            first_err = Some(err);
                        }
                    }
                }
                continue;
            }
            if row.event_type == "update" {
                // 活跃目标的周期采样：只刷新统计与时长，保留 event_type=enter。
                let binds: [BindValue; 8] = [
                    row.class_name.clone().into(),
                    row.confidence.into(),
                    row.bbox_json.clone().into(),
                    row.duration_ms.into(),
                    row.confidence.into(),
                    row.avg_confidence.into(),
                    row.update_count.into(),
                    row.id.clone().into(),
                ];
                match crate::backend::write_row(
                    &mut tx,
                    "UPDATE detection_events SET class_name = ?, confidence = ?, box = ?, duration_ms = ?, max_confidence = ?, avg_confidence = ?, update_count = ? WHERE id = ?",
                    &binds,
                )
                .await
                {
                    Ok(0) => tracing::warn!(
                        task_id = %row.task_id,
                        event_id = %row.id,
                        track_id = row.track_id,
                        "[DB] Update 未命中，目标行不存在"
                    ),
                    Ok(_) => {}
                    Err(err) => {
                        tracing::warn!(
                            task_id = %row.task_id,
                            event_id = %row.id,
                            track_id = row.track_id,
                            error = %err,
                            "[DB] Update 失败，跳过该行"
                        );
                        if first_err.is_none() {
                            first_err = Some(err);
                        }
                    }
                }
                continue;
            }
            let binds: [BindValue; 19] = [
                row.id.clone().into(),
                row.task_id.clone().into(),
                row.track_id.into(),
                row.event_type.clone().into(),
                row.class_name.clone().into(),
                row.confidence.into(),
                row.bbox_json.clone().into(),
                row.entered_at.into(),
                row.left_at.into(),
                row.duration_ms.into(),
                row.confidence.into(),
                row.avg_confidence.into(),
                row.update_count.into(),
                row.model_id.clone().into(),
                row.model_version.clone().into(),
                row.modality.clone().into(),
                row.backend.clone().into(),
                row.output_kind.clone().into(),
                row.models.clone().into(),
            ];
            if let Err(err) = crate::backend::write_row(
                &mut tx,
                "INSERT INTO detection_events (id, task_id, track_id, event_type, class_name, confidence, box, entered_at, left_at, duration_ms, max_confidence, avg_confidence, update_count, model_id, model_version, modality, backend, output_kind, models) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                &binds,
            )
            .await
            {
                tracing::warn!(
                    task_id = %row.task_id,
                    event_id = %row.id,
                    track_id = row.track_id,
                    error = %err,
                    "[DB] 跟踪事件写入失败，跳过该行"
                );
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }

        tx.commit().await?;
        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(())
    }

    /// 按保留策略分批清理检测记录/事件，返回删除行数。
    pub async fn purge_task_data_before(&self, task_id: &str, cutoff: i64) -> sqlx::Result<u64> {
        let mut deleted = 0u64;
        for (table, column) in [
            ("detection_records", "detected_at"),
            ("detection_events", "entered_at"),
        ] {
            for _ in 0..20 {
                let sql = format!(
                    "DELETE FROM {table} WHERE id IN (SELECT id FROM {table} WHERE task_id = ? AND {column} IS NOT NULL AND {column} < ? LIMIT 5000)"
                );
                let affected = self
                    .pool
                    .execute(&sql, &[task_id.into(), cutoff.into()])
                    .await?;
                deleted += affected;
                if affected == 0 {
                    break;
                }
            }
        }
        Ok(deleted)
    }

    /// 查询优化与增量回收（SQLite 专属）。
    ///
    /// 两者都是显式 best-effort：`PRAGMA optimize` 只影响后续查询计划，
    /// `incremental_vacuum` 仅在启用 `auto_vacuum=INCREMENTAL` 的库上有效；
    /// 失败不影响数据正确性，也不该让保洁流程报错，因此这里吞错仅记录日志。
    /// PostgreSQL 由 autovacuum 维护，这里直接返回。
    pub async fn optimize(&self) {
        let Ok(pool) = self.pool.as_sqlite() else {
            return;
        };
        if let Err(err) = sqlx::query("PRAGMA optimize").execute(pool).await {
            tracing::debug!("[DB] PRAGMA optimize 失败（忽略）: {err}");
        }
        if let Err(err) = sqlx::query("PRAGMA incremental_vacuum(512)")
            .execute(pool)
            .await
        {
            tracing::debug!("[DB] PRAGMA incremental_vacuum 失败（忽略）: {err}");
        }
    }

    pub async fn recent_records(&self, task_id: &str, limit: i64) -> sqlx::Result<Vec<RecordRow>> {
        self.pool
            .fetch_all_as(
                "SELECT * FROM detection_records WHERE task_id = ? ORDER BY detected_at DESC LIMIT ?",
                &[task_id.into(), limit.into()],
            )
            .await
    }

    pub async fn records_between(
        &self,
        task_id: &str,
        start: i64,
        end: i64,
    ) -> sqlx::Result<Vec<RecordRow>> {
        self.pool
            .fetch_all_as(
                "SELECT * FROM detection_records WHERE task_id = ? AND detected_at >= ? AND detected_at <= ? ORDER BY detected_at ASC",
                &[task_id.into(), start.into(), end.into()],
            )
            .await
    }

    pub async fn records_page(
        &self,
        task_id: &str,
        query: &RecordQuery,
    ) -> sqlx::Result<Vec<RecordRow>> {
        let direction = if query.order_asc { "ASC" } else { "DESC" };
        let mut sql = String::from("SELECT * FROM detection_records WHERE task_id = ?");
        if query.start_time.is_some() {
            sql.push_str(" AND detected_at >= ?");
        }
        if query.end_time.is_some() {
            sql.push_str(" AND detected_at <= ?");
        }
        sql.push_str(&format!(
            " ORDER BY detected_at {direction} LIMIT ? OFFSET ?"
        ));

        let mut binds: Vec<BindValue> = vec![task_id.into()];
        if let Some(v) = query.start_time {
            binds.push(v.into());
        }
        if let Some(v) = query.end_time {
            binds.push(v.into());
        }
        binds.push(query.limit.into());
        binds.push(query.skip.into());
        self.pool.fetch_all_as(&sql, &binds).await
    }

    pub async fn events_page(
        &self,
        task_id: &str,
        query: &EventQuery<'_>,
    ) -> sqlx::Result<(i64, Vec<EventRow>)> {
        let direction = if query.order_asc { "ASC" } else { "DESC" };
        let mut sql = String::from("SELECT * FROM detection_events WHERE task_id = ?");
        let mut count_sql = String::from("SELECT COUNT(*) FROM detection_events WHERE task_id = ?");

        // 带 at_time 时不能用 event_type 过滤：一行在目标时刻可能还没结束
        // （库里最终是 leave），状态要按 left_at 与时刻比较来还原。
        let mut type_bind: Option<&str> = None;
        // at_time 在“进入”与“离开”两个条件里各绑定一次。
        let mut at_binds_needed = 0usize;
        if let Some(_at) = query.at_time {
            sql.push_str(" AND entered_at <= ?");
            count_sql.push_str(" AND entered_at <= ?");
            at_binds_needed = 1;
            match query.event_type {
                Some("enter") => {
                    sql.push_str(" AND (left_at IS NULL OR left_at > ?)");
                    count_sql.push_str(" AND (left_at IS NULL OR left_at > ?)");
                    at_binds_needed = 2;
                }
                Some("leave") => {
                    sql.push_str(" AND left_at IS NOT NULL AND left_at <= ?");
                    count_sql.push_str(" AND left_at IS NOT NULL AND left_at <= ?");
                    at_binds_needed = 2;
                }
                _ => {}
            }
        } else if let Some(event_type) = query.event_type {
            sql.push_str(" AND event_type = ?");
            count_sql.push_str(" AND event_type = ?");
            type_bind = Some(event_type);
        }
        if query.class_name.is_some() {
            sql.push_str(" AND class_name = ?");
            count_sql.push_str(" AND class_name = ?");
        }
        sql.push_str(&format!(
            " ORDER BY entered_at {direction} LIMIT ? OFFSET ?"
        ));

        let mut binds: Vec<BindValue> = vec![task_id.into()];
        let mut count_binds: Vec<BindValue> = vec![task_id.into()];
        if let Some(at) = query.at_time {
            for _ in 0..at_binds_needed {
                binds.push(at.into());
                count_binds.push(at.into());
            }
        }
        if let Some(v) = type_bind {
            binds.push(v.into());
            count_binds.push(v.into());
        }
        if let Some(v) = query.class_name {
            binds.push(v.into());
            count_binds.push(v.into());
        }
        binds.push(query.limit.into());
        binds.push(query.skip.into());

        let rows = self.pool.fetch_all_as::<EventRow>(&sql, &binds).await?;
        let total = self
            .pool
            .fetch_one_scalar::<i64>(&count_sql, &count_binds)
            .await
            .unwrap_or(0);
        Ok((total, rows))
    }

    /// 返回 (按类别聚合, 总目标数, 活跃目标数)。
    ///
    /// `at_time` 给出时按历史时刻还原：只统计该时刻已经出现的目标，
    /// 活跃目标额外要求该时刻尚未离开。
    pub async fn events_summary(
        &self,
        task_id: &str,
        at_time: Option<i64>,
    ) -> sqlx::Result<(Vec<(String, i64, i64, f64)>, i64, i64)> {
        // PostgreSQL 的 SUM(bigint) 返回 NUMERIC，需显式转回 BIGINT 才能映射 i64。
        let sum_cast = if self.pool.is_postgres() {
            "::BIGINT"
        } else {
            ""
        };
        let time_filter = if at_time.is_some() {
            " AND entered_at <= ?"
        } else {
            ""
        };
        let stats_sql = format!(
            "SELECT class_name, COUNT(*), COALESCE(SUM(duration_ms), 0){sum_cast}, COALESCE(SUM(avg_confidence), 0) FROM detection_events WHERE task_id = ?{time_filter} GROUP BY class_name"
        );
        let total_sql =
            format!("SELECT COUNT(*) FROM detection_events WHERE task_id = ?{time_filter}");
        let active_sql = if at_time.is_some() {
            format!(
                "SELECT COUNT(*) FROM detection_events WHERE task_id = ?{time_filter} AND (left_at IS NULL OR left_at > ?)"
            )
        } else {
            "SELECT COUNT(*) FROM detection_events WHERE task_id = ? AND event_type = 'enter'"
                .to_string()
        };

        let mut stats_binds: Vec<BindValue> = vec![task_id.into()];
        let mut total_binds: Vec<BindValue> = vec![task_id.into()];
        let mut active_binds: Vec<BindValue> = vec![task_id.into()];
        if let Some(at) = at_time {
            stats_binds.push(at.into());
            total_binds.push(at.into());
            active_binds.push(at.into());
        }
        if at_time.is_some() {
            active_binds.push(at_time.unwrap_or_default().into());
        }

        let rows = self
            .pool
            .fetch_all_as::<(String, i64, i64, f64)>(&stats_sql, &stats_binds)
            .await?;
        let total_targets = self
            .pool
            .fetch_one_scalar::<i64>(&total_sql, &total_binds)
            .await
            .unwrap_or(0);
        let active_targets = self
            .pool
            .fetch_one_scalar::<i64>(&active_sql, &active_binds)
            .await
            .unwrap_or(0);
        Ok((rows, total_targets, active_targets))
    }

    pub async fn result_detections(&self, task_id: &str) -> sqlx::Result<Option<(String, String)>> {
        self.pool
            .fetch_optional_as(
                "SELECT id, detections FROM results WHERE task_id = ?",
                &[task_id.into()],
            )
            .await
    }

    pub async fn delete_result(&self, task_id: &str) -> sqlx::Result<()> {
        self.pool
            .execute("DELETE FROM results WHERE task_id = ?", &[task_id.into()])
            .await?;
        Ok(())
    }

    pub async fn save_result(
        &self,
        task_id: &str,
        result_path: &str,
        detections_json: &str,
        created_at: i64,
    ) -> sqlx::Result<()> {
        let existing = self
            .pool
            .fetch_optional_scalar::<String>(
                "SELECT id FROM results WHERE task_id = ?",
                &[task_id.into()],
            )
            .await?;
        if let Some(id) = existing {
            self.pool
                .execute(
                    "UPDATE results SET result_path = ?, detections = ?, created_at = ? WHERE id = ?",
                    &[
                        result_path.into(),
                        detections_json.into(),
                        created_at.into(),
                        id.into(),
                    ],
                )
                .await?;
        } else {
            self.pool
                .execute(
                    "INSERT INTO results (id, task_id, result_path, detections, created_at) VALUES (?, ?, ?, ?, ?)",
                    &[
                        uuid::Uuid::new_v4().to_string().into(),
                        task_id.into(),
                        result_path.into(),
                        detections_json.into(),
                        created_at.into(),
                    ],
                )
                .await?;
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct UserRepository {
    pool: RepoPool,
}

impl UserRepository {
    pub fn new(pool: SqlitePool) -> Self {
        Self {
            pool: RepoPool::Sqlite(pool),
        }
    }

    pub fn from_database(database: Database) -> Self {
        Self {
            pool: database.into_repo_pool(),
        }
    }

    pub async fn find_by_username(&self, username: &str) -> sqlx::Result<Option<UserRow>> {
        self.pool
            .fetch_optional_as("SELECT * FROM users WHERE username = ?", &[username.into()])
            .await
    }

    pub async fn find_by_id(&self, id: &str) -> sqlx::Result<Option<UserRow>> {
        self.pool
            .fetch_optional_as("SELECT * FROM users WHERE id = ?", &[id.into()])
            .await
    }

    pub async fn insert(
        &self,
        id: &str,
        username: &str,
        password_hash: &str,
        created_at: i64,
    ) -> sqlx::Result<()> {
        self.pool
            .execute(
                "INSERT INTO users (id, username, password_hash, created_at) VALUES (?, ?, ?, ?)",
                &[
                    id.into(),
                    username.into(),
                    password_hash.into(),
                    created_at.into(),
                ],
            )
            .await?;
        Ok(())
    }

    /// 更新用户的组织归属与角色集合（逗号分隔角色代码）。
    ///
    /// 角色/组织都在同一行上，单条 UPDATE 完成；返回受影响行数为 0 时不报错，
    /// 由调用方按需判断用户是否存在。
    pub async fn update_access(
        &self,
        user_id: &str,
        org_id: &str,
        roles: &str,
    ) -> sqlx::Result<()> {
        self.pool
            .execute(
                "UPDATE users SET org_id = ?, roles = ? WHERE id = ?",
                &[org_id.into(), roles.into(), user_id.into()],
            )
            .await?;
        Ok(())
    }

    /// 分页列出用户（按创建时间升序），供组织/角色管理页使用。
    pub async fn list_users(&self, limit: i64, offset: i64) -> sqlx::Result<Vec<UserRow>> {
        self.pool
            .fetch_all_as(
                "SELECT * FROM users ORDER BY created_at ASC, id ASC LIMIT ? OFFSET ?",
                &[limit.into(), offset.into()],
            )
            .await
    }

    /// 用户总数；供首启管理员初始化判断“库是否为空”。
    pub async fn count_all(&self) -> sqlx::Result<i64> {
        self.pool
            .fetch_one_scalar("SELECT COUNT(*) FROM users", &[])
            .await
    }

    /// 是否还没有任何用户。语义等同于 `count_all() == 0`，单独暴露避免接口层写计数比较。
    pub async fn is_empty(&self) -> sqlx::Result<bool> {
        Ok(self.count_all().await? == 0)
    }
}

/// 系统内置的隐藏根组织：所有顶层组织默认挂载在它下面。
///
/// 它不在组织管理页展示，也不允许删除/修改；父组织留空时自动归到它之下，
/// 保证组织树始终有且只有一个根，避免“非空组织树必须恰好有一个根”的挂载错误。
pub const DEFAULT_ORG_ID: &str = "org_root";
/// 默认根组织的展示名（接口/审计里使用，组织页不展示）。
pub const DEFAULT_ORG_NAME: &str = "默认组织";

/// 组织树仓储：只做持久化，树的环校验/深度限制由服务端负责。
#[derive(Clone)]
pub struct OrgRepository {
    pool: RepoPool,
}

impl OrgRepository {
    pub fn new(pool: SqlitePool) -> Self {
        Self {
            pool: RepoPool::Sqlite(pool),
        }
    }

    pub fn from_database(database: Database) -> Self {
        Self {
            pool: database.into_repo_pool(),
        }
    }

    /// 全部组织节点，按 id 升序；调用方自行组装树。
    pub async fn list(&self) -> sqlx::Result<Vec<OrgRow>> {
        self.pool
            .fetch_all_as(
                "SELECT id, name, parent_id, tenant_id, created_at FROM organizations ORDER BY id ASC",
                &[],
            )
            .await
    }

    pub async fn get(&self, id: &str) -> sqlx::Result<Option<OrgRow>> {
        self.pool
            .fetch_optional_as(
                "SELECT id, name, parent_id, tenant_id, created_at FROM organizations WHERE id = ?",
                &[id.into()],
            )
            .await
    }

    /// 插入或整行覆盖；`created_at` 只在首次插入时写入，更新时保留原值。
    pub async fn upsert(&self, org: &OrgRow) -> sqlx::Result<()> {
        self.pool
            .execute(
                "INSERT INTO organizations (id, name, parent_id, tenant_id, created_at) \
                 VALUES (?, ?, ?, ?, ?) \
                 ON CONFLICT(id) DO UPDATE SET name = excluded.name, \
                 parent_id = excluded.parent_id, tenant_id = excluded.tenant_id",
                &[
                    org.id.clone().into(),
                    org.name.clone().into(),
                    org.parent_id.clone().into(),
                    org.tenant_id.clone().into(),
                    org.created_at.into(),
                ],
            )
            .await?;
        Ok(())
    }

    /// 删除组织；存在子节点时返回错误而不是静默失败。
    ///
    /// 返回 `Ok(false)` 表示节点不存在；有子节点时返回
    /// `sqlx::Error::Protocol`，调用方应先把子节点移走或拒绝操作。
    pub async fn delete(&self, id: &str) -> sqlx::Result<bool> {
        let children = self
            .pool
            .fetch_one_scalar::<i64>(
                "SELECT COUNT(*) FROM organizations WHERE parent_id = ?",
                &[id.into()],
            )
            .await?;
        if children > 0 {
            return Err(sqlx::Error::Protocol(
                "组织存在子节点，拒绝删除（请先移动或删除子节点）".to_string(),
            ));
        }
        let affected = self
            .pool
            .execute("DELETE FROM organizations WHERE id = ?", &[id.into()])
            .await?;
        Ok(affected > 0)
    }

    /// 仍归属该组织的用户数量（删除组织前的引用检查）。
    pub async fn count_users(&self, org_id: &str) -> sqlx::Result<i64> {
        self.pool
            .fetch_one_scalar(
                "SELECT COUNT(*) FROM users WHERE org_id = ?",
                &[org_id.into()],
            )
            .await
    }

    /// 仍归属该组织的任务数量（删除组织前的引用检查）。
    pub async fn count_tasks(&self, org_id: &str) -> sqlx::Result<i64> {
        self.pool
            .fetch_one_scalar(
                "SELECT COUNT(*) FROM tasks WHERE org_id = ?",
                &[org_id.into()],
            )
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use tempfile::TempDir;

    const NOW: i64 = 1_767_225_600_000;

    async fn temp_pool() -> (TempDir, SqlitePool) {
        let dir = tempfile::tempdir().expect("创建临时目录");
        let pool = db::init_pool(&dir.path().join("store.db"))
            .await
            .expect("初始化数据库");
        (dir, pool)
    }

    async fn seed_user(pool: &SqlitePool) {
        UserRepository::new(pool.clone())
            .insert("u1", "alice", "hash", NOW)
            .await
            .expect("创建用户");
    }

    async fn seed_model(pool: &SqlitePool, id: &str) {
        ModelRepository::new(pool.clone())
            .insert_model(&NewModel {
                id,
                user_id: "u1",
                name: id,
                input_types: "rgb",
                file_path: "models/x.onnx",
                description: "",
                label_config: None,
                class_names: "[\"fire\"]",
                created_at: NOW,
            })
            .await
            .expect("创建模型");
    }

    async fn seed_task(pool: &SqlitePool, id: &str) {
        TaskRepository::new(pool.clone())
            .insert_task(&NewTask {
                id,
                user_id: "u1",
                name: id,
                task_type: "stream",
                input_types: "rgb",
                source_type: "rtsp",
                description: "",
                detection_config: "{}",
                use_gpu: 0,
                org_id: "",
                tenant_id: "",
                created_at: NOW,
            })
            .await
            .expect("创建任务");
    }

    fn detection(id: &str) -> DetectionWrite {
        DetectionWrite {
            task_id: "t1".to_string(),
            id: id.to_string(),
            class_name: "fire".to_string(),
            confidence: 0.9,
            bbox_json: "[1,2,3,4]".to_string(),
            detected_at: NOW,
            abs_ms: 1_700_000_000_000,
            media_pts_ms: 0,
            model_id: "m1".to_string(),
            model_version: "3.0.0".to_string(),
            modality: "rgb".to_string(),
            backend: "in_process".to_string(),
            output_kind: "bbox".to_string(),
        }
    }

    fn track(id: &str, event_type: &str, left_at: Option<i64>) -> TrackWrite {
        TrackWrite {
            task_id: "t1".to_string(),
            id: id.to_string(),
            track_id: 1,
            event_type: event_type.to_string(),
            class_name: "fire".to_string(),
            confidence: 0.8,
            bbox_json: "[1,2,3,4]".to_string(),
            entered_at: NOW,
            left_at,
            duration_ms: 10,
            avg_confidence: 0.8,
            update_count: 1,
            model_id: "m1,m2".to_string(),
            model_version: "3.0.0".to_string(),
            modality: "rgbir".to_string(),
            backend: "in_process".to_string(),
            output_kind: "bbox".to_string(),
            models: "m1,m2".to_string(),
        }
    }

    #[tokio::test]
    async fn user_insert_and_lookup() {
        let (_dir, pool) = temp_pool().await;
        let repo = UserRepository::new(pool);

        repo.insert("u1", "alice", "hash", NOW)
            .await
            .expect("创建用户");
        let row = repo
            .find_by_username("alice")
            .await
            .expect("查询用户")
            .expect("用户存在");
        assert_eq!(row.id, "u1");
        assert!(repo.find_by_id("u1").await.expect("按 ID 查询").is_some());
        assert!(repo
            .find_by_id("missing")
            .await
            .expect("按 ID 查询")
            .is_none());
        // 用户名唯一约束必须仍然生效
        assert!(repo.insert("u2", "alice", "hash", NOW).await.is_err());
    }

    #[tokio::test]
    async fn task_creation_and_status_flow() {
        let (_dir, pool) = temp_pool().await;
        seed_user(&pool).await;
        seed_model(&pool, "m1").await;
        seed_task(&pool, "t1").await;
        let repo = TaskRepository::new(pool);

        assert_eq!(
            repo.find("t1").await.expect("查询任务").unwrap().status,
            "creating"
        );

        repo.begin_stream_session("t1", NOW, NOW)
            .await
            .expect("开始会话");
        assert_eq!(
            repo.find("t1").await.expect("查询任务").unwrap().status,
            "initializing"
        );

        repo.mark_stream_running("t1", NOW, NOW)
            .await
            .expect("标记运行");
        let running = repo.find("t1").await.expect("查询任务").unwrap();
        assert_eq!(running.status, "running");
        assert_eq!(running.session_count, 1);
        assert_eq!(running.has_history, 1);

        repo.stop_stream("t1", NOW).await.expect("停止任务");
        let stopped = repo.find("t1").await.expect("查询任务").unwrap();
        assert_eq!(stopped.status, "pending");
        assert!(stopped.session_start_time.is_none());

        // 续存：上一轮运行时长必须累计进 cumulative_running_seconds，否则续执行后
        // 实时进度条只显示新会话几秒、切历史却变成历史总时长（两套时间基准）。
        repo.begin_stream_session("t1", NOW, NOW)
            .await
            .expect("再次开始会话");
        repo.mark_stream_running("t1", NOW, NOW)
            .await
            .expect("再次运行");
        repo.stop_stream("t1", NOW + 5_500)
            .await
            .expect("第二次停止");
        let stopped = repo.find("t1").await.expect("查询任务").unwrap();
        assert!(
            (stopped.cumulative_running_seconds - 5.5).abs() < 0.01,
            "应累计本轮 5.5 秒，实际={}",
            stopped.cumulative_running_seconds
        );
        assert!(stopped.first_session_start_time.is_some());
    }

    #[tokio::test]
    async fn primary_model_is_lowest_order_binding() {
        let (_dir, pool) = temp_pool().await;
        seed_user(&pool).await;
        seed_model(&pool, "ma").await;
        seed_model(&pool, "mb").await;
        seed_task(&pool, "t1").await;
        let repo = TaskRepository::new(pool.clone());
        // 故意先插入 order_index=1 的模型，确认主模型按顺序而不是插入先后。
        repo.insert_task_model("tm2", "t1", "mb", 1.0, "{}", "[]", 1, NOW)
            .await
            .expect("绑定模型 B");
        repo.insert_task_model("tm1", "t1", "ma", 1.0, "{}", "[]", 0, NOW)
            .await
            .expect("绑定模型 A");

        assert_eq!(
            repo.primary_model_id("t1").await.expect("主模型 id"),
            Some("ma".to_string())
        );
        assert_eq!(
            repo.primary_model_name("t1").await.expect("主模型名"),
            Some("ma".to_string())
        );

        // 无绑定任务返回空值而不是报错。
        seed_task(&pool, "t2").await;
        assert!(repo.primary_model_id("t2").await.expect("空绑定").is_none());
        assert!(repo
            .primary_model_name("t2")
            .await
            .expect("空绑定")
            .is_none());

        // 列表的 model_id 过滤必须走 junction。
        let (total, rows) = repo
            .list_tasks(
                "u1",
                &TaskFilter {
                    model_id: Some("mb".to_string()),
                    ..Default::default()
                },
                0,
                10,
            )
            .await
            .expect("按模型过滤");
        assert_eq!(total, 1);
        assert_eq!(rows[0].id, "t1");
    }

    #[tokio::test]
    async fn model_delete_guard_covers_task_models() {
        let (_dir, pool) = temp_pool().await;
        seed_user(&pool).await;
        seed_model(&pool, "ma").await;
        seed_model(&pool, "mb").await;
        // 任务主模型是 ma，但多模型绑定同时含 ma、mb。
        seed_task(&pool, "t1").await;
        let task_repo = TaskRepository::new(pool.clone());
        task_repo
            .insert_task_model("tm1", "t1", "ma", 1.0, "{}", "[]", 0, NOW)
            .await
            .expect("绑定模型 A");
        task_repo
            .insert_task_model("tm2", "t1", "mb", 1.0, "{}", "[]", 1, NOW)
            .await
            .expect("绑定模型 B");

        let models = ModelRepository::new(pool);
        assert_eq!(
            models
                .tasks_referencing_model("mb")
                .await
                .expect("查询模型 B"),
            vec!["t1".to_string()],
            "task_models 中的第 2 个模型也必须阻止删除"
        );
        assert!(models
            .tasks_referencing_model("ma")
            .await
            .expect("查询模型 A")
            .contains(&"t1".to_string()));
        assert!(models
            .tasks_referencing_model("mc")
            .await
            .expect("查询未使用模型")
            .is_empty());
    }

    #[tokio::test]
    async fn write_batch_persists_detections_and_track_events() {
        let (_dir, pool) = temp_pool().await;
        seed_user(&pool).await;
        seed_model(&pool, "m1").await;
        seed_task(&pool, "t1").await;
        let repo = RecordRepository::new(pool);

        repo.write_batch(&[detection("r1")], &[track("e1", "enter", None)])
            .await
            .expect("批量写入");
        assert_eq!(
            repo.recent_records("t1", 10).await.expect("查询记录").len(),
            1
        );

        // Leave 走 UPDATE 同一行（一目标一行），不能另插新行。
        repo.write_batch(&[], &[track("e1", "leave", Some(NOW))])
            .await
            .expect("写入 Leave");
        let (total, events) = repo
            .events_page(
                "t1",
                &EventQuery {
                    limit: 10,
                    ..Default::default()
                },
            )
            .await
            .expect("查询事件");
        assert_eq!(total, 1);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_type, "leave");

        let (_, total_targets, active_targets) =
            repo.events_summary("t1", None).await.expect("事件汇总");
        assert_eq!(total_targets, 1);
        assert_eq!(active_targets, 0, "已离开的目标不再活跃");
    }

    #[tokio::test]
    async fn provenance_fields_are_persisted() {
        let (_dir, pool) = temp_pool().await;
        seed_user(&pool).await;
        seed_model(&pool, "m1").await;
        seed_task(&pool, "t1").await;
        let repo = RecordRepository::new(pool);

        repo.write_batch(&[detection("r1")], &[track("e1", "enter", None)])
            .await
            .expect("批量写入");

        let records = repo
            .records_page(
                "t1",
                &RecordQuery {
                    limit: 10,
                    ..Default::default()
                },
            )
            .await
            .expect("查询记录");
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].model_id, "m1");
        assert_eq!(records[0].model_version, "3.0.0");
        assert_eq!(records[0].modality, "rgb");
        assert_eq!(records[0].backend, "in_process");
        assert_eq!(records[0].output_kind, "bbox");

        let (_, events) = repo
            .events_page(
                "t1",
                &EventQuery {
                    limit: 10,
                    ..Default::default()
                },
            )
            .await
            .expect("查询事件");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].model_id, "m1,m2");
        assert_eq!(events[0].model_version, "3.0.0");
        assert_eq!(events[0].modality, "rgbir");
        assert_eq!(events[0].backend, "in_process");
        assert_eq!(events[0].output_kind, "bbox");
        assert_eq!(events[0].models, "m1,m2");
    }

    #[tokio::test]
    async fn write_batch_reports_error_but_commits_valid_rows() {
        let (_dir, pool) = temp_pool().await;
        seed_user(&pool).await;
        seed_model(&pool, "m1").await;
        seed_task(&pool, "t1").await;
        let repo = RecordRepository::new(pool);

        // 同一主键写两次触发 UNIQUE 冲突；其后的正常行仍应提交。
        let duplicate = detection("dup");
        let result = repo
            .write_batch(&[duplicate.clone(), duplicate, detection("good")], &[])
            .await;
        assert!(result.is_err(), "重复主键必须向上返回错误");
        assert_eq!(
            repo.recent_records("t1", 10).await.expect("查询记录").len(),
            2,
            "冲突行被跳过，其余行仍提交"
        );
    }

    #[tokio::test]
    async fn save_result_upserts_single_row() {
        let (_dir, pool) = temp_pool().await;
        seed_user(&pool).await;
        seed_model(&pool, "m1").await;
        seed_task(&pool, "t1").await;
        let repo = RecordRepository::new(pool.clone());

        repo.save_result("t1", "a.json", "[]", NOW)
            .await
            .expect("首次写结果");
        repo.save_result("t1", "b.json", "[{\"x\":1}]", NOW)
            .await
            .expect("覆盖写结果");

        let (_, detections) = repo
            .result_detections("t1")
            .await
            .expect("查询结果")
            .expect("结果存在");
        assert!(detections.contains("\"x\""));
        let (count, path): (i64, String) =
            sqlx::query_as("SELECT COUNT(*), MAX(result_path) FROM results WHERE task_id = ?")
                .bind("t1")
                .fetch_one(&pool)
                .await
                .expect("统计结果行");
        assert_eq!(count, 1, "同一任务只保留一行结果");
        assert_eq!(path, "b.json");
    }

    #[tokio::test]
    async fn config_version_bumps_atomically() {
        let (_dir, pool) = temp_pool().await;
        seed_user(&pool).await;
        seed_task(&pool, "t1").await;
        let repo = TaskRepository::new(pool);

        assert_eq!(repo.config_version("t1").await.expect("初始版本"), 0);
        assert_eq!(repo.bump_config_version("t1").await.expect("自增"), 1);
        assert_eq!(repo.bump_config_version("t1").await.expect("自增"), 2);
        assert_eq!(repo.config_version("t1").await.expect("读取版本"), 2);
        // 不存在的任务返回 0，热加载 watcher 据此安静退出。
        assert_eq!(repo.config_version("missing").await.expect("缺失任务"), 0);
    }

    #[tokio::test]
    async fn replace_task_models_swaps_bindings() {
        let (_dir, pool) = temp_pool().await;
        seed_user(&pool).await;
        seed_model(&pool, "ma").await;
        seed_model(&pool, "mb").await;
        seed_task(&pool, "t1").await;
        let repo = TaskRepository::new(pool);
        repo.insert_task_model("tm1", "t1", "ma", 1.0, "{}", "[]", 0, NOW)
            .await
            .expect("绑定模型 A");
        repo.insert_task_model("tm2", "t1", "mb", 1.0, "{}", "[]", 1, NOW)
            .await
            .expect("绑定模型 B");

        repo.replace_task_models(
            "t1",
            &[TaskModelEntry {
                model_id: "mb",
                weight: 0.7,
                per_class_thresholds: "{\"0\":0.8}",
                enabled_classes: "[\"0\"]",
                order_index: 0,
            }],
        )
        .await
        .expect("替换绑定");

        let rows = repo.task_models("t1").await.expect("读取绑定");
        assert_eq!(rows.len(), 1, "旧绑定必须被整体删除");
        assert_eq!(rows[0].model_id, "mb");
        assert_eq!(rows[0].weight, 0.7);
        assert_eq!(rows[0].per_class_thresholds, "{\"0\":0.8}");
        assert_eq!(rows[0].enabled_classes, "[\"0\"]");
        assert_eq!(rows[0].order_index, 0);
        assert_eq!(
            repo.primary_model_id("t1").await.expect("主模型"),
            Some("mb".to_string())
        );
    }

    #[tokio::test]
    async fn detection_config_updates_while_running() {
        let (_dir, pool) = temp_pool().await;
        seed_user(&pool).await;
        seed_model(&pool, "m1").await;
        seed_task(&pool, "t1").await;
        let repo = TaskRepository::new(pool.clone());
        repo.mark_file_running("t1", NOW).await.expect("标记运行");

        repo.update_detection_config("t1", "{\"global_threshold\":0.7}", NOW)
            .await
            .expect("运行中更新配置");

        let row = repo.find("t1").await.expect("查询").expect("任务存在");
        assert_eq!(row.status, "running", "热更不得改变任务状态");
        assert!(row.detection_config.contains("0.7"));
    }

    #[tokio::test]
    async fn from_database_sqlite_matches_new() {
        let (_dir, pool) = temp_pool().await;
        seed_user(&pool).await;
        seed_model(&pool, "m1").await;
        seed_task(&pool, "t1").await;
        let repo = TaskRepository::from_database(Database::Sqlite(pool));
        assert_eq!(
            repo.find("t1").await.expect("查询任务").unwrap().status,
            "creating"
        );
        assert_eq!(repo.count_active().await.expect("活跃数"), 0);
    }

    fn rule_record<'a>(id: &'a str, name: &'a str, enabled: bool, json: &'a str) -> RuleRecord<'a> {
        RuleRecord {
            id,
            name,
            enabled,
            config_json: json,
        }
    }

    fn alert_record(id: &str, status: &str, task_id: &str, updated_at_ms: i64) -> AlertRecord {
        AlertRecord {
            id: id.to_string(),
            dedupe_key: format!("r1|{task_id}|fire"),
            rule_id: "r1".to_string(),
            task_id: task_id.to_string(),
            severity: "warning".to_string(),
            status: status.to_string(),
            created_at_ms: updated_at_ms,
            updated_at_ms,
            escalation_level: 0,
            hit_count: 1,
            evidence_json: "[\"track=1 class=fire\"]".to_string(),
            acked_by: String::new(),
            resolved_at_ms: 0,
        }
    }

    #[tokio::test]
    async fn rule_crud_and_enabled_filter() {
        let (_dir, pool) = temp_pool().await;
        let repo = RuleRepository::new(pool);

        repo.upsert(&rule_record("r1", "火焰", true, r#"{"id":"r1"}"#))
            .await
            .expect("写入规则 r1");
        repo.upsert(&rule_record("r2", "烟雾", false, r#"{"id":"r2"}"#))
            .await
            .expect("写入规则 r2");

        let all = repo.list(false).await.expect("列出全部规则");
        assert_eq!(all.len(), 2);
        let enabled = repo.list(true).await.expect("列出启用规则");
        assert_eq!(enabled.len(), 1);
        assert_eq!(enabled[0].id, "r1");
        assert_eq!(enabled[0].enabled, 1);

        // 覆盖更新：名称与开关生效，created_at 保留首值。
        let created_at = repo.get("r1").await.expect("读取规则").unwrap().created_at;
        repo.upsert(&rule_record("r1", "火焰-新", false, r#"{"id":"r1","v":2}"#))
            .await
            .expect("覆盖规则 r1");
        let updated = repo.get("r1").await.expect("读取规则").unwrap();
        assert_eq!(updated.name, "火焰-新");
        assert_eq!(updated.enabled, 0);
        assert_eq!(updated.created_at, created_at, "created_at 不应被覆盖");
        assert!(updated.config_json.contains("\"v\":2"));
        assert!(repo.list(true).await.expect("启用规则").is_empty());

        assert_eq!(repo.delete("r1").await.expect("删除规则"), 1);
        assert_eq!(repo.delete("r1").await.expect("重复删除"), 0);
        assert!(repo.get("r1").await.expect("读取已删除规则").is_none());
    }

    #[tokio::test]
    async fn alert_crud_filters_pagination_and_purge() {
        let (_dir, pool) = temp_pool().await;
        let repo = AlertRepository::new(pool);

        repo.insert(&alert_record("a1", "new", "t1", 1_000))
            .await
            .expect("写入告警 a1");
        // 主键冲突必须报错，避免调用方误用 insert 做去重覆盖。
        assert!(repo
            .insert(&alert_record("a1", "new", "t1", 2_000))
            .await
            .is_err());

        let mut a2 = alert_record("a2", "acked", "t2", 2_000);
        a2.acked_by = "alice".into();
        repo.insert(&a2).await.expect("写入告警 a2");
        repo.insert(&alert_record("a3", "resolved", "t1", 3_000))
            .await
            .expect("写入告警 a3");

        // 按任务 + 状态过滤，分页总数不受 limit 影响。
        let (total, rows) = repo
            .list(None, Some("t1"), 10, 0)
            .await
            .expect("按任务过滤");
        assert_eq!(total, 2);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].id, "a3", "按更新时间倒序");
        let (total, rows) = repo
            .list(Some("new"), None, 10, 0)
            .await
            .expect("按状态过滤");
        assert_eq!(total, 1);
        assert_eq!(rows[0].id, "a1");

        let (total, page) = repo.list(None, None, 1, 1).await.expect("分页");
        assert_eq!(total, 3);
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].id, "a2");

        // 状态流转。
        let (_, read) = repo
            .list(Some("acked"), None, 10, 0)
            .await
            .expect("读取已认领");
        assert_eq!(read[0].acked_by, "alice");
        assert_eq!(
            repo.update_status("a1", "investigating", "bob", 0, 1_500)
                .await
                .expect("更新状态"),
            1
        );
        let a1 = repo.get("a1").await.expect("读取 a1").unwrap();
        assert_eq!(a1.status, "investigating");
        assert_eq!(a1.acked_by, "bob");
        assert_eq!(a1.resolved_at_ms, 0);
        assert_eq!(
            repo.update_status("missing", "acked", "", 0, 0)
                .await
                .expect("更新缺失告警"),
            0
        );

        // upsert 覆盖：hit_count 与证据随合并更新。
        let mut merged = alert_record("a1", "new", "t1", 5_000);
        merged.hit_count = 4;
        merged.evidence_json = "[\"track=1\",\"track=2\"]".into();
        repo.upsert(&merged).await.expect("覆盖告警 a1");
        let a1 = repo.get("a1").await.expect("读取 a1").unwrap();
        assert_eq!(a1.hit_count, 4);
        assert_eq!(a1.created_at_ms, 1_000, "created_at 不应被覆盖");
        assert!(a1.evidence_json.contains("track=2"));

        // 清理：只删创建时间早于截止点的行。
        assert_eq!(repo.purge_before(2_500).await.expect("清理告警"), 2);
        let (total, _) = repo.list(None, None, 10, 0).await.expect("清理后查询");
        assert_eq!(total, 1);
        assert!(repo.get("a3").await.expect("读取 a3").is_some());
    }

    #[tokio::test]
    async fn user_defaults_and_access_update() {
        let (_dir, pool) = temp_pool().await;
        let repo = UserRepository::new(pool);
        repo.insert("u1", "alice", "hash", NOW)
            .await
            .expect("创建用户");
        let row = repo
            .find_by_id("u1")
            .await
            .expect("查询")
            .expect("用户存在");
        assert_eq!(row.org_id, "", "新用户默认无组织");
        assert_eq!(row.roles, "system_admin", "旧库/新用户默认不锁死");

        repo.update_access("u1", "org-1", "system_admin,auditor")
            .await
            .expect("更新组织与角色");
        let row = repo
            .find_by_id("u1")
            .await
            .expect("查询")
            .expect("用户存在");
        assert_eq!(row.org_id, "org-1");
        assert_eq!(row.roles, "system_admin,auditor");

        repo.insert("u2", "bob", "hash", 1_767_312_000_000)
            .await
            .expect("创建用户");
        let all = repo.list_users(10, 0).await.expect("列出用户");
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].id, "u1", "按创建时间升序");
        let page = repo.list_users(1, 1).await.expect("分页列出用户");
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].id, "u2");
    }

    #[tokio::test]
    async fn org_crud_and_delete_protection() {
        let (_dir, pool) = temp_pool().await;
        let repo = OrgRepository::new(pool);
        let org = |id: &str, name: &str, parent: &str, created: i64| OrgRow {
            id: id.to_string(),
            name: name.to_string(),
            parent_id: parent.to_string(),
            tenant_id: String::new(),
            created_at: created,
        };
        repo.upsert(&org("root", "总部", "", NOW))
            .await
            .expect("写入根组织");
        repo.upsert(&org("child", "分部", "root", NOW))
            .await
            .expect("写入子组织");

        let all = repo.list().await.expect("列出组织");
        // 迁移 v12 预置了隐藏根组织 `org_root`，另有 root 与 child 两个业务组织。
        assert_eq!(all.len(), 3);
        assert!(all.iter().any(|row| row.id == DEFAULT_ORG_ID));
        let ids: Vec<&str> = all.iter().map(|row| row.id.as_str()).collect();
        let mut sorted = ids.clone();
        sorted.sort_unstable();
        assert_eq!(ids, sorted, "按 id 升序返回");
        assert_eq!(
            repo.get("root").await.expect("读取组织").unwrap().name,
            "总部"
        );
        assert!(repo.get("missing").await.expect("读取缺失").is_none());
        // 删除前的引用计数：默认无引用。
        assert_eq!(repo.count_users("root").await.expect("统计成员"), 0);
        assert_eq!(repo.count_tasks("root").await.expect("统计任务"), 0);

        // 覆盖更新名称，created_at 保留首值。
        repo.upsert(&org("root", "总部-新", "", NOW + 86_400_000))
            .await
            .expect("更新根组织");
        let root = repo.get("root").await.expect("读取根组织").unwrap();
        assert_eq!(root.name, "总部-新");
        assert_eq!(root.created_at, NOW, "created_at 不应被覆盖");

        // 有子节点时拒绝删除。
        assert!(repo.delete("root").await.is_err(), "存在子节点必须报错");
        assert!(repo.delete("child").await.expect("删除子组织"));
        assert!(!repo.delete("child").await.expect("重复删除返回 false"));
        assert!(repo.delete("root").await.expect("子节点移除后可删除"));
    }

    async fn seed_task_with_org(pool: &SqlitePool, id: &str, org_id: &str) {
        TaskRepository::new(pool.clone())
            .insert_task(&NewTask {
                id,
                user_id: "u1",
                name: id,
                task_type: "stream",
                input_types: "rgb",
                source_type: "rtsp",
                description: "",
                detection_config: "{}",
                use_gpu: 0,
                org_id,
                tenant_id: "tenant-1",
                created_at: NOW,
            })
            .await
            .expect("创建任务");
    }

    #[tokio::test]
    async fn task_filter_org_ids_narrows_listing() {
        let (_dir, pool) = temp_pool().await;
        seed_user(&pool).await;
        seed_task_with_org(&pool, "t1", "o1").await;
        seed_task_with_org(&pool, "t2", "o2").await;
        seed_task_with_org(&pool, "t3", "").await;
        let repo = TaskRepository::new(pool);

        let ids = |rows: Vec<TaskRow>| {
            let mut ids: Vec<String> = rows.into_iter().map(|row| row.id).collect();
            ids.sort();
            ids
        };

        let (total, rows) = repo
            .list_tasks("u1", &TaskFilter::default(), 0, 10)
            .await
            .expect("不限制组织");
        assert_eq!(total, 3);
        assert_eq!(ids(rows), vec!["t1", "t2", "t3"]);

        let (total, rows) = repo
            .list_tasks(
                "u1",
                &TaskFilter {
                    org_ids: Some(vec!["o1".to_string()]),
                    ..Default::default()
                },
                0,
                10,
            )
            .await
            .expect("单组织过滤");
        assert_eq!(total, 1);
        assert_eq!(ids(rows), vec!["t1"]);

        let (total, rows) = repo
            .list_tasks(
                "u1",
                &TaskFilter {
                    org_ids: Some(vec!["o1".to_string(), "o2".to_string()]),
                    ..Default::default()
                },
                0,
                10,
            )
            .await
            .expect("多组织过滤");
        assert_eq!(total, 2);
        assert_eq!(ids(rows), vec!["t1", "t2"]);

        let (total, rows) = repo
            .list_tasks(
                "u1",
                &TaskFilter {
                    org_ids: Some(Vec::new()),
                    ..Default::default()
                },
                0,
                10,
            )
            .await
            .expect("空组织过滤");
        assert_eq!(total, 1);
        assert_eq!(ids(rows), vec!["t3"]);

        // insert_task 的 org/tenant 必须落库。
        let row = repo.find("t1").await.expect("查询").expect("任务存在");
        assert_eq!(row.org_id, "o1");
        assert_eq!(row.tenant_id, "tenant-1");
    }

    #[tokio::test]
    async fn claim_session_cas_semantics() {
        let (_dir, pool) = temp_pool().await;
        seed_user(&pool).await;
        seed_task(&pool, "t1").await;
        let repo = TaskRepository::new(pool);

        assert!(repo.session_owner("t1").await.expect("读取归属").is_none());
        assert!(repo
            .claim_session("t1", "worker-a", "s1")
            .await
            .expect("首次抢占"));
        assert_eq!(
            repo.session_owner("t1").await.expect("读取归属"),
            Some("worker-a".to_string())
        );

        // 他人抢占失败，不改变持有者。
        assert!(!repo
            .claim_session("t1", "worker-b", "s2")
            .await
            .expect("他人抢占"));
        assert_eq!(
            repo.session_owner("t1").await.expect("读取归属"),
            Some("worker-a".to_string())
        );

        // 同一 owner 重复抢占成功（续存重入）。
        assert!(repo
            .claim_session("t1", "worker-a", "s1b")
            .await
            .expect("同主重入"));
        let row = repo.find("t1").await.expect("查询").expect("任务存在");
        assert_eq!(row.session_id, "s1b");

        // 非持有者释放无效。
        repo.release_session("t1", "worker-b")
            .await
            .expect("他人释放");
        assert_eq!(
            repo.session_owner("t1").await.expect("读取归属"),
            Some("worker-a".to_string())
        );
        repo.release_session("t1", "worker-a")
            .await
            .expect("持有者释放");
        assert!(repo.session_owner("t1").await.expect("读取归属").is_none());
        assert!(repo
            .claim_session("t1", "worker-b", "s2")
            .await
            .expect("释放后可重新抢占"));
    }

    #[tokio::test]
    async fn reset_for_redispatch_clears_dead_session_and_accumulates_runtime() {
        let (_dir, pool) = temp_pool().await;
        seed_user(&pool).await;
        seed_task(&pool, "t1").await;
        let repo = TaskRepository::new(pool);

        // 旧节点启动并持有会话，60 秒后失联。
        let started = NOW - 60_000;
        assert!(repo
            .claim_session("t1", "dead-worker", "s1")
            .await
            .expect("抢占会话"));
        repo.mark_stream_running("t1", started, started)
            .await
            .expect("置运行");

        assert!(repo.reset_for_redispatch("t1", NOW).await.expect("重置"));
        let row = repo.find("t1").await.expect("查询").expect("任务存在");
        assert_eq!(row.status, "pending");
        assert_eq!(row.session_start_time, None);
        assert!(row.session_owner.is_empty(), "死节点归属必须清空");
        assert!(row.session_id.is_empty());
        assert!(
            (row.cumulative_running_seconds - 60.0).abs() < 0.01,
            "本次运行时长应累加: {}",
            row.cumulative_running_seconds
        );

        // 已回到 pending 的任务不需要重置；缺失任务也不报错。
        assert!(!repo
            .reset_for_redispatch("t1", NOW + 1_000)
            .await
            .expect("再次重置"));
        assert!(!repo
            .reset_for_redispatch("missing", NOW)
            .await
            .expect("缺失任务"));
    }

    #[tokio::test]
    async fn claim_session_missing_task_is_safe() {
        let (_dir, pool) = temp_pool().await;
        let repo = TaskRepository::new(pool);
        assert!(!repo
            .claim_session("missing", "worker", "s1")
            .await
            .expect("抢占缺失任务"));
        assert!(repo
            .session_owner("missing")
            .await
            .expect("读取缺失任务归属")
            .is_none());
        repo.release_session("missing", "worker")
            .await
            .expect("释放缺失任务不报错");
    }

    #[tokio::test]
    async fn org_filter_combines_with_status() {
        let (_dir, pool) = temp_pool().await;
        seed_user(&pool).await;
        seed_task_with_org(&pool, "t1", "o1").await;
        seed_task_with_org(&pool, "t2", "o2").await;
        let repo = TaskRepository::new(pool);
        repo.mark_file_running("t1", NOW).await.expect("标记运行");

        let filter = TaskFilter {
            status: Some("running".to_string()),
            org_ids: Some(vec!["o1".to_string()]),
            ..Default::default()
        };
        let (total, rows) = repo
            .list_tasks("u1", &filter, 0, 10)
            .await
            .expect("组合过滤");
        assert_eq!(total, 1);
        assert_eq!(rows[0].id, "t1");

        let empty = TaskFilter {
            status: Some("completed".to_string()),
            org_ids: Some(vec!["o1".to_string()]),
            ..Default::default()
        };
        let (total, _) = repo.list_tasks("u1", &empty, 0, 10).await.expect("无命中");
        assert_eq!(total, 0);
    }
}
