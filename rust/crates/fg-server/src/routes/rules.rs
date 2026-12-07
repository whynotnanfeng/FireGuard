//! 规则定义接口（M5-01）：批量读取/覆盖与删除。
//!
//! 规则本体是 `fg-app::rules::RuleDefinition`，数据库只保存其 JSON 快照
//! （`rule_definitions.config_json`）。引擎在流会话启动/热加载时读取启用规则，
//! 因此写接口成功后最迟一个热加载周期生效，不需要重启任务。
//!
//! **权限边界**：当前 M5-03 组织树/RBAC 尚未落地，所有登录用户都可读写全局规则；
//! 后续收紧点：按 `org_id` 过滤、只允许管理员写（见开发计划 M5-03）。

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::Json;
use serde_json::{json, Value};

use crate::audit;
use crate::auth::AuthUser;
use crate::error::{ApiError, ApiResult};
use fg_app::rules::RuleDefinition;
use fg_app::state::AppState;
use fg_store::models::RuleRow;
use fg_store::repo::{RuleRecord, RuleRepository};

/// 规则行 → API JSON。`enabled` 以列为准；JSON 损坏时回退到行字段并标记。
fn rule_to_json(row: &RuleRow) -> Value {
    match serde_json::from_str::<RuleDefinition>(&row.config_json) {
        Ok(mut rule) => {
            rule.id = row.id.clone();
            rule.name = row.name.clone();
            rule.enabled = row.enabled != 0;
            serde_json::to_value(&rule).unwrap_or(Value::Null)
        }
        Err(err) => {
            tracing::warn!("[Rules] 规则 {} 配置解析失败: {err}", row.id);
            json!({
                "id": row.id,
                "name": row.name,
                "enabled": row.enabled != 0,
                "config_error": true,
            })
        }
    }
}

/// `GET /api/rules`：返回全部规则（含禁用项，便于前端编辑）。
pub async fn list(State(state): State<AppState>, _auth: AuthUser) -> ApiResult<Json<Value>> {
    let rows = RuleRepository::from_database(state.pool.clone())
        .list(false)
        .await?;
    Ok(Json(json!({
        "rules": rows.iter().map(rule_to_json).collect::<Vec<_>>(),
    })))
}

/// 接受裸数组或 `{"rules": [...]}` 两种请求体。
fn parse_rules(body: Value) -> ApiResult<Vec<RuleDefinition>> {
    let items = match body {
        Value::Array(items) => items,
        Value::Object(mut map) => match map.remove("rules") {
            Some(Value::Array(items)) => items,
            _ => {
                return Err(ApiError::bad_request(
                    "请求体必须是规则数组或 {\"rules\": [...]}",
                ))
            }
        },
        _ => {
            return Err(ApiError::bad_request(
                "请求体必须是规则数组或 {\"rules\": [...]}",
            ))
        }
    };
    if items.is_empty() {
        return Err(ApiError::bad_request("规则列表不能为空"));
    }
    serde_json::from_value::<Vec<RuleDefinition>>(Value::Array(items))
        .map_err(|err| ApiError::bad_request(format!("规则格式不合法: {err}")))
}

/// `PUT /api/rules`：批量 upsert，逐条覆盖。
pub async fn upsert(
    State(state): State<AppState>,
    auth: AuthUser,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let rules = parse_rules(body)?;
    for rule in &rules {
        if rule.id.trim().is_empty() {
            return Err(ApiError::bad_request("规则 id 不能为空"));
        }
        if rule.name.trim().is_empty() {
            return Err(ApiError::bad_request(format!(
                "规则 {} 的 name 不能为空",
                rule.id
            )));
        }
    }

    let repo = RuleRepository::from_database(state.pool.clone());
    for rule in &rules {
        let config_json = serde_json::to_string(rule)
            .map_err(|err| ApiError::bad_request(format!("规则序列化失败: {err}")))?;
        repo.upsert(&RuleRecord {
            id: &rule.id,
            name: &rule.name,
            enabled: rule.enabled,
            config_json: &config_json,
        })
        .await?;
    }

    let ids: Vec<&str> = rules.iter().map(|rule| rule.id.as_str()).collect();
    audit::record(
        &state,
        Some(&auth),
        "rule.upsert",
        "rules",
        &format!("count={} ids={}", rules.len(), ids.join(",")),
        &audit::client_ip(&headers),
        "success",
    )
    .await;

    let rows = repo.list(false).await?;
    Ok(Json(json!({
        "updated": rules.len(),
        "rules": rows.iter().map(rule_to_json).collect::<Vec<_>>(),
    })))
}

/// `DELETE /api/rules/{id}`：删除单条规则；不存在返回 404。
pub async fn delete(
    State(state): State<AppState>,
    auth: AuthUser,
    headers: HeaderMap,
    Path(rule_id): Path<String>,
) -> ApiResult<Json<Value>> {
    let affected = RuleRepository::from_database(state.pool.clone())
        .delete(&rule_id)
        .await?;
    if affected == 0 {
        return Err(ApiError::not_found(format!("规则 {rule_id} 不存在")));
    }
    audit::record(
        &state,
        Some(&auth),
        "rule.delete",
        &format!("rule:{rule_id}"),
        "delete rule",
        &audit::client_ip(&headers),
        "success",
    )
    .await;
    Ok(Json(json!({ "deleted": true, "id": rule_id })))
}
