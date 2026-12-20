//! 文件任务（图片 / 视频）：解码 → 推理 → 标注 → 结果落盘。

use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::{json, Value};

use crate::engine::stream::ModelPlan;
use crate::engine::{summarize_sources, DetectionInsert, Engine, RecordJob};
use fg_domain::time::now_epoch_ms;
use fg_domain::{BackendKind, Detection, Provenance};
use fg_infer::breaker::BreakerState;
use fg_infer::fusion::{FusionEngine, ModelDetection};
use fg_infer::registration::{parse_env_homography, Homography};
use fg_media::annotate::{draw_detections, AnnotationBox};
use fg_media::ffmpeg::{bitrate_arg, resolve_hls_encoder, target_bitrate};
use uuid::Uuid;

/// 文件任务的溯源信息：模型列表来自 `build_plans`，无跟踪事件。
struct FileProvenance {
    model_id: String,
    model_version: String,
    modality: &'static str,
    backend: &'static str,
    output_kind: &'static str,
}

impl FileProvenance {
    fn from_plans(plans: &[ModelPlan]) -> Self {
        let ids: Vec<&str> = plans
            .iter()
            .map(|plan| plan.model_id.trim())
            .filter(|id| !id.is_empty())
            .collect();
        let joined = ids.join(",");
        let modality = if plans.iter().any(|plan| plan.is_rgbir) {
            "rgbir"
        } else {
            "rgb"
        };
        Self {
            model_id: joined,
            model_version: env!("CARGO_PKG_VERSION").to_string(),
            modality,
            backend: "in_process",
            output_kind: "bbox",
        }
    }
}

/// 把文件任务的检测结果写入 `detection_records`，与流任务共用同一套溯源列。
fn enqueue_detections(
    engine: &Arc<Engine>,
    task_id: &str,
    provenance: &FileProvenance,
    detections: &[Detection],
    media_pts_ms: i64,
) {
    if detections.is_empty() {
        return;
    }
    let abs_ms = now_epoch_ms();
    let rows: Vec<DetectionInsert> = detections
        .iter()
        .map(|detection| {
            // 逐模型溯源优先；没有来源时回落到任务级溯源列。
            let (model_id, model_version, modality, backend) =
                summarize_sources(&detection.sources).unwrap_or_else(|| {
                    (
                        provenance.model_id.clone(),
                        provenance.model_version.clone(),
                        provenance.modality.to_string(),
                        provenance.backend.to_string(),
                    )
                });
            DetectionInsert {
                task_id: task_id.to_string(),
                id: Uuid::new_v4().to_string(),
                class_name: detection.class_name.clone(),
                confidence: detection.confidence,
                bbox_json: serde_json::to_string(&detection.bbox).unwrap_or_else(|_| "[]".into()),
                detected_at: abs_ms,
                abs_ms,
                media_pts_ms,
                model_id,
                model_version,
                modality,
                backend,
                output_kind: provenance.output_kind.to_string(),
            }
        })
        .collect();
    engine.enqueue_records(RecordJob::Detections(rows));
}

/// 解析双光配准矩阵（IR → RGB 主路），与流任务同一套配置口径：
/// `homography` / `ir_homography` 字段或环境变量 `IR_HOMOGRAPHY`。恒等矩阵视同未配准。
fn resolve_registration(config: &serde_json::Value) -> Option<Homography> {
    let forward = std::env::var("IR_HOMOGRAPHY")
        .ok()
        .and_then(|raw| parse_env_homography(&raw))
        .or_else(|| config.get("homography").and_then(Homography::from_json))
        .or_else(|| config.get("ir_homography").and_then(Homography::from_json))?;
    if forward.is_identity() {
        return None;
    }
    Some(forward)
}

/// 融合参数必须来自任务配置；图片/视频/流三条链路共用同一来源。
fn fusion_params(engine: &Engine, plans: &[ModelPlan]) -> (f32, f32) {
    let iou = plans.first().map(|p| p.fusion_iou).unwrap_or(0.55);
    let threshold = plans
        .first()
        .map(|p| p.threshold)
        .unwrap_or(engine.cfg.default_threshold as f32);
    (iou, threshold)
}

const IMAGE_EXTS: [&str; 6] = ["jpg", "jpeg", "png", "bmp", "webp", "tif"];
const VIDEO_EXTS: [&str; 5] = ["mp4", "avi", "mov", "mkv", "flv"];

/// 数据库 `results.detections` 的索引格式：真正的帧检测数组已按源文件拆到 sidecar。
const DETECTIONS_INDEX_FORMAT: &str = "detections-files-v1";

/// 一个源文件对应的检测结果 sidecar：原输出文件名 + 分片文件名。
struct SidecarEntry {
    name: String,
    file: String,
}

/// 文件任务线程的产出：(sidecar 索引条目, 源分辨率, 是否被取消)。
type FileRunOutput = (Vec<SidecarEntry>, Option<(i64, i64)>, bool);
/// 文件任务输出帧率上限：高于 30fps 的源没有额外价值，只会翻倍解码/编码开销。
const MAX_OUTPUT_FPS: f64 = 30.0;

/// 某个模型是否需要双光（RGB + IR）输入。
fn plan_requires_dual_input(plan: &ModelPlan) -> bool {
    if plan.is_rgbir {
        return true;
    }
    let has_rgb = plan
        .input_types
        .iter()
        .any(|t| t.eq_ignore_ascii_case("rgb"));
    let has_ir = plan
        .input_types
        .iter()
        .any(|t| t.eq_ignore_ascii_case("ir"));
    (has_rgb && has_ir) || plan.input_types.len() == 2
}

/// 是否存在双光模型（需要 RGB 与 IR 成对输入）。
fn has_dual_input_plan(plans: &[ModelPlan]) -> bool {
    plans.iter().any(plan_requires_dual_input)
}

/// 连续推理失败达到熔断阈值后，单帧失败必须升级为任务终止，
/// 否则任务会一直显示"运行中"却零检测。
fn inference_breaker_tripped(state: BreakerState) -> bool {
    matches!(state, BreakerState::Unhealthy)
}

/// sidecar 文件名只保留文件系统安全字符，并去掉首尾点，避免 `.` / `..` 之类路径。
fn sanitize_filename(name: &str) -> String {
    // 纯点/空白名（"."、".."、"..."）先直接兜底，避免消点后变成一串下划线。
    if name.chars().all(|c| c == '.' || c.is_whitespace()) {
        return "result".to_string();
    }
    let mut safe: String = name
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    // 读取端（fg-server）拒绝包含 ".." 的 sidecar 名，这里提前消掉连续点。
    while safe.contains("..") {
        safe = safe.replace("..", "__");
    }
    let trimmed = safe.trim().trim_matches('.');
    if trimmed.is_empty() {
        "result".to_string()
    } else {
        trimmed.to_string()
    }
}

/// 增量写入单个源文件的帧检测数组：内存里只保留当前批次，长视频不再堆积数十 MB。
struct DetectionSidecar {
    path: PathBuf,
    file_name: String,
    writer: BufWriter<File>,
    count: usize,
    finished: bool,
}

impl DetectionSidecar {
    fn create(result_dir: &Path, name: &str) -> Result<Self> {
        let file_name = format!("detections_{}.json", sanitize_filename(name));
        let path = result_dir.join(&file_name);
        let mut writer = BufWriter::new(
            File::create(&path)
                .with_context(|| format!("创建检测结果文件失败 {}", path.display()))?,
        );
        writer.write_all(b"[")?;
        Ok(Self {
            path,
            file_name,
            writer,
            count: 0,
            finished: false,
        })
    }

    fn file_name(&self) -> &str {
        &self.file_name
    }

    /// 逐条追加并处理逗号，保证中途取消时文件仍是一个可丢弃的合法前缀。
    fn append(&mut self, value: &Value) -> Result<()> {
        if self.count > 0 {
            self.writer.write_all(b",")?;
        }
        serde_json::to_writer(&mut self.writer, value)?;
        self.count += 1;
        Ok(())
    }

    fn finish(mut self) -> Result<()> {
        self.writer.write_all(b"]")?;
        self.writer.flush()?;
        self.finished = true;
        Ok(())
    }
}

impl Drop for DetectionSidecar {
    fn drop(&mut self) {
        // 中途取消/失败时文件只有半截数组，留着会让读取端解析失败。
        if !self.finished {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn build_detection_index(entries: &[SidecarEntry]) -> Value {
    json!({
        "format": DETECTIONS_INDEX_FORMAT,
        "files": entries
            .iter()
            .map(|e| json!({ "name": e.name, "file": e.file }))
            .collect::<Vec<_>>(),
    })
}

/// 任务失败时清掉已写出的 sidecar，避免残留半成品文件。
fn cleanup_sidecars(result_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(result_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("detections_") && name.ends_with(".json") {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// 删除一次运行的结果目录与结果行（停止/删除时回退用）。
pub async fn discard_result(engine: &Engine, user_id: &str, task_id: &str) {
    let dir = engine.cfg.results_dir.join(user_id).join(task_id);
    if dir.exists() {
        if let Err(err) = std::fs::remove_dir_all(&dir) {
            tracing::warn!("[FileTask] 清理结果目录失败 {}: {err}", dir.display());
        }
    }
    let _ = fg_store::repo::RecordRepository::from_database(engine.pool.clone())
        .delete_result(task_id)
        .await;
}

pub async fn run_file_task(
    engine: Arc<Engine>,
    task_id: String,
    plans: Vec<ModelPlan>,
    cancel: Arc<AtomicBool>,
) -> Result<()> {
    let row = fg_store::repo::TaskRepository::from_database(engine.pool.clone())
        .find(&task_id)
        .await?
        .context("任务不存在")?;

    let source = PathBuf::from(&row.source_path);
    let result_dir = engine.cfg.results_dir.join(&row.user_id).join(&task_id);
    std::fs::create_dir_all(&result_dir)?;
    let task_config: serde_json::Value =
        serde_json::from_str(&row.detection_config).unwrap_or(serde_json::Value::Null);
    let registration = resolve_registration(&task_config);

    // 输入目录：双光/单光 RGB 文件在 `rgb/`，纯 IR 单模态文件在 `ir/`；
    // 创建任务时 `rgb/` 目录总会被建出来（可能为空），所以必须按“有文件的目录”选，
    // 不能只看目录是否存在，否则纯 IR 任务会读到空的 rgb 目录。
    let is_image = row.task_type == "image";
    let exts: &[&str] = if is_image { &IMAGE_EXTS } else { &VIDEO_EXTS };
    let dual_files = has_dual_input_plan(&plans);
    let mut files = if source.join("rgb").is_dir() {
        list_files(&source.join("rgb"), exts)
    } else {
        Vec::new()
    };
    let ir_files = if source.join("ir").is_dir() {
        list_files(&source.join("ir"), exts)
    } else {
        Vec::new()
    };
    if !dual_files && files.is_empty() && !ir_files.is_empty() {
        files = ir_files.clone();
    }
    if files.is_empty() && !dual_files {
        files = list_files(&source, exts);
    }

    if files.is_empty() {
        anyhow::bail!("未找到可处理的媒体文件");
    }
    // 双光模型必须有成对的 IR 素材；缺 IR 时明确失败，避免任务"完成"但零检测。
    if dual_files && ir_files.len() != files.len() {
        anyhow::bail!(
            "双光模型需要 RGB 与 IR 成对文件（RGB {} 个，IR {} 个）",
            files.len(),
            ir_files.len()
        );
    }

    // 排队阶段就被停止：不留空目录，也不改任务状态。
    if cancel.load(Ordering::Relaxed) {
        discard_result(&engine, &row.user_id, &task_id).await;
        return Ok(());
    }

    let (engine2, task_id2) = (engine.clone(), task_id.clone());
    let result_dir2 = result_dir.clone();
    let cancel2 = cancel.clone();
    let provenance = FileProvenance::from_plans(&plans);
    let handle = tokio::task::spawn_blocking(move || -> Result<FileRunOutput> {
        let mut entries: Vec<SidecarEntry> = Vec::new();
        let mut resolution = None;
        let total = files.len().max(1);
        for (index, file) in files.iter().enumerate() {
            if cancel2.load(Ordering::Relaxed) {
                return Ok((entries, resolution, true));
            }
            let base_progress = (index as f64 / total as f64 * 100.0) as i64;
            let ir_pair = if dual_files {
                ir_files.get(index).map(|p| p.as_path())
            } else {
                None
            };
            if is_image {
                let entry = process_image(
                    &engine2,
                    &task_id2,
                    &plans,
                    &provenance,
                    file,
                    ir_pair,
                    registration.as_ref(),
                    &result_dir2,
                )?;
                entries.push(entry);
                report(&engine2, &task_id2, base_progress.max(1));
            } else {
                match process_video(
                    &engine2,
                    &task_id2,
                    &plans,
                    &provenance,
                    file,
                    ir_pair,
                    registration.as_ref(),
                    &result_dir2,
                    base_progress,
                    &cancel2,
                )? {
                    VideoOutcome::Cancelled => return Ok((entries, resolution, true)),
                    VideoOutcome::Done {
                        entry,
                        resolution: res,
                    } => {
                        resolution = Some(res);
                        entries.push(entry);
                    }
                }
            }
        }
        Ok((entries, resolution, false))
    })
    .await
    .context("文件任务线程异常");

    let (entries, resolution, cancelled) = match handle {
        Ok(Ok(output)) => output,
        Ok(Err(err)) => {
            cleanup_sidecars(&result_dir);
            return Err(err);
        }
        Err(err) => {
            cleanup_sidecars(&result_dir);
            return Err(err);
        }
    };
    if cancelled || cancel.load(Ordering::Relaxed) {
        discard_result(&engine, &row.user_id, &task_id).await;
        return Ok(());
    }

    // DB 只存索引（源文件 → sidecar），避免长视频把数十 MB 数组塞进单行。
    let detections_json = serde_json::to_string(&build_detection_index(&entries))?;
    let now = now_epoch_ms();

    fg_store::repo::RecordRepository::from_database(engine.pool.clone())
        .save_result(
            &task_id,
            &result_dir.to_string_lossy(),
            &detections_json,
            now,
        )
        .await?;

    // 写结果与置完成之间可能被停止：用状态守卫判断，0 行说明已被 pause 回退。
    let affected = fg_store::repo::TaskRepository::from_database(engine.pool.clone())
        .mark_file_completed(&task_id, now, resolution)
        .await?;

    if affected == 0 {
        discard_result(&engine, &row.user_id, &task_id).await;
        return Ok(());
    }

    // 结果文件也生成证据清单（无媒体时间轴，pts 统一 0/0）；失败只告警，
    // 不影响任务完成状态——下载导出时还会再生成一次。
    match crate::engine::write_file_evidence_manifest(&result_dir, &task_id, &row.session_id) {
        Ok(manifest) => tracing::info!(
            "[Evidence] task={task_id} 结果清单已生成：{} 个文件，chain_root={}",
            manifest.segments.len(),
            manifest.chain_root
        ),
        Err(err) => tracing::warn!("[Evidence] task={task_id} 生成结果清单失败: {err:#}"),
    }

    engine.broadcast_status(&task_id, "completed", "");
    Ok(())
}

fn report(engine: &Arc<Engine>, task_id: &str, progress: i64) {
    let pool = engine.pool.clone();
    let task_id = task_id.to_string();
    let now = now_epoch_ms();
    engine.tokio.spawn(async move {
        // 停止后 pause 已把状态改回 pending，这里不能再把进度写回去。
        let _ = fg_store::repo::TaskRepository::from_database(pool)
            .update_file_progress(&task_id, progress, now)
            .await;
    });
}

fn list_files(dir: &Path, exts: &[&str]) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| {
                    p.is_file()
                        && p.extension()
                            .and_then(|e| e.to_str())
                            .map(|e| exts.contains(&e.to_ascii_lowercase().as_str()))
                            .unwrap_or(false)
                })
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    files
}

/// 读取图片（含 EXIF 方向）并转换成 BGR 平面。
fn decode_image_bgr(file: &Path) -> Result<(Vec<u8>, usize, usize)> {
    use image::ImageDecoder;
    let reader = image::ImageReader::open(file)
        .with_context(|| format!("无法打开图片 {}", file.display()))?
        .with_guessed_format()
        .with_context(|| format!("无法识别图片格式 {}", file.display()))?;
    let mut decoder = reader
        .into_decoder()
        .with_context(|| format!("无法解码图片 {}", file.display()))?;
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut img = image::DynamicImage::from_decoder(decoder)
        .with_context(|| format!("无法解码图片 {}", file.display()))?;
    img.apply_orientation(orientation);
    let rgb = img.to_rgb8();
    let (w, h) = (rgb.width() as usize, rgb.height() as usize);
    let mut bgr = vec![0u8; w * h * 3];
    for (i, px) in rgb.pixels().enumerate() {
        bgr[i * 3] = px[2];
        bgr[i * 3 + 1] = px[1];
        bgr[i * 3 + 2] = px[0];
    }
    Ok((bgr, w, h))
}

#[allow(clippy::too_many_arguments)]
fn process_image(
    engine: &Arc<Engine>,
    task_id: &str,
    plans: &[ModelPlan],
    provenance: &FileProvenance,
    file: &Path,
    ir_file: Option<&Path>,
    registration: Option<&Homography>,
    result_dir: &Path,
) -> Result<SidecarEntry> {
    // 手机照片常带 EXIF 方向：先按方向旋转，再做检测/标注，否则结果会躺着。
    use image::ImageDecoder;
    let reader = image::ImageReader::open(file)
        .with_context(|| format!("无法打开图片 {}", file.display()))?
        .with_guessed_format()
        .with_context(|| format!("无法识别图片格式 {}", file.display()))?;
    let mut decoder = reader
        .into_decoder()
        .with_context(|| format!("无法解码图片 {}", file.display()))?;
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut img = image::DynamicImage::from_decoder(decoder)
        .with_context(|| format!("无法解码图片 {}", file.display()))?;
    img.apply_orientation(orientation);
    let rgb = img.to_rgb8();
    let (w, h) = (rgb.width() as usize, rgb.height() as usize);
    let mut bgr = vec![0u8; w * h * 3];
    for (i, px) in rgb.pixels().enumerate() {
        bgr[i * 3] = px[2];
        bgr[i * 3 + 1] = px[1];
        bgr[i * 3 + 2] = px[0];
    }

    // 双光任务的 IR 素材：读成与会话相同的 BGR 平面并检查分辨率一致。
    let mut ir_bgr: Option<(Vec<u8>, usize, usize)> = None;
    if let Some(ir_path) = ir_file {
        let (buf, iw, ih) = decode_image_bgr(ir_path)?;
        if iw != w || ih != h {
            anyhow::bail!("双光图片分辨率不一致：RGB {}x{}，IR {}x{}", w, h, iw, ih);
        }
        ir_bgr = Some((buf, iw, ih));
    }

    // 双光空间配准：与流任务一致，IR 先 warp 到 RGB 主路坐标系再交给模型。
    let aligned_ir: Option<(Vec<u8>, usize, usize)> = match (&ir_bgr, registration) {
        (Some((buf, iw, ih)), Some(reg)) => Some((reg.warp_bgr(buf, *iw, *ih), *iw, *ih)),
        _ => None,
    };
    let (fusion_iou, fusion_threshold) = fusion_params(engine, plans);
    let mut fusion = FusionEngine::new(fusion_iou, fusion_threshold);
    let detect_started = Instant::now();
    let ir_arg = aligned_ir
        .as_ref()
        .map(|(b, iw, ih)| (b.as_slice(), *iw, *ih))
        .or_else(|| ir_bgr.as_ref().map(|(b, iw, ih)| (b.as_slice(), *iw, *ih)));
    let detections = detect_frame(engine, &mut fusion, plans, &bgr, w, h, ir_arg)?;
    crate::metrics::observe_detection(
        detections.len(),
        detect_started.elapsed().as_millis() as u64,
    );
    let annotations: Vec<AnnotationBox> = detections.iter().map(AnnotationBox::from).collect();
    draw_detections(&mut bgr, w, h, &annotations);
    enqueue_detections(engine, task_id, provenance, &detections, 0);

    let mut out = image::RgbImage::new(w as u32, h as u32);
    for (i, px) in out.pixels_mut().enumerate() {
        *px = image::Rgb([bgr[i * 3 + 2], bgr[i * 3 + 1], bgr[i * 3]]);
    }
    let stem = file
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("result");
    let out_path = result_dir.join(format!("annotated_{stem}.jpg"));
    out.save(&out_path)
        .with_context(|| format!("保存结果失败 {}", out_path.display()))?;

    // 双光结果：IR 画面也另存一份标注图，方便与 RGB 对照（失败不影响主结果）。
    if let Some((mut ir_buf, iw, ih)) = ir_bgr {
        draw_detections(&mut ir_buf, iw, ih, &annotations);
        let mut ir_img = image::RgbImage::new(iw as u32, ih as u32);
        for (i, px) in ir_img.pixels_mut().enumerate() {
            *px = image::Rgb([ir_buf[i * 3 + 2], ir_buf[i * 3 + 1], ir_buf[i * 3]]);
        }
        let _ = ir_img.save(result_dir.join(format!("ir_annotated_{stem}.jpg")));
    }

    let filename = out_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_string();

    // 图片数组很小，但与视频共用同一份 sidecar 契约，读取端无需分支。
    let mut sidecar = DetectionSidecar::create(result_dir, &filename)?;
    for d in &detections {
        sidecar.append(&json!({
            "box": d.bbox.to_vec(),
            "confidence": d.confidence,
            "class": d.class_name,
            "class_name": d.class_name,
            "filename": filename,
        }))?;
    }
    let file_name = sidecar.file_name().to_string();
    sidecar.finish()?;

    Ok(SidecarEntry {
        name: filename,
        file: file_name,
    })
}

enum VideoOutcome {
    Done {
        entry: SidecarEntry,
        resolution: (i64, i64),
    },
    Cancelled,
}

/// 按当前硬件编码器探测结果构造标注视频编码命令（与流任务共用编码器选择）。
#[allow(clippy::too_many_arguments)]
fn build_video_encoder(
    ffmpeg: &Path,
    fps_arg: &str,
    w: usize,
    h: usize,
    out_path: &Path,
    file: &Path,
    encoder_name: &str,
    is_hw: bool,
    bitrate: &str,
) -> Result<std::process::Child> {
    let mut encoder = Command::new(ffmpeg);
    encoder.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-f",
        "rawvideo",
        "-pix_fmt",
        "bgr24",
        "-s",
        &format!("{w}x{h}"),
        "-r",
        fps_arg,
        "-i",
        "pipe:0",
        // 第二路输入只取音频：标注后的视频保留原始声音，避免输出成无声 mp4。
        "-i",
        &file.to_string_lossy(),
    ]);
    if is_hw && encoder_name.contains("nvenc") {
        encoder.args([
            "-c:v",
            encoder_name,
            "-preset",
            "p4",
            "-tune",
            "hq",
            "-rc",
            "vbr",
            "-cq",
            "23",
            "-b:v",
            bitrate,
            "-maxrate",
            bitrate,
            "-bufsize",
            bitrate,
            "-pix_fmt",
            "nv12",
            "-bf",
            "0",
        ]);
    } else if is_hw && encoder_name.contains("qsv") {
        encoder.args([
            "-c:v",
            encoder_name,
            "-preset",
            "medium",
            "-b:v",
            bitrate,
            "-maxrate",
            bitrate,
            "-bufsize",
            bitrate,
            "-pix_fmt",
            "nv12",
            "-bf",
            "0",
        ]);
    } else if is_hw && encoder_name.contains("amf") {
        encoder.args([
            "-c:v",
            encoder_name,
            "-quality",
            "balanced",
            "-rc",
            "cbr",
            "-b:v",
            bitrate,
            "-maxrate",
            bitrate,
            "-bufsize",
            bitrate,
            "-pix_fmt",
            "nv12",
            "-bf",
            "0",
        ]);
    } else {
        encoder.args([
            "-c:v", "libx264", "-preset", "veryfast", "-crf", "23", "-maxrate", bitrate,
            "-bufsize", bitrate, "-pix_fmt", "yuv420p", "-bf", "0",
        ]);
    }
    encoder.args([
        "-map", "0:v:0", "-map", "1:a?", "-c:a", "aac", "-b:a", "128k",
    ]);
    encoder
        .arg(out_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    fg_platform::process::hide_console(&mut encoder);
    encoder.spawn().context("启动视频编码失败")
}

#[allow(clippy::too_many_arguments)]
fn process_video(
    engine: &Arc<Engine>,
    task_id: &str,
    plans: &[ModelPlan],
    provenance: &FileProvenance,
    file: &Path,
    ir_file: Option<&Path>,
    registration: Option<&Homography>,
    result_dir: &Path,
    base_progress: i64,
    cancel: &AtomicBool,
) -> Result<VideoOutcome> {
    let (w, h, fps, duration) = probe_video(&engine.cfg.ffprobe_path, file)?;
    // 高帧率源按 30fps 上限处理：画面流畅度足够，解码/编码成本直接减半。
    let out_fps = fps.clamp(1.0, MAX_OUTPUT_FPS);
    let fps_arg = format!("{out_fps:.3}");
    let stem = file
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("result");
    let out_name = format!("annotated_{stem}.mp4");
    let out_path = result_dir.join(&out_name);

    let mut decoder = Command::new(&engine.cfg.ffmpeg_path);
    decoder
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-i",
            &file.to_string_lossy(),
            "-vf",
            &format!("fps={fps_arg}"),
            "-f",
            "rawvideo",
            "-pix_fmt",
            "bgr24",
            "pipe:1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    fg_platform::process::hide_console(&mut decoder);
    let mut decoder = decoder.spawn().context("启动视频解码失败")?;

    // 双光视频：IR 用同一套 fps/尺寸解码成 bgr24 帧流，与 RGB 输出帧逐帧配对。
    let mut ir_decoder = if let Some(ir_path) = ir_file {
        let (iw, ih, ir_fps, _) = probe_video(&engine.cfg.ffprobe_path, ir_path)?;
        if iw != w || ih != h {
            anyhow::bail!("双光视频分辨率不一致：RGB {}x{}，IR {}x{}", w, h, iw, ih);
        }
        let ir_fps_arg = format!("{out_fps:.3}");
        let _ = ir_fps;
        let mut d = Command::new(&engine.cfg.ffmpeg_path);
        d.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-i",
            &ir_path.to_string_lossy(),
            "-vf",
            &format!("fps={ir_fps_arg}"),
            "-f",
            "rawvideo",
            "-pix_fmt",
            "bgr24",
            "pipe:1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
        #[cfg(windows)]
        fg_platform::process::hide_console(&mut d);
        Some(d.spawn().context("启动 IR 视频解码失败")?)
    } else {
        None
    };

    // 与流任务共用同一套硬件编码器探测结果（nvenc/qsv/amf，失败回退 libx264），
    // 避免文件任务固定用 CPU 编码把整机打满。
    let (encoder_name, is_hw) = resolve_hls_encoder(&crate::media_config(&engine.cfg));
    let bitrate = bitrate_arg(target_bitrate(w as i32, h as i32, out_fps));
    tracing::info!("[FileTask] 输出编码器: {encoder_name} (硬件={is_hw}) 码率={bitrate}");

    let mut encoder = build_video_encoder(
        &engine.cfg.ffmpeg_path,
        &fps_arg,
        w,
        h,
        &out_path,
        file,
        encoder_name.as_str(),
        is_hw,
        &bitrate,
    )?;
    // 双光视频的 IR 标注结果：与 RGB 同帧、同检测框（框位于 RGB 主路坐标，IR 未配准
    // 或已配准的场景都以主路框为准，便于对照查看；无音频，避免混入 RGB 音轨）。
    let ir_out_name = format!("ir_annotated_{stem}.mp4");
    let mut ir_encoder: Option<(std::process::Child, Option<std::process::ChildStdin>)> =
        if ir_file.is_some() {
            let ir_out_path = result_dir.join(&ir_out_name);
            let mut child = Command::new(&engine.cfg.ffmpeg_path);
            child
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-y",
                    "-f",
                    "rawvideo",
                    "-pix_fmt",
                    "bgr24",
                    "-s",
                    &format!("{w}x{h}"),
                    "-r",
                    &fps_arg,
                    "-i",
                    "pipe:0",
                    "-an",
                    "-c:v",
                    "libx264",
                    "-preset",
                    "veryfast",
                    "-crf",
                    "23",
                    "-pix_fmt",
                    "yuv420p",
                    "-bf",
                    "0",
                    &ir_out_path.to_string_lossy(),
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            #[cfg(windows)]
            fg_platform::process::hide_console(&mut child);
            let mut c = child.spawn().context("启动 IR 视频编码失败")?;
            let stdin = c.stdin.take();
            Some((c, stdin))
        } else {
            None
        };

    let stdout = decoder.stdout.take().context("解码器输出不可用")?;
    let mut stdin = Some(encoder.stdin.take().context("编码器输入不可用")?);
    let mut reader = BufReader::with_capacity(w * h * 3 * 2, stdout);
    let mut ir_reader = ir_decoder
        .as_mut()
        .and_then(|d| d.stdout.take())
        .map(|out| BufReader::with_capacity(w * h * 3 * 2, out));
    let mut ir_frame = vec![0u8; w * h * 3];
    let mut frame = vec![0u8; w * h * 3];
    let mut dets: Vec<Detection> = Vec::new();
    let mut index: u64 = 0;
    let detect_fps = engine.cfg.detection_fps_video.max(0.1);
    let detect_every = ((out_fps / detect_fps).round() as u64).max(1);
    let total_frames = (duration * out_fps).max(1.0) as u64;
    let mut last_report = Instant::now();
    // 融合引擎跨帧复用，光照检测的 EMA 才有意义（每帧重建等于永远冷启动）。
    let (fusion_iou, fusion_threshold) = fusion_params(engine, plans);
    let mut fusion = FusionEngine::new(fusion_iou, fusion_threshold);
    // 帧检测边算边写盘：内存里只有当前批次的框，长视频不再堆到任务结束才落盘。
    let mut sidecar = DetectionSidecar::create(result_dir, &out_name)?;

    while reader.read_exact(&mut frame).is_ok() {
        // IR 帧按输出帧率同节奏读取；IR 素材比 RGB 短时停止双光配对（后面帧仅用 RGB）。
        let has_ir_frame = if let Some(ref mut ir_r) = ir_reader {
            if ir_r.read_exact(&mut ir_frame).is_ok() {
                true
            } else {
                ir_reader = None;
                false
            }
        } else {
            false
        };
        // 每个输出帧检查一次取消：延迟不超过一帧，停止后立即释放 CPU 与文件句柄。
        if cancel.load(Ordering::Relaxed) {
            kill_video_children(&mut stdin, &mut decoder, &mut encoder);
            kill_optional_child(&mut ir_decoder);
            kill_optional_encoder(&mut ir_encoder);
            return Ok(VideoOutcome::Cancelled);
        }

        if index.is_multiple_of(detect_every) {
            let detect_started = Instant::now();
            let warped_ir: Option<Vec<u8>> = if has_ir_frame {
                registration.map(|reg| reg.warp_bgr(&ir_frame, w, h))
            } else {
                None
            };
            let ir_arg = match (&warped_ir, has_ir_frame) {
                (Some(buf), _) => Some((buf.as_slice(), w, h)),
                (None, true) => Some((ir_frame.as_slice(), w, h)),
                _ => None,
            };
            match detect_frame(engine, &mut fusion, plans, &frame, w, h, ir_arg) {
                Ok(next) => {
                    crate::metrics::observe_detection(
                        next.len(),
                        detect_started.elapsed().as_millis() as u64,
                    );
                    dets = next;
                    let media_pts_ms = (index as f64 * 1000.0 / out_fps) as i64;
                    enqueue_detections(engine, task_id, provenance, &dets, media_pts_ms);
                    for d in &dets {
                        if let Err(err) = sidecar.append(&json!({
                            "box": d.bbox.to_vec(),
                            "confidence": d.confidence,
                            "class": d.class_name,
                            "class_name": d.class_name,
                            "frame": index,
                        })) {
                            kill_video_children(&mut stdin, &mut decoder, &mut encoder);
                            kill_optional_child(&mut ir_decoder);
                            kill_optional_encoder(&mut ir_encoder);
                            return Err(err);
                        }
                    }
                }
                Err(err) => {
                    // 熔断或检测链路故障：终止任务，而不是继续写出一个"零检测"的结果。
                    kill_video_children(&mut stdin, &mut decoder, &mut encoder);
                    kill_optional_child(&mut ir_decoder);
                    kill_optional_encoder(&mut ir_encoder);
                    return Err(err);
                }
            }
        }
        let annotations: Vec<AnnotationBox> = dets.iter().map(AnnotationBox::from).collect();
        if !dets.is_empty() {
            draw_detections(&mut frame, w, h, &annotations);
        }
        if let Some((_, Some(ir_stdin))) = ir_encoder.as_mut() {
            let mut ir_out = ir_frame.clone();
            if !dets.is_empty() {
                draw_detections(&mut ir_out, w, h, &annotations);
            }
            let _ = ir_stdin.write_all(&ir_out);
        }
        let write_failed = match stdin.as_mut() {
            Some(pipe) => pipe.write_all(&frame).is_err(),
            None => true,
        };
        if write_failed {
            break;
        }
        index += 1;

        if last_report.elapsed() > Duration::from_secs(2) {
            let pct = base_progress + ((index as f64 / total_frames as f64) * 100.0 / 3.0) as i64;
            report(engine, task_id, pct.clamp(1, 99));
            last_report = Instant::now();
        }
    }

    drop(stdin);
    let _ = encoder.wait();
    let _ = decoder.wait();
    if let Some((mut c, stdin_ir)) = ir_encoder.take() {
        drop(stdin_ir);
        let _ = c.wait();
    }
    // IR 解码器若提前退出，drop reader 后再结束进程，避免残留 FFmpeg。
    drop(ir_reader);
    if let Some(mut d) = ir_decoder {
        let _ = d.kill();
        let _ = d.wait();
    }

    let file_name = sidecar.file_name().to_string();
    sidecar.finish()?;
    Ok(VideoOutcome::Done {
        entry: SidecarEntry {
            name: out_name,
            file: file_name,
        },
        resolution: (w as i64, h as i64),
    })
}

/// 结束可选的 IR 编码子进程（双光视频专用）。
fn kill_optional_encoder(
    enc: &mut Option<(std::process::Child, Option<std::process::ChildStdin>)>,
) {
    if let Some((mut c, stdin)) = enc.take() {
        drop(stdin);
        let _ = c.kill();
        let _ = c.wait();
    }
}

/// 结束可选的 IR 解码子进程（双光视频专用）。
fn kill_optional_child(child: &mut Option<std::process::Child>) {
    if let Some(mut d) = child.take() {
        let _ = d.kill();
        let _ = d.wait();
    }
}

/// 异常退出时结束子进程：只 drop `Child` 不会杀进程，FFmpeg 会残留并继续写盘。
fn kill_video_children(
    stdin: &mut Option<std::process::ChildStdin>,
    decoder: &mut std::process::Child,
    encoder: &mut std::process::Child,
) {
    drop(stdin.take());
    let _ = decoder.kill();
    let _ = encoder.kill();
    let _ = decoder.wait();
    let _ = encoder.wait();
}

/// 给文件任务的一次推理结果挂上逐模型溯源。
///
/// 文件任务没有跟踪/实时推送，溯源只在落库时体现；同一帧的所有框共享
/// 同一个 `run_id`，便于把一条检测记录还原到一次具体的模型调用。
fn attach_file_sources(plan: &ModelPlan, detections: &mut [Detection], latency_ms: f64) {
    let provenance = Provenance {
        model_id: plan.model_id.clone(),
        model_version: env!("CARGO_PKG_VERSION").to_string(),
        modality: if plan.is_rgbir { "rgbir" } else { "rgb" }.to_string(),
        backend: BackendKind::InProcess,
        run_id: format!("file:{}:{}", plan.model_id, now_epoch_ms()),
        latency_ms: latency_ms as f32,
        worker_id: None,
    };
    for detection in detections {
        detection.attach_source(provenance.clone());
    }
}

fn detect_frame(
    engine: &Arc<Engine>,
    fusion: &mut FusionEngine,
    plans: &[ModelPlan],
    bgr: &[u8],
    w: usize,
    h: usize,
    ir: Option<(&[u8], usize, usize)>,
) -> Result<Vec<Detection>> {
    let mut loaded: Vec<(ModelPlan, Arc<fg_infer::detector::Detector>)> = Vec::new();
    for plan in plans {
        // 取出 Arc 后立刻释放全局 runtime 锁：锁不能跨越 30ms 级的推理，
        // 否则多个文件任务会被完全串行化，还会挡住模型上传/卸载。
        let detector = {
            let mut runtime = engine.runtime.lock();
            match runtime.detector(&plan.model_path, plan.use_gpu) {
                Ok(d) => d,
                Err(err) => {
                    tracing::error!("模型加载失败 {}: {err}", plan.model_path.display());
                    continue;
                }
            }
        };
        loaded.push((plan.clone(), detector));
    }

    let work = |(plan, detector): &(ModelPlan, Arc<fg_infer::detector::Detector>)|
     -> Result<ModelDetection> {
        // 用 detect_checked 拿到真实错误：偶发失败按原行为跳过本帧，
        // 连续失败达阈值（熔断 Unhealthy）则向上冒泡终止任务。
        let started = Instant::now();
        match detector.detect_checked(bgr, w, h, ir, plan.threshold, &plan.label_mapping) {
            Ok(mut dets) => {
                let latency_ms = started.elapsed().as_secs_f64() * 1000.0;
                attach_file_sources(plan, &mut dets, latency_ms);
                Ok(ModelDetection {
                    model_weight: plan.weight,
                    detections: dets,
                    input_types: plan.input_types.clone(),
                    is_rgbir: detector.is_rgbir,
                    is_query_head: detector.is_query_head,
                    per_class_config: plan.per_class_config.clone(),
                })
            }
            Err(err) => {
                if inference_breaker_tripped(detector.health()) {
                    Err(anyhow::anyhow!(
                        "推理连续失败，已熔断（模型 {}，连续 {} 次）：{err}",
                        plan.model_path.display(),
                        detector.consecutive_failures()
                    ))
                } else {
                    tracing::warn!(
                        "推理失败（模型 {}，连续 {} 次），本帧跳过: {err}",
                        plan.model_path.display(),
                        detector.consecutive_failures()
                    );
                    Ok(ModelDetection {
                        model_weight: plan.weight,
                        detections: Vec::new(),
                        input_types: plan.input_types.clone(),
                        is_rgbir: detector.is_rgbir,
                        is_query_head: detector.is_query_head,
                        per_class_config: plan.per_class_config.clone(),
                    })
                }
            }
        }
    };

    let per_model: Vec<ModelDetection> = if loaded.len() <= 1 {
        loaded.iter().map(work).collect::<Result<Vec<_>>>()?
    } else {
        use rayon::prelude::*;
        fg_infer::runtime::model_pool()
            .install(|| loaded.par_iter().map(work).collect::<Result<Vec<_>>>())?
    };
    Ok(fusion.fuse(per_model, ir.is_some()))
}

fn probe_video(ffprobe: &Path, file: &Path) -> Result<(usize, usize, f64, f64)> {
    let mut cmd = Command::new(ffprobe);
    cmd.args([
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-show_entries",
        "stream=width,height,r_frame_rate,duration",
        "-of",
        "default=noprint_wrappers=1",
        &file.to_string_lossy(),
    ]);
    // 发布版是 GUI 子系统：不加这个标志，探测视频时会闪一个黑窗。
    #[cfg(windows)]
    fg_platform::process::hide_console(&mut cmd);
    let output = cmd.output().context("ffprobe 执行失败")?;
    let text = String::from_utf8_lossy(&output.stdout);
    let mut width = 1280usize;
    let mut height = 720usize;
    let mut fps = 25.0f64;
    let mut duration = 0.0f64;
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("width=") {
            width = v.trim().parse().unwrap_or(width);
        } else if let Some(v) = line.strip_prefix("height=") {
            height = v.trim().parse().unwrap_or(height);
        } else if let Some(v) = line.strip_prefix("r_frame_rate=") {
            let mut parts = v.trim().split('/');
            if let (Some(num), Some(den)) = (parts.next(), parts.next()) {
                if let (Ok(n), Ok(d)) = (num.parse::<f64>(), den.parse::<f64>()) {
                    if d > 0.0 {
                        fps = n / d;
                    }
                }
            }
        } else if let Some(v) = line.strip_prefix("duration=") {
            duration = v.trim().parse().unwrap_or(0.0);
        }
    }
    Ok((width, height, if fps > 0.0 { fps } else { 25.0 }, duration))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(path: &str, input_types: &[&str], is_rgbir: bool) -> ModelPlan {
        ModelPlan {
            model_id: path.to_string(),
            model_path: PathBuf::from(path),
            label_mapping: Default::default(),
            weight: 1.0,
            input_types: input_types.iter().map(|s| s.to_string()).collect(),
            is_rgbir,
            per_class_config: Default::default(),
            threshold: 0.5,
            fusion_iou: 0.55,
            use_gpu: false,
        }
    }

    /// 文件任务支持双光模型：需要成对 RGB+IR 输入，单光模型保持单路。
    #[test]
    fn dual_input_detection_for_file_plans() {
        assert!(has_dual_input_plan(&[plan(
            "rgbir.onnx",
            &["rgb", "ir"],
            false
        )]));
        assert!(has_dual_input_plan(&[plan(
            "dual.onnx",
            &["rgb", "ir"],
            true
        )]));
        assert!(has_dual_input_plan(&[plan(
            "dual.onnx",
            &["rgb", "thermal"],
            false
        )]));
    }

    #[test]
    fn single_input_plans_not_dual() {
        assert!(!has_dual_input_plan(&[plan("rgb.onnx", &["rgb"], false)]));
        assert!(!has_dual_input_plan(&[plan("any.onnx", &[], false)]));
    }

    #[test]
    fn sanitize_filename_replaces_unsafe_chars() {
        assert_eq!(sanitize_filename("a/b\\c:d?.mp4"), "a_b_c_d_.mp4");
        assert_eq!(sanitize_filename("normal_video.mp4"), "normal_video.mp4");
        assert_eq!(sanitize_filename("   "), "result");
        assert_eq!(sanitize_filename("..."), "result");
        assert_eq!(sanitize_filename("火焰.mp4"), "火焰.mp4");
        // 读取端拒绝包含 ".." 的 sidecar 名，这里必须提前消除。
        assert_eq!(sanitize_filename("a..b.mp4"), "a__b.mp4");
        assert!(!sanitize_filename("../escape.mp4").contains(".."));
    }

    /// sidecar 必须始终是合法 JSON 数组，且文件名可安全落盘。
    #[test]
    fn sidecar_writer_is_valid_json_for_zero_and_multiple_items() {
        let dir = std::env::temp_dir().join(format!("fg-sidecar-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("创建临时目录");

        let empty = DetectionSidecar::create(&dir, "empty.mp4").expect("创建 sidecar");
        let empty_name = empty.file_name().to_string();
        empty.finish().expect("闭合空数组");
        let text = std::fs::read_to_string(dir.join(&empty_name)).expect("读取空 sidecar");
        assert_eq!(text, "[]");

        let mut writer = DetectionSidecar::create(&dir, "a/b:c.mp4").expect("创建 sidecar");
        assert_eq!(writer.file_name(), "detections_a_b_c.mp4.json");
        writer
            .append(&json!({ "box": [1, 2, 3, 4], "class": "fire" }))
            .expect("追加首条");
        writer
            .append(&json!({ "box": [5, 6, 7, 8], "class": "smoke" }))
            .expect("追加次条");
        let name = writer.file_name().to_string();
        writer.finish().expect("闭合数组");

        let parsed: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join(&name)).expect("读取 sidecar"))
                .expect("sidecar 必须是合法 JSON");
        assert_eq!(parsed.as_array().expect("数组").len(), 2);
        assert_eq!(parsed[1]["class"], "smoke", "逗号分隔不能丢条目");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 写入端索引必须与读取端约定一致：`{filename: [...]}` 由 files 列表还原。
    #[test]
    fn detection_index_matches_reader_contract() {
        let index = build_detection_index(&[SidecarEntry {
            name: "annotated_a.mp4".to_string(),
            file: "detections_annotated_a.mp4.json".to_string(),
        }]);
        assert_eq!(index["format"], "detections-files-v1");
        assert_eq!(index["files"][0]["name"], "annotated_a.mp4");
        assert_eq!(index["files"][0]["file"], "detections_annotated_a.mp4.json");
    }

    /// 未达阈值只跳过本帧，达到阈值必须判定为熔断终止任务。
    #[test]
    fn breaker_state_decides_abort_vs_skip() {
        use fg_infer::breaker::InferenceBreaker;

        let breaker = InferenceBreaker::new(3);
        assert_eq!(breaker.record_failure(), 1);
        assert!(
            !inference_breaker_tripped(breaker.health()),
            "偶发失败应继续"
        );
        breaker.record_failure();
        assert!(!inference_breaker_tripped(breaker.health()));
        breaker.record_failure();
        assert!(
            inference_breaker_tripped(breaker.health()),
            "达阈值必须熔断"
        );
    }
}
