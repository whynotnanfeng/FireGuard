//! 事件总线：便携版进程内 broadcast，中心版 Redis Streams（feature `redis-streams`）。
//!
//! [`EventBus`] 保持原有的进程内实现（broadcast 通道 + recent 环形缓存 + 状态表），
//! 语义与历史代码一致。新增的 [`NotificationBus`] 是对外统一门面：
//!
//! - `Local(Arc<EventBus>)`：直接转发，行为与改造前完全相同；
//! - `Redis(Arc<fg_infra::redis_bus::RedisEventBus>)`：跨进程投递，由 `fg-infra` 提供。
//!
//! 业务代码（`Engine`、WS、任务生命周期接口）只依赖 [`NotificationBus`]，不再直接
//! 暴露 `broadcast::Receiver` 类型。
//!
//! # Local 与 Redis 的语义差异
//!
//! - `publish`：Local 同步写 recent 并广播；Redis 在 tokio 任务里异步发布，失败只
//!   记录 error，绝不阻塞采集/检测线程（它们运行在非 async 的采集线程上）。
//!   业务层仍以 `serde_json::Value` 发布，Redis 分支先用 [`encode_for_redis`] 把已知
//!   主题的载荷包装成类型化 [`fg_contracts::events::Event`]；无法归类（run_meta、
//!   record_event 等）的载荷只保留在本地，并记 debug，不投递到 Redis。
//! - `recent`：Local 返回本进程最近 120 条；Redis 没有跨进程 recent 缓存，缓存的是
//!   本进程发布后经 [`decode_from_redis`] 还原的 Value（形状与 Local 一致），
//!   仅供 `/snapshot` 热启动，WS 冷启动以数据库为准。
//! - `subscribe`：Local 桥接 broadcast，`Lagged` 时跳过缺口而不中断；Redis 把
//!   消费者组订阅桥接到 `mpsc`，收到 `Event` 后同样经 [`decode_from_redis`] 还原成
//!   Local 消费者认识的 Value。
//! - `set_status/get_status/forget_task`：控制面本地状态，两种后端语义一致。

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use fg_contracts::events::{
    DetectionFrame, Event, EventPayload, TaskAlertEvent, TaskDetectionEvent, TaskStatus,
    TaskStatusEvent,
};
use parking_lot::Mutex;
use serde_json::{json, Map, Value};
use tokio::sync::{broadcast, mpsc};

#[cfg(feature = "redis-streams")]
use fg_contracts::ports::event_bus::EventBus as EventBusPort;

/// recent 环形缓存上限，与改造前保持一致。
const RECENT_LIMIT: usize = 120;

/// 事件信封的生产者标识。
const BUS_PRODUCER: &str = "fireguardd";
const DETECTIONS_PREFIX: &str = "detections:";
const NOTIFICATIONS_PREFIX: &str = "notifications:";
const ALERT_PREFIX: &str = "alert:";

/// 把 Local 模式的 Value 载荷包装成 Redis 可投递的类型化事件。
///
/// 只识别已知主题与已知 `type`；返回 `None` 表示该消息不适合跨进程投递
/// （`run_meta`、`record_event`、`track_event` 等仍只走本地广播）。
///
/// `now_ms` 由调用方提供，便于测试固定时间；生产使用 `fg_domain::time::now_epoch_ms()`。
pub fn encode_for_redis(topic: &str, value: &Value, now_ms: i64) -> Option<Event> {
    let payload = encode_payload(topic, value)?;
    Some(Event::new(
        uuid::Uuid::new_v4().to_string(),
        idempotency_key(topic, now_ms, value),
        now_ms,
        BUS_PRODUCER,
        payload,
    ))
}

/// 把 Redis 收到的事件还原为 Local 消费者认识的 Value 形状。
///
/// 主题决定还原形态：`detections:*` 还原 WS 消息，`alert:*` 还原裸
/// `TaskAlertEvent`，`notifications:*` 还原 `task_status_update`。
pub fn decode_from_redis(topic: &str, event: &Event) -> Option<Value> {
    match &event.payload {
        EventPayload::TaskStatus(status) => Some(decode_status(topic, status)),
        EventPayload::TaskDetection(detection) => {
            if !topic.starts_with(DETECTIONS_PREFIX) {
                return None;
            }
            let batch: Vec<Value> = detection.batch.iter().filter_map(frame_to_value).collect();
            Some(json!({ "type": "detection", "batch": batch }))
        }
        EventPayload::TaskAlert(alert) => {
            if topic.starts_with(ALERT_PREFIX) {
                // 告警主题在本地就是裸 `TaskAlertEvent`（无 type 包装）。
                serde_json::to_value(alert).ok()
            } else if topic.starts_with(DETECTIONS_PREFIX) {
                // 监控页兼容消息：`{"type":"alert","alert":{...}}`。
                Some(json!({ "type": "alert", "alert": alert }))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn encode_payload(topic: &str, value: &Value) -> Option<EventPayload> {
    if let Some(task_id) = non_empty_suffix(topic, DETECTIONS_PREFIX) {
        return encode_detections(task_id, value);
    }
    if let Some(user_id) = non_empty_suffix(topic, NOTIFICATIONS_PREFIX) {
        return encode_notification(user_id, value);
    }
    if non_empty_suffix(topic, ALERT_PREFIX).is_some() {
        return encode_alert(value);
    }
    None
}

fn non_empty_suffix<'a>(topic: &'a str, prefix: &str) -> Option<&'a str> {
    topic
        .strip_prefix(prefix)
        .filter(|suffix| !suffix.is_empty())
}

fn encode_detections(task_id: &str, value: &Value) -> Option<EventPayload> {
    match value.get("type").and_then(Value::as_str) {
        Some("detection") => {
            let batch = value
                .get("batch")
                .and_then(Value::as_array)
                .map(|items| items.iter().filter_map(parse_frame).collect())
                .unwrap_or_default();
            Some(EventPayload::TaskDetection(TaskDetectionEvent {
                task_id: task_id.to_string(),
                outputs: Vec::new(),
                batch,
            }))
        }
        Some("alert") => {
            let alert = parse_alert(value.get("alert")?)?;
            Some(EventPayload::TaskAlert(alert))
        }
        // 无流会话时状态消息的 type 固定为 "status"；有会话时 type 直接是状态值。
        Some("status") => encode_status(task_id, value, "status"),
        Some(type_str) if value.get("status").and_then(Value::as_str) == Some(type_str) => {
            encode_status(task_id, value, type_str)
        }
        _ => None,
    }
}

fn encode_status(task_id: &str, value: &Value, ws_type: &str) -> Option<EventPayload> {
    let status_text = value.get("status").and_then(Value::as_str)?;
    let status = parse_task_status(status_text)?;
    Some(EventPayload::TaskStatus(TaskStatusEvent {
        task_id: task_id.to_string(),
        status,
        previous_status: None,
        message: value
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_string),
        ws_type: Some(ws_type.to_string()),
        server_time: value.get("server_time").and_then(Value::as_i64),
        hls_url: string_field(value, "hls_url"),
        annotated_hls_url: string_field(value, "annotated_hls_url"),
        watch_mode: string_field(value, "watch_mode"),
        webrtc_url: string_field(value, "webrtc_url"),
    }))
}

fn encode_notification(_user_id: &str, value: &Value) -> Option<EventPayload> {
    if value.get("type").and_then(Value::as_str) != Some("task_status_update") {
        return None;
    }
    let task_id = value.get("task_id").and_then(Value::as_str)?;
    let status = parse_task_status(value.get("status").and_then(Value::as_str)?)?;
    Some(EventPayload::TaskStatus(TaskStatusEvent {
        task_id: task_id.to_string(),
        status,
        previous_status: None,
        message: value
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_string),
        ws_type: Some("task_status_update".to_string()),
        server_time: None,
        hls_url: None,
        annotated_hls_url: None,
        watch_mode: None,
        webrtc_url: None,
    }))
}

fn encode_alert(value: &Value) -> Option<EventPayload> {
    // 该主题必须是裸 `TaskAlertEvent`；带 `type` 的包装消息是其他链路误投。
    if !value.is_object() || value.get("type").is_some() {
        return None;
    }
    parse_alert(value).map(EventPayload::TaskAlert)
}

fn parse_task_status(text: &str) -> Option<TaskStatus> {
    serde_json::from_value(Value::String(text.to_string())).ok()
}

fn parse_frame(value: &Value) -> Option<DetectionFrame> {
    serde_json::from_value(value.clone()).ok()
}

fn parse_alert(value: &Value) -> Option<TaskAlertEvent> {
    serde_json::from_value(value.clone()).ok()
}

fn string_field(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_string)
}

fn task_status_text(status: TaskStatus) -> &'static str {
    match status {
        TaskStatus::Pending => "pending",
        TaskStatus::Initializing => "initializing",
        TaskStatus::Running => "running",
        TaskStatus::Queued => "queued",
        TaskStatus::Completed => "completed",
        TaskStatus::Failed => "failed",
        TaskStatus::Exception => "exception",
        TaskStatus::Deleted => "deleted",
    }
}

fn decode_status(topic: &str, event: &TaskStatusEvent) -> Value {
    let status_text = task_status_text(event.status);
    if topic.starts_with(NOTIFICATIONS_PREFIX) {
        return json!({
            "type": "task_status_update",
            "task_id": event.task_id,
            "status": status_text,
            "message": event.message.clone().unwrap_or_default(),
        });
    }

    let mut map = Map::new();
    let ws_type = event
        .ws_type
        .clone()
        .unwrap_or_else(|| status_text.to_string());
    map.insert("type".to_string(), json!(ws_type));
    map.insert("status".to_string(), json!(status_text));
    map.insert(
        "message".to_string(),
        json!(event.message.clone().unwrap_or_default()),
    );
    insert_optional(&mut map, "server_time", event.server_time.map(|v| json!(v)));
    insert_optional(
        &mut map,
        "hls_url",
        event.hls_url.as_ref().map(|v| json!(v)),
    );
    insert_optional(
        &mut map,
        "annotated_hls_url",
        event.annotated_hls_url.as_ref().map(|v| json!(v)),
    );
    insert_optional(
        &mut map,
        "watch_mode",
        event.watch_mode.as_ref().map(|v| json!(v)),
    );
    insert_optional(
        &mut map,
        "webrtc_url",
        event.webrtc_url.as_ref().map(|v| json!(v)),
    );
    Value::Object(map)
}

fn insert_optional(map: &mut Map<String, Value>, key: &str, value: Option<Value>) {
    if let Some(value) = value {
        map.insert(key.to_string(), value);
    }
}

fn frame_to_value(frame: &DetectionFrame) -> Option<Value> {
    let mut value = serde_json::to_value(frame).ok()?;
    let Value::Object(map) = &mut value else {
        return None;
    };
    // 前端必须有 timestamp / timestamp_ms 才能把框放到时间轴；
    // 旧消息可能只带 media_pts_ms，这里按媒体时间补齐。
    let media = frame.media_pts_ms.unwrap_or_default();
    if map.get("timestamp").is_none_or(Value::is_null) {
        map.insert("timestamp".to_string(), json!(media as f64 / 1000.0));
    }
    if map.get("timestamp_ms").is_none_or(Value::is_null) {
        map.insert("timestamp_ms".to_string(), json!(media));
    }
    Some(value)
}

/// 稳定的幂等键：同一主题 + 同一时刻 + 同一载荷得到同一结果。
fn idempotency_key(topic: &str, occurred_at: i64, value: &Value) -> String {
    format!(
        "{topic}:{occurred_at}:{}",
        short_hash(value.to_string().as_bytes())
    )
}

/// FNV-1a 64 位摘要，取前 8 个十六进制字符。
///
/// 不依赖随机种子的 `DefaultHasher`：消费者可能在不同进程/重启后比对幂等键。
fn short_hash(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let hex = format!("{hash:016x}");
    hex[..8].to_string()
}

/// 进程内事件总线（便携版实现）。
pub struct EventBus {
    channels: Mutex<HashMap<String, broadcast::Sender<Value>>>,
    recent: Mutex<HashMap<String, VecDeque<Value>>>,
    status: Mutex<HashMap<String, Value>>,
}

impl EventBus {
    /// 裸的进程内总线；统一门面 [`NotificationBus::local`] 用它作为后端。
    pub fn local() -> Arc<Self> {
        Arc::new(Self {
            channels: Mutex::new(HashMap::new()),
            recent: Mutex::new(HashMap::new()),
            status: Mutex::new(HashMap::new()),
        })
    }

    /// 兼容旧调用点的构造：返回默认 Local 后端的统一总线。
    ///
    /// `fireguardd` / `fg-platformd` / 测试仍通过 `EventBus::new()` 装配，
    /// 这里返回 [`NotificationBus`]，让业务层只面对统一类型；需要显式选择
    /// 后端时使用 [`NotificationBus::connect`]。
    #[allow(clippy::new_ret_no_self)]
    pub fn new() -> Arc<NotificationBus> {
        NotificationBus::local(Self::local())
    }

    pub fn subscribe(&self, topic: &str) -> broadcast::Receiver<Value> {
        let mut channels = self.channels.lock();
        channels
            .entry(topic.to_string())
            .or_insert_with(|| broadcast::channel(256).0)
            .subscribe()
    }

    pub fn publish(&self, topic: &str, value: Value) {
        {
            let mut recent = self.recent.lock();
            let entry = recent.entry(topic.to_string()).or_default();
            if entry.len() >= RECENT_LIMIT {
                entry.pop_front();
            }
            entry.push_back(value.clone());
        }
        let sender = {
            let mut channels = self.channels.lock();
            channels
                .entry(topic.to_string())
                .or_insert_with(|| broadcast::channel(256).0)
                .clone()
        };
        // 没有订阅者时发送会失败，属于正常情况。
        let _ = sender.send(value);
    }

    pub fn recent(&self, topic: &str) -> Vec<Value> {
        self.recent
            .lock()
            .get(topic)
            .map(|q| q.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn set_status(&self, task_id: &str, value: Value) {
        self.status
            .lock()
            .insert(format!("status:{task_id}"), value);
    }

    pub fn get_status(&self, topic: &str) -> Option<Value> {
        self.status.lock().get(topic).cloned()
    }

    /// 任务被删除时释放该任务占用的 topic 状态。
    ///
    /// 广播通道与 recent 缓存都是按 topic 常驻的：不清理的话，任务建了又删，
    /// 每个 topic 仍会一直占着 256 槽的广播环形缓冲和 120 条最近消息，
    /// 进程越跑越胖。停止/暂停不清，仅删除时清，保证重新进入监控页还能热启动。
    pub fn forget_task(&self, task_id: &str) {
        let topic = format!("detections:{task_id}");
        self.channels.lock().remove(&topic);
        self.recent.lock().remove(&topic);
        self.status.lock().remove(&format!("status:{task_id}"));
    }
}

/// 统一事件总线门面。
pub struct NotificationBus {
    backend: Backend,
    status: Mutex<HashMap<String, Value>>,
    /// Redis 模式没有跨进程 recent，这里缓存本进程最近的发布，供 `/snapshot` 热启动。
    /// Local 模式直接复用 [`EventBus::recent`]，该字段不参与。
    #[cfg(feature = "redis-streams")]
    recent: Mutex<HashMap<String, VecDeque<Value>>>,
}

/// 每次订阅使用独立 consumer group：保证同一主题的多个页面各自收到全量消息，
/// 而不是在 Redis 组内被分摊。组名带随机后缀，不会与历史 PEL 冲突。
#[cfg(feature = "redis-streams")]
fn subscription_group() -> String {
    format!("fg-sub-{}", uuid::Uuid::new_v4())
}

enum Backend {
    Local(Arc<EventBus>),
    #[cfg(feature = "redis-streams")]
    Redis {
        bus: Arc<fg_infra::redis_bus::RedisEventBus>,
        /// 采集线程不持有运行时上下文，发布/订阅必须显式用装配时的 Handle 派发。
        handle: tokio::runtime::Handle,
    },
}

impl NotificationBus {
    /// 构造 Local 后端。
    pub fn local(inner: Arc<EventBus>) -> Arc<Self> {
        Arc::new(Self {
            backend: Backend::Local(inner),
            status: Mutex::new(HashMap::new()),
            #[cfg(feature = "redis-streams")]
            recent: Mutex::new(HashMap::new()),
        })
    }

    /// 直接包装一个已连接的 Redis 总线（需要 tokio 运行时上下文）。
    #[cfg(feature = "redis-streams")]
    pub fn redis(bus: Arc<fg_infra::redis_bus::RedisEventBus>) -> Arc<Self> {
        Arc::new(Self {
            backend: Backend::Redis {
                bus,
                handle: tokio::runtime::Handle::current(),
            },
            status: Mutex::new(HashMap::new()),
            recent: Mutex::new(HashMap::new()),
        })
    }

    /// 按名称装配后端：`local`（默认）或 `redis`。
    ///
    /// 显式选择 `redis` 但当前构建未启用 `redis-streams` feature 时返回明确错误，
    /// 由调用方决定失败还是回退，绝不静默。
    pub async fn connect(kind: &str) -> anyhow::Result<Arc<Self>> {
        match kind.trim().to_ascii_lowercase().as_str() {
            "" | "local" | "memory" | "inprocess" | "in-process" => {
                Ok(Self::local(EventBus::local()))
            }
            "redis" | "redis-streams" => Self::connect_redis().await,
            other => anyhow::bail!("未知事件总线后端: {other}（支持 local / redis）"),
        }
    }

    /// 读取 `FIREGUARD_BUS_BACKEND`（默认 `local`）后装配。
    pub async fn from_env() -> anyhow::Result<Arc<Self>> {
        let kind = std::env::var("FIREGUARD_BUS_BACKEND").unwrap_or_else(|_| "local".to_string());
        Self::connect(&kind).await
    }

    #[cfg(feature = "redis-streams")]
    async fn connect_redis() -> anyhow::Result<Arc<Self>> {
        let bus = fg_infra::redis_bus::RedisEventBus::from_env()
            .await
            .map_err(|err| anyhow::anyhow!("连接 Redis 事件总线失败: {err}"))?;
        Ok(Self::redis(Arc::new(bus)))
    }

    #[cfg(not(feature = "redis-streams"))]
    async fn connect_redis() -> anyhow::Result<Arc<Self>> {
        anyhow::bail!("FIREGUARD_BUS_BACKEND=redis 需要启用 fg-app 的 redis-streams feature")
    }

    /// 发布一条消息。
    ///
    /// Local 同步投递；Redis 只把任务交给 tokio，采集/检测线程不会被网络阻塞。
    pub fn publish(&self, topic: &str, value: Value) {
        match &self.backend {
            Backend::Local(inner) => inner.publish(topic, value),
            #[cfg(feature = "redis-streams")]
            Backend::Redis { bus, handle } => {
                match encode_for_redis(topic, &value, fg_domain::time::now_epoch_ms()) {
                    Some(event) => {
                        // recent 缓存与 Local 保持同一形状，热启动时前端无需区分后端。
                        let recent = decode_from_redis(topic, &event).unwrap_or(value);
                        self.record_recent(topic, recent);
                        let bus = bus.clone();
                        let topic = topic.to_string();
                        handle.spawn(async move {
                            if let Err(err) =
                                EventBusPort::publish(bus.as_ref(), &topic, event).await
                            {
                                tracing::error!("[Bus] Redis 发布失败（{topic}）: {err}");
                            }
                        });
                    }
                    // 未类型化的消息（run_meta / record_event / track_event 等）
                    // 只走本地链路，不进入 Redis，避免订阅端收到无法还原的载荷；
                    // recent 仍按原样缓存，保持 `/snapshot` 热启动与 Local 一致。
                    None => {
                        self.record_recent(topic, value);
                        tracing::debug!("[Bus] Redis 模式跳过未类型化消息（{topic}），仅本地投递")
                    }
                }
            }
        }
    }

    /// 本进程最近的 topic 消息。Redis 模式没有跨进程全量，仅返回本进程发布。
    pub fn recent(&self, topic: &str) -> Vec<Value> {
        match &self.backend {
            Backend::Local(inner) => inner.recent(topic),
            #[cfg(feature = "redis-streams")]
            Backend::Redis { .. } => self
                .recent
                .lock()
                .get(topic)
                .map(|q| q.iter().cloned().collect())
                .unwrap_or_default(),
        }
    }

    /// 订阅 topic。Local 桥接 broadcast，Redis 桥接消费者组订阅。
    pub fn subscribe(&self, topic: &str) -> BusSubscription {
        match &self.backend {
            Backend::Local(inner) => BusSubscription::Broadcast(inner.subscribe(topic)),
            #[cfg(feature = "redis-streams")]
            Backend::Redis { bus, handle } => {
                let (tx, rx) = mpsc::unbounded_channel();
                let bus = bus.clone();
                let topic = topic.to_string();
                handle.spawn(async move {
                    // 每个订阅者必须独占 consumer group，否则同一主题的多个 WS 连接
                    // 会在 Redis 组内分摊消息（每个页面只收到一部分）。
                    let group = subscription_group();
                    match EventBusPort::subscribe(bus.as_ref(), &topic, Some(&group)).await {
                        Ok(mut subscription) => {
                            while let Ok(event) = subscription.recv().await {
                                match decode_from_redis(&topic, &event) {
                                    Some(value) => {
                                        if tx.send(value).is_err() {
                                            break;
                                        }
                                    }
                                    None => tracing::debug!(
                                        "[Bus] Redis 订阅收到无法还原的事件（{topic}），已跳过"
                                    ),
                                }
                            }
                        }
                        Err(err) => tracing::error!("[Bus] Redis 订阅失败（{topic}）: {err}"),
                    }
                });
                BusSubscription::Channel(rx)
            }
        }
    }

    pub fn set_status(&self, task_id: &str, value: Value) {
        self.status
            .lock()
            .insert(format!("status:{task_id}"), value);
    }

    pub fn get_status(&self, topic: &str) -> Option<Value> {
        self.status.lock().get(topic).cloned()
    }

    /// 任务删除时释放本地 topic 状态；Local 后端同时清理广播通道与 recent。
    pub fn forget_task(&self, task_id: &str) {
        match &self.backend {
            Backend::Local(inner) => inner.forget_task(task_id),
            #[cfg(feature = "redis-streams")]
            Backend::Redis { .. } => {}
        }
        #[cfg(feature = "redis-streams")]
        self.recent.lock().remove(&format!("detections:{task_id}"));
        self.status.lock().remove(&format!("status:{task_id}"));
    }

    #[cfg(feature = "redis-streams")]
    fn record_recent(&self, topic: &str, value: Value) {
        let mut recent = self.recent.lock();
        let entry = recent.entry(topic.to_string()).or_default();
        if entry.len() >= RECENT_LIMIT {
            entry.pop_front();
        }
        entry.push_back(value);
    }
}

/// 统一订阅类型：屏蔽 broadcast 与 mpsc 的差异。
pub enum BusSubscription {
    Broadcast(broadcast::Receiver<Value>),
    Channel(mpsc::UnboundedReceiver<Value>),
}

impl BusSubscription {
    /// 等待下一条消息；通道关闭返回 `None`。
    ///
    /// broadcast 的 `Lagged` 表示消费端落后，直接跳过缺口继续等，
    /// 与改造前 WS 的处理方式一致（丢消息不崩溃）。
    pub async fn recv(&mut self) -> Option<Value> {
        match self {
            Self::Broadcast(rx) => loop {
                match rx.recv().await {
                    Ok(value) => return Some(value),
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => return None,
                }
            },
            Self::Channel(rx) => rx.recv().await,
        }
    }

    /// 非阻塞取一条消息，供轮询/测试使用。
    pub fn try_recv(&mut self) -> Option<Value> {
        match self {
            Self::Broadcast(rx) => rx.try_recv().ok(),
            Self::Channel(rx) => rx.try_recv().ok(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forget_task_releases_topic_state() {
        let bus = EventBus::new();
        let topic = "detections:t1";
        let _rx = bus.subscribe(topic);
        bus.publish(topic, serde_json::json!({ "type": "detection" }));
        bus.set_status("t1", serde_json::json!({ "status": "running" }));
        assert_eq!(bus.recent(topic).len(), 1);

        bus.forget_task("t1");

        assert!(bus.recent(topic).is_empty());
        assert!(bus.get_status("status:t1").is_none());
        // 清理后来消息不应再堆积
        bus.publish(topic, serde_json::json!({ "type": "detection" }));
        assert_eq!(bus.recent(topic).len(), 1);
    }

    #[tokio::test]
    async fn local_bus_roundtrip() {
        let bus = NotificationBus::local(EventBus::local());
        let topic = "detections:t2";
        let mut subscription = bus.subscribe(topic);
        bus.publish(
            topic,
            serde_json::json!({ "type": "status", "status": "running" }),
        );

        let received = subscription.recv().await.expect("应收到本地消息");
        assert_eq!(received["status"], "running");
        assert_eq!(bus.recent(topic).len(), 1);

        bus.set_status("t2", serde_json::json!({ "status": "running" }));
        assert!(bus.get_status("status:t2").is_some());
        bus.forget_task("t2");
        assert!(bus.get_status("status:t2").is_none());
    }

    #[tokio::test]
    async fn connect_accepts_local_and_rejects_unknown() {
        assert!(NotificationBus::connect("local").await.is_ok());
        assert!(NotificationBus::connect("").await.is_ok());
        assert!(NotificationBus::connect("kafka").await.is_err());
    }

    #[cfg(not(feature = "redis-streams"))]
    #[tokio::test]
    async fn redis_backend_requires_feature() {
        // 未启用 feature 时请求 redis 必须明确报错，而不是静默退回 Local。
        assert!(NotificationBus::connect("redis").await.is_err());
    }
}
