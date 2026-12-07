//! 任务仓储：集中任务/模型 SQL，避免路由与引擎各自拼接。
//!
//! 覆盖任务读写主路径；检测记录/事件的批量写入仍在引擎侧（有独立批量策略）。

use sqlx::SqlitePool;

use crate::models::{EventRow, ModelRow, RecordRow, TaskModelRow, TaskRow, UserRow};
use fg_domain::time::{fmt_db, now_beijing};

/// 任务列表筛选条件；字段与前端查询参数一一对应。
#[derive(Debug, Clone, Default)]
pub struct TaskFilter {
    pub status: Option<String>,
    pub search: Option<String>,
    pub task_type: Option<String>,
    pub model_id: Option<String>,
    pub description: Option<String>,
    pub date_from: Option<String>,
    pub date_to: Option<String>,
}

/// 新任务写入参数；字段与 `tasks` 表一一对应。
///
/// 模型绑定不再写 `tasks.model_id`（P-B11 已删除该列），由调用方随后写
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
    pub created_at: &'a str,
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
    pub created_at: &'a str,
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
    pool: SqlitePool,
}

impl TaskRepository {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    pub async fn find(&self, task_id: &str) -> sqlx::Result<Option<TaskRow>> {
        sqlx::query_as::<_, TaskRow>("SELECT * FROM tasks WHERE id = ?")
            .bind(task_id)
            .fetch_optional(&self.pool)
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
        if !clauses.is_empty() {
            let suffix = format!(" AND {}", clauses.join(" AND "));
            sql.push_str(&suffix);
            count_sql.push_str(&suffix);
        }
        sql.push_str(" ORDER BY created_at DESC LIMIT ? OFFSET ?");

        let mut query = sqlx::query_as::<_, TaskRow>(&sql).bind(user_id);
        let mut count_query = sqlx::query_as::<_, (i64,)>(&count_sql).bind(user_id);
        if let Some(v) = &filter.status {
            query = query.bind(v);
            count_query = count_query.bind(v);
        }
        if let Some(v) = &filter.search {
            let like = format!("%{v}%");
            query = query.bind(like.clone());
            count_query = count_query.bind(like);
        }
        if let Some(v) = &filter.task_type {
            query = query.bind(v);
            count_query = count_query.bind(v);
        }
        if let Some(v) = &filter.model_id {
            query = query.bind(v);
            count_query = count_query.bind(v);
        }
        if let Some(v) = &filter.description {
            let like = format!("%{v}%");
            query = query.bind(like.clone());
            count_query = count_query.bind(like);
        }
        if let Some(v) = &filter.date_from {
            query = query.bind(v);
            count_query = count_query.bind(v);
        }
        if let Some(v) = &filter.date_to {
            query = query.bind(v);
            count_query = count_query.bind(v);
        }
        let rows = query.bind(limit).bind(skip).fetch_all(&self.pool).await?;
        let total = count_query.fetch_one(&self.pool).await?.0;
        Ok((total, rows))
    }

    pub async fn model(&self, model_id: &str) -> sqlx::Result<Option<ModelRow>> {
        sqlx::query_as::<_, ModelRow>("SELECT * FROM detection_models WHERE id = ?")
            .bind(model_id)
            .fetch_optional(&self.pool)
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
        Ok(
            sqlx::query_as::<_, (String,)>("SELECT name FROM detection_models WHERE id = ?")
                .bind(model_id)
                .fetch_optional(&self.pool)
                .await?
                .map(|row| row.0),
        )
    }

    pub async fn task_models(&self, task_id: &str) -> sqlx::Result<Vec<TaskModelRow>> {
        sqlx::query_as::<_, TaskModelRow>(
            "SELECT * FROM task_models WHERE task_id = ? ORDER BY order_index ASC",
        )
        .bind(task_id)
        .fetch_all(&self.pool)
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
        sqlx::query_scalar(
            "SELECT model_id FROM task_models WHERE task_id = ? ORDER BY order_index ASC LIMIT 1",
        )
        .bind(task_id)
        .fetch_optional(&self.pool)
        .await
    }

    /// 主模型名称；无绑定或模型已被删除时返回 `None`（调用方输出空名而不是报错）。
    pub async fn primary_model_name(&self, task_id: &str) -> sqlx::Result<Option<String>> {
        sqlx::query_scalar(
            "SELECT m.name FROM task_models tm JOIN detection_models m ON m.id = tm.model_id \
             WHERE tm.task_id = ? ORDER BY tm.order_index ASC LIMIT 1",
        )
        .bind(task_id)
        .fetch_optional(&self.pool)
        .await
    }

    /// 运行中/初始化中/排队中的任务数；进程退出逻辑用它决定是否继续守护。
    pub async fn count_active(&self) -> sqlx::Result<i64> {
        let (count,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM tasks WHERE status IN ('running','initializing','queued')",
        )
        .fetch_one(&self.pool)
        .await?;
        Ok(count)
    }

    /// 续存时从历史最大 track_id 之后继续编号，避免新旧会话 ID 冲突。
    pub async fn max_track_id(&self, task_id: &str) -> sqlx::Result<i64> {
        sqlx::query_scalar(
            "SELECT COALESCE(MAX(track_id), 0) FROM detection_events WHERE task_id = ?",
        )
        .bind(task_id)
        .fetch_one(&self.pool)
        .await
    }

    pub async fn owner_id(&self, task_id: &str) -> sqlx::Result<Option<String>> {
        sqlx::query_scalar("SELECT user_id FROM tasks WHERE id = ?")
            .bind(task_id)
            .fetch_optional(&self.pool)
            .await
    }

    pub async fn status_meta(
        &self,
        task_id: &str,
    ) -> sqlx::Result<Option<(String, f64, Option<String>)>> {
        sqlx::query_as(
            "SELECT status, cumulative_running_seconds, session_start_time FROM tasks WHERE id = ?",
        )
        .bind(task_id)
        .fetch_optional(&self.pool)
        .await
    }

    pub async fn list_retentions(&self) -> sqlx::Result<Vec<(String, String)>> {
        sqlx::query_as("SELECT id, detection_config FROM tasks")
            .fetch_all(&self.pool)
            .await
    }

    pub async fn insert_task(&self, task: &NewTask<'_>) -> sqlx::Result<()> {
        sqlx::query(
            "INSERT INTO tasks (id, user_id, name, task_type, input_types, source_path, source_type, description, status, progress, error_msg, detection_config, use_gpu, has_history, cumulative_running_seconds, session_count, created_at, updated_at) VALUES (?, ?, ?, ?, ?, '', ?, ?, 'creating', 0, '', ?, ?, 0, 0.0, 0, ?, ?)",
        )
        .bind(task.id)
        .bind(task.user_id)
        .bind(task.name)
        .bind(task.task_type)
        .bind(task.input_types)
        .bind(task.source_type)
        .bind(task.description)
        .bind(task.detection_config)
        .bind(task.use_gpu)
        .bind(task.created_at)
        .bind(task.created_at)
        .execute(&self.pool)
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
        created_at: &str,
    ) -> sqlx::Result<()> {
        sqlx::query(
            "INSERT INTO task_models (id, task_id, model_id, weight, per_class_thresholds, enabled_classes, order_index, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id)
        .bind(task_id)
        .bind(model_id)
        .bind(weight)
        .bind(per_class_thresholds)
        .bind(enabled_classes)
        .bind(order_index)
        .bind(created_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn update_source(
        &self,
        task_id: &str,
        source_path: &str,
        updated_at: &str,
    ) -> sqlx::Result<()> {
        sqlx::query(
            "UPDATE tasks SET source_path = ?, status = 'pending', updated_at = ? WHERE id = ?",
        )
        .bind(source_path)
        .bind(updated_at)
        .bind(task_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn update_name_desc(
        &self,
        task_id: &str,
        name: &str,
        description: &str,
        updated_at: &str,
    ) -> sqlx::Result<()> {
        sqlx::query("UPDATE tasks SET name = ?, description = ?, updated_at = ? WHERE id = ?")
            .bind(name)
            .bind(description)
            .bind(updated_at)
            .bind(task_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// 更新检测配置；不限任务状态（运行中允许热更），调用方负责版本自增与审计。
    pub async fn update_detection_config(
        &self,
        task_id: &str,
        detection_config: &str,
        updated_at: &str,
    ) -> sqlx::Result<()> {
        sqlx::query("UPDATE tasks SET detection_config = ?, updated_at = ? WHERE id = ?")
            .bind(detection_config)
            .bind(updated_at)
            .bind(task_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// 当前配置版本；任务不存在时返回 0，让热加载 watcher 安静退出而不是报错刷屏。
    pub async fn config_version(&self, task_id: &str) -> sqlx::Result<i64> {
        Ok(
            sqlx::query_scalar::<_, i64>("SELECT config_version FROM tasks WHERE id = ?")
                .bind(task_id)
                .fetch_optional(&self.pool)
                .await?
                .unwrap_or(0),
        )
    }

    /// 原子自增配置版本并返回新值。
    ///
    /// UPDATE 已持有 SQLite 写锁，后续 SELECT 在同一事务里读到的一定是新值；
    /// 并发变更不会互相覆盖成同一个版本号。
    pub async fn bump_config_version(&self, task_id: &str) -> sqlx::Result<i64> {
        let now = fmt_db(now_beijing());
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "UPDATE tasks SET config_version = config_version + 1, updated_at = ? WHERE id = ?",
        )
        .bind(&now)
        .bind(task_id)
        .execute(&mut *tx)
        .await?;
        let version = sqlx::query_scalar::<_, i64>("SELECT config_version FROM tasks WHERE id = ?")
            .bind(task_id)
            .fetch_one(&mut *tx)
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
        let created_at = fmt_db(now_beijing());
        let mut tx = self.pool.begin().await?;
        sqlx::query("DELETE FROM task_models WHERE task_id = ?")
            .bind(task_id)
            .execute(&mut *tx)
            .await?;
        for entry in entries {
            sqlx::query(
                "INSERT INTO task_models (id, task_id, model_id, weight, per_class_thresholds, enabled_classes, order_index, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(uuid::Uuid::new_v4().to_string())
            .bind(task_id)
            .bind(entry.model_id)
            .bind(entry.weight)
            .bind(entry.per_class_thresholds)
            .bind(entry.enabled_classes)
            .bind(entry.order_index)
            .bind(&created_at)
            .execute(&mut *tx)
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
            sqlx::query(sql).bind(task_id).execute(&mut *tx).await?;
        }
        tx.commit().await
    }

    pub async fn begin_stream_session(
        &self,
        task_id: &str,
        session_start_time: &str,
        updated_at: &str,
    ) -> sqlx::Result<()> {
        sqlx::query("UPDATE tasks SET status = 'initializing', error_msg = '', session_start_time = ?, first_session_start_time = COALESCE(first_session_start_time, ?), updated_at = ? WHERE id = ?")
            .bind(session_start_time)
            .bind(session_start_time)
            .bind(updated_at)
            .bind(task_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn mark_stream_running(
        &self,
        task_id: &str,
        session_start_time: &str,
        updated_at: &str,
    ) -> sqlx::Result<()> {
        sqlx::query("UPDATE tasks SET status = 'running', session_start_time = ?, session_count = session_count + 1, has_history = 1, updated_at = ? WHERE id = ?")
            .bind(session_start_time)
            .bind(updated_at)
            .bind(task_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn mark_stream_exception(
        &self,
        task_id: &str,
        message: &str,
        updated_at: &str,
    ) -> sqlx::Result<()> {
        sqlx::query(
            "UPDATE tasks SET status = 'exception', error_msg = ?, updated_at = ? WHERE id = ?",
        )
        .bind(message)
        .bind(updated_at)
        .bind(task_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn queue_file_task(&self, task_id: &str, updated_at: &str) -> sqlx::Result<()> {
        sqlx::query("UPDATE tasks SET status = 'queued', updated_at = ? WHERE id = ?")
            .bind(updated_at)
            .bind(task_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn mark_file_running(&self, task_id: &str, updated_at: &str) -> sqlx::Result<()> {
        sqlx::query("UPDATE tasks SET status = 'running', updated_at = ? WHERE id = ?")
            .bind(updated_at)
            .bind(task_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn mark_file_failed(
        &self,
        task_id: &str,
        message: &str,
        updated_at: &str,
    ) -> sqlx::Result<()> {
        sqlx::query(
            "UPDATE tasks SET status = 'failed', error_msg = ?, updated_at = ? WHERE id = ?",
        )
        .bind(message)
        .bind(updated_at)
        .bind(task_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// 状态守卫：停止后 pause 已把状态改回 pending，不能再写运行期状态。
    pub async fn mark_file_failed_guarded(
        &self,
        task_id: &str,
        message: &str,
        updated_at: &str,
    ) -> sqlx::Result<()> {
        sqlx::query("UPDATE tasks SET status = 'failed', error_msg = ?, updated_at = ? WHERE id = ? AND status IN ('running','initializing')")
            .bind(message)
            .bind(updated_at)
            .bind(task_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// 写结果与置完成之间可能被停止；返回 0 表示已被回退。
    pub async fn mark_file_completed(
        &self,
        task_id: &str,
        updated_at: &str,
        resolution: Option<(i64, i64)>,
    ) -> sqlx::Result<u64> {
        Ok(sqlx::query(
            "UPDATE tasks SET status = 'completed', progress = 100, updated_at = ?, resolution_width = COALESCE(?, resolution_width), resolution_height = COALESCE(?, resolution_height) WHERE id = ? AND status IN ('running','initializing')",
        )
        .bind(updated_at)
        .bind(resolution.map(|r| r.0))
        .bind(resolution.map(|r| r.1))
        .bind(task_id)
        .execute(&self.pool)
        .await?
        .rows_affected())
    }

    pub async fn update_file_progress(
        &self,
        task_id: &str,
        progress: i64,
        updated_at: &str,
    ) -> sqlx::Result<()> {
        sqlx::query(
            "UPDATE tasks SET progress = ?, updated_at = ? WHERE id = ? AND status IN ('running','initializing')",
        )
        .bind(progress)
        .bind(updated_at)
        .bind(task_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn stop_stream(&self, task_id: &str, updated_at: &str) -> sqlx::Result<()> {
        sqlx::query(
            "UPDATE tasks SET status = 'pending', session_start_time = NULL, updated_at = ? WHERE id = ?",
        )
        .bind(updated_at)
        .bind(task_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn stop_file_task(&self, task_id: &str, updated_at: &str) -> sqlx::Result<()> {
        sqlx::query(
            "UPDATE tasks SET status = 'pending', progress = 0, error_msg = '', session_start_time = NULL, updated_at = ? WHERE id = ?",
        )
        .bind(updated_at)
        .bind(task_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

#[derive(Clone)]
pub struct ModelRepository {
    pool: SqlitePool,
}

impl ModelRepository {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    pub async fn model(&self, model_id: &str) -> sqlx::Result<Option<ModelRow>> {
        sqlx::query_as::<_, ModelRow>("SELECT * FROM detection_models WHERE id = ?")
            .bind(model_id)
            .fetch_optional(&self.pool)
            .await
    }

    pub async fn list_models(
        &self,
        user_id: &str,
        skip: i64,
        limit: i64,
    ) -> sqlx::Result<(i64, Vec<ModelRow>)> {
        let items = sqlx::query_as::<_, ModelRow>(
            "SELECT * FROM detection_models WHERE user_id = ? ORDER BY created_at DESC LIMIT ? OFFSET ?",
        )
        .bind(user_id)
        .bind(limit)
        .bind(skip)
        .fetch_all(&self.pool)
        .await?;
        let total: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM detection_models WHERE user_id = ?")
                .bind(user_id)
                .fetch_one(&self.pool)
                .await?;
        Ok((total, items))
    }

    pub async fn insert_model(&self, model: &NewModel<'_>) -> sqlx::Result<()> {
        sqlx::query(
            "INSERT INTO detection_models (id, user_id, name, format, input_types, file_path, description, status, label_config, default_threshold, class_names, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(model.id)
        .bind(model.user_id)
        .bind(model.name)
        .bind("onnx")
        .bind(model.input_types)
        .bind(model.file_path)
        .bind(model.description)
        .bind("completed")
        .bind(model.label_config)
        .bind(0.25f64)
        .bind(model.class_names)
        .bind(model.created_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn update_model(
        &self,
        model_id: &str,
        name: &str,
        description: &str,
        label_config: Option<&str>,
    ) -> sqlx::Result<()> {
        sqlx::query(
            "UPDATE detection_models SET name = ?, description = ?, label_config = ? WHERE id = ?",
        )
        .bind(name)
        .bind(description)
        .bind(label_config)
        .bind(model_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn delete_model(&self, model_id: &str) -> sqlx::Result<()> {
        sqlx::query("DELETE FROM detection_models WHERE id = ?")
            .bind(model_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// 模型删除守卫：任务的模型绑定只在 `task_models`（`tasks.model_id`
    /// 已由 P-B11 删除）。多模型任务的第 2..N 个模型同样会命中。
    pub async fn tasks_referencing_model(&self, model_id: &str) -> sqlx::Result<Vec<String>> {
        let rows = sqlx::query_as::<_, (String,)>(
            "SELECT DISTINCT task_id FROM task_models WHERE model_id = ?",
        )
        .bind(model_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|row| row.0).collect())
    }
}

#[derive(Debug, Clone, Default)]
pub struct RecordQuery<'a> {
    pub start_time: Option<&'a str>,
    pub end_time: Option<&'a str>,
    pub order_asc: bool,
    pub limit: i64,
    pub skip: i64,
}

#[derive(Debug, Clone, Default)]
pub struct EventQuery<'a> {
    pub event_type: Option<&'a str>,
    pub class_name: Option<&'a str>,
    /// 历史回放时刻（数据库时间格式）。给出时按“该时刻之前已出现、
    /// 且当时尚未离开”还原目标状态，忽略之后才发生的变化。
    pub at_time: Option<&'a str>,
    pub order_asc: bool,
    pub limit: i64,
    pub skip: i64,
}

#[derive(Clone)]
pub struct RecordRepository {
    pool: SqlitePool,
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
    pub detected_at: String,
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
    pub entered_at: String,
    pub left_at: Option<String>,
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
        Self { pool }
    }

    /// 批量写检测记录与跟踪事件：单事务提交，保留引擎侧 512 条/30ms 的批策略。
    ///
    /// 单行失败不丢整批：检测记录是高吞吐遥测，一条坏行（磁盘瞬时错误、
    /// 主键/约束冲突）不应让同批最多 512 条正常记录一起回滚。这里逐条记录
    /// 失败并跳过，事务提交成功后返回首个错误，上层据此计数告警。
    pub async fn write_batch(
        &self,
        detections: &[DetectionWrite],
        tracks: &[TrackWrite],
    ) -> sqlx::Result<()> {
        let mut tx = self.pool.begin().await?;
        let mut first_err: Option<sqlx::Error> = None;

        for row in detections {
            if let Err(err) = sqlx::query(
                "INSERT INTO detection_records (id, task_id, class_name, confidence, box, detected_at, abs_ms, media_pts_ms, model_id, model_version, modality, backend, output_kind) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(&row.id)
            .bind(&row.task_id)
            .bind(&row.class_name)
            .bind(row.confidence as f64)
            .bind(&row.bbox_json)
            .bind(&row.detected_at)
            .bind(row.abs_ms)
            .bind(row.media_pts_ms)
            .bind(&row.model_id)
            .bind(&row.model_version)
            .bind(&row.modality)
            .bind(&row.backend)
            .bind(&row.output_kind)
            .execute(&mut *tx)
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
                match sqlx::query(
                    "UPDATE detection_events SET event_type = ?, class_name = ?, confidence = ?, box = ?, left_at = ?, duration_ms = ?, max_confidence = ?, avg_confidence = ?, update_count = ? WHERE id = ?",
                )
                .bind(&row.event_type)
                .bind(&row.class_name)
                .bind(row.confidence)
                .bind(&row.bbox_json)
                .bind(&row.left_at)
                .bind(row.duration_ms)
                .bind(row.confidence)
                .bind(row.avg_confidence)
                .bind(row.update_count)
                .bind(&row.id)
                .execute(&mut *tx)
                .await
                {
                    Ok(outcome) if outcome.rows_affected() == 0 => tracing::warn!(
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
                match sqlx::query(
                    "UPDATE detection_events SET class_name = ?, confidence = ?, box = ?, duration_ms = ?, max_confidence = ?, avg_confidence = ?, update_count = ? WHERE id = ?",
                )
                .bind(&row.class_name)
                .bind(row.confidence)
                .bind(&row.bbox_json)
                .bind(row.duration_ms)
                .bind(row.confidence)
                .bind(row.avg_confidence)
                .bind(row.update_count)
                .bind(&row.id)
                .execute(&mut *tx)
                .await
                {
                    Ok(outcome) if outcome.rows_affected() == 0 => tracing::warn!(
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
            if let Err(err) = sqlx::query(
                "INSERT INTO detection_events (id, task_id, track_id, event_type, class_name, confidence, box, entered_at, left_at, duration_ms, max_confidence, avg_confidence, update_count, model_id, model_version, modality, backend, output_kind, models) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(&row.id)
            .bind(&row.task_id)
            .bind(row.track_id)
            .bind(&row.event_type)
            .bind(&row.class_name)
            .bind(row.confidence)
            .bind(&row.bbox_json)
            .bind(&row.entered_at)
            .bind(&row.left_at)
            .bind(row.duration_ms)
            .bind(row.confidence)
            .bind(row.avg_confidence)
            .bind(row.update_count)
            .bind(&row.model_id)
            .bind(&row.model_version)
            .bind(&row.modality)
            .bind(&row.backend)
            .bind(&row.output_kind)
            .bind(&row.models)
            .execute(&mut *tx)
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
    pub async fn purge_task_data_before(&self, task_id: &str, cutoff: &str) -> sqlx::Result<u64> {
        let mut deleted = 0u64;
        for (table, column) in [
            ("detection_records", "detected_at"),
            ("detection_events", "entered_at"),
        ] {
            for _ in 0..20 {
                let sql = format!(
                    "DELETE FROM {table} WHERE id IN (SELECT id FROM {table} WHERE task_id = ? AND {column} IS NOT NULL AND {column} < ? LIMIT 5000)"
                );
                let result = sqlx::query(&sql)
                    .bind(task_id)
                    .bind(cutoff)
                    .execute(&self.pool)
                    .await?;
                let affected = result.rows_affected();
                deleted += affected;
                if affected == 0 {
                    break;
                }
            }
        }
        Ok(deleted)
    }

    /// 查询优化与增量回收。
    ///
    /// 两者都是显式 best-effort：`PRAGMA optimize` 只影响后续查询计划，
    /// `incremental_vacuum` 仅在启用 `auto_vacuum=INCREMENTAL` 的库上有效；
    /// 失败不影响数据正确性，也不该让保洁流程报错，因此这里吞错仅记录日志。
    pub async fn optimize(&self) {
        if let Err(err) = sqlx::query("PRAGMA optimize").execute(&self.pool).await {
            tracing::debug!("[DB] PRAGMA optimize 失败（忽略）: {err}");
        }
        if let Err(err) = sqlx::query("PRAGMA incremental_vacuum(512)")
            .execute(&self.pool)
            .await
        {
            tracing::debug!("[DB] PRAGMA incremental_vacuum 失败（忽略）: {err}");
        }
    }

    pub async fn recent_records(&self, task_id: &str, limit: i64) -> sqlx::Result<Vec<RecordRow>> {
        sqlx::query_as::<_, RecordRow>(
            "SELECT * FROM detection_records WHERE task_id = ? ORDER BY detected_at DESC LIMIT ?",
        )
        .bind(task_id)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
    }

    pub async fn records_between(
        &self,
        task_id: &str,
        start: &str,
        end: &str,
    ) -> sqlx::Result<Vec<RecordRow>> {
        sqlx::query_as::<_, RecordRow>(
            "SELECT * FROM detection_records WHERE task_id = ? AND detected_at >= ? AND detected_at <= ? ORDER BY detected_at ASC",
        )
        .bind(task_id)
        .bind(start)
        .bind(end)
        .fetch_all(&self.pool)
        .await
    }

    pub async fn records_page(
        &self,
        task_id: &str,
        query: &RecordQuery<'_>,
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

        let mut q = sqlx::query_as::<_, RecordRow>(&sql).bind(task_id);
        if let Some(v) = query.start_time {
            q = q.bind(v.replace('T', " "));
        }
        if let Some(v) = query.end_time {
            q = q.bind(v.replace('T', " "));
        }
        q.bind(query.limit)
            .bind(query.skip)
            .fetch_all(&self.pool)
            .await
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
        if let Some(at) = query.at_time {
            sql.push_str(" AND entered_at <= ?");
            count_sql.push_str(" AND entered_at <= ?");
            match query.event_type {
                Some("enter") => {
                    sql.push_str(" AND (left_at IS NULL OR left_at > ?)");
                    count_sql.push_str(" AND (left_at IS NULL OR left_at > ?)");
                    type_bind = Some(at);
                }
                Some("leave") => {
                    sql.push_str(" AND left_at IS NOT NULL AND left_at <= ?");
                    count_sql.push_str(" AND left_at IS NOT NULL AND left_at <= ?");
                    type_bind = Some(at);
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

        let mut q = sqlx::query_as::<_, EventRow>(&sql).bind(task_id);
        let mut count_q = sqlx::query_scalar::<_, i64>(&count_sql).bind(task_id);
        if let Some(at) = query.at_time {
            q = q.bind(at);
            count_q = count_q.bind(at);
        }
        if let Some(v) = type_bind {
            q = q.bind(v);
            count_q = count_q.bind(v);
        }
        if let Some(v) = query.class_name {
            q = q.bind(v);
            count_q = count_q.bind(v);
        }
        let rows = q
            .bind(query.limit)
            .bind(query.skip)
            .fetch_all(&self.pool)
            .await?;
        let total = count_q.fetch_one(&self.pool).await.unwrap_or(0);
        Ok((total, rows))
    }

    /// 返回 (按类别聚合, 总目标数, 活跃目标数)。
    ///
    /// `at_time` 给出时按历史时刻还原：只统计该时刻已经出现的目标，
    /// 活跃目标额外要求该时刻尚未离开。
    pub async fn events_summary(
        &self,
        task_id: &str,
        at_time: Option<&str>,
    ) -> sqlx::Result<(Vec<(String, i64, i64, f64)>, i64, i64)> {
        let time_filter = if at_time.is_some() {
            " AND entered_at <= ?"
        } else {
            ""
        };
        let stats_sql = format!(
            "SELECT class_name, COUNT(*), COALESCE(SUM(duration_ms), 0), COALESCE(SUM(avg_confidence), 0) FROM detection_events WHERE task_id = ?{time_filter} GROUP BY class_name"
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

        let mut stats_q = sqlx::query_as::<_, (String, i64, i64, f64)>(&stats_sql).bind(task_id);
        let mut total_q = sqlx::query_scalar::<_, i64>(&total_sql).bind(task_id);
        let mut active_q = sqlx::query_scalar::<_, i64>(&active_sql).bind(task_id);
        if let Some(at) = at_time {
            stats_q = stats_q.bind(at);
            total_q = total_q.bind(at);
            active_q = active_q.bind(at);
        }
        if at_time.is_some() {
            active_q = active_q.bind(at_time);
        }

        let rows = stats_q.fetch_all(&self.pool).await?;
        let total_targets = total_q.fetch_one(&self.pool).await.unwrap_or(0);
        let active_targets = active_q.fetch_one(&self.pool).await.unwrap_or(0);
        Ok((rows, total_targets, active_targets))
    }

    pub async fn result_detections(&self, task_id: &str) -> sqlx::Result<Option<(String, String)>> {
        sqlx::query_as("SELECT id, detections FROM results WHERE task_id = ?")
            .bind(task_id)
            .fetch_optional(&self.pool)
            .await
    }

    pub async fn delete_result(&self, task_id: &str) -> sqlx::Result<()> {
        sqlx::query("DELETE FROM results WHERE task_id = ?")
            .bind(task_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn save_result(
        &self,
        task_id: &str,
        result_path: &str,
        detections_json: &str,
        created_at: &str,
    ) -> sqlx::Result<()> {
        let existing: Option<(String,)> =
            sqlx::query_as("SELECT id FROM results WHERE task_id = ?")
                .bind(task_id)
                .fetch_optional(&self.pool)
                .await?;
        if let Some((id,)) = existing {
            sqlx::query(
                "UPDATE results SET result_path = ?, detections = ?, created_at = ? WHERE id = ?",
            )
            .bind(result_path)
            .bind(detections_json)
            .bind(created_at)
            .bind(id)
            .execute(&self.pool)
            .await?;
        } else {
            sqlx::query("INSERT INTO results (id, task_id, result_path, detections, created_at) VALUES (?, ?, ?, ?, ?)")
                .bind(uuid::Uuid::new_v4().to_string())
                .bind(task_id)
                .bind(result_path)
                .bind(detections_json)
                .bind(created_at)
                .execute(&self.pool)
                .await?;
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct UserRepository {
    pool: SqlitePool,
}

impl UserRepository {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    pub async fn find_by_username(&self, username: &str) -> sqlx::Result<Option<UserRow>> {
        sqlx::query_as::<_, UserRow>("SELECT * FROM users WHERE username = ?")
            .bind(username)
            .fetch_optional(&self.pool)
            .await
    }

    pub async fn find_by_id(&self, id: &str) -> sqlx::Result<Option<UserRow>> {
        sqlx::query_as::<_, UserRow>("SELECT * FROM users WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
    }

    pub async fn insert(
        &self,
        id: &str,
        username: &str,
        password_hash: &str,
        created_at: &str,
    ) -> sqlx::Result<()> {
        sqlx::query(
            "INSERT INTO users (id, username, password_hash, created_at) VALUES (?, ?, ?, ?)",
        )
        .bind(id)
        .bind(username)
        .bind(password_hash)
        .bind(created_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// 用户总数；供首启管理员初始化判断“库是否为空”。
    pub async fn count_all(&self) -> sqlx::Result<i64> {
        sqlx::query_scalar("SELECT COUNT(*) FROM users")
            .fetch_one(&self.pool)
            .await
    }

    /// 是否还没有任何用户。语义等同于 `count_all() == 0`，单独暴露避免接口层写计数比较。
    pub async fn is_empty(&self) -> sqlx::Result<bool> {
        Ok(self.count_all().await? == 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use tempfile::TempDir;

    const NOW: &str = "2026-01-01 08:00:00";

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
            detected_at: NOW.to_string(),
            abs_ms: 1_700_000_000_000,
            media_pts_ms: 0,
            model_id: "m1".to_string(),
            model_version: "3.0.0".to_string(),
            modality: "rgb".to_string(),
            backend: "in_process".to_string(),
            output_kind: "bbox".to_string(),
        }
    }

    fn track(id: &str, event_type: &str, left_at: Option<&str>) -> TrackWrite {
        TrackWrite {
            task_id: "t1".to_string(),
            id: id.to_string(),
            track_id: 1,
            event_type: event_type.to_string(),
            class_name: "fire".to_string(),
            confidence: 0.8,
            bbox_json: "[1,2,3,4]".to_string(),
            entered_at: NOW.to_string(),
            left_at: left_at.map(str::to_string),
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
}
