//! 双光空间配准：固定安装位下 IR（热成像）与主路（RGB）之间的单应矩阵（3×3）。
//!
//! 约定：
//! - 矩阵 `ir_to_primary` 把 IR 画面像素坐标映射到主路画面像素坐标（两者均指采集/推理
//!   统一分辨率下的坐标，不是摄像头原始分辨率）；`h33` 在解析时归一化为 1。
//! - 行列式过小的矩阵视为奇异（不可逆）直接拒绝，避免把框投到无穷远。
//! - 只做纯数学与图像变换，不接触任务/媒体生命周期，便于单测。

use serde_json::Value;

/// 3×3 单应矩阵（行优先），`h33` 归一化为 1。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Homography {
    pub m: [f64; 9],
}

impl Homography {
    pub fn identity() -> Self {
        Self {
            m: [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0],
        }
    }

    /// 从 8 个（隐含 h33=1）或 9 个行优先数构造并归一化；奇异/非法返回 None。
    pub fn from_row_major(values: &[f64]) -> Option<Self> {
        let mut m = match values.len() {
            8 => [
                values[0], values[1], values[2], values[3], values[4], values[5], values[6],
                values[7], 1.0,
            ],
            9 => [
                values[0], values[1], values[2], values[3], values[4], values[5], values[6],
                values[7], values[8],
            ],
            _ => return None,
        };
        if m.iter().any(|v| !v.is_finite()) {
            return None;
        }
        if m[8].abs() < 1e-12 {
            return None;
        }
        let h33 = m[8];
        for v in m.iter_mut() {
            *v /= h33;
        }
        let det = m[0] * (m[4] * m[8] - m[5] * m[7]) - m[1] * (m[3] * m[8] - m[5] * m[6])
            + m[2] * (m[3] * m[7] - m[4] * m[6]);
        if !det.is_finite() || det.abs() < 1e-10 {
            return None;
        }
        Some(Self { m })
    }

    /// 解析 `a,b,c,d,e,f,g,h,i` 或分号/空白分隔的 8/9 个数。
    pub fn parse(raw: &str) -> Option<Self> {
        let numbers: Vec<f64> = raw
            .split(|c: char| c == ',' || c == ';' || c.is_whitespace())
            .filter(|part| !part.is_empty())
            .map(|part| part.parse::<f64>().ok())
            .collect::<Option<Vec<_>>>()?;
        Self::from_row_major(&numbers)
    }

    /// 从任务 `detection_config` 读取：支持数组或 `{ "ir_to_primary": [...] }`。
    pub fn from_json(value: &Value) -> Option<Self> {
        let raw = match value {
            Value::Array(_) => value,
            Value::Object(map) => map.get("ir_to_primary").unwrap_or(value),
            _ => return None,
        };
        let numbers: Vec<f64> = raw
            .as_array()?
            .iter()
            .map(|item| item.as_f64())
            .collect::<Option<Vec<_>>>()?;
        Self::from_row_major(&numbers)
    }

    /// 投影一个点（像素坐标）；齐次分量接近 0 视为无穷远。
    pub fn apply(&self, x: f64, y: f64) -> Option<(f32, f32)> {
        let m = &self.m;
        let w = m[6] * x + m[7] * y + m[8];
        if w.abs() < 1e-9 {
            return None;
        }
        let px = (m[0] * x + m[1] * y + m[2]) / w;
        let py = (m[3] * x + m[4] * y + m[5]) / w;
        if !px.is_finite() || !py.is_finite() {
            return None;
        }
        Some((px as f32, py as f32))
    }

    /// 逆变换（主路 → IR）。
    pub fn invert(&self) -> Option<Self> {
        let m = &self.m;
        let a = m[0];
        let b = m[1];
        let c = m[2];
        let d = m[3];
        let e = m[4];
        let f = m[5];
        let g = m[6];
        let h = m[7];
        let i = m[8];
        let det = a * (e * i - f * h) - b * (d * i - f * g) + c * (d * h - e * g);
        if det.abs() < 1e-12 {
            return None;
        }
        let inv = [
            e * i - f * h,
            c * h - b * i,
            b * f - c * e,
            f * g - d * i,
            a * i - c * g,
            c * d - a * f,
            d * h - e * g,
            b * g - a * h,
            a * e - b * d,
        ];
        Self::from_row_major(&inv.iter().map(|v| v / det).collect::<Vec<_>>())
    }

    pub fn is_identity(&self) -> bool {
        let id = Self::identity().m;
        self.m
            .iter()
            .zip(id.iter())
            .all(|(a, b)| (a - b).abs() < 1e-6)
    }

    /// 把轴对齐检测框变换到目标坐标系：变换四个角点后取外接矩形并裁剪到画面内。
    pub fn map_bbox(&self, bbox: [i32; 4], width: i32, height: i32) -> Option<[i32; 4]> {
        let [x1, y1, x2, y2] = bbox;
        let corners = [
            (x1 as f64, y1 as f64),
            (x2 as f64, y1 as f64),
            (x2 as f64, y2 as f64),
            (x1 as f64, y2 as f64),
        ];
        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for (cx, cy) in corners {
            let (px, py) = self.apply(cx, cy)?;
            min_x = min_x.min(px);
            min_y = min_y.min(py);
            max_x = max_x.max(px);
            max_y = max_y.max(py);
        }
        let clamp_x = |v: f32| -> i32 { (v.round() as i32).clamp(0, width.saturating_sub(1)) };
        let clamp_y = |v: f32| -> i32 { (v.round() as i32).clamp(0, height.saturating_sub(1)) };
        let out = [
            clamp_x(min_x),
            clamp_y(min_y),
            clamp_x(max_x),
            clamp_y(max_y),
        ];
        if out[2] - out[0] < 1 || out[3] - out[1] < 1 {
            return None;
        }
        Some(out)
    }

    /// 把源图按本矩阵重采样到目标坐标系：`dst(x,y) = src(H⁻¹·(x,y))`，越界填黑。
    ///
    /// 双线性插值，输入输出均为 BGR24（与推理预处理一致）。
    pub fn warp_bgr(&self, src: &[u8], width: usize, height: usize) -> Vec<u8> {
        let mut dst = vec![0u8; width * height * 3];
        if width == 0 || height == 0 || src.len() < width * height * 3 {
            return dst;
        }
        let Some(inv) = self.invert() else {
            return dst;
        };
        let m = &inv.m;
        let max_x = width as f64 - 1.0;
        let max_y = height as f64 - 1.0;
        for y in 0..height {
            let fy = y as f64;
            for x in 0..width {
                let fx = x as f64;
                let w = m[6] * fx + m[7] * fy + m[8];
                if w.abs() < 1e-9 {
                    continue;
                }
                let sx = (m[0] * fx + m[1] * fy + m[2]) / w;
                let sy = (m[3] * fx + m[4] * fy + m[5]) / w;
                if !(0.0..=max_x).contains(&sx) || !(0.0..=max_y).contains(&sy) {
                    continue;
                }
                let x0 = sx.floor() as usize;
                let y0 = sy.floor() as usize;
                let x1 = (x0 + 1).min(width - 1);
                let y1 = (y0 + 1).min(height - 1);
                let ax = (sx - x0 as f64) as f32;
                let ay = (sy - y0 as f64) as f32;
                let idx = |px: usize, py: usize| (py * width + px) * 3;
                let out = (y * width + x) * 3;
                for c in 0..3 {
                    let p00 = src[idx(x0, y0) + c] as f32;
                    let p10 = src[idx(x1, y0) + c] as f32;
                    let p01 = src[idx(x0, y1) + c] as f32;
                    let p11 = src[idx(x1, y1) + c] as f32;
                    let top = p00 * (1.0 - ax) + p10 * ax;
                    let bottom = p01 * (1.0 - ax) + p11 * ax;
                    let value = top * (1.0 - ay) + bottom * ay;
                    dst[out + c] = value.round().clamp(0.0, 255.0) as u8;
                }
            }
        }
        dst
    }
}

/// 环境变量 `IR_HOMOGRAPHY`（`FireGuard` 启动级覆盖，便于现场临时标定）解析。
pub fn parse_env_homography(raw: &str) -> Option<Homography> {
    let trimmed = raw.trim().trim_matches(|c| c == '"' || c == '\'');
    if trimmed.is_empty() {
        return None;
    }
    Homography::parse(trimmed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn translate(dx: f64, dy: f64) -> Homography {
        Homography::from_row_major(&[1.0, 0.0, dx, 0.0, 1.0, dy, 0.0, 0.0, 1.0]).expect("平移矩阵")
    }

    #[test]
    fn parse_accepts_8_or_9_numbers_and_formats() {
        let h8 = Homography::parse("1,0,10,0,1,20,0,0").expect("8 个数");
        assert_eq!(h8.m, [1.0, 0.0, 10.0, 0.0, 1.0, 20.0, 0.0, 0.0, 1.0]);
        let h9 = Homography::parse("1 0 10; 0 1 20; 0 0 2").expect("9 个数空白/分号");
        assert_eq!(h9.m[8], 1.0, "h33 应归一化为 1");
        assert!((h9.m[2] - 5.0).abs() < 1e-9);
        assert!(Homography::parse("1,2,3").is_none());
        assert!(
            Homography::parse("0,0,1,0,0,2,0,0,0").is_none(),
            "奇异/零 h33 必须拒绝"
        );
        assert!(
            Homography::from_json(&json!([0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0])).is_none()
        );
        let from_obj = Homography::from_json(&json!({"ir_to_primary": [1,0,4,0,1,6,0,0,1]}))
            .expect("对象格式");
        assert_eq!(from_obj.m[2], 4.0);
    }

    #[test]
    fn apply_and_invert_roundtrip() {
        // 缩放 + 平移 + 轻微剪切
        let h = Homography::from_row_major(&[
            1.05, 0.02, 12.0, -0.01, 0.98, 7.5, 0.0001, -0.00005, 1.0,
        ])
        .expect("有效单应");
        let (px, py) = h.apply(120.0, 80.0).expect("投影");
        let inv = h.invert().expect("可逆");
        let (bx, by) = inv.apply(px as f64, py as f64).expect("反投影");
        assert!((bx - 120.0).abs() < 1e-3, "x 往返");
        assert!((by - 80.0).abs() < 1e-3, "y 往返");
        assert!(Homography::identity().is_identity());
    }

    #[test]
    fn bbox_and_pixel_warp_shift_consistently() {
        // IR → RGB：整体向右 10、向下 5（即 IR 画面里的目标在 RGB 画面中偏右下）
        let h = translate(10.0, 5.0);
        let mapped = h.map_bbox([20, 30, 60, 90], 320, 180).expect("框映射");
        assert_eq!(mapped, [30, 35, 70, 95]);
        assert!(h.map_bbox([2, 2, 8, 8], 8, 8).is_none());

        // 构造 32x16 灰度图：每个像素值 = x（按 3 通道复制），平移后检查像素搬移。
        let (w, hgt) = (32usize, 16usize);
        let mut src = vec![0u8; w * hgt * 3];
        for y in 0..hgt {
            for x in 0..w {
                let v = (x * 7) as u8;
                let idx = (y * w + x) * 3;
                src[idx] = v;
                src[idx + 1] = v;
                src[idx + 2] = v;
            }
        }
        let warped = h.warp_bgr(&src, w, hgt);
        // dst(x, y) = src(x-10, y-5)
        let px = |buf: &[u8], x: usize, y: usize| buf[(y * w + x) * 3];
        assert_eq!(
            px(&warped, 15, 8),
            px(&src, 5, 3),
            "平移后的像素应来自左上方"
        );
        assert_eq!(px(&warped, 5, 2), 0, "越界区域填黑");
        // 恒等变换逐像素一致
        let same = Homography::identity().warp_bgr(&src, w, hgt);
        assert_eq!(same, src);
    }

    #[test]
    fn env_parser_trims_quotes_and_rejects_garbage() {
        assert!(parse_env_homography("  \"1,0,0,0,1,0,0,0,1\" ").is_some());
        assert!(parse_env_homography("   ").is_none());
        assert!(parse_env_homography("not-a-matrix").is_none());
    }
}
