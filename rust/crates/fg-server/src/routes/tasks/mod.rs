//! 任务接口：列表/详情与共享辅助；创建见 `create`，生命周期见 `lifecycle`。

mod create;
mod lifecycle;

use axum::extract::{Path, Query, State};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::auth::AuthUser;
use crate::error::{ApiError, ApiResult};
use fg_app::state::AppState;
use fg_domain::time::{fmt_iso, ms_to_iso, naive_to_epoch_ms, parse_dt};
use fg_store::models::{RecordRow, TaskRow};
use fg_store::repo::TaskRepository;

pub use create::create;
pub use lifecycle::{
    delete, execute, snapshot, stop, update, update_detection_config, update_models,
};

/// 计划构建错误到接口错误的映射：未绑定模型 400、模型不存在 404、其余 500。
impl From<fg_app::plans::PlanError> for ApiError {
    fn from(err: fg_app::plans::PlanError) -> Self {
        use fg_app::plans::PlanError;
        match err {
            PlanError::NoModels => ApiError::bad_request("任务未绑定模型，无法执行"),
            PlanError::ModelNotFound(id) => ApiError::not_found(format!("Model {id} not found")),
            PlanError::Db(db) => {
                tracing::error!("数据库错误: {db}");
                ApiError::internal("数据库操作失败")
            }
        }
    }
}

fn task_to_json(
    state: &AppState,
    row: &TaskRow,
    model_id: &str,
    model_name: Option<String>,
    task_models: Vec<Value>,
) -> Value {
    let _ = state;
    json!({
        "id": row.id,
        "name": row.name,
        "task_type": row.task_type,
        "input_types": serde_json::from_str::<Value>(&row.input_types).unwrap_or(json!([])),
        // 兼容字段：tasks 表已不存 model_id，这里取 task_models 中 order_index 最小的主模型；
        // 无绑定时输出空字符串而不是 null，前端按原逻辑判断。
        "model_id": model_id,
        "model_name": model_name,
        "task_models": if task_models.is_empty() { Value::Null } else { Value::Array(task_models) },
        "source_type": row.source_type,
        "source_path": row.source_path,
        "description": row.description,
        "status": row.status,
        "progress": row.progress,
        "error_msg": row.error_msg,
        "detection_config": if row.detection_config.trim().is_empty() { Value::Null } else { serde_json::from_str(&row.detection_config).unwrap_or(Value::Null) },
        "has_history": row.has_history != 0,
        "cumulative_running_seconds": row.cumulative_running_seconds,
        "session_start_time": row.session_start_time.as_deref().and_then(parse_dt).map(fmt_iso),
        "first_session_start_time": row.first_session_start_time.as_deref().and_then(parse_dt).map(fmt_iso),
        "session_count": row.session_count,
        // 配置版本：热变更每次自增，前端与审计可据此确认引擎已加载最新配置。
        "config_version": row.config_version,
        "resolution_width": row.resolution_width,
        "resolution_height": row.resolution_height,
        "created_at": row.created_at.as_deref().and_then(parse_dt).map(fmt_iso).unwrap_or_default(),
        "updated_at": row.updated_at.as_deref().and_then(parse_dt).map(fmt_iso).unwrap_or_default(),
    })
}

pub(crate) async fn load_task(
    state: &AppState,
    task_id: &str,
    user_id: &str,
) -> ApiResult<TaskRow> {
    TaskRepository::new(state.pool.clone())
        .find_owned(task_id, user_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Task not found"))
}

async fn task_models_json(state: &AppState, task_id: &str) -> Vec<Value> {
    let rows = TaskRepository::new(state.pool.clone())
        .task_models_with_names(task_id)
        .await
        .unwrap_or_default();
    let mut out = Vec::new();
    for (row, name) in rows {
        out.push(json!({
            "model_id": row.model_id,
            "model_name": name,
            "weight": row.weight,
            "per_class_thresholds": serde_json::from_str::<Value>(&row.per_class_thresholds).ok(),
            "enabled_classes": serde_json::from_str::<Value>(&row.enabled_classes).ok(),
            "order_index": row.order_index,
        }));
    }
    out
}

/// 主模型（`task_models` 中 `order_index` 最小）的 id 与名称。
///
/// API 的 `model_id` 字段由它派生；无绑定返回空 id 与 `None` 名称。
pub(crate) async fn primary_model(state: &AppState, task_id: &str) -> (String, Option<String>) {
    let repo = TaskRepository::new(state.pool.clone());
    let id = repo
        .primary_model_id(task_id)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    let name = repo.primary_model_name(task_id).await.ok().flatten();
    (id, name)
}

#[derive(Deserialize)]
pub struct TaskQuery {
    #[serde(default)]
    pub skip: Option<i64>,
    #[serde(default)]
    pub limit: Option<i64>,
    pub status: Option<String>,
    pub search: Option<String>,
    pub task_type: Option<String>,
    pub model_id: Option<String>,
    pub description: Option<String>,
    pub date_from: Option<String>,
    pub date_to: Option<String>,
}

pub async fn list(
    State(state): State<AppState>,
    AuthUser { user }: AuthUser,
    Query(q): Query<TaskQuery>,
) -> ApiResult<Json<Value>> {
    let skip = q.skip.unwrap_or(0).max(0);
    let limit = q.limit.unwrap_or(20).clamp(1, 200);

    let (total, rows) = TaskRepository::new(state.pool.clone())
        .list_tasks(
            &user.id,
            &fg_store::repo::TaskFilter {
                status: q.status,
                search: q.search,
                task_type: q.task_type,
                model_id: q.model_id,
                description: q.description,
                date_from: q.date_from,
                date_to: q.date_to,
            },
            skip,
            limit,
        )
        .await?;

    let mut items = Vec::new();
    for row in rows {
        let (model_id, model_name) = primary_model(&state, &row.id).await;
        let tms = task_models_json(&state, &row.id).await;
        items.push(task_to_json(&state, &row, &model_id, model_name, tms));
    }

    Ok(Json(json!({ "total": total, "items": items })))
}

pub async fn get(
    State(state): State<AppState>,
    AuthUser { user }: AuthUser,
    Path(task_id): Path<String>,
) -> ApiResult<Json<Value>> {
    let row = load_task(&state, &task_id, &user.id).await?;
    let (model_id, model_name) = primary_model(&state, &task_id).await;
    let tms = task_models_json(&state, &task_id).await;
    Ok(Json(task_to_json(&state, &row, &model_id, model_name, tms)))
}

pub(crate) fn sanitize_filename(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("file");
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || "-_. ".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.trim().is_empty() {
        "file".to_string()
    } else {
        cleaned
    }
}

pub(crate) fn record_abs_ms(r: &RecordRow) -> i64 {
    if let Some(ms) = r.abs_ms {
        return ms;
    }
    r.detected_at
        .as_deref()
        .and_then(parse_dt)
        .map(naive_to_epoch_ms)
        .unwrap_or_default()
}

pub fn record_iso(r: &RecordRow) -> String {
    if let Some(ms) = r.abs_ms {
        return ms_to_iso(ms);
    }
    r.detected_at
        .as_deref()
        .and_then(parse_dt)
        .map(fmt_iso)
        .unwrap_or_default()
}
