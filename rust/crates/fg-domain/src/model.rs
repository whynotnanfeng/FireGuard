//! 检测与融合的领域值对象。

use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::provenance::Provenance;

/// 一条检测结果（像素坐标 [x1, y1, x2, y2]）。
///
/// `sources` 记录产出该框的模型溯源：单模型帧只有一个来源，WBF 融合后的框
/// 会带上参与合并的全部来源。它随框一路传到跟踪、落库与实时推送，
/// 保证“这条检测是哪个模型给出的”可以在结果里回答（M1-02）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Detection {
    pub bbox: [i32; 4],
    pub confidence: f32,
    pub class_name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<Provenance>,
}

impl Detection {
    /// 无溯源信息的检测框；调用方拿到模型结果后应及时 [`Detection::attach_source`]。
    pub fn new(bbox: [i32; 4], confidence: f32, class_name: impl Into<String>) -> Self {
        Self {
            bbox,
            confidence,
            class_name: class_name.into(),
            sources: Vec::new(),
        }
    }

    /// 追加一个来源；同一模型的同一次推理只保留一条，避免重复帧把列表撑大。
    pub fn attach_source(&mut self, source: Provenance) {
        let duplicate = self.sources.iter().any(|existing| {
            existing.model_id == source.model_id
                && existing.model_version == source.model_version
                && existing.run_id == source.run_id
        });
        if !duplicate {
            self.sources.push(source);
        }
    }

    /// 合并另一条检测的来源（WBF 聚类时使用）。
    pub fn merge_sources(&mut self, other: &Detection) {
        for source in &other.sources {
            self.attach_source(source.clone());
        }
    }
}

/// 单个类别的启用状态与阈值；缺省值代表“启用 + 使用全局阈值”。
#[derive(Debug, Clone, Default)]
pub struct ClassConfig {
    pub enabled: bool,
    pub threshold: f32,
}

/// 单个模型的运行配置。
#[derive(Clone)]
pub struct ModelPlan {
    /// 模型注册 id，用于把推理结果溯源回具体模型。
    pub model_id: String,
    pub model_path: PathBuf,
    pub label_mapping: HashMap<String, String>,
    pub weight: f32,
    pub input_types: Vec<String>,
    pub is_rgbir: bool,
    pub per_class_config: HashMap<String, ClassConfig>,
    pub threshold: f32,
    /// 任务配置的 WBF IoU，必须贯穿图片/视频/流三条链路。
    pub fusion_iou: f32,
    pub use_gpu: bool,
}
