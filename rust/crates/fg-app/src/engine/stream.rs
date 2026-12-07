//! 流任务会话：采集 → 标注 → HLS 编码 / 原始录制 / 推理 → 事件推送。

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use parking_lot::{Condvar, Mutex, RwLock};
use uuid::Uuid;

use crate::engine::{DetectionInsert, Engine, RecordJob, TrackInsert};
use crate::plans::{build_plans, version_changed, RunPlans, RunProvenance};
use fg_domain::candidate::AlignmentConfig;
use fg_domain::time::{epoch_ms_to_beijing_naive, now_epoch_ms};
use fg_infer::alignment::frames_within_skew;
use fg_infer::breaker::BreakerState;
use fg_infer::fusion::{FusionEngine, ModelDetection};
use fg_infer::tracking::{TrackEvent, TrackedDetection, Tracker};
use fg_media::annotate::{draw_detections, AnnotationBox};
use fg_media::ffmpeg::{AnnotatedHlsWriter, Capture, CapturedFrame, RawHlsRecorder};
use fg_store::repo::TaskRepository;

/// 配置版本轮询周期：变更后最迟 5 秒生效，不触碰 FFmpeg/HLS 与检测缓冲。
const HOT_RELOAD_INTERVAL: Duration = Duration::from_secs(5);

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

pub struct StreamSession {
    pub task_id: String,
    stop: Arc<AtomicBool>,
    channels: Vec<ChannelRuntime>,
    latest_frames: Vec<FrameSlot>,
    latest_dets: Mutex<Vec<AnnotationBox>>,
    threads: Mutex<Vec<JoinHandle<()>>>,
    bus_topic: String,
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

            let raw = if engine.cfg.record_raw_hls {
                match RawHlsRecorder::start(
                    &crate::media_config(&engine.cfg),
                    source,
                    &output_dir,
                    raw_channel,
                    resume,
                    Some(retention_hours),
                ) {
                    Ok(recorder) => Some(Arc::new(recorder)),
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
        let session = Arc::new(Self {
            bus_topic: format!("detections:{task_id}"),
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
            let repo = TaskRepository::new(engine.pool.clone());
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
            drop(snapshot);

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
            let outcomes = run_models(&detectors, &frame, ir_frame.as_deref(), width, height);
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
                    Ok(detection) => {
                        consecutive_failures[index] = 0;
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
                        drop(runtime);
                        match retry {
                            Ok(detections) => {
                                consecutive_failures[index] = 0;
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
            let confirmed = tracker.confirmed_ids();
            tracked.retain(|t| confirmed.contains(&t.track_id));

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
                })
            })
            .collect();

        self.engine.bus.publish(
            &self.bus_topic,
            serde_json::json!({
                "type": "detection",
                "batch": [{
                    "timestamp": media_pts_ms as f64 / 1000.0,
                    "timestamp_ms": abs_ms,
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
        let record_time = epoch_ms_to_beijing_naive(abs_ms);
        let detected_at = fg_domain::time::fmt_db(record_time);
        let iso = fg_domain::time::fmt_iso(record_time);
        let mut records = Vec::with_capacity(detections.len());
        let mut rows = Vec::with_capacity(detections.len());
        for d in detections {
            let detection = &d.detection;
            let id = Uuid::new_v4().to_string();
            records.push(serde_json::json!({
                "id": id,
                "class_name": detection.class_name,
                "confidence": detection.confidence,
                "box": detection.bbox.to_vec(),
                "detected_at": iso,
                "timestamp_ms": abs_ms,
                "media_pts_ms": media_pts_ms,
                "model_id": prov.model_id.as_str(),
                "model_version": prov.model_version.as_str(),
                "modality": prov.modality,
                "backend": prov.backend,
                "output_kind": prov.output_kind,
            }));
            rows.push(DetectionInsert {
                task_id: self.task_id.clone(),
                id,
                class_name: detection.class_name.clone(),
                confidence: detection.confidence,
                bbox_json: serde_json::to_string(&detection.bbox).unwrap_or_else(|_| "[]".into()),
                detected_at: detected_at.clone(),
                abs_ms,
                media_pts_ms,
                model_id: prov.model_id.clone(),
                model_version: prov.model_version.clone(),
                modality: prov.modality.to_string(),
                backend: prov.backend.to_string(),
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
        let entered_at = epoch_ms_to_beijing_naive(track.entered_at_ms);
        let left_at = if kind == "leave" {
            Some(epoch_ms_to_beijing_naive(now_ms))
        } else {
            None
        };
        let duration = if kind == "leave" {
            (now_ms - track.entered_at_ms).max(0)
        } else {
            0
        };
        // 一个目标只占一行：Enter 插入、Leave 更新同一行。
        // 若每次事件都用新 UUID，“活跃目标”会只增不减，面板里目标永远不结束。
        let id = format!("{}-{}", self.task_id, track.id);
        let payload = serde_json::json!({
            "id": id,
            "track_id": track.id,
            "event_type": kind,
            "class_name": track.class_name,
            "confidence": track.max_confidence,
            "box": track.bbox.to_vec(),
            "entered_at": fg_domain::time::fmt_iso(entered_at),
            "left_at": left_at.map(fg_domain::time::fmt_iso),
            "duration_ms": duration,
            "max_confidence": track.max_confidence,
            "avg_confidence": track.avg_confidence(),
            "update_count": track.updates,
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
                entered_at: fg_domain::time::fmt_db(entered_at),
                left_at: left_at.map(fg_domain::time::fmt_db),
                duration_ms: duration,
                avg_confidence: track.avg_confidence() as f64,
                update_count: track.updates as i64,
                model_id: prov.model_id.clone(),
                model_version: prov.model_version.clone(),
                modality: prov.modality.to_string(),
                backend: prov.backend.to_string(),
                output_kind: prov.output_kind.to_string(),
                models: prov.models.clone(),
            })));
    }

    /// 周期把活跃目标的累计统计写回同一行，避免右侧列表一直停留在 Enter 时的快照。
    fn emit_track_stats(&self, prov: &RunProvenance, tracker: &Tracker, now_ms: i64) {
        for track in tracker.snapshot() {
            let entered_at = epoch_ms_to_beijing_naive(track.entered_at_ms);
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
                    entered_at: fg_domain::time::fmt_db(entered_at),
                    left_at: None,
                    duration_ms: (now_ms - track.entered_at_ms).max(0),
                    avg_confidence: track.avg_confidence() as f64,
                    update_count: track.updates as i64,
                    model_id: prov.model_id.clone(),
                    model_version: prov.model_version.clone(),
                    modality: prov.modality.to_string(),
                    backend: prov.backend.to_string(),
                    output_kind: prov.output_kind.to_string(),
                    models: prov.models.clone(),
                })));
        }
    }

    pub fn publish_status(&self, status: &str, message: &str) {
        let mut payload = serde_json::json!({
            "type": status,
            "status": status,
            "message": message,
            "server_time": now_epoch_ms(),
        });
        if status == "running" {
            payload["hls_url"] =
                serde_json::json!(format!("/storage/{}/stream_annotated.m3u8", self.task_id));
            payload["webrtc_url"] = serde_json::json!("");
        }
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
) -> Vec<ModelOutcome> {
    let work = |plan: &ModelPlan, detector: &fg_infer::detector::Detector| -> ModelOutcome {
        let ir_arg = if detector.is_rgbir {
            ir_frame.map(|f| (f.data.as_slice(), width, height))
        } else {
            None
        };
        let started = Instant::now();
        // checked 版本把错误向上传播；是否熔断由调用方按连续失败次数决定。
        let result = detector.detect_checked(
            &frame.data,
            width,
            height,
            ir_arg,
            plan.threshold,
            &plan.label_mapping,
        );
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        ModelOutcome {
            elapsed_ms,
            result: result
                .map(|detections| ModelDetection {
                    model_weight: plan.weight,
                    detections,
                    input_types: plan.input_types.clone(),
                    is_rgbir: detector.is_rgbir,
                    per_class_config: plan.per_class_config.clone(),
                })
                .map_err(|err| format!("{err:#}")),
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
    use super::{advance_slot, should_fail_task};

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
