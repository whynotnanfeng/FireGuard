//! 告警接口（M5-02）：列表查询与处警状态流转。
//!
//! 告警由流检测链路写入 `alerts` 表；本模块负责展示与人工处置流转：
//! `new → acked → investigating → resolved`，`resolved` 为终态。
//!
//! 处置不再是"点一下即结束"：认领 / 进入处置 / 办结都带处置人、时间与文字说明，
//! 办结必须给出处置结论（真实火情 / 误报 / 演练测试 / 其他）与说明；
//! 每次动作追加到 `timeline_json`，详情页可完整回溯处置过程。
//!
//! **权限边界**：动作级权限由统一鉴权中间件映射（读→`AlertRead`，写→`AlertAck`）；
//! 视图展示按角色区分，数据范围（按组织）在后续 wave 收紧。

use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::audit;
use crate::auth::AuthUser;
use crate::error::{ApiError, ApiResult};
use fg_app::rbac::{DataScope, RbacPolicy};
use fg_app::state::AppState;
use fg_domain::time::{ms_to_iso, now_epoch_ms};
use fg_store::models::AlertRow;
use fg_store::repo::{AlertRepository, AlertScope};

/// 允许过滤/写入的状态取值，与 `fg_app::alerts::AlertStatus` 的序列化一致。
const ALERT_STATUSES: [&str; 4] = ["new", "acked", "investigating", "resolved"];

/// 办结处置结论白名单。
const DISPOSITIONS: [&str; 4] = ["true_fire", "false_alarm", "test", "other"];

/// 动作输入：均可省略（`{}` 或空字段），由状态机校验必填项。
#[derive(Deserialize, Default)]
pub struct AlertActionInput {
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub disposition: String,
    /// 客户端加载告警时的 `updated_at_ms`：带此值时若他人已抢先操作则返回 409，
    /// 避免两个值班员同时办结/认领时后写覆盖先写。
    #[serde(default)]
    pub expected_updated_at_ms: Option<i64>,
}

#[derive(Deserialize)]
pub struct AlertQuery {
    pub status: Option<String>,
    pub task_id: Option<String>,
    pub rule_id: Option<String>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

fn timeline_of(row: &AlertRow) -> Vec<Value> {
    serde_json::from_str::<Vec<Value>>(&row.timeline_json).unwrap_or_default()
}

fn push_timeline(
    existing: Vec<Value>,
    action: &str,
    by: &str,
    at_ms: i64,
    note: &str,
    disposition: &str,
) -> Value {
    let mut timeline = existing;
    let mut entry = json!({
        "action": action,
        "by": by,
        "at_ms": at_ms,
        "at": ms_to_iso(at_ms),
        "note": note,
    });
    if !disposition.is_empty() {
        entry["disposition"] = json!(disposition);
    }
    timeline.push(entry);
    Value::Array(timeline)
}

/// 把 `evidence_json` 中 `shot|{...}` 截图条目解析成按时间排序的证据时间线，
/// 并补上取证图片访问地址；普通文本证据原样保留在 `evidence` 供前端展示摘要。
fn evidence_timeline_of(row: &AlertRow) -> Vec<Value> {
    let raw = serde_json::from_str::<Value>(&row.evidence_json).unwrap_or(json!([]));
    let mut shots: Vec<Value> = raw
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .filter_map(|text| text.strip_prefix("shot|"))
                .filter_map(|json_text| serde_json::from_str::<Value>(json_text).ok())
                .map(|mut shot| {
                    if let Some(file) = shot.get("file").and_then(Value::as_str) {
                        shot["image_url"] = json!(format!(
                            "/api/tasks/{}/alert-snapshots/{}",
                            row.task_id, file
                        ));
                    }
                    shot
                })
                .collect()
        })
        .unwrap_or_default();
    shots.sort_by_key(|shot| shot.get("at_ms").and_then(Value::as_i64).unwrap_or(0));
    shots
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
        "evidence_timeline": evidence_timeline_of(row),
        // 未认领/未解决用 null 暴露，避免前端把空串/0 当成真实值。
        "acked_by": if row.acked_by.is_empty() { Value::Null } else { json!(row.acked_by) },
        "ack_at_ms": if row.ack_at_ms > 0 { json!(row.ack_at_ms) } else { Value::Null },
        "resolved_at_ms": if row.resolved_at_ms > 0 { json!(row.resolved_at_ms) } else { Value::Null },
        "resolved_by": if row.resolved_by.is_empty() { Value::Null } else { json!(row.resolved_by) },
        "disposition": if row.disposition.is_empty() { Value::Null } else { json!(row.disposition) },
        "resolution_note": if row.resolution_note.is_empty() { Value::Null } else { json!(row.resolution_note) },
        "timeline": timeline_of(row),
    })
}

/// 告警可见范围与列表一致：全量角色不限；其他角色按来源任务的属主/组织过滤。
fn alert_scope(auth: &AuthUser, policy: &RbacPolicy) -> Option<AlertScope> {
    let principal = auth.principal();
    match policy.data_scope(&principal) {
        DataScope::All => None,
        DataScope::Own => Some(AlertScope {
            all: false,
            user_id: principal.user_id.clone(),
            org_ids: Vec::new(),
            org_fallback_owner: false,
        }),
        DataScope::OrgSubtree(_) => Some(AlertScope {
            all: false,
            user_id: principal.user_id.clone(),
            org_ids: policy.visible_org_ids(&principal).into_iter().collect(),
            org_fallback_owner: true,
        }),
        DataScope::OrgSelf(_) => Some(AlertScope {
            all: false,
            user_id: principal.user_id.clone(),
            org_ids: policy.visible_org_ids(&principal).into_iter().collect(),
            org_fallback_owner: false,
        }),
    }
}

/// `GET /api/alerts?status=&task_id=&rule_id=&limit=&offset=`
pub async fn list(
    State(state): State<AppState>,
    auth: AuthUser,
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

    let rule_id = q
        .rule_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let policy = crate::routes::organizations::load_policy(&state).await?;
    let scope = alert_scope(&auth, &policy);
    let (total, rows) = AlertRepository::from_database(state.pool.clone())
        .list_filtered_scoped(status, task_id, rule_id, scope.as_ref(), limit, offset)
        .await?;
    Ok(Json(json!({
        "alerts": rows.iter().map(alert_to_json).collect::<Vec<_>>(),
        "total": total,
        "limit": limit,
        "offset": offset,
    })))
}

/// `GET /api/alerts/summary`：按状态统计数量，供告警中心顶部概览卡片。
pub async fn summary(State(state): State<AppState>, auth: AuthUser) -> ApiResult<Json<Value>> {
    let policy = crate::routes::organizations::load_policy(&state).await?;
    let scope = alert_scope(&auth, &policy);
    let rows = AlertRepository::from_database(state.pool.clone())
        .count_by_status_scoped(scope.as_ref())
        .await?;
    let mut counts = serde_json::Map::new();
    for status in ALERT_STATUSES {
        counts.insert(status.to_string(), json!(0));
    }
    let mut total = 0i64;
    let mut open = 0i64;
    for (status, count) in rows {
        total += count;
        if status != "resolved" {
            open += count;
        }
        counts.insert(status, json!(count));
    }
    Ok(Json(json!({
        "total": total,
        "open": open,
        "by_status": counts,
    })))
}

async fn load_alert(state: &AppState, alert_id: &str) -> ApiResult<AlertRow> {
    AlertRepository::from_database(state.pool.clone())
        .get(alert_id)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("告警 {alert_id} 不存在")))
}

fn resolved_conflict(alert_id: &str, action: &str) -> ApiError {
    ApiError::conflict(format!("告警 {alert_id} 已办结，不能{action}"))
}

fn clean_note(note: &str) -> String {
    note.trim().chars().take(500).collect()
}

/// 条件更新影响 0 行时：记录仍存在说明被并发修改（409），不存在才是 404。
async fn stale_alert_error(state: &AppState, alert_id: &str) -> ApiError {
    match load_alert(state, alert_id).await {
        Ok(_) => ApiError::conflict(format!("告警 {alert_id} 已被其他人更新，请刷新后重试")),
        Err(err) => err,
    }
}

/// 并发编辑保护：客户端带了期望更新时间且与服务端不一致时返回 409。
fn check_expected_updated(row: &AlertRow, expected: Option<i64>) -> ApiResult<()> {
    if let Some(expected) = expected {
        if expected != row.updated_at_ms {
            return Err(ApiError::conflict(format!(
                "告警 {} 已被其他人更新，请刷新后重试",
                row.id
            )));
        }
    }
    Ok(())
}

/// `POST /api/alerts/{id}/ack`：认领告警（可附备注）；重复认领幂等，已办结返回 409。
pub async fn ack(
    State(state): State<AppState>,
    auth: AuthUser,
    headers: HeaderMap,
    Path(alert_id): Path<String>,
    Json(body): Json<AlertActionInput>,
) -> ApiResult<Json<Value>> {
    let row = load_alert(&state, &alert_id).await?;
    check_expected_updated(&row, body.expected_updated_at_ms)?;
    if row.status == "resolved" {
        return Err(resolved_conflict(&alert_id, "认领"));
    }
    if row.status != "new" {
        if row.acked_by == auth.user.username {
            return Ok(Json(alert_to_json(&row)));
        }
        return Err(ApiError::conflict(format!(
            "告警 {alert_id} 已由 {} 认领",
            if row.acked_by.is_empty() {
                "他人"
            } else {
                row.acked_by.as_str()
            }
        )));
    }
    // 严格递增：即使同一毫秒内连续操作，旧版本号也一定失效。
    let now = now_epoch_ms().max(row.updated_at_ms.saturating_add(1));
    let note = clean_note(&body.note);
    let timeline = push_timeline(
        timeline_of(&row),
        "ack",
        &auth.user.username,
        now,
        &note,
        "",
    );
    let timeline_json = timeline.to_string();
    let affected = AlertRepository::from_database(state.pool.clone())
        .mark_acked(
            &alert_id,
            &auth.user.username,
            now,
            &timeline_json,
            now,
            row.updated_at_ms,
        )
        .await?;
    if affected == 0 {
        return Err(stale_alert_error(&state, &alert_id).await);
    }
    audit::record(
        &state,
        Some(&auth),
        "alert.ack",
        &format!("alert:{alert_id}"),
        &format!(
            "task={} status=acked note={}",
            row.task_id,
            if note.is_empty() { "-" } else { note.as_str() }
        ),
        &audit::client_ip(&headers),
        "success",
    )
    .await;
    let updated = load_alert(&state, &alert_id).await?;
    Ok(Json(alert_to_json(&updated)))
}

/// `POST /api/alerts/{id}/investigate`：进入处置中（需先认领）；已办结返回 409。
pub async fn investigate(
    State(state): State<AppState>,
    auth: AuthUser,
    headers: HeaderMap,
    Path(alert_id): Path<String>,
    Json(body): Json<AlertActionInput>,
) -> ApiResult<Json<Value>> {
    let row = load_alert(&state, &alert_id).await?;
    check_expected_updated(&row, body.expected_updated_at_ms)?;
    if row.status == "resolved" {
        return Err(resolved_conflict(&alert_id, "添加处置进展"));
    }
    if row.status == "new" {
        return Err(ApiError::conflict(format!(
            "告警 {alert_id} 尚未认领，请先认领后再记录处置进展"
        )));
    }
    let now = now_epoch_ms().max(row.updated_at_ms.saturating_add(1));
    let note = clean_note(&body.note);
    let timeline = push_timeline(
        timeline_of(&row),
        "investigate",
        &auth.user.username,
        now,
        &note,
        "",
    );
    let timeline_json = timeline.to_string();
    let affected = AlertRepository::from_database(state.pool.clone())
        .mark_investigating(&alert_id, &timeline_json, now, row.updated_at_ms)
        .await?;
    if affected == 0 {
        return Err(stale_alert_error(&state, &alert_id).await);
    }
    audit::record(
        &state,
        Some(&auth),
        "alert.investigate",
        &format!("alert:{alert_id}"),
        &format!(
            "task={} status=investigating note={}",
            row.task_id,
            if note.is_empty() { "-" } else { note.as_str() }
        ),
        &audit::client_ip(&headers),
        "success",
    )
    .await;
    let updated = load_alert(&state, &alert_id).await?;
    Ok(Json(alert_to_json(&updated)))
}

/// `POST /api/alerts/{id}/resolve`：办结告警。
///
/// 必须由已认领（`acked`/`investigating`）的告警发起，提供处置结论
/// `disposition`（true_fire/false_alarm/test/other）与不少于 2 字的处置说明 `note`；
/// 未认领的告警必须先认领，已办结时幂等返回原记录。
pub async fn resolve(
    State(state): State<AppState>,
    auth: AuthUser,
    headers: HeaderMap,
    Path(alert_id): Path<String>,
    Json(body): Json<AlertActionInput>,
) -> ApiResult<Json<Value>> {
    let row = load_alert(&state, &alert_id).await?;
    check_expected_updated(&row, body.expected_updated_at_ms)?;
    if row.status == "resolved" {
        return Ok(Json(alert_to_json(&row)));
    }
    if row.status == "new" {
        return Err(ApiError::conflict(format!(
            "告警 {alert_id} 尚未认领，请先认领后再办结"
        )));
    }
    let disposition = body.disposition.trim().to_ascii_lowercase();
    if !DISPOSITIONS.contains(&disposition.as_str()) {
        return Err(ApiError::bad_request(
            "办结必须选择处置结论：true_fire（确认火情）/ false_alarm（误报）/ test（演练测试）/ other（其他）",
        ));
    }
    let note = clean_note(&body.note);
    if note.chars().count() < 2 {
        return Err(ApiError::bad_request(
            "办结必须填写不少于 2 个字的处置说明（如现场核查情况、处置措施）",
        ));
    }
    let now = now_epoch_ms().max(row.updated_at_ms.saturating_add(1));
    let timeline = push_timeline(
        timeline_of(&row),
        "resolve",
        &auth.user.username,
        now,
        &note,
        &disposition,
    );
    let timeline_json = timeline.to_string();
    let acked_by = if row.acked_by.is_empty() {
        auth.user.username.as_str()
    } else {
        row.acked_by.as_str()
    };
    let affected = AlertRepository::from_database(state.pool.clone())
        .mark_resolved(
            &alert_id,
            &auth.user.username,
            &disposition,
            &note,
            acked_by,
            now,
            &timeline_json,
            row.updated_at_ms,
        )
        .await?;
    if affected == 0 {
        return Err(stale_alert_error(&state, &alert_id).await);
    }
    audit::record(
        &state,
        Some(&auth),
        "alert.resolve",
        &format!("alert:{alert_id}"),
        &format!(
            "task={} status=resolved disposition={disposition} note={note}",
            row.task_id
        ),
        &audit::client_ip(&headers),
        "success",
    )
    .await;
    let updated = load_alert(&state, &alert_id).await?;
    Ok(Json(alert_to_json(&updated)))
}
