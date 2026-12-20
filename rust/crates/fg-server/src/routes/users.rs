//! 用户与角色分配 API。
//!
//! 用户行由 `fg-store` 维护，本模块负责：
//! - 按数据范围列出用户（超级管理员全部；其他管理员仅可见组织内用户）；
//! - 调整用户所属组织与角色：超级管理员可分配除 `system_admin` 外的任意角色；
//!   其他管理员只能分配“非管理员角色”且不能超过自身权限，且不能修改管理员账号/自己；
//! - 角色赋值合法性（含自定义角色）、三员分立与组织范围校验后写库并记审计。

use std::collections::HashMap;

use axum::extract::{Path, Query, State};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::auth::{org_id_of, role_codes, AuthUser};
use crate::error::{ApiError, ApiResult};
use crate::routes::roles::{self, RoleEntry};
use fg_app::rbac::{Action, DataScope, Principal, Role, RoleDataScope};
use fg_app::state::AppState;
use fg_domain::time::ms_to_iso;
use fg_store::models::UserRow;
use fg_store::repo::{OrgRepository, TaskRepository, UserRepository};

#[derive(Deserialize)]
pub struct PageQuery {
    #[serde(default)]
    pub limit: Option<i64>,
    #[serde(default)]
    pub offset: Option<i64>,
}

fn user_to_json(row: &UserRow) -> Value {
    json!({
        "id": row.id,
        "username": row.username,
        "org_id": org_id_of(row),
        "roles": role_codes(&row.roles),
        "created_at": ms_to_iso(row.created_at),
    })
}

/// 管理员角色：内置四类管理角色，或包含用户管理/系统管理权限的自定义角色。
fn is_admin_role(entry: Option<&RoleEntry>, code: &str) -> bool {
    match entry {
        Some(entry) => {
            matches!(
                code,
                "system_admin" | "security_admin" | "audit_admin" | "org_admin"
            ) || entry
                .actions
                .iter()
                .any(|action| matches!(action, Action::UserManage | Action::SystemManage))
        }
        // 未知角色代码按管理员处理，阻止非超管修改。
        None => true,
    }
}

pub async fn list(
    State(state): State<AppState>,
    auth: AuthUser,
    Query(q): Query<PageQuery>,
) -> ApiResult<Json<Value>> {
    let limit = q.limit.unwrap_or(100).clamp(1, 500);
    let offset = q.offset.unwrap_or(0).max(0);
    let repo = UserRepository::from_database(state.pool.clone());
    let all = repo.list_users(5000, 0).await?;

    let visible: Vec<UserRow> = if roles::is_super_admin(&auth.user) {
        all
    } else {
        let policy = crate::routes::organizations::load_policy(&state).await?;
        let principal = auth.principal();
        let scope = policy.data_scope(&principal);
        let visible_orgs = policy.visible_org_ids(&principal);
        all.into_iter()
            .filter(|row| {
                if row.id == auth.user.id {
                    return true;
                }
                match scope {
                    DataScope::All => true,
                    DataScope::Own => false,
                    DataScope::OrgSubtree(_) | DataScope::OrgSelf(_) => {
                        let org = row.org_id.trim();
                        !org.is_empty() && visible_orgs.contains(org)
                    }
                }
            })
            .collect()
    };
    let total = visible.len() as i64;
    let items: Vec<Value> = visible
        .iter()
        .skip(offset as usize)
        .take(limit as usize)
        .map(user_to_json)
        .collect();
    Ok(Json(json!({
        "total": total,
        "items": items,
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
/// 校验顺序：目标存在 → 角色代码合法/存在且不可授予 `system_admin`（内置超管角色固定）→
/// 组织存在 → 管理员权限边界（非超管只能设非管理员角色且不能越权/跨组织）→
/// 三员分立。任一失败直接返回错误，不产生部分写入。
///
/// 内置超管（`fireadmin`）允许由超级管理员调整所属组织，但角色恒为 `system_admin`；
/// 用户首次从“未归属组织”变为归属某组织时，其此前未绑定组织的任务一并归入该组织。
pub async fn update_access(
    State(state): State<AppState>,
    AuthUser { user: actor }: AuthUser,
    Path(user_id): Path<String>,
    Json(body): Json<AccessInput>,
) -> ApiResult<Json<Value>> {
    let repo = UserRepository::from_database(state.pool.clone());
    let target = repo
        .find_by_id(&user_id)
        .await?
        .ok_or_else(|| ApiError::not_found("User not found"))?;
    let is_builtin_admin = target.id == crate::auth::BUILTIN_ADMIN_ID
        || target
            .username
            .eq_ignore_ascii_case(crate::auth::BUILTIN_ADMIN_USERNAME);

    // 角色代码去重规范化。
    let mut codes: Vec<String> = Vec::new();
    for raw in &body.roles {
        let code = raw.trim().to_ascii_lowercase();
        if code.is_empty() {
            continue;
        }
        if code == Role::SystemAdmin.code() && !is_builtin_admin {
            return Err(ApiError::forbidden(
                "超级管理员身份仅限系统内置账号，不能通过角色分配授予",
            ));
        }
        if !codes.contains(&code) {
            codes.push(code);
        }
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

    let previous_org = target.org_id.trim().to_string();

    // 内置超管：只允许超级管理员调整其所属组织，角色固定为 system_admin。
    if is_builtin_admin {
        if !roles::is_super_admin(&actor) {
            return Err(ApiError::forbidden(
                "仅超级管理员可以调整内置超级管理员账号的组织",
            ));
        }
        if !codes.is_empty() && (codes.len() != 1 || codes[0] != Role::SystemAdmin.code()) {
            return Err(ApiError::forbidden(
                "内置超级管理员的角色固定为超级管理员，只能调整所属组织",
            ));
        }
        let roles_json = serde_json::to_string(&[Role::SystemAdmin.code()])
            .map_err(|err| ApiError::internal(format!("序列化角色失败: {err}")))?;
        repo.update_access(&target.id, org_id.as_deref().unwrap_or(""), &roles_json)
            .await?;
        if previous_org.is_empty() {
            if let Some(org) = &org_id {
                TaskRepository::from_database(state.pool.clone())
                    .assign_orphan_tasks_to_org(&target.id, org)
                    .await?;
            }
        }
        crate::audit::record_actor(
            &state,
            &actor.id,
            &actor.username,
            "user.access.update",
            &target.id,
            &format!("org_id={org_id:?} roles={roles_json}"),
            "",
            "success",
        )
        .await;
        let updated = repo.find_by_id(&target.id).await?.unwrap_or(target);
        let mut value = user_to_json(&updated);
        value["id"] = json!(updated.id);
        return Ok(Json(value));
    }

    if codes.is_empty() {
        return Err(ApiError::bad_request("至少需要分配一个角色"));
    }

    let catalog = roles::load_catalog(&state).await?;
    let by_code: HashMap<&str, &RoleEntry> = catalog
        .iter()
        .map(|entry| (entry.code.as_str(), entry))
        .collect();
    for code in &codes {
        if !by_code.contains_key(code.as_str()) {
            return Err(ApiError::bad_request(format!("未知角色代码: {code}")));
        }
    }

    let policy = crate::routes::organizations::load_policy(&state).await?;
    let actor_principal = AuthUser {
        user: actor.clone(),
    }
    .principal();
    let actor_permissions = policy.effective_permissions(&actor_principal);

    if !roles::is_super_admin(&actor) {
        if actor.id == target.id {
            return Err(ApiError::forbidden("不能修改自己的角色与组织"));
        }
        // 目标账号是管理员（或角色未知）时，普通管理员不可修改。
        let target_codes = role_codes(&target.roles);
        if target_codes
            .iter()
            .any(|code| is_admin_role(by_code.get(code.as_str()).copied(), code))
        {
            return Err(ApiError::forbidden(
                "只能修改非管理员账号；管理员账号仅超级管理员可调整",
            ));
        }
        // 只能分配非管理员角色，且不能超过自身功能权限与数据范围：
        // 低层级管理者不能通过分配更高数据范围的角色来变相越权。
        for code in &codes {
            let entry = by_code.get(code.as_str()).copied();
            if is_admin_role(entry, code) {
                return Err(ApiError::forbidden(
                    "管理员只能分配非管理员角色（操作员、只读用户等）",
                ));
            }
            if let Some(entry) = entry {
                if !entry
                    .actions
                    .iter()
                    .all(|action| actor_permissions.contains(action))
                {
                    return Err(ApiError::forbidden(format!(
                        "不能分配超出自身权限的角色: {}（{}）",
                        entry.name, code
                    )));
                }
                // 数据范围层级：被授予角色的范围不得宽于操作者自己的可见范围。
                // all 仅超级管理员可授予；org_subtree 仅能看到子树范围的人可授予；
                // own 任何人都可授予。
                let actor_scope = policy.data_scope(&actor_principal);
                match entry.data_scope {
                    RoleDataScope::All => {
                        return Err(ApiError::forbidden(format!(
                            "不能分配数据范围为「全部组织」的角色: {}（{}）",
                            entry.name, code
                        )));
                    }
                    RoleDataScope::OrgSubtree
                        if !matches!(actor_scope, DataScope::All | DataScope::OrgSubtree(_)) =>
                    {
                        return Err(ApiError::forbidden(format!(
                            "不能分配数据范围超出自身范围（本组织及下级）的角色: {}（{}）",
                            entry.name, code
                        )));
                    }
                    _ => {}
                }
            }
        }
        // 组织范围：只能处理自己可见组织内的用户，并把用户留在可见组织内。
        let visible_orgs = policy.visible_org_ids(&actor_principal);
        let target_org = target.org_id.trim().to_string();
        if !target_org.is_empty() && !visible_orgs.contains(&target_org) {
            return Err(ApiError::forbidden("不能修改其他组织的用户"));
        }
        if target_org.is_empty() {
            return Err(ApiError::forbidden(
                "该用户尚未归属组织，仅超级管理员可分配",
            ));
        }
        match &org_id {
            Some(org) if visible_orgs.contains(org) => {}
            _ => return Err(ApiError::forbidden("只能将用户保留在您可见的组织内")),
        }
    }

    let target_principal = Principal {
        user_id: target.id.clone(),
        tenant_id: None,
        org_id: org_id.clone(),
        roles: codes.iter().filter_map(|code| Role::parse(code)).collect(),
        role_codes: codes.clone(),
    };
    if let Some(violation) = policy
        .separation_violations(&target_principal)
        .into_iter()
        .next()
    {
        return Err(ApiError::bad_request(violation.to_string()));
    }

    let roles_json = serde_json::to_string(&codes)
        .map_err(|err| ApiError::internal(format!("序列化角色失败: {err}")))?;
    repo.update_access(&target.id, org_id.as_deref().unwrap_or(""), &roles_json)
        .await?;
    // 首次归属组织：把该用户此前未绑定组织的任务归入组织，便于同组织成员共享。
    if previous_org.is_empty() {
        if let Some(org) = &org_id {
            TaskRepository::from_database(state.pool.clone())
                .assign_orphan_tasks_to_org(&target.id, org)
                .await?;
        }
    }

    crate::audit::record_actor(
        &state,
        &actor.id,
        &actor.username,
        "user.access.update",
        &target.id,
        &format!("org_id={org_id:?} roles={roles_json}"),
        "",
        "success",
    )
    .await;

    // 返回更新后的用户行，保持与列表一致的字段口径。
    let updated = repo.find_by_id(&target.id).await?.unwrap_or(target);
    let mut value = user_to_json(&updated);
    value["id"] = json!(updated.id);
    Ok(Json(value))
}
