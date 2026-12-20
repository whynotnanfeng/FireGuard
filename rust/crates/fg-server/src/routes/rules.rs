//! 规则定义接口（M5-01）：批量读取/覆盖与删除。
//!
//! 规则本体是 `fg-app::rules::RuleDefinition`，数据库只保存其 JSON 快照
//! （`rule_definitions.config_json`）。引擎在流会话启动/热加载时读取启用规则，
//! 因此写接口成功后最迟一个热加载周期生效，不需要重启任务。
//!
//! **权限边界**：当前 M5-03 组织树/RBAC 尚未落地，所有登录用户都可读写全局规则；
//! 后续收紧点：按 `org_id` 过滤、只允许管理员写（见开发计划 M5-03）。

use std::collections::HashSet;

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::Json;
use serde_json::{json, Value};
use uuid::Uuid;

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

fn validate_rules(rules: &[RuleDefinition]) -> ApiResult<()> {
    let mut seen = HashSet::new();
    for rule in rules {
        let id = rule.id.trim();
        if id.is_empty() {
            return Err(ApiError::bad_request("规则 id 不能为空"));
        }
        if !seen.insert(id.to_string()) {
            return Err(ApiError::bad_request(format!(
                "规则列表中存在重复 id: {id}"
            )));
        }
        if rule.name.trim().is_empty() {
            return Err(ApiError::bad_request(format!("规则 {id} 的 name 不能为空")));
        }
    }
    Ok(())
}

async fn persist_rules(state: &AppState, rules: &[RuleDefinition]) -> ApiResult<Vec<RuleRow>> {
    let repo = RuleRepository::from_database(state.pool.clone());
    for rule in rules {
        let config_json = serde_json::to_string(rule)
            .map_err(|err| ApiError::bad_request(format!("规则序列化失败: {err}")))?;
        repo.upsert(&RuleRecord {
            id: rule.id.trim(),
            name: rule.name.trim(),
            enabled: rule.enabled,
            config_json: &config_json,
        })
        .await?;
    }
    Ok(repo.list(false).await?)
}

/// `POST /api/rules`：新建规则；ID 已存在返回 409，不允许静默覆盖。
pub async fn create(
    State(state): State<AppState>,
    auth: AuthUser,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let mut rules = parse_rules(body)?;
    let repo = RuleRepository::from_database(state.pool.clone());
    // 规则 ID 由服务端生成（前端不再要求用户填写）；仍接受显式 ID 以兼容脚本/导入。
    for rule in &mut rules {
        if rule.id.trim().is_empty() {
            loop {
                let candidate = format!("rule_{}", &Uuid::new_v4().simple().to_string()[..10]);
                if repo.get(&candidate).await?.is_none() {
                    rule.id = candidate;
                    break;
                }
            }
        }
    }
    validate_rules(&rules)?;
    for rule in &rules {
        if repo.get(rule.id.trim()).await?.is_some() {
            return Err(ApiError::conflict(format!(
                "规则 ID 已存在: {}",
                rule.id.trim()
            )));
        }
    }
    let rows = persist_rules(&state, &rules).await?;
    let ids: Vec<&str> = rules.iter().map(|rule| rule.id.trim()).collect();
    audit::record(
        &state,
        Some(&auth),
        "rule.create",
        "rules",
        &format!("count={} ids={}", rules.len(), ids.join(",")),
        &audit::client_ip(&headers),
        "success",
    )
    .await;
    Ok(Json(json!({
        "created": rules.len(),
        "rules": rows.iter().map(rule_to_json).collect::<Vec<_>>(),
    })))
}

/// `PUT /api/rules`：批量 upsert，逐条覆盖（用于配置同步/编辑）。
pub async fn upsert(
    State(state): State<AppState>,
    auth: AuthUser,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let rules = parse_rules(body)?;
    validate_rules(&rules)?;
    let rows = persist_rules(&state, &rules).await?;

    let ids: Vec<&str> = rules.iter().map(|rule| rule.id.trim()).collect();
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
