//! Redis Streams 事件总线（中心版）。
//!
//! 契约映射：
//! - Stream 键 `{prefix}{topic}`，发布用 Lua 脚本原子地 `INCR {prefix}offset.{topic}` 并
//!   `XADD {prefix}{topic} {offset}-0`，因此 Stream ID 的毫秒段就是端口 `Offset`；
//! - 消费者组由 `subscribe(topic, group)` 创建（`MKSTREAM`），组内消息按 Redis 语义分配；
//! - `replay` 用 `XRANGE` 从 `(offset-0` 之后读取；
//! - 重投失败或反序列化失败的消息进入 `{prefix}dlq.{topic}`；
//! - Stream 长度用 `MAXLEN ~` 限制，订阅侧用有界缓冲承接，满时计数并保留在 PEL 等待重投。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use fg_contracts::events::Event;
use fg_contracts::ports::event_bus::{EventBus, EventBusError, EventSubscription, Offset};
use redis::aio::MultiplexedConnection;
use redis::streams::{StreamId, StreamReadOptions, StreamReadReply};
use redis::{AsyncCommands, Client, FromRedisValue};
use tokio::sync::mpsc;

use crate::common::{
    dlq_key, group_name, is_valid_topic, offset_key, replay_start_id, should_dead_letter,
    stream_key,
};

/// 发布脚本：offset 计数与 XADD 必须在一个原子操作里完成，
/// 否则并发发布会因显式 Stream ID 乱序而报“ID 小于上一条”。
const PUBLISH_SCRIPT: &str = r#"
local offset = redis.call('INCR', KEYS[2])
local id = offset .. '-0'
local maxlen = tonumber(ARGV[2])
if maxlen and maxlen > 0 then
  redis.call('XADD', KEYS[1], 'MAXLEN', '~', maxlen, id, 'offset', offset, 'event', ARGV[1])
else
  redis.call('XADD', KEYS[1], id, 'offset', offset, 'event', ARGV[1])
end
return offset
"#;

/// Redis 事件总线配置。
#[derive(Debug, Clone)]
pub struct RedisBusConfig {
    /// 键前缀，默认 `fg:`。
    pub prefix: String,
    /// 单个 Stream 的近似长度上限（`0` 表示不限制）。
    pub max_stream_len: usize,
    /// 每次 XREADGROUP 拉取条数。
    pub read_batch: usize,
    /// 阻塞读取的毫秒数。
    pub block_ms: usize,
    /// 订阅端有界缓冲容量。
    pub channel_capacity: usize,
    /// 单条消息最大投递次数，超过进入 DLQ（`0` 表示不启用）。
    pub max_deliveries: u32,
    /// pending 重投之间的暂停毫秒数，避免空转。
    pub retry_pause_ms: u64,
}

impl Default for RedisBusConfig {
    fn default() -> Self {
        Self {
            prefix: "fg:".to_string(),
            max_stream_len: 100_000,
            read_batch: 64,
            block_ms: 1_000,
            channel_capacity: 256,
            max_deliveries: 5,
            retry_pause_ms: 200,
        }
    }
}

impl RedisBusConfig {
    /// 从环境变量覆盖默认值；地址由 `FIREGUARD_REDIS_URL` 单独传入连接方法。
    pub fn from_env() -> Result<Self, EventBusError> {
        let mut config = Self::default();
        if let Ok(prefix) = std::env::var("FIREGUARD_REDIS_PREFIX") {
            config.prefix = prefix;
        }
        config.max_stream_len = env_usize("FIREGUARD_REDIS_MAXLEN", config.max_stream_len)?;
        config.read_batch = env_usize("FIREGUARD_REDIS_READ_BATCH", config.read_batch)?;
        config.block_ms = env_usize("FIREGUARD_REDIS_BLOCK_MS", config.block_ms)?;
        config.channel_capacity =
            env_usize("FIREGUARD_REDIS_CHANNEL_CAPACITY", config.channel_capacity)?;
        config.retry_pause_ms = env_usize("FIREGUARD_REDIS_RETRY_PAUSE_MS", 200)? as u64;
        config.max_deliveries = env_usize("FIREGUARD_REDIS_MAX_DELIVERIES", 5)? as u32;
        Ok(config)
    }
}

fn env_usize(name: &str, default: usize) -> Result<usize, EventBusError> {
    match std::env::var(name) {
        Ok(value) => value
            .parse::<usize>()
            .map_err(|_| EventBusError::Unavailable(format!("环境变量 {name} 不是合法整数"))),
        Err(_) => Ok(default),
    }
}

/// Redis Streams 事件总线。
#[derive(Clone)]
pub struct RedisEventBus {
    client: Client,
    conn: MultiplexedConnection,
    config: RedisBusConfig,
    dropped: Arc<AtomicU64>,
    dead_lettered: Arc<AtomicU64>,
}

impl RedisEventBus {
    /// 连接 Redis；`url` 示例：`redis://127.0.0.1:6379`。
    pub async fn connect(url: &str, config: RedisBusConfig) -> Result<Self, EventBusError> {
        let client = Client::open(url)
            .map_err(|err| EventBusError::Unavailable(format!("Redis 地址非法: {err}")))?;
        let conn = client
            .get_multiplexed_async_connection()
            .await
            .map_err(|err| EventBusError::Unavailable(format!("Redis 连接失败: {err}")))?;
        Ok(Self {
            client,
            conn,
            config,
            dropped: Arc::new(AtomicU64::new(0)),
            dead_lettered: Arc::new(AtomicU64::new(0)),
        })
    }

    /// 读取 `FIREGUARD_REDIS_URL`（默认 `redis://127.0.0.1:6379`）与环境变量配置后连接。
    pub async fn from_env() -> Result<Self, EventBusError> {
        let url = std::env::var("FIREGUARD_REDIS_URL")
            .unwrap_or_else(|_| "redis://127.0.0.1:6379".to_string());
        Self::connect(&url, RedisBusConfig::from_env()?).await
    }

    /// 因订阅缓冲满而暂缓投递的累计次数。
    pub fn dropped_total(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// 已转入死信 Stream 的累计条数。
    pub fn dead_lettered_total(&self) -> u64 {
        self.dead_lettered.load(Ordering::Relaxed)
    }
}

#[async_trait]
impl EventBus for RedisEventBus {
    async fn publish(&self, topic: &str, event: Event) -> Result<Offset, EventBusError> {
        if !is_valid_topic(topic) {
            return Err(EventBusError::InvalidTopic(topic.to_string()));
        }
        let payload = serde_json::to_string(&event)
            .map_err(|err| EventBusError::Unavailable(format!("事件序列化失败: {err}")))?;
        let stream = stream_key(&self.config.prefix, topic);
        let counter = offset_key(&self.config.prefix, topic);
        let max_len = i64::try_from(self.config.max_stream_len).unwrap_or(i64::MAX);
        let mut conn = self.conn.clone();
        let offset: i64 = redis::Script::new(PUBLISH_SCRIPT)
            .key(stream)
            .key(counter)
            .arg(payload)
            .arg(max_len)
            .invoke_async(&mut conn)
            .await
            .map_err(|err| EventBusError::Unavailable(format!("Redis XADD 失败: {err}")))?;
        Ok(Offset(offset.max(0) as u64))
    }

    async fn subscribe(
        &self,
        topic: &str,
        group: Option<&str>,
    ) -> Result<EventSubscription, EventBusError> {
        if !is_valid_topic(topic) {
            return Err(EventBusError::InvalidTopic(topic.to_string()));
        }
        let stream = stream_key(&self.config.prefix, topic);
        let group = group_name(&self.config.prefix, topic, group);
        let mut conn = self.conn.clone();
        ensure_group(&mut conn, &stream, &group).await?;
        let consumer = format!("{group}-{}", uuid::Uuid::new_v4());

        // 端口固定用无界通道交付；这里再用有界缓冲承接读取端，
        // 满时按策略暂缓并计数（见 handle_message），避免把压力直接转成 PEL 膨胀。
        let (tx, rx) = mpsc::unbounded_channel::<Event>();
        let (buffer_tx, mut buffer_rx) =
            mpsc::channel::<Event>(self.config.channel_capacity.max(1));
        tokio::spawn(async move {
            while let Some(event) = buffer_rx.recv().await {
                if tx.send(event).is_err() {
                    break;
                }
            }
        });

        let context = ReaderContext {
            client: self.client.clone(),
            topic: topic.to_string(),
            stream,
            dlq: dlq_key(&self.config.prefix, topic),
            group: group.clone(),
            consumer,
            config: self.config.clone(),
            dropped: Arc::clone(&self.dropped),
            dead_lettered: Arc::clone(&self.dead_lettered),
        };
        let reader_conn = self.conn.clone();
        tokio::spawn(async move {
            run_reader(reader_conn, context, buffer_tx).await;
        });

        Ok(EventSubscription::new(topic, Some(group), rx))
    }

    async fn replay(
        &self,
        topic: &str,
        from: Offset,
        limit: usize,
    ) -> Result<Vec<Event>, EventBusError> {
        if !is_valid_topic(topic) {
            return Err(EventBusError::InvalidTopic(topic.to_string()));
        }
        if limit == 0 {
            return Ok(Vec::new());
        }
        let stream = stream_key(&self.config.prefix, topic);
        let start = replay_start_id(from);
        let count = isize::try_from(limit).unwrap_or(isize::MAX);
        let mut conn = self.conn.clone();
        // 直接读 `redis::Value` 再手工解析：RESP2/RESP3 对 XRANGE 的嵌套编码不同，
        // 依赖 `xrange_count` 的 HashMap 反序列化在 RESP3 连接上会报
        // “Response type not string compatible”。
        let raw: redis::Value = redis::cmd("XRANGE")
            .arg(&stream)
            .arg(start.as_str())
            .arg("+")
            .arg("COUNT")
            .arg(count as i64)
            .query_async(&mut conn)
            .await
            .map_err(|err| EventBusError::Unavailable(format!("Redis XRANGE 失败: {err}")))?;
        let entries = parse_stream_entries(raw);
        let mut events = Vec::with_capacity(entries.len());
        for entry in entries {
            let Some(payload) = entry.get("event") else {
                continue;
            };
            match serde_json::from_str::<Event>(payload) {
                Ok(event) => events.push(event),
                Err(err) => {
                    tracing::warn!("[RedisBus] 重放时忽略无法解析的事件（{topic}）: {err}")
                }
            }
        }
        Ok(events)
    }
}

/// 解析一条 Stream 记录的字段；RESP2 用平铺数组，RESP3 也可能是 Map。
fn stream_fields(value: &redis::Value) -> HashMap<String, String> {
    use redis::{FromRedisValue, Value};
    let mut map = HashMap::new();
    let mut insert = |key: &Value, val: &Value| {
        if let (Ok(key), Ok(val)) = (String::from_redis_value(key), String::from_redis_value(val)) {
            map.insert(key, val);
        }
    };
    match value {
        Value::Array(items) => {
            for chunk in items.chunks(2) {
                if chunk.len() == 2 {
                    insert(&chunk[0], &chunk[1]);
                }
            }
        }
        Value::Map(pairs) => {
            for (key, val) in pairs {
                insert(key, val);
            }
        }
        _ => {}
    }
    map
}

/// 把 XRANGE 的原始回复解析成字段表，兼容 RESP2 / RESP3。
fn parse_stream_entries(value: redis::Value) -> Vec<HashMap<String, String>> {
    use redis::Value;
    let Value::Array(entries) = value else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        let Value::Array(pair) = entry else {
            continue;
        };
        if pair.len() < 2 {
            continue;
        }
        out.push(stream_fields(&pair[1]));
    }
    out
}

/// 订阅后台任务的共享上下文，避免每个辅助函数都传一长串参数。
struct ReaderContext {
    client: Client,
    topic: String,
    stream: String,
    dlq: String,
    group: String,
    consumer: String,
    config: RedisBusConfig,
    dropped: Arc<AtomicU64>,
    dead_lettered: Arc<AtomicU64>,
}

async fn ensure_group(
    conn: &mut MultiplexedConnection,
    stream: &str,
    group: &str,
) -> Result<(), EventBusError> {
    let result: redis::RedisResult<redis::Value> = redis::cmd("XGROUP")
        .arg("CREATE")
        .arg(stream)
        .arg(group)
        .arg("0")
        .arg("MKSTREAM")
        .query_async(conn)
        .await;
    match result {
        Ok(_) => Ok(()),
        // 组已存在是幂等场景，不能当作订阅失败。
        Err(err) if err.to_string().contains("BUSYGROUP") => Ok(()),
        Err(err) => Err(EventBusError::Unavailable(format!(
            "创建消费者组失败: {err}"
        ))),
    }
}

async fn run_reader(
    mut conn: MultiplexedConnection,
    context: ReaderContext,
    buffer_tx: mpsc::Sender<Event>,
) {
    let mut attempts: HashMap<String, u32> = HashMap::new();
    let batch = context.config.read_batch.max(1);
    let pending_opts = StreamReadOptions::default()
        .group(&context.group, &context.consumer)
        .count(batch);
    let new_opts = StreamReadOptions::default()
        .group(&context.group, &context.consumer)
        .count(batch)
        .block(context.config.block_ms.max(1));

    loop {
        // 先重投本 consumer 的 pending（进程崩溃或缓冲满后遗留），再拉新消息。
        match read_stream(&mut conn, &context.stream, "0", &pending_opts).await {
            Ok(messages) if !messages.is_empty() => {
                for message in messages {
                    if !handle_message(&mut conn, &context, &mut attempts, &buffer_tx, message)
                        .await
                    {
                        return;
                    }
                }
                tokio::time::sleep(Duration::from_millis(context.config.retry_pause_ms.max(1)))
                    .await;
                continue;
            }
            Ok(_) => {}
            Err(err) => {
                tracing::warn!("[RedisBus] 读取 pending 失败（{}）: {err}", context.topic);
                reconnect(&context, &mut conn).await;
            }
        }

        match read_stream(&mut conn, &context.stream, ">", &new_opts).await {
            Ok(messages) => {
                for message in messages {
                    if !handle_message(&mut conn, &context, &mut attempts, &buffer_tx, message)
                        .await
                    {
                        return;
                    }
                }
            }
            Err(err) => {
                tracing::warn!("[RedisBus] XREADGROUP 失败（{}）: {err}", context.topic);
                reconnect(&context, &mut conn).await;
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

async fn read_stream(
    conn: &mut MultiplexedConnection,
    stream: &str,
    id: &str,
    options: &StreamReadOptions,
) -> redis::RedisResult<Vec<StreamId>> {
    let reply: StreamReadReply = conn.xread_options(&[stream], &[id], options).await?;
    Ok(reply.keys.into_iter().flat_map(|key| key.ids).collect())
}

async fn reconnect(context: &ReaderContext, conn: &mut MultiplexedConnection) {
    match context.client.get_multiplexed_async_connection().await {
        Ok(new_conn) => {
            *conn = new_conn;
            tracing::info!("[RedisBus] 已重建订阅连接（{}）", context.topic);
        }
        Err(err) => {
            tracing::warn!("[RedisBus] 重建订阅连接失败（{}）: {err}", context.topic)
        }
    }
}

async fn handle_message(
    conn: &mut MultiplexedConnection,
    context: &ReaderContext,
    attempts: &mut HashMap<String, u32>,
    buffer_tx: &mpsc::Sender<Event>,
    message: StreamId,
) -> bool {
    let stream_id = message.id.clone();
    // redis 0.27 的 StreamId.map 值是 `redis::Value`，统一转成 String 后再解析 JSON。
    let raw = message
        .map
        .get("event")
        .and_then(|value| String::from_redis_value(value).ok());
    let event = match raw.as_deref() {
        Some(payload) => match serde_json::from_str::<Event>(payload) {
            Ok(event) => event,
            Err(err) => {
                tracing::warn!(
                    "[RedisBus] 事件反序列化失败（{}），转入 DLQ: {err}",
                    context.topic
                );
                if dead_letter(conn, context, &stream_id, 1, raw.as_deref(), "deserialize")
                    .await
                    .is_ok()
                {
                    context.dead_lettered.fetch_add(1, Ordering::Relaxed);
                }
                let _ = ack(conn, context, &stream_id).await;
                return true;
            }
        },
        None => {
            tracing::warn!(
                "[RedisBus] 消息缺少 event 字段（{}），转入 DLQ",
                context.topic
            );
            if dead_letter(conn, context, &stream_id, 1, None, "missing-event")
                .await
                .is_ok()
            {
                context.dead_lettered.fetch_add(1, Ordering::Relaxed);
            }
            let _ = ack(conn, context, &stream_id).await;
            return true;
        }
    };

    let attempt = {
        let value = attempts.entry(stream_id.clone()).or_insert(0);
        *value = value.saturating_add(1);
        *value
    };
    if should_dead_letter(attempt, context.config.max_deliveries) {
        tracing::warn!(
            "[RedisBus] 消息投递 {attempt} 次仍未成功（{}），转入 DLQ",
            context.topic
        );
        if dead_letter(
            conn,
            context,
            &stream_id,
            attempt,
            raw.as_deref(),
            "max-deliveries",
        )
        .await
        .is_ok()
        {
            context.dead_lettered.fetch_add(1, Ordering::Relaxed);
        }
        let _ = ack(conn, context, &stream_id).await;
        attempts.remove(&stream_id);
        return true;
    }

    match buffer_tx.try_send(event) {
        Ok(()) => {
            let _ = ack(conn, context, &stream_id).await;
            attempts.remove(&stream_id);
            true
        }
        Err(mpsc::error::TrySendError::Full(_)) => {
            // 缓冲满：本条暂不确认，留在 PEL 等待重投；达到上限后进入 DLQ。
            context.dropped.fetch_add(1, Ordering::Relaxed);
            tracing::warn!(
                "[RedisBus] 订阅缓冲已满（{}），暂缓投递 {stream_id}",
                context.topic
            );
            true
        }
        Err(mpsc::error::TrySendError::Closed(_)) => false,
    }
}

async fn ack(
    conn: &mut MultiplexedConnection,
    context: &ReaderContext,
    stream_id: &str,
) -> redis::RedisResult<i64> {
    conn.xack(&context.stream, &context.group, &[stream_id])
        .await
}

async fn dead_letter(
    conn: &mut MultiplexedConnection,
    context: &ReaderContext,
    stream_id: &str,
    attempts: u32,
    raw_event: Option<&str>,
    reason: &str,
) -> redis::RedisResult<()> {
    let mut command = redis::cmd("XADD");
    command
        .arg(&context.dlq)
        .arg("*")
        .arg("source_stream")
        .arg(&context.stream)
        .arg("source_id")
        .arg(stream_id)
        .arg("attempts")
        .arg(attempts)
        .arg("reason")
        .arg(reason);
    if let Some(raw) = raw_event {
        command.arg("event").arg(raw);
    }
    let _: redis::Value = command.query_async(conn).await?;

    if context.config.max_stream_len > 0 {
        let max_len = i64::try_from(context.config.max_stream_len).unwrap_or(i64::MAX);
        let _: i64 = redis::cmd("XTRIM")
            .arg(&context.dlq)
            .arg("MAXLEN")
            .arg("~")
            .arg(max_len)
            .query_async(conn)
            .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use fg_contracts::events::{EventPayload, HealthStatus, SystemHealthEvent};

    fn sample_event(id: &str) -> Event {
        Event::new(
            id,
            format!("idem-{id}"),
            1_700_000_000_000,
            "test",
            EventPayload::SystemHealth(SystemHealthEvent {
                status: HealthStatus::Healthy,
                components: Vec::new(),
            }),
        )
    }

    #[test]
    fn defaults_are_sane() {
        let config = RedisBusConfig::default();
        assert_eq!(config.prefix, "fg:");
        assert!(config.max_stream_len > 0);
        assert!(config.read_batch > 0);
        assert!(config.channel_capacity > 0);
        assert!(config.max_deliveries > 0);
    }

    #[test]
    fn key_and_offset_mapping() {
        assert_eq!(stream_key("fg:", "system.health"), "fg:system.health");
        assert_eq!(dlq_key("fg:", "system.health"), "fg:dlq.system.health");
        assert_eq!(replay_start_id(Offset(9)), "(9-0");
    }

    #[test]
    fn dead_letter_policy() {
        assert!(!should_dead_letter(5, 5));
        assert!(should_dead_letter(6, 5));
        assert!(!should_dead_letter(100, 0));
    }

    #[tokio::test]
    #[ignore = "需要设置 FIREGUARD_TEST_REDIS_URL 指向可用 Redis"]
    async fn redis_event_bus_roundtrip() {
        let Ok(url) = std::env::var("FIREGUARD_TEST_REDIS_URL") else {
            eprintln!("未设置 FIREGUARD_TEST_REDIS_URL，跳过集成测试");
            return;
        };
        let bus = RedisEventBus::connect(&url, RedisBusConfig::default())
            .await
            .expect("连接 Redis 失败");
        let topic = format!("test.{}", uuid::Uuid::new_v4());
        let first = sample_event(&format!("evt-{}", uuid::Uuid::new_v4()));
        let second = sample_event(&format!("evt-{}", uuid::Uuid::new_v4()));

        let offset1 = bus.publish(&topic, first.clone()).await.expect("发布失败");
        let offset2 = bus.publish(&topic, second.clone()).await.expect("发布失败");
        assert_eq!(offset1.next(), offset2);

        let all = bus.replay(&topic, Offset(0), 10).await.expect("重放失败");
        assert_eq!(all, vec![first.clone(), second.clone()]);
        let after_first = bus.replay(&topic, offset1, 10).await.expect("分段重放失败");
        assert_eq!(after_first, vec![second.clone()]);

        let mut subscription = bus
            .subscribe(&topic, Some("it-group"))
            .await
            .expect("订阅失败");
        let got_first = subscription.recv().await.expect("接收第一条失败");
        let got_second = subscription.recv().await.expect("接收第二条失败");
        assert_eq!(got_first, first);
        assert_eq!(got_second, second);
        assert_eq!(bus.dropped_total(), 0);
    }
}
