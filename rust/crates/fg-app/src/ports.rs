//! 端口实现的装配适配层（P-C01）。
//!
//! 便携版的事件总线仍是进程内 `broadcast`，业务层只依赖
//! [`fg_contracts::ports::event_bus::EventBus`]；本适配器把类型化事件信封
//! 与现有的 `serde_json::Value` 总线桥接起来：
//!
//! - `publish`：先把 `Event` 序列化成 `Value` 交给现有总线（旧订阅者照常收到），
//!   同时在本地 offset 日志里留一份类型化副本供 `replay`；
//! - `subscribe`：从现有总线订阅，能反序列化成 `Event` 的载荷转发给类型化订阅者；
//!   旧版非信封载荷会被跳过（它们只属于尚未迁移的 Value 消费者）；
//! - `replay`：只读取本地类型化日志，保证 offset 与发布顺序严格一致。
//!
//! 这样迁移期两套消费者可以并存，且不需要改动现有 `EventBus` 的任何行为。

use std::sync::Arc;

use async_trait::async_trait;
use fg_contracts::events::Event;
use fg_contracts::ports::event_bus::{
    EventBus as EventBusPort, EventBusError, EventSubscription, Offset,
};
use parking_lot::Mutex;
use tokio::sync::broadcast::error::RecvError;

use crate::bus::EventBus;

/// 类型化重放日志的上限；超出后丢弃最旧事件，避免长期运行无限增长。
const MAX_LOG: usize = 4096;

struct LoggedEvent {
    topic: String,
    offset: Offset,
    event: Event,
}

#[derive(Default)]
struct BusLog {
    next_offset: u64,
    events: Vec<LoggedEvent>,
}

/// 现有进程内总线的事件端口适配器。
pub struct BusEventBus {
    inner: Arc<EventBus>,
    log: Mutex<BusLog>,
}

impl BusEventBus {
    pub fn new(inner: Arc<EventBus>) -> Self {
        Self {
            inner,
            log: Mutex::new(BusLog::default()),
        }
    }

    /// 已记录的类型化事件条数（测试与诊断用）。
    pub fn logged_count(&self) -> usize {
        self.log.lock().events.len()
    }
}

#[async_trait]
impl EventBusPort for BusEventBus {
    async fn publish(&self, topic: &str, event: Event) -> Result<Offset, EventBusError> {
        if topic.trim().is_empty() {
            return Err(EventBusError::InvalidTopic(topic.to_string()));
        }
        let value = serde_json::to_value(&event)
            .map_err(|err| EventBusError::Unavailable(err.to_string()))?;
        let offset = {
            let mut log = self.log.lock();
            log.next_offset = log.next_offset.saturating_add(1);
            let offset = Offset(log.next_offset);
            log.events.push(LoggedEvent {
                topic: topic.to_string(),
                offset,
                event,
            });
            if log.events.len() > MAX_LOG {
                let excess = log.events.len() - MAX_LOG;
                log.events.drain(0..excess);
            }
            offset
        };
        // 没有订阅者时现有总线会静默丢弃，属于正常情况。
        self.inner.publish(topic, value);
        Ok(offset)
    }

    async fn subscribe(
        &self,
        topic: &str,
        group: Option<&str>,
    ) -> Result<EventSubscription, EventBusError> {
        if topic.trim().is_empty() {
            return Err(EventBusError::InvalidTopic(topic.to_string()));
        }
        let mut source = self.inner.subscribe(topic);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            loop {
                match source.recv().await {
                    Ok(value) => match serde_json::from_value::<Event>(value) {
                        Ok(event) => {
                            if tx.send(event).is_err() {
                                // 接收端已关闭，结束转发任务，避免无界队列积压。
                                break;
                            }
                        }
                        // 旧版 Value 载荷不是类型化信封，类型化订阅者跳过。
                        Err(_) => continue,
                    },
                    Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => break,
                }
            }
        });
        Ok(EventSubscription::new(topic, group.map(str::to_string), rx))
    }

    async fn replay(
        &self,
        topic: &str,
        from: Offset,
        limit: usize,
    ) -> Result<Vec<Event>, EventBusError> {
        let log = self.log.lock();
        Ok(log
            .events
            .iter()
            .filter(|entry| entry.topic == topic && entry.offset.0 > from.0)
            .take(limit)
            .map(|entry| entry.event.clone())
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fg_contracts::events::{EventPayload, TaskStatus, TaskStatusEvent};
    use std::time::Duration;

    fn status_event(task_id: &str) -> Event {
        Event::new(
            "evt-1",
            format!("task-{task_id}-status-running"),
            1_700_000_000_000,
            "test",
            EventPayload::TaskStatus(TaskStatusEvent {
                task_id: task_id.to_string(),
                status: TaskStatus::Running,
                previous_status: None,
                message: None,
            }),
        )
    }

    #[tokio::test]
    async fn publish_subscribe_replay_roundtrip() {
        let bus = BusEventBus::new(EventBus::new());
        let topic = "task.t1.status";
        let mut subscription = bus.subscribe(topic, None).await.unwrap();

        let offset = bus.publish(topic, status_event("t1")).await.unwrap();
        assert_eq!(offset, Offset(1));

        let received = tokio::time::timeout(Duration::from_secs(1), subscription.recv())
            .await
            .expect("等待订阅投递超时")
            .expect("订阅已关闭");
        assert_eq!(received, status_event("t1"));

        let replayed = bus.replay(topic, Offset(0), 10).await.unwrap();
        assert_eq!(replayed, vec![status_event("t1")]);
        // `from` 之后（不含自身）没有新事件。
        assert!(bus.replay(topic, offset, 10).await.unwrap().is_empty());
        assert_eq!(bus.logged_count(), 1);
    }

    #[tokio::test]
    async fn empty_topic_is_rejected() {
        let bus = BusEventBus::new(EventBus::new());
        assert!(matches!(
            bus.publish(" ", status_event("t1")).await,
            Err(EventBusError::InvalidTopic(_))
        ));
        assert!(matches!(
            bus.subscribe("", None).await,
            Err(EventBusError::InvalidTopic(_))
        ));
    }
}
