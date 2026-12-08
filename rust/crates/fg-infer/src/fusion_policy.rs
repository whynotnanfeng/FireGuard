//! 融合策略接口化（P-C03）。
//!
//! 同构融合按输出类型分派策略：本模块定义 [`FusionPolicy`] 与可注册的
//! [`FusionRegistry`]，`BBoxFusionPolicy` 包装修正后的 WBF。
//!
//! [`FusionKind`] 与 `fg_contracts` 的 `OutputKind` 通过 `From` / `TryFrom`
//! 双向对齐：本地枚举保留给既有调用点，跨端口的一律使用 `OutputKind`。
//!
//! [`FusionEngine::fuse`](crate::fusion::FusionEngine::fuse) 保留原有签名与语义，
//! 仅把内部 WBF 复用为 `BBoxFusionPolicy` 的同一实现；新增的
//! [`FusionEngine::fuse_detections`](crate::fusion::FusionEngine::fuse_detections)
//! 通过注册表分派，供后续按 `output_kind` 扩展。

use std::collections::HashMap;

use fg_contracts::ports::fusion_policy::{
    FusionError as ContractFusionError, FusionParams as ContractFusionParams,
};
use fg_domain::result::{
    BboxItem, ConfidenceSemantics, InferenceOutput, InferencePayload, OutputKind,
};
use fg_domain::Detection;

use crate::fusion::fuse_weighted;

/// 融合策略类型；与 `OutputKind` 一一对齐（`Bbox` ↔ `OutputKind::Bbox`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FusionKind {
    /// 目标检测框（WBF / NMS / 加权合并）。
    Bbox,
}

/// 融合参数；与具体策略解耦，避免策略结构体持有引擎状态。
#[derive(Debug, Clone, Copy)]
pub struct FusionParams {
    pub iou_threshold: f32,
    pub default_threshold: f32,
}

/// 同构融合策略：输入同 `kind` 的检测结果，输出融合后的检测结果。
pub trait FusionPolicy: Send + Sync {
    fn kind(&self) -> FusionKind;
    fn fuse(&self, detections: &[Detection], params: &FusionParams) -> Vec<Detection>;
}

/// 包装修正后 WBF 的 bbox 策略。
///
/// 与 [`crate::fusion`] 内部路径的区别：这里没有模型权重信息，按等权重融合。
pub struct BBoxFusionPolicy;

impl BBoxFusionPolicy {
    pub fn new() -> Self {
        Self
    }
}

impl Default for BBoxFusionPolicy {
    fn default() -> Self {
        Self::new()
    }
}

impl FusionPolicy for BBoxFusionPolicy {
    fn kind(&self) -> FusionKind {
        FusionKind::Bbox
    }

    fn fuse(&self, detections: &[Detection], params: &FusionParams) -> Vec<Detection> {
        let items = detections.iter().cloned().map(|d| (d, 1.0)).collect();
        fuse_weighted(items, params.iou_threshold)
    }
}

/// 端口版 bbox 策略：直接消费统一的 `InferenceOutput` 信封。
///
/// 映射规则：
/// - 只接受 `output_kind == Bbox` 且载荷为 `InferencePayload::Bbox` 的输入，
///   混入其他类型返回 `InvalidInput`（与端口注册表的校验语义一致）；
/// - `FusionParams.weights` 按 `provenance.model_id` 取权重，缺省 1.0；
/// - 融合结果合并成一个 bbox 信封，时间与溯源沿用第一个输入的（同一帧/同一批）；
/// - 模型输出不含 `track_id`，转换时保持 `None`，由跟踪层在融合之后赋值。
impl fg_contracts::ports::fusion_policy::FusionPolicy for BBoxFusionPolicy {
    fn kind(&self) -> OutputKind {
        OutputKind::Bbox
    }

    fn fuse(
        &self,
        inputs: &[InferenceOutput],
        params: &ContractFusionParams,
    ) -> Result<Vec<InferenceOutput>, ContractFusionError> {
        if inputs.is_empty() {
            return Ok(Vec::new());
        }

        let mut items: Vec<(Detection, f32)> = Vec::new();
        for input in inputs {
            if input.output_kind != OutputKind::Bbox {
                return Err(ContractFusionError::InvalidInput(format!(
                    "bbox 策略收到 {:?}",
                    input.output_kind
                )));
            }
            let InferencePayload::Bbox { boxes } = &input.payload else {
                return Err(ContractFusionError::InvalidInput(
                    "bbox 策略的载荷不是 Bbox".to_string(),
                ));
            };
            let weight = params
                .weights
                .get(&input.provenance.model_id)
                .copied()
                .unwrap_or(1.0);
            for item in boxes {
                if item.score < params.min_score {
                    continue;
                }
                items.push((
                    Detection {
                        bbox: item.xyxy.map(|value| value.round() as i32),
                        confidence: item.score,
                        class_name: item.class_name.clone(),
                        // 契约路径同样保留逐模型溯源，融合后仍能回答框来自哪个模型。
                        sources: vec![input.provenance.clone()],
                    },
                    weight,
                ));
            }
        }

        let fused = fuse_weighted(items, params.iou_threshold);
        if fused.is_empty() {
            return Ok(Vec::new());
        }

        let boxes: Vec<BboxItem> = fused.iter().map(BboxItem::from).collect();
        let confidence = fused
            .iter()
            .map(|detection| detection.confidence)
            .fold(f32::MIN, f32::max);
        let template = &inputs[0];
        let mut output = InferenceOutput::new(
            InferencePayload::Bbox { boxes },
            Some(confidence),
            ConfidenceSemantics::Probability,
            template.time,
            template.provenance.clone(),
        );
        output.spatial = template.spatial.clone();
        Ok(vec![output])
    }
}

impl From<FusionKind> for OutputKind {
    fn from(kind: FusionKind) -> Self {
        match kind {
            FusionKind::Bbox => OutputKind::Bbox,
        }
    }
}

/// 反向映射：没有对应本地策略的 `OutputKind` 返回自身，供调用方显式拒绝。
impl TryFrom<OutputKind> for FusionKind {
    type Error = OutputKind;

    fn try_from(kind: OutputKind) -> Result<Self, OutputKind> {
        match kind {
            OutputKind::Bbox => Ok(Self::Bbox),
            other => Err(other),
        }
    }
}

/// 策略注册表：按 [`FusionKind`] 注册与分派，未知类型返回空结果而不是 panic。
pub struct FusionRegistry {
    policies: HashMap<FusionKind, Box<dyn FusionPolicy>>,
}

impl FusionRegistry {
    pub fn new() -> Self {
        Self {
            policies: HashMap::new(),
        }
    }

    /// 注册默认策略（当前只有 bbox）。
    pub fn with_defaults() -> Self {
        let mut registry = Self::new();
        registry.register(Box::new(BBoxFusionPolicy::new()));
        registry
    }

    pub fn register(&mut self, policy: Box<dyn FusionPolicy>) {
        self.policies.insert(policy.kind(), policy);
    }

    pub fn contains(&self, kind: FusionKind) -> bool {
        self.policies.contains_key(&kind)
    }

    pub fn fuse(
        &self,
        kind: FusionKind,
        detections: &[Detection],
        params: &FusionParams,
    ) -> Vec<Detection> {
        match self.policies.get(&kind) {
            Some(policy) => policy.fuse(detections, params),
            None => Vec::new(),
        }
    }
}

impl Default for FusionRegistry {
    fn default() -> Self {
        Self::new()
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

    fn params(iou_threshold: f32) -> FusionParams {
        FusionParams {
            iou_threshold,
            default_threshold: 0.1,
        }
    }

    #[test]
    fn registry_dispatches_bbox_policy() {
        let registry = FusionRegistry::with_defaults();
        assert!(registry.contains(FusionKind::Bbox));
        let input = vec![
            det([0, 0, 100, 100], 0.9, "fire"),
            det([2, 2, 102, 102], 0.8, "fire"),
        ];
        let fused = registry.fuse(FusionKind::Bbox, &input, &params(0.55));
        assert_eq!(fused.len(), 1);
        assert_eq!(fused[0].class_name, "fire");
    }

    #[test]
    fn bbox_policy_keeps_different_classes() {
        let policy = BBoxFusionPolicy::new();
        let input = vec![
            det([0, 0, 100, 100], 0.9, "fire"),
            det([0, 0, 100, 100], 0.7, "smoke"),
        ];
        let fused = policy.fuse(&input, &params(0.55));
        assert_eq!(fused.len(), 2);
    }
}
