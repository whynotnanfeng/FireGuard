//! 空间引用：说明检测坐标处在哪个坐标系，以及是否已完成配准。

use serde::{Deserialize, Serialize};

/// 坐标类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpatialKind {
    /// 原始像素坐标（左上原点，x 向右、y 向下）。
    ImagePx,
    /// 归一化坐标（0.0–1.0，相对图像宽高）。
    Normalized,
    /// 世界坐标（标定后的物理坐标，单位由采集端约定）。
    World,
    /// 无空间信息（纯分类、音频、文本、整图异常分等）。
    None,
}

/// 配准状态。
///
/// **未配准的通道不得参与跨模态融合**：RGB 与 IR 的坐标只有在同轴配准后
/// 才能互相套用，否则在 IR 画面上叠加的 RGB 框会偏移。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(tag = "kind", content = "info", rename_all = "snake_case")]
pub enum Registration {
    /// 未配准。融合层必须拒绝把该结果与其他通道的坐标直接合并。
    #[default]
    Unregistered,
    /// 已配准，附带方法、变换矩阵与残差。
    Calibrated(RegistrationInfo),
}

/// 已完成配准时的证据。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RegistrationInfo {
    /// 配准方法（如 `manual_homography`、`checkerboard`）。
    pub method: String,
    /// 3x3 行优先变换矩阵；仅当坐标系之间需要投影时给出。
    #[serde(default)]
    pub transform: Option<[f32; 9]>,
    /// 配准残差（像素）；越小表示对齐越可信。
    #[serde(default)]
    pub residual_px: Option<f32>,
    /// 完成配准的时间（UTC epoch ms），用于审计与重新标定提醒。
    #[serde(default)]
    pub calibrated_at_ms: Option<i64>,
}

/// 结果所处的空间参照。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpatialRef {
    pub kind: SpatialKind,
    /// 图像宽度（像素）；非图像坐标系可缺省。
    #[serde(default)]
    pub width: Option<u32>,
    /// 图像高度（像素）；非图像坐标系可缺省。
    #[serde(default)]
    pub height: Option<u32>,
    /// 缺少该字段视为未配准，融合层必须拒绝跨模态坐标合并。
    #[serde(default)]
    pub registration: Option<Registration>,
}

impl SpatialRef {
    /// 是否声明了已完成的配准。
    pub fn is_registered(&self) -> bool {
        matches!(self.registration, Some(Registration::Calibrated(_)))
    }

    /// 是否允许参与跨模态融合。
    ///
    /// 没有空间信息的结果（枚举为 `None`）不参与空间对齐，因此不受配准约束；
    /// 一旦声明了像素/归一化/世界坐标但未配准，就必须拒绝融合。
    pub fn allows_fusion(&self) -> bool {
        self.kind == SpatialKind::None || self.is_registered()
    }
}
