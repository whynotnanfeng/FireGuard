//! 组织树、RBAC 与数据范围（M5-03/M5-04 核心逻辑）。
//!
//! 口径：
//! - 单租户 + 组织树；`tenant_id` 是多租户预留的可空字段，当前仅用于组织节点
//!   的一致性校验与可见性过滤，不参与任务/模型的持久化查询（下一 wave 在仓储层接线）。
//! - 角色权限矩阵：`SystemAdmin` 全权；`SecurityAdmin` 管规则/告警/配置；
//!   `AuditAdmin` 只读审计；`OrgAdmin` 管本组织任务/模型/告警；`Operator` 执行任务
//!   与处置告警；`Viewer` 只读。
//! - 数据范围取多角色最宽：`All > OrgSubtree > OrgSelf > Own`，无角色视为 `Own`
//!   （只能看到自己创建的任务，最小权限兜底）。
//! - 三员分立：同一用户不得同时具备 `SystemAdmin` 与 `AuditAdmin`；审计管理员不得
//!   持有任何写权限（含其权限矩阵被误配为可写的情况）。
//!
//! 本文件只做纯逻辑，不接数据库/HTTP；鉴权中间件与仓储可见性过滤在后续 wave 接线。

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};

/// 组织树节点。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrgNode {
    pub id: String,
    pub name: String,
    /// 父节点 id；根节点为 `None`。
    pub parent_id: Option<String>,
    /// 多租户预留；当前单租户场景为 `None`。
    pub tenant_id: Option<String>,
}

/// 组织树操作错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OrgError {
    EmptyId,
    DuplicateNode(String),
    MissingNode(String),
    MissingParent(String),
    /// 移动节点会导致环（移动到自身或后代之下）。
    CycleDetected(String),
    TenantMismatch {
        node_id: String,
        parent_id: String,
    },
    /// 非空组织树必须恰好有一个根。
    InvalidRootCount(usize),
}

impl fmt::Display for OrgError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OrgError::EmptyId => write!(f, "组织节点 id 不能为空"),
            OrgError::DuplicateNode(id) => write!(f, "组织节点已存在: {id}"),
            OrgError::MissingNode(id) => write!(f, "组织节点不存在: {id}"),
            OrgError::MissingParent(id) => write!(f, "父组织节点不存在: {id}"),
            OrgError::CycleDetected(id) => write!(f, "组织树出现环，涉及节点: {id}"),
            OrgError::TenantMismatch { node_id, parent_id } => {
                write!(f, "组织节点 {node_id} 与父节点 {parent_id} 的租户不一致")
            }
            OrgError::InvalidRootCount(roots) => {
                write!(f, "非空组织树必须恰好有一个根，当前为 {roots} 个")
            }
        }
    }
}

impl std::error::Error for OrgError {}

/// 组织树；`BTreeMap` 保证遍历与输出顺序稳定。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrgTree {
    pub nodes: BTreeMap<String, OrgNode>,
}

impl OrgTree {
    /// 新增节点：id 非空且唯一，父节点必须已存在，且父子租户一致。
    pub fn add(&mut self, node: OrgNode) -> Result<(), OrgError> {
        if node.id.trim().is_empty() {
            return Err(OrgError::EmptyId);
        }
        if self.nodes.contains_key(&node.id) {
            return Err(OrgError::DuplicateNode(node.id));
        }
        if let Some(parent_id) = &node.parent_id {
            let parent = self
                .nodes
                .get(parent_id)
                .ok_or_else(|| OrgError::MissingParent(parent_id.clone()))?;
            if parent.tenant_id != node.tenant_id {
                return Err(OrgError::TenantMismatch {
                    node_id: node.id,
                    parent_id: parent_id.clone(),
                });
            }
        }
        self.nodes.insert(node.id.clone(), node);
        Ok(())
    }

    /// 调整父节点。禁止移动到自身或自己的后代之下（避免环），父子租户必须一致。
    pub fn move_node(&mut self, id: &str, new_parent_id: Option<&str>) -> Result<(), OrgError> {
        let node_tenant = self
            .nodes
            .get(id)
            .ok_or_else(|| OrgError::MissingNode(id.to_string()))?
            .tenant_id
            .clone();

        if let Some(parent_id) = new_parent_id {
            let parent_tenant = self
                .nodes
                .get(parent_id)
                .ok_or_else(|| OrgError::MissingParent(parent_id.to_string()))?
                .tenant_id
                .clone();
            if parent_tenant != node_tenant {
                return Err(OrgError::TenantMismatch {
                    node_id: id.to_string(),
                    parent_id: parent_id.to_string(),
                });
            }
            if parent_id == id || self.subtree_ids(id).iter().any(|child| child == parent_id) {
                return Err(OrgError::CycleDetected(id.to_string()));
            }
        }

        if let Some(node) = self.nodes.get_mut(id) {
            node.parent_id = new_parent_id.map(str::to_string);
        }
        Ok(())
    }

    /// 直接子节点，按 id 升序。
    pub fn children(&self, id: &str) -> Vec<&OrgNode> {
        self.nodes
            .values()
            .filter(|node| node.parent_id.as_deref() == Some(id))
            .collect()
    }

    /// 子树 id（含自身），按 id 升序。
    pub fn subtree_ids(&self, id: &str) -> Vec<String> {
        if !self.nodes.contains_key(id) {
            return Vec::new();
        }
        let mut visited = BTreeSet::new();
        let mut stack = vec![id.to_string()];
        while let Some(current) = stack.pop() {
            if !visited.insert(current.clone()) {
                continue;
            }
            let child_ids: Vec<String> = self
                .nodes
                .values()
                .filter(|node| node.parent_id.as_deref() == Some(current.as_str()))
                .map(|node| node.id.clone())
                .collect();
            stack.extend(child_ids);
        }
        visited.into_iter().collect()
    }

    /// 祖先 id，最近的父节点在前，根节点在最后（不含自身）。
    pub fn ancestors(&self, id: &str) -> Vec<String> {
        let mut ancestors = Vec::new();
        let mut seen = BTreeSet::new();
        let mut current = self.nodes.get(id).and_then(|node| node.parent_id.clone());
        while let Some(parent_id) = current {
            if !seen.insert(parent_id.clone()) {
                break;
            }
            current = self
                .nodes
                .get(&parent_id)
                .and_then(|node| node.parent_id.clone());
            ancestors.push(parent_id);
        }
        ancestors
    }

    /// 从根到指定节点的完整路径（含两端）；节点不存在时返回空。
    pub fn path_ids(&self, id: &str) -> Vec<String> {
        if !self.nodes.contains_key(id) {
            return Vec::new();
        }
        let mut path = self.ancestors(id);
        path.reverse();
        path.push(id.to_string());
        path
    }

    /// 根节点 id；多根时返回 id 最小的一个（`validate` 会另行报错）。
    pub fn root_id(&self) -> Option<&str> {
        self.nodes
            .values()
            .find(|node| node.parent_id.is_none())
            .map(|node| node.id.as_str())
    }

    /// 校验整棵树：父节点存在、父子租户一致、无环、非空时恰好一个根。
    pub fn validate(&self) -> Result<(), OrgError> {
        if self.nodes.is_empty() {
            return Ok(());
        }

        let mut roots = 0usize;
        for node in self.nodes.values() {
            match &node.parent_id {
                None => roots += 1,
                Some(parent_id) => {
                    let parent = self
                        .nodes
                        .get(parent_id)
                        .ok_or_else(|| OrgError::MissingParent(parent_id.clone()))?;
                    if parent.tenant_id != node.tenant_id {
                        return Err(OrgError::TenantMismatch {
                            node_id: node.id.clone(),
                            parent_id: parent_id.clone(),
                        });
                    }
                }
            }
        }

        for node in self.nodes.values() {
            let mut seen = BTreeSet::new();
            let mut current = Some(node.id.as_str());
            while let Some(id) = current {
                if !seen.insert(id.to_string()) {
                    return Err(OrgError::CycleDetected(node.id.clone()));
                }
                current = self.nodes.get(id).and_then(|n| n.parent_id.as_deref());
            }
        }

        if roots != 1 {
            return Err(OrgError::InvalidRootCount(roots));
        }
        Ok(())
    }
}

/// 角色；三员分立体现为 `SystemAdmin` / `SecurityAdmin` / `AuditAdmin`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    SystemAdmin,
    SecurityAdmin,
    AuditAdmin,
    OrgAdmin,
    Operator,
    Viewer,
}

impl Role {
    /// 全部角色，供权限矩阵基准测试与角色代码校验使用。
    pub const ALL: [Role; 6] = [
        Role::SystemAdmin,
        Role::SecurityAdmin,
        Role::AuditAdmin,
        Role::OrgAdmin,
        Role::Operator,
        Role::Viewer,
    ];

    /// 角色代码（与 JWT/数据库 `roles` 字段一致的 snake_case 形式）。
    pub fn code(self) -> &'static str {
        match self {
            Role::SystemAdmin => "system_admin",
            Role::SecurityAdmin => "security_admin",
            Role::AuditAdmin => "audit_admin",
            Role::OrgAdmin => "org_admin",
            Role::Operator => "operator",
            Role::Viewer => "viewer",
        }
    }

    /// 内置角色中文名（角色管理/用户页共用，与前端标签一致）。
    pub fn display_name(self) -> &'static str {
        match self {
            Role::SystemAdmin => "超级管理员",
            Role::SecurityAdmin => "安全管理员",
            Role::AuditAdmin => "审计管理员",
            Role::OrgAdmin => "组织管理员",
            Role::Operator => "操作员",
            Role::Viewer => "只读用户",
        }
    }

    /// 内置角色职责说明。
    pub fn description(self) -> &'static str {
        match self {
            Role::SystemAdmin => "内置超级管理员专属：全部权限，管理用户、组织与自定义角色。",
            Role::SecurityAdmin => "安全策略负责人：管理告警规则，查看任务/模型/告警并处置告警。",
            Role::AuditAdmin => "审计只读：查看审计日志并校验审计链，不能修改业务数据。",
            Role::OrgAdmin => {
                "管理本组织及下级组织的用户（仅可分配非管理员角色）、任务、模型与告警。"
            }
            Role::Operator => "一线值班：创建/执行/停止任务，查看模型与规则，认领与办结告警。",
            Role::Viewer => "只读查看任务、模型、规则与告警，不能执行或修改。",
        }
    }

    /// 内置角色默认数据范围。
    pub fn default_data_scope(self) -> RoleDataScope {
        match self {
            Role::SystemAdmin | Role::SecurityAdmin | Role::AuditAdmin => RoleDataScope::All,
            Role::OrgAdmin => RoleDataScope::OrgSubtree,
            Role::Operator | Role::Viewer => RoleDataScope::OrgSelf,
        }
    }

    /// 解析角色代码；未知代码返回 `None`（调用方自行 warn 并忽略）。
    pub fn parse(code: &str) -> Option<Role> {
        match code.trim().to_ascii_lowercase().as_str() {
            "system_admin" => Some(Role::SystemAdmin),
            "security_admin" => Some(Role::SecurityAdmin),
            "audit_admin" => Some(Role::AuditAdmin),
            "org_admin" => Some(Role::OrgAdmin),
            "operator" => Some(Role::Operator),
            "viewer" => Some(Role::Viewer),
            _ => None,
        }
    }
}

/// 受控动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    TaskRead,
    TaskWrite,
    TaskDelete,
    ModelRead,
    ModelWrite,
    RuleRead,
    RuleWrite,
    AlertRead,
    AlertAck,
    UserManage,
    AuditRead,
    ConfigWrite,
    SystemManage,
}

impl Action {
    /// 全部动作，供权限矩阵基准测试与默认矩阵使用。
    pub const ALL: [Action; 13] = [
        Action::TaskRead,
        Action::TaskWrite,
        Action::TaskDelete,
        Action::ModelRead,
        Action::ModelWrite,
        Action::RuleRead,
        Action::RuleWrite,
        Action::AlertRead,
        Action::AlertAck,
        Action::UserManage,
        Action::AuditRead,
        Action::ConfigWrite,
        Action::SystemManage,
    ];

    /// 是否属于写操作（三员分立据此判断审计管理员是否越权）。
    pub fn is_write(self) -> bool {
        matches!(
            self,
            Action::TaskWrite
                | Action::TaskDelete
                | Action::ModelWrite
                | Action::RuleWrite
                | Action::AlertAck
                | Action::UserManage
                | Action::ConfigWrite
                | Action::SystemManage
        )
    }

    /// 解析动作代码（自定义角色权限勾选/JSON 反序列化）。
    pub fn parse(code: &str) -> Option<Action> {
        Action::ALL
            .iter()
            .copied()
            .find(|action| action.code().eq_ignore_ascii_case(code.trim()))
    }

    /// 动作代码（用于 403 响应与审计 detail）。
    pub fn code(self) -> &'static str {
        match self {
            Action::TaskRead => "task_read",
            Action::TaskWrite => "task_write",
            Action::TaskDelete => "task_delete",
            Action::ModelRead => "model_read",
            Action::ModelWrite => "model_write",
            Action::RuleRead => "rule_read",
            Action::RuleWrite => "rule_write",
            Action::AlertRead => "alert_read",
            Action::AlertAck => "alert_ack",
            Action::UserManage => "user_manage",
            Action::AuditRead => "audit_read",
            Action::ConfigWrite => "config_write",
            Action::SystemManage => "system_manage",
        }
    }
}

/// 角色配置的数据范围（自定义角色可选；内置角色使用固定默认值）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoleDataScope {
    /// 全部组织数据。
    All,
    /// 所属组织及下级组织。
    OrgSubtree,
    /// 仅所属组织。
    OrgSelf,
    /// 仅本人创建的数据。
    Own,
}

impl RoleDataScope {
    pub const ALL: [RoleDataScope; 4] = [
        RoleDataScope::All,
        RoleDataScope::OrgSubtree,
        RoleDataScope::OrgSelf,
        RoleDataScope::Own,
    ];

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "all" => Some(Self::All),
            "org_subtree" => Some(Self::OrgSubtree),
            "org_self" => Some(Self::OrgSelf),
            "own" => Some(Self::Own),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::OrgSubtree => "org_subtree",
            Self::OrgSelf => "org_self",
            Self::Own => "own",
        }
    }
}

/// 自定义角色授权：权限集合 + 数据范围。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleGrant {
    pub permissions: BTreeSet<Action>,
    #[serde(default = "default_role_scope")]
    pub data_scope: RoleDataScope,
}

fn default_role_scope() -> RoleDataScope {
    RoleDataScope::OrgSelf
}

/// 已认证主体；`tenant_id` / `org_id` 为空表示未绑定租户或组织。
///
/// `roles` 只包含可解析的内置角色（供三员分立等特判）；`role_codes` 保留全部
/// 角色代码（含自定义角色），权限求值时内置角色查默认矩阵、自定义角色查 `custom_roles`。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Principal {
    pub user_id: String,
    pub tenant_id: Option<String>,
    pub org_id: Option<String>,
    pub roles: Vec<Role>,
    #[serde(default)]
    pub role_codes: Vec<String>,
}

/// 数据可见范围；多角色取最宽。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataScope {
    /// 全部数据。
    All,
    /// 指定组织及其子树。
    OrgSubtree(String),
    /// 仅指定组织本身。
    OrgSelf(String),
    /// 仅本人创建的数据。
    Own,
}

impl DataScope {
    /// 范围宽度：All(3) > OrgSubtree(2) > OrgSelf(1) > Own(0)。
    pub fn rank(&self) -> u8 {
        match self {
            DataScope::All => 3,
            DataScope::OrgSubtree(_) => 2,
            DataScope::OrgSelf(_) => 1,
            DataScope::Own => 0,
        }
    }
}

/// 授权结论。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessDecision {
    Allowed,
    Denied(String),
}

impl AccessDecision {
    pub fn is_allowed(&self) -> bool {
        matches!(self, AccessDecision::Allowed)
    }
}

/// 三员分立违规项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SeparationViolation {
    /// 同一用户同时拥有系统管理员与审计管理员。
    SystemAndAudit { user_id: String },
    /// 审计管理员（或与其并存的角色）持有写权限。
    AuditorHasWrite {
        user_id: String,
        role: Role,
        action: Action,
    },
}

impl fmt::Display for SeparationViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SeparationViolation::SystemAndAudit { user_id } => {
                write!(f, "用户 {user_id} 同时拥有系统管理员与审计管理员角色")
            }
            SeparationViolation::AuditorHasWrite {
                user_id,
                role,
                action,
            } => write!(
                f,
                "用户 {user_id} 的审计管理员职责与 {role:?} 的写权限 {action:?} 冲突"
            ),
        }
    }
}

impl std::error::Error for SeparationViolation {}

/// RBAC 策略：组织树 + 角色权限矩阵。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RbacPolicy {
    pub tree: OrgTree,
    pub role_permissions: BTreeMap<Role, BTreeSet<Action>>,
    /// 自定义角色授权（key 为角色代码）。
    #[serde(default)]
    pub custom_roles: BTreeMap<String, RoleGrant>,
}

impl Default for RbacPolicy {
    fn default() -> Self {
        Self::new(OrgTree::default())
    }
}

impl RbacPolicy {
    pub fn new(tree: OrgTree) -> Self {
        Self {
            tree,
            role_permissions: Self::default_role_permissions(),
            custom_roles: BTreeMap::new(),
        }
    }

    /// 挂载自定义角色授权（由 API 层从 `role_definitions` 表加载）。
    pub fn with_custom_roles(mut self, custom_roles: BTreeMap<String, RoleGrant>) -> Self {
        self.custom_roles = custom_roles;
        self
    }

    /// 最小权限默认矩阵。
    pub fn default_role_permissions() -> BTreeMap<Role, BTreeSet<Action>> {
        let mut matrix = BTreeMap::new();
        matrix.insert(
            Role::SystemAdmin,
            Action::ALL.iter().copied().collect::<BTreeSet<_>>(),
        );
        matrix.insert(
            Role::SecurityAdmin,
            [
                Action::TaskRead,
                Action::ModelRead,
                Action::RuleRead,
                Action::RuleWrite,
                Action::AlertRead,
                Action::AlertAck,
                Action::ConfigWrite,
            ]
            .into_iter()
            .collect(),
        );
        matrix.insert(Role::AuditAdmin, [Action::AuditRead].into_iter().collect());
        matrix.insert(
            Role::OrgAdmin,
            [
                Action::TaskRead,
                Action::TaskWrite,
                Action::TaskDelete,
                Action::ModelRead,
                Action::ModelWrite,
                Action::RuleRead,
                Action::AlertRead,
                Action::AlertAck,
                // 组织管理员可在本组织内管理用户，但只能分配非管理员角色（接口层限制）。
                Action::UserManage,
            ]
            .into_iter()
            .collect(),
        );
        matrix.insert(
            Role::Operator,
            [
                Action::TaskRead,
                Action::TaskWrite,
                Action::ModelRead,
                Action::RuleRead,
                Action::AlertRead,
                Action::AlertAck,
            ]
            .into_iter()
            .collect(),
        );
        matrix.insert(
            Role::Viewer,
            [
                Action::TaskRead,
                Action::ModelRead,
                Action::RuleRead,
                Action::AlertRead,
            ]
            .into_iter()
            .collect(),
        );
        matrix
    }

    /// 单个角色的权限集；未配置视为空集。
    pub fn permissions_for(&self, role: Role) -> Option<&BTreeSet<Action>> {
        self.role_permissions.get(&role)
    }

    /// 主体全部角色的有效动作权限并集（内置角色 + 自定义角色）。
    pub fn effective_permissions(&self, principal: &Principal) -> BTreeSet<Action> {
        let mut out = BTreeSet::new();
        for role in &principal.roles {
            if let Some(permissions) = self.role_permissions.get(role) {
                out.extend(permissions.iter().copied());
            }
        }
        for code in self.effective_role_codes(principal) {
            if let Some(grant) = self.custom_roles.get(code) {
                out.extend(grant.permissions.iter().copied());
            }
        }
        out
    }

    fn effective_role_codes<'a>(&self, principal: &'a Principal) -> Vec<&'a str> {
        if principal.role_codes.is_empty() {
            principal
                .roles
                .iter()
                .map(|role| role.code())
                .collect::<Vec<_>>()
        } else {
            principal.role_codes.iter().map(String::as_str).collect()
        }
    }

    /// 动作级授权：任一角色命中即放行；无角色或未配置权限一律拒绝。
    pub fn authorize(&self, principal: &Principal, action: Action) -> AccessDecision {
        if principal.roles.is_empty() && principal.role_codes.is_empty() {
            return AccessDecision::Denied("主体没有任何角色".to_string());
        }
        if self.effective_permissions(principal).contains(&action) {
            return AccessDecision::Allowed;
        }
        AccessDecision::Denied(format!("角色权限不足以执行 {action:?}"))
    }

    /// 数据范围：按角色映射后取最宽；无角色为 `Own`。
    pub fn data_scope(&self, principal: &Principal) -> DataScope {
        let mut scope = DataScope::Own;
        for role in &principal.roles {
            scope = self.widen(scope, self.scope_for_role(*role, principal));
        }
        for code in self.effective_role_codes(principal) {
            if let Some(grant) = self.custom_roles.get(code) {
                let candidate = match grant.data_scope {
                    RoleDataScope::All => DataScope::All,
                    RoleDataScope::OrgSubtree => principal
                        .org_id
                        .clone()
                        .map(DataScope::OrgSubtree)
                        .unwrap_or(DataScope::Own),
                    RoleDataScope::OrgSelf => principal
                        .org_id
                        .clone()
                        .map(DataScope::OrgSelf)
                        .unwrap_or(DataScope::Own),
                    RoleDataScope::Own => DataScope::Own,
                };
                scope = self.widen(scope, candidate);
            }
        }
        scope
    }

    /// 任务可见性：结合数据范围与任务归属组织判断。
    ///
    /// 组织型范围下若任务未绑定组织，则退化为"仅创建者可见"，避免越权。
    pub fn can_see_task(
        &self,
        principal: &Principal,
        task_owner_id: &str,
        task_org_id: Option<&str>,
    ) -> bool {
        // 自己创建的任务永远可见/可操作（即使任务未绑定组织或组织已变更）。
        if task_owner_id == principal.user_id {
            return true;
        }
        match self.data_scope(principal) {
            DataScope::All => true,
            DataScope::OrgSubtree(_) => match task_org_id {
                Some(org_id) => self.visible_org_ids(principal).contains(org_id),
                None => false,
            },
            DataScope::OrgSelf(org_id) => task_org_id == Some(org_id.as_str()),
            DataScope::Own => false,
        }
    }

    /// 可见组织 id 集合；`All` 展开为全部节点，`OrgSubtree` 展开子树，`Own` 为空。
    pub fn visible_org_ids(&self, principal: &Principal) -> BTreeSet<String> {
        match self.data_scope(principal) {
            DataScope::All => self
                .tree
                .nodes
                .values()
                .filter(|node| self.tenant_visible(principal, node))
                .map(|node| node.id.clone())
                .collect(),
            DataScope::OrgSubtree(org_id) => self
                .tree
                .subtree_ids(&org_id)
                .into_iter()
                .filter(|id| {
                    self.tree
                        .nodes
                        .get(id)
                        .is_some_and(|node| self.tenant_visible(principal, node))
                })
                .collect(),
            DataScope::OrgSelf(org_id) => {
                let mut visible = BTreeSet::new();
                if self.tree.nodes.contains_key(&org_id) {
                    visible.insert(org_id);
                }
                visible
            }
            DataScope::Own => BTreeSet::new(),
        }
    }

    /// 收集主体全部三员分立违规；空表示合规。
    pub fn separation_violations(&self, principal: &Principal) -> Vec<SeparationViolation> {
        let mut violations = Vec::new();
        let has_system = principal.roles.contains(&Role::SystemAdmin);
        let has_audit = principal.roles.contains(&Role::AuditAdmin);

        if has_system && has_audit {
            violations.push(SeparationViolation::SystemAndAudit {
                user_id: principal.user_id.clone(),
            });
        }

        if has_audit {
            for role in &principal.roles {
                if let Some(permissions) = self.role_permissions.get(role) {
                    for action in permissions.iter().filter(|action| action.is_write()) {
                        violations.push(SeparationViolation::AuditorHasWrite {
                            user_id: principal.user_id.clone(),
                            role: *role,
                            action: *action,
                        });
                    }
                }
            }
            // 自定义角色与审计管理员并存时同样不能授予写权限。
            for code in self.effective_role_codes(principal) {
                if let Some(grant) = self.custom_roles.get(code) {
                    for action in grant.permissions.iter().filter(|action| action.is_write()) {
                        violations.push(SeparationViolation::AuditorHasWrite {
                            user_id: principal.user_id.clone(),
                            role: Role::AuditAdmin,
                            action: *action,
                        });
                    }
                }
            }
        }
        violations
    }

    /// 三员分立校验：返回第一条违规。
    pub fn validate_separation(&self, principal: &Principal) -> Result<(), SeparationViolation> {
        self.separation_violations(principal)
            .into_iter()
            .next()
            .map_or(Ok(()), Err)
    }

    fn scope_for_role(&self, role: Role, principal: &Principal) -> DataScope {
        match role {
            Role::SystemAdmin | Role::SecurityAdmin | Role::AuditAdmin => DataScope::All,
            Role::OrgAdmin => principal
                .org_id
                .clone()
                .map(DataScope::OrgSubtree)
                .unwrap_or(DataScope::Own),
            Role::Operator | Role::Viewer => principal
                .org_id
                .clone()
                .map(DataScope::OrgSelf)
                .unwrap_or(DataScope::Own),
        }
    }

    fn widen(&self, current: DataScope, candidate: DataScope) -> DataScope {
        if candidate.rank() > current.rank() {
            return candidate;
        }
        if candidate.rank() < current.rank() {
            return current;
        }
        match (current, candidate) {
            (DataScope::OrgSubtree(a), DataScope::OrgSubtree(b)) => {
                if self.tree.subtree_ids(&a).iter().any(|id| id == &b) {
                    DataScope::OrgSubtree(a)
                } else if self.tree.subtree_ids(&b).iter().any(|id| id == &a) {
                    DataScope::OrgSubtree(b)
                } else if a < b {
                    DataScope::OrgSubtree(a)
                } else {
                    DataScope::OrgSubtree(b)
                }
            }
            (DataScope::OrgSelf(a), DataScope::OrgSelf(b)) => {
                if a <= b {
                    DataScope::OrgSelf(a)
                } else {
                    DataScope::OrgSelf(b)
                }
            }
            (current, _) => current,
        }
    }

    fn tenant_visible(&self, principal: &Principal, node: &OrgNode) -> bool {
        match &principal.tenant_id {
            Some(tenant_id) => node.tenant_id.as_deref() == Some(tenant_id.as_str()),
            None => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: &str, parent: Option<&str>) -> OrgNode {
        OrgNode {
            id: id.to_string(),
            name: id.to_uppercase(),
            parent_id: parent.map(str::to_string),
            tenant_id: None,
        }
    }

    fn sample_tree() -> OrgTree {
        let mut tree = OrgTree::default();
        tree.add(node("root", None)).expect("添加根节点");
        tree.add(node("org-a", Some("root"))).expect("添加 org-a");
        tree.add(node("org-b", Some("root"))).expect("添加 org-b");
        tree.add(node("team-a1", Some("org-a")))
            .expect("添加 team-a1");
        tree.add(node("team-b1", Some("org-b")))
            .expect("添加 team-b1");
        tree
    }

    fn sample_policy() -> RbacPolicy {
        RbacPolicy::new(sample_tree())
    }

    fn principal(user: &str, org: Option<&str>, roles: Vec<Role>) -> Principal {
        let role_codes = roles.iter().map(|role| role.code().to_string()).collect();
        Principal {
            user_id: user.to_string(),
            tenant_id: None,
            org_id: org.map(str::to_string),
            roles,
            role_codes,
        }
    }

    #[test]
    fn add_links_parent_and_children_order() {
        let tree = sample_tree();
        let children: Vec<&str> = tree
            .children("root")
            .iter()
            .map(|node| node.id.as_str())
            .collect();
        assert_eq!(children, vec!["org-a", "org-b"]);
        assert!(tree.children("team-a1").is_empty());
        assert_eq!(tree.root_id(), Some("root"));
    }

    #[test]
    fn add_rejects_duplicate_and_missing_parent() {
        let mut tree = sample_tree();
        assert_eq!(
            tree.add(node("root", None)),
            Err(OrgError::DuplicateNode("root".to_string()))
        );
        assert_eq!(
            tree.add(node("orphan", Some("nope"))),
            Err(OrgError::MissingParent("nope".to_string()))
        );
        let mut empty = OrgTree::default();
        assert_eq!(empty.add(node("  ", None)), Err(OrgError::EmptyId));
    }

    #[test]
    fn move_node_updates_children() {
        let mut tree = sample_tree();
        tree.move_node("team-b1", Some("org-a")).expect("移动节点");
        let org_a_children: Vec<&str> = tree
            .children("org-a")
            .iter()
            .map(|node| node.id.as_str())
            .collect();
        assert_eq!(org_a_children, vec!["team-a1", "team-b1"]);
        assert!(tree.children("org-b").is_empty());
    }

    #[test]
    fn move_node_rejects_self_and_descendant() {
        let mut tree = sample_tree();
        assert_eq!(
            tree.move_node("org-a", Some("org-a")),
            Err(OrgError::CycleDetected("org-a".to_string()))
        );
        assert_eq!(
            tree.move_node("org-a", Some("team-a1")),
            Err(OrgError::CycleDetected("org-a".to_string()))
        );
    }

    #[test]
    fn move_node_rejects_missing_parent_and_tenant_mismatch() {
        let mut tree = sample_tree();
        assert_eq!(
            tree.move_node("team-a1", Some("ghost")),
            Err(OrgError::MissingParent("ghost".to_string()))
        );
        assert_eq!(
            tree.move_node("ghost", None),
            Err(OrgError::MissingNode("ghost".to_string()))
        );

        let mut tenant_tree = OrgTree::default();
        tenant_tree.nodes.insert(
            "root".into(),
            OrgNode {
                id: "root".into(),
                name: "root".into(),
                parent_id: None,
                tenant_id: Some("t1".into()),
            },
        );
        tenant_tree.nodes.insert(
            "child".into(),
            OrgNode {
                id: "child".into(),
                name: "child".into(),
                parent_id: Some("root".into()),
                tenant_id: Some("t2".into()),
            },
        );
        assert_eq!(
            tenant_tree.move_node("child", Some("root")),
            Err(OrgError::TenantMismatch {
                node_id: "child".into(),
                parent_id: "root".into(),
            })
        );
    }

    #[test]
    fn subtree_ancestors_and_path() {
        let tree = sample_tree();
        assert_eq!(
            tree.subtree_ids("org-a"),
            vec!["org-a".to_string(), "team-a1".to_string()]
        );
        assert_eq!(
            tree.subtree_ids("root"),
            vec![
                "org-a".to_string(),
                "org-b".to_string(),
                "root".to_string(),
                "team-a1".to_string(),
                "team-b1".to_string(),
            ]
        );
        assert!(tree.subtree_ids("ghost").is_empty());
        assert_eq!(
            tree.ancestors("team-a1"),
            vec!["org-a".to_string(), "root".to_string()]
        );
        assert_eq!(
            tree.path_ids("team-a1"),
            vec![
                "root".to_string(),
                "org-a".to_string(),
                "team-a1".to_string(),
            ]
        );
        assert!(tree.path_ids("ghost").is_empty());
    }

    #[test]
    fn validate_accepts_well_formed_tree() {
        assert_eq!(sample_tree().validate(), Ok(()));
        assert_eq!(OrgTree::default().validate(), Ok(()));
    }

    #[test]
    fn validate_detects_missing_parent() {
        let mut tree = OrgTree::default();
        tree.nodes
            .insert("solo".into(), node("solo", Some("ghost")));
        assert_eq!(
            tree.validate(),
            Err(OrgError::MissingParent("ghost".to_string()))
        );
    }

    #[test]
    fn validate_detects_cycle() {
        let mut tree = OrgTree::default();
        tree.nodes.insert("a".into(), node("a", Some("b")));
        tree.nodes.insert("b".into(), node("b", Some("a")));
        assert!(matches!(tree.validate(), Err(OrgError::CycleDetected(_))));
    }

    #[test]
    fn validate_detects_multiple_roots() {
        let mut tree = OrgTree::default();
        tree.add(node("root-1", None)).expect("添加根 1");
        tree.add(node("root-2", None)).expect("添加根 2");
        assert_eq!(tree.validate(), Err(OrgError::InvalidRootCount(2)));
    }

    #[test]
    fn validate_detects_tenant_mismatch() {
        let mut tree = OrgTree::default();
        tree.nodes.insert(
            "root".into(),
            OrgNode {
                id: "root".into(),
                name: "root".into(),
                parent_id: None,
                tenant_id: Some("t1".into()),
            },
        );
        tree.nodes.insert(
            "child".into(),
            OrgNode {
                id: "child".into(),
                name: "child".into(),
                parent_id: Some("root".into()),
                tenant_id: Some("t2".into()),
            },
        );
        assert_eq!(
            tree.validate(),
            Err(OrgError::TenantMismatch {
                node_id: "child".into(),
                parent_id: "root".into(),
            })
        );
    }

    #[test]
    fn system_admin_has_every_action() {
        let policy = sample_policy();
        let admin = principal("admin", None, vec![Role::SystemAdmin]);
        for action in Action::ALL {
            assert!(
                policy.authorize(&admin, action).is_allowed(),
                "SystemAdmin 应拥有 {action:?}"
            );
        }
    }

    #[test]
    fn viewer_is_read_only() {
        let policy = sample_policy();
        let viewer = principal("viewer", Some("org-a"), vec![Role::Viewer]);
        assert!(policy.authorize(&viewer, Action::TaskRead).is_allowed());
        for action in Action::ALL.into_iter().filter(|action| action.is_write()) {
            assert!(
                !policy.authorize(&viewer, action).is_allowed(),
                "Viewer 不应拥有 {action:?}"
            );
        }
    }

    #[test]
    fn audit_admin_can_only_read_audit() {
        let policy = sample_policy();
        let auditor = principal("auditor", None, vec![Role::AuditAdmin]);
        assert!(policy.authorize(&auditor, Action::AuditRead).is_allowed());
        assert!(!policy.authorize(&auditor, Action::TaskRead).is_allowed());
        assert!(!policy.authorize(&auditor, Action::TaskWrite).is_allowed());
    }

    #[test]
    fn anonymous_principal_is_denied() {
        let policy = sample_policy();
        let anonymous = principal("nobody", None, Vec::new());
        let decision = policy.authorize(&anonymous, Action::TaskRead);
        assert!(!decision.is_allowed());
        assert!(matches!(decision, AccessDecision::Denied(_)));
    }

    #[test]
    fn undefined_role_permissions_are_denied() {
        let mut policy = sample_policy();
        policy.role_permissions.clear();
        let viewer = principal("viewer", None, vec![Role::Viewer]);
        assert!(!policy.authorize(&viewer, Action::TaskRead).is_allowed());
    }

    #[test]
    fn widest_scope_wins_across_roles() {
        let policy = sample_policy();

        let org_admin_viewer = principal("u1", Some("org-a"), vec![Role::Viewer, Role::OrgAdmin]);
        assert_eq!(
            policy.data_scope(&org_admin_viewer),
            DataScope::OrgSubtree("org-a".to_string())
        );

        let admin_org = principal("u2", Some("org-a"), vec![Role::OrgAdmin, Role::SystemAdmin]);
        assert_eq!(policy.data_scope(&admin_org), DataScope::All);

        let operator = principal("u3", Some("org-a"), vec![Role::Operator]);
        assert_eq!(
            policy.data_scope(&operator),
            DataScope::OrgSelf("org-a".to_string())
        );
    }

    #[test]
    fn no_roles_scope_is_own() {
        let policy = sample_policy();
        let anonymous = principal("nobody", Some("org-a"), Vec::new());
        assert_eq!(policy.data_scope(&anonymous), DataScope::Own);
        assert!(policy.visible_org_ids(&anonymous).is_empty());
    }

    #[test]
    fn visible_org_ids_expands_subtree() {
        let policy = sample_policy();
        let org_admin = principal("u1", Some("org-a"), vec![Role::OrgAdmin]);
        let visible = policy.visible_org_ids(&org_admin);
        assert_eq!(
            visible,
            ["org-a".to_string(), "team-a1".to_string()]
                .into_iter()
                .collect::<BTreeSet<_>>()
        );
    }

    #[test]
    fn cross_org_task_is_invisible() {
        let policy = sample_policy();
        let org_admin = principal("u1", Some("org-a"), vec![Role::OrgAdmin]);
        assert!(policy.can_see_task(&org_admin, "u9", Some("team-a1")));
        assert!(policy.can_see_task(&org_admin, "u9", Some("org-a")));
        assert!(!policy.can_see_task(&org_admin, "u9", Some("team-b1")));
        assert!(!policy.can_see_task(&org_admin, "u9", None));
        assert!(policy.can_see_task(&org_admin, "u1", None));
    }

    #[test]
    fn own_scope_sees_only_owned_tasks() {
        let policy = sample_policy();
        let owner = principal("u1", None, vec![Role::Viewer]);
        assert!(policy.can_see_task(&owner, "u1", Some("org-a")));
        assert!(!policy.can_see_task(&owner, "u2", Some("org-a")));
    }

    #[test]
    fn tenant_isolation_filters_visible_orgs() {
        let mut tree = OrgTree::default();
        tree.nodes.insert(
            "t1-root".into(),
            OrgNode {
                id: "t1-root".into(),
                name: "t1".into(),
                parent_id: None,
                tenant_id: Some("t1".into()),
            },
        );
        tree.nodes.insert(
            "t2-root".into(),
            OrgNode {
                id: "t2-root".into(),
                name: "t2".into(),
                parent_id: None,
                tenant_id: Some("t2".into()),
            },
        );
        let policy = RbacPolicy::new(tree);
        let admin = Principal {
            user_id: "admin".into(),
            tenant_id: Some("t1".into()),
            org_id: None,
            roles: vec![Role::SystemAdmin],
            role_codes: vec!["system_admin".into()],
        };
        assert_eq!(
            policy.visible_org_ids(&admin),
            ["t1-root".to_string()].into_iter().collect::<BTreeSet<_>>()
        );
    }

    #[test]
    fn separation_flags_system_and_audit() {
        let policy = sample_policy();
        let conflicted = principal("u1", None, vec![Role::SystemAdmin, Role::AuditAdmin]);
        let violations = policy.separation_violations(&conflicted);
        assert!(violations
            .iter()
            .any(|v| matches!(v, SeparationViolation::SystemAndAudit { .. })));
        assert!(matches!(
            policy.validate_separation(&conflicted),
            Err(SeparationViolation::SystemAndAudit { .. })
        ));
    }

    #[test]
    fn separation_flags_auditor_with_write_permission() {
        let mut policy = sample_policy();
        policy
            .role_permissions
            .get_mut(&Role::AuditAdmin)
            .expect("审计管理员矩阵存在")
            .insert(Action::ConfigWrite);

        let auditor = principal("auditor", None, vec![Role::AuditAdmin]);
        let violations = policy.separation_violations(&auditor);
        assert_eq!(violations.len(), 1);
        assert!(matches!(
            violations[0],
            SeparationViolation::AuditorHasWrite {
                action: Action::ConfigWrite,
                ..
            }
        ));
        assert!(policy.validate_separation(&auditor).is_err());
    }

    #[test]
    fn clean_roles_pass_separation_check() {
        let policy = sample_policy();
        let clean = principal("u1", Some("org-a"), vec![Role::OrgAdmin, Role::Operator]);
        assert!(policy.separation_violations(&clean).is_empty());
        assert_eq!(policy.validate_separation(&clean), Ok(()));
    }
}
