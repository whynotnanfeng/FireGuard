//! 事件契约：所有跨进程/跨模块事件必须使用这里的类型化结构，禁止直发 `serde_json::Value`。
//!
//! 版本规则：改变已有字段语义、删除字段或调整类型都属于破坏性变更，必须
//! 提升 [`EVENT_SCHEMA_VERSION`] 并在消费端保留一个版本的兼容读取（读取 vN-1 时
//! 按缺省值补齐新增字段）。新增可选字段只需 `#[serde(default)]`，不必升版本。

use fg_domain::result::{BboxItem, InferenceOutput};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// `fg-domain::BboxItem` 的 schema 镜像。
///
/// 领域层刻意不引入 `schemars`，而契约派生需要嵌套类型也实现 `JsonSchema`；
/// 这里用字段等价的私有镜像供生成器使用，**字段必须与 `BboxItem` 保持同步**。
/// 它不参与任何序列化/反序列化。
#[derive(JsonSchema)]
#[allow(dead_code)]
#[schemars(rename = "BboxItem")]
struct BboxItemSchema {
    xyxy: [f32; 4],
    class_id: i32,
    class_name: String,
    score: f32,
}

/// 当前事件 schema 版本。
pub const EVENT_SCHEMA_VERSION: u32 = 1;

/// 主题命名与构造 helper。
///
/// 模板常量用于配置/文档；实际发布必须用构造函数，避免手工拼接出错。
pub mod topics {
    pub const TASK_STATUS_TEMPLATE: &str = "task.{task_id}.status";
    pub const TASK_DETECTIONS_TEMPLATE: &str = "task.{task_id}.detections";
    pub const TASK_EVENTS_TEMPLATE: &str = "task.{task_id}.events";
    pub const ALERT_TEMPLATE: &str = "alert.{org_id}";
    pub const MODEL_STATUS_TEMPLATE: &str = "model.{model_id}.status";
    pub const WORKER_STATUS_TEMPLATE: &str = "worker.{worker_id}.status";
    pub const SYSTEM_HEALTH: &str = "system.health";

    pub fn task_status(task_id: &str) -> String {
        format!("task.{task_id}.status")
    }

    pub fn task_detections(task_id: &str) -> String {
        format!("task.{task_id}.detections")
    }

    pub fn task_events(task_id: &str) -> String {
        format!("task.{task_id}.events")
    }

    pub fn alert(org_id: &str) -> String {
        format!("alert.{org_id}")
    }

    pub fn model_status(model_id: &str) -> String {
        format!("model.{model_id}.status")
    }

    pub fn worker_status(worker_id: &str) -> String {
        format!("worker.{worker_id}.status")
    }
}

/// 统一事件信封。
///
/// `event_id` 用于全局去重与追踪，`idempotency_key` 由生产者按业务含义生成
/// （如 `task-42-status-running`），消费者据此丢弃重复投递。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Event {
    pub schema_version: u32,
    pub event_id: String,
    pub idempotency_key: String,
    /// UTC epoch 毫秒；不存本地时间字符串，避免时区漂移。
    pub occurred_at: i64,
    /// 生产者标识（模块名 / 进程实例）。
    pub producer: String,
    pub payload: EventPayload,
}

impl Event {
    /// 按当前 schema 版本构造事件。
    pub fn new(
        event_id: impl Into<String>,
        idempotency_key: impl Into<String>,
        occurred_at: i64,
        producer: impl Into<String>,
        payload: EventPayload,
    ) -> Self {
        Self {
            schema_version: EVENT_SCHEMA_VERSION,
            event_id: event_id.into(),
            idempotency_key: idempotency_key.into(),
            occurred_at,
            producer: producer.into(),
            payload,
        }
    }

    /// 该事件应发布到的主题。
    pub fn topic(&self) -> String {
        self.payload.topic()
    }
}

/// 类型化事件载荷。新增变体必须同时补主题映射与契约测试。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
#[schemars(tag = "type", content = "data", rename_all = "snake_case")]
pub enum EventPayload {
    TaskStatus(TaskStatusEvent),
    TaskDetection(TaskDetectionEvent),
    TaskEvent(TaskEventsEvent),
    TaskAlert(TaskAlertEvent),
    ModelStatus(ModelStatusEvent),
    WorkerStatus(WorkerStatusEvent),
    SystemHealth(SystemHealthEvent),
}

impl EventPayload {
    /// 载荷对应的发布主题。
    pub fn topic(&self) -> String {
        match self {
            Self::TaskStatus(event) => topics::task_status(&event.task_id),
            Self::TaskDetection(event) => topics::task_detections(&event.task_id),
            Self::TaskEvent(event) => topics::task_events(&event.task_id),
            Self::TaskAlert(event) => topics::alert(&event.org_id),
            Self::ModelStatus(event) => topics::model_status(&event.model_id),
            Self::WorkerStatus(event) => topics::worker_status(&event.worker_id),
            Self::SystemHealth(_) => topics::SYSTEM_HEALTH.to_string(),
        }
    }
}

/// 任务状态机取值，与 API/数据库保持一致。
///
/// `Deleted` 只用于任务删除后的 WS 通知（前端据此关闭监控页），不写入数据库。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Pending,
    Initializing,
    Running,
    Queued,
    Completed,
    Failed,
    Exception,
    Deleted,
}

/// 任务状态变更事件。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TaskStatusEvent {
    pub task_id: String,
    pub status: TaskStatus,
    #[serde(default)]
    pub previous_status: Option<TaskStatus>,
    /// 面向用户的补充说明（失败原因等）；不得包含堆栈或密钥。
    #[serde(default)]
    pub message: Option<String>,
    /// 原始 WS 消息类型。本地链路里 `type` 并不总等于状态值
    /// （无流会话时固定为 `status`），跨进程还原必须保留原值，
    /// 否则前端 `switch(message.type)` 会落到不同分支。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ws_type: Option<String>,
    /// 服务端 UTC epoch 毫秒，供前端校准时钟。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_time: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hls_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotated_hls_url: Option<String>,
    /// `raw` 表示前端自己叠框，`annotated` 表示画面已烧框。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webrtc_url: Option<String>,
}

/// 任务检测结果事件。
///
/// 直接携带 `InferenceOutput`，让溯源信息随事件一起传递；
/// 落库侧据此写入 model_id / model_version / output_kind。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TaskDetectionEvent {
    pub task_id: String,
    /// 结果信封来自 `fg-domain`，领域层未派生 `JsonSchema`，这里以 `unknown[]` 暴露。
    #[serde(default)]
    #[schemars(with = "Vec<serde_json::Value>")]
    pub outputs: Vec<InferenceOutput>,
    /// 实时检测帧批次：WS `detection` 消息里的 `batch` 原样承载。
    ///
    /// `outputs` 面向落库/溯源，`batch` 面向实时画面叠加；两者可以只填其一。
    #[serde(default)]
    pub batch: Vec<DetectionFrame>,
}

/// 实时检测帧，字段与 WS `detection` 消息的 `batch` 元素一一对应。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct DetectionFrame {
    /// 会话内媒体时间（秒），前端用它对齐画面与检测框。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<f64>,
    /// 绝对时间（UTC epoch 毫秒）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_pts_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_pts_ms: Option<i64>,
    /// 框坐标系对应的采集分辨率，前端按它把框缩放到实际视频尺寸。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_width: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_height: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wall_clock: Option<f64>,
    /// 即使没有目标也保留空数组：前端靠它判断检测链路存活。
    #[serde(default)]
    pub boxes: Vec<DetectionBox>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_history: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modality: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_kind: Option<String>,
}

/// 画面叠加用的检测框（像素坐标，左上角 + 宽高）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct DetectionBox {
    #[serde(default)]
    pub x: f32,
    #[serde(default)]
    pub y: f32,
    #[serde(default)]
    pub w: f32,
    #[serde(default)]
    pub h: f32,
    #[serde(default)]
    pub conf: f32,
    #[serde(default)]
    pub label: String,
    /// 跟踪器产出的目标 ID；未确认目标可以不携带。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_id: Option<u32>,
}

/// 任务时间线事件类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TaskEventType {
    Enter,
    Leave,
    Alert,
    Info,
    Warning,
}

/// 任务时间线/跟踪事件（进入、离开、告警提示）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TaskEventsEvent {
    pub task_id: String,
    pub event_id: String,
    pub event_type: TaskEventType,
    #[serde(default)]
    pub track_id: Option<u32>,
    pub title: String,
    #[serde(default)]
    pub detail: Option<String>,
    #[serde(default)]
    pub media_pts_ms: Option<i64>,
}

/// 告警级别。
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Info,
    Warning,
    Critical,
}

/// 组织级告警事件。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TaskAlertEvent {
    pub alert_id: String,
    pub task_id: String,
    pub org_id: String,
    pub severity: Severity,
    pub title: String,
    #[serde(default)]
    pub detail: Option<String>,
    /// 触发告警的证据框；无框告警（如设备离线）为空。
    #[serde(default)]
    #[schemars(with = "Vec<BboxItemSchema>")]
    pub boxes: Vec<BboxItem>,
}

/// 模型生命周期状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ModelStatus {
    Loading,
    Loaded,
    Unloaded,
    Degraded,
    Failed,
}

/// 模型状态事件。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ModelStatusEvent {
    pub model_id: String,
    pub version: String,
    pub status: ModelStatus,
    #[serde(default)]
    pub detail: Option<String>,
}

/// 工作线程/推理 worker 状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WorkerStatus {
    Idle,
    Busy,
    Draining,
    Offline,
    Failed,
}

/// worker 状态事件。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WorkerStatusEvent {
    pub worker_id: String,
    pub status: WorkerStatus,
    pub active_jobs: u32,
    pub capacity: u32,
}

/// 健康状态，端口（推理运行时/模型目录）与系统事件共用同一取值。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HealthStatus {
    Healthy,
    Degraded,
    Unhealthy,
}

/// 单个组件的健康明细。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ComponentHealth {
    pub name: String,
    pub status: HealthStatus,
    #[serde(default)]
    pub detail: Option<String>,
}

/// 系统健康事件。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SystemHealthEvent {
    pub status: HealthStatus,
    #[serde(default)]
    pub components: Vec<ComponentHealth>,
}
