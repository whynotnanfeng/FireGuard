//! 统一推理输出契约：任意模型、任意模态的结果都装进同一个信封 `InferenceOutput`。
//!
//! 设计边界：
//! - `payload` 是按 `output_kind` 定义的强类型枚举，禁止用 `serde_json::Value` 承载；
//! - `track_id` 不属于模型输出，bbox payload 里刻意不包含它（它是跟踪器产物）；
//! - 新增一种输出类型需要同步补 payload 变体、融合策略与契约测试，不得绕过信封。

use serde::{Deserialize, Serialize};

use crate::model::Detection;
use crate::provenance::Provenance;
use crate::spatial::SpatialRef;
use crate::time::TimeAnchor;

/// 输出大类，决定可用的融合策略与展示方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputKind {
    Bbox,
    Classification,
    Segmentation,
    Keypoints,
    Embedding,
    Regression,
    AnomalyScore,
    AudioEvent,
    TextStructured,
}

/// 置信度的数学含义。
///
/// 跨模型混合前必须按语义归一；把 `raw_score` 当概率直接加权
/// 是旧实现里“置信度不可比”的根源。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfidenceSemantics {
    #[default]
    Probability,
    Sigmoid,
    RawScore,
    Normalized,
}

/// 旧 `Detection` 没有类别索引，转换时用该占位值，由调用方在接入模型元数据后补全。
pub const UNKNOWN_CLASS_ID: i32 = -1;

/// bbox payload 的单条检测框。
///
/// 刻意不包含 `track_id`：模型输出与跟踪结果必须分开，跟踪层在融合之后单独赋值。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BboxItem {
    /// 像素坐标 [x1, y1, x2, y2]。
    pub xyxy: [f32; 4],
    pub class_id: i32,
    pub class_name: String,
    pub score: f32,
}

impl From<&Detection> for BboxItem {
    /// 迁移期桥接：旧链路只有类别名，没有类别索引，因此 class_id 置为占位值。
    fn from(detection: &Detection) -> Self {
        Self {
            xyxy: detection.bbox.map(|v| v as f32),
            class_id: UNKNOWN_CLASS_ID,
            class_name: detection.class_name.clone(),
            score: detection.confidence,
        }
    }
}

/// classification payload 的单个类别得分。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LabelScore {
    pub class_id: i32,
    pub class_name: String,
    pub score: f32,
}

/// RLE 掩码（按行优先展平的游程长度编码）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaskRle {
    /// 交替出现的 0/1 游程长度，首个游程从 0 开始。
    pub counts: Vec<u32>,
    /// [宽, 高]。
    pub size: [u32; 2],
}

/// 多边形掩码（闭合多边形，像素坐标）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MaskPolygon {
    pub points: Vec<[f32; 2]>,
}

/// 掩码编码二选一：RLE 适合密集区域，多边形适合少量规则目标。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "encoding", content = "value", rename_all = "snake_case")]
pub enum MaskEncoding {
    Rle(MaskRle),
    Polygon(MaskPolygon),
}

/// segmentation payload 的单个掩码。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MaskItem {
    pub class_id: i32,
    pub class_name: String,
    pub score: f32,
    pub mask: MaskEncoding,
}

/// 单个关键点。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Keypoint {
    pub x: f32,
    pub y: f32,
    pub confidence: f32,
    /// 关键点名称（如 `nose`），便于前端标注。
    #[serde(default)]
    pub name: Option<String>,
}

/// keypoints payload 的单个目标实例。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KeypointInstance {
    #[serde(default)]
    pub bbox: Option<[f32; 4]>,
    pub keypoints: Vec<Keypoint>,
    /// 骨架定义标识；同一模型的不同骨架版本必须区分。
    #[serde(default)]
    pub skeleton_id: Option<String>,
}

/// embedding 的距离度量。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EmbeddingMetric {
    Cosine,
    Euclidean,
    DotProduct,
}

/// regression payload 的单个回归值。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RegressionValue {
    pub name: String,
    pub value: f64,
    #[serde(default)]
    pub unit: Option<String>,
}

/// audio_event payload 的单个音频事件。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioEventItem {
    pub label: String,
    pub start_ms: i64,
    pub end_ms: i64,
    pub score: f32,
}

/// text_structured 的字段值。
///
/// 用递归强类型树替代 `serde_json::Value`，保证事件与结果契约可被静态校验。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum StructuredValue {
    Text(String),
    Number(f64),
    Bool(bool),
    List(Vec<StructuredValue>),
    Object(Vec<StructuredField>),
}

/// text_structured 的单个字段。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StructuredField {
    pub name: String,
    pub value: StructuredValue,
}

/// 各 `output_kind` 对应的强类型载荷。
///
/// 序列化时带内部标签 `kind`；信封的 `output_kind` 是权威字段，
/// 构造器 `InferenceOutput::new` 会保证两者一致。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InferencePayload {
    Bbox {
        boxes: Vec<BboxItem>,
    },
    Classification {
        labels: Vec<LabelScore>,
    },
    Segmentation {
        masks: Vec<MaskItem>,
    },
    Keypoints {
        instances: Vec<KeypointInstance>,
    },
    Embedding {
        vector: Vec<f32>,
        metric: EmbeddingMetric,
    },
    Regression {
        values: Vec<RegressionValue>,
    },
    AnomalyScore {
        score: f32,
        method: String,
        /// 判定阈值的引用标识（规则/配置版本），不内联阈值本身。
        #[serde(default)]
        threshold_ref: Option<String>,
    },
    AudioEvent {
        events: Vec<AudioEventItem>,
    },
    TextStructured {
        structured: Vec<StructuredField>,
        /// 结构化抽取所用的 schema 标识。
        schema_ref: String,
    },
}

impl InferencePayload {
    /// 载荷对应的输出大类。
    pub fn kind(&self) -> OutputKind {
        match self {
            Self::Bbox { .. } => OutputKind::Bbox,
            Self::Classification { .. } => OutputKind::Classification,
            Self::Segmentation { .. } => OutputKind::Segmentation,
            Self::Keypoints { .. } => OutputKind::Keypoints,
            Self::Embedding { .. } => OutputKind::Embedding,
            Self::Regression { .. } => OutputKind::Regression,
            Self::AnomalyScore { .. } => OutputKind::AnomalyScore,
            Self::AudioEvent { .. } => OutputKind::AudioEvent,
            Self::TextStructured { .. } => OutputKind::TextStructured,
        }
    }
}

/// 证据链：支撑该结果的可解释材料，用于审计与人工复核。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Evidence {
    #[serde(default)]
    pub frame: Option<FrameRef>,
    #[serde(default)]
    pub crop: Option<CropRef>,
    /// 原始分数明细（如各分类头输出），保留未归一的数值以便复算。
    #[serde(default)]
    pub raw_scores: Vec<RawScore>,
    #[serde(default)]
    pub notes: Option<String>,
}

/// 证据引用的帧位置。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FrameRef {
    #[serde(default)]
    pub task_id: Option<String>,
    pub media_pts_ms: i64,
    /// 帧图/截图的可访问地址（对象存储 key 或本地相对路径）。
    #[serde(default)]
    pub uri: Option<String>,
}

/// 证据引用的裁剪图区域。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CropRef {
    pub xyxy: [f32; 4],
    #[serde(default)]
    pub uri: Option<String>,
}

/// 一条命名的原始分数。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RawScore {
    pub name: String,
    pub value: f32,
}

/// 统一推理输出信封。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InferenceOutput {
    /// 与 `payload.kind()` 保持一致；构造器负责同步，反序列化后可用 `is_consistent` 校验。
    pub output_kind: OutputKind,
    pub payload: InferencePayload,
    /// 标量置信度；回归、嵌入等没有统一置信度的输出可以为空。
    #[serde(default)]
    pub confidence: Option<f32>,
    #[serde(default)]
    pub confidence_semantics: ConfidenceSemantics,
    pub time: TimeAnchor,
    #[serde(default)]
    pub spatial: Option<SpatialRef>,
    pub provenance: Provenance,
    #[serde(default)]
    pub evidence: Option<Evidence>,
}

impl InferenceOutput {
    /// 构造信封并自动同步 `output_kind`，避免调用方手填导致不一致。
    pub fn new(
        payload: InferencePayload,
        confidence: Option<f32>,
        confidence_semantics: ConfidenceSemantics,
        time: TimeAnchor,
        provenance: Provenance,
    ) -> Self {
        Self {
            output_kind: payload.kind(),
            payload,
            confidence,
            confidence_semantics,
            time,
            spatial: None,
            provenance,
            evidence: None,
        }
    }

    /// 反序列化或跨进程传输后自检载荷与声明的大类是否一致。
    pub fn is_consistent(&self) -> bool {
        self.output_kind == self.payload.kind()
    }
}
