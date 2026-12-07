//! 事件总线端口：发布 / 订阅 / 按 offset 重放。
//!
//! 便携版实现是进程内 broadcast，中心版实现是 Redis Streams（消费者组）乃至 Kafka。
//! 业务层只依赖本 trait，不得直接引用具体实现。

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::mpsc::UnboundedReceiver;

use crate::events::Event;

/// 单调递增的事件偏移量，从 1 开始；`Offset(0)` 表示“从头开始”。
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct Offset(pub u64);

impl Offset {
    /// 下一条事件的偏移量。
    pub fn next(self) -> Self {
        Self(self.0.saturating_add(1))
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum EventBusError {
    #[error("订阅已关闭")]
    Closed,
    #[error("主题非法：{0}")]
    InvalidTopic(String),
    #[error("事件总线不可用：{0}")]
    Unavailable(String),
}

/// 一个活跃订阅。
///
/// 契约层用 `tokio::sync::mpsc` 承载投递，避免把 broadcast / Redis 的具体类型
/// 泄漏到业务层；实现方决定扇出语义（broadcast 全量投递或消费者组分配）。
pub struct EventSubscription {
    topic: String,
    group: Option<String>,
    rx: UnboundedReceiver<Event>,
}

impl EventSubscription {
    pub fn new(
        topic: impl Into<String>,
        group: Option<String>,
        rx: UnboundedReceiver<Event>,
    ) -> Self {
        Self {
            topic: topic.into(),
            group,
            rx,
        }
    }

    pub fn topic(&self) -> &str {
        &self.topic
    }

    pub fn group(&self) -> Option<&str> {
        self.group.as_deref()
    }

    /// 等待下一条事件；通道关闭说明实现侧已丢弃该订阅。
    pub async fn recv(&mut self) -> Result<Event, EventBusError> {
        self.rx.recv().await.ok_or(EventBusError::Closed)
    }

    /// 非阻塞取一条事件，供同步测试与轮询使用。
    pub fn try_recv(&mut self) -> Option<Event> {
        self.rx.try_recv().ok()
    }
}

#[async_trait]
pub trait EventBus: Send + Sync {
    /// 发布事件并返回其偏移量。实现必须保证同一主题内 offset 单调递增。
    async fn publish(&self, topic: &str, event: Event) -> Result<Offset, EventBusError>;

    /// 订阅主题；`group` 在跨进程实现中对应消费者组，进程内实现可仅作标签。
    async fn subscribe(
        &self,
        topic: &str,
        group: Option<&str>,
    ) -> Result<EventSubscription, EventBusError>;

    /// 从 `from` 之后（不含 `from` 本身）重放最多 `limit` 条事件。
    async fn replay(
        &self,
        topic: &str,
        from: Offset,
        limit: usize,
    ) -> Result<Vec<Event>, EventBusError>;
}
