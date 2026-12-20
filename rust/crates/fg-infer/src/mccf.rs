//! MCCF（Multi-model Collaborative Detection Fusion）多模型协同火灾检测融合。
//!
//! 与独立算法包 `fusion_algorithm/mccf/fuse.py` 保持一致（参数来自
//! `configs/mccf_final.json`）：
//! 1. 模态可用性门控：没有真实红外输入时双光模型（`rgbt`）不参与；
//! 2. 置信度温度校准：`c̃ = σ(logit(c) / T_m)`，三个模型的 T 由独立校准集拟合；
//! 3. 逐帧证据权重：`e_m = max c̃`，`w_m = prior_m · (e_m / max e)^β`；
//! 4. 按类分组的链式加权框聚类（WBF）：簇中心按 `w·c̃` 加权平均，每模型每簇至多
//!    一个框；同模型同类的多个框参与不同簇；
//! 5. 簇置信度 `(Σw·c̃ / Σw) × w_max` 衰减 + 多模型共识增益 `1 + γ(k-1)/(K-1)`；
//! 6. 输出保留贡献模型集合，便于溯源与审计。
//!
//! 本模块只处理 Fire / Smoke 两个类别；其他类别（如 person、others）由调用方沿
//! 用通用 WBF 逻辑，避免通用检测平台丢失非火情类别。

use std::cmp::Ordering;

/// 最终参数（`configs/mccf_final.json`）。
pub const MCCF_DEFAULT_WBF_IOU: f32 = 0.55;
pub const MCCF_TEMPERATURE_LHRF: f32 = 0.934_513_6;
pub const MCCF_TEMPERATURE_VLFIRE: f32 = 0.842_780_8;
pub const MCCF_TEMPERATURE_RGBT: f32 = 0.585_507_6;
/// 逐帧证据权重幂次 β。
pub const MCCF_EVIDENCE_BETA: f32 = 2.0;
/// 多模型共识增益 γ。
pub const MCCF_CONSENSUS_GAIN: f32 = 0.2;
const EPS_CONF: f64 = 1e-6;
const EPS_WEIGHT: f64 = 1e-9;

/// MCCF 模型角色：温度与模态门控按角色选择。
///
/// 角色由模型结构自动识别（系统不需要用户手动指定）：
/// - `Rgbt`：双输入 rgb+ir 模型（对应 FireRGBTNet）；
/// - `Vlfire`：单输入 query 头模型（输出 pred_boxes + pred_scores，对应 MVLFireNet）；
/// - `Lhrf`：单输入 YOLO 密集头模型（对应 LHRF-YOLO 及同结构可见光模型）；
/// - `Generic`：其它模型（如纯 IR 单输入模型、结构未知模型），不做温度校准（T=1）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MccfModelKind {
    Lhrf = 0,
    Vlfire = 1,
    Rgbt = 2,
    Generic = 3,
}

impl MccfModelKind {
    /// 该角色是否必须有真实红外输入才参与融合。
    pub fn needs_ir(self) -> bool {
        matches!(self, Self::Rgbt)
    }

    /// 置信度温度校准系数；`Generic` 未校准（T=1）。
    pub fn temperature(self) -> f32 {
        match self {
            Self::Lhrf => MCCF_TEMPERATURE_LHRF,
            Self::Vlfire => MCCF_TEMPERATURE_VLFIRE,
            Self::Rgbt => MCCF_TEMPERATURE_RGBT,
            Self::Generic => 1.0,
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::Lhrf => "lhrf",
            Self::Vlfire => "vlfire",
            Self::Rgbt => "rgbt",
            Self::Generic => "generic",
        }
    }
}

/// MCCF 只融合火 / 烟两类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MccfClass {
    Fire,
    Smoke,
}

impl MccfClass {
    pub fn canonical(self) -> &'static str {
        match self {
            Self::Fire => "Fire",
            Self::Smoke => "Smoke",
        }
    }

    /// 把系统里的类别名归一化到 MCCF 类别（大小写不敏感，兼容中文标签）。
    pub fn from_label(name: &str) -> Option<Self> {
        let lower = name.trim().to_ascii_lowercase();
        if lower == "fire" || lower == "flame" || lower.contains("火焰") || lower == "火" {
            Some(Self::Fire)
        } else if lower == "smoke" || lower.contains("烟雾") || lower == "烟" {
            Some(Self::Smoke)
        } else {
            None
        }
    }
}

/// 融合参数；与独立包 `FusionParams` 对应。最终配置固定为默认值，仅 IoU 可由任务
/// 融合配置覆盖（对应系统原有 `fusion_config.wbf_iou_threshold`）。
#[derive(Debug, Clone, Copy)]
pub struct MccfParams {
    pub wbf_iou: f32,
    pub max_per_model_per_cluster: usize,
    pub evidence_beta: f32,
    pub consensus_gain: f32,
}

impl Default for MccfParams {
    fn default() -> Self {
        Self {
            wbf_iou: MCCF_DEFAULT_WBF_IOU,
            max_per_model_per_cluster: 1,
            evidence_beta: MCCF_EVIDENCE_BETA,
            consensus_gain: MCCF_CONSENSUS_GAIN,
        }
    }
}

/// 单个输入检测。`tag` 由调用方分配，输出用它在 `members` 中回指贡献框。
#[derive(Debug, Clone)]
pub struct MccfInputDetection {
    pub class: MccfClass,
    pub confidence: f32,
    pub bbox: [f32; 4],
    pub class_name: String,
    pub tag: usize,
}

/// 单个模型在一帧内的输入。
#[derive(Debug, Clone)]
pub struct MccfModelInput {
    pub kind: MccfModelKind,
    /// 先验权重（系统里任务级模型权重，默认 1.0；MCCF 没有条件化先验时恒为 1）。
    pub prior_weight: f32,
    pub detections: Vec<MccfInputDetection>,
}

/// 融合输出框（浮点坐标，由调用方转成整型像素框）。
#[derive(Debug, Clone)]
pub struct MccfOutputDetection {
    pub class: MccfClass,
    pub class_name: String,
    pub confidence: f32,
    pub bbox: [f32; 4],
    /// 贡献输入的 `tag` 列表（按簇内加入顺序）。
    pub members: Vec<usize>,
    /// 贡献模型角色集合（按可用模型标准顺序）。
    pub sources: Vec<MccfModelKind>,
}

/// `c̃ = σ(logit(c) / T)`；对 0/1 做 1e-6 截断，与 Python 独立包一致。
pub fn apply_temperature(conf: f32, temperature: f32) -> f64 {
    let p = (conf as f64).clamp(EPS_CONF, 1.0 - EPS_CONF);
    let z = (p / (1.0 - p)).ln() / temperature.max(1e-6) as f64;
    1.0 / (1.0 + (-z).exp())
}

#[derive(Debug, Clone)]
struct CalItem {
    class: MccfClass,
    ct: f64,
    bbox: [f32; 4],
    class_name: String,
    tag: usize,
}

#[derive(Debug, Clone)]
struct Cluster {
    center: [f32; 4],
    sw: f32,
    swc: f32,
    sb: [f32; 4],
    cnt: Vec<i16>,
    srcmask: u32,
    wmax: f32,
    class_name: String,
    members: Vec<usize>,
}

/// MCCF 融合器（无状态，仅持有参数）。
#[derive(Debug, Clone, Default)]
pub struct MccfEngine {
    params: MccfParams,
}

impl MccfEngine {
    pub fn new(params: MccfParams) -> Self {
        Self { params }
    }

    pub fn params(&self) -> &MccfParams {
        &self.params
    }

    pub fn fuse_frame(&self, models: &[MccfModelInput], has_ir: bool) -> Vec<MccfOutputDetection> {
        // 1. 模态可用性门控 + 标准模型顺序（lhrf → vlfire → rgbt → generic），
        //    与独立包的模型字典顺序一致，也保证输出与调用方模型顺序无关。
        let mut available: Vec<&MccfModelInput> = models
            .iter()
            .filter(|model| has_ir || !model.kind.needs_ir())
            .collect();
        available.sort_by_key(|model| model.kind as u8);
        if available.is_empty() {
            return Vec::new();
        }
        let n_av = available.len();

        // 2. 温度校准（只保留 Fire/Smoke）。
        let mut per_model: Vec<Vec<CalItem>> = Vec::with_capacity(n_av);
        for model in &available {
            let temp = model.kind.temperature();
            let mut items = Vec::new();
            for det in &model.detections {
                let ct = apply_temperature(det.confidence, temp);
                items.push(CalItem {
                    class: det.class,
                    ct,
                    bbox: det.bbox,
                    class_name: det.class_name.clone(),
                    tag: det.tag,
                });
            }
            per_model.push(items);
        }

        // 3. 逐帧证据与协同权重：e_m = max c̃；w_m = prior_m * (e_m / max e)^β。
        let evidence: Vec<f64> = per_model
            .iter()
            .map(|items| items.iter().map(|item| item.ct).fold(0.0f64, f64::max))
            .collect();
        let top = evidence.iter().copied().fold(0.0f64, f64::max);
        // 先验权重按可用模型最大值归一（对应独立包 `prior_weights` 的 v / top）：
        // 任务里的模型权重只表达相对重要性，缩放不影响簇置信度量纲。
        let raw_prior: Vec<f64> = available
            .iter()
            .map(|model| model.prior_weight.max(0.0) as f64)
            .collect();
        let prior_top = raw_prior.iter().copied().fold(0.0f64, f64::max);
        let prior: Vec<f64> = if prior_top <= 0.0 {
            vec![1.0; raw_prior.len()]
        } else {
            raw_prior.iter().map(|value| value / prior_top).collect()
        };
        let weights: Vec<f64> = (0..available.len())
            .map(|index| {
                let normalized = if top > 0.0 {
                    evidence[index] / top
                } else {
                    0.0
                };
                prior[index]
                    * normalized
                        .max(EPS_WEIGHT)
                        .powf(self.params.evidence_beta as f64)
            })
            .collect();

        let cap = self.params.max_per_model_per_cluster.max(1) as i16;
        let mut out = Vec::new();

        // 4-5. 逐类聚类（Fire → Smoke），与独立包 classes 顺序一致。
        for class in [MccfClass::Fire, MccfClass::Smoke] {
            // (ct, w, model_idx, bbox, class_name, tag)
            let mut items: Vec<(f64, f64, usize, [f32; 4], String, usize)> = Vec::new();
            for (mi, _) in available.iter().enumerate() {
                let wm = weights[mi];
                for item in &per_model[mi] {
                    if item.class != class {
                        continue;
                    }
                    items.push((
                        item.ct,
                        wm,
                        mi,
                        item.bbox,
                        item.class_name.clone(),
                        item.tag,
                    ));
                }
            }
            if items.is_empty() {
                continue;
            }
            // 确定性顺序：校准置信度降序 → 模型索引 → 框坐标（与 Python 一致）。
            items.sort_by(|a, b| {
                b.0.partial_cmp(&a.0)
                    .unwrap_or(Ordering::Equal)
                    .then_with(|| a.2.cmp(&b.2))
                    .then_with(|| cmp_bbox(&a.3, &b.3))
            });

            let mut clusters: Vec<Cluster> = Vec::with_capacity(items.len());
            for (ct, wm, mi, box_f32, class_name, tag) in items {
                let mut target: Option<(usize, f32)> = None;
                for (j, cluster) in clusters.iter().enumerate() {
                    if cluster.cnt[mi] >= cap {
                        continue;
                    }
                    let iou = iou_f32(&box_f32, &cluster.center);
                    if iou >= self.params.wbf_iou && target.is_none_or(|(_, best)| iou > best) {
                        target = Some((j, iou));
                    }
                }
                // 与 numpy float32 数组的累加语义一致：先在 f64 中求和再舍入到 f32。
                let wf32 = wm as f32;
                if let Some((j, _)) = target {
                    let cluster = &mut clusters[j];
                    cluster.sw = (cluster.sw as f64 + wm) as f32;
                    cluster.swc = (cluster.swc as f64 + wm * ct) as f32;
                    for (k, value) in box_f32.iter().enumerate() {
                        cluster.sb[k] = (cluster.sb[k] as f64 + wm * ct * *value as f64) as f32;
                    }
                    cluster.cnt[mi] += 1;
                    cluster.srcmask |= 1 << mi;
                    if wf32 > cluster.wmax {
                        cluster.wmax = wf32;
                    }
                    let swc = cluster.swc.max(1e-9);
                    cluster.center = [
                        cluster.sb[0] / swc,
                        cluster.sb[1] / swc,
                        cluster.sb[2] / swc,
                        cluster.sb[3] / swc,
                    ];
                    cluster.members.push(tag);
                } else {
                    let mut cnt = vec![0i16; n_av];
                    cnt[mi] = 1;
                    clusters.push(Cluster {
                        center: box_f32,
                        sw: wf32,
                        swc: (wm * ct) as f32,
                        sb: [
                            (wm * ct * box_f32[0] as f64) as f32,
                            (wm * ct * box_f32[1] as f64) as f32,
                            (wm * ct * box_f32[2] as f64) as f32,
                            (wm * ct * box_f32[3] as f64) as f32,
                        ],
                        cnt,
                        srcmask: 1 << mi,
                        wmax: wf32,
                        class_name,
                        members: vec![tag],
                    });
                }
            }

            for cluster in &clusters {
                let mean = cluster.swc / cluster.sw.max(1e-9);
                // 簇置信度 × 簇内最大权重：防止两个弱模型互相“共识”抬高误报。
                let mut conf = mean * cluster.wmax;
                let nsrc = cluster.srcmask.count_ones() as f32;
                if self.params.consensus_gain > 0.0 && n_av > 1 {
                    conf *= 1.0 + self.params.consensus_gain * (nsrc - 1.0) / (n_av as f32 - 1.0);
                }
                let conf = conf.clamp(0.0, 1.0);
                let sources: Vec<MccfModelKind> = available
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| (cluster.srcmask >> i) & 1 == 1)
                    .map(|(_, model)| model.kind)
                    .collect();
                out.push(MccfOutputDetection {
                    class,
                    class_name: cluster.class_name.clone(),
                    confidence: conf,
                    bbox: cluster.center,
                    members: cluster.members.clone(),
                    sources,
                });
            }
        }
        out
    }
}

fn cmp_bbox(a: &[f32; 4], b: &[f32; 4]) -> Ordering {
    for i in 0..4 {
        let ord = a[i].partial_cmp(&b[i]).unwrap_or(Ordering::Equal);
        if ord != Ordering::Equal {
            return ord;
        }
    }
    Ordering::Equal
}

/// 浮点 IoU（与原 `iou_matrix` 同一算法：并集下限 1e-9）。
pub fn iou_f32(a: &[f32; 4], b: &[f32; 4]) -> f32 {
    let ix1 = a[0].max(b[0]);
    let iy1 = a[1].max(b[1]);
    let ix2 = a[2].min(b[2]);
    let iy2 = a[3].min(b[3]);
    let iw = (ix2 - ix1).max(0.0);
    let ih = (iy2 - iy1).max(0.0);
    let inter = iw * ih;
    let area_a = (a[2] - a[0]).max(0.0) * (a[3] - a[1]).max(0.0);
    let area_b = (b[2] - b[0]).max(0.0) * (b[3] - b[1]).max(0.0);
    let union = area_a + area_b - inter;
    inter / union.max(1e-9)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(kind: MccfModelKind, weight: f32, dets: &[(&str, f32, [f32; 4])]) -> MccfModelInput {
        MccfModelInput {
            kind,
            prior_weight: weight,
            detections: dets
                .iter()
                .enumerate()
                .map(|(i, (cls, conf, bbox))| MccfInputDetection {
                    class: MccfClass::from_label(cls).unwrap(),
                    confidence: *conf,
                    bbox: *bbox,
                    class_name: (*cls).to_string(),
                    tag: i,
                })
                .collect(),
        }
    }

    fn engine() -> MccfEngine {
        MccfEngine::new(MccfParams::default())
    }

    /// 与独立 Python 包 `examples/sample_fused.json` 逐值对照。
    #[test]
    fn matches_python_reference_samples() {
        // demo_without_ir: has_ir=false → rgbt 被门控排除。
        let no_ir = vec![
            input(
                MccfModelKind::Rgbt,
                1.0,
                &[("Fire", 0.95, [500.0, 100.0, 560.0, 160.0])],
            ),
            input(
                MccfModelKind::Vlfire,
                1.0,
                &[
                    ("Fire", 0.82, [102.0, 102.0, 202.0, 202.0]),
                    ("Smoke", 0.78, [300.0, 300.0, 400.0, 400.0]),
                ],
            ),
            input(
                MccfModelKind::Lhrf,
                1.0,
                &[("Fire", 0.9, [100.0, 100.0, 200.0, 200.0])],
            ),
        ];
        let out = engine().fuse_frame(&no_ir, false);
        assert_eq!(out.len(), 2, "无红外时只应融合 lhrf+vlfire");
        let fire = out.iter().find(|d| d.class == MccfClass::Fire).unwrap();
        assert!(
            (fire.confidence - 1.0).abs() < 1e-5,
            "conf={}",
            fire.confidence
        );
        assert!(
            fire.bbox
                .iter()
                .zip([100.91, 100.91, 200.91, 200.91])
                .all(|(a, b)| (a - b).abs() < 5e-3),
            "bbox={:?}",
            fire.bbox
        );
        assert_eq!(
            fire.sources,
            vec![MccfModelKind::Lhrf, MccfModelKind::Vlfire]
        );
        let smoke = out.iter().find(|d| d.class == MccfClass::Smoke).unwrap();
        assert!(
            (smoke.confidence - 0.722316).abs() < 1e-4,
            "conf={}",
            smoke.confidence
        );
        assert_eq!(smoke.sources, vec![MccfModelKind::Vlfire]);

        // demo_with_ir: has_ir=true → 三模型可用。
        let with_ir = vec![
            input(
                MccfModelKind::Lhrf,
                1.0,
                &[("Fire", 0.45, [100.0, 100.0, 200.0, 200.0])],
            ),
            input(
                MccfModelKind::Vlfire,
                1.0,
                &[("Fire", 0.42, [102.0, 102.0, 202.0, 202.0])],
            ),
            input(
                MccfModelKind::Rgbt,
                1.0,
                &[("Fire", 0.93, [101.0, 101.0, 201.0, 201.0])],
            ),
        ];
        let out = engine().fuse_frame(&with_ir, true);
        assert_eq!(out.len(), 1);
        assert!((out[0].confidence - 1.0).abs() < 1e-5);
        assert!(
            out[0]
                .bbox
                .iter()
                .zip([100.98, 100.98, 200.98, 200.98])
                .all(|(a, b)| (a - b).abs() < 5e-3),
            "bbox={:?}",
            out[0].bbox
        );
        assert_eq!(
            out[0].sources,
            vec![
                MccfModelKind::Lhrf,
                MccfModelKind::Vlfire,
                MccfModelKind::Rgbt
            ]
        );
    }

    #[test]
    fn gates_rgbt_without_real_ir() {
        let models = vec![
            input(
                MccfModelKind::Lhrf,
                1.0,
                &[("Fire", 0.5, [0.0, 0.0, 50.0, 50.0])],
            ),
            input(
                MccfModelKind::Rgbt,
                1.0,
                &[("Fire", 0.99, [0.0, 0.0, 50.0, 50.0])],
            ),
        ];
        let out = engine().fuse_frame(&models, false);
        assert!(!out.is_empty());
        assert!(out
            .iter()
            .all(|d| !d.sources.contains(&MccfModelKind::Rgbt)));
        let out_ir = engine().fuse_frame(&models, true);
        assert!(out_ir
            .iter()
            .any(|d| d.sources.contains(&MccfModelKind::Rgbt)));
    }

    #[test]
    fn deterministic_and_order_independent() {
        let build = |reverse_models: bool, reverse_dets: bool| {
            let mut m1 = input(
                MccfModelKind::Lhrf,
                1.0,
                &[
                    ("fire", 0.9, [0.0, 0.0, 100.0, 100.0]),
                    ("smoke", 0.7, [200.0, 200.0, 300.0, 300.0]),
                ],
            );
            let m2 = input(
                MccfModelKind::Vlfire,
                1.0,
                &[("fire", 0.8, [2.0, 2.0, 102.0, 102.0])],
            );
            if reverse_dets {
                m1.detections.reverse();
                for (i, d) in m1.detections.iter_mut().enumerate() {
                    d.tag = i;
                }
            }
            let mut models = vec![m1, m2];
            if reverse_models {
                models.reverse();
            }
            let out = engine().fuse_frame(&models, false);
            let mut summary: Vec<(String, f32, [i32; 4], usize)> = out
                .iter()
                .map(|d| {
                    (
                        d.class.canonical().to_string(),
                        (d.confidence * 1000.0).round() / 1000.0,
                        d.bbox.map(|v| v.round() as i32),
                        d.sources.len(),
                    )
                })
                .collect();
            summary.sort_by(|a, b| a.0.cmp(&b.0).then(a.2.cmp(&b.2)));
            summary
        };
        assert_eq!(build(false, false), build(true, true));
    }

    #[test]
    fn temperature_direction_and_generic_uncalibrated() {
        // T>1 压低过度自信；T<1 抬高保守置信度。
        assert!(apply_temperature(0.8, 2.0) < 0.8);
        assert!(apply_temperature(0.8, 0.5) > 0.8);
        assert!((apply_temperature(0.8, 1.0) - 0.8).abs() < 1e-6);
        assert_eq!(MccfModelKind::Generic.temperature(), 1.0);
        assert!(MccfModelKind::Rgbt.needs_ir());
        assert!(!MccfModelKind::Lhrf.needs_ir());
    }

    #[test]
    fn maps_chinese_and_english_labels() {
        assert_eq!(MccfClass::from_label("Fire"), Some(MccfClass::Fire));
        assert_eq!(MccfClass::from_label("fire"), Some(MccfClass::Fire));
        assert_eq!(MccfClass::from_label("火焰"), Some(MccfClass::Fire));
        assert_eq!(MccfClass::from_label("Smoke"), Some(MccfClass::Smoke));
        assert_eq!(MccfClass::from_label("烟雾"), Some(MccfClass::Smoke));
        assert_eq!(MccfClass::from_label("person"), None);
        assert_eq!(MccfClass::from_label("others"), None);
    }
}
