//! Redis 事件总线的类型化信封映射（M1-02 / 4.6）。
//!
//! `NotificationBus` 在 Local 模式仍收发 `serde_json::Value`；Redis 模式必须先把已知
//! 主题的 Value 包装成 `fg_contracts::events::Event`，订阅时再还原成同形状的 Value。
//! 这些用例只测纯函数，不连接真实 Redis（Docker 未启动）。

use fg_app::bus::{decode_from_redis, encode_for_redis, EventBus, NotificationBus};
use fg_contracts::events::{EventPayload, TaskStatus, EVENT_SCHEMA_VERSION};
use serde_json::{json, Value};

const NOW: i64 = 1_700_000_000_000;

fn detection_value() -> Value {
    json!({
        "type": "detection",
        "batch": [{
            "timestamp": 12.345,
            "timestamp_ms": NOW + 123,
            "media_pts_ms": 12_345,
            "frame_pts_ms": 12_345,
            "frame_width": 1280,
            "frame_height": 720,
            "wall_clock": NOW as f64 / 1000.0,
            "boxes": [{
                "x": 10.0,
                "y": 20.0,
                "w": 30.0,
                "h": 40.0,
                "conf": 0.87,
                "label": "fire",
                "track_id": 7
            }],
            "is_history": false,
            "model_id": "fire-detector",
            "model_version": "1.0.0",
            "modality": "rgb",
            "backend": "in_process",
            "output_kind": "bbox"
        }]
    })
}

fn status_value() -> Value {
    json!({
        "type": "status",
        "status": "running",
        "message": "",
        "server_time": NOW,
        "hls_url": "/storage/t1/stream_annotated.m3u8",
        "annotated_hls_url": "/storage/t1/stream_annotated.m3u8",
        "watch_mode": "annotated",
        "webrtc_url": ""
    })
}

fn alert_value() -> Value {
    json!({
        "alert_id": "alert-1",
        "task_id": "t1",
        "org_id": "org-1",
        "severity": "critical",
        "title": "规则 r1 触发告警",
        "detail": "证据摘要",
        "boxes": []
    })
}

fn decode(topic: &str, value: &Value) -> Value {
    let event = encode_for_redis(topic, value, NOW).expect("应可编码");
    decode_from_redis(topic, &event).expect("应可还原")
}

#[test]
fn detection_roundtrips_boxes_and_media_time() {
    let topic = "detections:t1";
    let event = encode_for_redis(topic, &detection_value(), NOW).expect("检测批次应可编码");

    assert_eq!(event.schema_version, EVENT_SCHEMA_VERSION);
    assert_eq!(event.producer, "fireguardd");
    assert_eq!(event.occurred_at, NOW);
    assert!(!event.event_id.is_empty());
    assert!(event
        .idempotency_key
        .starts_with("detections:t1:1700000000000:"));

    let EventPayload::TaskDetection(detection) = &event.payload else {
        panic!("应为 TaskDetection，实际 {:?}", event.payload);
    };
    assert_eq!(detection.task_id, "t1");
    assert_eq!(detection.batch.len(), 1);
    let frame = &detection.batch[0];
    assert_eq!(frame.media_pts_ms, Some(12_345));
    assert_eq!(frame.timestamp_ms, Some(NOW + 123));
    assert_eq!(frame.frame_width, Some(1280));
    assert_eq!(frame.boxes[0].label, "fire");
    assert_eq!(frame.boxes[0].track_id, Some(7));

    let restored = decode_from_redis(topic, &event).expect("应可还原");
    assert_eq!(restored["type"], "detection");
    let item = &restored["batch"][0];
    assert_eq!(item["media_pts_ms"], 12_345);
    assert_eq!(item["timestamp_ms"], NOW + 123);
    assert_eq!(item["timestamp"], 12.345);
    assert_eq!(item["frame_width"], 1280);
    assert_eq!(item["boxes"][0]["label"], "fire");
    assert_eq!(item["boxes"][0]["track_id"], 7);
}

#[test]
fn empty_detection_batch_is_preserved() {
    // 空批次是前端判断检测链路存活的依据，不能被省略。
    let topic = "detections:t1";
    let value = json!({ "type": "detection", "batch": [{ "boxes": [] }] });
    let restored = decode(topic, &value);
    assert_eq!(restored["batch"][0]["boxes"], json!([]));
    // 缺少媒体时间时按 media_pts_ms（默认 0）补齐，保证前端能入时间轴。
    assert_eq!(restored["batch"][0]["timestamp"], 0.0);
    assert_eq!(restored["batch"][0]["timestamp_ms"], 0);
}

#[test]
fn status_roundtrips_type_status_and_urls() {
    let topic = "detections:t1";
    let event = encode_for_redis(topic, &status_value(), NOW).expect("状态消息应可编码");
    let EventPayload::TaskStatus(status) = &event.payload else {
        panic!("应为 TaskStatus，实际 {:?}", event.payload);
    };
    assert_eq!(status.status, TaskStatus::Running);
    assert_eq!(status.ws_type.as_deref(), Some("status"));
    assert_eq!(status.server_time, Some(NOW));
    assert_eq!(status.watch_mode.as_deref(), Some("annotated"));

    let restored = decode_from_redis(topic, &event).expect("应可还原");
    assert_eq!(restored["type"], "status");
    assert_eq!(restored["status"], "running");
    assert_eq!(restored["message"], "");
    assert_eq!(restored["server_time"], NOW);
    assert_eq!(restored["hls_url"], "/storage/t1/stream_annotated.m3u8");
    assert_eq!(restored["watch_mode"], "annotated");
}

#[test]
fn session_status_keeps_type_equal_to_status_value() {
    // 有流会话时 `publish_status` 写的是 `"type": status`，还原后必须保持一致，
    // 否则前端 `switch(message.type)` 不会命中 `running` 分支去加载 HLS。
    let topic = "detections:t1";
    let value = json!({
        "type": "running",
        "status": "running",
        "message": "",
        "server_time": NOW,
    });
    let restored = decode(topic, &value);
    assert_eq!(restored["type"], "running");
    assert_eq!(restored["status"], "running");
}

#[test]
fn deleted_status_is_preserved() {
    // 删除任务时 `broadcast_status` 用 type="status" + status="deleted"；
    // 前端靠 type=status 分支关闭监控页。
    let topic = "detections:t1";
    let value = json!({ "type": "status", "status": "deleted", "message": "" });
    let event = encode_for_redis(topic, &value, NOW).expect("删除通知应可编码");
    let EventPayload::TaskStatus(status) = &event.payload else {
        panic!("应为 TaskStatus");
    };
    assert_eq!(status.status, TaskStatus::Deleted);

    let restored = decode_from_redis(topic, &event).expect("应可还原");
    assert_eq!(restored["type"], "status");
    assert_eq!(restored["status"], "deleted");
}

#[test]
fn wrapped_alert_on_detections_roundtrips() {
    let topic = "detections:t1";
    let value = json!({ "type": "alert", "alert": alert_value() });
    let event = encode_for_redis(topic, &value, NOW).expect("告警消息应可编码");
    let EventPayload::TaskAlert(alert) = &event.payload else {
        panic!("应为 TaskAlert，实际 {:?}", event.payload);
    };
    assert_eq!(alert.alert_id, "alert-1");

    let restored = decode_from_redis(topic, &event).expect("应可还原");
    assert_eq!(restored["type"], "alert");
    assert_eq!(restored["alert"]["alert_id"], "alert-1");
    assert_eq!(restored["alert"]["severity"], "critical");
}

#[test]
fn bare_alert_on_alert_topic_roundtrips() {
    let topic = "alert:org-1";
    let event = encode_for_redis(topic, &alert_value(), NOW).expect("告警主题应可编码");
    assert!(matches!(event.payload, EventPayload::TaskAlert(_)));

    let restored = decode_from_redis(topic, &event).expect("应可还原");
    // 本地告警主题就是裸事件，没有 type 包装。
    assert!(restored.get("type").is_none());
    assert_eq!(restored["alert_id"], "alert-1");
    assert_eq!(restored["org_id"], "org-1");
}

#[test]
fn notification_status_update_roundtrips() {
    let topic = "notifications:user-1";
    let value = json!({
        "type": "task_status_update",
        "task_id": "t1",
        "status": "completed",
        "message": "",
    });
    let event = encode_for_redis(topic, &value, NOW).expect("通知应可编码");
    let EventPayload::TaskStatus(status) = &event.payload else {
        panic!("应为 TaskStatus");
    };
    assert_eq!(status.status, TaskStatus::Completed);
    assert_eq!(status.ws_type.as_deref(), Some("task_status_update"));

    let restored = decode_from_redis(topic, &event).expect("应可还原");
    assert_eq!(restored["type"], "task_status_update");
    assert_eq!(restored["task_id"], "t1");
    assert_eq!(restored["status"], "completed");
    assert_eq!(restored["message"], "");
}

#[test]
fn unknown_topics_and_types_are_not_delivered() {
    // 未知主题
    assert!(encode_for_redis("other:1", &detection_value(), NOW).is_none());
    // 主题前缀后的标识为空
    assert!(encode_for_redis("detections:", &detection_value(), NOW).is_none());
    // detections 主题下的其他类型（run_meta / record_event / track_event）
    assert!(encode_for_redis(
        "detections:t1",
        &json!({ "type": "run_meta", "config_hash": "abc" }),
        NOW
    )
    .is_none());
    assert!(encode_for_redis(
        "detections:t1",
        &json!({ "type": "record_event", "records": [] }),
        NOW
    )
    .is_none());
    assert!(encode_for_redis(
        "detections:t1",
        &json!({ "type": "track_event", "event": {} }),
        NOW
    )
    .is_none());
    // 告警主题只接受裸事件，带 type 的包装消息不投递
    assert!(encode_for_redis(
        "alert:org-1",
        &json!({ "type": "alert", "alert": alert_value() }),
        NOW
    )
    .is_none());
    // 非 task_status_update 的通知
    assert!(encode_for_redis(
        "notifications:user-1",
        &json!({ "type": "other", "task_id": "t1", "status": "running" }),
        NOW
    )
    .is_none());
}

#[test]
fn decode_rejects_mismatched_topic() {
    let event = encode_for_redis("detections:t1", &detection_value(), NOW).expect("应可编码");
    assert!(decode_from_redis("alert:org-1", &event).is_none());
}

#[test]
fn idempotency_key_is_stable_and_unique() {
    let value = status_value();
    let first = encode_for_redis("detections:t1", &value, NOW).expect("应可编码");
    let second = encode_for_redis("detections:t1", &value, NOW).expect("应可编码");
    assert_eq!(first.idempotency_key, second.idempotency_key);
    assert_ne!(first.event_id, second.event_id, "event_id 必须每次唯一");

    let other = encode_for_redis(
        "detections:t1",
        &json!({ "type": "status", "status": "failed", "message": "" }),
        NOW,
    )
    .expect("应可编码");
    assert_ne!(first.idempotency_key, other.idempotency_key);

    let later = encode_for_redis("detections:t1", &value, NOW + 1).expect("应可编码");
    assert_ne!(first.idempotency_key, later.idempotency_key);
}

#[tokio::test]
async fn local_bus_keeps_raw_value_shape() {
    // Local 模式不经过信封：发布什么就收到什么，recent 也保持原样。
    let bus = NotificationBus::local(EventBus::local());
    let topic = "detections:local-1";
    let mut subscription = bus.subscribe(topic);
    let value = detection_value();
    bus.publish(topic, value.clone());

    let received = subscription.recv().await.expect("应收到本地消息");
    assert_eq!(received, value);
    assert_eq!(bus.recent(topic), vec![value]);
}
