//! 推理器元数据回归：迁移自 `docs/reference/test-scenarios-migration.md` 的
//! `test_detector.py`（6 个场景）。
//!
//! **重要缺口**：Rust 的元数据解析全部内联在 `Detector::load`（遍历
//! `names`/`classes`/`categories`/`category_map` 自定义元数据），构造它需要
//! ort 运行时（onnxruntime.dll）和真实 ONNX 文件，超出离线集成测试范围。
//! `class_name_for`（label_config 优先、回落到 class_names）与 RT-DETR 后处理
//! 也是私有函数，需在 src 内联测试。
//!
//! 覆盖状态：
//! - `test_detector_singleton`：**部分**。进程级推理线程池是单例（`ptr::eq`）；
//!   每模型 Detector 会话池需真实 ONNX，未覆盖。
//! - `test_label_mapping_isolation`：需内联（`class_name_for` 私有）。
//! - `test_mapping_with_string_keys`：需内联（元数据解析在 `Detector::load` 内）。
//! - `test_rt_detr_variant_mapping`：需内联（`postprocess_rgbir` 私有）。
//! - `test_videostream_mapping_propagation`：需内联/上层任务链路。
//! - `test_metadata_extraction`：需内联（`Detector::load` 内联解析多种 metadata 格式）。
//!
//! 本文件另补一条公开面：`InferenceRuntime` 的懒加载契约——首次 `detector()`
//! 之前不触碰 ONNX Runtime，缺失运行时给出可诊断错误而不是 panic。

use std::path::{Path, PathBuf};

use fg_infer::runtime::{model_pool, InferenceRuntime};

#[test]
fn model_pool_is_process_singleton() {
    let first = model_pool();
    let second = model_pool();
    assert!(
        std::ptr::eq(first, second),
        "推理线程池必须是进程级唯一实例，避免每帧重建线程"
    );
    let threads = first.current_num_threads();
    assert!(
        (2..=4).contains(&threads),
        "常驻线程池线程数应限制在 2..=4，实际 {threads}"
    );
}

#[test]
fn inference_runtime_is_lazy_and_reports_missing_runtime() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let missing_dll = std::env::temp_dir().join(format!(
        "fg-it-missing-onnxruntime-{}-{nanos}.dll",
        std::process::id()
    ));
    let mut runtime = InferenceRuntime::new(PathBuf::from(&missing_dll), 2);

    // 构造时不加载运行时：API 启动不能被 ONNX 初始化拖慢。
    let first = match runtime.detector(Path::new("no-such-model.onnx"), false) {
        Ok(_) => panic!("缺少 onnxruntime.dll 时不应加载成功"),
        Err(err) => format!("{err:#}"),
    };
    assert!(
        first.contains("onnxruntime.dll"),
        "错误信息应明确指向缺失的运行时: {first}"
    );

    // 失败后再次调用仍是 Err（状态可重复探测，不会 panic/挂起）。
    assert!(runtime
        .detector(Path::new("no-such-model.onnx"), false)
        .is_err());
}
