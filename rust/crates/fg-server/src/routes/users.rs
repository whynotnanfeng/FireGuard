//! 用户与角色分配 API（M5-03 / M5-04）。
//!
//! 用户行由 `fg-store` 维护；本模块负责校验角色代码、组织存在性与三员分立，
//! 写库后记录审计。密码哈希永不出现在响应中。

use axum::extract::{Path, Query, State};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::auth::{org_id_of, role_codes, AuthUser};
use crate::error::{ApiError, ApiResult};
use fg_app::rbac::{Principal, RbacPolicy, Role};
use fg_app::state::AppState;
use fg_domain::time::ms_to_iso;
use fg_store::repo::{OrgRepository, UserRepository};

#[derive(Deserialize)]
pub struct PageQuery {
    #[serde(default)]
    pub limit: Option<i64>,
    #[serde(default)]
    pub offset: Option<i64>,
}

fn user_to_json(row: &fg_store::models::UserRow) -> Value {
    json!({
        "id": row.id,
        "username": row.username,
        "org_id": org_id_of(row),
        "roles": role_codes(&row.roles),
        "created_at": ms_to_iso(row.created_at),
    })
}

pub async fn list(
    State(state): State<AppState>,
    AuthUser { user: _ }: AuthUser,
    Query(q): Query<PageQuery>,
) -> ApiResult<Json<Value>> {
    let limit = q.limit.unwrap_or(100).clamp(1, 500);
    let offset = q.offset.unwrap_or(0).max(0);
    let repo = UserRepository::from_database(state.pool.clone());
    let rows = repo.list_users(limit, offset).await?;
    let total = repo.count_all().await?;
    Ok(Json(json!({
        "total": total,
        "items": rows.iter().map(user_to_json).collect::<Vec<_>>(),
    })))
}

#[derive(Deserialize)]
pub struct AccessInput {
    #[serde(default)]
    pub org_id: Option<String>,
    #[serde(default)]
    pub roles: Vec<String>,
}

/// 更新用户的组织与角色。
///
/// 校验顺序：角色代码合法 → 组织存在 → 三员分立；任一失败返回 400，
/// 不产生部分写入。
pub async fn update_access(
    State(state): State<AppState>,
    AuthUser { user: actor }: AuthUser,
    Path(user_id): Path<String>,
    Json(body): Json<AccessInput>,
) -> ApiResult<Json<Value>> {
    let roles: Vec<Role> = body
        .roles
        .iter()
        .map(|code| {
            Role::parse(code).ok_or_else(|| ApiError::bad_request(format!("未知角色代码: {code}")))
        })
        .collect::<ApiResult<_>>()?;
    if roles.is_empty() {
        return Err(ApiError::bad_request("至少需要分配一个角色"));
    }

    let org_id = body
        .org_id
        .as_ref()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    if let Some(org_id) = &org_id {
        if OrgRepository::from_database(state.pool.clone())
            .get(org_id)
            .await?
            .is_none()
        {
            return Err(ApiError::bad_request(format!("组织不存在: {org_id}")));
        }
    }

    let principal = Principal {
        user_id: user_id.clone(),
        tenant_id: None,
        org_id: org_id.clone(),
        roles: roles.clone(),
    };
    // 三员分立：系统管理员与审计管理员不得并存，审计管理员不得持写权限。
    if let Some(violation) = RbacPolicy::default()
        .separation_violations(&principal)
        .into_iter()
        .next()
    {
        return Err(ApiError::bad_request(violation.to_string()));
    }

    let repo = UserRepository::from_database(state.pool.clone());
    if repo.find_by_id(&user_id).await?.is_none() {
        return Err(ApiError::not_found("User not found"));
    }

    let codes: Vec<String> = roles.iter().map(|role| role.code().to_string()).collect();
    let roles_json = serde_json::to_string(&codes)
        .map_err(|err| ApiError::internal(format!("序列化角色失败: {err}")))?;
    repo.update_access(&user_id, org_id.as_deref().unwrap_or(""), &roles_json)
        .await?;

    crate::audit::record_actor(
        &state,
        &actor.id,
        &actor.username,
        "user.access.update",
        &user_id,
        &format!("org_id={org_id:?} roles={roles_json}"),
        "",
        "success",
    )
    .await;

    Ok(Json(json!({
        "id": user_id,
        "org_id": org_id,
        "roles": codes,
    })))
}
