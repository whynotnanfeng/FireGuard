//! 跨模态事件候选与对齐结果：融合第二层（异构融合）的归一中间结构。
//!
//! 边界说明：
//! - **不是模型输出**：模型输出由 [`crate::result::InferenceOutput`] 承载，保持原始载荷；
//! - **不是最终告警**：候选只回答“某类目标在某段时间、某个空间范围内由哪些证据支持”，
//!   供对齐、证据合成与上层规则引擎消费（见开发计划 4.4）；
//! - 本模块只放值对象，不依赖 IO、推理运行时或存储。

use serde::{Deserialize, Serialize};

use crate::provenance::Provenance;
use crate::spatial::SpatialRef;

/// 跨模态归一后的目标类别。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StandardizedTarget {
    /// 标准化类别名（跨模型统一后的标签，如 `fire` / `smoke`）。
    pub class_name: String,
    /// 原始类别索引；不同模型的索引不保证一致，只在已知时给出。
    #[serde(default)]
    pub class_id: Option<i32>,
}

impl StandardizedTarget {
    /// 用标准化类别名构造目标，类别索引留空。
    pub fn new(class_name: impl Into<String>) -> Self {
        Self {
            class_name: class_name.into(),
            class_id: None,
        }
    }
}

/// 统一时间窗（媒体时钟毫秒，区间闭合 `[start_ms, end_ms]`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventWindow {
    #[serde(default)]
    pub start_ms: i64,
    #[serde(default)]
    pub end_ms: i64,
}

impl EventWindow {
    /// 构造时间窗；起点晚于终点时自动交换，避免负时长污染后续比较。
    pub fn new(start_ms: i64, end_ms: i64) -> Self {
        Self {
            start_ms: start_ms.min(end_ms),
            end_ms: start_ms.max(end_ms),
        }
    }

    /// 时间窗长度（毫秒）；异常数据返回 0 而不是负数。
    pub fn duration_ms(&self) -> i64 {
        (self.end_ms - self.start_ms).max(0)
    }

    /// 两个时间窗是否相交（闭合区间，端点相接视为相交）。
    pub fn overlaps(&self, other: &Self) -> bool {
        self.start_ms <= other.end_ms && other.start_ms <= self.end_ms
    }

    /// 两个时间窗之间的间隔；相交时返回 0。
    pub fn gap_ms(&self, other: &Self) -> i64 {
        if self.overlaps(other) {
            0
        } else if self.end_ms < other.start_ms {
            other.start_ms - self.end_ms
        } else {
            self.start_ms - other.end_ms
        }
    }

    /// 两个时间窗的并集，用于链式合并时扩展簇的时间范围。
    pub fn union(&self, other: &Self) -> Self {
        Self {
            start_ms: self.start_ms.min(other.start_ms),
            end_ms: self.end_ms.max(other.end_ms),
        }
    }
}

/// 证据类型；新增类型时保留既有变体语义，不要复用。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceKind {
    /// 帧裁剪图（图片/录像片段引用）。
    FrameCrop,
    /// 模型打分（分类头、检测分数等）。
    ModelScore,
    /// 传感器读数（温度、烟雾浓度等）。
    SensorReading,
    /// 音频片段（爆燃声、报警声等）。
    AudioSegment,
    /// 检测框（坐标以紧凑字符串承载）。
    DetectionBox,
    /// 对齐过程产生的说明（如未配准空间降级为按时间合并）。
    AlignmentNote,
}

/// 单条事件证据。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventEvidence {
    pub kind: EvidenceKind,
    pub score: f32,
    /// 紧凑字符串载荷（坐标、引用或说明）；禁止 `serde_json::Value`。
    #[serde(default)]
    pub payload: Option<String>,
}

impl EventEvidence {
    /// 构造无载荷证据。
    pub fn new(kind: EvidenceKind, score: f32) -> Self {
        Self {
            kind,
            score,
            payload: None,
        }
    }
}

/// 事件对齐配置。
///
/// `max_skew_ms` 的默认值 500 来自原媒体链路硬编码的 `IR_MAX_SKEW_MS`：
/// 双光两路帧相差超过 500ms 时陈旧帧会让框落在错误位置。跨采样率场景
/// （音频 16kHz、传感器 1Hz）可按需放宽或收紧，不再散落硬编码常量。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlignmentConfig {
    /// 时间窗间隔容忍上限（毫秒）。
    pub max_skew_ms: i64,
    /// 是否要求参与空间合并的双方都已完成配准。
    pub require_registered_spatial: bool,
}

/// 默认时间对齐容忍窗口（毫秒），对应原 `IR_MAX_SKEW_MS`。
pub const DEFAULT_MAX_SKEW_MS: i64 = 500;

impl Default for AlignmentConfig {
    fn default() -> Self {
        Self {
            max_skew_ms: DEFAULT_MAX_SKEW_MS,
            require_registered_spatial: true,
        }
    }
}

impl AlignmentConfig {
    /// 显式指定容忍窗口与配准要求。
    pub fn new(max_skew_ms: i64, require_registered_spatial: bool) -> Self {
        Self {
            max_skew_ms,
            require_registered_spatial,
        }
    }
}

/// 跨模态事件候选：归一后的中间结构，尚未对齐、也不是告警。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventCandidate {
    pub what: StandardizedTarget,
    pub when: EventWindow,
    /// 空间引用可空；未声明空间信息的候选不受配准约束。
    #[serde(default, rename = "where")]
    pub where_: Option<SpatialRef>,
    pub confidence: f32,
    #[serde(default)]
    pub evidence: Vec<EventEvidence>,
    #[serde(default)]
    pub sources: Vec<Provenance>,
}

impl EventCandidate {
    /// 构造只含目标/时间/置信度的最小候选，空间与证据由调用方按需补充。
    pub fn new(what: StandardizedTarget, when: EventWindow, confidence: f32) -> Self {
        Self {
            what,
            when,
            where_: None,
            confidence,
            evidence: Vec::new(),
            sources: Vec::new(),
        }
    }
}

/// 对齐后的事件：同类别、时间窗相近且空间兼容的候选合并结果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AlignedEvent {
    pub what: StandardizedTarget,
    pub when: EventWindow,
    #[serde(default, rename = "where")]
    pub where_: Option<SpatialRef>,
    /// 取合并候选中最高置信度，避免低置信候选拉低共识强度。
    pub confidence: f32,
    #[serde(default)]
    pub evidence: Vec<EventEvidence>,
    #[serde(default)]
    pub sources: Vec<Provenance>,
    /// 合并进该事件的候选数量；冲突/低置信候选也如实计数。
    #[serde(default)]
    pub candidate_count: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_clamps_and_reports_duration() {
        let window = EventWindow::new(120, 20);
        assert_eq!(window.start_ms, 20);
        assert_eq!(window.end_ms, 120);
        assert_eq!(window.duration_ms(), 100);
    }

    #[test]
    fn window_gap_and_overlap_are_closed_interval() {
        let a = EventWindow::new(0, 100);
        let touching = EventWindow::new(100, 200);
        let apart = EventWindow::new(160, 200);
        assert!(a.overlaps(&touching));
        assert_eq!(a.gap_ms(&touching), 0);
        assert!(!a.overlaps(&apart));
        assert_eq!(a.gap_ms(&apart), 60);
        assert_eq!(a.union(&apart), EventWindow::new(0, 200));
    }

    #[test]
    fn alignment_config_defaults_match_ir_skew() {
        let config = AlignmentConfig::default();
        assert_eq!(config.max_skew_ms, 500);
        assert_eq!(config.max_skew_ms, DEFAULT_MAX_SKEW_MS);
        assert!(config.require_registered_spatial);
    }
}
