//! 数据库行结构（与 SQLModel 表一一对应）。
//!
//! 时间列统一存 UTC epoch 毫秒（`i64`）；可空时间（会话开始/离开）用
//! `Option<i64>` 表达“无值”，避免 0 与真实时间混淆。

use sqlx::FromRow;

/// 检测值对象来自 `fg-domain`；这里重导出以保持 `fg_store::models::Detection`。
pub use fg_domain::Detection;

#[derive(Debug, Clone, FromRow)]
pub struct UserRow {
    pub id: String,
    pub username: String,
    pub password_hash: String,
    pub created_at: i64,
    /// 所属组织；空字符串表示未分配（单租户便携版默认）。
    pub org_id: String,
    /// 逗号分隔的角色代码（如 `system_admin,security_admin`）。
    pub roles: String,
}

/// 组织树节点。
///
/// `parent_id` 为空表示根节点；`tenant_id` 为单租户预留（便携版恒为空）。
#[derive(Debug, Clone, FromRow)]
pub struct OrgRow {
    pub id: String,
    pub name: String,
    pub parent_id: String,
    pub tenant_id: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, FromRow)]
pub struct ModelRow {
    pub id: String,
    pub user_id: String,
    pub name: String,
    pub format: String,
    pub input_types: String,
    pub file_path: String,
    pub description: String,
    pub status: String,
    pub label_config: Option<String>,
    pub default_threshold: f64,
    pub class_names: String,
    /// 创建时间（UTC epoch 毫秒）。
    pub created_at: i64,
}

#[derive(Debug, Clone, FromRow)]
pub struct TaskRow {
    pub id: String,
    pub user_id: String,
    pub name: String,
    pub task_type: String,
    pub input_types: String,
    pub source_path: String,
    pub source_type: String,
    pub description: String,
    pub status: String,
    pub progress: i64,
    pub error_msg: String,
    pub detection_config: String,
    pub use_gpu: i64,
    pub has_history: i64,
    pub cumulative_running_seconds: f64,
    pub session_start_time: Option<i64>,
    pub resolution_width: Option<i64>,
    pub resolution_height: Option<i64>,
    pub first_session_start_time: Option<i64>,
    pub session_count: i64,
    /// 任务配置版本号：模型绑定/阈值/融合参数每次热变更自增，供引擎热加载与审计追溯。
    pub config_version: i64,
    /// 数据范围：任务所属组织；空字符串表示不归属任何组织。
    pub org_id: String,
    /// 单租户预留字段（便携版恒为空）。
    pub tenant_id: String,
    /// 当前运行会话标识；用于跨进程续存的归属判断。
    pub session_id: String,
    /// 当前会话持有者（进程/worker 标识）；空表示无人持有。
    pub session_owner: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, FromRow)]
pub struct TaskModelRow {
    pub model_id: String,
    pub weight: f64,
    pub per_class_thresholds: String,
    pub enabled_classes: String,
    pub order_index: i64,
}

#[derive(Debug, Clone, FromRow)]
pub struct RecordRow {
    pub id: String,
    pub class_name: String,
    pub confidence: f64,
    #[sqlx(rename = "box")]
    pub bbox: String,
    pub detected_at: i64,
    pub abs_ms: Option<i64>,
    pub media_pts_ms: Option<i64>,
    pub model_id: String,
    pub model_version: String,
    pub modality: String,
    pub backend: String,
    pub output_kind: String,
}

/// 规则定义行。
///
/// `config_json` 保存调用方序列化的 `RuleDefinition`；`enabled` 列是权威开关，
/// 读取时以列为准（config_json 可能来自旧版本或人工编辑）。
#[derive(Debug, Clone, FromRow)]
pub struct RuleRow {
    pub id: String,
    pub name: String,
    pub enabled: i64,
    pub config_json: String,
    pub created_at: i64,
    pub updated_at: i64,
}

/// 自定义角色定义行（内置角色由代码提供，不落本表）。
#[derive(Debug, Clone, FromRow)]
pub struct RoleRow {
    pub code: String,
    pub name: String,
    pub description: String,
    pub actions_json: String,
    pub data_scope: String,
    pub created_at: i64,
    pub updated_at: i64,
}

/// 告警行。
///
/// `severity` / `status` 存 snake_case 文本，`evidence_json` 是字符串数组的 JSON；
/// `acked_by` 用空字符串表示未认领，`resolved_at_ms` 用 0 表示未解决。
#[derive(Debug, Clone, FromRow)]
pub struct AlertRow {
    pub id: String,
    pub dedupe_key: String,
    pub rule_id: String,
    pub task_id: String,
    pub severity: String,
    pub status: String,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub escalation_level: i64,
    pub hit_count: i64,
    pub evidence_json: String,
    pub acked_by: String,
    pub resolved_at_ms: i64,
    pub disposition: String,
    pub resolution_note: String,
    pub resolved_by: String,
    pub ack_at_ms: i64,
    pub timeline_json: String,
}

#[derive(Debug, Clone, FromRow)]
pub struct EventRow {
    pub id: String,
    pub track_id: i64,
    pub event_type: String,
    pub class_name: String,
    pub confidence: f64,
    #[sqlx(rename = "box")]
    pub bbox: String,
    pub entered_at: i64,
    pub left_at: Option<i64>,
    pub duration_ms: i64,
    pub max_confidence: f64,
    pub avg_confidence: f64,
    pub update_count: i64,
    pub model_id: String,
    pub model_version: String,
    pub modality: String,
    pub backend: String,
    pub output_kind: String,
    pub models: String,
}
