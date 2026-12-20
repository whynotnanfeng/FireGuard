//! 角色与权限矩阵 API：内置角色只读展示 + 自定义角色增删改（仅超级管理员可写）。
//!
//! 角色 = 动作权限集合 + 数据范围。用户通过所属组织决定数据边界，通过角色获得动作权限；
//! 自定义角色代码保存在 `role_definitions` 表，用户 `roles` 字段可引用它们。

use std::collections::BTreeMap;

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::audit;
use crate::auth::{role_codes, AuthUser};
use crate::error::{ApiError, ApiResult};
use fg_app::rbac::{Action, RbacPolicy, Role, RoleDataScope, RoleGrant};
use fg_app::state::AppState;
use fg_domain::time::now_epoch_ms;
use fg_store::models::{RoleRow, UserRow};
use fg_store::repo::{RoleRecord, RoleRepository, UserRepository};

/// 角色目录条目（内置角色 + 自定义角色统一视图）。
#[derive(Debug, Clone)]
pub(crate) struct RoleEntry {
    pub code: String,
    pub name: String,
    pub description: String,
    pub actions: Vec<Action>,
    pub data_scope: RoleDataScope,
    pub builtin: bool,
}

impl RoleEntry {
    pub fn to_json(&self) -> Value {
        json!({
            "code": self.code,
            "name": self.name,
            "description": self.description,
            "actions": self.actions.iter().map(|action| action.code()).collect::<Vec<_>>(),
            "data_scope": self.data_scope.as_str(),
            "builtin": self.builtin,
        })
    }
}

/// 解析 `role_definitions.actions_json`（未知动作忽略）。
fn parse_actions(raw: &str) -> Vec<Action> {
    let mut codes: Vec<String> = serde_json::from_str(raw).unwrap_or_default();
    let mut actions: Vec<Action> = Vec::new();
    codes.sort();
    codes.dedup();
    for code in codes {
        if let Some(action) = Action::parse(&code) {
            if !actions.contains(&action) {
                actions.push(action);
            }
        }
    }
    actions
}

fn custom_row_to_entry(row: &RoleRow) -> RoleEntry {
    RoleEntry {
        code: row.code.clone(),
        name: row.name.clone(),
        description: row.description.clone(),
        actions: parse_actions(&row.actions_json),
        data_scope: RoleDataScope::parse(&row.data_scope).unwrap_or(RoleDataScope::OrgSelf),
        builtin: false,
    }
}

/// 内置角色目录（顺序与 `Role::ALL` 一致）。
pub(crate) fn builtin_entries() -> Vec<RoleEntry> {
    let permissions = RbacPolicy::default_role_permissions();
    Role::ALL
        .iter()
        .map(|role| RoleEntry {
            code: role.code().to_string(),
            name: role.display_name().to_string(),
            description: role.description().to_string(),
            actions: permissions
                .get(role)
                .map(|set| set.iter().copied().collect())
                .unwrap_or_default(),
            data_scope: role.default_data_scope(),
            builtin: true,
        })
        .collect()
}

/// 全部角色：内置 + 自定义。
pub(crate) async fn load_catalog(state: &AppState) -> ApiResult<Vec<RoleEntry>> {
    let mut entries = builtin_entries();
    for row in RoleRepository::from_database(state.pool.clone())
        .list()
        .await?
    {
        entries.push(custom_row_to_entry(&row));
    }
    Ok(entries)
}

/// 供 `RbacPolicy` 使用的自定义角色授权表。
pub(crate) async fn load_custom_grants(state: &AppState) -> ApiResult<BTreeMap<String, RoleGrant>> {
    let mut grants = BTreeMap::new();
    for row in RoleRepository::from_database(state.pool.clone())
        .list()
        .await?
    {
        let permissions = parse_actions(&row.actions_json).into_iter().collect();
        grants.insert(
            row.code.clone(),
            RoleGrant {
                permissions,
                data_scope: RoleDataScope::parse(&row.data_scope).unwrap_or(RoleDataScope::OrgSelf),
            },
        );
    }
    Ok(grants)
}

fn is_super_role_codes(codes: &[String]) -> bool {
    codes
        .iter()
        .any(|code| code.eq_ignore_ascii_case(Role::SystemAdmin.code()))
}

/// 超级管理员判定：持有 `system_admin` 角色（该角色只能由系统内置账号拥有）。
pub(crate) fn is_super_admin(user: &UserRow) -> bool {
    is_super_role_codes(&role_codes(&user.roles))
}

pub(crate) fn require_super_admin(user: &UserRow) -> ApiResult<()> {
    if is_super_admin(user) {
        Ok(())
    } else {
        Err(ApiError::forbidden("仅超级管理员可以管理组织与角色"))
    }
}

fn validate_code(raw: &str) -> ApiResult<String> {
    let code = raw.trim().to_ascii_lowercase();
    let mut chars = code.chars();
    let Some(first) = chars.next() else {
        return Err(ApiError::bad_request("角色代码不能为空"));
    };
    if !first.is_ascii_lowercase()
        || code.len() < 2
        || code.len() > 32
        || !chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    {
        return Err(ApiError::bad_request(
            "角色代码需为 2-32 位小写字母/数字/下划线，且以字母开头（例如 warehouse_guard）",
        ));
    }
    if Role::parse(&code).is_some() {
        return Err(ApiError::conflict(format!("内置角色代码不可占用: {code}")));
    }
    Ok(code)
}

#[derive(Deserialize)]
pub struct RoleInput {
    #[serde(default)]
    pub code: Option<String>,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub actions: Vec<String>,
    #[serde(default)]
    pub data_scope: Option<String>,
}

struct ParsedRole {
    code: String,
    name: String,
    description: String,
    actions: Vec<Action>,
    data_scope: RoleDataScope,
}

fn parse_role_input(body: &RoleInput, existing_code: Option<&str>) -> ApiResult<ParsedRole> {
    let code = match existing_code {
        Some(code) => code.to_string(),
        None => validate_code(body.code.as_deref().unwrap_or(""))?,
    };
    let name = body.name.trim().to_string();
    if name.is_empty() || name.chars().count() > 64 {
        return Err(ApiError::bad_request("角色名称不能为空且不超过 64 个字符"));
    }
    let description = body.description.trim().chars().take(300).collect();
    let data_scope = match body.data_scope.as_deref() {
        Some(raw) => RoleDataScope::parse(raw).ok_or_else(|| {
            ApiError::bad_request("data_scope 仅支持 all / org_subtree / org_self / own")
        })?,
        None => RoleDataScope::OrgSelf,
    };
    let mut actions: Vec<Action> = Vec::new();
    for raw in &body.actions {
        let action = Action::parse(raw)
            .ok_or_else(|| ApiError::bad_request(format!("未知动作代码: {raw}")))?;
        if !actions.contains(&action) {
            actions.push(action);
        }
    }
    if actions.is_empty() {
        return Err(ApiError::bad_request("至少需要勾选一个权限动作"));
    }
    Ok(ParsedRole {
        code,
        name,
        description,
        actions,
        data_scope,
    })
}

fn actions_json(actions: &[Action]) -> String {
    let mut codes: Vec<&str> = actions.iter().map(|action| action.code()).collect();
    codes.sort_unstable();
    codes.dedup();
    serde_json::to_string(&codes).unwrap_or_else(|_| "[]".to_string())
}

async fn save_role(
    state: &AppState,
    parsed: &ParsedRole,
    created_at: i64,
    actor: &AuthUser,
    headers: &HeaderMap,
    is_create: bool,
) -> ApiResult<RoleEntry> {
    let now = now_epoch_ms();
    RoleRepository::from_database(state.pool.clone())
        .upsert(&RoleRecord {
            code: &parsed.code,
            name: &parsed.name,
            description: &parsed.description,
            actions_json: &actions_json(&parsed.actions),
            data_scope: parsed.data_scope.as_str(),
            created_at,
            updated_at: now,
        })
        .await?;
    audit::record(
        state,
        Some(actor),
        if is_create {
            "role.create"
        } else {
            "role.update"
        },
        &format!("role:{}", parsed.code),
        &format!(
            "name={} actions={} data_scope={}",
            parsed.name,
            actions_json(&parsed.actions),
            parsed.data_scope.as_str()
        ),
        &audit::client_ip(headers),
        "success",
    )
    .await;
    let row = RoleRepository::from_database(state.pool.clone())
        .get(&parsed.code)
        .await?
        .ok_or_else(|| ApiError::not_found("角色保存后读取失败"))?;
    Ok(custom_row_to_entry(&row))
}

/// `GET /api/roles`：全部角色（内置 + 自定义）。
pub async fn list(State(state): State<AppState>, _auth: AuthUser) -> ApiResult<Json<Value>> {
    let roles = load_catalog(&state).await?;
    Ok(Json(json!({
        "roles": roles.iter().map(RoleEntry::to_json).collect::<Vec<_>>(),
        "actions": Action::ALL.iter().map(|action| json!({
            "code": action.code(),
            "is_write": action.is_write(),
        })).collect::<Vec<_>>(),
    })))
}

/// `POST /api/roles`：新建自定义角色（仅超级管理员）。
pub async fn create(
    State(state): State<AppState>,
    auth: AuthUser,
    headers: HeaderMap,
    Json(mut body): Json<RoleInput>,
) -> ApiResult<Json<Value>> {
    require_super_admin(&auth.user)?;
    let repo = RoleRepository::from_database(state.pool.clone());
    // 角色代码默认由服务端生成（前端只让用户填名称/说明/权限/数据范围）；
    // 显式传入 code 仍被接受以兼容脚本/导入。
    if body.code.as_deref().map(str::trim).unwrap_or("").is_empty() {
        loop {
            let candidate = format!("role_{}", &Uuid::new_v4().simple().to_string()[..10]);
            if Role::parse(&candidate).is_none() && repo.get(&candidate).await?.is_none() {
                body.code = Some(candidate);
                break;
            }
        }
    }
    let parsed = parse_role_input(&body, None)?;
    if repo.get(&parsed.code).await?.is_some() {
        return Err(ApiError::conflict(format!(
            "角色代码已存在: {}",
            parsed.code
        )));
    }
    let entry = save_role(&state, &parsed, now_epoch_ms(), &auth, &headers, true).await?;
    Ok(Json(entry.to_json()))
}

/// `PUT /api/roles/{code}`：更新自定义角色名称/权限/数据范围（仅超级管理员）。
pub async fn update(
    State(state): State<AppState>,
    auth: AuthUser,
    headers: HeaderMap,
    Path(code): Path<String>,
    Json(body): Json<RoleInput>,
) -> ApiResult<Json<Value>> {
    require_super_admin(&auth.user)?;
    let code = code.trim().to_ascii_lowercase();
    if Role::parse(&code).is_some() {
        return Err(ApiError::bad_request("内置角色只读，不能修改"));
    }
    let repo = RoleRepository::from_database(state.pool.clone());
    let existing = repo
        .get(&code)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("自定义角色不存在: {code}")))?;
    let parsed = parse_role_input(&body, Some(&code))?;
    let entry = save_role(&state, &parsed, existing.created_at, &auth, &headers, false).await?;
    Ok(Json(entry.to_json()))
}

/// `DELETE /api/roles/{code}`：删除未被用户引用的自定义角色。
pub async fn delete(
    State(state): State<AppState>,
    auth: AuthUser,
    headers: HeaderMap,
    Path(code): Path<String>,
) -> ApiResult<Json<Value>> {
    require_super_admin(&auth.user)?;
    let code = code.trim().to_ascii_lowercase();
    if Role::parse(&code).is_some() {
        return Err(ApiError::bad_request("内置角色不可删除"));
    }
    let repo = RoleRepository::from_database(state.pool.clone());
    if repo.get(&code).await?.is_none() {
        return Err(ApiError::not_found(format!("自定义角色不存在: {code}")));
    }
    let users = UserRepository::from_database(state.pool.clone())
        .list_users(5000, 0)
        .await?;
    let used_by: Vec<String> = users
        .iter()
        .filter(|user| {
            role_codes(&user.roles)
                .iter()
                .any(|role| role.eq_ignore_ascii_case(&code))
        })
        .map(|user| user.username.clone())
        .collect();
    if !used_by.is_empty() {
        return Err(ApiError::conflict(format!(
            "角色仍被用户使用（{}），请先调整这些用户的角色",
            used_by.join("、")
        )));
    }
    repo.delete(&code).await?;
    audit::record(
        &state,
        Some(&auth),
        "role.delete",
        &format!("role:{code}"),
        "",
        &audit::client_ip(&headers),
        "success",
    )
    .await;
    Ok(Json(json!({ "deleted": true, "code": code })))
}
