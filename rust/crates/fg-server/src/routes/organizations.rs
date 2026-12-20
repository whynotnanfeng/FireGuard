//! 组织树 API与 RBAC 数据范围的公共装配。
//!
//! 组织树的结构校验（父节点存在、无环、父子租户一致、单根）全部复用
//! `fg_app::rbac::OrgTree`；本模块只负责读库、映射 HTTP 输入与写审计。
//! 仓储用空字符串表示“无父节点/无租户”，映射到 `OrgTree` 时转成 `None`。

use std::collections::BTreeMap;

use axum::extract::{Path, State};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::auth::AuthUser;
use crate::error::{ApiError, ApiResult};
use fg_app::rbac::{OrgError, OrgNode, OrgTree, RbacPolicy};
use fg_app::state::AppState;
use fg_domain::time::{ms_to_iso, now_epoch_ms};
use fg_store::models::OrgRow;
use fg_store::repo::{OrgRepository, DEFAULT_ORG_ID, DEFAULT_ORG_NAME};

fn org_to_json(row: &OrgRow) -> Value {
    json!({
        "id": row.id,
        "name": row.name,
        "parent_id": none_if_empty(&row.parent_id),
        "tenant_id": none_if_empty(&row.tenant_id),
        "created_at": ms_to_iso(row.created_at),
        "system": row.id == DEFAULT_ORG_ID,
    })
}

/// 隐藏的默认根组织行（迁移 v12 已预置；旧库升级后同样存在）。
fn default_root_row() -> OrgRow {
    OrgRow {
        id: DEFAULT_ORG_ID.to_string(),
        name: DEFAULT_ORG_NAME.to_string(),
        parent_id: String::new(),
        tenant_id: String::new(),
        created_at: 0,
    }
}

/// 保证默认根组织存在：老库若因历史删除等原因缺失，在读取组织树前补回，
/// 否则父组织留空的新组织会没有可挂载的根。
async fn ensure_default_root(state: &AppState) -> ApiResult<()> {
    let repo = OrgRepository::from_database(state.pool.clone());
    if repo.get(DEFAULT_ORG_ID).await?.is_none() {
        repo.upsert(&default_root_row()).await?;
        // 原本的顶层组织挂回默认根组织，避免出现多个根。
        let rows = repo.list().await?;
        let mut tree = tree_from_rows(&rows);
        for row in rows {
            if row.id == DEFAULT_ORG_ID || !row.parent_id.trim().is_empty() {
                continue;
            }
            let _ = tree.move_node(&row.id, Some(DEFAULT_ORG_ID));
            let mut moved = row.clone();
            moved.parent_id = DEFAULT_ORG_ID.to_string();
            repo.upsert(&moved).await?;
        }
    }
    Ok(())
}

fn none_if_empty(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn org_error(err: OrgError) -> ApiError {
    ApiError::bad_request(err.to_string())
}

async fn load_orgs(state: &AppState) -> ApiResult<Vec<OrgRow>> {
    Ok(OrgRepository::from_database(state.pool.clone())
        .list()
        .await?)
}

/// 把仓储行还原成组织树；父节点缺失/环等结构问题在写入时校验，读取时尽力而为。
pub(crate) fn tree_from_rows(rows: &[OrgRow]) -> OrgTree {
    let nodes: BTreeMap<String, OrgNode> = rows
        .iter()
        .map(|row| {
            (
                row.id.clone(),
                OrgNode {
                    id: row.id.clone(),
                    name: row.name.clone(),
                    parent_id: none_if_empty(&row.parent_id),
                    tenant_id: none_if_empty(&row.tenant_id),
                },
            )
        })
        .collect();
    OrgTree { nodes }
}

/// 供中间件与任务/模型 handler 复用的策略对象（组织树 + 默认权限矩阵）。
pub(crate) async fn load_policy(state: &AppState) -> ApiResult<RbacPolicy> {
    let custom_roles = crate::routes::roles::load_custom_grants(state).await?;
    Ok(RbacPolicy::new(tree_from_rows(&load_orgs(state).await?)).with_custom_roles(custom_roles))
}

pub async fn list(State(state): State<AppState>, _user: AuthUser) -> ApiResult<Json<Value>> {
    ensure_default_root(&state).await?;
    let rows = load_orgs(&state).await?;
    // 成员数：组织页直接展示每个节点下的用户数量，便于管理员判断数据范围。
    let users = fg_store::repo::UserRepository::from_database(state.pool.clone())
        .list_users(5000, 0)
        .await?;
    let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for user in &users {
        let org = user.org_id.trim();
        if !org.is_empty() {
            *counts.entry(org.to_string()).or_default() += 1;
        }
    }
    // 隐藏的默认根组织不下发：它只作为顶层组织的挂载点，对管理员不可见。
    let items: Vec<Value> = rows
        .iter()
        .filter(|row| row.id != DEFAULT_ORG_ID)
        .map(|row| {
            let mut item = org_to_json(row);
            item["member_count"] = json!(counts.get(&row.id).copied().unwrap_or(0));
            item
        })
        .collect();
    Ok(Json(json!({ "items": items })))
}

#[derive(Deserialize)]
pub struct OrgInput {
    /// 新建时可留空，由服务端生成不可变 ID；显式传入时用于兼容导入/脚本。
    #[serde(default)]
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub parent_id: Option<String>,
    #[serde(default)]
    pub tenant_id: Option<String>,
}

/// 已校验的组织输入：新增与更新共用同一套字段规则，避免两条入口校验不一致。
struct ParsedOrgInput {
    id: String,
    name: String,
    parent_id: Option<String>,
    tenant_id: Option<String>,
}

fn parse_org_input(body: OrgInput) -> ApiResult<ParsedOrgInput> {
    let id = body.id.trim().to_string();
    let name = body.name.trim().to_string();
    if id.is_empty() {
        return Err(ApiError::bad_request("组织 id 不能为空"));
    }
    if id.chars().count() > 64 {
        return Err(ApiError::bad_request("组织 id 不能超过 64 个字符"));
    }
    if name.is_empty() {
        return Err(ApiError::bad_request("组织名称不能为空"));
    }
    if name.chars().count() > 128 {
        return Err(ApiError::bad_request("组织名称不能超过 128 个字符"));
    }
    let parent_id = body
        .parent_id
        .as_ref()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let tenant_id = body
        .tenant_id
        .as_ref()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    Ok(ParsedOrgInput {
        id,
        name,
        parent_id,
        tenant_id,
    })
}

/// 新增组织节点。
///
/// ID 唯一性由服务端校验：重复 ID 返回 409，不允许静默覆盖已有组织。
pub async fn create(
    State(state): State<AppState>,
    AuthUser { user }: AuthUser,
    Json(mut body): Json<OrgInput>,
) -> ApiResult<Json<Value>> {
    crate::routes::roles::require_super_admin(&user)?;
    ensure_default_root(&state).await?;
    let repo = OrgRepository::from_database(state.pool.clone());
    // 组织 ID 默认由服务端生成（用户只需填组织名称与父组织）；显式 ID 仍被接受以兼容脚本/导入。
    if body.id.trim().is_empty() {
        loop {
            let candidate = format!("org_{}", &Uuid::new_v4().simple().to_string()[..10]);
            if repo.get(&candidate).await?.is_none() {
                body.id = candidate;
                break;
            }
        }
    }
    let input = parse_org_input(body)?;
    if repo.get(&input.id).await?.is_some() {
        return Err(ApiError::conflict(format!("组织 ID 已存在: {}", input.id)));
    }

    let rows = load_orgs(&state).await?;
    let mut tree = tree_from_rows(&rows);
    // 父组织留空时默认挂载到隐藏的根组织，而不是直接成为新的根节点
    // （否则已有根组织时新建会报“非空组织树必须恰好有一个根”）。
    let parent_id = input
        .parent_id
        .clone()
        .unwrap_or_else(|| DEFAULT_ORG_ID.to_string());
    let tenant = match (&input.tenant_id, &parent_id) {
        (Some(tenant), _) => Some(tenant.clone()),
        (None, parent) => tree
            .nodes
            .get(parent)
            .ok_or_else(|| ApiError::bad_request(format!("父组织节点不存在: {parent}")))?
            .tenant_id
            .clone(),
    };
    tree.add(OrgNode {
        id: input.id.clone(),
        name: input.name.clone(),
        parent_id: Some(parent_id.clone()),
        tenant_id: tenant.clone(),
    })
    .map_err(org_error)?;
    // 空树 / 单根 / 父子一致校验。
    tree.validate().map_err(org_error)?;

    let row = OrgRow {
        id: input.id.clone(),
        name: input.name,
        parent_id,
        tenant_id: tenant.unwrap_or_default(),
        created_at: now_epoch_ms(),
    };
    repo.upsert(&row).await?;

    crate::audit::record_actor(
        &state,
        &user.id,
        &user.username,
        "organization.create",
        &row.id,
        "",
        "",
        "success",
    )
    .await;

    Ok(Json(org_to_json(&row)))
}

/// 更新组织节点：ID 不可变，只允许调整名称 / 父节点 / 租户。
pub async fn update(
    State(state): State<AppState>,
    AuthUser { user }: AuthUser,
    Path(org_id): Path<String>,
    Json(body): Json<OrgInput>,
) -> ApiResult<Json<Value>> {
    crate::routes::roles::require_super_admin(&user)?;
    // 内置隐藏根组织不允许修改（它只是顶层组织的挂载点）。
    if org_id == DEFAULT_ORG_ID {
        return Err(ApiError::bad_request("默认根组织为系统内置，不能修改"));
    }
    ensure_default_root(&state).await?;
    let body_id = body.id.trim().to_string();
    if !body_id.is_empty() && body_id != org_id {
        return Err(ApiError::bad_request("组织 ID 不可修改"));
    }
    let body = OrgInput {
        id: org_id.clone(),
        ..body
    };
    let input = parse_org_input(body)?;

    let repo = OrgRepository::from_database(state.pool.clone());
    let existing = repo
        .get(&org_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Organization not found"))?;
    let rows = load_orgs(&state).await?;
    let mut tree = tree_from_rows(&rows);

    // 未显式给出租户时保留原租户；显式变更后按整棵树重新校验。
    let tenant = input
        .tenant_id
        .clone()
        .or_else(|| none_if_empty(&existing.tenant_id));
    // 父组织留空同样挂回隐藏根组织，避免把节点移成新的根。
    let parent_id = input
        .parent_id
        .clone()
        .unwrap_or_else(|| DEFAULT_ORG_ID.to_string());
    tree.move_node(&org_id, Some(parent_id.as_str()))
        .map_err(org_error)?;
    if let Some(node) = tree.nodes.get_mut(&org_id) {
        node.name = input.name.clone();
        node.tenant_id = tenant.clone();
    }
    tree.validate().map_err(org_error)?;

    let row = OrgRow {
        id: org_id.clone(),
        name: input.name,
        parent_id,
        tenant_id: tenant.unwrap_or_default(),
        created_at: existing.created_at,
    };
    repo.upsert(&row).await?;

    crate::audit::record_actor(
        &state,
        &user.id,
        &user.username,
        "organization.update",
        &org_id,
        "",
        "",
        "success",
    )
    .await;

    Ok(Json(org_to_json(&row)))
}

/// 删除组织节点；存在子节点或仍被用户/任务引用时返回 409，避免留下悬空引用。
pub async fn delete(
    State(state): State<AppState>,
    AuthUser { user }: AuthUser,
    Path(org_id): Path<String>,
) -> ApiResult<Json<Value>> {
    crate::routes::roles::require_super_admin(&user)?;
    if org_id == DEFAULT_ORG_ID {
        return Err(ApiError::bad_request("默认根组织为系统内置，不能删除"));
    }
    let repo = OrgRepository::from_database(state.pool.clone());
    let rows = load_orgs(&state).await?;
    if !rows.iter().any(|row| row.id == org_id) {
        return Err(ApiError::not_found("Organization not found"));
    }
    if rows.iter().any(|row| row.parent_id == org_id.as_str()) {
        return Err(ApiError::conflict("组织下仍有子节点，不能删除"));
    }
    // 仍被用户或任务引用的组织不能删：删掉后用户/任务会留下指向不存在组织的 ID，
    // 界面只能显示一串孤立的组织 ID（曾出现过“删除组织后成员列表仍显示组织 ID”）。
    let users = repo.count_users(&org_id).await?;
    if users > 0 {
        return Err(ApiError::conflict(format!(
            "组织下仍有 {users} 个成员，请先调整成员所属组织后再删除"
        )));
    }
    let tasks = repo.count_tasks(&org_id).await?;
    if tasks > 0 {
        return Err(ApiError::conflict(format!(
            "组织下仍有 {tasks} 个任务，请先调整任务归属后再删除"
        )));
    }
    repo.delete(&org_id).await?;

    crate::audit::record_actor(
        &state,
        &user.id,
        &user.username,
        "organization.delete",
        &org_id,
        "",
        "",
        "success",
    )
    .await;

    Ok(Json(json!({ "ok": true, "id": org_id })))
}
