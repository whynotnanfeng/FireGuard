//! 多模型融合：MCDF（Multi-model Collaborative Detection Fusion，多模型协同检测融合）+ 非火/烟类别回退到 WBF。
//!
//! 自 2026-12-19 起，多模型检测结果层的融合算法替换为独立包
//! `fusion_algorithm/mcdf`（见 [`crate::mcdf`]）：温度校准、逐帧证据权重、
//! 按类链式 WBF 聚类、簇内最大权重衰减与多模型共识增益。
//!
//! 与旧三层融合的边界：
//! - 单模型任务直接返回层 1（类别启用/阈值）过滤后的模型输出，不做校准与衰减；
//! - 多模型任务：Fire / Smoke 类别进入 MCDF；其他类别（person、others 等）沿用
//!   修正后的 WBF 加权框融合，避免通用检测平台丢失非火情类别；
//! - 层 1 的逐模型逐类阈值与启用类别配置保留（产品功能），融合输出不再二次阈值过滤。
//!
//! 策略接口见 [`crate::fusion_policy`]，本模块公共入口保持签名兼容。

use std::collections::BTreeMap;
use std::collections::HashMap;

use fg_domain::Detection;

use crate::fusion_policy::FusionParams as PolicyFusionParams;
use crate::fusion_policy::{FusionKind, FusionRegistry};
use crate::mcdf::{
    McdfClass, McdfEngine, McdfInputDetection, McdfModelInput, McdfModelKind, McdfParams,
};

#[derive(Debug, Clone)]
pub struct ModelDetection {
    pub model_weight: f32,
    pub detections: Vec<Detection>,
    pub input_types: Vec<String>,
    pub is_rgbir: bool,
    /// 单输入 query 头模型（输出 `pred_boxes` + `pred_scores`，如 MVLFireNet）。
    /// 用于 MCDF 模型角色识别（选择对应的温度校准系数）。
    pub is_query_head: bool,
    pub per_class_config: HashMap<String, ClassConfig>,
}

/// 类别阈值配置定义在 `fg-domain`，这里保留原路径 `infer::fusion::ClassConfig`。
pub use fg_domain::ClassConfig;

/// 按模型结构推断 MCDF 角色：
/// - 双输入（rgb + ir）→ `Rgbt`（FireRGBTNet，需要真实红外）；
/// - 单输入 query 头 → `Vlfire`（MVLFireNet）；
/// - 单输入 YOLO 密集头可见光模型 → `Lhrf`（LHRF-YOLO 及同结构模型）；
/// - 纯 IR 单输入等其它模型 → `Generic`（不做温度校准，T=1）。
pub fn mcdf_kind_of(md: &ModelDetection) -> McdfModelKind {
    if md.is_rgbir {
        return McdfModelKind::Rgbt;
    }
    if md.is_query_head {
        return McdfModelKind::Vlfire;
    }
    let has_rgb = md.input_types.iter().any(|t| t == "rgb");
    let has_ir = md.input_types.iter().any(|t| t == "ir");
    if has_ir && !has_rgb {
        McdfModelKind::Generic
    } else {
        McdfModelKind::Lhrf
    }
}

pub struct FusionEngine {
    registry: FusionRegistry,
    pub wbf_iou: f32,
    pub default_threshold: f32,
}

impl FusionEngine {
    pub fn new(wbf_iou: f32, default_threshold: f32) -> Self {
        Self {
            registry: FusionRegistry::with_defaults(),
            wbf_iou,
            default_threshold,
        }
    }

    /// 多模型融合入口。
    ///
    /// `has_ir` 表示当前帧是否有真实红外成像输入：没有时 MCDF 会门控掉需要红外的
    /// 双光模型（`Rgbt`），与独立算法包 `has_ir=false` 的语义一致。
    pub fn fuse(&mut self, results: Vec<ModelDetection>, has_ir: bool) -> Vec<Detection> {
        if results.is_empty() {
            return Vec::new();
        }
        if results.len() == 1 {
            return self.layer1_filter(results).remove(0).detections;
        }

        let layer1 = self.layer1_filter(results);
        let mcdf = McdfEngine::new(McdfParams {
            wbf_iou: self.wbf_iou,
            ..Default::default()
        });

        // tags[tag] 保存该输入框的溯源信息，MCDF 输出通过 members 回指并合并。
        let mut tags: Vec<Vec<fg_domain::Provenance>> = Vec::new();
        let mut models: Vec<McdfModelInput> = Vec::with_capacity(layer1.len());
        // 非 Fire/Smoke 类别沿用通用 WBF（等权或按模型权重）。
        let mut fallback: Vec<(Detection, f32)> = Vec::new();
        for md in &layer1 {
            let mut detections = Vec::new();
            for det in &md.detections {
                match McdfClass::from_label(&det.class_name) {
                    Some(class) => {
                        let tag = tags.len();
                        tags.push(det.sources.clone());
                        detections.push(McdfInputDetection {
                            class,
                            confidence: det.confidence,
                            bbox: [
                                det.bbox[0] as f32,
                                det.bbox[1] as f32,
                                det.bbox[2] as f32,
                                det.bbox[3] as f32,
                            ],
                            class_name: det.class_name.clone(),
                            tag,
                        });
                    }
                    None => fallback.push((det.clone(), md.model_weight)),
                }
            }
            models.push(McdfModelInput {
                kind: mcdf_kind_of(md),
                prior_weight: md.model_weight,
                detections,
            });
        }

        let mut output: Vec<Detection> = mcdf
            .fuse_frame(&models, has_ir)
            .into_iter()
            .map(|fused| {
                let mut detection = Detection::new(
                    [
                        fused.bbox[0].round() as i32,
                        fused.bbox[1].round() as i32,
                        fused.bbox[2].round() as i32,
                        fused.bbox[3].round() as i32,
                    ],
                    fused.confidence,
                    fused.class_name,
                );
                for tag in &fused.members {
                    if let Some(sources) = tags.get(*tag) {
                        for source in sources {
                            detection.attach_source(source.clone());
                        }
                    }
                }
                detection
            })
            .collect();

        if !fallback.is_empty() {
            output.extend(fuse_weighted(fallback, self.wbf_iou));
        }
        output
    }

    /// 通过策略注册表融合一组已归一化的检测框。
    ///
    /// 与 [`FusionEngine::fuse`] 的区别：这里没有模型权重信息，按等权重融合，
    /// 供"按 output_kind 分派策略"的调用方使用；现有 `fuse` 行为保持不变。
    pub fn fuse_detections(&self, detections: &[Detection]) -> Vec<Detection> {
        let params = PolicyFusionParams {
            iou_threshold: self.wbf_iou,
            default_threshold: self.default_threshold,
        };
        self.registry.fuse(FusionKind::Bbox, detections, &params)
    }

    fn layer1_filter(&self, results: Vec<ModelDetection>) -> Vec<ModelDetection> {
        results
            .into_iter()
            .map(|mut md| {
                md.detections.retain(|det| {
                    let cfg = md.per_class_config.get(&det.class_name);
                    let enabled = cfg.map(|c| c.enabled).unwrap_or(true);
                    let threshold = cfg.map(|c| c.threshold).unwrap_or(self.default_threshold);
                    enabled && det.confidence >= threshold
                });
                md
            })
            .collect()
    }
}

/// 融合带权重的检测框；`fusion_policy` 的等权重路径与非火/烟类别回退复用。
pub(crate) fn fuse_weighted(items: Vec<(Detection, f32)>, iou_threshold: f32) -> Vec<Detection> {
    // BTreeMap 保证类别输出顺序稳定，不受 HashMap 遍历顺序影响。
    let mut by_class: BTreeMap<String, Vec<(Detection, f32)>> = BTreeMap::new();
    for (det, weight) in items {
        by_class
            .entry(det.class_name.clone())
            .or_default()
            .push((det, weight));
    }

    let mut output = Vec::new();
    for (_, mut items) in by_class {
        // 确定性聚类顺序：置信度降序 + 坐标升序，避免模型返回顺序影响链式重叠结果。
        items.sort_by(|a, b| {
            b.0.confidence
                .partial_cmp(&a.0.confidence)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.bbox.cmp(&b.0.bbox))
        });
        let mut used = vec![false; items.len()];
        for i in 0..items.len() {
            if used[i] {
                continue;
            }
            used[i] = true;
            let mut cluster = vec![items[i].clone()];
            // 迭代式聚类：新框与“已融合的簇框”比较 IoU，而不是只与种子框比较。
            // 这样 A-B-C 的链式重叠（A 与 C 不相交）也能合并成一个目标。
            let mut fused = items[i].0.clone();
            for j in (i + 1)..items.len() {
                if used[j] {
                    continue;
                }
                if iou(&fused.bbox, &items[j].0.bbox) > iou_threshold {
                    cluster.push(items[j].clone());
                    used[j] = true;
                    fused = merge_cluster(&cluster);
                }
            }
            output.push(fused);
        }
    }
    output
}

fn merge_cluster(cluster: &[(Detection, f32)]) -> Detection {
    let total: f32 = cluster.iter().map(|(_, w)| *w).sum();
    if total <= 0.0 {
        return cluster[0].0.clone();
    }
    let mut x1 = 0.0;
    let mut y1 = 0.0;
    let mut x2 = 0.0;
    let mut y2 = 0.0;
    let mut weighted_confidence = 0.0;
    for (det, w) in cluster {
        x1 += det.bbox[0] as f32 * w;
        y1 += det.bbox[1] as f32 * w;
        x2 += det.bbox[2] as f32 * w;
        y2 += det.bbox[3] as f32 * w;
        weighted_confidence += det.confidence * w;
    }
    let mut merged = Detection {
        bbox: [
            (x1 / total) as i32,
            (y1 / total) as i32,
            (x2 / total) as i32,
            (y2 / total) as i32,
        ],
        confidence: (weighted_confidence / total).clamp(0.0, 1.0),
        class_name: cluster[0].0.class_name.clone(),
        sources: Vec::new(),
    };
    // 逐模型溯源随框合并：融合结果必须能列出所有贡献模型。
    for (det, _) in cluster {
        merged.merge_sources(det);
    }
    merged
}

fn iou(a: &[i32; 4], b: &[i32; 4]) -> f32 {
    let x1 = a[0].max(b[0]);
    let y1 = a[1].max(b[1]);
    let x2 = a[2].min(b[2]);
    let y2 = a[3].min(b[3]);
    let inter = (x2 - x1).max(0) as f32 * (y2 - y1).max(0) as f32;
    if inter <= 0.0 {
        return 0.0;
    }
    let area_a = (a[2] - a[0]).max(0) as f32 * (a[3] - a[1]).max(0) as f32;
    let area_b = (b[2] - b[0]).max(0) as f32 * (b[3] - b[1]).max(0) as f32;
    let union = area_a + area_b - inter;
    if union > 0.0 {
        inter / union
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn det(bbox: [i32; 4], confidence: f32, class_name: &str) -> Detection {
        Detection {
            bbox,
            confidence,
            class_name: class_name.to_string(),
            ..Default::default()
        }
    }

    fn model(detections: Vec<Detection>, weight: f32) -> ModelDetection {
        ModelDetection {
            model_weight: weight,
            detections,
            input_types: vec!["rgb".into()],
            is_rgbir: false,
            is_query_head: false,
            per_class_config: HashMap::new(),
        }
    }

    fn model_with(
        detections: Vec<Detection>,
        weight: f32,
        is_rgbir: bool,
        query: bool,
        types: &[&str],
    ) -> ModelDetection {
        ModelDetection {
            model_weight: weight,
            detections,
            input_types: types.iter().map(|s| s.to_string()).collect(),
            is_rgbir,
            is_query_head: query,
            per_class_config: HashMap::new(),
        }
    }

    fn provenance(model_id: &str) -> fg_domain::Provenance {
        fg_domain::Provenance {
            model_id: model_id.into(),
            model_version: "1".into(),
            modality: "rgb".into(),
            backend: fg_domain::BackendKind::InProcess,
            run_id: "r1".into(),
            latency_ms: 1.0,
            worker_id: None,
        }
    }

    #[test]
    fn mcdf_merges_overlapping_same_class_and_keeps_sources() {
        let mut a = det([0, 0, 100, 100], 0.8, "fire");
        a.attach_source(provenance("m-a"));
        let mut b = det([2, 2, 102, 102], 0.6, "fire");
        b.attach_source(provenance("m-b"));
        let mut engine = FusionEngine::new(0.55, 0.1);
        let fused = engine.fuse(vec![model(vec![a], 1.0), model(vec![b], 1.0)], false);
        assert_eq!(fused.len(), 1, "同类重叠框应由 MCDF 聚成一个簇");
        assert_eq!(fused[0].class_name, "fire");
        assert_eq!(fused[0].sources.len(), 2, "两个模型的溯源都应保留");
    }

    #[test]
    fn mcdf_keeps_different_classes_separate() {
        let md = model(
            vec![
                det([0, 0, 100, 100], 0.9, "fire"),
                det([0, 0, 100, 100], 0.7, "smoke"),
            ],
            1.0,
        );
        let md2 = model(vec![det([10, 10, 60, 60], 0.5, "person")], 1.0);
        // 多模型路径才能触发 MCDF：再加一个模型使 results.len() >= 2。
        let mut engine = FusionEngine::new(0.55, 0.1);
        let fused = engine.fuse(vec![md, md2], false);
        let fires = fused.iter().filter(|d| d.class_name == "fire").count();
        let smokes = fused.iter().filter(|d| d.class_name == "smoke").count();
        let persons = fused.iter().filter(|d| d.class_name == "person").count();
        assert_eq!(fires, 1);
        assert_eq!(smokes, 1);
        assert_eq!(persons, 1, "person 等非火烟类别应走 WBF 回退保留");
    }

    #[test]
    fn layer1_filters_disabled_and_low_confidence() {
        let mut engine = FusionEngine::new(0.55, 0.6);
        let mut cfg = HashMap::new();
        cfg.insert(
            "smoke".to_string(),
            ClassConfig {
                enabled: false,
                threshold: 0.1,
            },
        );
        let mut md = model(
            vec![
                det([0, 0, 10, 10], 0.9, "fire"),
                det([0, 0, 10, 10], 0.95, "smoke"),
            ],
            1.0,
        );
        md.per_class_config = cfg;
        let fused = engine.fuse(vec![md], false);
        assert_eq!(fused.len(), 1);
        assert_eq!(fused[0].class_name, "fire");
    }

    #[test]
    fn single_model_bypasses_mcdf_and_keeps_confidence() {
        let mut engine = FusionEngine::new(0.55, 0.1);
        let fused = engine.fuse(
            vec![model(vec![det([0, 0, 50, 50], 0.6, "fire")], 1.0)],
            false,
        );
        assert_eq!(fused.len(), 1);
        // 单模型不做温度校准/簇衰减，置信度原样保留。
        assert!((fused[0].confidence - 0.6).abs() < 1e-6);
    }

    #[test]
    fn mcdf_gates_rgbir_model_without_ir() {
        let rgb = model_with(
            vec![det([0, 0, 100, 100], 0.7, "fire")],
            1.0,
            false,
            false,
            &["rgb"],
        );
        let rgbir = model_with(
            vec![det([300, 300, 400, 400], 0.95, "fire")],
            1.0,
            true,
            false,
            &["rgb", "ir"],
        );
        let mut engine = FusionEngine::new(0.55, 0.1);
        let no_ir = engine.fuse(vec![rgb.clone(), rgbir.clone()], false);
        assert!(
            !no_ir.iter().any(|d| d.bbox == [300, 300, 400, 400]),
            "无真实红外时双光模型不参与融合: {no_ir:?}"
        );
        let with_ir = engine.fuse(vec![rgb, rgbir], true);
        assert!(with_ir.iter().any(|d| d.bbox == [300, 300, 400, 400]));
    }

    #[test]
    fn fusion_respects_configured_iou() {
        let make = || {
            vec![
                model(vec![det([0, 0, 100, 100], 0.9, "fire")], 1.0),
                model(vec![det([40, 0, 140, 100], 0.8, "fire")], 1.0),
            ]
        };
        // 两个框 IoU≈0.43：阈值 0.3 时合并，阈值 0.5 时保留为两个。
        let mut engine_low = FusionEngine::new(0.3, 0.1);
        assert_eq!(engine_low.fuse(make(), false).len(), 1);
        let mut engine_high = FusionEngine::new(0.5, 0.1);
        assert_eq!(engine_high.fuse(make(), false).len(), 2);
    }

    #[test]
    fn clustering_is_deterministic_and_order_independent() {
        let make = |order: bool| {
            let boxes = if order {
                vec![
                    det([0, 0, 100, 100], 0.9, "fire"),
                    det([25, 0, 125, 100], 0.8, "fire"),
                    det([50, 0, 150, 100], 0.7, "fire"),
                ]
            } else {
                vec![
                    det([50, 0, 150, 100], 0.7, "fire"),
                    det([25, 0, 125, 100], 0.8, "fire"),
                    det([0, 0, 100, 100], 0.9, "fire"),
                ]
            };
            let mut engine = FusionEngine::new(0.55, 0.1);
            let mut out: Vec<_> = engine
                .fuse(vec![model(boxes, 1.0), model(vec![], 1.0)], false)
                .into_iter()
                .map(|d| (d.bbox, d.class_name))
                .collect();
            out.sort();
            out
        };
        assert_eq!(make(true), make(false), "聚类结果不能依赖输入顺序");
    }

    #[test]
    fn wbf_confidence_is_weighted_average() {
        // 同一目标：权重 1 的 conf 0.8、权重 3 的 conf 0.6 → (0.8+1.8)/4 = 0.65。
        let items = vec![
            (det([0, 0, 100, 100], 0.8, "person"), 1.0),
            (det([2, 2, 102, 102], 0.6, "person"), 3.0),
        ];
        let fused = fuse_weighted(items, 0.55);
        assert_eq!(fused.len(), 1);
        assert!((fused[0].confidence - 0.65).abs() < 1e-6);
    }

    #[test]
    fn wbf_merges_chained_overlaps() {
        // 回退 WBF 的链式重叠：A 与 C 的 IoU≈0.47 < 0.55，但 A-B、B-C 都 >0.55。
        let items = vec![
            (det([0, 0, 100, 100], 0.9, "person"), 1.0),
            (det([18, 0, 118, 100], 0.8, "person"), 1.0),
            (det([36, 0, 136, 100], 0.7, "person"), 1.0),
        ];
        let fused = fuse_weighted(items, 0.55);
        assert_eq!(fused.len(), 1, "链式重叠必须合并为一个目标");
    }

    #[test]
    fn mcdf_kind_inference() {
        assert_eq!(
            mcdf_kind_of(&model_with(vec![], 1.0, true, false, &["rgb", "ir"])),
            McdfModelKind::Rgbt
        );
        assert_eq!(
            mcdf_kind_of(&model_with(vec![], 1.0, false, true, &["rgb"])),
            McdfModelKind::Vlfire
        );
        assert_eq!(
            mcdf_kind_of(&model_with(vec![], 1.0, false, false, &["rgb"])),
            McdfModelKind::Lhrf
        );
        assert_eq!(
            mcdf_kind_of(&model_with(vec![], 1.0, false, false, &["ir"])),
            McdfModelKind::Generic
        );
    }

    #[test]
    fn fusion_engine_can_dispatch_policy_registry() {
        let engine = FusionEngine::new(0.55, 0.1);
        let fused = engine.fuse_detections(&[
            det([0, 0, 50, 50], 0.9, "fire"),
            det([2, 2, 52, 52], 0.8, "fire"),
        ]);
        assert_eq!(fused.len(), 1);
    }
}
