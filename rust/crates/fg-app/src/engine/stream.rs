//! 流任务会话：采集 → 标注 → HLS 编码 / 原始录制 / 推理 → 事件推送。

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use parking_lot::{Condvar, Mutex, RwLock};
use uuid::Uuid;

use crate::alerts::{Alert, AlertAction, AlertConfig, AlertManager, AlertStatus};
use crate::batching::{batch_or_direct, BatchCallError, BatchPayload, BatchService, IrPayload};
use crate::engine::{summarize_sources, DetectionInsert, Engine, RecordJob, TrackInsert};
use crate::plans::{build_plans, version_changed, RunPlans, RunProvenance};
use crate::rules::{DetectionSnapshot, RuleDefinition, RuleEngine, RuleHit, SnapshotTarget};
use fg_contracts::events::Severity;
use fg_domain::candidate::AlignmentConfig;
use fg_domain::time::{ms_to_iso, now_epoch_ms};
use fg_domain::{BackendKind, Detection, Provenance};
use fg_infer::alignment::frames_within_skew;
use fg_infer::breaker::BreakerState;
use fg_infer::fusion::{FusionEngine, ModelDetection};
use fg_infer::registration::{parse_env_homography, Homography};
use fg_infer::tracking::{Track, TrackEvent, TrackedDetection, Tracker};
use fg_media::annotate::{draw_detections, AnnotationBox};
use fg_media::ffmpeg::{AnnotatedHlsWriter, Capture, CapturedFrame, EncoderState, RawHlsRecorder};
use fg_media::live_mp4::{LiveJoin, LiveMp4Stream};
use fg_store::repo::{AlertRecord, AlertRepository, RuleRepository, TaskRepository};

/// 配置版本轮询周期：变更后最迟 5 秒生效，不触碰 FFmpeg/HLS 与检测缓冲。
const HOT_RELOAD_INTERVAL: Duration = Duration::from_secs(5);

/// 规则热加载周期：即使配置版本没变也定期重读，覆盖直接改库/多实例写入。
const RULE_RELOAD_INTERVAL: Duration = Duration::from_secs(30);

/// 告警升级扫描周期。
const ALERT_TICK_INTERVAL: Duration = Duration::from_secs(10);

/// 双光对齐策略：默认 500ms 与原硬编码一致；环境变量供不同采样率/模态调整。
fn alignment_from_env() -> AlignmentConfig {
    let mut config = AlignmentConfig::default();
    if let Ok(raw) = std::env::var("IR_MAX_SKEW_MS") {
        if let Ok(value) = raw.parse::<i64>() {
            config.max_skew_ms = value.max(0);
        }
    }
    if let Ok(raw) = std::env::var("IR_REQUIRE_REGISTERED_SPATIAL") {
        config.require_registered_spatial = !matches!(raw.as_str(), "0" | "false" | "no");
    }
    config
}

/// IR 通道是否把同一份融合框也烧到热成像画面。
///
/// 双光设备通常同轴同视场：框只算一次、两路同步，切到 IR 仍能看到目标。
/// 视场不同或未配准的部署设 `IR_DRAW_BOXES=0` 关闭——框落到错误的热源上比不画更危险。
/// 只看该变量，与融合侧的 `IR_REQUIRE_REGISTERED_SPATIAL` 解耦，避免一个 flag 兼两职。
fn parse_draw_ir_boxes(value: Option<&str>) -> bool {
    match value {
        Some(raw) => !matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        ),
        None => true,
    }
}

/// 低延迟观看总开关（默认开启；`LIVE_LOW_LATENCY=0` 可关闭，仅走 HLS 直播窗口）。
fn live_low_latency_enabled() -> bool {
    match std::env::var("LIVE_LOW_LATENCY") {
        Ok(raw) => !matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        ),
        Err(_) => true,
    }
}

/// 模型运行配置已迁到 `fg-domain`；保留 `crate::engine::stream::ModelPlan` 路径。
pub use fg_domain::ModelPlan;

/// 观看/证据双通道地址。
///
/// - 观看：烧框流（`stream_annotated.m3u8`）——画面与检测框同源同帧，时间基一致；
/// - 证据：原始流（`stream_rgb.m3u8`）与烧框流都只用于录像/回放/导出。
///
/// 原始通道显式开启（`RECORD_RAW_HLS=1`）且启动成功时才把观看切到原始流，
/// 此时前端按 WS 元数据叠框；一旦原始录制进程异常退出，`downgrade_watch`
/// 会把观看降级回烧框流，避免观看流跟着原始录制一起死。
#[derive(Debug, Clone, PartialEq, Eq)]
struct StreamUrls {
    watch: String,
    annotated: String,
    watch_is_raw: bool,
}

fn stream_urls(task_id: &str, watch_raw: bool) -> StreamUrls {
    let annotated = format!("/storage/{task_id}/stream_annotated.m3u8");
    let watch = if watch_raw {
        format!("/storage/{task_id}/stream_rgb.m3u8")
    } else {
        annotated.clone()
    };
    StreamUrls {
        watch,
        annotated,
        watch_is_raw: watch_raw,
    }
}

/// 按帧 PTS 索引的检测框缓冲：烧框时按帧取框，保证框与画面同帧。
///
/// 旧实现把"最新一帧检测"画到任意待编码帧上，推理越慢（多模型尤甚）框滞后越多。
/// 这里按 PTS 匹配：容差内取最近邻；容差外只允许不超过 `max_staleness_ms` 的
/// 上一条兜底，再没有就不画——宁可这一帧没框，也不把明显滞后的框贴上去。
struct AnnotationTimeline {
    entries: VecDeque<(i64, Vec<AnnotationBox>)>,
    capacity: usize,
}

impl AnnotationTimeline {
    fn new(capacity: usize) -> Self {
        Self {
            entries: VecDeque::with_capacity(capacity.max(1)),
            capacity: capacity.max(1),
        }
    }

    /// 写入一帧检测结果；空 `boxes` 同样入队，代表"此刻确实没有目标"。
    fn push(&mut self, pts_ms: i64, boxes: Vec<AnnotationBox>) {
        match self.entries.back_mut() {
            // 同 PTS 重复推送直接覆盖，避免缓冲里堆同一帧。
            Some((last_pts, last_boxes)) if *last_pts == pts_ms => {
                *last_boxes = boxes;
                return;
            }
            // 检测时间必须单调：乱序帧直接丢弃，不让它把时间线搞乱。
            Some((last_pts, _)) if *last_pts > pts_ms => return,
            _ => {}
        }
        self.entries.push_back((pts_ms, boxes));
        while self.entries.len() > self.capacity {
            self.entries.pop_front();
        }
    }
}

/// 为待编码帧挑一帧检测结果（纯函数，便于单测）。
fn pick_annotation<'a>(
    entries: &'a VecDeque<(i64, Vec<AnnotationBox>)>,
    pts_ms: i64,
    tolerance_ms: i64,
    max_staleness_ms: i64,
) -> Option<&'a [AnnotationBox]> {
    let mut best: Option<(i64, &'a Vec<AnnotationBox>)> = None;
    for (pts, boxes) in entries {
        let diff = (pts_ms - pts).abs();
        if diff <= tolerance_ms && best.map(|(d, _)| diff < d).unwrap_or(true) {
            best = Some((diff, boxes));
        }
    }
    if let Some((_, boxes)) = best {
        return Some(boxes.as_slice());
    }
    // 推理有延迟：当前帧的检测可能还没产出，允许用"不晚于本帧"的最新一条兜底。
    let mut fallback: Option<(i64, &'a Vec<AnnotationBox>)> = None;
    for (pts, boxes) in entries {
        let age = pts_ms - pts;
        if age >= 0 && age <= max_staleness_ms && fallback.map(|(a, _)| age < a).unwrap_or(true) {
            fallback = Some((age, boxes));
        }
    }
    fallback.map(|(_, boxes)| boxes.as_slice())
}

/// 取缓冲里最新的一条检测，用于推理慢于编码时的帧间兜底。
///
/// 编码器按 10fps 出帧，多模型推理约 200–300ms 一帧：编码到某帧时，这一帧的
/// 检测结果往往还没产出，缓冲里最新一条是 200–300ms 前的结果。严格按 PTS
/// 匹配只能覆盖约四分之一编码帧，两条通道都必须用最新检测兜底，否则会出现
/// “RGB 成段无框、IR 有框”的通道偏差（IR 曾单独走 entries.back()）。
/// 最新一条是空批次时返回空（清框），不能退回更早的有框帧，否则目标消失后框会残留。
fn latest_annotation(entries: &VecDeque<(i64, Vec<AnnotationBox>)>) -> Option<&[AnnotationBox]> {
    entries.back().map(|(_, boxes)| boxes.as_slice())
}

/// 双光空间配准结果：`ir_to_primary` 把 IR 画面坐标映射到主路坐标，`primary_to_ir` 为其逆。
#[derive(Debug, Clone, Copy)]
struct DualRegistration {
    ir_to_primary: Homography,
    primary_to_ir: Homography,
}

/// 解析双光配准矩阵：环境变量 `IR_HOMOGRAPHY` 优先（现场临时覆盖），
/// 其次任务 `detection_config.homography` / `detection_config.ir_homography`。
///
/// 只有双光源任务才需要配准；单光源（主路就是唯一画面）不存在跨坐标系问题。
/// 恒等矩阵视同未配置（不需要额外 warp，省一份每帧拷贝）。
fn resolve_registration(config: &serde_json::Value, dual_source: bool) -> Option<DualRegistration> {
    if !dual_source {
        return None;
    }
    let forward = std::env::var("IR_HOMOGRAPHY")
        .ok()
        .and_then(|raw| parse_env_homography(&raw))
        .or_else(|| config.get("homography").and_then(Homography::from_json))
        .or_else(|| config.get("ir_homography").and_then(Homography::from_json))?;
    if forward.is_identity() {
        return None;
    }
    let inverse = forward.invert()?;
    Some(DualRegistration {
        ir_to_primary: forward,
        primary_to_ir: inverse,
    })
}

/// 单输入模型是否以 IR 为输入（双光任务里把 IR 帧喂给它，输出再按主路坐标融合）。
fn plan_uses_ir_only(plan: &ModelPlan, is_rgbir: bool) -> bool {
    !is_rgbir
        && plan.input_types.iter().any(|t| t == "ir")
        && !plan.input_types.iter().any(|t| t == "rgb")
}

/// 烧框缓冲容量：按检测帧率 15fps 约覆盖 4 秒，足够覆盖推理抖动。
const ANNOTATION_BUFFER_CAPACITY: usize = 64;

pub struct StreamSession {
    pub task_id: String,
    stop: Arc<AtomicBool>,
    channels: Vec<ChannelRuntime>,
    latest_frames: Vec<FrameSlot>,
    /// 按帧 PTS 索引的检测框缓冲：采集线程按帧取框，编码器按墙钟节奏出帧。
    annotations: Mutex<AnnotationTimeline>,
    /// 最近一次写入检测结果的时刻（墙钟）：用于判断“检测还活着”，
    /// 双光通道 PTS 存在偏移时回退到最新一批框，避免 IR 画面整段无框。
    last_annotation_at: Mutex<Instant>,
    threads: Mutex<Vec<JoinHandle<()>>>,
    bus_topic: String,
    /// 观看（原始流）/证据（烧框流）地址矩阵，随 `running` 状态下发。
    /// 原始录制异常退出时会被降级成烧框流，所以必须可写。
    urls: RwLock<StreamUrls>,
    engine: Arc<Engine>,
    /// 当前推理计划快照：检测循环与热加载 watcher 共享，交换时整体替换 `Arc`。
    run_plans: Arc<RwLock<Arc<RunPlans>>>,
    /// 双光帧配对的时间/空间对齐策略；默认 500ms，可用 `IR_MAX_SKEW_MS` 覆盖。
    alignment: AlignmentConfig,
    /// IR 通道是否也烧同一份融合框（`IR_DRAW_BOXES`，默认开）。
    ir_draw_boxes: bool,
    /// 双光空间配准（IR → 主路单应矩阵及其逆）；未配置或单光源时为 None（按同轴处理）。
    registration: RwLock<Option<DualRegistration>>,
    /// 活跃流仪表：会话创建时 +1，`stop`/`Drop` 只减一次（swap 去重）。
    metrics_active: AtomicBool,
    /// 停止任务时随 session 一起释放，保证并发槽位不会泄漏。
    _permit: Option<tokio::sync::OwnedSemaphorePermit>,
}

struct ChannelRuntime {
    capture: Arc<Capture>,
    writer: Arc<AnnotatedHlsWriter>,
    raw: Option<Arc<RawHlsRecorder>>,
    /// 低延迟观看（干净帧 → fMP4 → WS），失败时为 None（前端回退 HLS 直播窗口）。
    live: Option<Arc<LiveMp4Stream>>,
    display_width: usize,
    display_height: usize,
}

/// “最新帧”槽位：写端覆盖，读端阻塞等待，避免 5ms 轮询空转。
struct FrameSlot {
    inner: Mutex<Option<Arc<CapturedFrame>>>,
    cv: Condvar,
}

impl FrameSlot {
    fn new() -> Self {
        Self {
            inner: Mutex::new(None),
            cv: Condvar::new(),
        }
    }

    fn store(&self, frame: Arc<CapturedFrame>) {
        // 写端覆盖读端尚未消费的帧即发生一次丢帧（推理消费不过来）。
        if self.inner.lock().replace(frame).is_some() {
            crate::metrics::inc_dropped_frames();
        }
        self.cv.notify_one();
    }

    fn take_blocking(&self, stop: &AtomicBool) -> Option<Arc<CapturedFrame>> {
        let mut guard = self.inner.lock();
        loop {
            if let Some(frame) = guard.take() {
                return Some(frame);
            }
            if stop.load(Ordering::Relaxed) {
                return None;
            }
            self.cv.wait_for(&mut guard, Duration::from_millis(200));
        }
    }
}

impl StreamSession {
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        engine: Arc<Engine>,
        task_id: String,
        sources: Vec<String>,
        output_dir: PathBuf,
        resume: bool,
        run_plans: RunPlans,
        session_start_ms: i64,
        track_start_id: u32,
        retention_hours: f64,
        permit: Option<tokio::sync::OwnedSemaphorePermit>,
    ) -> Result<Arc<Self>> {
        std::fs::create_dir_all(&output_dir)?;
        let width = engine.cfg.stream_frame_width as usize;
        let height = engine.cfg.stream_frame_height as usize;

        // 观看通道默认走烧框流：画面与检测框同源同帧，时间基一致，也不额外多拉一路源。
        // 原始录制只在显式开启（RECORD_RAW_HLS=1）时启动，且只作为证据通道。
        let record_raw = engine.cfg.record_raw_hls;
        let mut raw_started = false;

        let mut channels = Vec::new();
        for (idx, source) in sources.iter().enumerate() {
            let raw_channel = if idx == 0 { "rgb" } else { "ir" };
            let annotated_channel = if idx == 0 {
                "annotated"
            } else {
                "ir_annotated"
            };

            // WebRTC 预览依赖 MediaMTX 转发的本地路径；本地文件没有 RTSP 源，直接跳过。
            if source.starts_with("rtsp://")
                || source.starts_with("rtmp://")
                || source.starts_with("http")
            {
                let media = engine.media.clone();
                let task = task_id.clone();
                let src = source.clone();
                let index = idx;
                engine.tokio.spawn(async move {
                    let _ = media.register_proxy(&task, &src, index).await;
                });
            }

            let raw = if record_raw {
                match RawHlsRecorder::start(
                    &crate::media_config(&engine.cfg),
                    source,
                    &output_dir,
                    raw_channel,
                    resume,
                    Some(retention_hours),
                ) {
                    Ok(recorder) => {
                        // 只要第一路（RGB）原始通道可用，观看就走原始流；
                        // IR 原始流仅供双光切换，缺一路不影响主画面。
                        if idx == 0 {
                            raw_started = true;
                        }
                        Some(Arc::new(recorder))
                    }
                    Err(err) => {
                        tracing::warn!("[Stream] 原始录制启动失败: {err}");
                        None
                    }
                }
            } else {
                None
            };
            let writer = Arc::new(
                AnnotatedHlsWriter::start(
                    &crate::media_config(&engine.cfg),
                    &output_dir,
                    annotated_channel,
                    width as i32,
                    height as i32,
                    engine.cfg.annotated_hls_fps,
                    resume,
                    Some(retention_hours),
                )
                .context("启动标注编码器失败")?,
            );
            let capture = Arc::new(
                Capture::spawn(&crate::media_config(&engine.cfg), source)
                    .context("启动采集失败")?,
            );
            // 低延迟观看通道：干净帧（未烧框）→ 0.5s GOP 的 fMP4 → 前端 MSE + 叠框。
            // 启动失败不影响录像与检测（前端会自动回退 HLS 直播窗口）。
            let live = if live_low_latency_enabled() {
                match LiveMp4Stream::start(
                    &crate::media_config(&engine.cfg),
                    raw_channel,
                    width as i32,
                    height as i32,
                    engine.cfg.annotated_hls_fps,
                    session_start_ms,
                ) {
                    Ok(stream) => Some(stream),
                    Err(err) => {
                        tracing::warn!("[Live] task={task_id} 通道 {raw_channel} 低延迟编码器启动失败，回退 HLS: {err:#}");
                        None
                    }
                }
            } else {
                None
            };

            channels.push(ChannelRuntime {
                capture,
                writer,
                raw,
                live,
                display_width: width,
                display_height: height,
            });
        }

        let latest_frames = (0..channels.len())
            .map(|_| FrameSlot::new())
            .collect::<Vec<_>>();

        let initial = Arc::new(run_plans);
        let config_version = initial.config_version;
        let dual_source = channels.len() > 1;
        let registration = resolve_registration(&initial.detection_config, dual_source);
        if registration.is_some() {
            tracing::info!("[Dual] task={task_id} 已启用 IR→主路单应配准");
        }
        let urls = stream_urls(&task_id, raw_started);
        let session = Arc::new(Self {
            bus_topic: format!("detections:{task_id}"),
            urls: RwLock::new(urls),
            task_id: task_id.clone(),
            stop: Arc::new(AtomicBool::new(false)),
            channels,
            latest_frames,
            annotations: Mutex::new(AnnotationTimeline::new(ANNOTATION_BUFFER_CAPACITY)),
            last_annotation_at: Mutex::new(Instant::now()),
            threads: Mutex::new(Vec::new()),
            engine,
            run_plans: Arc::new(RwLock::new(initial.clone())),
            alignment: alignment_from_env(),
            ir_draw_boxes: parse_draw_ir_boxes(std::env::var("IR_DRAW_BOXES").ok().as_deref()),
            registration: RwLock::new(registration),
            metrics_active: AtomicBool::new(false),
            _permit: permit,
        });
        crate::metrics::inc_active_streams();
        session.metrics_active.store(true, Ordering::Relaxed);

        // 每个通道一个采集/标注线程
        let mut handles = Vec::new();
        for index in 0..session.channels.len() {
            let this = session.clone();
            handles.push(spawn_guarded(
                &format!("capture-{index}"),
                session.engine.clone(),
                session.task_id.clone(),
                move || this.capture_loop(index),
            ));
        }
        // 推理线程
        {
            let this = session.clone();
            handles.push(spawn_guarded(
                "detect",
                session.engine.clone(),
                session.task_id.clone(),
                move || this.detection_loop(initial, session_start_ms, track_start_id),
            ));
        }
        *session.threads.lock() = handles;
        // 热加载 watcher：只读配置版本并交换计划，不重启 FFmpeg/HLS，也不清检测缓冲。
        session.spawn_hot_reload(config_version);

        Ok(session)
    }

    /// 启动计划热加载 watcher。
    ///
    /// 5 秒轮询一次 `tasks.config_version`；发现变化时重新构建计划并交换。
    /// 失败只告警并保留旧计划，绝不影响录像与推流。
    fn spawn_hot_reload(self: &Arc<Self>, initial_version: i64) {
        let engine = self.engine.clone();
        let tokio_handle = engine.tokio.clone();
        let task_id = self.task_id.clone();
        let shared = self.run_plans.clone();
        let stop = self.stop.clone();
        tokio_handle.spawn(async move {
            let repo = TaskRepository::from_database(engine.pool.clone());
            let mut last_version = initial_version;
            let mut ticker = tokio::time::interval(HOT_RELOAD_INTERVAL);
            // 推理线程繁忙时不要补发错过的 tick，否则会连续查库。
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let version = match repo.config_version(&task_id).await {
                    Ok(version) => version,
                    Err(err) => {
                        tracing::warn!("[HotReload] task={task_id} 读取配置版本失败: {err}");
                        continue;
                    }
                };
                if !version_changed(last_version, version) {
                    continue;
                }
                let task = match repo.find(&task_id).await {
                    Ok(Some(task)) => task,
                    // 任务已删除：模板数据不存在，watcher 静默退出。
                    Ok(None) => break,
                    Err(err) => {
                        tracing::warn!("[HotReload] task={task_id} 读取任务失败: {err}");
                        continue;
                    }
                };
                match build_plans(&engine.pool, &task, engine.cfg.gpu_auto).await {
                    Ok(plans) => {
                        let next = RunPlans::from_task(&task, plans, version);
                        let generation = shared.read().generation;
                        let next = next.bumped(generation);
                        let model_ids = next.model_ids();
                        *shared.write() = Arc::new(next);
                        last_version = version;
                        tracing::info!(
                            "[HotReload] task={task_id} version={version} models={model_ids}"
                        );
                    }
                    Err(err) => tracing::warn!(
                        "[HotReload] task={task_id} version={version} 重建计划失败，保留旧计划: {err}"
                    ),
                }
            }
        });
    }

    fn capture_loop(self: Arc<Self>, index: usize) {
        let channel = &self.channels[index];
        let mut frames: u64 = 0;
        let mut empty_rounds: u64 = 0;
        // 标注流只按 HLS 帧率出帧（默认 10fps），避免每帧都绘制+入队。
        let writer_interval_ms = (1000.0 / self.engine.cfg.annotated_hls_fps.max(1.0)) as i64;
        let detect_interval_ms = (1000.0 / self.engine.cfg.detection_fps_stream.max(1.0)) as i64;
        let mut next_writer_pts: i64 = i64::MIN / 2;
        let mut next_detect_pts: i64 = i64::MIN / 2;

        while !self.stop.load(Ordering::Relaxed) {
            let Some(mut frame) = channel.capture.recv_timeout(Duration::from_millis(200)) else {
                empty_rounds += 1;
                if empty_rounds.is_multiple_of(25) {
                    tracing::warn!(
                        "[Stream] 采集通道 {index} 已 {:.0}s 没有新帧（已收 {frames} 帧）",
                        empty_rounds as f64 * 0.2
                    );
                }
                continue;
            };
            empty_rounds = 0;
            frames += 1;
            if frames.is_multiple_of(200) {
                tracing::info!(
                    "[Stream] 采集通道 {index} 已处理 {frames} 帧, pts={}ms",
                    frame.pts_ms
                );
            }

            // 推理取最新帧：共享 Arc 而不是整帧拷贝。
            if advance_slot(frame.pts_ms, &mut next_detect_pts, detect_interval_ms) {
                self.latest_frames[index].store(Arc::new(frame.clone()));
            }

            if !advance_slot(frame.pts_ms, &mut next_writer_pts, writer_interval_ms) {
                continue;
            }
            // 烧框必须与采集同节奏：编码器按墙钟恒定 fps 出帧（无新帧时重复上一帧），
            // 这里不能等推理，否则帧到达速度会低于 fps，媒体时间落后墙钟 → 卡顿。
            // 检测结果按 PTS 匹配；慢推理时用最近一条兜底，保证框连续而不是整段消失。
            let tolerance_ms = detect_interval_ms.max(writer_interval_ms).max(1);
            // 陈旧兜底只覆盖"推理比编码慢 1~2 帧"的间隔：旧值 2.5–3 秒会让已经消失的
            // 目标在画面上继续挂几秒（幽灵框 / 延迟消失）。超过 ~0.8 秒匹配不到就不画。
            let max_staleness_ms = (detect_interval_ms * 3).clamp(250, 800);
            // 同一份融合框烧两路：双光通常同轴同视场，切到 IR 也要能看到目标。
            // 视场不同/未配准的部署用 IR_DRAW_BOXES=0 关掉 IR 的绘制，
            // 宁可热成像上没有框，也不把框指到错误的热源上。
            // 低延迟观看通道拿干净帧（在烧框之前入队），前端按媒体时钟叠加检测框。
            if let Some(live) = channel.live.as_ref() {
                live.push_frame(frame.pts_ms, frame.data.clone());
            }
            let annotate = index == 0 || self.ir_draw_boxes;
            if annotate {
                // 检测停摆超过 0.8 秒就不再贴旧框：此时最新一批已不可信，宁可短暂无框。
                let detection_alive =
                    self.last_annotation_at.lock().elapsed() < Duration::from_millis(800);
                let boxes = if !detection_alive {
                    None
                } else {
                    let timeline = self.annotations.lock();
                    pick_annotation(
                        &timeline.entries,
                        frame.pts_ms,
                        tolerance_ms,
                        max_staleness_ms,
                    )
                    // 推理慢于编码时的帧间兜底：编码到本帧时它的检测结果还没产出，
                    // 取缓冲最新一条（空批次即清框）。两条通道一致，避免 RGB 成段无框。
                    .or_else(|| latest_annotation(&timeline.entries))
                    .map(|boxes| boxes.to_vec())
                    // 双光第二路用独立采集进程，PTS 起点可能与主路有偏移：直接取最新一批。
                    .or_else(|| {
                        (index > 0).then(|| {
                            timeline
                                .entries
                                .back()
                                .map(|(_, boxes)| boxes.clone())
                                .unwrap_or_default()
                        })
                    })
                };
                if let Some(boxes) = boxes {
                    // 双光配准：融合框在主路坐标系，画到 IR 通道前先经逆单应映射回 IR 坐标；
                    // 未配置配准时保持历史行为（按同轴直接把主路框画到 IR）。
                    let boxes = if index > 0 {
                        match *self.registration.read() {
                            Some(reg) => boxes
                                .into_iter()
                                .filter_map(|b| {
                                    let xyxy = reg.primary_to_ir.map_bbox(
                                        b.xyxy,
                                        channel.display_width as i32,
                                        channel.display_height as i32,
                                    )?;
                                    Some(AnnotationBox { xyxy, ..b })
                                })
                                .collect(),
                            None => boxes,
                        }
                    } else {
                        boxes
                    };
                    if !boxes.is_empty() {
                        draw_detections(
                            &mut frame.data,
                            channel.display_width,
                            channel.display_height,
                            &boxes,
                        );
                    }
                }
            }
            channel.writer.push_frame(frame.data);
        }
    }

    /// 主通道编码器是否已重试耗尽；返回可展示给用户的失败原因。
    fn main_encoder_failure(&self) -> Option<String> {
        let channel = self.channels.first()?;
        match channel.writer.state() {
            EncoderState::Failed {
                attempts,
                last_error,
            } => Some(format!(
                "标注编码器异常退出（重试 {attempts} 次）: {last_error}"
            )),
            _ => None,
        }
    }

    fn detection_loop(
        self: Arc<Self>,
        initial: Arc<RunPlans>,
        session_start_ms: i64,
        track_start_id: u32,
    ) {
        // 融合参数来自任务配置，而不是引擎里的硬编码默认值。
        let mut fusion = FusionEngine::new(initial.fusion_iou, initial.fusion_threshold);
        // 2.5s 容忍窗口：CPU 推理帧率低或火焰短暂被遮挡时不会立刻断轨重建 ID。
        let mut tracker = Tracker::with_start_id(2500, track_start_id);
        let mut last_pts: i64 = -1;
        let mut infer_ms_total = 0f64;
        let mut infer_count = 0u32;

        let mut plans = initial.plans.clone();
        let mut provenance = initial.provenance.clone();
        let mut generation = initial.generation;
        // 模型懒加载：首次推理时才初始化 ONNX Runtime
        let mut detectors = self.load_detectors(&plans);

        let (width, height) = (
            self.channels[0].display_width,
            self.channels[0].display_height,
        );
        let record_interval_ms = (1000.0 / self.engine.cfg.detection_record_fps.max(0.1)) as i64;
        let mut next_record_pts: i64 = i64::MIN / 2;
        // 连续失败达阈值即熔断：避免“画面冻结但任务永远 running”。
        let failure_threshold = fg_infer::breaker::DEFAULT_THRESHOLD.max(1);
        let mut consecutive_failures = vec![0u32; plans.len().max(1)];
        // 每个模型只给一次会话重建机会：避免在坏模型与备用会话之间反复“恢复-失败”。
        let mut rebuild_attempted = vec![false; plans.len().max(1)];
        // 活跃目标的统计回写间隔：长时间存在的目标也要看到最新的时长/置信度。
        let mut last_stats_at = Instant::now();
        let stats_interval = Duration::from_secs(5);
        // 追踪健康度日志：30s 一条，用来判断"画面有框但事件表没有"到底是
        // 匹配失败、还是目标只被检测到一帧。
        let mut last_track_log = Instant::now();
        let track_log_interval = Duration::from_secs(30);
        // 编码队列累计丢帧：两次巡检的差值就是这段窗口内“编码跟不上采集”的帧数。
        let mut last_encoder_drops: u64 = 0;
        // 主编码器健康巡检：失败后画面会静默冻结，2 秒内必须让任务转 failed。
        let mut last_encoder_health = Instant::now();

        // 规则与告警状态按会话独立：求值、去抖、升级都在检测线程内同步完成，
        // 只有持久化与对外发布走 tokio，避免阻塞采集/推理。
        let mut rule_engine = RuleEngine::new(Vec::new());
        // 续存会话告警编号从历史最大值之后继续，避免与上一轮告警同 ID 覆盖证据。
        let existing_alert_ids = self
            .engine
            .tokio
            .block_on(
                AlertRepository::from_database(self.engine.pool.clone())
                    .alert_ids_for_task(&self.task_id),
            )
            .unwrap_or_default();
        let alert_id_prefix = format!("alert-{}-", self.task_id);
        let max_alert_seq = existing_alert_ids
            .iter()
            .filter_map(|id| id.strip_prefix(&alert_id_prefix))
            .filter_map(|suffix| suffix.parse::<u64>().ok())
            .max()
            .unwrap_or(0);
        let mut alert_manager = AlertManager::with_next_id(AlertConfig::default(), max_alert_seq);
        // 目标首次出现时间：Enter 事件是权威来源，会话内 map 兜底跨帧保持。
        let mut first_seen: HashMap<u32, i64> = HashMap::new();
        let alert_tenant = self.alert_tenant();
        let mut last_rule_load = Instant::now();
        let mut last_rules_version = initial.config_version;
        let mut last_alert_tick = Instant::now();
        // 告警证据截图节流：同一规则同一目标每 `ALERT_SNAPSHOT_INTERVAL_SECS`（默认 5 秒）
        // 存一张带框截图，既能看到事发过程又不至于逐秒写满磁盘。
        let alert_shot_interval_ms = alert_snapshot_interval_ms();
        let mut last_alert_shot: HashMap<(String, u32), i64> = HashMap::new();
        // 初始规则加载失败不影响检测与录像，只是暂时没有告警。
        match load_enabled_rules(&self.engine) {
            Ok(rules) => {
                tracing::info!(
                    "[Alert] task={} 已加载规则 {} 条",
                    self.task_id,
                    rules.len()
                );
                rule_engine.set_rules(rules);
            }
            Err(err) => tracing::warn!(
                "[Alert] task={} 规则加载失败，告警暂不可用: {err:#}",
                self.task_id
            ),
        }

        while !self.stop.load(Ordering::Relaxed) {
            let Some(frame) = self.latest_frames[0].take_blocking(&self.stop) else {
                if self.stop.load(Ordering::Relaxed) {
                    break;
                }
                continue;
            };
            if frame.pts_ms == last_pts {
                continue;
            }
            last_pts = frame.pts_ms;

            // 每批取最新计划快照：只克隆 Arc，不长期持有读写锁。
            // 热更只替换计划与模型会话，不重启 FFmpeg/HLS、不清检测缓冲，
            // tracker 沿用旧实例，track_id 保持连续。
            let snapshot = self.run_plans.read().clone();
            if snapshot.generation != generation {
                plans = snapshot.plans.clone();
                provenance = snapshot.provenance.clone();
                detectors = self.load_detectors(&plans);
                consecutive_failures = vec![0u32; plans.len().max(1)];
                rebuild_attempted = vec![false; plans.len().max(1)];
                // 保留 FusionEngine 实例（光照 EMA 不重置），只更新融合参数。
                fusion.wbf_iou = snapshot.fusion_iou;
                fusion.default_threshold = snapshot.fusion_threshold;
                *self.registration.write() =
                    resolve_registration(&snapshot.detection_config, self.channels.len() > 1);
                generation = snapshot.generation;
                tracing::info!(
                    "[HotReload] task={} 已应用新计划 version={} models={}",
                    self.task_id,
                    snapshot.config_version,
                    provenance.models
                );
            }
            let observed_config_version = snapshot.config_version;
            drop(snapshot);

            if last_encoder_health.elapsed() >= Duration::from_secs(2) {
                last_encoder_health = Instant::now();
                if let Some(message) = self.main_encoder_failure() {
                    tracing::error!("[Stream] task={} {message}", self.task_id);
                    self.engine.fail_task(&self.task_id, &message);
                    self.stop.store(true, Ordering::Relaxed);
                    break;
                }
            }

            // 规则热加载：30s 周期或配置版本变化时重读；失败保留旧规则。
            if last_rule_load.elapsed() >= RULE_RELOAD_INTERVAL
                || observed_config_version != last_rules_version
            {
                match load_enabled_rules(&self.engine) {
                    Ok(rules) => {
                        let count = rules.len();
                        rule_engine.set_rules(rules);
                        tracing::info!(
                            "[Alert] task={} 规则已重载 count={count} version={observed_config_version}",
                            self.task_id
                        );
                    }
                    Err(err) => tracing::warn!(
                        "[Alert] task={} 规则重载失败，沿用旧规则: {err:#}",
                        self.task_id
                    ),
                }
                // 失败也推进版本/计时：否则每帧都会重试并阻塞检测线程，
                // 数据库不可用时表现为画面卡顿。下一次重试由 30s 周期兜底。
                last_rules_version = observed_config_version;
                last_rule_load = Instant::now();
            }

            // IR 只在时间窗内才参与双光推理：陈旧帧会让框落在错误的位置。
            let ir_frame = if self.latest_frames.len() > 1 {
                self.latest_frames[1]
                    .inner
                    .lock()
                    .clone()
                    .filter(|f| frames_within_skew(frame.pts_ms, f.pts_ms, &self.alignment))
            } else {
                None
            };

            // 双光配准：把 IR 帧 warp 到主路坐标系后再交给模型（RGBIR 双输入 / 纯 IR 单输入
            // 模型拿到的都是与主路对齐的 IR 画面，输出框自然落在主路坐标系里）。
            let registration = *self.registration.read();
            let warped_ir: Option<Vec<u8>> = match (&ir_frame, registration) {
                (Some(frame), Some(reg)) => {
                    Some(reg.ir_to_primary.warp_bgr(&frame.data, width, height))
                }
                _ => None,
            };
            let ir_input: Option<(&[u8], usize, usize)> = match (&warped_ir, &ir_frame) {
                (Some(buf), _) => Some((buf.as_slice(), width, height)),
                (None, Some(frame)) => Some((frame.data.as_slice(), width, height)),
                (None, None) => None,
            };

            let infer_started = Instant::now();
            let outcomes = run_models(
                &detectors,
                &frame,
                ir_input,
                width,
                height,
                crate::batching::batch_service(),
                &self.task_id,
            );
            let infer_elapsed_ms = infer_started.elapsed().as_millis() as u64;
            let mut per_model = Vec::with_capacity(outcomes.len());
            let mut fatal: Option<(usize, String)> = None;
            for (index, outcome) in outcomes.into_iter().enumerate() {
                infer_ms_total += outcome.elapsed_ms;
                infer_count += 1;
                if infer_count >= 30 {
                    tracing::info!(
                        "[Infer] 平均单帧耗时 {:.1}ms（{} 次）",
                        infer_ms_total / infer_count as f64,
                        infer_count
                    );
                    infer_ms_total = 0.0;
                    infer_count = 0;
                }
                match outcome.result {
                    Ok(mut detection) => {
                        consecutive_failures[index] = 0;
                        if let Some(plan) = plans.get(index) {
                            attach_model_sources(
                                plan,
                                &mut detection.detections,
                                &self.task_id,
                                frame.pts_ms,
                                outcome.elapsed_ms,
                            );
                        }
                        per_model.push(detection);
                    }
                    Err(err) => {
                        let failures = &mut consecutive_failures[index];
                        *failures += 1;
                        let model_name = plans
                            .get(index)
                            .map(|plan| plan.model_path.display().to_string())
                            .unwrap_or_default();
                        tracing::warn!(
                            "[Stream] 模型 {model_name} 推理失败（连续 {} 次）: {err}",
                            *failures
                        );
                        let unhealthy = detectors
                            .get(index)
                            .and_then(|entry| entry.as_ref())
                            .is_some_and(|(_, detector)| {
                                matches!(detector.health(), BreakerState::Unhealthy)
                            });
                        if should_fail_task(*failures, unhealthy, failure_threshold) {
                            fatal =
                                Some((index, format!("推理连续失败（模型 {model_name}）: {err}")));
                            break;
                        }
                    }
                }
            }

            if let Some((index, message)) = fatal {
                // 达阈值后先用运行时重建一次会话：成功则本帧继续，失败才让任务失败。
                let can_rebuild = !rebuild_attempted.get(index).copied().unwrap_or(true);
                let recovered = if !can_rebuild {
                    false
                } else {
                    rebuild_attempted[index] = true;
                    if let Some(plan) = plans.get(index) {
                        let frame_data = frame.data.as_slice();
                        let mut runtime = self.engine.runtime.lock();
                        let retry_started = Instant::now();
                        let retry =
                            runtime.infer_checked(&plan.model_path, plan.use_gpu, |detector| {
                                let ir_arg = if detector.is_rgbir { ir_input } else { None };
                                if plan_uses_ir_only(plan, detector.is_rgbir) {
                                    if let Some((bytes, iw, ih)) = ir_input {
                                        return detector.detect_checked(
                                            bytes,
                                            iw,
                                            ih,
                                            None,
                                            plan.threshold,
                                            &plan.label_mapping,
                                        );
                                    }
                                }
                                detector.detect_checked(
                                    frame_data,
                                    width,
                                    height,
                                    ir_arg,
                                    plan.threshold,
                                    &plan.label_mapping,
                                )
                            });
                        let retry_ms = retry_started.elapsed().as_secs_f64() * 1000.0;
                        drop(runtime);
                        match retry {
                            Ok(mut detections) => {
                                consecutive_failures[index] = 0;
                                attach_model_sources(
                                    plan,
                                    &mut detections,
                                    &self.task_id,
                                    frame.pts_ms,
                                    retry_ms,
                                );
                                let (rgbir, query_head) = detectors
                                    .get(index)
                                    .and_then(Option::as_ref)
                                    .map(|(_, d)| (d.is_rgbir, d.is_query_head))
                                    .unwrap_or((plan.is_rgbir, false));
                                per_model.push(ModelDetection {
                                    model_weight: plan.weight,
                                    detections,
                                    input_types: plan.input_types.clone(),
                                    is_rgbir: rgbir,
                                    is_query_head: query_head,
                                    per_class_config: plan.per_class_config.clone(),
                                });
                                tracing::warn!(
                                    "[Stream] 模型 {} 重建会话后恢复",
                                    plan.model_path.display()
                                );
                                true
                            }
                            Err(err) => {
                                tracing::error!(
                                    "[Stream] 模型 {} 重建后仍失败: {err:#}",
                                    plan.model_path.display()
                                );
                                false
                            }
                        }
                    } else {
                        false
                    }
                };
                if !recovered {
                    tracing::error!("[Stream] task={} {message}", self.task_id);
                    self.engine.fail_task(&self.task_id, &message);
                    self.stop.store(true, Ordering::Relaxed);
                    // 失败后主动结束采集与编码子进程，避免“画面冻结但 FFmpeg 还在跑”。
                    for channel in &self.channels {
                        channel.capture.stop();
                        channel.writer.stop();
                        if let Some(raw) = &channel.raw {
                            raw.stop();
                        }
                        if let Some(live) = &channel.live {
                            live.stop();
                        }
                    }
                    break;
                }
            }

            // MCDF 门控需要知道当前帧是否有真实红外成像输入（IR 帧在时间窗内才可用）。
            let fused = fusion.fuse(per_model, ir_input.is_some());
            crate::metrics::observe_detection(fused.len(), infer_elapsed_ms);
            let abs_ms = session_start_ms + frame.pts_ms;
            // 先更新跟踪得到 TrackedDetection，再推送实时框/落库，
            // 保证左侧画框和右侧事件使用同一个目标 ID。
            let (mut tracked, track_events) = tracker.update(&fused, abs_ms);
            for event in &track_events {
                self.persist_track_event(&provenance, event, abs_ms);
            }
            // 未确认候选不进画面也不进事件：它们只出现一帧，画出来就是"框有、列表没有"。
            // 确认发生在第二次命中，最多晚一帧（15fps 下 67ms）。
            let confirmed: HashSet<u32> = tracker.confirmed_ids().into_iter().collect();
            tracked.retain(|t| confirmed.contains(&t.track_id));

            // 目标首次出现时间：Enter 是权威来源；每帧按活跃集合清理，
            // 避免长时间运行后会话内 map 只增不减。
            for event in &track_events {
                if let TrackEvent::Enter(track) = event {
                    first_seen.insert(track.id, track.entered_at_ms);
                }
            }
            first_seen.retain(|id, _| confirmed.contains(id));

            // 规则求值：只对确认后的当前目标建快照，命中进入告警闭环。
            if !rule_engine.rules().is_empty() {
                let snapshot = build_snapshot(&self.task_id, abs_ms, &tracked, &first_seen);
                for mut hit in rule_engine.evaluate(&snapshot) {
                    // 命中时先抓取/追加证据截图（按规则+目标节流），时间线与截图一起入库。
                    let shot_added = self.attach_alert_snapshots(
                        &mut hit,
                        &snapshot,
                        &tracked,
                        &frame.data,
                        width,
                        height,
                        abs_ms,
                        &mut last_alert_shot,
                        alert_shot_interval_ms,
                    );
                    match alert_manager.ingest(&hit, abs_ms) {
                        AlertAction::Created(alert) | AlertAction::Escalated(alert) => {
                            self.publish_alert(&alert, &alert_tenant);
                            self.persist_alert_async(&alert);
                        }
                        // 普通合并只更新内存；带新证据截图时定向落库统计/证据字段，
                        // 不覆盖人工认领/进展/办结等状态。
                        AlertAction::Merged(alert) => {
                            if shot_added {
                                self.persist_alert_merge_async(&alert);
                            }
                        }
                    }
                }
            }

            // 每 10s 升级未处理告警。告警不会因目标暂时消失而自动办结：
            // 火情告警必须由值班员核实后选择处置结论并关闭，避免漏掉真实火情。
            if last_alert_tick.elapsed() >= ALERT_TICK_INTERVAL {
                last_alert_tick = Instant::now();
                for action in alert_manager.escalate(abs_ms) {
                    let alert = action.into_alert();
                    self.publish_alert(&alert, &alert_tenant);
                    self.persist_alert_async(&alert);
                }
            }

            if last_stats_at.elapsed() >= stats_interval {
                self.emit_track_stats(&provenance, &tracker, abs_ms);
                last_stats_at = Instant::now();
            }
            if last_track_log.elapsed() >= track_log_interval {
                let s = tracker.stats();
                tracing::info!(
                    "[Track] 活跃 {}（已确认 {} / 未确认 {}），累计新建 {} / 进入事件 {} / 未确认丢弃 {}，本帧检测 {}",
                    s.active,
                    s.confirmed,
                    s.pending,
                    s.created,
                    s.entered,
                    s.dropped,
                    fused.len()
                );
                // 有界编码队列丢帧说明编码器吞吐不足：只告警，不阻塞采集与检测。
                let encoder_drops: u64 = self
                    .channels
                    .iter()
                    .map(|channel| channel.writer.dropped_frames())
                    .sum();
                if encoder_drops > last_encoder_drops {
                    tracing::warn!(
                        "[Encode] task={} 标注编码队列丢帧 {}（累计 {}），编码吞吐低于采集帧率",
                        self.task_id,
                        encoder_drops - last_encoder_drops,
                        encoder_drops
                    );
                    last_encoder_drops = encoder_drops;
                }
                // 原始录制异常（重启耗尽）时把观看通道降级回烧框流，避免观看流跟着卡死。
                // 先把读锁结果落到局部变量，确保进入分支前读锁已释放（downgrade 要拿写锁）。
                let watch_is_raw = self.urls.read().watch_is_raw;
                if watch_is_raw
                    && self
                        .channels
                        .iter()
                        .any(|channel| channel.raw.as_ref().is_some_and(|raw| !raw.is_alive()))
                {
                    self.downgrade_watch();
                }
                // 主通道编码器重试耗尽后画面会静默冻结；任务必须转 failed，
                // 否则前端一直显示 running，用户只能看到不动的画面。
                if let Some(message) = self.main_encoder_failure() {
                    tracing::error!("[Stream] task={} {message}", self.task_id);
                    self.engine.fail_task(&self.task_id, &message);
                    self.stop.store(true, Ordering::Relaxed);
                    break;
                }
                last_track_log = Instant::now();
            }
            // 烧框只取"当前帧命中"的已确认目标：跟踪器为防抖会把丢失目标保留 2.5 秒
            // 才发 Leave 事件（`snapshot()` 包含这些丢失目标，但 bbox 停在最后位置），
            // 直接拿来画框会让目标消失后框还残留 2–3 秒。这里只保留最近 ≤350ms
            // 仍有命中的目标：快推理下允许漏检 1 帧不闪断，丢失后最多再停留一小拍。
            const ANNOTATION_HOLD_MS: i64 = 350;
            let annotations: Vec<AnnotationBox> = tracker
                .snapshot()
                .into_iter()
                .filter(|track| abs_ms.saturating_sub(track.last_seen_ms) <= ANNOTATION_HOLD_MS)
                .map(|track| annotation_from(&track))
                .collect();
            self.annotations.lock().push(frame.pts_ms, annotations);
            *self.last_annotation_at.lock() = Instant::now();
            self.emit_live_detections(&provenance, &tracked, abs_ms, frame.pts_ms);
            if advance_slot(frame.pts_ms, &mut next_record_pts, record_interval_ms) {
                self.persist_detections(&provenance, &tracked, abs_ms, frame.pts_ms);
            }
        }

        let now = now_epoch_ms();
        for event in tracker.flush(now) {
            self.persist_track_event(&provenance, &event, now);
        }
    }

    /// 加载（或按热更后的计划重新加载）模型会话；返回与 `plans` 对齐的列表，
    /// 单个模型加载失败只占位 `None`，不影响其它模型。
    fn load_detectors(
        &self,
        plans: &[ModelPlan],
    ) -> Vec<Option<(ModelPlan, Arc<fg_infer::detector::Detector>)>> {
        let mut detectors = Vec::with_capacity(plans.len());
        for plan in plans {
            let mut runtime = self.engine.runtime.lock();
            match runtime.detector(&plan.model_path, plan.use_gpu) {
                Ok(det) => detectors.push(Some((plan.clone(), det))),
                Err(err) => {
                    tracing::error!("[Stream] 模型加载失败 {}: {err}", plan.model_path.display());
                    detectors.push(None);
                }
            }
        }
        detectors
    }

    /// 实时检测框：每帧推送给前端，用于画面叠加与同步。
    ///
    /// 即使本帧没有目标也要推送空批次：前端靠这条消息判断检测链路是否存活，
    /// 只在有目标时才发会让空场景被误判为“检测恢复中”。
    fn emit_live_detections(
        &self,
        prov: &RunProvenance,
        detections: &[TrackedDetection],
        abs_ms: i64,
        media_pts_ms: i64,
    ) {
        let boxes: Vec<serde_json::Value> = detections
            .iter()
            .map(|d| {
                let detection = &d.detection;
                serde_json::json!({
                    "x": detection.bbox[0],
                    "y": detection.bbox[1],
                    "w": detection.bbox[2] - detection.bbox[0],
                    "h": detection.bbox[3] - detection.bbox[1],
                    "conf": detection.confidence,
                    "label": detection.class_name,
                    "track_id": d.track_id,
                    // 逐模型溯源：前端/排障可以直接看到框由哪个模型给出。
                    "sources": &detection.sources,
                })
            })
            .collect();

        // 框的坐标系是采集管线分辨率（未必等于原始流分辨率，RTSP 原始流多为 -c copy），
        // 前端按这两个值把框缩放到实际视频尺寸，避免分辨率不同时叠框偏移。
        let (frame_width, frame_height) = self
            .channels
            .first()
            .map(|c| (c.display_width, c.display_height))
            .unwrap_or((0, 0));

        self.engine.bus.publish(
            &self.bus_topic,
            serde_json::json!({
                "type": "detection",
                "batch": [{
                    "timestamp": media_pts_ms as f64 / 1000.0,
                    "timestamp_ms": abs_ms,
                    // 与画面同一媒体时间线：前端用 media_pts_ms 对齐，frame_pts_ms 保留原始帧 PTS。
                    "media_pts_ms": media_pts_ms,
                    "frame_pts_ms": media_pts_ms,
                    "frame_width": frame_width,
                    "frame_height": frame_height,
                    "wall_clock": now_epoch_ms() as f64 / 1000.0,
                    "boxes": boxes,
                    "is_history": false,
                    "model_id": prov.model_id.as_str(),
                    "model_version": prov.model_version.as_str(),
                    "modality": prov.modality,
                    "backend": prov.backend,
                    "output_kind": prov.output_kind,
                }]
            }),
        );
    }

    /// 检测记录落库：按 `DETECTION_RECORD_FPS` 抽样，避免 24 小时运行把
    /// detection_records 写成千万级行；实时框仍保持完整帧率。
    fn persist_detections(
        &self,
        prov: &RunProvenance,
        detections: &[TrackedDetection],
        abs_ms: i64,
        media_pts_ms: i64,
    ) {
        if detections.is_empty() {
            return;
        }
        let iso = ms_to_iso(abs_ms);
        let mut records = Vec::with_capacity(detections.len());
        let mut rows = Vec::with_capacity(detections.len());
        for d in detections {
            let detection = &d.detection;
            let id = Uuid::new_v4().to_string();
            // 逐模型溯源优先；旧调用方没有来源时回落到任务级溯源。
            let (model_id, model_version, modality, backend) =
                summarize_sources(&detection.sources).unwrap_or_else(|| {
                    (
                        prov.model_id.clone(),
                        prov.model_version.clone(),
                        prov.modality.to_string(),
                        prov.backend.to_string(),
                    )
                });
            records.push(serde_json::json!({
                "id": id,
                "class_name": detection.class_name,
                "confidence": detection.confidence,
                "box": detection.bbox.to_vec(),
                "detected_at": iso,
                "timestamp_ms": abs_ms,
                "media_pts_ms": media_pts_ms,
                "model_id": model_id.as_str(),
                "model_version": model_version.as_str(),
                "modality": modality.as_str(),
                "backend": backend.as_str(),
                "output_kind": prov.output_kind,
                "sources": &detection.sources,
            }));
            rows.push(DetectionInsert {
                task_id: self.task_id.clone(),
                id,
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
                output_kind: prov.output_kind.to_string(),
            });
        }
        self.engine.bus.publish(
            &self.bus_topic,
            serde_json::json!({ "type": "record_event", "records": records }),
        );
        self.engine.enqueue_records(RecordJob::Detections(rows));
    }

    fn persist_track_event(&self, prov: &RunProvenance, event: &TrackEvent, now_ms: i64) {
        let (kind, track) = match event {
            TrackEvent::Enter(t) => ("enter", t),
            TrackEvent::Leave(t) => ("leave", t),
        };
        let entered_at_ms = track.entered_at_ms;
        let left_at_ms = if kind == "leave" { Some(now_ms) } else { None };
        let duration = if kind == "leave" {
            (now_ms - track.entered_at_ms).max(0)
        } else {
            0
        };
        // 一个目标只占一行：Enter 插入、Leave 更新同一行。
        // 若每次事件都用新 UUID，“活跃目标”会只增不减，面板里目标永远不结束。
        let id = format!("{}-{}", self.task_id, track.id);
        let (model_id, model_version, modality, backend, models) =
            track_source_columns(prov, &track.sources);
        let payload = serde_json::json!({
            "id": id,
            "track_id": track.id,
            "event_type": kind,
            "class_name": track.class_name,
            "confidence": track.max_confidence,
            "box": track.bbox.to_vec(),
            "entered_at": ms_to_iso(entered_at_ms),
            "left_at": left_at_ms.map(ms_to_iso),
            "duration_ms": duration,
            "max_confidence": track.max_confidence,
            "avg_confidence": track.avg_confidence(),
            "update_count": track.updates,
            "sources": &track.sources,
        });
        self.engine.bus.publish(
            &self.bus_topic,
            serde_json::json!({ "type": "track_event", "event": payload }),
        );

        self.engine
            .enqueue_records(RecordJob::Track(Box::new(TrackInsert {
                task_id: self.task_id.clone(),
                id,
                track_id: track.id as i64,
                event_type: kind.to_string(),
                class_name: track.class_name.clone(),
                confidence: track.max_confidence as f64,
                bbox_json: serde_json::to_string(&track.bbox.to_vec())
                    .unwrap_or_else(|_| "[]".into()),
                entered_at: entered_at_ms,
                left_at: left_at_ms,
                duration_ms: duration,
                avg_confidence: track.avg_confidence() as f64,
                update_count: track.updates as i64,
                model_id,
                model_version,
                modality,
                backend,
                output_kind: prov.output_kind.to_string(),
                models,
            })));
    }

    /// 周期把活跃目标的累计统计写回同一行，避免右侧列表一直停留在 Enter 时的快照。
    fn emit_track_stats(&self, prov: &RunProvenance, tracker: &Tracker, now_ms: i64) {
        for track in tracker.snapshot() {
            let (model_id, model_version, modality, backend, models) =
                track_source_columns(prov, &track.sources);
            self.engine
                .enqueue_records(RecordJob::Track(Box::new(TrackInsert {
                    task_id: self.task_id.clone(),
                    id: format!("{}-{}", self.task_id, track.id),
                    track_id: track.id as i64,
                    event_type: "update".into(),
                    class_name: track.class_name.clone(),
                    confidence: track.max_confidence as f64,
                    bbox_json: serde_json::to_string(&track.bbox.to_vec())
                        .unwrap_or_else(|_| "[]".into()),
                    entered_at: track.entered_at_ms,
                    left_at: None,
                    duration_ms: (now_ms - track.entered_at_ms).max(0),
                    avg_confidence: track.avg_confidence() as f64,
                    update_count: track.updates as i64,
                    model_id,
                    model_version,
                    modality,
                    backend,
                    output_kind: prov.output_kind.to_string(),
                    models,
                })));
        }
    }

    /// 告警对外的租户标识。
    ///
    /// 当前用任务属主 `user_id` 代理 `org_id`：组织树落地后改为任务的
    /// `org_id`，主题名 `alert.{tenant}` 的契约不变。
    fn alert_tenant(&self) -> String {
        let repo = TaskRepository::from_database(self.engine.pool.clone());
        self.engine
            .tokio
            .block_on(repo.owner_id(&self.task_id))
            .ok()
            .flatten()
            .unwrap_or_else(|| self.task_id.clone())
    }

    /// 发布告警：类型化 `TaskAlertEvent` 到 `alert.{tenant}`，
    /// 并在 `detections:{task}` 上追加一条 WS 兼容消息（前端可忽略）。
    fn publish_alert(&self, alert: &Alert, tenant: &str) {
        let event = crate::alerts::to_task_alert_event(alert, tenant);
        let Ok(value) = serde_json::to_value(&event) else {
            tracing::warn!("[Alert] 告警事件序列化失败 alert={}", alert.id);
            return;
        };
        self.engine
            .bus
            .publish(&fg_contracts::events::topics::alert(tenant), value.clone());
        self.engine.bus.publish(
            &self.bus_topic,
            serde_json::json!({ "type": "alert", "alert": value }),
        );
    }

    /// 为规则命中的目标截取带检测框的现场图，并把证据条目追加到 `hit.evidence`。
    ///
    /// 同一 `(规则, 目标轨迹)` 在间隔内只截一张；返回本次是否新增了截图条目
    /// （调用方据此决定合并告警是否需要落库）。
    #[allow(clippy::too_many_arguments)]
    fn attach_alert_snapshots(
        &self,
        hit: &mut RuleHit,
        snapshot: &DetectionSnapshot,
        tracked: &[TrackedDetection],
        bgr: &[u8],
        width: usize,
        height: usize,
        abs_ms: i64,
        last_shot: &mut HashMap<(String, u32), i64>,
        interval_ms: i64,
    ) -> bool {
        let frame_len = width.saturating_mul(height).saturating_mul(3);
        if width == 0 || height == 0 || bgr.len() < frame_len {
            return false;
        }
        let due: Vec<&SnapshotTarget> = snapshot
            .targets
            .iter()
            .filter(|target| {
                hit.track_ids.contains(&target.track_id)
                    && last_shot
                        .get(&(hit.rule_id.clone(), target.track_id))
                        .map(|last| abs_ms.saturating_sub(*last) >= interval_ms)
                        .unwrap_or(true)
            })
            .collect();
        if due.is_empty() {
            let matched = snapshot
                .targets
                .iter()
                .filter(|target| hit.track_ids.contains(&target.track_id))
                .count();
            if matched == 0 {
                tracing::warn!(
                    "[Alert] task={} 命中目标不在快照中 rule={} tracks={:?} snapshot_targets={}",
                    self.task_id,
                    hit.rule_id,
                    hit.track_ids,
                    snapshot.targets.len()
                );
            }
            return false;
        }

        let dir = self
            .engine
            .cfg
            .video_storage_dir
            .join(&self.task_id)
            .join("alert_snapshots");
        if let Err(err) = std::fs::create_dir_all(&dir) {
            tracing::warn!("[Alert] 创建告警截图目录失败 {}: {err}", dir.display());
            return false;
        }
        let mut canvas = bgr[..frame_len].to_vec();
        let boxes: Vec<AnnotationBox> = tracked
            .iter()
            .map(|item| AnnotationBox {
                xyxy: item.detection.bbox,
                class_name: item.detection.class_name.clone(),
                confidence: item.detection.confidence,
                track_id: Some(item.track_id),
            })
            .collect();
        if !boxes.is_empty() {
            draw_detections(&mut canvas, width, height, &boxes);
        }
        // BGR24 → RGB24 后再做 JPEG 编码（标注模块/采集管线都是 BGR 顺序）。
        let rgb: Vec<u8> = canvas
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|pixel| [pixel[2], pixel[1], pixel[0]])
            .collect();
        let Some(image_buf) = image::RgbImage::from_raw(width as u32, height as u32, rgb) else {
            return false;
        };
        let mut encoded: Vec<u8> = Vec::new();
        {
            use image::ImageEncoder as _;
            let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut encoded, 78);
            if let Err(err) = encoder.write_image(
                &image_buf,
                width as u32,
                height as u32,
                image::ExtendedColorType::Rgb8,
            ) {
                tracing::warn!("[Alert] 告警截图编码失败: {err}");
                return false;
            }
        }
        let safe_rule: String = hit
            .rule_id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
            .take(40)
            .collect();
        let file = format!(
            "{}_{}_t{}.jpg",
            abs_ms,
            if safe_rule.is_empty() {
                "rule"
            } else {
                safe_rule.as_str()
            },
            due[0].track_id
        );
        let path = dir.join(&file);
        if let Err(err) = std::fs::write(&path, &encoded) {
            tracing::warn!("[Alert] 写入告警截图失败 {}: {err}", path.display());
            return false;
        }
        for target in due.iter().take(8) {
            let entry = serde_json::json!({
                "at_ms": abs_ms,
                "track_id": target.track_id,
                "class_name": target.class_name,
                "confidence": target.confidence,
                "center": [target.bbox_center.0, target.bbox_center.1],
                "file": file,
            });
            hit.evidence.push(format!("shot|{}", entry));
            last_shot.insert((hit.rule_id.clone(), target.track_id), abs_ms);
        }
        // 长跑任务轨迹很多，定期清掉很久未再命中的节流记录。
        if last_shot.len() > 1024 {
            last_shot.retain(|_, last| abs_ms.saturating_sub(*last) < 600_000);
        }
        true
    }

    /// 异步持久化“去重合并”的统计与证据（不触碰人工处置状态）。
    fn persist_alert_merge_async(&self, alert: &Alert) {
        let id = alert.id.clone();
        let severity = severity_text(alert.severity).to_string();
        let escalation_level = i64::from(alert.escalation_level);
        let hit_count = alert.hit_count as i64;
        let evidence_json = serde_json::to_string(&alert.evidence).unwrap_or_else(|_| "[]".into());
        let repo = AlertRepository::from_database(self.engine.pool.clone());
        self.engine.tokio.spawn(async move {
            if let Err(err) = repo
                .update_merge_stats(&id, &severity, escalation_level, hit_count, &evidence_json)
                .await
            {
                tracing::warn!("[Alert] 合并证据持久化失败 id={id}: {err}");
            }
        });
    }

    /// 异步持久化告警，不阻塞检测线程；失败只告警不影响主链路。
    fn persist_alert_async(&self, alert: &Alert) {
        let record = alert_record(alert);
        let repo = AlertRepository::from_database(self.engine.pool.clone());
        self.engine.tokio.spawn(async move {
            if let Err(err) = repo.upsert(&record).await {
                tracing::warn!("[Alert] 持久化失败 id={}: {err}", record.id);
            }
        });
    }

    /// 订阅某一路通道的低延迟直播（`channel`: 0=主路/RGB，1=IR）。
    pub fn live_join(&self, channel: usize) -> Option<LiveJoin> {
        let ch = self.channels.get(channel)?;
        ch.live.as_ref().map(|live| live.join())
    }

    pub fn has_live(&self, channel: usize) -> bool {
        self.channels
            .get(channel)
            .map(|ch| ch.live.is_some())
            .unwrap_or(false)
    }

    pub fn publish_status(&self, status: &str, message: &str) {
        let mut payload = serde_json::json!({
            "type": status,
            "status": status,
            "message": message,
            "server_time": now_epoch_ms(),
        });
        if status == "running" {
            // 旧字段 `hls_url` 指向观看流（烧框流优先），新增 `annotated_hls_url` 给证据/回放。
            // `watch_mode` 让前端判断是否需要自己叠框（raw）还是画面已烧框（annotated）。
            let urls = self.urls.read().clone();
            payload["hls_url"] = serde_json::json!(urls.watch.clone());
            payload["annotated_hls_url"] = serde_json::json!(urls.annotated.clone());
            payload["watch_mode"] = serde_json::json!(if urls.watch_is_raw {
                "raw"
            } else {
                "annotated"
            });
            payload["webrtc_url"] = serde_json::json!("");
        }
        // 同时写入进程内状态快照：页面晚于任务启动时，WS 热启动消息从这里取
        // 准确的观看/证据地址，而不是猜测通道文件名。
        self.engine.bus.set_status(
            &self.task_id,
            serde_json::json!({
                "status": status,
                "message": message,
                "hls_url": if status == "running" { payload.get("hls_url").cloned() } else { None },
                "annotated_hls_url": if status == "running" { payload.get("annotated_hls_url").cloned() } else { None },
                "watch_mode": if status == "running" { payload.get("watch_mode").cloned() } else { None },
            }),
        );
        self.engine.bus.publish(&self.bus_topic, payload);
    }

    /// 原始录制不可用时把观看通道降级回烧框流，并重新下发状态。
    ///
    /// 原始录制只是证据通道：它挂掉不应该让观看流跟着黑屏/卡死。
    fn downgrade_watch(&self) {
        let mut urls = self.urls.write();
        if !urls.watch_is_raw {
            return;
        }
        urls.watch = urls.annotated.clone();
        urls.watch_is_raw = false;
        drop(urls);
        tracing::warn!(
            "[Stream] task={} 原始录制不可用，观看通道降级为烧框流",
            self.task_id
        );
        self.publish_status("running", "");
    }

    pub fn stop(&self) {
        if self.metrics_active.swap(false, Ordering::Relaxed) {
            crate::metrics::dec_active_streams();
        }
        self.stop.store(true, Ordering::Relaxed);
        for channel in &self.channels {
            channel.capture.stop();
        }
        for handle in self.threads.lock().drain(..) {
            let _ = handle.join();
        }
        for channel in &self.channels {
            channel.writer.stop();
            if let Some(raw) = &channel.raw {
                raw.stop();
            }
            if let Some(live) = &channel.live {
                live.stop();
            }
        }

        let media = self.engine.media.clone();
        let task_id = self.task_id.clone();
        let channels = self.channels.len();
        let _ = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build();
            if let Ok(rt) = rt {
                rt.block_on(async move {
                    for i in 0..channels {
                        media.unregister_proxy(&task_id, i).await;
                    }
                });
            }
        });

        // 任务状态由调用方决定：停止写 pending、删除直接删行。
        // 这里不再无条件写 pending，避免异步更新覆盖调用方的状态。
        tracing::info!("[Stream] 任务 {} 已停止采集", self.task_id);
    }
}

impl Drop for StreamSession {
    fn drop(&mut self) {
        // 未走 stop（任务失败后直接丢弃）也要结束热加载 watcher。
        self.stop.store(true, Ordering::Relaxed);
        // 未走 stop（任务失败后直接丢弃）也要把活跃流仪表减回去。
        if self.metrics_active.swap(false, Ordering::Relaxed) {
            crate::metrics::dec_active_streams();
        }
    }
}

/// 从存储加载启用规则；单条 JSON 损坏只跳过该条，不影响其余规则。
///
/// 检测线程是普通 std 线程，不在 tokio 异步上下文中，可以安全 `block_on`；
/// 查询只读单表，耗时毫秒级，最长 30 秒一次。
fn load_enabled_rules(engine: &Engine) -> anyhow::Result<Vec<RuleDefinition>> {
    let repo = RuleRepository::from_database(engine.pool.clone());
    let rows = engine.tokio.block_on(repo.list(true))?;
    let mut rules = Vec::with_capacity(rows.len());
    for row in rows {
        match serde_json::from_str::<RuleDefinition>(&row.config_json) {
            Ok(mut rule) => {
                // 列字段是权威值：config_json 可能来自旧版本或人工编辑。
                rule.id = row.id;
                rule.name = row.name;
                rule.enabled = row.enabled != 0;
                rules.push(rule);
            }
            Err(err) => tracing::warn!("[Alert] 规则 {} 配置解析失败，已跳过: {err}", row.id),
        }
    }
    Ok(rules)
}

/// 由当前确认目标与首次出现时间构建规则快照（纯函数，便于单测）。
fn build_snapshot(
    task_id: &str,
    at_ms: i64,
    tracked: &[TrackedDetection],
    first_seen: &HashMap<u32, i64>,
) -> DetectionSnapshot {
    let targets = tracked
        .iter()
        .map(|item| {
            let bbox = item.detection.bbox;
            SnapshotTarget::new(
                item.track_id,
                item.detection.class_name.clone(),
                item.detection.confidence,
                (
                    (bbox[0] + bbox[2]) as f32 * 0.5,
                    (bbox[1] + bbox[3]) as f32 * 0.5,
                ),
                first_seen.get(&item.track_id).copied().unwrap_or(at_ms),
                at_ms,
            )
        })
        .collect();
    DetectionSnapshot::new(task_id, at_ms, targets)
}

/// 告警内存对象 → 数据库行；证据链只保存文本，不落检测框。
fn alert_record(alert: &Alert) -> AlertRecord {
    AlertRecord {
        id: alert.id.clone(),
        dedupe_key: alert.dedupe_key.clone(),
        rule_id: alert.rule_id.clone(),
        task_id: alert.task_id.clone(),
        severity: severity_text(alert.severity).to_string(),
        status: alert_status_text(alert.status).to_string(),
        created_at_ms: alert.created_at_ms,
        updated_at_ms: alert.updated_at_ms,
        escalation_level: i64::from(alert.escalation_level),
        hit_count: alert.hit_count as i64,
        evidence_json: serde_json::to_string(&alert.evidence).unwrap_or_else(|_| "[]".into()),
        acked_by: alert.acked_by.clone().unwrap_or_default(),
        resolved_at_ms: alert.resolved_at_ms.unwrap_or(0),
    }
}

/// 与 `Severity` 的 snake_case 序列化保持一致。
fn severity_text(severity: Severity) -> &'static str {
    match severity {
        Severity::Info => "info",
        Severity::Warning => "warning",
        Severity::Critical => "critical",
    }
}

/// 与 `AlertStatus` 的 snake_case 序列化保持一致。
fn alert_status_text(status: AlertStatus) -> &'static str {
    match status {
        AlertStatus::New => "new",
        AlertStatus::Acked => "acked",
        AlertStatus::Investigating => "investigating",
        AlertStatus::Resolved => "resolved",
    }
}

/// 同一规则同一目标两次告警证据截图的最小间隔；`ALERT_SNAPSHOT_INTERVAL_SECS` 默认 5 秒。
fn alert_snapshot_interval_ms() -> i64 {
    std::env::var("ALERT_SNAPSHOT_INTERVAL_SECS")
        .ok()
        .and_then(|value| value.trim().parse::<i64>().ok())
        .map(|secs| secs.max(1).saturating_mul(1000))
        .unwrap_or(5_000)
}

/// 把跟踪产物转成标注层输入：只在这里合并检测框与 track_id。
fn annotation_from(track: &Track) -> AnnotationBox {
    AnnotationBox {
        xyxy: track.bbox,
        class_name: track.class_name.clone(),
        confidence: track.max_confidence,
        track_id: Some(track.id),
    }
}

/// 多模型并发推理：每个模型一个独立会话，串行执行会让 2 个模型的耗时直接叠加。
/// 按目标帧率做“相位累加”抽帧。
///
/// 直接用 `pts - last >= interval` 会在 15fps → 10fps 时退化成 7.5fps
/// （0/133/266…平均 133ms），导致 HLS 媒体时间比墙钟慢 25%，
/// 最终表现为播放器延迟越来越大、周期性触发 HLS 追帧卡顿。
fn advance_slot(pts: i64, next: &mut i64, interval_ms: i64) -> bool {
    let interval = interval_ms.max(1);
    if *next == i64::MIN / 2 {
        *next = pts;
    }
    if pts < *next {
        return false;
    }
    *next += interval;
    // 源时间戳跳跃时不要补发一串旧帧，直接对齐到下一帧之后。
    if *next <= pts {
        *next = pts + interval;
    }
    true
}

/// 为一次模型推理构造溯源并挂到该模型产出的每个检测框上。
///
/// `run_id` 由“任务 + 媒体时间 + 模型”组成：同一帧同一模型唯一，
/// 既能和审计/指标关联，又不需要为每帧引入额外的随机数开销。
fn attach_model_sources(
    plan: &ModelPlan,
    detections: &mut [Detection],
    task_id: &str,
    media_pts_ms: i64,
    latency_ms: f64,
) {
    let provenance = Provenance {
        model_id: plan.model_id.clone(),
        // 模型版本暂用构建版本：模型元数据里的版本字段接入后再替换。
        model_version: env!("CARGO_PKG_VERSION").to_string(),
        modality: if plan.is_rgbir { "rgbir" } else { "rgb" }.to_string(),
        backend: BackendKind::InProcess,
        run_id: format!("{task_id}:{media_pts_ms}:{}", plan.model_id),
        latency_ms: latency_ms as f32,
        worker_id: None,
    };
    for detection in detections {
        detection.attach_source(provenance.clone());
    }
}

/// 跟踪事件的溯源列：来源优先，`models` 与 `model_id` 都写成参与模型列表。
fn track_source_columns(
    prov: &RunProvenance,
    sources: &[Provenance],
) -> (String, String, String, String, String) {
    match summarize_sources(sources) {
        Some((model_id, version, modality, backend)) => {
            let models = model_id.clone();
            (model_id, version, modality, backend, models)
        }
        None => (
            prov.model_id.clone(),
            prov.model_version.clone(),
            prov.modality.to_string(),
            prov.backend.to_string(),
            prov.models.clone(),
        ),
    }
}

/// 单个模型的推理结果；错误作为数据保留，便于按模型统计连续失败。
struct ModelOutcome {
    elapsed_ms: f64,
    result: Result<ModelDetection, String>,
}

fn run_models(
    detectors: &[Option<(ModelPlan, Arc<fg_infer::detector::Detector>)>],
    frame: &CapturedFrame,
    ir_input: Option<(&[u8], usize, usize)>,
    width: usize,
    height: usize,
    batch: Option<&BatchService>,
    stream_id: &str,
) -> Vec<ModelOutcome> {
    // 批处理要把帧交给 worker 线程，必须拥有数据；只在开启批处理时整帧拷一次，
    // 同一帧的所有模型请求共享同一个 `Arc`，不会按模型重复拷贝。
    let shared_rgb = batch.map(|_| Arc::new(frame.data.clone()));
    // IR 帧只有双光模型 / 纯 IR 单输入模型会用到：没有这类模型时不复制，避免每帧白拷一份。
    let needs_ir = detectors
        .iter()
        .flatten()
        .any(|(plan, detector)| detector.is_rgbir || plan_uses_ir_only(plan, detector.is_rgbir));
    let shared_ir = if batch.is_some() && needs_ir {
        ir_input.map(|(bytes, iw, ih)| (Arc::new(bytes.to_vec()), iw, ih))
    } else {
        None
    };

    let work = |plan: &ModelPlan, detector: &Arc<fg_infer::detector::Detector>| -> ModelOutcome {
        let started = Instant::now();
        let ir_only = plan_uses_ir_only(plan, detector.is_rgbir);
        // 批服务不可用（队列满/预算拒绝/关闭）时回退直调；关闭时完全不进批路径。
        let (result, batch_error) = batch_or_direct(
            batch,
            |service| {
                let primary = shared_rgb
                    .as_ref()
                    .ok_or_else(|| BatchCallError::Unavailable("缺少可共享的帧数据".to_string()))?;
                let payload = build_batch_payload(
                    plan,
                    detector,
                    primary,
                    shared_ir.as_ref(),
                    ir_only,
                    width,
                    height,
                );
                let detections = service.infer_one(
                    (plan.model_path.clone(), plan.use_gpu),
                    Arc::clone(detector),
                    stream_id,
                    payload,
                    0,
                )?;
                Ok(Ok(model_detection(plan, detector, detections)))
            },
            || direct_detect(plan, detector, frame, ir_input, width, height),
        );
        if let (Some(error), Some(service)) = (&batch_error, batch) {
            let total = service.stats().fallbacks;
            if total == 1 || total.is_multiple_of(100) {
                tracing::warn!(
                    "[Batch] task={stream_id} 批处理不可用，回退直调（累计 {total} 次）: {error}"
                );
            }
        }
        ModelOutcome {
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            result,
        }
    };

    if detectors.len() <= 1 {
        return detectors
            .iter()
            .flatten()
            .map(|(plan, detector)| work(plan, detector))
            .collect();
    }

    use rayon::prelude::*;
    fg_infer::runtime::model_pool().install(|| {
        detectors
            .par_iter()
            .flatten()
            .map(|(plan, detector)| work(plan, detector))
            .collect()
    })
}

/// 直调 Detector：批处理关闭或失败时的原有路径。
fn direct_detect(
    plan: &ModelPlan,
    detector: &fg_infer::detector::Detector,
    frame: &CapturedFrame,
    ir_input: Option<(&[u8], usize, usize)>,
    width: usize,
    height: usize,
) -> Result<ModelDetection, String> {
    // 纯 IR 单输入模型直接吃 IR 画面（已配准时为 warp 到主路坐标系的版本），
    // 输出框落在主路坐标系，才能与其他主路模型做 WBF 融合。
    if plan_uses_ir_only(plan, detector.is_rgbir) {
        if let Some((bytes, iw, ih)) = ir_input {
            return detector
                .detect_checked(bytes, iw, ih, None, plan.threshold, &plan.label_mapping)
                .map(|detections| model_detection(plan, detector, detections))
                .map_err(|err| format!("{err:#}"));
        }
    }
    let ir_arg = if detector.is_rgbir { ir_input } else { None };
    detector
        .detect_checked(
            &frame.data,
            width,
            height,
            ir_arg,
            plan.threshold,
            &plan.label_mapping,
        )
        .map(|detections| model_detection(plan, detector, detections))
        .map_err(|err| format!("{err:#}"))
}

fn model_detection(
    plan: &ModelPlan,
    detector: &fg_infer::detector::Detector,
    detections: Vec<Detection>,
) -> ModelDetection {
    ModelDetection {
        model_weight: plan.weight,
        detections,
        input_types: plan.input_types.clone(),
        is_rgbir: detector.is_rgbir,
        is_query_head: detector.is_query_head,
        per_class_config: plan.per_class_config.clone(),
    }
}

/// 构造批请求载荷：RGB/IR 帧用 `Arc` 共享，阈值与类别映射来自模型计划。
fn build_batch_payload(
    plan: &ModelPlan,
    detector: &fg_infer::detector::Detector,
    primary: &Arc<Vec<u8>>,
    ir: Option<&(Arc<Vec<u8>>, usize, usize)>,
    ir_only: bool,
    width: usize,
    height: usize,
) -> BatchPayload {
    let ir_payload = if detector.is_rgbir {
        ir.map(|(bytes, ir_width, ir_height)| IrPayload {
            width: u32::try_from(*ir_width).unwrap_or(0),
            height: u32::try_from(*ir_height).unwrap_or(0),
            bytes: Arc::clone(bytes),
        })
    } else {
        None
    };
    // 纯 IR 单输入模型：主输入换成 IR 画面（已配准时是 warp 后的版本）。
    let (bytes, in_w, in_h) = if ir_only {
        match ir {
            Some((bytes, ir_width, ir_height)) => (Arc::clone(bytes), *ir_width, *ir_height),
            None => (Arc::clone(primary), width, height),
        }
    } else {
        (Arc::clone(primary), width, height)
    };
    BatchPayload {
        width: u32::try_from(in_w).unwrap_or(0),
        height: u32::try_from(in_h).unwrap_or(0),
        channels: 3,
        bytes,
        ir: ir_payload,
        conf: plan.threshold,
        label_mapping: Arc::new(plan.label_mapping.clone()),
    }
}

/// 连续失败达阈值、或运行时已标记不健康时，让任务失败。
fn should_fail_task(consecutive_failures: u32, unhealthy: bool, threshold: u32) -> bool {
    unhealthy || consecutive_failures >= threshold.max(1)
}

/// 线程崩溃必须留痕：默认 panic 只会静默结束线程，表现为“画面不动但状态还 running”。
fn spawn_guarded<F>(name: &str, engine: Arc<Engine>, task_id: String, f: F) -> JoinHandle<()>
where
    F: FnOnce() + Send + 'static,
{
    let label = name.to_string();
    std::thread::spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        if let Err(err) = result {
            let message = err
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| err.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown panic".to_string());
            tracing::error!("[Stream] 线程 {label} 崩溃: {message}");
            engine.fail_task(&task_id, &format!("内部线程 {label} 崩溃: {message}"));
        }
    })
}

#[cfg(test)]
mod tests {
    use super::{
        advance_slot, alert_record, alert_status_text, build_snapshot, latest_annotation,
        parse_draw_ir_boxes, pick_annotation, severity_text, should_fail_task, stream_urls,
        AnnotationTimeline, ANNOTATION_BUFFER_CAPACITY,
    };
    use crate::alerts::{Alert, AlertStatus};
    use fg_contracts::events::Severity;
    use fg_domain::Detection;
    use fg_infer::tracking::TrackedDetection;
    use fg_media::annotate::AnnotationBox;

    fn boxes(n: usize) -> Vec<AnnotationBox> {
        (0..n)
            .map(|i| AnnotationBox {
                xyxy: [i as i32, 0, 10, 10],
                class_name: "fire".to_string(),
                confidence: 0.9,
                track_id: Some(i as u32),
            })
            .collect()
    }

    fn tracked(
        track_id: u32,
        class_name: &str,
        bbox: [i32; 4],
        confidence: f32,
    ) -> TrackedDetection {
        TrackedDetection {
            detection: Detection {
                bbox,
                confidence,
                class_name: class_name.to_string(),
                ..Default::default()
            },
            track_id,
        }
    }

    #[test]
    fn snapshot_uses_track_geometry_and_first_seen_map() {
        let tracked = vec![
            tracked(7, "fire", [0, 0, 10, 20], 0.9),
            tracked(9, "smoke", [20, 10, 40, 50], 0.4),
        ];
        let mut first_seen = std::collections::HashMap::new();
        first_seen.insert(7, 1_000);

        let snapshot = build_snapshot("task-1", 5_000, &tracked, &first_seen);
        assert_eq!(snapshot.task_id, "task-1");
        assert_eq!(snapshot.at_ms, 5_000);
        assert_eq!(snapshot.targets.len(), 2);
        assert_eq!(snapshot.targets[0].track_id, 7);
        assert_eq!(snapshot.targets[0].class_name, "fire");
        assert_eq!(snapshot.targets[0].confidence, 0.9);
        assert_eq!(snapshot.targets[0].bbox_center, (5.0, 10.0));
        assert_eq!(snapshot.targets[0].first_seen_ms, 1_000);
        assert_eq!(snapshot.targets[0].last_seen_ms, 5_000);
        // 缺失映射时用当前时刻兜底，不会出现“首次出现晚于最后出现”。
        assert_eq!(snapshot.targets[1].first_seen_ms, 5_000);
        assert_eq!(snapshot.targets[1].bbox_center, (30.0, 30.0));
    }

    #[test]
    fn empty_batch_builds_empty_snapshot() {
        let snapshot = build_snapshot("task-1", 1_000, &[], &std::collections::HashMap::new());
        assert!(snapshot.targets.is_empty());
    }

    #[test]
    fn alert_record_matches_alert_fields() {
        let alert = Alert {
            id: "alert-1".into(),
            dedupe_key: "r1|task-1|fire".into(),
            rule_id: "r1".into(),
            task_id: "task-1".into(),
            severity: Severity::Critical,
            status: AlertStatus::Acked,
            created_at_ms: 1_000,
            updated_at_ms: 2_000,
            escalation_level: 1,
            evidence: vec!["track=1 class=fire".into()],
            acked_by: Some("alice".into()),
            resolved_at_ms: None,
            hit_count: 3,
        };
        let record = alert_record(&alert);
        assert_eq!(record.severity, severity_text(Severity::Critical));
        assert_eq!(record.status, alert_status_text(alert.status));
        assert_eq!(record.escalation_level, 1);
        assert_eq!(record.hit_count, 3);
        assert_eq!(record.acked_by, "alice");
        assert_eq!(record.resolved_at_ms, 0);
        assert!(record.evidence_json.contains("track=1"));
    }

    #[test]
    fn watch_stream_uses_raw_only_when_explicitly_enabled() {
        // 原始通道显式开启且可用时观看才走原始流（前端叠框）。
        let urls = stream_urls("task-1", true);
        assert_eq!(urls.watch, "/storage/task-1/stream_rgb.m3u8");
        assert_eq!(urls.annotated, "/storage/task-1/stream_annotated.m3u8");
        assert!(urls.watch_is_raw);
    }

    #[test]
    fn watch_stream_falls_back_to_annotated_when_raw_unavailable() {
        // 原始通道被关闭、启动失败或运行中异常：观看回退到烧框流，前端据此关闭叠框，避免双框。
        let urls = stream_urls("task-2", false);
        assert_eq!(urls.watch, "/storage/task-2/stream_annotated.m3u8");
        assert_eq!(urls.watch, urls.annotated);
        assert!(!urls.watch_is_raw);
    }

    #[test]
    fn ir_boxes_default_on_unless_explicitly_disabled() {
        // 默认两路都画：框只算一次，双光同轴设备切到 IR 仍能看到目标。
        assert!(parse_draw_ir_boxes(None));
        for on in ["1", "true", "yes", "on", " TRUE "] {
            assert!(parse_draw_ir_boxes(Some(on)), "value={on}");
        }
        // 异视场/未配准部署显式关闭，避免框落到错误的热源上。
        for off in ["0", "false", "FALSE", " no ", "off"] {
            assert!(!parse_draw_ir_boxes(Some(off)), "value={off}");
        }
    }

    #[test]
    fn annotation_picks_nearest_frame_within_tolerance() {
        let mut timeline = AnnotationTimeline::new(ANNOTATION_BUFFER_CAPACITY);
        timeline.push(1000, boxes(1));
        timeline.push(1066, boxes(2));
        timeline.push(1133, boxes(3));

        let picked = pick_annotation(&timeline.entries, 1070, 100, 200).expect("容差内必须命中");
        assert_eq!(picked.len(), 2, "应取到 1066ms 那一帧，而不是最新一帧");

        // 容差外、陈旧度也在上限内：允许用上一条兜底（推理延迟场景）。
        let fallback = pick_annotation(&timeline.entries, 1250, 100, 200).expect("应命中兜底");
        assert_eq!(fallback.len(), 3, "兜底应取不晚于本帧的最新一条");

        // 超出陈旧度上限：宁可不画，也不把明显滞后的框贴上去。
        assert!(pick_annotation(&timeline.entries, 5000, 100, 200).is_none());
    }

    #[test]
    fn annotation_never_matches_future_frames_beyond_tolerance() {
        let mut timeline = AnnotationTimeline::new(ANNOTATION_BUFFER_CAPACITY);
        timeline.push(2000, boxes(1));
        // 编码帧比检测帧早很多（检测超前）：既不在容差内，也不满足"不晚于本帧"，不画。
        assert!(pick_annotation(&timeline.entries, 1000, 100, 200).is_none());
    }

    #[test]
    fn annotation_empty_batch_is_recorded_and_clears_boxes() {
        let mut timeline = AnnotationTimeline::new(ANNOTATION_BUFFER_CAPACITY);
        timeline.push(1000, boxes(2));
        timeline.push(1066, Vec::new());
        let picked = pick_annotation(&timeline.entries, 1066, 100, 200).expect("空批次也要能命中");
        assert!(
            picked.is_empty(),
            "空批次代表此刻无目标，必须清框而不是沿用上一帧"
        );
    }

    #[test]
    fn annotation_timeline_is_bounded_and_monotonic() {
        let mut timeline = AnnotationTimeline::new(4);
        for i in 0..10 {
            timeline.push(i * 100, boxes(1));
        }
        assert_eq!(timeline.entries.len(), 4, "缓冲必须有界");
        assert_eq!(timeline.entries.front().map(|(pts, _)| *pts), Some(600));

        // 乱序（旧 PTS）直接丢弃，时间线不允许回退。
        timeline.push(100, boxes(9));
        assert_eq!(timeline.entries.back().map(|(pts, _)| *pts), Some(900));

        // 同 PTS 重复推送覆盖而不是追加。
        let before = timeline.entries.len();
        timeline.push(900, boxes(3));
        assert_eq!(timeline.entries.len(), before);
        assert_eq!(timeline.entries.back().map(|(_, b)| b.len()), Some(3));
    }

    #[test]
    fn slow_inference_does_not_shift_boxes_to_latest_detection() {
        // 回归：旧实现把"最新检测"画到任意待编码帧，推理越慢框滞后越多。
        let mut timeline = AnnotationTimeline::new(ANNOTATION_BUFFER_CAPACITY);
        for (i, pts) in [1000i64, 1066, 1133, 1200].into_iter().enumerate() {
            timeline.push(pts, boxes(i + 1));
        }
        // 编码帧在 1100ms：必须取最近邻 1133ms，而不是最新的 1200ms。
        let picked = pick_annotation(&timeline.entries, 1100, 100, 200).expect("容差内命中");
        assert_eq!(picked.len(), 3, "应取 1133ms 那一帧");
    }

    #[test]
    fn latest_annotation_falls_back_to_newest_detection() {
        // 回归：编码 10fps、多模型推理 200–300ms 一帧时，严格按 PTS 匹配只能覆盖
        // 约四分之一编码帧；中间帧必须用最新检测兜底，否则 RGB 成段无框。
        let mut timeline = AnnotationTimeline::new(ANNOTATION_BUFFER_CAPACITY);
        timeline.push(1000, boxes(1));
        timeline.push(1300, boxes(2));
        timeline.push(1600, boxes(3));

        // 编码帧 1450ms：与 1300 相差 150ms 超出容差（100ms），也超出陈旧上限（80ms），
        // 严格匹配为空，由 latest_annotation 兜底到最新一条 1600ms。
        assert!(pick_annotation(&timeline.entries, 1450, 100, 80).is_none());
        let fallback = latest_annotation(&timeline.entries).expect("应取最新一条");
        assert_eq!(fallback.len(), 3, "兜底应取缓冲最新一条");

        // 最新一条是空批次（目标已消失）：兜底也必须清框，不能退回更早的有框帧。
        timeline.push(1700, Vec::new());
        let cleared = latest_annotation(&timeline.entries).expect("空批次同样返回");
        assert!(cleared.is_empty(), "空批次代表此刻无目标，必须清框");
    }

    #[test]
    fn failure_threshold_maps_to_fail_task() {
        assert!(!should_fail_task(1, false, 5));
        assert!(!should_fail_task(4, false, 5));
        assert!(should_fail_task(5, false, 5));
        // 运行时已标记不健康时立即失败，不等本地计数。
        assert!(should_fail_task(1, true, 5));
        // 阈值 0 按 1 处理，避免关闭熔断。
        assert!(should_fail_task(1, false, 0));
    }

    #[test]
    fn frame_decimation_keeps_target_fps() {
        // 15fps 源抽 10fps：10 秒应得到约 100 帧，旧算法只有 75 帧。
        let mut next = i64::MIN / 2;
        let selected = (0..150)
            .filter(|i| advance_slot(i * 66, &mut next, 100))
            .count();
        assert!((99..=101).contains(&selected), "selected={selected}");

        // 30fps 源抽 15fps。
        let mut next = i64::MIN / 2;
        let selected = (0..300)
            .filter(|i| advance_slot(i * 33, &mut next, 66))
            .count();
        assert!((149..=151).contains(&selected), "selected={selected}");
    }
}
