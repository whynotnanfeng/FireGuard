//! 统一事件总线与对象存储 URL 的装配测试。
//!
//! 不连接任何外部服务：Redis 只验证配置门控（未启用 feature 时明确报错），
//! S3 只验证缺配置时的本地回退与本地 URL 生成。

use std::path::PathBuf;
use std::time::Duration;

use fg_app::bus::{EventBus, NotificationBus};
use fg_app::state::{BlobBackend, BlobKind};
use serde_json::json;

#[tokio::test]
async fn local_bus_publish_subscribe_recent_roundtrip() {
    let bus = NotificationBus::local(EventBus::local());
    let topic = "detections:it-1";
    let mut rx = bus.subscribe(topic);

    bus.publish(topic, json!({ "type": "detection", "boxes": [] }));

    let received = tokio::time::timeout(Duration::from_secs(1), rx.recv())
        .await
        .expect("等待本地投递超时")
        .expect("订阅应保持打开");
    assert_eq!(received["type"], "detection");

    let recent = bus.recent(topic);
    assert_eq!(recent.len(), 1);
    assert_eq!(recent[0]["type"], "detection");

    bus.set_status("it-1", json!({ "status": "running" }));
    assert_eq!(bus.get_status("status:it-1").unwrap()["status"], "running");

    bus.forget_task("it-1");
    assert!(bus.recent(topic).is_empty());
    assert!(bus.get_status("status:it-1").is_none());
}

#[tokio::test]
async fn bus_backend_selection_is_explicit() {
    assert!(NotificationBus::connect("local").await.is_ok());
    assert!(NotificationBus::connect("").await.is_ok());
    // 未知后端必须明确报错，不能静默回退。
    assert!(NotificationBus::connect("kafka").await.is_err());
}

#[cfg(not(feature = "redis-streams"))]
#[tokio::test]
async fn redis_requires_feature() {
    assert!(NotificationBus::connect("redis").await.is_err());
}

#[tokio::test]
async fn local_blob_urls_match_existing_paths() {
    let blob = BlobBackend::local(PathBuf::from("/tmp/results"), PathBuf::from("/tmp/videos"));
    assert!(blob.is_local());
    assert_eq!(
        blob.url_for(BlobKind::Storage, "u1", "t1", "s1.ts").await,
        "/storage/t1/s1.ts"
    );
    assert_eq!(
        blob.url_for(BlobKind::Results, "u1", "t1", "annotated_a.jpg")
            .await,
        "/results/u1/t1/annotated_a.jpg"
    );
}

#[test]
fn s3_without_config_falls_back_to_local() {
    // 本机测试环境没有 FIREGUARD_S3_* 配置；即使请求 s3 也必须回退本地。
    let blob = BlobBackend::select(
        "s3",
        PathBuf::from("/tmp/results"),
        PathBuf::from("/tmp/videos"),
    );
    assert!(blob.is_local());
}
