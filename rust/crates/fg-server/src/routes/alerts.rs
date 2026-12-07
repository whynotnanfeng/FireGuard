//! 告警接口（M5-02）：列表查询与处警状态流转。
//!
//! 告警由流检测链路写入 `alerts` 表；本模块只负责展示与人工流转：
//! `new → acked → investigating → resolved`，`resolved` 为终态。
//!
//! **权限边界**：M5-03 组织树/RBAC 尚未落地，所有登录用户都可以查看与处置告警；
//! 后续收紧点：按 `org_id` 过滤列表，并按角色限制 `ack/investigate/resolve`。

use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::audit;
use crate::auth::AuthUser;
use crate::error::{ApiError, ApiResult};
use fg_app::state::AppState;
use fg_domain::time::now_epoch_ms;
use fg_store::models::AlertRow;
use fg_store::repo::AlertRepository;

/// 允许过滤/写入的状态取值，与 `fg_app::alerts::AlertStatus` 的序列化一致。
const ALERT_STATUSES: [&str; 4] = ["new", "acked", "investigating", "resolved"];

#[derive(Deserialize)]
pub struct AlertQuery {
    pub status: Option<String>,
    pub task_id: Option<String>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

fn alert_to_json(row: &AlertRow) -> Value {
    json!({
        "id": row.id,
        "dedupe_key": row.dedupe_key,
        "rule_id": row.rule_id,
        "task_id": row.task_id,
        "severity": row.severity,
        "status": row.status,
        "created_at_ms": row.created_at_ms,
        "updated_at_ms": row.updated_at_ms,
        "escalation_level": row.escalation_level,
        "hit_count": row.hit_count,
        "evidence": serde_json::from_str::<Value>(&row.evidence_json).unwrap_or(json!([])),
        // 未认领/未解决用 null 暴露，避免前端把空串/0 当成真实值。
        "acked_by": if row.acked_by.is_empty() { Value::Null } else { json!(row.acked_by) },
        "resolved_at_ms": if row.resolved_at_ms > 0 { json!(row.resolved_at_ms) } else { Value::Null },
    })
}

/// `GET /api/alerts?status=&task_id=&limit=&offset=`
pub async fn list(
    State(state): State<AppState>,
    _auth: AuthUser,
    Query(q): Query<AlertQuery>,
) -> ApiResult<Json<Value>> {
    let status = q.status.as_deref().map(str::trim).filter(|s| !s.is_empty());
    if let Some(status) = status {
        if !ALERT_STATUSES.contains(&status) {
            return Err(ApiError::bad_request(format!(
                "不支持的告警状态: {status}（允许 new/acked/investigating/resolved）"
            )));
        }
    }
    let task_id = q
        .task_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let limit = q.limit.unwrap_or(50).clamp(1, 500);
    let offset = q.offset.unwrap_or(0).max(0);

    let (total, rows) = AlertRepository::from_database(state.pool.clone())
        .list(status, task_id, limit, offset)
        .await?;
    Ok(Json(json!({
        "alerts": rows.iter().map(alert_to_json).collect::<Vec<_>>(),
        "total": total,
        "limit": limit,
        "offset": offset,
    })))
}

async fn load_alert(state: &AppState, alert_id: &str) -> ApiResult<AlertRow> {
    AlertRepository::from_database(state.pool.clone())
        .get(alert_id)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("告警 {alert_id} 不存在")))
}

fn resolved_conflict(alert_id: &str, action: &str) -> ApiError {
    ApiError::conflict(format!("告警 {alert_id} 已解决，不能{action}"))
}

/// `POST /api/alerts/{id}/ack`：认领告警；重复认领幂等，已解决返回 409。
pub async fn ack(
    State(state): State<AppState>,
    auth: AuthUser,
    headers: HeaderMap,
    Path(alert_id): Path<String>,
) -> ApiResult<Json<Value>> {
    let row = load_alert(&state, &alert_id).await?;
    if row.status == "resolved" {
        return Err(resolved_conflict(&alert_id, "认领"));
    }
    let now = now_epoch_ms();
    let affected = AlertRepository::from_database(state.pool.clone())
        .update_status(&alert_id, "acked", &auth.user.username, 0, now)
        .await?;
    if affected == 0 {
        return Err(ApiError::not_found(format!("告警 {alert_id} 不存在")));
    }
    audit::record(
        &state,
        Some(&auth),
        "alert.ack",
        &format!("alert:{alert_id}"),
        &format!("task={} status=acked", row.task_id),
        &audit::client_ip(&headers),
        "success",
    )
    .await;
    let updated = load_alert(&state, &alert_id).await?;
    Ok(Json(alert_to_json(&updated)))
}

/// `POST /api/alerts/{id}/investigate`：进入处置中；已解决返回 409。
pub async fn investigate(
    State(state): State<AppState>,
    auth: AuthUser,
    headers: HeaderMap,
    Path(alert_id): Path<String>,
) -> ApiResult<Json<Value>> {
    let row = load_alert(&state, &alert_id).await?;
    if row.status == "resolved" {
        return Err(resolved_conflict(&alert_id, "进入处置"));
    }
    let now = now_epoch_ms();
    let affected = AlertRepository::from_database(state.pool.clone())
        .update_status(&alert_id, "investigating", &auth.user.username, 0, now)
        .await?;
    if affected == 0 {
        return Err(ApiError::not_found(format!("告警 {alert_id} 不存在")));
    }
    audit::record(
        &state,
        Some(&auth),
        "alert.ack",
        &format!("alert:{alert_id}"),
        &format!("task={} status=investigating", row.task_id),
        &audit::client_ip(&headers),
        "success",
    )
    .await;
    let updated = load_alert(&state, &alert_id).await?;
    Ok(Json(alert_to_json(&updated)))
}

/// `POST /api/alerts/{id}/resolve`：解决告警；已解决时幂等返回。
pub async fn resolve(
    State(state): State<AppState>,
    auth: AuthUser,
    headers: HeaderMap,
    Path(alert_id): Path<String>,
) -> ApiResult<Json<Value>> {
    let row = load_alert(&state, &alert_id).await?;
    if row.status == "resolved" {
        return Ok(Json(alert_to_json(&row)));
    }
    let now = now_epoch_ms();
    let affected = AlertRepository::from_database(state.pool.clone())
        .update_status(&alert_id, "resolved", &row.acked_by, now, now)
        .await?;
    if affected == 0 {
        return Err(ApiError::not_found(format!("告警 {alert_id} 不存在")));
    }
    audit::record(
        &state,
        Some(&auth),
        "alert.resolve",
        &format!("alert:{alert_id}"),
        &format!("task={} status=resolved", row.task_id),
        &audit::client_ip(&headers),
        "success",
    )
    .await;
    let updated = load_alert(&state, &alert_id).await?;
    Ok(Json(alert_to_json(&updated)))
}
