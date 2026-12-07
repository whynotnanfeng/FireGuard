//! 前端日志收集与审计查询接口（均要求登录态，由统一鉴权中间件保证）。

use std::io::Write;

use axum::extract::{Query, State};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::auth::CurrentUser;
use crate::error::ApiResult;
use fg_app::state::AppState;
use fg_domain::time::{fmt_iso, now_beijing};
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
                "time": fmt_iso(now_beijing()),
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
                "time": fmt_iso(now_beijing()),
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

/// 审计查询：当前没有 RBAC，任何登录用户都能看到全部审计；
/// 中心版 M5 引入组织/角色后再按可见范围收紧。
pub async fn audit_logs(
    State(state): State<AppState>,
    CurrentUser { user }: CurrentUser,
    Query(q): Query<AuditQuery>,
) -> ApiResult<Json<Vec<AuditEntry>>> {
    let limit = q.limit.unwrap_or(100).clamp(1, 500);
    let offset = q.offset.unwrap_or(0).max(0);
    let rows = AuditRepository::new(state.pool.clone())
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
