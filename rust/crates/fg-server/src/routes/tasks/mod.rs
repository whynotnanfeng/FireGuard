//! 任务接口：列表/详情与共享辅助；创建见 `create`，生命周期见 `lifecycle`。

mod create;
mod lifecycle;

use axum::extract::{Path, Query, State};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::auth::AuthUser;
use crate::error::{ApiError, ApiResult};
use fg_app::rbac::{DataScope, Principal};
use fg_app::state::AppState;
use fg_domain::time::{ms_to_iso, parse_epoch_ms};
use fg_store::models::{RecordRow, TaskRow};
use fg_store::repo::{TaskRepository, UserRepository};

pub use create::create;
pub use lifecycle::{
    delete, execute, execute_local, execute_task, snapshot, stop, stop_local, stop_task, update,
    update_detection_config, update_models,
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
        "session_start_time": row.session_start_time.map(ms_to_iso),
        "first_session_start_time": row.first_session_start_time.map(ms_to_iso),
        "session_count": row.session_count,
        // 配置版本：热变更每次自增，前端与审计可据此确认引擎已加载最新配置。
        "config_version": row.config_version,
        "resolution_width": row.resolution_width,
        "resolution_height": row.resolution_height,
        "created_at": iso_or_empty(row.created_at),
        "updated_at": iso_or_empty(row.updated_at),
    })
}

/// 时间列统一输出带 `+08:00` 的 ISO8601；0 表示无值，输出空串保持旧约定。
fn iso_or_empty(ms: i64) -> String {
    if ms > 0 {
        ms_to_iso(ms)
    } else {
        String::new()
    }
}

/// 读取任务并做数据范围校验：属主本人、或按角色数据范围（全组织/子树/本组织）
/// 可见该任务所属组织时放行；不可见统一返回 404（不泄露任务存在性）。
pub(crate) async fn load_task(
    state: &AppState,
    task_id: &str,
    user_id: &str,
) -> ApiResult<TaskRow> {
    let row = TaskRepository::from_database(state.pool.clone())
        .find(task_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Task not found"))?;
    if row.user_id == user_id {
        return Ok(row);
    }
    let user = fg_store::repo::UserRepository::from_database(state.pool.clone())
        .find_by_id(user_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Task not found"))?;
    let principal = crate::auth::AuthUser { user }.principal();
    let policy = crate::routes::organizations::load_policy(state).await?;
    if task_visible_to(&policy, &principal, &row) {
        Ok(row)
    } else {
        Err(ApiError::not_found("Task not found"))
    }
}

/// 数据范围落到“可见属主集合”。
///
/// `fg-store` 的任务查询入口当前仍按 `user_id` 过滤，因此这里按主体数据范围
/// 解析出可见用户集合，再逐个属主查询后归并；`All` 覆盖全部用户。
/// 这是过渡实现，待 fg-store 暴露 `ListFilter.org_ids` 入口后改为单条 SQL。
pub(crate) async fn visible_owner_ids(
    state: &AppState,
    principal: &Principal,
) -> ApiResult<Vec<String>> {
    let policy = crate::routes::organizations::load_policy(state).await?;
    let users = UserRepository::from_database(state.pool.clone())
        .list_users(5000, 0)
        .await?;
    let mut owners: Vec<String> = match policy.data_scope(principal) {
        DataScope::All => users.into_iter().map(|user| user.id).collect(),
        DataScope::OrgSubtree(_) | DataScope::OrgSelf(_) => {
            let visible = policy.visible_org_ids(principal);
            users
                .into_iter()
                .filter(|user| {
                    let org = user.org_id.trim();
                    !org.is_empty() && visible.contains(org)
                })
                .map(|user| user.id)
                .collect()
        }
        DataScope::Own => Vec::new(),
    };
    if !owners.iter().any(|id| id == &principal.user_id) {
        owners.push(principal.user_id.clone());
    }
    Ok(owners)
}

fn task_visible_to(
    policy: &fg_app::rbac::RbacPolicy,
    principal: &Principal,
    row: &TaskRow,
) -> bool {
    policy.can_see_task(principal, &row.user_id, Some(&row.org_id))
}

async fn task_models_json(state: &AppState, task_id: &str) -> Vec<Value> {
    let rows = TaskRepository::from_database(state.pool.clone())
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
    let repo = TaskRepository::from_database(state.pool.clone());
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

    let principal = AuthUser { user }.principal();
    let policy = crate::routes::organizations::load_policy(&state).await?;
    let owners = visible_owner_ids(&state, &principal).await?;

    // 数据范围：All/Own 不按组织收窄；组织型范围只返回可见组织内的任务。
    let org_ids = match policy.data_scope(&principal) {
        DataScope::All | DataScope::Own => None,
        DataScope::OrgSubtree(_) | DataScope::OrgSelf(_) => {
            Some(policy.visible_org_ids(&principal).into_iter().collect())
        }
    };
    let filter = fg_store::repo::TaskFilter {
        status: q.status,
        search: q.search,
        task_type: q.task_type,
        model_id: q.model_id,
        description: q.description,
        date_from: q.date_from.as_deref().and_then(parse_epoch_ms),
        date_to: q.date_to.as_deref().and_then(parse_epoch_ms),
        org_ids,
    };
    let repo = TaskRepository::from_database(state.pool.clone());

    let (total, rows) = if owners.len() == 1 {
        repo.list_tasks(&owners[0], &filter, skip, limit).await?
    } else {
        // 多属主：先取每个属主的前 skip+limit 条，再按创建时间归并。
        // 该页之外的条目不可能进入全局前 skip+limit，因此结果与单条 SQL 一致。
        let fetch = (skip + limit).clamp(1, 5000);
        let mut merged: Vec<TaskRow> = Vec::new();
        for owner in &owners {
            let (_, rows) = repo.list_tasks(owner, &filter, 0, fetch).await?;
            merged.extend(rows);
        }
        merged.sort_by_key(|a| std::cmp::Reverse(a.created_at));
        merged.dedup_by(|a, b| a.id == b.id);
        let total = merged.len() as i64;
        let page = merged
            .into_iter()
            .skip(skip as usize)
            .take(limit as usize)
            .collect();
        (total, page)
    };

    let mut items = Vec::new();
    for row in rows {
        // 详情/列表使用同一份可见性判断，避免组织范围下越权。
        if !task_visible_to(&policy, &principal, &row) {
            continue;
        }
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
    let row = TaskRepository::from_database(state.pool.clone())
        .find(&task_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Task not found"))?;
    let principal = AuthUser { user }.principal();
    let policy = crate::routes::organizations::load_policy(&state).await?;
    if !task_visible_to(&policy, &principal, &row) {
        // 不可见与不存在统一返回 404，避免泄露任务存在性。
        return Err(ApiError::not_found("Task not found"));
    }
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
    r.abs_ms.filter(|ms| *ms > 0).unwrap_or(r.detected_at)
}

pub fn record_iso(r: &RecordRow) -> String {
    iso_or_empty(record_abs_ms(r))
}

#[cfg(test)]
mod tests {
    use super::{iso_or_empty, record_iso};
    use fg_store::models::RecordRow;

    fn record(abs_ms: Option<i64>, detected_at: i64) -> RecordRow {
        RecordRow {
            id: "r1".to_string(),
            class_name: "fire".to_string(),
            confidence: 0.9,
            bbox: "[1,2,3,4]".to_string(),
            detected_at,
            abs_ms,
            media_pts_ms: Some(0),
            model_id: "m1".to_string(),
            model_version: "3.0.0".to_string(),
            modality: "rgb".to_string(),
            backend: "in_process".to_string(),
            output_kind: "bbox".to_string(),
        }
    }

    #[test]
    fn api_times_are_single_iso_format_with_offset() {
        // 2026-01-01 08:00:00 +08:00，毫秒固定 3 位。
        assert_eq!(
            iso_or_empty(1_767_225_600_000),
            "2026-01-01T08:00:00.000+08:00"
        );
        assert_eq!(iso_or_empty(0), "", "无值保持空串");
        assert_eq!(
            record_iso(&record(Some(1_767_225_600_123), 0)),
            "2026-01-01T08:00:00.123+08:00"
        );
        // abs_ms 缺失时回退到 detected_at（旧库升级后的 epoch 毫秒）。
        assert_eq!(
            record_iso(&record(None, 1_767_225_600_000)),
            "2026-01-01T08:00:00.000+08:00"
        );
    }
}
