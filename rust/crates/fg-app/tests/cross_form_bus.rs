//! 事件总线跨形态一致性测试（M1-10）。
//!
//! 同一组业务消息分别在便携版 [`NotificationBus`]（进程内 broadcast，`serde_json::Value`
//! 载荷）与契约层 [`InMemoryEventBus`]（类型化 [`Event`]，带 offset 与 replay）上发布，
//! 订阅流与“重放/最近消息”归一化后必须一致——证明装配差异（广播 vs 类型化信封、
//! `recent` vs `replay`）不改变业务可观察结果。

use std::time::Duration;

use fg_app::bus::{EventBus as LocalEventBus, NotificationBus};
use fg_contracts::events::{
    topics, Event, EventPayload, TaskEventsEvent, TaskStatus, TaskStatusEvent,
};
use fg_contracts::ports::event_bus::{EventBus as EventBusPort, Offset};
use fg_contracts::ports::fakes::InMemoryEventBus;
use serde_json::{json, Value};

/// 归一化后的业务事件：只保留主题、类别、任务与业务摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
struct BizEvent {
    topic: String,
    kind: String,
    task_id: String,
    summary: String,
}

impl BizEvent {
    fn new(topic: &str, kind: &str, task_id: &str, summary: &str) -> Self {
        Self {
            topic: topic.to_string(),
            kind: kind.to_string(),
            task_id: task_id.to_string(),
            summary: summary.to_string(),
        }
    }
}

/// 便携版载荷是手写 JSON：`{"type": ..., "task_id": ..., "status"|"title": ...}`。
fn from_value(topic: &str, value: &Value) -> BizEvent {
    let kind = value["type"].as_str().unwrap_or_default();
    let task_id = value["task_id"].as_str().unwrap_or_default();
    let summary = value["status"]
        .as_str()
        .or_else(|| value["title"].as_str())
        .unwrap_or_default();
    BizEvent::new(topic, kind, task_id, summary)
}

/// 类型化事件的载荷映射回同一组业务字段。
fn from_event(event: &Event) -> BizEvent {
    let topic = event.topic();
    match &event.payload {
        EventPayload::TaskStatus(payload) => {
            let status = serde_json::to_value(payload.status).expect("状态序列化");
            BizEvent::new(
                &topic,
                "task_status",
                &payload.task_id,
                status.as_str().unwrap_or_default(),
            )
        }
        EventPayload::TaskEvent(payload) => {
            BizEvent::new(&topic, "task_event", &payload.task_id, &payload.title)
        }
        other => {
            let kind = serde_json::to_value(other)
                .ok()
                .and_then(|value| value["type"].as_str().map(str::to_string))
                .unwrap_or_default();
            BizEvent::new(&topic, &kind, "", "")
        }
    }
}

fn status_event(
    event_id: &str,
    task_id: &str,
    status: TaskStatus,
    previous: Option<TaskStatus>,
) -> Event {
    Event::new(
        event_id,
        format!("{task_id}-status-{status:?}"),
        1_700_000_000_000,
        "cross-form-test",
        EventPayload::TaskStatus(TaskStatusEvent {
            task_id: task_id.to_string(),
            status,
            previous_status: previous,
            message: None,
            ws_type: None,
            server_time: None,
            hls_url: None,
            annotated_hls_url: None,
            watch_mode: None,
            webrtc_url: None,
        }),
    )
}

fn local_status(task_id: &str, status: &str) -> Value {
    json!({ "type": "task_status", "task_id": task_id, "status": status })
}

async fn recv_local(rx: &mut fg_app::bus::BusSubscription) -> Value {
    tokio::time::timeout(Duration::from_secs(1), rx.recv())
        .await
        .expect("等待便携版投递超时")
        .expect("便携版订阅应保持打开")
}

#[tokio::test]
async fn subscription_stream_matches_between_local_and_port_bus() {
    let topic = topics::task_status("t1");
    let local = NotificationBus::local(LocalEventBus::local());
    let port = InMemoryEventBus::new();

    let mut local_rx = local.subscribe(&topic);
    let mut port_rx = port.subscribe(&topic, None).await.expect("订阅端口总线");

    let statuses = [
        (TaskStatus::Pending, None),
        (TaskStatus::Running, Some(TaskStatus::Pending)),
        (TaskStatus::Failed, Some(TaskStatus::Running)),
    ];
    for (index, (status, previous)) in statuses.iter().enumerate() {
        local.publish(
            &topic,
            local_status(
                "t1",
                serde_json::to_value(status).unwrap().as_str().unwrap(),
            ),
        );
        port.publish(
            &topic,
            status_event(&format!("e{index}"), "t1", *status, *previous),
        )
        .await
        .expect("端口总线发布");
    }

    let mut local_view = Vec::new();
    for _ in 0..statuses.len() {
        local_view.push(from_value(&topic, &recv_local(&mut local_rx).await));
    }

    let mut port_view = Vec::new();
    for _ in 0..statuses.len() {
        let event = port_rx.recv().await.expect("端口总线接收");
        port_view.push(from_event(&event));
    }

    assert_eq!(local_view, port_view, "订阅流在两种装配下必须一致");
    assert_eq!(local_view.len(), 3);
    assert_eq!(local_view[0].summary, "pending");
    assert_eq!(local_view[2].summary, "failed");
}

#[tokio::test]
async fn recent_matches_port_replay() {
    let topic = topics::task_status("t2");
    let local = NotificationBus::local(LocalEventBus::local());
    let port = InMemoryEventBus::new();

    // 无订阅者时发布：验证 recent / replay 都不依赖“当时有没有人订阅”。
    local.publish(&topic, local_status("t2", "pending"));
    port.publish(&topic, status_event("e1", "t2", TaskStatus::Pending, None))
        .await
        .expect("端口总线发布");
    local.publish(&topic, local_status("t2", "running"));
    port.publish(
        &topic,
        status_event("e2", "t2", TaskStatus::Running, Some(TaskStatus::Pending)),
    )
    .await
    .expect("端口总线发布");

    let local_view: Vec<BizEvent> = local
        .recent(&topic)
        .iter()
        .map(|value| from_value(&topic, value))
        .collect();
    let port_view: Vec<BizEvent> = port
        .replay(&topic, Offset(0), 10)
        .await
        .expect("端口总线重放")
        .iter()
        .map(from_event)
        .collect();

    assert_eq!(local_view, port_view, "最近消息与重放结果必须一致");
    assert_eq!(local_view.len(), 2);
    assert_eq!(local_view[0].summary, "pending");
    assert_eq!(local_view[1].summary, "running");
}

#[tokio::test]
async fn topic_routing_matches_between_assemblies() {
    let status_topic = topics::task_status("t3");
    let events_topic = topics::task_events("t3");
    let local = NotificationBus::local(LocalEventBus::local());
    let port = InMemoryEventBus::new();

    let mut local_status_rx = local.subscribe(&status_topic);
    let mut local_events_rx = local.subscribe(&events_topic);
    let mut port_status_rx = port.subscribe(&status_topic, None).await.expect("订阅状态");
    let mut port_events_rx = port.subscribe(&events_topic, None).await.expect("订阅事件");

    local.publish(&status_topic, local_status("t3", "running"));
    port.publish(
        &status_topic,
        status_event("e1", "t3", TaskStatus::Running, Some(TaskStatus::Pending)),
    )
    .await
    .expect("发布状态");
    local.publish(
        &events_topic,
        json!({ "type": "task_event", "task_id": "t3", "title": "目标进入" }),
    );
    port.publish(
        &events_topic,
        Event::new(
            "e2",
            "t3-event-enter",
            1_700_000_000_001,
            "cross-form-test",
            EventPayload::TaskEvent(TaskEventsEvent {
                task_id: "t3".to_string(),
                event_id: "evt-1".to_string(),
                event_type: fg_contracts::events::TaskEventType::Enter,
                track_id: Some(7),
                title: "目标进入".to_string(),
                detail: None,
                media_pts_ms: Some(1_000),
            }),
        ),
    )
    .await
    .expect("发布事件");

    let local_status = from_value(&status_topic, &recv_local(&mut local_status_rx).await);
    let port_status = from_event(&port_status_rx.recv().await.expect("接收状态"));
    assert_eq!(local_status, port_status, "状态主题路由必须一致");

    let local_event = from_value(&events_topic, &recv_local(&mut local_events_rx).await);
    let port_event = from_event(&port_events_rx.recv().await.expect("接收事件"));
    assert_eq!(local_event, port_event, "时间线主题路由必须一致");
    assert_eq!(local_event.summary, "目标进入");
}
