//! MCCF 与 Python 独立包（`fusion_algorithm/mccf`）的对拍回归。
//!
//! 数据集 `tests/data/mccf_parity.json` 由 Python 独立包在随机生成的 60 帧上
//! 生成（三模型 + 通用模型、随机模型权重、随机有无真实红外、随机多簇/重叠框）。
//! 本测试逐帧运行 Rust 实现并逐输出框比较类别、置信度、坐标与贡献模型集合。

use fg_infer::mccf::{
    MccfClass, MccfEngine, MccfInputDetection, MccfModelInput, MccfModelKind, MccfParams,
};
use serde_json::Value;

fn kind_of(raw: &str) -> MccfModelKind {
    match raw {
        "lhrf" => MccfModelKind::Lhrf,
        "vlfire" => MccfModelKind::Vlfire,
        "rgbt" => MccfModelKind::Rgbt,
        _ => MccfModelKind::Generic,
    }
}

#[test]
fn rust_mccf_matches_python_reference_on_random_frames() {
    let raw = include_str!("data/mccf_parity.json");
    let data: Value = serde_json::from_str(raw).expect("parity json");
    let frames = data["frames"].as_array().expect("frames");
    assert!(frames.len() >= 50, "对拍样本不足: {}", frames.len());

    let engine = MccfEngine::new(MccfParams::default());
    let mut checked_boxes = 0usize;
    let mut max_conf_diff = 0.0f64;
    let mut max_box_diff = 0.0f64;

    for (frame_index, frame) in frames.iter().enumerate() {
        let has_ir = frame["has_ir"].as_bool().expect("has_ir");
        let mut tag = 0usize;
        let mut models = Vec::new();
        for model in frame["models"].as_array().expect("models") {
            let kind = kind_of(model["kind"].as_str().unwrap_or(""));
            let mut detections = Vec::new();
            for det in model["dets"].as_array().expect("dets") {
                let class_name = det["cls"].as_str().expect("cls").to_string();
                let class = MccfClass::from_label(&class_name).expect("Fire/Smoke");
                let box_values = det["box"].as_array().expect("box");
                detections.push(MccfInputDetection {
                    class,
                    confidence: det["conf"].as_f64().expect("conf") as f32,
                    bbox: [
                        box_values[0].as_f64().unwrap() as f32,
                        box_values[1].as_f64().unwrap() as f32,
                        box_values[2].as_f64().unwrap() as f32,
                        box_values[3].as_f64().unwrap() as f32,
                    ],
                    class_name,
                    tag,
                });
                tag += 1;
            }
            models.push(MccfModelInput {
                kind,
                prior_weight: model["weight"].as_f64().unwrap_or(1.0) as f32,
                detections,
            });
        }

        let actual = engine.fuse_frame(&models, has_ir);
        let expected = frame["expected"].as_array().expect("expected");
        assert_eq!(
            actual.len(),
            expected.len(),
            "frame {frame_index}: 输出框数量不一致 actual={} expected={}",
            actual.len(),
            expected.len()
        );
        for (j, (got, want)) in actual.iter().zip(expected).enumerate() {
            let exp_classes = want["cls"].as_str().unwrap();
            assert_eq!(
                got.class.canonical().to_ascii_lowercase(),
                exp_classes,
                "frame {frame_index} box {j}: 类别"
            );
            let exp_box = want["box"].as_array().unwrap();
            for k in 0..4 {
                let diff = (got.bbox[k] as f64 - exp_box[k].as_f64().unwrap()).abs();
                max_box_diff = max_box_diff.max(diff);
                assert!(
                    diff <= 2e-2,
                    "frame {frame_index} box {j} 坐标[{k}] 偏差 {diff}: got {:?} want {:?}",
                    got.bbox,
                    exp_box
                );
            }
            let exp_conf = want["conf"].as_f64().unwrap();
            let diff_conf = (got.confidence as f64 - exp_conf).abs();
            max_conf_diff = max_conf_diff.max(diff_conf);
            assert!(
                diff_conf <= 5e-4,
                "frame {frame_index} box {j} 置信度偏差 {diff_conf}: got {} want {exp_conf}",
                got.confidence
            );
            let exp_sources: Vec<String> = want["sources"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap().to_string())
                .collect();
            let got_sources: Vec<String> = got
                .sources
                .iter()
                .map(|kind| kind.code().to_string())
                .collect();
            assert_eq!(
                got_sources, exp_sources,
                "frame {frame_index} box {j}: 贡献模型集合"
            );
            checked_boxes += 1;
        }
    }
    assert!(checked_boxes > 60, "对拍覆盖的融合框过少: {checked_boxes}");
    eprintln!(
        "MCCF 对拍通过：{} 帧 / {} 框，最大置信度偏差={max_conf_diff:.2e}，最大坐标偏差={max_box_diff:.2e}",
        frames.len(),
        checked_boxes
    );
}
