//! P-A09 模型上传校验：ONNX 结构化扫描、算子白名单与资源上限。
//!
//! 所有用例都在测试内手工构造 protobuf 字节，不依赖真实 ONNX 文件，也不加载 ort。

use fg_server::model_guard::{
    validate_model_bytes_with, validate_model_file_with, ModelLimits, ModelReject,
};
use fg_server::onnx_scan::{scan_onnx_with_limits, OpPolicy, ScanError, ScanLimits};

fn model_limits() -> ModelLimits {
    ModelLimits {
        max_bytes: 16 * 1024 * 1024,
        require_attestation: false,
    }
}

fn default_scan() -> ScanLimits {
    ScanLimits::new(10_000, 8, 64 * 1024 * 1024)
}

fn strict_policy() -> OpPolicy {
    OpPolicy::from_parts(Vec::new(), true)
}

fn relaxed_policy() -> OpPolicy {
    OpPolicy::from_parts(Vec::new(), false)
}

fn push_varint(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let mut byte = (value & 0x7f) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            return;
        }
    }
}

fn varint_field(field: u32, value: u64) -> Vec<u8> {
    let mut out = Vec::new();
    push_varint(&mut out, u64::from(field) << 3);
    push_varint(&mut out, value);
    out
}

fn bytes_field(field: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    push_varint(&mut out, (u64::from(field) << 3) | 2);
    push_varint(&mut out, payload.len() as u64);
    out.extend_from_slice(payload);
    out
}

fn node(op: &str) -> Vec<u8> {
    bytes_field(4, op.as_bytes())
}

fn node_with_subgraph(op: &str, subgraph: &[u8]) -> Vec<u8> {
    let attribute = bytes_field(6, subgraph);
    let mut out = node(op);
    out.extend(bytes_field(5, &attribute));
    out
}

fn graph(nodes: &[Vec<u8>], initializers: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    for item in nodes {
        out.extend(bytes_field(1, item));
    }
    for init in initializers {
        out.extend(bytes_field(5, init));
    }
    out
}

fn model(graph: &[u8]) -> Vec<u8> {
    let mut out = varint_field(1, 8);
    out.extend(bytes_field(2, b"fireguard-test"));
    out.extend(bytes_field(7, graph));
    out
}

fn tensor_declared(dims: &[u64], data_type: u64) -> Vec<u8> {
    let mut out = Vec::new();
    for dim in dims {
        out.extend(varint_field(1, *dim));
    }
    out.extend(varint_field(2, data_type));
    out
}

/// data_location = EXTERNAL(1)
fn tensor_external_location() -> Vec<u8> {
    let mut out = tensor_declared(&[1], 1);
    out.extend(varint_field(14, 1));
    out
}

/// external_data 条目：key=location / value=weights.bin
fn tensor_external_entry() -> Vec<u8> {
    let mut out = tensor_declared(&[4], 1);
    let mut entry = Vec::new();
    entry.extend(bytes_field(1, b"location"));
    entry.extend(bytes_field(2, b"weights.bin"));
    out.extend(bytes_field(13, &entry));
    out
}

#[test]
fn accepts_minimal_conv_model() {
    let bytes = model(&graph(&[node("Conv")], &[]));
    let summary = scan_onnx_with_limits(&bytes, &default_scan()).expect("扫描合法模型");
    assert_eq!(summary.node_count, 1);
    assert_eq!(summary.op_types.get("Conv"), Some(&1));
    assert_eq!(summary.max_depth, 1);
    assert!(!summary.has_external_data);
    validate_model_bytes_with(
        "model.onnx",
        &bytes,
        &model_limits(),
        &default_scan(),
        &strict_policy(),
    )
    .expect("合法模型应通过校验");
}

#[test]
fn unknown_op_rejected_in_strict_mode() {
    let bytes = model(&graph(&[node("TotallyCustomOp")], &[]));
    let err = validate_model_bytes_with(
        "model.onnx",
        &bytes,
        &model_limits(),
        &default_scan(),
        &strict_policy(),
    )
    .expect_err("未知算子应被拒绝");
    assert_eq!(
        err,
        ModelReject::UnsupportedOps {
            ops: vec!["TotallyCustomOp".to_string()],
            total: 1,
        }
    );
}

#[test]
fn unknown_op_allowed_in_relaxed_mode() {
    let bytes = model(&graph(&[node("TotallyCustomOp")], &[]));
    validate_model_bytes_with(
        "model.onnx",
        &bytes,
        &model_limits(),
        &default_scan(),
        &relaxed_policy(),
    )
    .expect("非严格模式应放行并只告警");
}

#[test]
fn rejects_control_flow_ops() {
    for op in ["If", "Loop", "Scan"] {
        let bytes = model(&graph(&[node(op)], &[]));
        assert!(
            matches!(
                validate_model_bytes_with(
                    "model.onnx",
                    &bytes,
                    &model_limits(),
                    &default_scan(),
                    &strict_policy(),
                ),
                Err(ModelReject::UnsupportedOps { .. })
            ),
            "控制流算子 {op} 应被拒绝"
        );
    }
}

#[test]
fn rejects_external_data_location() {
    let bytes = model(&graph(&[node("Conv")], &[tensor_external_location()]));
    assert_eq!(
        validate_model_bytes_with(
            "model.onnx",
            &bytes,
            &model_limits(),
            &default_scan(),
            &strict_policy(),
        ),
        Err(ModelReject::ExternalData)
    );
}

#[test]
fn rejects_external_data_entry() {
    let bytes = model(&graph(&[node("Conv")], &[tensor_external_entry()]));
    assert_eq!(
        validate_model_bytes_with(
            "model.onnx",
            &bytes,
            &model_limits(),
            &default_scan(),
            &strict_policy(),
        ),
        Err(ModelReject::ExternalData)
    );
}

#[test]
fn rejects_truncated_input_without_panic() {
    let mut bytes = model(&graph(&[node("Conv")], &[]));
    bytes.pop();
    assert!(matches!(
        validate_model_bytes_with(
            "model.onnx",
            &bytes,
            &model_limits(),
            &default_scan(),
            &strict_policy(),
        ),
        Err(ModelReject::Malformed(_))
    ));
}

#[test]
fn rejects_invalid_varint_without_panic() {
    let mut bytes = vec![0x08];
    bytes.extend_from_slice(&[0xff; 11]);
    assert!(matches!(
        validate_model_bytes_with(
            "model.onnx",
            &bytes,
            &model_limits(),
            &default_scan(),
            &strict_policy(),
        ),
        Err(ModelReject::Malformed(_))
    ));
}

#[test]
fn rejects_overlong_length_without_panic() {
    let mut bytes = Vec::new();
    push_varint(&mut bytes, (7u64 << 3) | 2);
    push_varint(&mut bytes, 1u64 << 50);
    bytes.extend_from_slice(&[0u8; 4]);
    assert!(matches!(
        validate_model_bytes_with(
            "model.onnx",
            &bytes,
            &model_limits(),
            &default_scan(),
            &strict_policy(),
        ),
        Err(ModelReject::Malformed(_))
    ));
}

#[test]
fn enforces_node_limit() {
    let bytes = model(&graph(&[node("Conv"), node("Relu"), node("Max")], &[]));
    let scan = ScanLimits::new(2, 8, 1 << 20);
    assert_eq!(
        scan_onnx_with_limits(&bytes, &scan),
        Err(ScanError::NodeLimit { limit: 2 })
    );
    assert_eq!(
        validate_model_bytes_with(
            "model.onnx",
            &bytes,
            &model_limits(),
            &scan,
            &strict_policy()
        ),
        Err(ModelReject::TooManyNodes { limit: 2 })
    );
}

#[test]
fn enforces_depth_limit() {
    let mut inner = graph(&[node("Conv")], &[]);
    for _ in 0..3 {
        inner = graph(&[node_with_subgraph("Conv", &inner)], &[]);
    }
    let bytes = model(&inner);
    let scan = ScanLimits::new(10_000, 2, 1 << 20);
    assert_eq!(
        scan_onnx_with_limits(&bytes, &scan),
        Err(ScanError::DepthLimit { limit: 2 })
    );
    assert_eq!(
        validate_model_bytes_with(
            "model.onnx",
            &bytes,
            &model_limits(),
            &scan,
            &strict_policy()
        ),
        Err(ModelReject::TooDeep { limit: 2 })
    );
}

#[test]
fn enforces_initializer_limit() {
    let tensor = tensor_declared(&[1000, 1000], 1);
    let bytes = model(&graph(&[node("Conv")], &[tensor]));
    let scan = ScanLimits::new(10_000, 8, 1024);
    assert!(matches!(
        scan_onnx_with_limits(&bytes, &scan),
        Err(ScanError::InitializerLimit { .. })
    ));
    assert!(matches!(
        validate_model_bytes_with(
            "model.onnx",
            &bytes,
            &model_limits(),
            &scan,
            &strict_policy()
        ),
        Err(ModelReject::InitializerTooLarge { .. })
    ));
}

#[test]
fn whitelist_extra_op_is_allowed() {
    let bytes = model(&graph(&[node("MyFancyOp")], &[]));
    let policy = OpPolicy::from_parts(vec!["MyFancyOp".to_string()], true);
    validate_model_bytes_with(
        "model.onnx",
        &bytes,
        &model_limits(),
        &default_scan(),
        &policy,
    )
    .expect("显式追加的算子应放行");
}

#[test]
fn file_validation_runs_structured_scan() {
    let dir = tempfile::tempdir().expect("创建临时目录");
    let ok_path = dir.path().join("ok.onnx");
    std::fs::write(&ok_path, model(&graph(&[node("Conv")], &[]))).unwrap();
    validate_model_file_with(
        &ok_path,
        "ok.onnx",
        &model_limits(),
        &default_scan(),
        &strict_policy(),
    )
    .expect("合法模型文件应通过");

    let bad_path = dir.path().join("bad.onnx");
    std::fs::write(
        &bad_path,
        model(&graph(&[node("Conv")], &[tensor_external_location()])),
    )
    .unwrap();
    assert_eq!(
        validate_model_file_with(
            &bad_path,
            "bad.onnx",
            &model_limits(),
            &default_scan(),
            &strict_policy(),
        ),
        Err(ModelReject::ExternalData)
    );
}
