//! 组织树 API（M5-03）与 RBAC 数据范围的公共装配。
//!
//! 组织树的结构校验（父节点存在、无环、父子租户一致、单根）全部复用
//! `fg_app::rbac::OrgTree`；本模块只负责读库、映射 HTTP 输入与写审计。
//! 仓储用空字符串表示“无父节点/无租户”，映射到 `OrgTree` 时转成 `None`。

use std::collections::BTreeMap;

use axum::extract::{Path, State};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::auth::AuthUser;
use crate::error::{ApiError, ApiResult};
use fg_app::rbac::{OrgError, OrgNode, OrgTree, RbacPolicy};
use fg_app::state::AppState;
use fg_domain::time::{fmt_db, now_beijing};
use fg_store::models::OrgRow;
use fg_store::repo::OrgRepository;

fn org_to_json(row: &OrgRow) -> Value {
    json!({
        "id": row.id,
        "name": row.name,
        "parent_id": none_if_empty(&row.parent_id),
        "tenant_id": none_if_empty(&row.tenant_id),
        "created_at": row.created_at,
    })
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
    Ok(RbacPolicy::new(tree_from_rows(&load_orgs(state).await?)))
}

pub async fn list(State(state): State<AppState>, _user: AuthUser) -> ApiResult<Json<Value>> {
    let rows = load_orgs(&state).await?;
    let items: Vec<Value> = rows.iter().map(org_to_json).collect();
    Ok(Json(json!({ "items": items })))
}

#[derive(Deserialize)]
pub struct OrgInput {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub parent_id: Option<String>,
    #[serde(default)]
    pub tenant_id: Option<String>,
}

/// 新增或更新组织节点。
///
/// - 新增：父节点必须存在，未显式给出 `tenant_id` 时继承父节点；
/// - 更新：只允许调整名称/父节点/租户，移动前校验不会形成环；
/// - 任何操作后整棵树都必须满足“恰好一个根 + 父子租户一致”。
pub async fn upsert(
    State(state): State<AppState>,
    AuthUser { user }: AuthUser,
    Json(body): Json<OrgInput>,
) -> ApiResult<Json<Value>> {
    let id = body.id.trim().to_string();
    let name = body.name.trim().to_string();
    if id.is_empty() {
        return Err(ApiError::bad_request("组织 id 不能为空"));
    }
    if name.is_empty() {
        return Err(ApiError::bad_request("组织名称不能为空"));
    }
    let parent_id = body
        .parent_id
        .as_ref()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());

    let repo = OrgRepository::from_database(state.pool.clone());
    let existing = repo.get(&id).await?;
    let rows = load_orgs(&state).await?;
    let mut tree = tree_from_rows(&rows);

    let (created_at, tenant_id) = if let Some(row) = &existing {
        // 已存在的节点：默认保留原租户，显式变更时按整棵树重新校验。
        let tenant = body
            .tenant_id
            .clone()
            .or_else(|| none_if_empty(&row.tenant_id));
        tree.move_node(&id, parent_id.as_deref())
            .map_err(org_error)?;
        if let Some(node) = tree.nodes.get_mut(&id) {
            node.name = name.clone();
            node.tenant_id = tenant.clone();
        }
        (row.created_at.clone(), tenant)
    } else {
        let tenant = match (&body.tenant_id, &parent_id) {
            (Some(tenant), _) => Some(tenant.trim().to_string()),
            (None, Some(parent)) => tree
                .nodes
                .get(parent)
                .ok_or_else(|| ApiError::bad_request(format!("父组织节点不存在: {parent}")))?
                .tenant_id
                .clone(),
            (None, None) => None,
        };
        tree.add(OrgNode {
            id: id.clone(),
            name: name.clone(),
            parent_id: parent_id.clone(),
            tenant_id: tenant.clone(),
        })
        .map_err(org_error)?;
        (fmt_db(now_beijing()), tenant)
    };

    // 空树 / 单根 / 父子一致；新增第二个根节点会被拒绝。
    tree.validate().map_err(org_error)?;

    let row = OrgRow {
        id: id.clone(),
        name,
        parent_id: parent_id.unwrap_or_default(),
        tenant_id: tenant_id.unwrap_or_default(),
        created_at,
    };
    repo.upsert(&row).await?;

    crate::audit::record_actor(
        &state,
        &user.id,
        &user.username,
        "organization.upsert",
        &id,
        "",
        "",
        "success",
    )
    .await;

    Ok(Json(org_to_json(&row)))
}

/// 删除组织节点；存在子节点时返回 409，避免留下悬空父子关系。
pub async fn delete(
    State(state): State<AppState>,
    AuthUser { user }: AuthUser,
    Path(org_id): Path<String>,
) -> ApiResult<Json<Value>> {
    let repo = OrgRepository::from_database(state.pool.clone());
    let rows = load_orgs(&state).await?;
    if !rows.iter().any(|row| row.id == org_id) {
        return Err(ApiError::not_found("Organization not found"));
    }
    if rows.iter().any(|row| row.parent_id == org_id.as_str()) {
        return Err(ApiError::conflict("组织下仍有子节点，不能删除"));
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
