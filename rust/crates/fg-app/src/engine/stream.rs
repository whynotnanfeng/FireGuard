//! 流任务会话：采集 → 标注 → HLS 编码 / 原始录制 / 推理 → 事件推送。

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use parking_lot::{Condvar, Mutex, RwLock};
use uuid::Uuid;

use crate::alerts::{Alert, AlertAction, AlertConfig, AlertFilter, AlertManager, AlertStatus};
use crate::batching::{batch_or_direct, BatchCallError, BatchPayload, BatchService, IrPayload};
use crate::engine::{summarize_sources, DetectionInsert, Engine, RecordJob, TrackInsert};
use crate::plans::{build_plans, version_changed, RunPlans, RunProvenance};
use crate::rules::{DetectionSnapshot, RuleDefinition, RuleEngine, SnapshotTarget};
use fg_contracts::events::Severity;
use fg_domain::candidate::AlignmentConfig;
use fg_domain::time::{ms_to_iso, now_epoch_ms};
use fg_domain::{BackendKind, Detection, Provenance};
use fg_infer::alignment::frames_within_skew;
use fg_infer::breaker::BreakerState;
use fg_infer::fusion::{FusionEngine, ModelDetection};
use fg_infer::tracking::{TrackEvent, TrackedDetection, Tracker};
use fg_media::annotate::{draw_detections, AnnotationBox};
use fg_media::ffmpeg::{AnnotatedHlsWriter, Capture, CapturedFrame, RawHlsRecorder};
use fg_store::repo::{AlertRecord, AlertRepository, RuleRepository, TaskRepository};

/// 配置版本轮询周期：变更后最迟 5 秒生效，不触碰 FFmpeg/HLS 与检测缓冲。
const HOT_RELOAD_INTERVAL: Duration = Duration::from_secs(5);

/// 规则热加载周期：即使配置版本没变也定期重读，覆盖直接改库/多实例写入。
const RULE_RELOAD_INTERVAL: Duration = Duration::from_secs(30);

/// 告警升级/自动解决扫描周期。
const ALERT_TICK_INTERVAL: Duration = Duration::from_secs(10);

/// 目标消失后自动解决告警的默认阈值（秒）；`ALERT_AUTO_RESOLVE_SECS` 可覆盖。
const DEFAULT_ALERT_AUTO_RESOLVE_SECS: i64 = 60;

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

/// 模型运行配置已迁到 `fg-domain`；保留 `crate::engine::stream::ModelPlan` 路径。
pub use fg_domain::ModelPlan;

/// 观看/证据双通道地址。
///
/// - 观看：原始流（`stream_rgb.m3u8`），前端按 WS 元数据叠框；
/// - 证据：烧框流（`stream_annotated.m3u8`），只用于录像/回放/导出。
///
/// 原始通道被显式关闭或启动失败时 `watch` 回退到烧框流，
/// 保证播放器不会因为缺少原始分片而黑屏（此时前端应关闭叠框，见 `watch_mode`）。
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

/// 原始（观看）通道开关。
///
/// `RECORD_RAW_HLS` 显式设置时以其为准；未设置时视频流任务**默认开启**：
/// 实时观看改走原始流 + 前端叠框，烧框流只承担证据，不再作为实时播放源。
fn resolve_record_raw_hls(value: Option<&str>) -> bool {
    match value {
        Some(raw) => !matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        ),
        None => true,
    }
}

pub struct StreamSession {
    pub task_id: String,
    stop: Arc<AtomicBool>,
    channels: Vec<ChannelRuntime>,
    latest_frames: Vec<FrameSlot>,
    latest_dets: Mutex<Vec<AnnotationBox>>,
    threads: Mutex<Vec<JoinHandle<()>>>,
    bus_topic: String,
    /// 观看（原始流）/证据（烧框流）地址矩阵，随 `running` 状态下发。
    urls: StreamUrls,
    engine: Arc<Engine>,
    /// 当前推理计划快照：检测循环与热加载 watcher 共享，交换时整体替换 `Arc`。
    run_plans: Arc<RwLock<Arc<RunPlans>>>,
    /// 双光帧配对的时间/空间对齐策略；默认 500ms，可用 `IR_MAX_SKEW_MS` 覆盖。
    alignment: AlignmentConfig,
    /// 活跃流仪表：会话创建时 +1，`stop`/`Drop` 只减一次（swap 去重）。
    metrics_active: AtomicBool,
    /// 停止任务时随 session 一起释放，保证并发槽位不会泄漏。
    _permit: Option<tokio::sync::OwnedSemaphorePermit>,
}

struct ChannelRuntime {
    capture: Arc<Capture>,
    writer: Arc<AnnotatedHlsWriter>,
    raw: Option<Arc<RawHlsRecorder>>,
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

        // 观看通道默认开启原始流；显式 RECORD_RAW_HLS=0/false 时才回到“只录烧框流”的旧行为。
        let record_raw = resolve_record_raw_hls(std::env::var("RECORD_RAW_HLS").ok().as_deref());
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

            channels.push(ChannelRuntime {
                capture,
                writer,
                raw,
                display_width: width,
                display_height: height,
            });
        }

        let latest_frames = (0..channels.len())
            .map(|_| FrameSlot::new())
            .collect::<Vec<_>>();

        let initial = Arc::new(run_plans);
        let config_version = initial.config_version;
        let urls = stream_urls(&task_id, raw_started);
        let session = Arc::new(Self {
            bus_topic: format!("detections:{task_id}"),
            urls,
            task_id: task_id.clone(),
            stop: Arc::new(AtomicBool::new(false)),
            channels,
            latest_frames,
            latest_dets: Mutex::new(Vec::new()),
            threads: Mutex::new(Vec::new()),
            engine,
            run_plans: Arc::new(RwLock::new(initial.clone())),
            alignment: alignment_from_env(),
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
            // 双光按"同轴已配准"处理：融合框统一在 RGB 坐标系里，
            // IR 通道用同一份框直接绘制。未配准的设备需要在相机侧对齐。
            // 以前这里只给 index==0 画框，导致"IR 标注流"只有原始画面、
            // 完全没有检测目标。
            {
                let dets = self.latest_dets.lock();
                if !dets.is_empty() {
                    draw_detections(
                        &mut frame.data,
                        channel.display_width,
                        channel.display_height,
                        &dets,
                    );
                }
            }
            channel.writer.push_frame(frame.data);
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

        // 规则与告警状态按会话独立：求值、去抖、升级都在检测线程内同步完成，
        // 只有持久化与对外发布走 tokio，避免阻塞采集/推理。
        let mut rule_engine = RuleEngine::new(Vec::new());
        let mut alert_manager = AlertManager::new(AlertConfig::default());
        // 目标首次出现时间：Enter 事件是权威来源，会话内 map 兜底跨帧保持。
        let mut first_seen: HashMap<u32, i64> = HashMap::new();
        let alert_tenant = self.alert_tenant();
        let auto_resolve_ms = alert_auto_resolve_ms();
        let mut last_rule_load = Instant::now();
        let mut last_rules_version = initial.config_version;
        let mut last_alert_tick = Instant::now();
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

            let infer_started = Instant::now();
            let outcomes = run_models(
                &detectors,
                &frame,
                ir_frame.as_deref(),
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
                        let ir_arg = if self.latest_frames.len() > 1 {
                            ir_frame
                                .as_deref()
                                .map(|f| (f.data.as_slice(), width, height))
                        } else {
                            None
                        };
                        let frame_data = frame.data.as_slice();
                        let mut runtime = self.engine.runtime.lock();
                        let retry_started = Instant::now();
                        let retry =
                            runtime.infer_checked(&plan.model_path, plan.use_gpu, |detector| {
                                let ir = if detector.is_rgbir { ir_arg } else { None };
                                detector.detect_checked(
                                    frame_data,
                                    width,
                                    height,
                                    ir,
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
                                per_model.push(ModelDetection {
                                    model_weight: plan.weight,
                                    detections,
                                    input_types: plan.input_types.clone(),
                                    is_rgbir: plan.is_rgbir,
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
                    }
                    break;
                }
            }

            let fused = fusion.fuse(per_model, Some(&frame.data));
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
                for hit in rule_engine.evaluate(&snapshot) {
                    match alert_manager.ingest(&hit, abs_ms) {
                        AlertAction::Created(alert) | AlertAction::Escalated(alert) => {
                            self.publish_alert(&alert, &alert_tenant);
                            self.persist_alert_async(&alert);
                        }
                        // 去重合并只更新内存，避免高频写库；升级时整体覆盖即可。
                        AlertAction::Merged(_) => {}
                    }
                }
            }

            // 每 10s 升级未处理告警，并把“目标已消失超过 N 秒”的告警自动解决。
            if last_alert_tick.elapsed() >= ALERT_TICK_INTERVAL {
                last_alert_tick = Instant::now();
                for action in alert_manager.escalate(abs_ms) {
                    let alert = action.into_alert();
                    self.publish_alert(&alert, &alert_tenant);
                    self.persist_alert_async(&alert);
                }
                for open in alert_manager.list(&AlertFilter::default()) {
                    if open.status == AlertStatus::Resolved {
                        continue;
                    }
                    let absent_ms = abs_ms.saturating_sub(open.updated_at_ms);
                    if absent_ms < auto_resolve_ms {
                        continue;
                    }
                    match alert_manager.resolve_with_reason(
                        &open.id,
                        &format!("目标已消失 {}s", absent_ms / 1000),
                        abs_ms,
                    ) {
                        Ok(resolved) => {
                            self.publish_alert(&resolved, &alert_tenant);
                            self.persist_alert_async(&resolved);
                        }
                        Err(err) => tracing::warn!(
                            "[Alert] task={} 自动解决失败 id={}: {err}",
                            self.task_id,
                            open.id
                        ),
                    }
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
                last_track_log = Instant::now();
            }
            *self.latest_dets.lock() = tracked.iter().map(annotation_from).collect();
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
    /// 当前用任务属主 `user_id` 代理 `org_id`：组织树（M5-03）落地后改为任务的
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

    pub fn publish_status(&self, status: &str, message: &str) {
        let mut payload = serde_json::json!({
            "type": status,
            "status": status,
            "message": message,
            "server_time": now_epoch_ms(),
        });
        if status == "running" {
            // 旧字段 `hls_url` 指向观看流（原始流优先），新增 `annotated_hls_url` 给证据/回放。
            // `watch_mode` 让前端判断是否需要自己叠框（raw）还是画面已烧框（annotated）。
            payload["hls_url"] = serde_json::json!(self.urls.watch.clone());
            payload["annotated_hls_url"] = serde_json::json!(self.urls.annotated.clone());
            payload["watch_mode"] = serde_json::json!(if self.urls.watch_is_raw {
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

/// 目标消失多久后自动解决告警；`ALERT_AUTO_RESOLVE_SECS` 默认 60 秒。
fn alert_auto_resolve_ms() -> i64 {
    let secs = std::env::var("ALERT_AUTO_RESOLVE_SECS")
        .ok()
        .and_then(|value| value.trim().parse::<i64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_ALERT_AUTO_RESOLVE_SECS);
    secs * 1000
}

/// 把跟踪产物转成标注层输入：只在这里合并检测框与 track_id。
fn annotation_from(tracked: &TrackedDetection) -> AnnotationBox {
    AnnotationBox {
        xyxy: tracked.detection.bbox,
        class_name: tracked.detection.class_name.clone(),
        confidence: tracked.detection.confidence,
        track_id: Some(tracked.track_id),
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
    ir_frame: Option<&CapturedFrame>,
    width: usize,
    height: usize,
    batch: Option<&BatchService>,
    stream_id: &str,
) -> Vec<ModelOutcome> {
    // 批处理要把帧交给 worker 线程，必须拥有数据；只在开启批处理时整帧拷一次，
    // 同一帧的所有模型请求共享同一个 `Arc`，不会按模型重复拷贝。
    let shared_rgb = batch.map(|_| Arc::new(frame.data.clone()));
    // IR 帧只有双光模型会用到：没有 RGBIR 模型时不复制，避免每帧白拷一份。
    let needs_ir = detectors
        .iter()
        .flatten()
        .any(|(_, detector)| detector.is_rgbir);
    let shared_ir = if batch.is_some() && needs_ir {
        ir_frame.map(|f| (Arc::new(f.data.clone()), width, height))
    } else {
        None
    };

    let work = |plan: &ModelPlan, detector: &Arc<fg_infer::detector::Detector>| -> ModelOutcome {
        let started = Instant::now();
        // 批服务不可用（队列满/预算拒绝/关闭）时回退直调；关闭时完全不进批路径。
        let (result, batch_error) = batch_or_direct(
            batch,
            |service| {
                let rgb = shared_rgb
                    .as_ref()
                    .ok_or_else(|| BatchCallError::Unavailable("缺少可共享的帧数据".to_string()))?;
                let payload =
                    build_batch_payload(plan, detector, rgb, shared_ir.as_ref(), width, height);
                let detections = service.infer_one(
                    (plan.model_path.clone(), plan.use_gpu),
                    Arc::clone(detector),
                    stream_id,
                    payload,
                    0,
                )?;
                Ok(Ok(model_detection(plan, detector, detections)))
            },
            || direct_detect(plan, detector, frame, ir_frame, width, height),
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
    ir_frame: Option<&CapturedFrame>,
    width: usize,
    height: usize,
) -> Result<ModelDetection, String> {
    let ir_arg = if detector.is_rgbir {
        ir_frame.map(|f| (f.data.as_slice(), width, height))
    } else {
        None
    };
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
        per_class_config: plan.per_class_config.clone(),
    }
}

/// 构造批请求载荷：RGB/IR 帧用 `Arc` 共享，阈值与类别映射来自模型计划。
fn build_batch_payload(
    plan: &ModelPlan,
    detector: &fg_infer::detector::Detector,
    rgb: &Arc<Vec<u8>>,
    ir: Option<&(Arc<Vec<u8>>, usize, usize)>,
    width: usize,
    height: usize,
) -> BatchPayload {
    let ir = if detector.is_rgbir {
        ir.map(|(bytes, ir_width, ir_height)| IrPayload {
            width: u32::try_from(*ir_width).unwrap_or(0),
            height: u32::try_from(*ir_height).unwrap_or(0),
            bytes: Arc::clone(bytes),
        })
    } else {
        None
    };
    BatchPayload {
        width: u32::try_from(width).unwrap_or(0),
        height: u32::try_from(height).unwrap_or(0),
        channels: 3,
        bytes: Arc::clone(rgb),
        ir,
        conf: plan.threshold,
        label_mapping: Arc::new(plan.label_mapping.clone()),
    }
}

/// 连续失败达阈值、或运行时已标记不健康时，让任务失败（P-B05）。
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
        advance_slot, alert_record, alert_status_text, build_snapshot, resolve_record_raw_hls,
        severity_text, should_fail_task, stream_urls,
    };
    use crate::alerts::{Alert, AlertStatus};
    use fg_contracts::events::Severity;
    use fg_domain::Detection;
    use fg_infer::tracking::TrackedDetection;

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
    fn watch_stream_prefers_raw_and_evidence_stays_annotated() {
        let urls = stream_urls("task-1", true);
        assert_eq!(urls.watch, "/storage/task-1/stream_rgb.m3u8");
        assert_eq!(urls.annotated, "/storage/task-1/stream_annotated.m3u8");
        assert!(urls.watch_is_raw);
    }

    #[test]
    fn watch_stream_falls_back_to_annotated_when_raw_unavailable() {
        // 原始通道被关闭或启动失败：观看回退到烧框流，前端据此关闭叠框，避免双框。
        let urls = stream_urls("task-2", false);
        assert_eq!(urls.watch, "/storage/task-2/stream_annotated.m3u8");
        assert_eq!(urls.watch, urls.annotated);
        assert!(!urls.watch_is_raw);
    }

    #[test]
    fn raw_channel_defaults_on_unless_explicitly_disabled() {
        assert!(resolve_record_raw_hls(None));
        for off in ["0", "false", "FALSE", " no ", "off"] {
            assert!(!resolve_record_raw_hls(Some(off)), "value={off}");
        }
        for on in ["1", "true", "yes", "on"] {
            assert!(resolve_record_raw_hls(Some(on)), "value={on}");
        }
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
