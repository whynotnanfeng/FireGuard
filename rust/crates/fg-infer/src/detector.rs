//! ONNX 推理：与 Python 版 `detector.py` 完全一致的前后处理。
//!
//! - Letterbox 到 640x640、padding=114、BGR→RGB、/255、NCHW
//! - 兼容 YOLOv8（`4+nc`）、YOLOv5（`5+nc`，含 objectness）、6 列旧格式与 RT-DETR 多输出
//! - NMS 采用 **per-class** 贪心（IoU=0.45）：火与烟天然重叠，类别无关 NMS 会把
//!   smoke 框压掉，是实际漏报来源。没有选 soft-NMS，因为 soft-NMS 会改写置信度，
//!   下游阈值/融合都依赖置信度语义，per-class 贪心更确定、行为可预测。
//!
//! 本模块已从 `fireguardd` 迁入 `fg-infer`，只依赖 `fg-domain` 的检测值对象。
//! 所有 `ort` 调用收敛在 [`crate::ort_backend`] 薄封装层内。

use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result};
use ndarray::{ArrayView4, ArrayViewD, Axis};
use parking_lot::Mutex;

use fg_domain::Detection;

use crate::breaker::{BreakerState, InferenceBreaker};
use crate::ort_backend::{self, Environment, Provider, Session, SessionOutputs};

pub const INPUT_SIZE: usize = 640;
const PLANE_LEN: usize = 3 * INPUT_SIZE * INPUT_SIZE;

pub struct Detector {
    state: Mutex<SessionState>,
    output_names: Vec<String>,
    pub is_rgbir: bool,
    /// 单输入 query 头模型（输出 pred_boxes + pred_scores，如 MVLFireNet）。
    /// 与 `is_rgbir` 共用同一套归一化 cxcywh + letterbox 后处理。
    pub is_query_head: bool,
    pub class_names: Vec<String>,
    pub label_map: HashMap<String, String>,
    /// 连续推理失败计数与健康状态（P-B05）；重建会话由 `InferenceRuntime` 负责。
    breaker: InferenceBreaker,
}

/// 会话与预处理缓冲放在一起：缓冲按帧复用，避免每帧重新分配 4.9MB 并全量写 padding。
struct SessionState {
    session: Session,
    rgb_plane: Vec<f32>,
    ir_plane: Vec<f32>,
}

impl Detector {
    pub fn load(env: &Environment, model_path: &Path, use_gpu: bool) -> Result<Self> {
        // Windows 优先 DirectML（基础包内置，不依赖 CUDA Toolkit）；安装可选
        // cuda_runtime 覆盖包后 DirectML EP 不可用，自动回退 CUDA；两者都失败用 CPU。
        // 其他平台只有 CUDA 可用。
        let session = if use_gpu {
            #[cfg(target_os = "windows")]
            {
                match ort_backend::build_session(env, model_path, Provider::DirectMl) {
                    Ok(session) => {
                        tracing::info!("[Infer] 使用 DirectML 推理: {}", model_path.display());
                        session
                    }
                    Err(dml_err) => {
                        match ort_backend::build_session(env, model_path, Provider::Cuda) {
                            Ok(session) => {
                                tracing::info!("[Infer] 使用 CUDA 推理: {}", model_path.display());
                                session
                            }
                            Err(cuda_err) => {
                                tracing::warn!(
                                "[Infer] GPU 不可用（DirectML: {dml_err}; CUDA: {cuda_err}），回退 CPU"
                            );
                                ort_backend::build_session(env, model_path, Provider::Cpu)?
                            }
                        }
                    }
                }
            }
            #[cfg(not(target_os = "windows"))]
            {
                let gpu = Provider::Cuda;
                match ort_backend::build_session(env, model_path, gpu) {
                    Ok(session) => {
                        tracing::info!(
                            "[Infer] 使用 {} 推理: {}",
                            gpu.name(),
                            model_path.display()
                        );
                        session
                    }
                    Err(err) => {
                        tracing::warn!(
                            "[Infer] GPU({}) 不可用（{err}），回退 CPU: {}",
                            gpu.name(),
                            model_path.display()
                        );
                        ort_backend::build_session(env, model_path, Provider::Cpu)?
                    }
                }
            }
        } else {
            ort_backend::build_session(env, model_path, Provider::Cpu)?
        };

        let input_names = ort_backend::input_names(&session);
        let output_names = ort_backend::output_names(&session);
        let is_rgbir = input_names.len() == 2
            && input_names.iter().any(|n| n == "rgb")
            && input_names.iter().any(|n| n == "ir");
        // 单输入 query 头（RT-DETR 系）：输出名同时含 boxes 与 scores/logits。
        let is_query_head = !is_rgbir && looks_like_query_head(&output_names);

        let mut class_names = Vec::new();
        let mut label_map = HashMap::new();
        for key in ["names", "classes", "categories", "category_map"] {
            let Some(raw) = ort_backend::custom_metadata(&session, key) else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) else {
                continue;
            };
            if let Some((names, map)) = parse_label_value(&value) {
                class_names = names;
                label_map = map;
            }
            break;
        }

        Ok(Self {
            state: Mutex::new(SessionState {
                session,
                rgb_plane: padded_plane(),
                ir_plane: padded_plane(),
            }),
            output_names,
            is_rgbir,
            is_query_head,
            class_names,
            label_map,
            breaker: InferenceBreaker::default(),
        })
    }

    /// 单帧推理。`ir` 为 RGBIR 双光模型的红外帧。
    ///
    /// 推理失败时保持原行为：记录日志并返回空结果，同时累加熔断计数（P-B05）。
    /// 需要错误传播时使用 [`Detector::detect_checked`]。
    pub fn detect(
        &self,
        bgr: &[u8],
        width: usize,
        height: usize,
        ir: Option<(&[u8], usize, usize)>,
        conf: f32,
        label_mapping: &HashMap<String, String>,
    ) -> Vec<Detection> {
        match self.run_detect(bgr, width, height, ir, conf, label_mapping) {
            Ok(detections) => {
                self.breaker.record_success();
                detections
            }
            Err(err) => {
                let failures = self.breaker.record_failure();
                tracing::warn!("推理失败（连续 {failures} 次）: {err}");
                Vec::new()
            }
        }
    }

    /// 与 [`Detector::detect`] 相同，但把推理错误作为 `Err` 返回，供熔断重建路径使用。
    pub fn detect_checked(
        &self,
        bgr: &[u8],
        width: usize,
        height: usize,
        ir: Option<(&[u8], usize, usize)>,
        conf: f32,
        label_mapping: &HashMap<String, String>,
    ) -> Result<Vec<Detection>> {
        let result = self.run_detect(bgr, width, height, ir, conf, label_mapping);
        if result.is_ok() {
            self.breaker.record_success();
        } else {
            self.breaker.record_failure();
        }
        result
    }

    pub fn health(&self) -> BreakerState {
        self.breaker.health()
    }

    pub fn consecutive_failures(&self) -> u32 {
        self.breaker.consecutive_failures()
    }

    fn run_detect(
        &self,
        bgr: &[u8],
        width: usize,
        height: usize,
        ir: Option<(&[u8], usize, usize)>,
        conf: f32,
        label_mapping: &HashMap<String, String>,
    ) -> Result<Vec<Detection>> {
        let mut guard = self.state.lock();
        // 解构出互不重叠的字段借用：MutexGuard 的字段访问会借走整个 guard，
        // 那样就没法在借用预处理缓冲的同时可变借用 session。
        let SessionState {
            session,
            rgb_plane,
            ir_plane,
        } = &mut *guard;

        if self.is_rgbir {
            let Some((ir_buf, iw, ih)) = ir else {
                // 双光模型缺 IR 帧属于调用方配置问题（文件任务 IR 配对另行处理），
                // 不是会话故障，保持返回空结果而不是计入熔断。
                return Ok(Vec::new());
            };
            let (ratio, pad) = fill_plane(bgr, width, height, Norm::Rgb, rgb_plane);
            fill_plane(ir_buf, iw, ih, Norm::Ir, ir_plane);

            let rgb_view = ArrayView4::from_shape((1, 3, INPUT_SIZE, INPUT_SIZE), &rgb_plane[..])
                .context("RGBIR 可见光预处理形状错误")?;
            let ir_view = ArrayView4::from_shape((1, 3, INPUT_SIZE, INPUT_SIZE), &ir_plane[..])
                .context("RGBIR 红外预处理形状错误")?;
            let rgb_value = ort_backend::tensor_from_view(rgb_view.into_dyn())?;
            let ir_value = ort_backend::tensor_from_view(ir_view.into_dyn())?;
            let outputs = ort_backend::run_dual(session, rgb_value, ir_value)
                .context("RGBIR 双输入推理失败")?;
            return Ok(postprocess_query(
                &outputs,
                &self.output_names,
                width,
                height,
                ratio,
                pad,
                conf,
                &self.class_names,
                label_mapping,
            ));
        }

        let (ratio, pad) = fill_plane(bgr, width, height, Norm::Unit, rgb_plane);
        let view = ArrayView4::from_shape((1, 3, INPUT_SIZE, INPUT_SIZE), &rgb_plane[..])
            .context("预处理形状错误")?;
        let input_value = ort_backend::tensor_from_view(view.into_dyn())?;
        let outputs = ort_backend::run_single(session, input_value).context("单输入推理失败")?;

        // 单输入 query 头（MVLFireNet 等）输出 pred_boxes/pred_scores：归一化 cxcywh，
        // 与 RGBIR 双光模型同一套后处理；YOLO 密集头仍走 postprocess_yolo。
        if self.is_query_head {
            return Ok(postprocess_query(
                &outputs,
                &self.output_names,
                width,
                height,
                ratio,
                pad,
                conf,
                &self.class_names,
                label_mapping,
            ));
        }

        Ok(postprocess_yolo(
            &outputs,
            &self.output_names,
            width,
            height,
            ratio,
            pad,
            conf,
            &self.class_names,
            label_mapping,
        ))
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Norm {
    /// 单输入 YOLO：仅 /255
    Unit,
    /// RGBIR 可见光通道：ImageNet 均值方差
    Rgb,
    /// RGBIR 红外通道
    Ir,
}

fn padded_plane() -> Vec<f32> {
    vec![114.0 / 255.0; PLANE_LEN]
}

/// Letterbox + 归一化写入复用缓冲，返回缩放比与 padding 偏移。
///
/// padding 在缓冲创建时已预填，之后每帧只覆盖缩放区域；x/y 映射表把逐像素的
/// 浮点除法和 clamp 提到循环外，热路径只剩两次乘加。
fn fill_plane(
    bgr: &[u8],
    width: usize,
    height: usize,
    norm: Norm,
    plane: &mut Vec<f32>,
) -> (f32, (usize, usize)) {
    if plane.len() != PLANE_LEN {
        *plane = padded_plane();
    }
    let ratio = (INPUT_SIZE as f32 / height as f32).min(INPUT_SIZE as f32 / width as f32);
    let new_w = ((width as f32 * ratio) as usize).clamp(1, INPUT_SIZE);
    let new_h = ((height as f32 * ratio) as usize).clamp(1, INPUT_SIZE);
    let pad_w = (INPUT_SIZE - new_w) / 2;
    let pad_h = (INPUT_SIZE - new_h) / 2;

    let (mean, std) = match norm {
        Norm::Unit => ([0.0f32; 3], [1.0f32; 3]),
        Norm::Rgb => ([0.485f32, 0.456, 0.406], [0.229f32, 0.224, 0.225]),
        Norm::Ir => ([0.323f32, 0.323, 0.323], [0.1281f32, 0.1281, 0.1281]),
    };
    let apply_mean_std = norm != Norm::Unit;

    let mut xmap: Vec<(usize, usize, f32)> = Vec::with_capacity(new_w);
    for dx in 0..new_w {
        let sx = ((dx as f32 + 0.5) / ratio - 0.5)
            .max(0.0)
            .min((width - 1) as f32);
        let x0 = sx.floor() as usize;
        xmap.push((x0, (x0 + 1).min(width - 1), sx - x0 as f32));
    }

    for dy in 0..new_h {
        let sy = ((dy as f32 + 0.5) / ratio - 0.5)
            .max(0.0)
            .min((height - 1) as f32);
        let y0 = sy.floor() as usize;
        let y1 = (y0 + 1).min(height - 1);
        let wy = sy - y0 as f32;
        let row0 = y0 * width;
        let row1 = y1 * width;
        let plane_row = pad_h + dy;
        for (dx, &(x0, x1, wx)) in xmap.iter().enumerate() {
            let i00 = (row0 + x0) * 3;
            let i10 = (row0 + x1) * 3;
            let i01 = (row1 + x0) * 3;
            let i11 = (row1 + x1) * 3;
            let out = (pad_w + dx) + plane_row * INPUT_SIZE;
            for c in 0..3 {
                // 输入是 BGR，模型要 RGB
                let sc = 2 - c;
                let top = bgr[i00 + sc] as f32 * (1.0 - wx) + bgr[i10 + sc] as f32 * wx;
                let bottom = bgr[i01 + sc] as f32 * (1.0 - wx) + bgr[i11 + sc] as f32 * wx;
                let mut value = (top * (1.0 - wy) + bottom * wy) / 255.0;
                if apply_mean_std {
                    value = (value - mean[c]) / std[c];
                }
                plane[c * INPUT_SIZE * INPUT_SIZE + out] = value;
            }
        }
    }

    (ratio, (pad_w, pad_h))
}

#[allow(clippy::too_many_arguments)]
fn postprocess_yolo(
    outputs: &SessionOutputs<'_>,
    output_names: &[String],
    orig_w: usize,
    orig_h: usize,
    ratio: f32,
    pad: (usize, usize),
    conf_thresh: f32,
    class_names: &[String],
    label_mapping: &HashMap<String, String>,
) -> Vec<Detection> {
    let Some(view) = ort_backend::extract_output_f32(outputs, 0) else {
        return Vec::new();
    };
    let _ = output_names;

    let num_classes = class_names.len();
    let Some((rows, cols, transposed)) = matrix_shape(&view, num_classes) else {
        return Vec::new();
    };
    let mut scratch = Vec::new();
    let Some(slice) = view.as_slice() else {
        return Vec::new();
    };
    let data: &[f32] = if transposed {
        // [C, N] → [N, C]：分块转置，读顺序、写落在一个 64 行的缓存窗口内。
        scratch.resize(rows * cols, 0.0);
        blocked_transpose(slice, rows, cols, &mut scratch);
        &scratch
    } else {
        slice
    };

    let candidates = parse_yolo_candidates(data, rows, cols, conf_thresh, num_classes);
    let keep = nms(&candidates, 0.45);
    let (pad_x, pad_y) = (pad.0 as f32, pad.1 as f32);
    let mut detections = Vec::with_capacity(keep.len());
    for idx in keep {
        let (class_id, xyxy, conf) = candidates[idx];
        let bx1 = ((xyxy[0] - pad_x) / ratio).clamp(0.0, orig_w as f32) as i32;
        let by1 = ((xyxy[1] - pad_y) / ratio).clamp(0.0, orig_h as f32) as i32;
        let bx2 = ((xyxy[2] - pad_x) / ratio).clamp(0.0, orig_w as f32) as i32;
        let by2 = ((xyxy[3] - pad_y) / ratio).clamp(0.0, orig_h as f32) as i32;
        if bx2 <= bx1 || by2 <= by1 {
            continue;
        }
        detections.push(Detection {
            bbox: [bx1, by1, bx2, by2],
            confidence: conf,
            class_name: class_name_for(class_id, class_names, label_mapping),
            sources: Vec::new(),
        });
    }
    detections
}

/// 把模型输出归一成 `[N, C]` 语义，返回 `(rows, cols, 是否需要转置)`。
///
/// 关键：通道数由模型声明的类别数推断，而不是用 "较小的一维且 ≤100" 的经验阈值。
/// 类别数 >100 的模型（例如 102 类的火焰细分模型）通道数会超过 100，旧启发式会把它
/// 误判成已转置，导致坐标和类别全部错位且不报错。
fn matrix_shape(view: &ArrayViewD<f32>, num_classes: usize) -> Option<(usize, usize, bool)> {
    let shape = view.shape();
    let (a, b) = match shape.len() {
        3 => (shape[1], shape[2]),
        2 => (shape[0], shape[1]),
        _ => return None,
    };
    // 期望的“属性列数”候选：YOLOv8 4+nc、YOLOv5 5+nc、6 列旧格式。
    // 6 列旧格式只在它不与 4+nc / 5+nc 冲突时加入（例如 nc=2 时 4+nc 也是 6，
    // 必须优先当成 YOLOv8，否则坐标会被当成 x1,y1,x2,y2 解析）。
    let mut expected: Vec<usize> = Vec::new();
    if num_classes > 0 {
        expected.push(4 + num_classes);
        expected.push(5 + num_classes);
        if 4 + num_classes != 6 && 5 + num_classes != 6 {
            expected.push(6);
        }
    }
    let a_match = expected.contains(&a);
    let b_match = expected.contains(&b);
    if a_match && !b_match {
        return Some((b, a, true));
    }
    if b_match && !a_match {
        return Some((a, b, false));
    }
    if a_match && b_match {
        // 样本数恰好等于属性列数（通常只在极小输入下出现）：把较大的一维当样本数。
        return if a >= b {
            Some((a, b, false))
        } else {
            Some((b, a, true))
        };
    }
    // 无类别信息或都不匹配：安全回退，较小的一维当通道数。
    if a < b {
        Some((b, a, true))
    } else {
        Some((a, b, false))
    }
}

/// `src` 为 `[cols][rows]`（列优先语义），转置写入 `dst` 的 `[rows][cols]`。
fn blocked_transpose(src: &[f32], rows: usize, cols: usize, dst: &mut [f32]) {
    const BLOCK: usize = 64;
    let mut n0 = 0;
    while n0 < rows {
        let n1 = (n0 + BLOCK).min(rows);
        for c in 0..cols {
            let base = c * rows;
            for n in n0..n1 {
                dst[n * cols + c] = src[base + n];
            }
        }
        n0 = n1;
    }
}

/// 把 `[N, C]` 输出解析成候选框。
///
/// 支持三种布局：
/// - YOLOv5（`C = 5 + nc`）：`[cx,cy,w,h,objectness,cls...]`，score = objectness × 最大类别分数；
/// - 6 列旧格式（无法由类别数推断时）：`[x1,y1,x2,y2,conf,cls]`；
/// - YOLOv8 / 其它（`C = 4 + nc` 或未声明）：`[cx,cy,w,h,cls...]`，score = 最大类别分数。
fn parse_yolo_candidates(
    data: &[f32],
    rows: usize,
    cols: usize,
    conf_thresh: f32,
    num_classes: usize,
) -> Vec<(i32, [f32; 4], f32)> {
    let is_v5 = num_classes > 0 && cols == 5 + num_classes;
    let is_v8 = num_classes > 0 && cols == 4 + num_classes && !is_v5;
    // 只有类别数未知时才把 6 列当成旧格式；否则 nc=1 的 YOLOv5 会被误解析。
    let is_legacy_six = cols == 6 && !is_v5 && !is_v8;

    let mut candidates = Vec::new();
    for n in 0..rows {
        let row = &data[n * cols..(n + 1) * cols];
        if is_legacy_six {
            let conf = row[4];
            if !conf.is_finite() || conf < conf_thresh {
                continue;
            }
            candidates.push((row[5] as i32, [row[0], row[1], row[2], row[3]], conf));
            continue;
        }
        if is_v5 {
            let objectness = row[4];
            if !objectness.is_finite() || objectness < conf_thresh {
                continue;
            }
            let mut best = 0f32;
            let mut best_idx = 0usize;
            for (i, v) in row[5..5 + num_classes].iter().enumerate() {
                if *v > best {
                    best = *v;
                    best_idx = i;
                }
            }
            let score = objectness * best;
            if !score.is_finite() || score < conf_thresh {
                continue;
            }
            candidates.push((
                best_idx as i32,
                cxcywh_to_xyxy(row[0], row[1], row[2], row[3]),
                score,
            ));
            continue;
        }
        // YOLOv8 或未声明类别数：[cx,cy,w,h,cls...]
        let mut best = 0f32;
        let mut best_idx = 0usize;
        for (i, v) in row[4..].iter().enumerate() {
            if *v > best {
                best = *v;
                best_idx = i;
            }
        }
        if !best.is_finite() || best < conf_thresh {
            continue;
        }
        candidates.push((
            best_idx as i32,
            cxcywh_to_xyxy(row[0], row[1], row[2], row[3]),
            best,
        ));
    }
    candidates
}

fn cxcywh_to_xyxy(cx: f32, cy: f32, w: f32, h: f32) -> [f32; 4] {
    [cx - w / 2.0, cy - h / 2.0, cx + w / 2.0, cy + h / 2.0]
}

/// 判断输出头是否为 query 头（RT-DETR / FireRGBTNet 风格）。
fn looks_like_query_head(output_names: &[String]) -> bool {
    let has_boxes = output_names
        .iter()
        .any(|name| name.to_lowercase().contains("box"));
    let has_scores = output_names.iter().any(|name| {
        let lower = name.to_lowercase();
        lower.contains("score") || lower.contains("logit")
    });
    has_boxes && has_scores
}

#[allow(clippy::too_many_arguments)]
fn postprocess_query(
    outputs: &SessionOutputs<'_>,
    output_names: &[String],
    orig_w: usize,
    orig_h: usize,
    ratio: f32,
    pad: (usize, usize),
    conf_thresh: f32,
    class_names: &[String],
    label_mapping: &HashMap<String, String>,
) -> Vec<Detection> {
    let mut boxes_idx: Option<usize> = None;
    let mut scores_idx: Option<usize> = None;
    let mut ious_idx: Option<usize> = None;
    for (i, name) in output_names.iter().enumerate() {
        let lower = name.to_lowercase();
        if lower.contains("box") {
            boxes_idx = Some(i);
        } else if lower.contains("logit") || lower.contains("score") {
            scores_idx = Some(i);
        } else if lower.contains("iou") {
            ious_idx = Some(i);
        }
    }
    let (Some(bi), Some(si)) = (boxes_idx, scores_idx) else {
        return Vec::new();
    };
    let Some(boxes) = ort_backend::extract_output_f32(outputs, bi) else {
        return Vec::new();
    };
    let Some(scores) = ort_backend::extract_output_f32(outputs, si) else {
        return Vec::new();
    };
    let boxes = boxes.index_axis(Axis(0), 0).to_owned();
    let mut scores = scores.index_axis(Axis(0), 0).to_owned();

    if let Some(ii) = ious_idx {
        if let Some(ious) = ort_backend::extract_output_f32(outputs, ii) {
            let ious = ious.index_axis(Axis(0), 0).to_owned();
            for q in 0..scores.shape()[0].min(ious.shape()[0]) {
                let v = ious[[q, 0]];
                let sig = 1.0 / (1.0 + (-v).exp());
                for c in 0..scores.shape()[1] {
                    scores[[q, c]] *= sig;
                }
            }
        }
    }

    let (pad_w, pad_h) = (pad.0 as f32, pad.1 as f32);
    let mut detections = Vec::new();
    for q in 0..scores.shape()[0] {
        let mut best = 0f32;
        let mut best_idx = 0usize;
        for c in 0..scores.shape()[1] {
            if scores[[q, c]] > best {
                best = scores[[q, c]];
                best_idx = c;
            }
        }
        if best < conf_thresh {
            continue;
        }
        let cx = boxes[[q, 0]];
        let cy = boxes[[q, 1]];
        let bw = boxes[[q, 2]];
        let bh = boxes[[q, 3]];
        let x1 = (cx - bw / 2.0) * INPUT_SIZE as f32;
        let y1 = (cy - bh / 2.0) * INPUT_SIZE as f32;
        let x2 = (cx + bw / 2.0) * INPUT_SIZE as f32;
        let y2 = (cy + bh / 2.0) * INPUT_SIZE as f32;
        let bx1 = ((x1 - pad_w) / ratio).clamp(0.0, orig_w as f32) as i32;
        let by1 = ((y1 - pad_h) / ratio).clamp(0.0, orig_h as f32) as i32;
        let bx2 = ((x2 - pad_w) / ratio).clamp(0.0, orig_w as f32) as i32;
        let by2 = ((y2 - pad_h) / ratio).clamp(0.0, orig_h as f32) as i32;
        if bx2 <= bx1 || by2 <= by1 {
            continue;
        }
        detections.push(Detection {
            bbox: [bx1, by1, bx2, by2],
            confidence: best,
            // 与单光分支走同一套映射：先 label_config，再回落到模型的
            // class_names。只查 label_config 会让双光模型输出 "Class 0"，
            // 与融合里另一模型的 "smoke" 对不上，同一目标会被拆成两个框。
            class_name: class_name_for(best_idx as i32, class_names, label_mapping),
            sources: Vec::new(),
        });
    }
    detections
}

fn class_name_for(
    class_id: i32,
    class_names: &[String],
    label_mapping: &HashMap<String, String>,
) -> String {
    if let Some(name) = label_mapping.get(&class_id.to_string()) {
        return name.clone();
    }
    class_names
        .get(class_id as usize)
        .cloned()
        .unwrap_or_else(|| format!("Class {class_id}"))
}

/// 解析 ONNX 元数据里的类别定义。
///
/// 兼容三种历史写法：
/// - 对象：`{"0": "fire", "1": "smoke"}`（键可能是数字，也可能是类别名）；
/// - 数组：`["fire", "smoke"]`；
/// - 其他 JSON 类型：视为没有类别元数据。
///
/// 对象键必须按数值排序后再生成 `class_names`：`serde_json` 默认按字典序
/// 排列键，`"10"` 会排在 `"2"` 前面，直接取值会让类别索引整体错位。
fn parse_label_value(value: &serde_json::Value) -> Option<(Vec<String>, HashMap<String, String>)> {
    match value {
        serde_json::Value::Object(map) => {
            let label_map = map
                .iter()
                .map(|(key, value)| (key.clone(), value.as_str().unwrap_or_default().to_string()))
                .collect();
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_by_key(|key| key.parse::<i64>().unwrap_or(i64::MAX));
            let class_names = keys
                .iter()
                .map(|key| map[*key].as_str().unwrap_or_default().to_string())
                .collect();
            Some((class_names, label_map))
        }
        serde_json::Value::Array(items) => {
            let class_names: Vec<String> = items
                .iter()
                .map(|value| value.as_str().unwrap_or_default().to_string())
                .collect();
            let label_map = class_names
                .iter()
                .enumerate()
                .map(|(index, name)| (index.to_string(), name.clone()))
                .collect();
            Some((class_names, label_map))
        }
        _ => None,
    }
}

/// per-class 贪心 NMS。
///
/// 只抑制同类别框：火焰与烟雾天然重叠，类别无关 NMS 会把后出现的 smoke 框压掉。
/// 返回保留下来的候选下标（按置信度降序处理，同分按输入下标稳定排序）。
fn nms(candidates: &[(i32, [f32; 4], f32)], iou_threshold: f32) -> Vec<usize> {
    let mut order: Vec<usize> = (0..candidates.len()).collect();
    order.sort_by(|a, b| {
        candidates[*b]
            .2
            .partial_cmp(&candidates[*a].2)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.cmp(b))
    });
    let mut keep = Vec::new();
    let mut suppressed = vec![false; candidates.len()];
    for &idx in &order {
        if suppressed[idx] {
            continue;
        }
        keep.push(idx);
        let class_id = candidates[idx].0;
        let a = candidates[idx].1;
        for &other in &order {
            if suppressed[other] || other == idx {
                continue;
            }
            if candidates[other].0 != class_id {
                continue;
            }
            if iou(a, candidates[other].1) > iou_threshold {
                suppressed[other] = true;
            }
        }
    }
    keep
}

fn iou(a: [f32; 4], b: [f32; 4]) -> f32 {
    let x1 = a[0].max(b[0]);
    let y1 = a[1].max(b[1]);
    let x2 = a[2].min(b[2]);
    let y2 = a[3].min(b[3]);
    let inter = (x2 - x1).max(0.0) * (y2 - y1).max(0.0);
    let area_a = (a[2] - a[0]).max(0.0) * (a[3] - a[1]).max(0.0);
    let area_b = (b[2] - b[0]).max(0.0) * (b[3] - b[1]).max(0.0);
    let union = area_a + area_b - inter;
    if union <= 0.0 {
        0.0
    } else {
        inter / union
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matrix_shape_detects_yolov8_layout() {
        let data = vec![0f32; 84 * 8400];
        let view = ArrayViewD::from_shape(ndarray::IxDyn(&[1, 84, 8400]), &data).unwrap();
        let (rows, cols, transposed) = matrix_shape(&view, 80).unwrap();
        assert_eq!((rows, cols, transposed), (8400, 84, true));
    }

    #[test]
    fn matrix_shape_keeps_row_major_layout() {
        let data = vec![0f32; 8400 * 84];
        let view = ArrayViewD::from_shape(ndarray::IxDyn(&[1, 8400, 84]), &data).unwrap();
        let (rows, cols, transposed) = matrix_shape(&view, 80).unwrap();
        assert_eq!((rows, cols, transposed), (8400, 84, false));
    }

    /// 类别数 >100 时旧的 `a <= 100` 阈值会误判；改读类别数后两个方向都正确。
    #[test]
    fn matrix_shape_handles_more_than_100_classes() {
        let nc = 150usize;
        let cols = 4 + nc;
        let data = vec![0f32; cols * 5000];
        let transposed_view =
            ArrayViewD::from_shape(ndarray::IxDyn(&[1, cols, 5000]), &data).unwrap();
        assert_eq!(
            matrix_shape(&transposed_view, nc).unwrap(),
            (5000, cols, true)
        );
        let row_major_view =
            ArrayViewD::from_shape(ndarray::IxDyn(&[1, 5000, cols]), &data).unwrap();
        assert_eq!(
            matrix_shape(&row_major_view, nc).unwrap(),
            (5000, cols, false)
        );
    }

    /// 没有类别元数据时保留安全回退：较小的一维视为通道数。
    #[test]
    fn matrix_shape_falls_back_without_class_info() {
        let data = vec![0f32; 84 * 8400];
        let view = ArrayViewD::from_shape(ndarray::IxDyn(&[1, 84, 8400]), &data).unwrap();
        assert_eq!(matrix_shape(&view, 0).unwrap(), (8400, 84, true));
        let view = ArrayViewD::from_shape(ndarray::IxDyn(&[1, 8400, 84]), &data).unwrap();
        assert_eq!(matrix_shape(&view, 0).unwrap(), (8400, 84, false));
    }

    #[test]
    fn blocked_transpose_matches_naive() {
        let rows = 5usize;
        let cols = 3usize;
        let src: Vec<f32> = (0..(rows * cols)).map(|v| v as f32).collect();
        let mut dst = vec![0f32; rows * cols];
        blocked_transpose(&src, rows, cols, &mut dst);
        for n in 0..rows {
            for c in 0..cols {
                assert_eq!(dst[n * cols + c], src[c * rows + n]);
            }
        }
    }

    #[test]
    fn fill_plane_letterboxes_and_normalizes() {
        let width = 1280usize;
        let height = 720usize;
        let mut src = vec![0u8; width * height * 3];
        for px in src.iter_mut() {
            *px = 255;
        }
        let mut plane = padded_plane();
        let (ratio, pad) = fill_plane(&src, width, height, Norm::Unit, &mut plane);
        assert!((ratio - 0.5).abs() < 1e-6);
        assert_eq!(pad, (0, 140));
        // padding 区域保持 114/255
        assert!((plane[0] - 114.0 / 255.0).abs() < 1e-6);
        // 图像区域为白（1.0）
        let inner = 140 * INPUT_SIZE + 10;
        assert!((plane[inner] - 1.0).abs() < 1e-6);
        // 第二帧不会把 padding 冲掉
        let (_, pad2) = fill_plane(&src, width, height, Norm::Unit, &mut plane);
        assert_eq!(pad2, (0, 140));
        assert!((plane[0] - 114.0 / 255.0).abs() < 1e-6);
    }

    /// 火与烟是不同类别，同一位置的框都必须保留。
    #[test]
    fn nms_keeps_overlapping_different_classes() {
        let candidates = vec![
            (0i32, [0f32, 0.0, 100.0, 100.0], 0.9f32),
            (1i32, [0f32, 0.0, 100.0, 100.0], 0.8f32),
        ];
        assert_eq!(nms(&candidates, 0.45).len(), 2);
    }

    #[test]
    fn nms_suppresses_same_class_overlap() {
        let candidates = vec![
            (0i32, [0f32, 0.0, 100.0, 100.0], 0.9f32),
            (0i32, [2f32, 2.0, 102.0, 102.0], 0.8f32),
        ];
        assert_eq!(nms(&candidates, 0.45), vec![0]);
    }

    #[test]
    fn yolo_v8_candidates_use_class_scores() {
        // 4 + nc = 6，nc = 2：行 = [cx,cy,w,h,cls0,cls1]
        let data = vec![100.0, 100.0, 20.0, 20.0, 0.1, 0.9];
        let candidates = parse_yolo_candidates(&data, 1, 6, 0.5, 2);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].0, 1);
        assert_eq!(candidates[0].2, 0.9);
        assert_eq!(candidates[0].1, [90.0, 90.0, 110.0, 110.0]);
    }

    #[test]
    fn yolo_v5_candidates_multiply_objectness() {
        // 5 + nc = 6，nc = 1：行 = [cx,cy,w,h,objectness,cls0]
        let data = vec![100.0, 100.0, 20.0, 20.0, 0.8, 0.9];
        let candidates = parse_yolo_candidates(&data, 1, 6, 0.5, 1);
        assert_eq!(candidates.len(), 1);
        assert!((candidates[0].2 - 0.72).abs() < 1e-6);
        assert_eq!(candidates[0].0, 0);
        assert_eq!(candidates[0].1, [90.0, 90.0, 110.0, 110.0]);
    }

    #[test]
    fn legacy_six_column_without_class_info() {
        let data = vec![10.0, 20.0, 30.0, 40.0, 0.7, 3.0];
        let candidates = parse_yolo_candidates(&data, 1, 6, 0.5, 0);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].0, 3);
        assert_eq!(candidates[0].1, [10.0, 20.0, 30.0, 40.0]);
    }

    /// 旧实现的等价写法，仅用于量化对比（不要在业务代码里使用）。
    fn legacy_fill_plane(bgr: &[u8], width: usize, height: usize, plane: &mut Vec<f32>) {
        *plane = vec![0f32; PLANE_LEN];
        for px in plane.iter_mut() {
            *px = 114.0 / 255.0;
        }
        let ratio = (INPUT_SIZE as f32 / height as f32).min(INPUT_SIZE as f32 / width as f32);
        let new_w = ((width as f32 * ratio) as usize).clamp(1, INPUT_SIZE);
        let new_h = ((height as f32 * ratio) as usize).clamp(1, INPUT_SIZE);
        let pad_w = (INPUT_SIZE - new_w) / 2;
        let pad_h = (INPUT_SIZE - new_h) / 2;
        for dy in 0..new_h {
            let sy = ((dy as f32 + 0.5) / ratio - 0.5)
                .max(0.0)
                .min((height - 1) as f32);
            let y0 = sy.floor() as usize;
            let y1 = (y0 + 1).min(height - 1);
            let wy = sy - y0 as f32;
            for dx in 0..new_w {
                let sx = ((dx as f32 + 0.5) / ratio - 0.5)
                    .max(0.0)
                    .min((width - 1) as f32);
                let x0 = sx.floor() as usize;
                let x1 = (x0 + 1).min(width - 1);
                let wx = sx - x0 as f32;
                let idx00 = (y0 * width + x0) * 3;
                let idx10 = (y0 * width + x1) * 3;
                let idx01 = (y1 * width + x0) * 3;
                let idx11 = (y1 * width + x1) * 3;
                let px = pad_h + dy;
                let py = pad_w + dx;
                for c in 0..3 {
                    let bgr_c = 2 - c;
                    let top =
                        bgr[idx00 + bgr_c] as f32 * (1.0 - wx) + bgr[idx10 + bgr_c] as f32 * wx;
                    let bottom =
                        bgr[idx01 + bgr_c] as f32 * (1.0 - wx) + bgr[idx11 + bgr_c] as f32 * wx;
                    plane[c * INPUT_SIZE * INPUT_SIZE + px * INPUT_SIZE + py] =
                        (top * (1.0 - wy) + bottom * wy) / 255.0;
                }
            }
        }
    }

    /// `cargo test --release bench_ -- --nocapture` 查看量化对比。
    #[test]
    fn bench_preprocess_and_postprocess() {
        let (width, height) = (1280usize, 720usize);
        let src = vec![97u8; width * height * 3];
        let rounds = 100;

        let mut plane = padded_plane();
        let start = std::time::Instant::now();
        for _ in 0..rounds {
            fill_plane(&src, width, height, Norm::Unit, &mut plane);
        }
        let new_ms = start.elapsed().as_secs_f64() * 1000.0 / rounds as f64;

        let start = std::time::Instant::now();
        for _ in 0..rounds {
            legacy_fill_plane(&src, width, height, &mut plane);
        }
        let old_ms = start.elapsed().as_secs_f64() * 1000.0 / rounds as f64;

        let data = vec![0.5f32; 84 * 8400];
        let view = ArrayViewD::from_shape(ndarray::IxDyn(&[1, 84, 8400]), &data).unwrap();
        let (rows, cols, _) = matrix_shape(&view, 80).unwrap();
        let mut scratch = vec![0f32; rows * cols];
        let start = std::time::Instant::now();
        for _ in 0..rounds {
            blocked_transpose(data.as_slice(), rows, cols, &mut scratch);
        }
        let new_t = start.elapsed().as_secs_f64() * 1000.0 / rounds as f64;

        let start = std::time::Instant::now();
        for _ in 0..rounds {
            let mut raw = Vec::with_capacity(rows * cols);
            for n in 0..rows {
                for c in 0..cols {
                    raw.push(view[[0, c, n]]);
                }
            }
            assert_eq!(raw.len(), rows * cols);
        }
        let old_t = start.elapsed().as_secs_f64() * 1000.0 / rounds as f64;

        println!("预处理(1280x720): 旧 {old_ms:.2}ms → 新 {new_ms:.2}ms");
        println!("后处理转置(84x8400): 旧 {old_t:.2}ms → 新 {new_t:.2}ms");
        assert!(new_ms < 50.0 && new_t < 50.0);
    }

    #[test]
    fn parse_label_metadata_sorts_numeric_object_keys() {
        // serde_json 默认按字典序排列：如果直接取键，"10" 会排在 "2" 前面。
        let value = serde_json::json!({"10": "ten", "2": "two", "0": "zero"});
        let (names, map) = parse_label_value(&value).expect("对象元数据应可解析");
        assert_eq!(names, vec!["zero", "two", "ten"]);
        assert_eq!(map.get("10").map(String::as_str), Some("ten"));
    }

    #[test]
    fn parse_label_metadata_accepts_array_and_rejects_scalars() {
        let (names, map) =
            parse_label_value(&serde_json::json!(["fire", "smoke"])).expect("数组元数据");
        assert_eq!(names, vec!["fire", "smoke"]);
        assert_eq!(map.get("1").map(String::as_str), Some("smoke"));
        assert!(parse_label_value(&serde_json::json!("fire")).is_none());
    }

    #[test]
    fn class_name_prefers_label_mapping_over_metadata_names() {
        let names = vec!["fire".to_string(), "smoke".to_string()];
        let mut mapping = HashMap::new();
        mapping.insert("0".to_string(), "火焰".to_string());
        // 标签映射优先：与 test_detector.py 的 label_mapping_isolation 等价。
        assert_eq!(class_name_for(0, &names, &mapping), "火焰");
        assert_eq!(class_name_for(1, &names, &mapping), "smoke");
        assert_eq!(class_name_for(5, &names, &mapping), "Class 5");
    }

    #[test]
    fn label_mappings_are_isolated_between_calls() {
        let names = vec!["a".to_string()];
        let mut first = HashMap::new();
        first.insert("0".to_string(), "rgb-fire".to_string());
        let mut second = HashMap::new();
        second.insert("0".to_string(), "ir-smoke".to_string());
        assert_eq!(class_name_for(0, &names, &first), "rgb-fire");
        assert_eq!(class_name_for(0, &names, &second), "ir-smoke");
        assert_eq!(class_name_for(0, &names, &HashMap::new()), "a");
    }
}
