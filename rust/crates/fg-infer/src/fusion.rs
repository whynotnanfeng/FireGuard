//! 三层融合：阈值过滤 → 光照感知自适应（可选） → WBF 加权框融合。
//!
//! 与 Python 版 `fusion_engine.py` 参数保持一致（亮度阈值 40、IR 增强 1.5、
//! EMA 0.3、每 20 帧计算一次亮度、WBF IoU 0.55）。
//!
//! 本模块已从 `fireguardd` 迁入 `fg-infer`：只依赖 `fg-domain` 的值对象，
//! 不接触任务、数据库或媒体生命周期。策略接口见 [`crate::fusion_policy`]，
//! 本模块的公共入口保留为薄委托，调用方无需改动。

use std::collections::BTreeMap;
use std::collections::HashMap;

use fg_domain::Detection;

use crate::fusion_policy::{FusionKind, FusionParams, FusionRegistry};

#[derive(Debug, Clone)]
pub struct ModelDetection {
    pub model_weight: f32,
    pub detections: Vec<Detection>,
    pub input_types: Vec<String>,
    pub is_rgbir: bool,
    pub per_class_config: HashMap<String, ClassConfig>,
}

/// 类别阈值配置定义在 `fg-domain`，这里保留原路径 `infer::fusion::ClassConfig`。
pub use fg_domain::ClassConfig;

pub struct LightDetector {
    smoothed_lum: Option<f32>,
    frame_count: u64,
    /// 缓存的是“光照增强系数”，不是检测结果：结果必须逐帧透传，
    /// 否则 19/20 帧会重复使用旧帧的框，画面上的检测框会冻结并让跟踪器误判。
    cached_boost: Option<f32>,
    /// 光照自适应是 RGB/IR 场景的启发式策略，默认开启以保持原行为；
    /// 纯 RGB、已配准或不需要光强调节的任务可关闭（P-B09）。
    enabled: bool,
}

const LUMINANCE_THRESHOLD: f32 = 40.0;
const IR_BOOST_FACTOR: f32 = 1.5;
const EMA_ALPHA: f32 = 0.3;
const COMPUTE_INTERVAL: u64 = 20;

impl Default for LightDetector {
    fn default() -> Self {
        Self::new()
    }
}

impl LightDetector {
    pub fn new() -> Self {
        Self::with_enabled(true)
    }

    pub fn with_enabled(enabled: bool) -> Self {
        Self {
            smoothed_lum: None,
            frame_count: 0,
            cached_boost: None,
            enabled,
        }
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn adjust(&mut self, frame: &[u8], results: Vec<ModelDetection>) -> Vec<ModelDetection> {
        if !self.enabled {
            return results;
        }
        self.frame_count += 1;
        let need_probe = self.frame_count == 1
            || self.frame_count.is_multiple_of(COMPUTE_INTERVAL)
            || self.cached_boost.is_none();

        if need_probe {
            let raw_lum = mean_luminance(frame);
            self.smoothed_lum = Some(match self.smoothed_lum {
                // 冷启动必须用首帧真实亮度，避免 EMA 从默认值爬升导致暗光图片误判。
                None => raw_lum,
                Some(prev) => EMA_ALPHA * raw_lum + (1.0 - EMA_ALPHA) * prev,
            });
            let lum = self.smoothed_lum.unwrap_or(raw_lum);
            self.cached_boost = Some(if lum >= LUMINANCE_THRESHOLD {
                1.0
            } else {
                let darkness_ratio = 1.0 - (lum / LUMINANCE_THRESHOLD);
                1.0 + darkness_ratio * (IR_BOOST_FACTOR - 1.0)
            });
        }

        let ir_boost = self.cached_boost.unwrap_or(1.0);
        if ir_boost <= 1.0 {
            return results;
        }
        let rgb_suppress = 1.0 / ir_boost;

        let has_ir_class = results
            .iter()
            .any(|r| r.is_rgbir && !r.detections.is_empty());
        if !has_ir_class {
            return results;
        }

        // 只有 IR 模型识别出的类别才参与增强/抑制，未出现的类别不做任何缩放。
        let mut ir_classes: Vec<String> = Vec::new();
        for r in &results {
            if r.is_rgbir {
                for d in &r.detections {
                    if !ir_classes.iter().any(|c| c == &d.class_name) {
                        ir_classes.push(d.class_name.clone());
                    }
                }
            }
        }

        results
            .into_iter()
            .map(|mut r| {
                for det in r.detections.iter_mut() {
                    if ir_classes.iter().any(|c| c == &det.class_name) {
                        det.confidence = if r.is_rgbir {
                            (det.confidence * ir_boost).min(1.0)
                        } else {
                            det.confidence * rgb_suppress
                        };
                    }
                }
                r
            })
            .collect()
    }
}

fn mean_luminance(frame: &[u8]) -> f32 {
    if frame.is_empty() {
        return 255.0;
    }
    // BGR → 灰度（BT.601），避免整帧分配
    let mut sum = 0u64;
    let pixels = frame.len() / 3;
    for chunk in frame.as_chunks::<3>().0 {
        sum +=
            ((chunk[2] as u32 * 299 + chunk[1] as u32 * 587 + chunk[0] as u32 * 114) / 1000) as u64;
    }
    sum as f32 / pixels.max(1) as f32
}

pub struct FusionEngine {
    light: LightDetector,
    registry: FusionRegistry,
    pub wbf_iou: f32,
    pub default_threshold: f32,
}

impl FusionEngine {
    pub fn new(wbf_iou: f32, default_threshold: f32) -> Self {
        Self {
            light: LightDetector::new(),
            registry: FusionRegistry::with_defaults(),
            wbf_iou,
            default_threshold,
        }
    }

    /// 光照自适应默认开启以保持 RGBIR 原行为；纯 RGB 或不需要光强调节时可关闭。
    pub fn set_light_adaptation(&mut self, enabled: bool) {
        self.light.set_enabled(enabled);
    }

    pub fn fuse(
        &mut self,
        results: Vec<ModelDetection>,
        rgb_frame: Option<&[u8]>,
    ) -> Vec<Detection> {
        if results.is_empty() {
            return Vec::new();
        }
        if results.len() == 1 {
            return self.layer1_filter(results).remove(0).detections;
        }

        let layer1 = self.layer1_filter(results);
        let has_rgbir = layer1.iter().any(|r| r.is_rgbir);
        let has_rgb_only = layer1
            .iter()
            .any(|r| !r.is_rgbir && r.input_types.iter().any(|t| t == "rgb"));

        let layer2 = if let (Some(frame), true) = (rgb_frame, has_rgbir && has_rgb_only) {
            self.light.adjust(frame, layer1)
        } else {
            layer1
        };

        weighted_box_fusion(layer2, self.wbf_iou)
    }

    /// 通过策略注册表融合一组已归一化的检测框（P-C03）。
    ///
    /// 与 [`FusionEngine::fuse`] 的区别：这里没有模型权重信息，按等权重融合，
    /// 供后续"按 output_kind 分派策略"的调用方使用；现有 `fuse` 行为保持不变。
    pub fn fuse_detections(&self, detections: &[Detection]) -> Vec<Detection> {
        let params = FusionParams {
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

fn weighted_box_fusion(results: Vec<ModelDetection>, iou_threshold: f32) -> Vec<Detection> {
    let mut items = Vec::new();
    for md in results {
        for det in md.detections {
            items.push((det, md.model_weight));
        }
    }
    fuse_weighted(items, iou_threshold)
}

/// 融合带权重的检测框；`fusion_policy` 的等权重路径也复用它。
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
    // 置信度取加权平均而不是 max(conf×w)：max 会让单个高权重模型的框虚高，
    // 多个模型一致给出的中等置信度反而被低估；加权平均反映证据共识。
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

    #[test]
    fn wbf_merges_overlapping_same_class() {
        let md = ModelDetection {
            model_weight: 1.0,
            detections: vec![det([0, 0, 100, 100], 0.8, "fire")],
            input_types: vec!["rgb".into()],
            is_rgbir: false,
            per_class_config: HashMap::new(),
        };
        let md2 = ModelDetection {
            model_weight: 1.0,
            detections: vec![det([2, 2, 102, 102], 0.6, "fire")],
            input_types: vec!["rgb".into()],
            is_rgbir: false,
            per_class_config: HashMap::new(),
        };
        let fused = weighted_box_fusion(vec![md, md2], 0.55);
        assert_eq!(fused.len(), 1);
        assert_eq!(fused[0].class_name, "fire");
    }

    #[test]
    fn wbf_keeps_different_classes_separate() {
        let md = ModelDetection {
            model_weight: 1.0,
            detections: vec![
                det([0, 0, 100, 100], 0.9, "fire"),
                det([0, 0, 100, 100], 0.7, "smoke"),
            ],
            input_types: vec!["rgb".into()],
            is_rgbir: false,
            per_class_config: HashMap::new(),
        };
        let fused = weighted_box_fusion(vec![md], 0.55);
        assert_eq!(fused.len(), 2);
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
        let md = ModelDetection {
            model_weight: 1.0,
            detections: vec![
                det([0, 0, 10, 10], 0.9, "fire"),
                det([0, 0, 10, 10], 0.95, "smoke"),
            ],
            input_types: vec!["rgb".into()],
            is_rgbir: false,
            per_class_config: cfg,
        };
        let fused = engine.fuse(vec![md], None);
        assert_eq!(fused.len(), 1);
        assert_eq!(fused[0].class_name, "fire");
    }

    fn rgbir_dets(bbox: [i32; 4], confidence: f32) -> Vec<ModelDetection> {
        vec![ModelDetection {
            model_weight: 1.0,
            detections: vec![det(bbox, confidence, "fire")],
            input_types: vec!["rgb".into(), "ir".into()],
            is_rgbir: true,
            per_class_config: HashMap::new(),
        }]
    }

    #[test]
    fn light_adjust_passes_through_current_frame() {
        let mut light = LightDetector::new();
        let dark = vec![0u8; 64 * 64 * 3];
        let first = light.adjust(&dark, rgbir_dets([0, 0, 10, 10], 0.6));
        assert_eq!(first[0].detections[0].bbox, [0, 0, 10, 10]);
        // 第二帧尚未到 20 帧重算点，但必须返回本帧的框而不是缓存的旧框
        let second = light.adjust(&dark, rgbir_dets([100, 100, 200, 200], 0.4));
        assert_eq!(second[0].detections[0].bbox, [100, 100, 200, 200]);
        // 暗光（亮度 0）下 IR 置信度按 1.5 倍增强
        assert!((second[0].detections[0].confidence - 0.6).abs() < 1e-6);
    }

    #[test]
    fn light_adjust_leaves_bright_frame_untouched() {
        let mut light = LightDetector::new();
        let bright = vec![200u8; 64 * 64 * 3];
        let out = light.adjust(&bright, rgbir_dets([0, 0, 10, 10], 0.5));
        assert!((out[0].detections[0].confidence - 0.5).abs() < 1e-6);
    }

    #[test]
    fn fusion_respects_configured_iou() {
        let make = || {
            vec![
                ModelDetection {
                    model_weight: 1.0,
                    detections: vec![det([0, 0, 100, 100], 0.9, "fire")],
                    input_types: vec!["rgb".into()],
                    is_rgbir: false,
                    per_class_config: HashMap::new(),
                },
                ModelDetection {
                    model_weight: 1.0,
                    detections: vec![det([40, 0, 140, 100], 0.8, "fire")],
                    input_types: vec!["rgb".into()],
                    is_rgbir: false,
                    per_class_config: HashMap::new(),
                },
            ]
        };
        // 两个框 IoU≈0.43：阈值 0.3 时合并，阈值 0.5 时保留为两个。
        assert_eq!(weighted_box_fusion(make(), 0.3).len(), 1);
        assert_eq!(weighted_box_fusion(make(), 0.5).len(), 2);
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
            let md = ModelDetection {
                model_weight: 1.0,
                detections: boxes,
                input_types: vec!["rgb".into()],
                is_rgbir: false,
                per_class_config: HashMap::new(),
            };
            weighted_box_fusion(vec![md], 0.55)
                .into_iter()
                .map(|d| (d.bbox, d.class_name))
                .collect::<Vec<_>>()
        };
        assert_eq!(make(true), make(false), "聚类结果不能依赖输入顺序");
    }

    #[test]
    fn wbf_confidence_is_weighted_average() {
        // 同一目标：权重 1 的 conf 0.8、权重 3 的 conf 0.6 → (0.8+1.8)/4 = 0.65。
        let make = || {
            vec![
                ModelDetection {
                    model_weight: 1.0,
                    detections: vec![det([0, 0, 100, 100], 0.8, "fire")],
                    input_types: vec!["rgb".into()],
                    is_rgbir: false,
                    per_class_config: HashMap::new(),
                },
                ModelDetection {
                    model_weight: 3.0,
                    detections: vec![det([2, 2, 102, 102], 0.6, "fire")],
                    input_types: vec!["rgb".into()],
                    is_rgbir: false,
                    per_class_config: HashMap::new(),
                },
            ]
        };
        let fused = weighted_box_fusion(make(), 0.55);
        assert_eq!(fused.len(), 1);
        assert!((fused[0].confidence - 0.65).abs() < 1e-6);
    }

    #[test]
    fn wbf_merges_chained_overlaps() {
        // A 与 C 的 IoU≈0.47 < 0.55，但 A-B、B-C 都 >0.55；
        // 迭代式聚类必须把三个框链式合并成一个（只与种子框比较会留下 2 个）。
        let boxes = vec![
            det([0, 0, 100, 100], 0.9, "fire"),
            det([18, 0, 118, 100], 0.8, "fire"),
            det([36, 0, 136, 100], 0.7, "fire"),
        ];
        let md = ModelDetection {
            model_weight: 1.0,
            detections: boxes,
            input_types: vec!["rgb".into()],
            is_rgbir: false,
            per_class_config: HashMap::new(),
        };
        let fused = weighted_box_fusion(vec![md], 0.55);
        assert_eq!(fused.len(), 1, "链式重叠必须合并为一个目标");
    }

    #[test]
    fn light_adjust_disabled_keeps_confidence() {
        let mut light = LightDetector::with_enabled(false);
        let dark = vec![0u8; 64 * 64 * 3];
        let out = light.adjust(&dark, rgbir_dets([0, 0, 10, 10], 0.4));
        assert!((out[0].detections[0].confidence - 0.4).abs() < 1e-6);
        assert_eq!(out[0].detections[0].bbox, [0, 0, 10, 10]);
    }

    #[test]
    fn fusion_engine_can_disable_light_adaptation() {
        let mut engine = FusionEngine::new(0.55, 0.1);
        engine.set_light_adaptation(false);
        assert!(!engine.light.is_enabled());
        // 暗光 + RGBIR/RGB 混合：关闭后两路置信度都保持原值。
        let rgbir = ModelDetection {
            model_weight: 1.0,
            detections: vec![det([0, 0, 50, 50], 0.4, "fire")],
            input_types: vec!["rgb".into(), "ir".into()],
            is_rgbir: true,
            per_class_config: HashMap::new(),
        };
        let rgb = ModelDetection {
            model_weight: 1.0,
            detections: vec![det([0, 0, 50, 50], 0.6, "smoke")],
            input_types: vec!["rgb".into()],
            is_rgbir: false,
            per_class_config: HashMap::new(),
        };
        let dark = vec![0u8; 64 * 64 * 3];
        let fused = engine.fuse(vec![rgbir, rgb], Some(&dark));
        let fire = fused.iter().find(|d| d.class_name == "fire").unwrap();
        assert!((fire.confidence - 0.4).abs() < 1e-6);
    }
}
