//! 契约测试：序列化往返、旧数据兼容、事件版本兼容、注册校验与六个端口替身行为。

use std::collections::BTreeMap;
use std::sync::Arc;

use fg_contracts::events::{
    topics, ComponentHealth, Event, EventPayload, HealthStatus, ModelStatus, ModelStatusEvent,
    Severity, SystemHealthEvent, TaskAlertEvent, TaskDetectionEvent, TaskEventType,
    TaskEventsEvent, TaskStatus, TaskStatusEvent, WorkerStatus, WorkerStatusEvent,
    EVENT_SCHEMA_VERSION,
};
use fg_contracts::ports::blob_store::{BlobStore, BlobStoreError, LifecycleRule};
use fg_contracts::ports::event_bus::{EventBus, Offset};
use fg_contracts::ports::fakes::{
    FakeInferenceRuntime, InMemoryBlobStore, InMemoryEventBus, InMemoryModelCatalog,
    InMemoryRepository, PassthroughFusionPolicy,
};
use fg_contracts::ports::fusion_policy::{FusionError, FusionParams, FusionPolicyRegistry};
use fg_contracts::ports::inference_runtime::{
    FrameInput, InferenceRequest, InferenceRuntime, RuntimeError, RuntimeModelSpec,
};
use fg_contracts::ports::model_catalog::{
    CatalogError, HealthProbe, HealthProbeKind, InputSchema, LicenseInfo, ModelCatalog,
    ModelMetadata, OutputSchema, ResourceProfile,
};
use fg_contracts::ports::repository::{Entity, EntityKind, ListFilter, Repository, ViewerContext};
use fg_domain::provenance::{BackendKind, Provenance};
use fg_domain::result::{
    AudioEventItem, BboxItem, ConfidenceSemantics, EmbeddingMetric, InferenceOutput,
    InferencePayload, Keypoint, KeypointInstance, LabelScore, MaskEncoding, MaskItem, MaskRle,
    OutputKind, RegressionValue, StructuredField, StructuredValue, UNKNOWN_CLASS_ID,
};
use fg_domain::spatial::{Registration, RegistrationInfo, SpatialKind, SpatialRef};
use fg_domain::time::TimeAnchor;
use fg_domain::Detection;
use serde::{Deserialize, Serialize};

// ------------------------------------------------------------------ helpers

fn time_anchor() -> TimeAnchor {
    TimeAnchor {
        media_pts_ms: 1200,
        abs_ms: 1_767_225_600_000,
        sample_rate_hz: None,
        window_ms: None,
    }
}

fn provenance(model_id: &str) -> Provenance {
    Provenance {
        model_id: model_id.to_string(),
        model_version: "1.0.0".to_string(),
        modality: "rgb".to_string(),
        backend: BackendKind::InProcess,
        run_id: "run-1".to_string(),
        latency_ms: 12.5,
        worker_id: None,
    }
}

fn bbox_item() -> BboxItem {
    BboxItem {
        xyxy: [10.0, 20.0, 30.0, 40.0],
        class_id: 0,
        class_name: "fire".to_string(),
        score: 0.93,
    }
}

fn all_payloads() -> Vec<InferencePayload> {
    vec![
        InferencePayload::Bbox {
            boxes: vec![bbox_item()],
        },
        InferencePayload::Classification {
            labels: vec![LabelScore {
                class_id: 1,
                class_name: "smoke".to_string(),
                score: 0.4,
            }],
        },
        InferencePayload::Segmentation {
            masks: vec![MaskItem {
                class_id: 0,
                class_name: "fire".to_string(),
                score: 0.8,
                mask: MaskEncoding::Rle(MaskRle {
                    counts: vec![2, 3],
                    size: [2, 2],
                }),
            }],
        },
        InferencePayload::Keypoints {
            instances: vec![KeypointInstance {
                bbox: Some([0.0, 0.0, 10.0, 10.0]),
                keypoints: vec![Keypoint {
                    x: 1.0,
                    y: 2.0,
                    confidence: 0.5,
                    name: Some("nose".to_string()),
                }],
                skeleton_id: Some("coco".to_string()),
            }],
        },
        InferencePayload::Embedding {
            vector: vec![0.1, 0.2, 0.3],
            metric: EmbeddingMetric::Cosine,
        },
        InferencePayload::Regression {
            values: vec![RegressionValue {
                name: "temperature".to_string(),
                value: 42.5,
                unit: Some("celsius".to_string()),
            }],
        },
        InferencePayload::AnomalyScore {
            score: 0.77,
            method: "isolation_forest".to_string(),
            threshold_ref: Some("rule-v1".to_string()),
        },
        InferencePayload::AudioEvent {
            events: vec![AudioEventItem {
                label: "glass_break".to_string(),
                start_ms: 10,
                end_ms: 90,
                score: 0.6,
            }],
        },
        InferencePayload::TextStructured {
            structured: vec![StructuredField {
                name: "location".to_string(),
                value: StructuredValue::Object(vec![StructuredField {
                    name: "x".to_string(),
                    value: StructuredValue::Number(1.5),
                }]),
            }],
            schema_ref: "fire-report-v1".to_string(),
        },
    ]
}

fn demo_output() -> InferenceOutput {
    InferenceOutput::new(
        InferencePayload::Bbox {
            boxes: vec![bbox_item()],
        },
        Some(0.93),
        ConfidenceSemantics::Probability,
        time_anchor(),
        provenance("fire-detector"),
    )
}

fn sample_event(event_id: &str) -> Event {
    Event::new(
        event_id,
        format!("idem-{event_id}"),
        1_700_000_000_000,
        "test",
        EventPayload::TaskStatus(TaskStatusEvent {
            task_id: "task-1".to_string(),
            status: TaskStatus::Running,
            previous_status: None,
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

fn valid_metadata() -> ModelMetadata {
    ModelMetadata {
        model_id: "fire-detector".to_string(),
        version: "1.0.0".to_string(),
        output_kind: OutputKind::Bbox,
        input_schema: InputSchema {
            modalities: vec!["rgb".to_string()],
            width: Some(640),
            height: Some(640),
            channels: Some(3),
            sample_rate_hz: None,
            normalization: Some("scale_0_1".to_string()),
        },
        output_schema: OutputSchema {
            output_kind: OutputKind::Bbox,
            fields: vec!["boxes".to_string()],
        },
        class_names: vec!["fire".to_string(), "smoke".to_string()],
        label_config: BTreeMap::new(),
        license: LicenseInfo {
            spdx_id: "Apache-2.0".to_string(),
            source: "self-trained".to_string(),
        },
        resource_profile: ResourceProfile {
            recommended_batch_size: 1,
            peak_gpu_memory_mb: Some(1024),
            typical_latency_ms: Some(30.0),
        },
        backend: BackendKind::InProcess,
        execution_provider: "cpu".to_string(),
        health_probe: HealthProbe {
            kind: HealthProbeKind::Passive,
            interval_ms: None,
            timeout_ms: Some(1000),
        },
    }
}

// ------------------------------------------------------- 结果契约序列化往返

#[test]
fn inference_output_roundtrips_for_every_kind() {
    for payload in all_payloads() {
        let output = InferenceOutput::new(
            payload,
            Some(0.8),
            ConfidenceSemantics::Probability,
            time_anchor(),
            provenance("model-a"),
        );
        assert!(output.is_consistent());
        let json = serde_json::to_string(&output).expect("序列化失败");
        let back: InferenceOutput = serde_json::from_str(&json).expect("反序列化失败");
        assert_eq!(output, back);
        assert!(back.is_consistent());
    }
}

#[test]
fn legacy_inference_output_without_new_fields_is_readable() {
    let json = r#"{
        "output_kind": "bbox",
        "payload": {
            "kind": "bbox",
            "boxes": [
                {"xyxy": [1.0, 2.0, 3.0, 4.0], "class_id": 0, "class_name": "fire", "score": 0.9}
            ]
        },
        "time": {"media_pts_ms": 100, "abs_ms": 1700000000000},
        "provenance": {
            "model_id": "m",
            "model_version": "1",
            "modality": "rgb",
            "backend": "in_process",
            "run_id": "r",
            "latency_ms": 3.0
        }
    }"#;
    let output: InferenceOutput = serde_json::from_str(json).expect("旧 JSON 必须可读");
    assert_eq!(output.confidence, None);
    assert_eq!(
        output.confidence_semantics,
        ConfidenceSemantics::Probability
    );
    assert!(output.spatial.is_none());
    assert!(output.evidence.is_none());
    assert!(output.is_consistent());
}

#[test]
fn time_anchor_accepts_legacy_json() {
    let anchor: TimeAnchor =
        serde_json::from_str(r#"{"media_pts_ms": 5, "abs_ms": 1700000000000}"#)
            .expect("缺省字段必须可读");
    assert_eq!(anchor.media_pts_ms, 5);
    assert_eq!(anchor.sample_rate_hz, None);
    assert_eq!(anchor.window_ms, None);

    let full = TimeAnchor {
        media_pts_ms: 5,
        abs_ms: 1_700_000_000_000,
        sample_rate_hz: Some(16_000.0),
        window_ms: Some(20),
    };
    let json = serde_json::to_string(&full).expect("序列化失败");
    let back: TimeAnchor = serde_json::from_str(&json).expect("反序列化失败");
    assert_eq!(full, back);
}

#[test]
fn spatial_ref_roundtrips_and_unregistered_blocks_fusion() {
    let unregistered = SpatialRef {
        kind: SpatialKind::ImagePx,
        width: Some(1280),
        height: Some(720),
        registration: None,
    };
    assert!(!unregistered.is_registered());
    assert!(!unregistered.allows_fusion());
    let json = serde_json::to_string(&unregistered).expect("序列化失败");
    let back: SpatialRef = serde_json::from_str(&json).expect("反序列化失败");
    assert_eq!(unregistered, back);

    let calibrated = SpatialRef {
        kind: SpatialKind::ImagePx,
        width: Some(1280),
        height: Some(720),
        registration: Some(Registration::Calibrated(RegistrationInfo {
            method: "manual_homography".to_string(),
            transform: Some([1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]),
            residual_px: Some(0.8),
            calibrated_at_ms: Some(1_700_000_000_000),
        })),
    };
    assert!(calibrated.allows_fusion());
    let json = serde_json::to_string(&calibrated).expect("序列化失败");
    let back: SpatialRef = serde_json::from_str(&json).expect("反序列化失败");
    assert_eq!(calibrated, back);
}

#[test]
fn bbox_item_from_detection_drops_track_id() {
    let detection = Detection {
        bbox: [1, 2, 3, 4],
        confidence: 0.7,
        class_name: "fire".to_string(),
        ..Default::default()
    };
    let item = BboxItem::from(&detection);
    assert_eq!(item.xyxy, [1.0, 2.0, 3.0, 4.0]);
    assert_eq!(item.class_id, UNKNOWN_CLASS_ID);
    assert_eq!(item.class_name, "fire");
    assert_eq!(item.score, 0.7);
}

// ----------------------------------------------------------- 事件契约

fn event_payloads() -> Vec<(EventPayload, &'static str)> {
    vec![
        (
            EventPayload::TaskStatus(TaskStatusEvent {
                task_id: "task-1".to_string(),
                status: TaskStatus::Running,
                previous_status: Some(TaskStatus::Pending),
                message: None,
                ws_type: None,
                server_time: None,
                hls_url: None,
                annotated_hls_url: None,
                watch_mode: None,
                webrtc_url: None,
            }),
            "task.task-1.status",
        ),
        (
            EventPayload::TaskDetection(TaskDetectionEvent {
                task_id: "task-1".to_string(),
                outputs: vec![demo_output()],
                batch: Vec::new(),
            }),
            "task.task-1.detections",
        ),
        (
            EventPayload::TaskEvent(TaskEventsEvent {
                task_id: "task-1".to_string(),
                event_id: "te-1".to_string(),
                event_type: TaskEventType::Enter,
                track_id: Some(3),
                title: "目标进入".to_string(),
                detail: None,
                media_pts_ms: Some(1200),
            }),
            "task.task-1.events",
        ),
        (
            EventPayload::TaskAlert(TaskAlertEvent {
                alert_id: "alert-1".to_string(),
                task_id: "task-1".to_string(),
                org_id: "org-1".to_string(),
                severity: Severity::Critical,
                title: "检测到火焰".to_string(),
                detail: Some("持续 3 秒".to_string()),
                boxes: vec![bbox_item()],
            }),
            "alert.org-1",
        ),
        (
            EventPayload::ModelStatus(ModelStatusEvent {
                model_id: "model-1".to_string(),
                version: "1.0.0".to_string(),
                status: ModelStatus::Loaded,
                detail: None,
            }),
            "model.model-1.status",
        ),
        (
            EventPayload::WorkerStatus(WorkerStatusEvent {
                worker_id: "worker-1".to_string(),
                status: WorkerStatus::Busy,
                active_jobs: 2,
                capacity: 4,
            }),
            "worker.worker-1.status",
        ),
        (
            EventPayload::SystemHealth(SystemHealthEvent {
                status: HealthStatus::Degraded,
                components: vec![ComponentHealth {
                    name: "media".to_string(),
                    status: HealthStatus::Healthy,
                    detail: None,
                }],
            }),
            topics::SYSTEM_HEALTH,
        ),
    ]
}

#[test]
fn events_roundtrip_and_map_to_topics() {
    for (index, (payload, expected_topic)) in event_payloads().into_iter().enumerate() {
        let event = Event::new(
            format!("evt-{index}"),
            format!("idem-{index}"),
            1_700_000_000_000,
            "fg-app",
            payload,
        );
        assert_eq!(event.schema_version, EVENT_SCHEMA_VERSION);
        assert_eq!(event.topic(), expected_topic);
        let json = serde_json::to_string(&event).expect("序列化失败");
        let back: Event = serde_json::from_str(&json).expect("反序列化失败");
        assert_eq!(event, back);
    }
}

#[test]
fn v1_event_json_is_readable_by_current_version() {
    let json = r#"{
        "schema_version": 1,
        "event_id": "evt-1",
        "idempotency_key": "task-task-1-status-running",
        "occurred_at": 1700000000000,
        "producer": "fg-app",
        "payload": {
            "type": "task_status",
            "data": {"task_id": "task-1", "status": "running"}
        }
    }"#;
    let event: Event = serde_json::from_str(json).expect("v1 事件必须可读");
    assert_eq!(event.schema_version, 1);
    assert_eq!(event.topic(), "task.task-1.status");
    match event.payload {
        EventPayload::TaskStatus(status) => {
            assert_eq!(status.previous_status, None);
            assert!(status.message.is_none());
        }
        other => panic!("事件类型不符：{other:?}"),
    }
}

#[test]
fn topic_helpers_match_templates() {
    assert_eq!(topics::task_status("t"), "task.t.status");
    assert_eq!(topics::task_detections("t"), "task.t.detections");
    assert_eq!(topics::task_events("t"), "task.t.events");
    assert_eq!(topics::alert("org"), "alert.org");
    assert_eq!(topics::model_status("m"), "model.m.status");
    assert_eq!(topics::worker_status("w"), "worker.w.status");
    assert_eq!(topics::SYSTEM_HEALTH, "system.health");
}

// --------------------------------------------------------- 模型注册元数据

#[test]
fn model_metadata_roundtrips_and_rejects_invalid_input() {
    let metadata = valid_metadata();
    assert!(metadata.validate().is_empty());
    let json = serde_json::to_string(&metadata).expect("序列化失败");
    let back: ModelMetadata = serde_json::from_str(&json).expect("反序列化失败");
    assert_eq!(metadata, back);

    let mut missing_license = serde_json::to_value(&metadata).expect("to_value 失败");
    missing_license
        .as_object_mut()
        .expect("元数据是对象")
        .remove("license");
    assert!(serde_json::from_value::<ModelMetadata>(missing_license).is_err());

    let mut missing_kind = serde_json::to_value(&metadata).expect("to_value 失败");
    missing_kind
        .as_object_mut()
        .expect("元数据是对象")
        .remove("output_kind");
    assert!(serde_json::from_value::<ModelMetadata>(missing_kind).is_err());

    let mut empty_classes = metadata.clone();
    empty_classes.class_names.clear();
    assert!(!empty_classes.validate().is_empty());

    let mut mismatched_schema = metadata;
    mismatched_schema.output_schema.output_kind = OutputKind::Classification;
    assert!(!mismatched_schema.validate().is_empty());
}

#[test]
fn fusion_params_legacy_json_uses_defaults() {
    let params: FusionParams = serde_json::from_str("{}").expect("缺省参数必须可读");
    assert_eq!(params, FusionParams::default());
    assert_eq!(params.iou_threshold, 0.55);
    assert_eq!(params.min_score, 0.0);
    assert!(params.weights.is_empty());
}

// ------------------------------------------------------------ EventBus fake

#[tokio::test]
async fn event_bus_publish_subscribe_and_replay() {
    let bus = InMemoryEventBus::new();
    let mut subscription = bus
        .subscribe("task.task-1.status", Some("workers"))
        .await
        .expect("订阅失败");
    assert_eq!(subscription.topic(), "task.task-1.status");
    assert_eq!(subscription.group(), Some("workers"));

    let first = bus
        .publish("task.task-1.status", sample_event("e1"))
        .await
        .expect("发布失败");
    let second = bus
        .publish("task.task-1.status", sample_event("e2"))
        .await
        .expect("发布失败");
    assert_eq!(first, Offset(1));
    assert_eq!(second, Offset(2));
    bus.publish("other.topic", sample_event("e3"))
        .await
        .expect("发布失败");

    assert_eq!(
        subscription.try_recv().map(|event| event.event_id),
        Some("e1".to_string())
    );
    let received = subscription.recv().await.expect("接收失败");
    assert_eq!(received.event_id, "e2");

    let replayed = bus
        .replay("task.task-1.status", Offset(1), 10)
        .await
        .expect("重放失败");
    assert_eq!(replayed.len(), 1);
    assert_eq!(replayed[0].event_id, "e2");
    assert_eq!(bus.history_len(), 3);
}

// ------------------------------------------------------------ Repository fake

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct TestEntity {
    id: String,
    #[serde(default)]
    org_id: Option<String>,
    #[serde(default)]
    owner_user_id: Option<String>,
}

impl Entity for TestEntity {
    fn entity_id(&self) -> &str {
        &self.id
    }

    fn kind(&self) -> EntityKind {
        EntityKind::Task
    }

    fn org_id(&self) -> Option<&str> {
        self.org_id.as_deref()
    }

    fn owner_user_id(&self) -> Option<&str> {
        self.owner_user_id.as_deref()
    }
}

fn ids(entities: &[TestEntity]) -> Vec<&str> {
    entities.iter().map(|entity| entity.id.as_str()).collect()
}

#[tokio::test]
async fn repository_crud_visibility_and_transactions() {
    let repo: InMemoryRepository<TestEntity> = InMemoryRepository::new();
    repo.insert(&TestEntity {
        id: "a".to_string(),
        org_id: Some("org-1".to_string()),
        owner_user_id: Some("u1".to_string()),
    })
    .await
    .expect("插入失败");
    repo.insert(&TestEntity {
        id: "b".to_string(),
        org_id: Some("org-2".to_string()),
        owner_user_id: Some("u2".to_string()),
    })
    .await
    .expect("插入失败");
    repo.insert(&TestEntity {
        id: "c".to_string(),
        org_id: None,
        owner_user_id: None,
    })
    .await
    .expect("插入失败");

    let teammate = ViewerContext {
        user_id: "u3".to_string(),
        org_id: Some("org-1".to_string()),
        is_admin: false,
    };
    assert_eq!(
        ids(&repo
            .list_visible(&teammate, &ListFilter::default())
            .await
            .expect("查询失败")),
        vec!["a", "c"]
    );

    let owner = ViewerContext {
        user_id: "u2".to_string(),
        org_id: None,
        is_admin: false,
    };
    assert_eq!(
        ids(&repo
            .list_visible(&owner, &ListFilter::default())
            .await
            .expect("查询失败")),
        vec!["b", "c"]
    );

    let admin = ViewerContext {
        user_id: "root".to_string(),
        org_id: None,
        is_admin: true,
    };
    assert_eq!(
        ids(&repo
            .list_visible(&admin, &ListFilter::default())
            .await
            .expect("查询失败")),
        vec!["a", "b", "c"]
    );

    let filter = ListFilter {
        org_id: Some("org-1".to_string()),
        owner_user_id: None,
        limit: Some(1),
        offset: 0,
    };
    assert_eq!(
        ids(&repo.list_visible(&admin, &filter).await.expect("查询失败")),
        vec!["a"]
    );

    assert!(repo.get("a").await.expect("查询失败").is_some());
    let mut updated = repo.get("a").await.expect("查询失败").expect("实体存在");
    updated.owner_user_id = Some("u9".to_string());
    repo.update(&updated).await.expect("更新失败");
    assert_eq!(
        repo.get("a")
            .await
            .expect("查询失败")
            .expect("实体存在")
            .owner_user_id
            .as_deref(),
        Some("u9")
    );
    assert!(repo.delete("b").await.expect("删除失败"));
    assert!(repo.get("b").await.expect("查询失败").is_none());

    {
        let mut tx = repo.begin().await.expect("开启事务失败");
        tx.insert(TestEntity {
            id: "d".to_string(),
            org_id: None,
            owner_user_id: None,
        })
        .await
        .expect("事务插入失败");
        tx.commit().await.expect("提交失败");
    }
    assert!(repo.get("d").await.expect("查询失败").is_some());

    {
        let mut tx = repo.begin().await.expect("开启事务失败");
        tx.insert(TestEntity {
            id: "e".to_string(),
            org_id: None,
            owner_user_id: None,
        })
        .await
        .expect("事务插入失败");
        tx.rollback().await.expect("回滚失败");
    }
    assert!(repo.get("e").await.expect("查询失败").is_none());
}

// ------------------------------------------------------------- BlobStore fake

#[tokio::test]
async fn blob_store_put_get_list_and_multipart() {
    let store = InMemoryBlobStore::new();
    store.put("a/one.bin", b"hello").await.expect("写入失败");
    store.put("a/two.bin", b"world!").await.expect("写入失败");
    store.put("b/three.bin", b"x").await.expect("写入失败");

    assert_eq!(
        store.get("a/one.bin").await.expect("读取失败"),
        b"hello".to_vec()
    );
    let listed = store.list("a/").await.expect("列举失败");
    assert_eq!(
        listed
            .iter()
            .map(|meta| meta.key.as_str())
            .collect::<Vec<_>>(),
        vec!["a/one.bin", "a/two.bin"]
    );
    assert!(matches!(
        store.get("missing").await,
        Err(BlobStoreError::NotFound(_))
    ));

    let upload = store.create_multipart("big.bin").await.expect("创建失败");
    store
        .upload_part(&upload.upload_id, 1, b"hello ")
        .await
        .expect("上传分片失败");
    store
        .upload_part(&upload.upload_id, 2, b"world")
        .await
        .expect("上传分片失败");
    let meta = store
        .complete_multipart(&upload.upload_id)
        .await
        .expect("完成分片失败");
    assert_eq!(meta.size_bytes, 11);
    assert_eq!(
        store.get("big.bin").await.expect("读取失败"),
        b"hello world".to_vec()
    );

    store.delete("a/one.bin").await.expect("删除失败");
    assert!(matches!(
        store.get("a/one.bin").await,
        Err(BlobStoreError::NotFound(_))
    ));

    assert!(matches!(
        store
            .set_lifecycle(LifecycleRule {
                prefix: "a/".to_string(),
                expire_after_days: 7,
            })
            .await,
        Err(BlobStoreError::Unsupported(_))
    ));
}

// ------------------------------------------------------- InferenceRuntime fake

#[tokio::test]
async fn inference_runtime_loads_infers_and_unloads() {
    let output = demo_output();
    let runtime = FakeInferenceRuntime::with_outputs(vec![output.clone()]);
    let spec = RuntimeModelSpec {
        model_id: "fire-detector".to_string(),
        version: "1.0.0".to_string(),
        artifact_uri: Some("models/fire.onnx".to_string()),
        backend: BackendKind::InProcess,
        execution_provider: "cpu".to_string(),
        resource_profile: None,
    };
    let loaded = runtime.load(spec).await.expect("加载失败");
    assert_eq!(loaded.model_id, "fire-detector");
    assert_eq!(runtime.loaded_count(), 1);

    let request = InferenceRequest {
        model_id: "fire-detector".to_string(),
        model_version: "1.0.0".to_string(),
        frames: vec![FrameInput {
            width: 640,
            height: 480,
            rgb: Some(vec![0; 16]),
            ir: None,
            audio: None,
        }],
        time: time_anchor(),
    };
    assert_eq!(
        runtime.infer(request).await.expect("推理失败"),
        vec![output]
    );

    let missing = InferenceRequest {
        model_id: "unknown".to_string(),
        model_version: "1.0.0".to_string(),
        frames: Vec::new(),
        time: time_anchor(),
    };
    assert!(matches!(
        runtime.infer(missing).await,
        Err(RuntimeError::NotFound(_))
    ));

    let capabilities = runtime.capabilities().await.expect("能力查询失败");
    assert!(capabilities.supports_batching);
    assert_eq!(
        runtime.health().await.expect("健康检查失败"),
        HealthStatus::Healthy
    );

    runtime
        .unload("fire-detector", "1.0.0")
        .await
        .expect("卸载失败");
    assert_eq!(runtime.loaded_count(), 0);
    assert!(matches!(
        runtime.unload("fire-detector", "1.0.0").await,
        Err(RuntimeError::NotFound(_))
    ));
}

// --------------------------------------------------------- ModelCatalog fake

#[tokio::test]
async fn model_catalog_registers_validates_and_rejects_invalid() {
    let catalog = InMemoryModelCatalog::new();
    let metadata = valid_metadata();
    let registration = catalog.register(metadata.clone()).await.expect("注册失败");
    assert_eq!(registration.model_id, "fire-detector");
    assert_eq!(catalog.model_count(), 1);

    assert!(matches!(
        catalog.register(metadata.clone()).await,
        Err(CatalogError::AlreadyExists(_))
    ));

    let report = catalog
        .validate("fire-detector", "1.0.0")
        .await
        .expect("校验失败");
    assert!(report.ok);
    assert_eq!(
        catalog
            .list_versions("fire-detector")
            .await
            .expect("版本列表失败"),
        vec!["1.0.0".to_string()]
    );
    assert_eq!(
        catalog
            .license("fire-detector", "1.0.0")
            .await
            .expect("许可证查询失败")
            .spdx_id,
        "Apache-2.0"
    );
    assert_eq!(
        catalog
            .health("fire-detector", "1.0.0")
            .await
            .expect("健康检查失败"),
        HealthStatus::Healthy
    );

    let canary = catalog
        .set_canary("fire-detector", "1.0.0", 25)
        .await
        .expect("灰度设置失败");
    assert_eq!(canary.percent, 25);
    assert_eq!(catalog.canary_of("fire-detector", "1.0.0"), Some(25));
    assert!(matches!(
        catalog.set_canary("fire-detector", "1.0.0", 101).await,
        Err(CatalogError::InvalidMetadata(_))
    ));

    let mut invalid = metadata;
    invalid.class_names.clear();
    assert!(matches!(
        catalog.register(invalid).await,
        Err(CatalogError::InvalidMetadata(_))
    ));
}

// -------------------------------------------------------- FusionPolicy 分派

#[test]
fn fusion_registry_dispatches_by_kind() {
    let mut registry = FusionPolicyRegistry::new();
    assert!(registry
        .register(Arc::new(PassthroughFusionPolicy::new(OutputKind::Bbox)))
        .is_none());
    assert_eq!(registry.kinds(), vec![OutputKind::Bbox]);

    let inputs = vec![demo_output(), demo_output()];
    let fused = registry
        .fuse(OutputKind::Bbox, &inputs, &FusionParams::default())
        .expect("融合失败");
    assert_eq!(fused.len(), 2);

    let classification = InferenceOutput::new(
        InferencePayload::Classification { labels: Vec::new() },
        Some(0.2),
        ConfidenceSemantics::Sigmoid,
        time_anchor(),
        provenance("classifier"),
    );
    let mixed = vec![demo_output(), classification];
    assert!(matches!(
        registry.fuse(OutputKind::Bbox, &mixed, &FusionParams::default()),
        Err(FusionError::InvalidInput(_))
    ));
    assert!(matches!(
        registry.fuse(OutputKind::Classification, &mixed, &FusionParams::default()),
        Err(FusionError::NoPolicyForKind(OutputKind::Classification))
    ));
}
