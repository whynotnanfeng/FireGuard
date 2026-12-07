//! 推理端口适配的行为测试（P-C01 / P-C03）。
//!
//! 不依赖真实 ONNX 与 onnxruntime.dll：
//! - `RuntimeAdapter` 只验证失败路径、能力声明与健康状态；
//! - `BBoxFusionPolicy` 验证 bbox 信封的融合结果与 `OutputKind` 对齐。

use std::path::PathBuf;

use fg_contracts::events::HealthStatus;
use fg_contracts::ports::fusion_policy::{
    FusionError, FusionParams as ContractFusionParams, FusionPolicy as ContractFusionPolicy,
};
use fg_contracts::ports::inference_runtime::{
    InferenceRequest, InferenceRuntime, RuntimeError, RuntimeModelSpec,
};
use fg_domain::provenance::{BackendKind, Provenance};
use fg_domain::result::{
    BboxItem, ConfidenceSemantics, InferenceOutput, InferencePayload, OutputKind,
};
use fg_domain::time::TimeAnchor;
use fg_infer::fusion_policy::{BBoxFusionPolicy, FusionKind};
use fg_infer::ports::RuntimeAdapter;

fn anchor() -> TimeAnchor {
    TimeAnchor {
        media_pts_ms: 1000,
        abs_ms: 1_700_000_000_000,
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
        run_id: "run-test".to_string(),
        latency_ms: 1.0,
        worker_id: None,
    }
}

fn runtime_spec(artifact_uri: Option<&str>) -> RuntimeModelSpec {
    RuntimeModelSpec {
        model_id: "m1".to_string(),
        version: "1.0.0".to_string(),
        artifact_uri: artifact_uri.map(str::to_string),
        backend: BackendKind::InProcess,
        execution_provider: "cpu".to_string(),
        resource_profile: None,
    }
}

#[tokio::test]
async fn runtime_reports_missing_model_and_capabilities() {
    let adapter = RuntimeAdapter::new(PathBuf::from("missing/onnxruntime.dll"), 1);

    let err = adapter.load(runtime_spec(None)).await.unwrap_err();
    assert!(matches!(err, RuntimeError::InvalidRequest(_)));

    let err = adapter
        .load(runtime_spec(Some("definitely-not-a-model.onnx")))
        .await
        .unwrap_err();
    assert!(matches!(err, RuntimeError::BackendUnavailable(_)));

    let capabilities = adapter.capabilities().await.unwrap();
    assert!(!capabilities.supports_batching);
    assert_eq!(capabilities.max_batch, 1);
    assert!(capabilities.backends.contains(&BackendKind::InProcess));
    assert!(capabilities
        .execution_providers
        .contains(&"cpu".to_string()));

    assert_eq!(adapter.health().await.unwrap(), HealthStatus::Healthy);

    let request = InferenceRequest {
        model_id: "m1".to_string(),
        model_version: "1.0.0".to_string(),
        frames: Vec::new(),
        time: anchor(),
    };
    assert!(matches!(
        adapter.infer(request).await,
        Err(RuntimeError::NotFound(_))
    ));
    assert!(matches!(
        adapter.unload("m1", "1.0.0").await,
        Err(RuntimeError::NotFound(_))
    ));
}

fn bbox_output(model_id: &str, boxes: Vec<BboxItem>) -> InferenceOutput {
    InferenceOutput::new(
        InferencePayload::Bbox { boxes },
        Some(0.9),
        ConfidenceSemantics::Probability,
        anchor(),
        provenance(model_id),
    )
}

fn box_item(xyxy: [f32; 4], score: f32, class_name: &str) -> BboxItem {
    BboxItem {
        xyxy,
        class_id: 0,
        class_name: class_name.to_string(),
        score,
    }
}

#[test]
fn bbox_policy_fuses_same_class_into_one_box() {
    let policy = BBoxFusionPolicy::new();
    let inputs = vec![
        bbox_output("m1", vec![box_item([0.0, 0.0, 100.0, 100.0], 0.9, "fire")]),
        bbox_output("m2", vec![box_item([2.0, 2.0, 102.0, 102.0], 0.8, "fire")]),
    ];
    let params = ContractFusionParams {
        iou_threshold: 0.55,
        min_score: 0.0,
        weights: Default::default(),
    };

    let fused = policy.fuse(&inputs, &params).unwrap();
    assert_eq!(fused.len(), 1);
    assert_eq!(fused[0].output_kind, OutputKind::Bbox);
    assert!(fused[0].is_consistent());

    let InferencePayload::Bbox { boxes } = &fused[0].payload else {
        panic!("融合结果必须是 bbox 载荷");
    };
    assert_eq!(boxes.len(), 1);
    assert_eq!(boxes[0].class_name, "fire");
    assert!(boxes[0].score >= 0.8);

    // 时间与溯源沿用第一个输入，保持“同帧同批”的语义。
    assert_eq!(fused[0].time.media_pts_ms, 1000);
    assert_eq!(fused[0].provenance.model_id, "m1");
}

#[test]
fn bbox_policy_keeps_different_classes_and_applies_min_score() {
    let policy = BBoxFusionPolicy::new();
    let inputs = vec![bbox_output(
        "m1",
        vec![
            box_item([0.0, 0.0, 100.0, 100.0], 0.9, "fire"),
            box_item([0.0, 0.0, 100.0, 100.0], 0.2, "smoke"),
        ],
    )];

    let params = ContractFusionParams {
        iou_threshold: 0.55,
        min_score: 0.5,
        weights: Default::default(),
    };
    let fused = policy.fuse(&inputs, &params).unwrap();
    let InferencePayload::Bbox { boxes } = &fused[0].payload else {
        panic!("融合结果必须是 bbox 载荷");
    };
    // smoke 低于 min_score 被丢弃，只剩 fire。
    assert_eq!(boxes.len(), 1);
    assert_eq!(boxes[0].class_name, "fire");
}

#[test]
fn bbox_policy_rejects_non_bbox_payload() {
    let policy = BBoxFusionPolicy::new();
    let input = InferenceOutput::new(
        InferencePayload::Classification { labels: Vec::new() },
        None,
        ConfidenceSemantics::Probability,
        anchor(),
        provenance("m1"),
    );
    let err = policy
        .fuse(&[input], &ContractFusionParams::default())
        .unwrap_err();
    assert!(matches!(err, FusionError::InvalidInput(_)));
}

#[test]
fn fusion_kind_maps_to_output_kind() {
    assert_eq!(OutputKind::from(FusionKind::Bbox), OutputKind::Bbox);
    assert_eq!(
        FusionKind::try_from(OutputKind::Bbox).unwrap(),
        FusionKind::Bbox
    );
    assert_eq!(
        FusionKind::try_from(OutputKind::Classification),
        Err(OutputKind::Classification)
    );
}
