//! 融合策略端口：按 `OutputKind` 分派的策略族与注册表。
//!
//! 融合是纯 CPU 计算，接口保持同步；异步能力由调用方的任务编排负责。
//! 注册表只做“按 kind 分派”，不对输入做算法假设——每个策略自行实现
//! WBF / NMS / 投票 / 加权平均等具体逻辑。

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Arc;

use fg_domain::result::{InferenceOutput, OutputKind};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// 融合参数。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FusionParams {
    /// bbox 策略的 IoU 阈值；其他策略可忽略。
    #[serde(default = "default_iou_threshold")]
    pub iou_threshold: f32,
    /// 低于该分数的输入在融合前丢弃。
    #[serde(default)]
    pub min_score: f32,
    /// 按模型 ID 的加权系数；缺省按 1.0 处理。
    #[serde(default)]
    pub weights: BTreeMap<String, f32>,
}

fn default_iou_threshold() -> f32 {
    0.55
}

impl Default for FusionParams {
    fn default() -> Self {
        Self {
            iou_threshold: default_iou_threshold(),
            min_score: 0.0,
            weights: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum FusionError {
    #[error("没有注册 {0:?} 的融合策略")]
    NoPolicyForKind(OutputKind),
    #[error("输入非法：{0}")]
    InvalidInput(String),
    #[error("策略执行失败：{0}")]
    PolicyFailed(String),
}

/// 单一 `OutputKind` 的融合策略。
pub trait FusionPolicy: Send + Sync {
    /// 本策略处理的输出大类。
    fn kind(&self) -> OutputKind;
    /// 合并同一类的多模型输出。
    fn fuse(
        &self,
        inputs: &[InferenceOutput],
        params: &FusionParams,
    ) -> Result<Vec<InferenceOutput>, FusionError>;
}

/// 策略注册表：按 kind 分派，拒绝跨类输入。
#[derive(Default)]
pub struct FusionPolicyRegistry {
    policies: HashMap<OutputKind, Arc<dyn FusionPolicy>>,
}

impl FusionPolicyRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// 注册策略；同 kind 重复注册时返回被替换的旧策略。
    pub fn register(&mut self, policy: Arc<dyn FusionPolicy>) -> Option<Arc<dyn FusionPolicy>> {
        self.policies.insert(policy.kind(), policy)
    }

    pub fn get(&self, kind: OutputKind) -> Option<Arc<dyn FusionPolicy>> {
        self.policies.get(&kind).cloned()
    }

    /// 已注册的策略类别（顺序稳定，便于断言与日志）。
    pub fn kinds(&self) -> Vec<OutputKind> {
        let mut kinds: Vec<OutputKind> = self.policies.keys().copied().collect();
        kinds.sort();
        kinds
    }

    /// 按 kind 分派融合。
    ///
    /// 输入必须全部属于同一 `output_kind`：混入其他类型说明上游分组有误，
    /// 直接拒绝比让策略处理未知载荷更安全。
    pub fn fuse(
        &self,
        kind: OutputKind,
        inputs: &[InferenceOutput],
        params: &FusionParams,
    ) -> Result<Vec<InferenceOutput>, FusionError> {
        let policy = self.get(kind).ok_or(FusionError::NoPolicyForKind(kind))?;
        if inputs.iter().any(|output| output.output_kind != kind) {
            return Err(FusionError::InvalidInput(
                "输入包含不同 output_kind".to_string(),
            ));
        }
        policy.fuse(inputs, params)
    }
}
