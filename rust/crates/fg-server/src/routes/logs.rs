//! 前端日志收集与审计查询接口（均要求登录态，由统一鉴权中间件保证）。

use std::io::Write;

use axum::extract::{Query, State};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::auth::CurrentUser;
use crate::error::ApiResult;
use fg_app::state::AppState;
use fg_domain::time::{ms_to_iso, now_epoch_ms};
use fg_store::audit::{AuditEntry, AuditRepository};

#[derive(Deserialize)]
pub struct DiagEntry {
    pub ts: String,
    pub tag: String,
    pub msg: String,
}

#[derive(Deserialize)]
pub struct DiagRequest {
    #[serde(rename = "taskId")]
    pub task_id: Option<String>,
    pub logs: Vec<DiagEntry>,
}

pub async fn diag(
    State(state): State<AppState>,
    Json(body): Json<DiagRequest>,
) -> ApiResult<Json<Value>> {
    let path = state.cfg.logs_dir.join("diag.log");
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        for entry in &body.logs {
            let line = json!({
                "time": ms_to_iso(now_epoch_ms()),
                "client_ts": entry.ts,
                "task_id": body.task_id,
                "tag": entry.tag,
                "msg": entry.msg,
            });
            let _ = writeln!(file, "{line}");
        }
    }
    Ok(Json(json!({ "status": "ok", "received": body.logs.len() })))
}

#[derive(Deserialize)]
pub struct BatchEntry {
    pub timestamp: String,
    pub level: String,
    pub category: String,
    pub message: String,
    pub details: Option<Value>,
    #[serde(rename = "userAgent")]
    pub user_agent: Option<String>,
    pub url: Option<String>,
}

#[derive(Deserialize)]
pub struct BatchRequest {
    pub logs: Vec<BatchEntry>,
}

pub async fn batch(
    State(state): State<AppState>,
    Json(body): Json<BatchRequest>,
) -> ApiResult<Json<Value>> {
    let path = state.cfg.logs_dir.join("frontend.log");
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        for entry in &body.logs {
            let line = json!({
                "time": ms_to_iso(now_epoch_ms()),
                "client_time": entry.timestamp,
                "level": entry.level,
                "category": entry.category,
                "message": entry.message,
                "details": entry.details,
                "ua": entry.user_agent,
                "url": entry.url,
            });
            let _ = writeln!(file, "{line}");
        }
    }
    Ok(Json(json!({ "status": "ok", "received": body.logs.len() })))
}

#[derive(Deserialize)]
pub struct AuditQuery {
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

/// 审计查询：需要 `AuditRead` 动作（由统一鉴权中间件按路由前缀映射）。
pub async fn audit_logs(
    State(state): State<AppState>,
    CurrentUser { user }: CurrentUser,
    Query(q): Query<AuditQuery>,
) -> ApiResult<Json<Vec<AuditEntry>>> {
    let limit = q.limit.unwrap_or(100).clamp(1, 500);
    let offset = q.offset.unwrap_or(0).max(0);
    let rows = AuditRepository::from_database(state.pool.clone())
        .list(limit, offset)
        .await?;
    crate::audit::record_actor(
        &state,
        &user.id,
        &user.username,
        "audit_query",
        "audit_logs",
        &format!("limit={limit} offset={offset}"),
        "",
        "success",
    )
    .await;
    Ok(Json(rows))
}

#[derive(Deserialize)]
pub struct AuditVerifyQuery {
    #[serde(default)]
    pub from_seq: Option<u64>,
}

/// 校验审计哈希链：返回是否完整以及被篡改的位置（从 0 开始）。
pub async fn audit_verify(
    State(state): State<AppState>,
    CurrentUser { user }: CurrentUser,
    headers: axum::http::HeaderMap,
    Query(q): Query<AuditVerifyQuery>,
) -> ApiResult<Json<Value>> {
    let from_seq = q.from_seq.unwrap_or(0);
    let tampered_positions = AuditRepository::from_database(state.pool.clone())
        .verify_chain(Some(from_seq))
        .await?;
    let ok = tampered_positions.is_empty();
    let ip = crate::audit::client_ip(&headers);
    crate::audit::record_actor(
        &state,
        &user.id,
        &user.username,
        "audit.verify",
        "audit_logs",
        &format!("from_seq={from_seq} ok={ok} tampered={tampered_positions:?}"),
        &ip,
        "success",
    )
    .await;
    Ok(Json(json!({
        "ok": ok,
        "tampered_positions": tampered_positions,
    })))
}
