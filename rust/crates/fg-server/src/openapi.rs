//! OpenAPI 3.0.3 文档生成（P-C08）。
//!
//! 这里的 DTO 是**接口响应/请求形状的单一事实源**：字段与 `routes/**` 里
//! `json!` 构造（及 `fg-store` 行模型到 JSON 的映射）保持一致。修改任何路由的
//! 字段时，必须同步本文件并重新生成 `docs/api/openapi.json`：
//!
//! ```text
//! cargo run -p fg-server --example gen_openapi
//! ```
//!
//! WebSocket（`/ws/stream/{task_id}`、`/ws/notifications`）不在 OpenAPI 里描述；
//! 其消息结构以 `fg-contracts::events` 的类型化事件为准，`Event` 等 schema 也
//! 收录在 `components.schemas` 中供前端代码生成使用。

use std::collections::BTreeMap;

use schemars::gen::SchemaSettings;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

// ---------------------------------------------------------------------------
// 认证 / 用户 / 组织
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct LoginRequest {
    pub username: String,
    pub password: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct LoginResponse {
    pub access_token: String,
    /// 固定 `bearer`。
    pub token_type: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct MeResponse {
    pub id: String,
    pub username: String,
    pub org_id: Option<String>,
    pub roles: Vec<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TicketResponse {
    pub ticket: String,
    /// 票据有效期（秒）。
    pub expires_in: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RegisterResponse {
    pub id: String,
    pub username: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct UserSummary {
    pub id: String,
    pub username: String,
    pub org_id: Option<String>,
    pub roles: Vec<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct UserListResponse {
    pub total: i64,
    pub items: Vec<UserSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AccessUpdate {
    pub org_id: Option<String>,
    pub roles: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AccessUpdateResponse {
    pub id: String,
    pub org_id: Option<String>,
    pub roles: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Organization {
    pub id: String,
    pub name: String,
    pub parent_id: Option<String>,
    pub tenant_id: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct OrganizationInput {
    pub id: String,
    pub name: String,
    pub parent_id: Option<String>,
    pub tenant_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct OrganizationListResponse {
    pub items: Vec<Organization>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct OrganizationDeleteResponse {
    pub ok: bool,
    pub id: String,
}

// ---------------------------------------------------------------------------
// 任务
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TaskModelBindingView {
    pub model_id: String,
    pub model_name: Option<String>,
    pub weight: f64,
    pub per_class_thresholds: Option<Value>,
    pub enabled_classes: Option<Value>,
    pub order_index: i64,
}

/// 任务列表项，字段与 `routes/tasks::task_to_json` 一致。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TaskSummary {
    pub id: String,
    pub name: String,
    pub task_type: String,
    pub input_types: Vec<String>,
    /// 兼容字段：`task_models` 中 `order_index` 最小的主模型，无绑定时为空串。
    pub model_id: String,
    pub model_name: Option<String>,
    pub task_models: Option<Vec<TaskModelBindingView>>,
    pub source_type: String,
    pub source_path: String,
    pub description: String,
    pub status: String,
    pub progress: i64,
    pub error_msg: String,
    pub detection_config: Option<Value>,
    pub has_history: bool,
    pub cumulative_running_seconds: f64,
    pub session_start_time: Option<String>,
    pub first_session_start_time: Option<String>,
    pub session_count: i64,
    pub config_version: i64,
    pub resolution_width: Option<i64>,
    pub resolution_height: Option<i64>,
    pub created_at: String,
    pub updated_at: String,
}

/// 任务详情；当前与列表项同构（`GET /tasks/{id}`）。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TaskDetail {
    pub id: String,
    pub name: String,
    pub task_type: String,
    pub input_types: Vec<String>,
    pub model_id: String,
    pub model_name: Option<String>,
    pub task_models: Option<Vec<TaskModelBindingView>>,
    pub source_type: String,
    pub source_path: String,
    pub description: String,
    pub status: String,
    pub progress: i64,
    pub error_msg: String,
    pub detection_config: Option<Value>,
    pub has_history: bool,
    pub cumulative_running_seconds: f64,
    pub session_start_time: Option<String>,
    pub first_session_start_time: Option<String>,
    pub session_count: i64,
    pub config_version: i64,
    pub resolution_width: Option<i64>,
    pub resolution_height: Option<i64>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TaskListResponse {
    pub total: i64,
    pub items: Vec<TaskSummary>,
}

/// 任务创建使用 `multipart/form-data`；JSON 数组/对象字段以字符串形式提交。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TaskCreateRequest {
    pub name: String,
    /// `image` / `video` / `stream`。
    pub task_type: String,
    /// JSON 数组字符串，如 `["rgb"]` 或 `["rgb","ir"]`。
    pub input_types: String,
    pub source_type: String,
    /// `upload` 时省略；`url` / `rtsp` 时为分号分隔的源地址。
    pub source_url: Option<String>,
    /// 单模型时的模型 id（与 `model_ids` 二选一）。
    pub model_id: Option<String>,
    /// 多模型配置的 JSON 数组字符串。
    pub model_ids: Option<String>,
    pub description: Option<String>,
    pub threshold: Option<f64>,
    /// JSON 数组字符串：启用的类别 id。
    pub enabled_classes: Option<String>,
    /// JSON 对象字符串：`{class_id: threshold}`。
    pub category_thresholds: Option<String>,
    /// JSON 对象字符串：融合参数。
    pub fusion_config: Option<String>,
    pub record_retention_days: Option<f64>,
    pub video_retention_hours: Option<f64>,
    pub use_gpu: Option<bool>,
    /// `source_type=upload` 时上传的 RGB 文件（可多个）。
    pub rgb_files: Option<Vec<String>>,
    /// `source_type=upload` 时上传的 IR 文件（可多个）。
    pub ir_files: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TaskUpdateRequest {
    pub name: Option<String>,
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TaskModelBindingInput {
    pub model_id: String,
    pub weight: Option<f64>,
    pub per_class_thresholds: Option<Value>,
    pub enabled_classes: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TaskModelsUpdate {
    pub model_ids: Vec<TaskModelBindingInput>,
    /// 可选：仅合并 `global_threshold` / `fusion_config` / `categories`。
    pub detection_config: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DetectionConfigUpdate {
    pub detection_config: Value,
}

/// 通用操作结果（执行/停止/删除/配置更新等）。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct MessageResponse {
    pub message: String,
    pub position: Option<i64>,
    pub worker_id: Option<String>,
    pub config_version: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DetectionRecordLite {
    pub id: String,
    pub class_name: String,
    pub confidence: f64,
    /// `[x1, y1, x2, y2]`。
    #[serde(rename = "box")]
    pub r#box: Vec<i64>,
    pub detected_at: String,
    pub timestamp_ms: i64,
    pub media_pts_ms: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TaskSnapshotResponse {
    pub task: TaskDetail,
    /// 最近一条原始状态消息；无会话时为 `null`。
    pub last_status: Option<Value>,
    pub recent_detections: Vec<Value>,
    pub recent_records: Vec<DetectionRecordLite>,
    pub hls_ready: bool,
    pub has_history: bool,
    pub server_time: i64,
    pub ntp_offset_ms: f64,
    pub ntp_avg_offset_ms: f64,
    pub ntp_synced: bool,
    pub ntp_offset_stats: Option<Value>,
}

/// 检测记录（`GET /tasks/{id}/detection-records`）。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DetectionRecord {
    pub id: String,
    pub class_name: String,
    pub confidence: f64,
    /// `[x1, y1, x2, y2]`。
    #[serde(rename = "box")]
    pub r#box: Vec<i64>,
    pub detected_at: String,
    pub timestamp_ms: i64,
    pub media_pts_ms: Option<i64>,
    pub model_id: String,
    pub model_version: String,
    pub modality: String,
    pub backend: String,
    pub output_kind: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DetectionRecordListResponse {
    pub records: Vec<DetectionRecord>,
}

/// 跟踪事件（`GET /tasks/{id}/detection-events`），一目标一行。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DetectionEvent {
    pub id: String,
    pub track_id: i64,
    pub event_type: String,
    pub class_name: String,
    pub confidence: f64,
    /// `[x1, y1, x2, y2]`。
    #[serde(rename = "box")]
    pub r#box: Vec<i64>,
    pub entered_at: String,
    pub left_at: Option<String>,
    pub duration_ms: i64,
    pub max_confidence: f64,
    pub avg_confidence: f64,
    pub update_count: i64,
    pub model_id: String,
    pub model_version: String,
    pub modality: String,
    pub backend: String,
    pub output_kind: String,
    /// 参与融合的模型列表（JSON 字符串）。
    pub models: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DetectionEventListResponse {
    pub events: Vec<DetectionEvent>,
    pub total: i64,
    pub at_time: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DetectionBox {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    pub conf: f64,
    pub label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DetectionsFrame {
    pub timestamp: i64,
    pub timestamp_ms: i64,
    pub boxes: Vec<DetectionBox>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SessionMapEntry {
    pub index: i64,
    pub start_offset_sec: f64,
    pub start_abs_time_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct VideoSegment {
    pub filename: String,
    pub url: String,
    pub duration: f64,
    pub first_session_start_time: Option<String>,
    pub session_count: i64,
    pub session_map: Vec<SessionMapEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct VideosResponse {
    pub segments: Vec<VideoSegment>,
    pub total: i64,
    pub total_duration: f64,
    pub first_session_start_time: Option<String>,
    pub session_count: i64,
    pub session_map: Vec<SessionMapEntry>,
}

/// 文件任务结果；流任务在 `running` 时返回 `type=stream` + WebSocket 地址。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ResultResponse {
    #[serde(rename = "type")]
    pub kind: String,
    pub url: Option<String>,
    pub urls: Option<Vec<String>>,
    pub ir_urls: Option<Vec<String>>,
    pub filenames: Option<Vec<String>>,
    pub ir_filenames: Option<Vec<String>>,
    pub websocket_url: Option<String>,
    /// `{filename: boxes[]}`；流任务没有该字段。
    pub detections: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PlaybackLogRequest {
    pub event_type: Option<String>,
    pub timestamp: Option<Value>,
    pub details: Option<Value>,
}

// ---------------------------------------------------------------------------
// 模型
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ModelSummary {
    pub id: String,
    pub name: String,
    pub format: String,
    pub input_types: Vec<String>,
    pub description: String,
    pub status: String,
    pub label_config: Option<Value>,
    pub default_threshold: f64,
    pub class_names: Vec<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ModelListResponse {
    pub total: i64,
    pub items: Vec<ModelSummary>,
}

/// 模型上传（`multipart/form-data`）；`input_types`/`label_config` 为 JSON 字符串。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ModelUploadRequest {
    pub name: Option<String>,
    pub input_types: Option<String>,
    pub description: Option<String>,
    pub label_config: Option<String>,
    /// ONNX 文件（multipart 文件字段）。
    pub file: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ModelUpdateRequest {
    pub name: Option<String>,
    pub description: Option<String>,
    pub label_config: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ModelAnalyzeResponse {
    pub label_config: BTreeMap<String, String>,
    pub class_names: Vec<String>,
    pub default_threshold: f64,
}

// ---------------------------------------------------------------------------
// 告警 / 规则
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Alert {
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
    pub evidence: Vec<String>,
    pub acked_by: Option<String>,
    pub resolved_at_ms: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AlertListResponse {
    pub alerts: Vec<Alert>,
    pub total: i64,
    pub limit: i64,
    pub offset: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RulePolygon {
    /// 顶点数组，每个顶点为 `[x, y]`。
    pub points: Vec<[f32; 2]>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RuleCondition {
    pub class_name: String,
    pub min_confidence: f32,
    pub in_region: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RuleDefinition {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub target_classes: Vec<String>,
    pub region: Option<RulePolygon>,
    pub min_duration_ms: Option<i64>,
    pub min_count: Option<u32>,
    pub count_window_ms: Option<i64>,
    pub conditions: Vec<RuleCondition>,
    /// `all` / `any`。
    pub condition_logic: String,
    pub debounce_ms: i64,
    pub escalate_after_ms: Option<i64>,
    /// `info` / `warning` / `critical`。
    pub severity: String,
    /// 仅当数据库里的规则 JSON 损坏时出现。
    pub config_error: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RuleListResponse {
    pub rules: Vec<RuleDefinition>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RuleUpsertResponse {
    pub updated: i64,
    pub rules: Vec<RuleDefinition>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RuleUpsertRequest {
    pub rules: Vec<RuleDefinition>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RuleDeleteResponse {
    pub deleted: bool,
    pub id: String,
}

// ---------------------------------------------------------------------------
// 调度 / worker
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct WorkerCapabilitiesView {
    pub gpu_model: Option<String>,
    pub vram_mb: u64,
    pub execution_providers: Vec<String>,
    pub loaded_models: Vec<String>,
    pub max_stream_tasks: usize,
    pub max_file_tasks: usize,
    pub labels: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct WorkerView {
    pub worker_id: String,
    pub address: String,
    /// `ready` / `draining` / `unhealthy`。
    pub state: String,
    pub online: bool,
    pub last_heartbeat_ms: u64,
    pub heartbeat_age_ms: u64,
    pub capabilities: WorkerCapabilitiesView,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct WorkerListResponse {
    pub workers: Vec<WorkerView>,
    pub total: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct WorkerRegisterRequest {
    pub worker_id: String,
    pub address: String,
    pub capabilities: Option<WorkerCapabilitiesView>,
    /// `ready` / `draining` / `unhealthy`；缺省按 `ready`。
    pub state: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct WorkerHeartbeatResponse {
    pub ok: bool,
    pub worker_id: String,
    pub last_heartbeat_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DrainRequest {
    pub force: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DrainResponse {
    pub ok: bool,
    pub worker_id: String,
    pub state: String,
    pub force: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TaskRequirementView {
    pub task_id: String,
    /// `stream` / `file`。
    pub kind: String,
    pub models: Vec<String>,
    pub gpu_required: bool,
    pub vram_need_mb: u64,
    pub priority: u8,
    pub tenant: String,
    pub preferred_labels: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Assignment {
    pub task_id: String,
    pub worker_id: String,
    pub score: i64,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AssignmentListResponse {
    pub assignments: Vec<Assignment>,
    pub total: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PendingListResponse {
    pub pending: Vec<TaskRequirementView>,
    pub total: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct FailoverDecision {
    pub task_id: String,
    pub requirement: TaskRequirementView,
    pub previous_worker: Option<String>,
    /// `{"reassigned": Assignment}` 或 `{"pending": {"reason": "..."}}`。
    pub outcome: Value,
}

/// `POST /scheduler/failover` 的响应。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct FailoverResult {
    pub decisions: Vec<FailoverDecision>,
    pub reassigned: i64,
    pub pending: i64,
    pub total: i64,
}

// ---------------------------------------------------------------------------
// 审计 / 系统
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AuditEntry {
    pub id: String,
    pub occurred_at_ms: i64,
    pub user_id: String,
    pub username: String,
    pub action: String,
    pub resource: String,
    pub detail: String,
    pub ip: String,
    pub result: String,
    pub seq: i64,
    pub prev_hash: String,
    pub hash: String,
    pub entry_digest: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AuditVerifyResult {
    pub ok: bool,
    pub tampered_positions: Vec<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ErrorResponse {
    pub detail: String,
    pub retry_after_secs: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct HealthResponse {
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ReadyChecks {
    pub database: bool,
    pub data_dir: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ReadyResponse {
    pub ready: bool,
    pub checks: ReadyChecks,
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct HeartbeatResponse {
    pub ok: bool,
    pub keep_alive: bool,
    pub busy: bool,
    pub idle_timeout_secs: u64,
}

// ---------------------------------------------------------------------------
// Schema 采集与文档装配
// ---------------------------------------------------------------------------

/// 收集所有需要在 `components.schemas` 中出现的类型。
fn component_schemas() -> Value {
    let mut generator = SchemaSettings::openapi3().into_generator();

    // 逐个登记：`subschema_for` 会把类型及其递归依赖写入 generator 的 definitions。
    macro_rules! collect {
        ($($ty:ty),* $(,)?) => {
            $( let _ = generator.subschema_for::<$ty>(); )*
        };
    }

    collect!(
        LoginRequest,
        LoginResponse,
        MeResponse,
        TicketResponse,
        RegisterResponse,
        UserSummary,
        UserListResponse,
        AccessUpdate,
        AccessUpdateResponse,
        Organization,
        OrganizationInput,
        OrganizationListResponse,
        OrganizationDeleteResponse,
        TaskModelBindingView,
        TaskSummary,
        TaskDetail,
        TaskListResponse,
        TaskCreateRequest,
        TaskUpdateRequest,
        TaskModelBindingInput,
        TaskModelsUpdate,
        DetectionConfigUpdate,
        MessageResponse,
        DetectionRecordLite,
        TaskSnapshotResponse,
        DetectionRecord,
        DetectionRecordListResponse,
        DetectionEvent,
        DetectionEventListResponse,
        DetectionBox,
        DetectionsFrame,
        SessionMapEntry,
        VideoSegment,
        VideosResponse,
        ResultResponse,
        PlaybackLogRequest,
        ModelSummary,
        ModelListResponse,
        ModelUploadRequest,
        ModelUpdateRequest,
        ModelAnalyzeResponse,
        Alert,
        AlertListResponse,
        RulePolygon,
        RuleCondition,
        RuleDefinition,
        RuleListResponse,
        RuleUpsertResponse,
        RuleUpsertRequest,
        RuleDeleteResponse,
        WorkerCapabilitiesView,
        WorkerView,
        WorkerListResponse,
        WorkerRegisterRequest,
        WorkerHeartbeatResponse,
        DrainRequest,
        DrainResponse,
        TaskRequirementView,
        Assignment,
        AssignmentListResponse,
        PendingListResponse,
        FailoverDecision,
        FailoverResult,
        AuditEntry,
        AuditVerifyResult,
        ErrorResponse,
        HealthResponse,
        ReadyChecks,
        ReadyResponse,
        HeartbeatResponse,
        // WS 事件契约：不建 path，但 schema 供前端/调度客户端生成类型。
        fg_contracts::events::Event,
    );

    // 任意取一个已登记类型即可拿到累积的 definitions。
    let root = generator.root_schema_for::<ErrorResponse>();
    serde_json::to_value(&root.definitions).unwrap_or_else(|_| json!({}))
}

fn ref_schema(name: &str) -> Value {
    json!({ "$ref": format!("#/components/schemas/{name}") })
}

fn json_content(schema: Value) -> Value {
    json!({ "application/json": { "schema": schema } })
}

fn response(description: &str, schema_name: &str) -> Value {
    json!({ "description": description, "content": json_content(ref_schema(schema_name)) })
}

fn binary_response(description: &str, media_type: &str) -> Value {
    json!({
        "description": description,
        "content": { media_type: { "schema": { "type": "string", "format": "binary" } } },
    })
}

fn text_response(description: &str) -> Value {
    json!({
        "description": description,
        "content": { "text/plain": { "schema": { "type": "string" } } },
    })
}

fn json_body(schema_name: &str) -> Value {
    json!({ "required": true, "content": json_content(ref_schema(schema_name)) })
}

fn multipart_body(schema_name: &str) -> Value {
    json!({
        "required": true,
        "content": { "multipart/form-data": { "schema": ref_schema(schema_name) } },
    })
}

/// `PUT /rules` 同时接受裸数组与 `{rules: [...]}`。
fn rule_upsert_body() -> Value {
    let item = ref_schema("RuleDefinition");
    json!({
        "required": true,
        "content": { "application/json": { "schema": {
            "oneOf": [
                { "type": "array", "items": item.clone() },
                {
                    "type": "object",
                    "required": ["rules"],
                    "properties": { "rules": { "type": "array", "items": item } },
                },
            ],
        } } },
    })
}

fn path_param(name: &str, description: &str) -> Value {
    json!({
        "name": name,
        "in": "path",
        "required": true,
        "description": description,
        "schema": { "type": "string" },
    })
}

fn query_param(name: &str, kind: &str, description: &str) -> Value {
    json!({
        "name": name,
        "in": "query",
        "required": false,
        "description": description,
        "schema": { "type": kind },
    })
}

fn required_query_param(name: &str, kind: &str, description: &str) -> Value {
    json!({
        "name": name,
        "in": "query",
        "required": true,
        "description": description,
        "schema": { "type": kind },
    })
}

fn responses(ok: Value) -> Value {
    json!({ "200": ok, "default": response("错误响应", "ErrorResponse") })
}

fn anonymous(mut operation: Value) -> Value {
    operation["security"] = json!([]);
    operation
}

fn operation(summary: &str, tag: &str, ok: Value) -> Value {
    json!({
        "summary": summary,
        "tags": [tag],
        "responses": responses(ok),
    })
}

fn with_params(mut operation: Value, params: Vec<Value>) -> Value {
    if !params.is_empty() {
        operation["parameters"] = Value::Array(params);
    }
    operation
}

fn with_body(mut operation: Value, body: Value) -> Value {
    operation["requestBody"] = body;
    operation
}

/// 构建 OpenAPI 3.0.3 文档。
pub fn build_openapi() -> Value {
    let mut paths = Map::new();

    // ---- 认证 ----
    paths.insert(
        "/auth/register".into(),
        json!({
            "post": anonymous(with_body(
                operation("注册账号（仅空库首启或显式放开时可用）", "auth", response("创建成功", "RegisterResponse")),
                json_body("LoginRequest"),
            )),
        }),
    );
    paths.insert(
        "/auth/login".into(),
        json!({
            "post": anonymous(with_body(
                operation("账号密码登录，返回 JWT 并下发媒体 Cookie", "auth", response("登录成功", "LoginResponse")),
                json_body("LoginRequest"),
            )),
        }),
    );
    paths.insert(
        "/auth/me".into(),
        json!({ "get": operation("当前登录用户", "auth", response("当前用户", "MeResponse")) }),
    );
    paths.insert(
        "/auth/media-ticket".into(),
        json!({ "post": operation("签发 60 秒媒体票据（HLS/结果 ?token=）", "auth", response("票据", "TicketResponse")) }),
    );
    paths.insert(
        "/auth/ws-ticket".into(),
        json!({ "post": operation("签发 60 秒 WebSocket 握手票据", "auth", response("票据", "TicketResponse")) }),
    );

    // ---- 任务 ----
    paths.insert(
        "/tasks".into(),
        json!({
            "get": with_params(
                operation("任务列表（按数据范围过滤）", "tasks", response("任务分页", "TaskListResponse")),
                vec![
                    query_param("skip", "integer", "跳过的条数"),
                    query_param("limit", "integer", "每页条数（1-200）"),
                    query_param("status", "string", "任务状态"),
                    query_param("search", "string", "名称/描述模糊搜索"),
                    query_param("task_type", "string", "image / video / stream"),
                    query_param("model_id", "string", "按绑定模型过滤"),
                    query_param("description", "string", "描述模糊搜索"),
                    query_param("date_from", "string", "创建时间下界（ISO8601）"),
                    query_param("date_to", "string", "创建时间上界（ISO8601）"),
                ],
            ),
            "post": with_body(
                operation("创建任务（multipart）", "tasks", response("创建成功", "TaskDetail")),
                multipart_body("TaskCreateRequest"),
            ),
        }),
    );
    paths.insert(
        "/tasks/{task_id}".into(),
        json!({
            "get": with_params(
                operation("任务详情", "tasks", response("任务详情", "TaskDetail")),
                vec![path_param("task_id", "任务 ID")],
            ),
            "put": with_params(
                with_body(
                    operation("修改名称/描述（仅 pending）", "tasks", response("更新后的任务", "TaskDetail")),
                    json_body("TaskUpdateRequest"),
                ),
                vec![path_param("task_id", "任务 ID")],
            ),
            "delete": with_params(
                operation("删除任务（停止并清空历史）", "tasks", response("已删除", "MessageResponse")),
                vec![path_param("task_id", "任务 ID")],
            ),
        }),
    );
    paths.insert(
        "/tasks/{task_id}/execute".into(),
        json!({
            "post": with_params(
                operation("执行/续存任务", "tasks", response("已启动或已派发", "MessageResponse")),
                vec![path_param("task_id", "任务 ID")],
            ),
        }),
    );
    paths.insert(
        "/tasks/{task_id}/stop".into(),
        json!({
            "post": with_params(
                operation("停止任务（流任务保留历史）", "tasks", response("已停止", "MessageResponse")),
                vec![path_param("task_id", "任务 ID")],
            ),
        }),
    );
    paths.insert(
        "/tasks/{task_id}/models".into(),
        json!({
            "put": with_params(
                with_body(
                    operation("热变更模型绑定/权重/阈值", "tasks", response("更新后的任务", "TaskDetail")),
                    json_body("TaskModelsUpdate"),
                ),
                vec![path_param("task_id", "任务 ID")],
            ),
        }),
    );
    paths.insert(
        "/tasks/{task_id}/detection-config".into(),
        json!({
            "put": with_params(
                with_body(
                    operation("更新检测配置（阈值/融合参数）", "tasks", response("已更新", "MessageResponse")),
                    json_body("DetectionConfigUpdate"),
                ),
                vec![path_param("task_id", "任务 ID")],
            ),
        }),
    );
    paths.insert(
        "/tasks/{task_id}/snapshot".into(),
        json!({
            "get": with_params(
                operation("监控页快照（任务+最近记录+状态）", "tasks", response("快照", "TaskSnapshotResponse")),
                vec![path_param("task_id", "任务 ID")],
            ),
        }),
    );
    paths.insert(
        "/tasks/{task_id}/result".into(),
        json!({
            "get": with_params(
                operation("任务结果（文件结果或流 WebSocket 地址）", "tasks", response("结果", "ResultResponse")),
                vec![path_param("task_id", "任务 ID")],
            ),
        }),
    );
    paths.insert(
        "/tasks/{task_id}/detections".into(),
        json!({
            "get": with_params(
                operation("按时间窗口取检测框帧", "tasks", json!({
                    "description": "检测帧数组",
                    "content": { "application/json": { "schema": {
                        "type": "array",
                        "items": ref_schema("DetectionsFrame"),
                    } } },
                })),
                vec![
                    path_param("task_id", "任务 ID"),
                    required_query_param("start_time", "integer", "起始时间（epoch 毫秒）"),
                    required_query_param("end_time", "integer", "结束时间（epoch 毫秒）"),
                ],
            ),
        }),
    );
    paths.insert(
        "/tasks/{task_id}/detection-records".into(),
        json!({
            "get": with_params(
                operation("检测记录分页", "tasks", response("检测记录", "DetectionRecordListResponse")),
                vec![
                    path_param("task_id", "任务 ID"),
                    query_param("skip", "integer", "跳过的条数"),
                    query_param("limit", "integer", "每页条数（1-5000）"),
                    query_param("order", "string", "asc / desc"),
                    query_param("start_time", "string", "起始时间（ISO8601）"),
                    query_param("end_time", "string", "结束时间（ISO8601）"),
                ],
            ),
        }),
    );
    paths.insert(
        "/tasks/{task_id}/detection-events".into(),
        json!({
            "get": with_params(
                operation("跟踪事件分页（一目标一行）", "tasks", response("跟踪事件", "DetectionEventListResponse")),
                vec![
                    path_param("task_id", "任务 ID"),
                    query_param("skip", "integer", "跳过的条数"),
                    query_param("limit", "integer", "每页条数（1-2000）"),
                    query_param("event_type", "string", "enter / leave / alert / info / warning"),
                    query_param("class_name", "string", "按类别过滤"),
                    query_param("order", "string", "asc / desc"),
                    query_param("at_time", "integer", "历史还原时刻（epoch 毫秒）"),
                ],
            ),
        }),
    );
    paths.insert(
        "/tasks/{task_id}/videos".into(),
        json!({
            "get": with_params(
                operation("历史录像摘要/分片", "tasks", response("录像信息", "VideosResponse")),
                vec![
                    path_param("task_id", "任务 ID"),
                    query_param("start_sec", "number", "起始偏移（秒）"),
                    query_param("end_sec", "number", "结束偏移（秒）"),
                    query_param("offset", "integer", "分片起始下标"),
                    query_param("limit", "integer", "分片条数（1-20000）"),
                    query_param("include_segments", "boolean", "是否返回分片明细"),
                ],
            ),
        }),
    );
    paths.insert(
        "/tasks/{task_id}/download".into(),
        json!({
            "get": with_params(
                operation("导出任务证据 zip（含清单校验）", "tasks", binary_response("zip 包", "application/zip")),
                vec![path_param("task_id", "任务 ID")],
            ),
        }),
    );
    paths.insert(
        "/tasks/{task_id}/playback-log".into(),
        json!({
            "post": with_params(
                with_body(
                    operation("上报回放日志", "tasks", response("已记录", "MessageResponse")),
                    json_body("PlaybackLogRequest"),
                ),
                vec![path_param("task_id", "任务 ID")],
            ),
        }),
    );

    // ---- 模型 ----
    paths.insert(
        "/models".into(),
        json!({
            "get": with_params(
                operation("模型列表", "models", response("模型分页", "ModelListResponse")),
                vec![
                    query_param("skip", "integer", "跳过的条数"),
                    query_param("limit", "integer", "每页条数（1-500）"),
                ],
            ),
            "post": with_body(
                operation("上传模型（multipart，解析元数据）", "models", response("创建成功", "ModelSummary")),
                multipart_body("ModelUploadRequest"),
            ),
        }),
    );
    paths.insert(
        "/models/analyze".into(),
        json!({
            "post": with_body(
                operation("解析模型文件元数据（不上传）", "models", response("解析结果", "ModelAnalyzeResponse")),
                multipart_body("ModelUploadRequest"),
            ),
        }),
    );
    paths.insert(
        "/models/{model_id}".into(),
        json!({
            "get": with_params(
                operation("模型详情", "models", response("模型", "ModelSummary")),
                vec![path_param("model_id", "模型 ID")],
            ),
            "put": with_params(
                with_body(
                    operation("更新模型元数据", "models", response("更新后的模型", "ModelSummary")),
                    json_body("ModelUpdateRequest"),
                ),
                vec![path_param("model_id", "模型 ID")],
            ),
            "delete": with_params(
                operation("删除模型（被任务引用时 409）", "models", response("已删除", "MessageResponse")),
                vec![path_param("model_id", "模型 ID")],
            ),
        }),
    );

    // ---- 告警 ----
    paths.insert(
        "/alerts".into(),
        json!({
            "get": with_params(
                operation("告警列表", "alerts", response("告警分页", "AlertListResponse")),
                vec![
                    query_param("status", "string", "new / acked / investigating / resolved"),
                    query_param("task_id", "string", "按任务过滤"),
                    query_param("limit", "integer", "每页条数（1-500）"),
                    query_param("offset", "integer", "偏移"),
                ],
            ),
        }),
    );
    for action in ["ack", "investigate", "resolve"] {
        paths.insert(
            format!("/alerts/{{alert_id}}/{action}"),
            json!({
                "post": with_params(
                    operation(&format!("告警处置：{action}"), "alerts", response("更新后的告警", "Alert")),
                    vec![path_param("alert_id", "告警 ID")],
                ),
            }),
        );
    }

    // ---- 规则 ----
    paths.insert(
        "/rules".into(),
        json!({
            "get": operation("规则列表（含禁用项）", "rules", response("规则", "RuleListResponse")),
            "put": with_body(
                operation("批量覆盖规则（裸数组或 {rules: []}）", "rules", response("已更新", "RuleUpsertResponse")),
                rule_upsert_body(),
            ),
        }),
    );
    paths.insert(
        "/rules/{rule_id}".into(),
        json!({
            "delete": with_params(
                operation("删除规则", "rules", response("已删除", "RuleDeleteResponse")),
                vec![path_param("rule_id", "规则 ID")],
            ),
        }),
    );

    // ---- 用户 / 组织 ----
    paths.insert(
        "/users".into(),
        json!({
            "get": with_params(
                operation("用户列表", "users", response("用户分页", "UserListResponse")),
                vec![
                    query_param("limit", "integer", "每页条数（1-500）"),
                    query_param("offset", "integer", "偏移"),
                ],
            ),
        }),
    );
    paths.insert(
        "/users/{user_id}/access".into(),
        json!({
            "put": with_params(
                with_body(
                    operation("更新用户组织与角色（三员分立校验）", "users", response("更新后的访问配置", "AccessUpdateResponse")),
                    json_body("AccessUpdate"),
                ),
                vec![path_param("user_id", "用户 ID")],
            ),
        }),
    );
    paths.insert(
        "/organizations".into(),
        json!({
            "get": operation("组织树列表", "organizations", response("组织节点", "OrganizationListResponse")),
            "put": with_body(
                operation("新增/更新组织节点", "organizations", response("组织节点", "Organization")),
                json_body("OrganizationInput"),
            ),
        }),
    );
    paths.insert(
        "/organizations/{org_id}".into(),
        json!({
            "delete": with_params(
                operation("删除组织节点（有子节点时 409）", "organizations", response("已删除", "OrganizationDeleteResponse")),
                vec![path_param("org_id", "组织 ID")],
            ),
        }),
    );

    // ---- 调度 / worker ----
    paths.insert(
        "/workers".into(),
        json!({
            "get": operation("worker 列表", "scheduler", response("worker 分页", "WorkerListResponse")),
            "post": with_body(
                operation("注册/更新 worker", "scheduler", response("worker 状态", "WorkerView")),
                json_body("WorkerRegisterRequest"),
            ),
        }),
    );
    paths.insert(
        "/workers/{worker_id}/heartbeat".into(),
        json!({
            "post": with_params(
                operation("worker 心跳", "scheduler", response("心跳结果", "WorkerHeartbeatResponse")),
                vec![path_param("worker_id", "worker ID")],
            ),
        }),
    );
    paths.insert(
        "/workers/{worker_id}/drain".into(),
        json!({
            "post": with_params(
                with_body(
                    operation("worker 排水", "scheduler", response("排水结果", "DrainResponse")),
                    json!({ "required": false, "content": json_content(ref_schema("DrainRequest")) }),
                ),
                vec![path_param("worker_id", "worker ID")],
            ),
        }),
    );
    paths.insert(
        "/scheduler/assignments".into(),
        json!({ "get": operation("当前运行中的分配", "scheduler", response("分配列表", "AssignmentListResponse")) }),
    );
    paths.insert(
        "/scheduler/pending".into(),
        json!({ "get": operation("等待容量的任务需求", "scheduler", response("待调度列表", "PendingListResponse")) }),
    );
    paths.insert(
        "/scheduler/failover".into(),
        json!({ "post": operation("触发一次故障巡检", "scheduler", response("巡检结果", "FailoverResult")) }),
    );

    // ---- 审计 ----
    paths.insert(
        "/audit-logs".into(),
        json!({
            "get": with_params(
                operation("审计日志查询（哈希链）", "audit", json!({
                    "description": "审计条目数组",
                    "content": { "application/json": { "schema": {
                        "type": "array",
                        "items": ref_schema("AuditEntry"),
                    } } },
                })),
                vec![
                    query_param("limit", "integer", "每页条数（1-500）"),
                    query_param("offset", "integer", "偏移"),
                ],
            ),
        }),
    );
    paths.insert(
        "/audit-logs/verify".into(),
        json!({
            "get": with_params(
                operation("校验审计哈希链", "audit", response("校验结果", "AuditVerifyResult")),
                vec![query_param("from_seq", "integer", "起始序号")],
            ),
        }),
    );

    // ---- 系统 ----
    paths.insert(
        "/health".into(),
        json!({
            "get": anonymous(operation("健康检查", "system", json!({
                "description": "服务状态",
                "content": { "application/json": { "schema": { "type": "object" } } },
            }))),
        }),
    );
    paths.insert(
        "/health/live".into(),
        json!({ "get": anonymous(operation("存活探针", "system", response("存活", "HealthResponse"))) }),
    );
    paths.insert(
        "/health/ready".into(),
        json!({
            "get": anonymous(operation("就绪探针（DB + 数据目录可写）", "system", response("就绪状态", "ReadyResponse"))),
        }),
    );
    paths.insert(
        "/metrics".into(),
        json!({ "get": operation("Prometheus 指标（要求登录）", "system", text_response("Prometheus 文本")) }),
    );
    paths.insert(
        "/heartbeat".into(),
        json!({
            "post": with_params(
                operation("前端页面心跳（关闭浏览器后退出服务）", "system", response("心跳结果", "HeartbeatResponse")),
                vec![query_param("leaving", "integer", "1 表示页面正在卸载")],
            ),
        }),
    );

    json!({
        "openapi": "3.0.3",
        "info": {
            "title": "FireGuard API",
            "version": "3.0.0",
            "description": "火灾智能监测系统接口。本文件由 `cargo run -p fg-server --example gen_openapi` 根据 `fg-server/src/openapi.rs` 生成，请勿手工编辑。",
            "license": { "name": "Proprietary" },
        },
        "x-generated-by": "cargo run -p fg-server --example gen_openapi",
        "servers": [
            { "url": "/api", "description": "同源部署（前端静态资源由同一进程托管）" },
            { "url": "http://localhost:8000/api", "description": "本地开发" },
        ],
        "tags": [
            { "name": "auth", "description": "认证与票据" },
            { "name": "tasks", "description": "任务与媒体" },
            { "name": "models", "description": "模型管理" },
            { "name": "alerts", "description": "告警查询与处警" },
            { "name": "rules", "description": "规则定义" },
            { "name": "users", "description": "用户与角色" },
            { "name": "organizations", "description": "组织树" },
            { "name": "scheduler", "description": "worker 与调度" },
            { "name": "audit", "description": "审计与哈希链校验" },
            { "name": "system", "description": "健康检查与指标" },
        ],
        "security": [
            { "bearerAuth": [] },
            { "cookieAuth": [] },
        ],
        "paths": Value::Object(paths),
        "components": {
            "schemas": component_schemas(),
            "securitySchemes": {
                "bearerAuth": {
                    "type": "http",
                    "scheme": "bearer",
                    "bearerFormat": "JWT",
                    "description": "登录返回的 access_token（Authorization: Bearer <token>）。",
                },
                "cookieAuth": {
                    "type": "apiKey",
                    "in": "cookie",
                    "name": "fg_token",
                    "description": "登录时下发的 HttpOnly Cookie，供媒体标签（HLS/结果）同源访问。",
                },
            },
        },
    })
}
