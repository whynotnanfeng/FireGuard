//! 任务引擎：流任务编排（采集/推理/标注/录制）与文件任务处理。

pub mod file_task;
pub mod stream;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use fg_media::evidence::{
    self, EvidenceManifest, EvidencePolicy, EvidenceSegment, LifecycleAction, SegmentStat,
};

use parking_lot::Mutex;
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;

use crate::bus::NotificationBus;
use crate::state::BlobBackend;
use crate::uploader::{
    build_uploader, record_upload_audit, upload_closed_segments, upload_results, BlobUploader,
    UploadInclude, UploadOutcome, UploadPolicy, UploadTask,
};
use fg_contracts::config::Config;
use fg_infer::runtime::InferenceRuntime;
use fg_media::mediamtx::MediaServer;
use fg_store::Database;
use stream::StreamSession;

/// 一条检测记录（批量写库用）。
pub use fg_store::repo::{DetectionWrite as DetectionInsert, TrackWrite as TrackInsert};

/// 把逐模型来源汇总成落库列：模型 id / 版本 / 模态 / 后端各自去重后逗号连接。
///
/// 返回 `None` 表示该框没有来源（旧调用方直接构造的检测），
/// 调用方应回落到任务级溯源，保持与改造前一致的行为。
pub(crate) fn summarize_sources(
    sources: &[fg_domain::Provenance],
) -> Option<(String, String, String, String)> {
    if sources.is_empty() {
        return None;
    }
    fn push_unique(target: &mut Vec<String>, value: &str) {
        if !value.is_empty() && !target.iter().any(|existing| existing == value) {
            target.push(value.to_string());
        }
    }
    let mut ids = Vec::new();
    let mut versions = Vec::new();
    let mut modalities = Vec::new();
    let mut backends = Vec::new();
    for source in sources {
        push_unique(&mut ids, &source.model_id);
        push_unique(&mut versions, &source.model_version);
        push_unique(&mut modalities, &source.modality);
        push_unique(&mut backends, source.backend.as_str());
    }
    Some((
        ids.join(","),
        versions.join(","),
        modalities.join(","),
        backends.join(","),
    ))
}

pub enum RecordJob {
    Detections(Vec<DetectionInsert>),
    /// 追踪事件单条写入，字段较多，装箱避免枚举整体被最大变体撑大。
    Track(Box<TrackInsert>),
}

pub struct Engine {
    pub cfg: Arc<Config>,
    pub pool: Database,
    pub bus: Arc<NotificationBus>,
    /// 媒体 URL 生成后端（本地盘 / S3）。本轮只用于读取与 URL 签发。
    pub blob: Arc<BlobBackend>,
    /// 对象回传上传器；`None` 表示未启用（便携版 / 未配置），行为与之前完全一致。
    pub uploader: Option<Arc<dyn BlobUploader>>,
    /// 回传策略（模式、范围、单轮上限）。
    pub upload_policy: UploadPolicy,
    pub media: Arc<MediaServer>,
    pub runtime: Mutex<InferenceRuntime>,
    pub streams: Mutex<HashMap<String, Arc<StreamSession>>>,
    /// 文件任务（图片/视频）的取消标志：流任务有 StreamSession，文件任务只有
    /// spawn 出来的处理循环，必须靠共享原子标志才能从 `/pause` 打断。
    pub file_cancels: Mutex<HashMap<String, Arc<AtomicBool>>>,
    pub tokio: tokio::runtime::Handle,
    /// 检测记录走单写线程 + 批量事务，避免每帧一次 fsync 和无界 spawn。
    records: mpsc::Sender<RecordJob>,
    /// 队列持续满载时被丢弃的记录数；只做可观测，不阻塞采集与 HLS。
    dropped_records: AtomicU64,
    /// 限制同时运行的文件任务数（`MAX_TOTAL_WORKERS`）：每个视频任务都会拉起
    /// FFmpeg 解码 + x264 编码 + 推理，无限并发会直接把 CPU 打满。
    pub file_slots: Arc<tokio::sync::Semaphore>,
    /// 限制同时运行的视频流任务数（`MAX_STREAM_TASKS`）。每路流都有采集、
    /// 推理、编码三套线程与 FFmpeg 子进程，不设上限时多开任务会把资源吃光。
    pub stream_slots: Arc<tokio::sync::Semaphore>,
}

impl Engine {
    pub fn new(
        cfg: Arc<Config>,
        pool: Database,
        bus: Arc<NotificationBus>,
        media: Arc<MediaServer>,
        onnxruntime_dll: PathBuf,
    ) -> Arc<Self> {
        let (tx, rx) = mpsc::channel::<RecordJob>(512);
        let writer_pool = pool.clone();
        tokio::spawn(run_record_writer(rx, writer_pool));

        // 进程启动即清理上一进程遗留的会话归属：open_database 已把异常退出的
        // running/initializing/queued 标记为 failed，这里再清空 failed/pending
        // 上的 stale owner，使任务可被重新执行接管（M2-05）。
        let reconcile_pool = pool.clone();
        let own_owner = format!("{}-{}", cfg.profile.as_str(), std::process::id());
        tokio::spawn(async move {
            match fg_store::repo::TaskRepository::from_database(reconcile_pool)
                .reconcile_stale_sessions(&own_owner)
                .await
            {
                Ok(0) => {}
                Ok(count) => tracing::warn!("[Session] 已清理 {count} 个残留会话归属"),
                Err(err) => tracing::warn!("[Session] 清理残留会话归属失败: {err}"),
            }
        });

        let slots = cfg.max_total_workers.max(1);
        let stream_slots = cfg.max_stream_tasks.max(1);
        let inference_pool_size = cfg.inference_pool_size;
        // 对象存储后端随内核装配；S3 配置缺失时自动回退本地盘。
        let blob = Arc::new(BlobBackend::from_env(&cfg));
        // 对象回传按环境变量装配：便携版（本地后端）或未开启时保持 None。
        let upload_policy = UploadPolicy::from_env();
        let uploader = build_uploader(&upload_policy, &blob);
        if uploader.is_none() && upload_policy.is_enabled() {
            tracing::warn!("[Blob] 回传策略已启用但后端不是 S3/MinIO，回传关闭");
        }
        Arc::new(Self {
            cfg,
            pool,
            bus,
            blob,
            uploader,
            upload_policy,
            media,
            runtime: Mutex::new(InferenceRuntime::new(onnxruntime_dll, inference_pool_size)),
            streams: Mutex::new(HashMap::new()),
            file_cancels: Mutex::new(HashMap::new()),
            tokio: tokio::runtime::Handle::current(),
            records: tx,
            dropped_records: AtomicU64::new(0),
            file_slots: Arc::new(tokio::sync::Semaphore::new(slots)),
            stream_slots: Arc::new(tokio::sync::Semaphore::new(stream_slots)),
        })
    }

    /// 入队写库任务。
    ///
    /// 检测框记录允许在持续过载时丢弃，但必须计数并告警（绝不静默）；
    /// 跟踪事件（Enter/Leave）更关键，先短暂重试，仍满才丢弃。
    /// 任何情况下都不阻塞采集与 HLS 编码。
    pub fn enqueue_records(&self, job: RecordJob) {
        let mut pending = job;
        let mut attempt = 0u32;
        loop {
            match self.records.try_send(pending) {
                Ok(()) => return,
                Err(TrySendError::Full(returned)) => {
                    let is_track = matches!(returned, RecordJob::Track(_));
                    if !is_track || attempt >= 50 {
                        let dropped = self.dropped_records.fetch_add(1, Ordering::Relaxed) + 1;
                        if dropped == 1 || dropped.is_multiple_of(100) {
                            tracing::error!(
                                "[DB] 记录写入队列持续满载，累计丢弃 {dropped} 条（track={is_track}）"
                            );
                        }
                        return;
                    }
                    pending = returned;
                    attempt += 1;
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(TrySendError::Closed(_)) => return,
            }
        }
    }

    pub fn stop_stream(&self, task_id: &str) {
        let session = self.streams.lock().remove(task_id);
        if let Some(session) = session {
            session.stop();
        }
    }

    pub fn stop_all_streams(&self) {
        let sessions: Vec<Arc<StreamSession>> = {
            let mut map = self.streams.lock();
            map.drain().map(|(_, v)| v).collect()
        };
        for session in sessions {
            session.stop();
        }
    }

    pub fn is_streaming(&self, task_id: &str) -> bool {
        self.streams.lock().contains_key(task_id)
    }

    /// 当前活跃的流任务数（供指标采集，避免外部直接访问 `streams` 锁）。
    pub fn active_stream_count(&self) -> usize {
        self.streams.lock().len()
    }

    /// 记录写队列的 `(剩余容量, 最大容量)`。
    pub fn record_queue_stats(&self) -> (usize, usize) {
        (self.records.capacity(), self.records.max_capacity())
    }

    /// 队列持续满载时累计丢弃的记录数。
    pub fn dropped_record_count(&self) -> u64 {
        self.dropped_records.load(Ordering::Relaxed)
    }

    /// 开始一次文件任务：总是换一个新的取消标志，避免上一轮的 cancel 状态泄漏。
    pub fn begin_file_task(&self, task_id: &str) -> Arc<AtomicBool> {
        let flag = Arc::new(AtomicBool::new(false));
        self.file_cancels
            .lock()
            .insert(task_id.to_string(), flag.clone());
        flag
    }

    /// 请求取消文件任务；返回 false 表示没有正在登记的处理循环（可立即清理）。
    pub fn cancel_file_task(&self, task_id: &str) -> bool {
        match self.file_cancels.lock().get(task_id) {
            Some(flag) => {
                flag.store(true, Ordering::Relaxed);
                true
            }
            None => false,
        }
    }

    pub fn finish_file_task(&self, task_id: &str) {
        self.file_cancels.lock().remove(task_id);
    }

    /// 进程退出前取消全部文件任务，避免 spawn_blocking 线程继续写半成品。
    pub fn cancel_all_file_tasks(&self) {
        let flags: Vec<Arc<AtomicBool>> = self.file_cancels.lock().values().cloned().collect();
        for flag in flags {
            flag.store(true, Ordering::Relaxed);
        }
    }

    /// 广播任务状态（通知页 + 监控页共用）。
    ///
    /// 通知页按用户隔离：状态消息发布到 `notifications:{owner_user_id}`，
    /// 不再有全局主题。属主查询是异步的（本函数在采集/编码线程里同步调用），
    /// 任务状态变更频率很低，spawn 一次查询不会造成压力。
    pub fn broadcast_status(&self, task_id: &str, status: &str, message: &str) {
        let payload = serde_json::json!({
            "type": "task_status_update",
            "task_id": task_id,
            "status": status,
            "message": message,
        });
        self.bus.set_status(
            task_id,
            serde_json::json!({ "status": status, "message": message }),
        );

        if let Some(session) = self.streams.lock().get(task_id) {
            session.publish_status(status, message);
        } else {
            self.bus.publish(
                &format!("detections:{task_id}"),
                serde_json::json!({ "type": "status", "status": status, "message": message }),
            );
        }

        let pool = self.pool.clone();
        let bus = self.bus.clone();
        let task_id = task_id.to_string();
        self.tokio.spawn(async move {
            match fg_store::repo::TaskRepository::from_database(pool)
                .owner_id(&task_id)
                .await
            {
                Ok(Some(owner)) => {
                    bus.publish(&format!("notifications:{owner}"), payload);
                }
                Ok(None) => {
                    tracing::warn!("[WS] 任务 {task_id} 无属主，状态通知未发布");
                }
                Err(err) => {
                    tracing::warn!("[WS] 查询任务 {task_id} 属主失败: {err}");
                }
            }
        });
    }

    /// 发布本次运行的配置指纹：日志用于事后追溯，WS 消息供前端诊断展示。
    pub fn publish_run_meta(&self, task_id: &str, config_hash: &str) {
        tracing::info!(
            "[Run] task={task_id} profile=v{} config_hash={config_hash}",
            fg_contracts::runmeta::FUSION_PROFILE_VERSION
        );
        self.bus.publish(
            &format!("detections:{task_id}"),
            serde_json::json!({
                "type": "run_meta",
                "fusion_profile_version": fg_contracts::runmeta::FUSION_PROFILE_VERSION,
                "config_hash": config_hash,
            }),
        );
    }

    /// 线程崩溃时把任务置为失败，避免“画面冻结但状态还是 running”的假活。
    pub fn fail_task(&self, task_id: &str, message: &str) {
        let pool = self.pool.clone();
        let db_task_id = task_id.to_string();
        let db_message = message.to_string();
        self.tokio.spawn(async move {
            let _ = fg_store::repo::TaskRepository::from_database(pool)
                .mark_file_failed_guarded(&db_task_id, &db_message, fg_domain::time::now_epoch_ms())
                .await;
        });
        self.broadcast_status(task_id, "failed", message);
    }

    /// 启动存储保洁：按任务保留策略清理录像与检测记录，并在总量超限时从最旧的开始删。
    pub fn spawn_housekeeping(self: &Arc<Self>) {
        let engine = self.clone();
        self.tokio.spawn(async move {
            let interval = Duration::from_secs(engine.cfg.storage_janitor_interval_secs.max(10));
            let mut last_history_prune = Instant::now() - Duration::from_secs(3600);
            loop {
                tokio::time::sleep(interval).await;

                // 对象回传与保洁同周期。必须在清理之前执行：保留期外的分片一旦
                // 被保洁删掉就再也没有机会回传。上传放阻塞线程，失败只告警。
                if let Some(uploader) = engine.uploader.clone() {
                    let policy = engine.upload_policy;
                    let engine_upload = engine.clone();
                    let round = tokio::task::spawn_blocking(move || {
                        engine_upload.upload_round(uploader.as_ref(), &policy)
                    })
                    .await;
                    match round {
                        Ok(outcomes) => {
                            for UploadOutcome { task, report } in outcomes {
                                if let Err(err) = record_upload_audit(
                                    engine.pool.clone(),
                                    &task.task_id,
                                    &task.user_id,
                                    &task.remote_prefix,
                                    &report,
                                )
                                .await
                                {
                                    tracing::warn!("[Blob] 写入回传审计失败：{err}");
                                }
                            }
                        }
                        Err(err) => tracing::warn!("[Blob] 回传线程异常：{err}"),
                    }
                }

                let retentions = engine.load_retentions().await;
                let engine2 = engine.clone();
                let retentions2 = retentions.clone();
                let result =
                    tokio::task::spawn_blocking(move || engine2.enforce_storage(&retentions2))
                        .await;
                match result {
                    Ok(Ok(bytes)) => {
                        if bytes > 0 {
                            tracing::info!(
                                "[Storage] 清理完成，释放约 {:.1}MB",
                                bytes as f64 / 1_048_576.0
                            );
                        }
                    }
                    Ok(Err(err)) => tracing::warn!("[Storage] 清理失败: {err}"),
                    Err(err) => tracing::warn!("[Storage] 清理线程异常: {err}"),
                }

                // 记录清理比磁盘扫描更重，默认 10 分钟一次；每轮限制批量数避免长时间占用连接。
                if last_history_prune.elapsed()
                    >= Duration::from_secs(engine.cfg.retention_sweep_seconds)
                {
                    match engine.prune_history(&retentions).await {
                        Ok(deleted) if deleted > 0 => {
                            tracing::info!("[Retention] 已清理 {deleted} 条过期检测记录/事件")
                        }
                        Ok(_) => {}
                        Err(err) => tracing::warn!("[Retention] 清理检测记录失败: {err:#}"),
                    }
                    last_history_prune = Instant::now();

                    // 审计轮转与记录清理同周期（默认 10 分钟），保留天数由环境变量覆盖。
                    match engine.prune_audit_logs().await {
                        Ok(deleted) if deleted > 0 => {
                            tracing::info!("[Audit] 已清理 {deleted} 条过期审计记录")
                        }
                        Ok(_) => {}
                        Err(err) => tracing::warn!("[Audit] 清理审计记录失败: {err:#}"),
                    }
                }
            }
        });
    }

    async fn load_retentions(&self) -> HashMap<String, (f64, f64)> {
        let rows = fg_store::repo::TaskRepository::from_database(self.pool.clone())
            .list_retentions()
            .await
            .unwrap_or_default();
        rows.into_iter()
            .map(|(id, config)| (id, fg_contracts::config::retention_from_config(&config)))
            .collect()
    }

    /// 按任务的 `record_retention_days` 分批删除过期记录。
    ///
    /// 用子查询 + LIMIT 控制单次事务大小，避免长时间持有写锁；每轮最多 20 批，
    /// 大量历史数据会在后续周期继续清理。
    async fn prune_history(&self, retentions: &HashMap<String, (f64, f64)>) -> anyhow::Result<u64> {
        let now = fg_domain::time::now_epoch_ms();
        let mut deleted = 0u64;
        let repo = fg_store::repo::RecordRepository::from_database(self.pool.clone());
        for (task_id, (days, _)) in retentions {
            let cutoff = now - (days * 86_400_000.0) as i64;
            deleted += repo
                .purge_task_data_before(task_id, cutoff)
                .await
                .unwrap_or(0);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        if deleted > 0 {
            repo.optimize().await;
        }
        Ok(deleted)
    }

    /// 审计留存清理：`AUDIT_RETENTION_DAYS`（默认 180，<=0 表示不清理）。
    async fn prune_audit_logs(&self) -> anyhow::Result<u64> {
        let days = std::env::var("AUDIT_RETENTION_DAYS")
            .ok()
            .and_then(|v| v.trim().parse::<f64>().ok())
            .unwrap_or(180.0);
        if days <= 0.0 {
            return Ok(0);
        }
        let cutoff = fg_domain::time::now_epoch_ms() - (days * 86_400_000.0) as i64;
        Ok(
            fg_store::audit::AuditRepository::from_database(self.pool.clone())
                .purge_before(cutoff)
                .await?,
        )
    }

    fn enforce_storage(&self, retentions: &HashMap<String, (f64, f64)>) -> anyhow::Result<u64> {
        let root = &self.cfg.video_storage_dir;
        if !root.is_dir() {
            return Ok(0);
        }
        let running: HashSet<String> = self.streams.lock().keys().cloned().collect();
        let now_ms = fg_domain::time::now_epoch_ms();

        let mut dirs: Vec<(PathBuf, u64)> = Vec::new();
        let mut total: u64 = 0;
        let Ok(entries) = std::fs::read_dir(root) else {
            return Ok(0);
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let (size, _) = dir_usage(&path);
            total += size;
            dirs.push((path, size));
        }

        let mut freed = 0u64;
        // 0) 运行中的任务：删掉“播放列表已经不再引用、且超过 5 分钟”的分片。
        //    正常情况下 FFmpeg 的 delete_segments 会自己删；这里只兜底异常中断、
        //    删除失败留下的孤儿文件。5 分钟宽限期避免和 FFmpeg 抢着删同一个文件。
        for (path, _) in &dirs {
            let name = match path.file_name().and_then(|n| n.to_str()) {
                Some(name) => name.to_string(),
                None => continue,
            };
            if !running.contains(&name) {
                continue;
            }
            freed += sweep_unlisted_segments(path, Duration::from_secs(300));
        }

        // 1) 已停止任务：按各自保留时长调用 plan_lifecycle，只删 delete 名单。
        //    运行中的任务跳过；分片仍在写入，不能按 mtime 判定过期。
        for (path, _) in &dirs {
            let name = match path.file_name().and_then(|n| n.to_str()) {
                Some(name) => name.to_string(),
                None => continue,
            };
            if running.contains(&name) {
                continue;
            }
            let stats = collect_segment_stats(path);
            if stats.is_empty() {
                continue;
            }
            let hours = retentions
                .get(&name)
                .map(|(_, hours)| *hours)
                .unwrap_or(self.cfg.stream_retention_hours);
            let policy = EvidencePolicy {
                retention_hours: hours.max(0.0),
                max_total_bytes: 0,
            };
            let action = plan_stopped_segments(&policy, now_ms, &stats, &[]);
            let bytes = apply_lifecycle_action(path, &action);
            if bytes > 0 {
                freed += bytes;
                total = total.saturating_sub(bytes);
                tracing::info!(
                    "[Storage] 任务 {name} 生命周期清理 {:.1}MB（{}）",
                    bytes as f64 / 1_048_576.0,
                    action.reason
                );
            }
        }

        // 2) 总量仍超配额：把所有分片纳入同一次决策（运行中任务的引用受保护），
        //    从最旧开始删；绝不整目录删除，避免误伤仍被引用的分片。
        if total > self.cfg.max_storage_bytes {
            let mut stats: Vec<SegmentStat> = Vec::new();
            let mut paths: HashMap<String, PathBuf> = HashMap::new();
            let mut active_refs: Vec<String> = Vec::new();
            for (path, _) in &dirs {
                let name = match path.file_name().and_then(|n| n.to_str()) {
                    Some(name) => name.to_string(),
                    None => continue,
                };
                for mut stat in collect_segment_stats(path) {
                    // 跨任务重名（stream_annotated100.ts）必须带任务前缀，否则
                    // plan_lifecycle 会把手伸进别的任务目录。
                    let key = format!("{name}/{}", stat.file);
                    paths.insert(key.clone(), path.join(&stat.file));
                    if running.contains(&name) {
                        active_refs.push(key.clone());
                    }
                    stat.file = key;
                    stats.push(stat);
                }
            }
            let policy = EvidencePolicy {
                retention_hours: 0.0,
                max_total_bytes: self.cfg.max_storage_bytes,
            };
            let action = plan_stopped_segments(&policy, now_ms, &stats, &active_refs);
            let mut bytes = 0u64;
            for key in &action.delete {
                if let Some(path) = paths.get(key) {
                    if let Ok(meta) = std::fs::metadata(path) {
                        if std::fs::remove_file(path).is_ok() {
                            bytes += meta.len();
                        }
                    }
                }
            }
            freed += bytes;
            total = total.saturating_sub(bytes);
            if bytes > 0 {
                tracing::warn!(
                    "[Storage] 超出配额，按最旧优先清理 {:.1}MB（{}）",
                    bytes as f64 / 1_048_576.0,
                    action.reason
                );
            } else if total > self.cfg.max_storage_bytes {
                tracing::warn!(
                    "[Storage] 已超配额（{} > {}），但剩余分片都被运行中任务引用，暂不删除",
                    total,
                    self.cfg.max_storage_bytes
                );
            }
        }
        Ok(freed)
    }

    /// 一轮对象回传：遍历录像与结果目录，回传已关闭分片/结果文件。
    ///
    /// 只能从存储保洁的 `spawn_blocking` 线程调用。运行中任务只回传已关闭且
    /// 未被播放列表引用的历史分片，且绝不删除本地文件；结果目录跳过仍有活跃
    /// 处理循环的任务。单轮文件数/字节数受策略约束，超出即停止本轮扫描。
    pub fn upload_round(
        &self,
        uploader: &dyn BlobUploader,
        policy: &UploadPolicy,
    ) -> Vec<UploadOutcome> {
        let mut outcomes = Vec::new();
        if !policy.is_enabled() {
            return outcomes;
        }

        let mut files_left = policy.max_files_per_round;
        let mut bytes_left = policy.max_bytes_per_round;
        let mut scoped = *policy;

        let running: HashSet<String> = self.streams.lock().keys().cloned().collect();
        if let Ok(entries) = std::fs::read_dir(&self.cfg.video_storage_dir) {
            for entry in entries.flatten() {
                if !entry.path().is_dir() {
                    continue;
                }
                if policy.max_files_per_round > 0 && files_left == 0 {
                    break;
                }
                if policy.max_bytes_per_round > 0 && bytes_left == 0 {
                    break;
                }
                let Some(task_id) = entry.file_name().to_str().map(str::to_string) else {
                    continue;
                };
                if policy.max_files_per_round > 0 {
                    scoped.max_files_per_round = files_left;
                }
                if policy.max_bytes_per_round > 0 {
                    scoped.max_bytes_per_round = bytes_left;
                }
                let task = UploadTask::segments(&task_id, entry.path(), running.contains(&task_id));
                let report = upload_closed_segments(uploader, &scoped, &task, &[]);
                files_left = files_left.saturating_sub(report.uploaded + report.failed);
                bytes_left = bytes_left.saturating_sub(report.bytes);
                if report.has_activity() {
                    outcomes.push(UploadOutcome { task, report });
                }
            }
        }

        if policy.include == UploadInclude::SegmentsAndResults {
            let active_files: HashSet<String> = self.file_cancels.lock().keys().cloned().collect();
            if let Ok(users) = std::fs::read_dir(&self.cfg.results_dir) {
                'users: for user in users.flatten() {
                    if !user.path().is_dir() {
                        continue;
                    }
                    let Some(user_id) = user.file_name().to_str().map(str::to_string) else {
                        continue;
                    };
                    let Ok(tasks) = std::fs::read_dir(user.path()) else {
                        continue;
                    };
                    for task_dir in tasks.flatten() {
                        if !task_dir.path().is_dir() {
                            continue;
                        }
                        if policy.max_files_per_round > 0 && files_left == 0 {
                            break 'users;
                        }
                        if policy.max_bytes_per_round > 0 && bytes_left == 0 {
                            break 'users;
                        }
                        let Some(task_id) = task_dir.file_name().to_str().map(str::to_string)
                        else {
                            continue;
                        };
                        // 仍在执行的图片/视频任务结果不完整，等停止后再回传。
                        if active_files.contains(&task_id) {
                            continue;
                        }
                        if policy.max_files_per_round > 0 {
                            scoped.max_files_per_round = files_left;
                        }
                        if policy.max_bytes_per_round > 0 {
                            scoped.max_bytes_per_round = bytes_left;
                        }
                        let task = UploadTask::results(&user_id, &task_id, task_dir.path());
                        let report = upload_results(uploader, &scoped, &task);
                        files_left = files_left.saturating_sub(report.uploaded + report.failed);
                        bytes_left = bytes_left.saturating_sub(report.bytes);
                        if report.has_activity() {
                            outcomes.push(UploadOutcome { task, report });
                        }
                    }
                }
            }
        }

        outcomes
    }
}

/// 证据清单文件名：固定在任务录像目录根部，随下载导出一起打包。
pub const EVIDENCE_MANIFEST_FILE: &str = "evidence_manifest.json";

/// 证据通道优先级：默认只用烧框流；没有烧框分片时才回退原始流。
const PRIMARY_EVIDENCE_CHANNELS: [&str; 2] = ["annotated", "ir_annotated"];
const FALLBACK_EVIDENCE_CHANNELS: [&str; 2] = ["rgb", "ir"];

/// 读取单个通道的播放列表，返回 `(裸文件名, 秒时长)`。
///
/// 只认 `.ts` 行；`#EXT-X-DISCONTINUITY` 不断开累计时间，保证同一会话内
/// 分片起止时间是单调的，链根顺序可复现。
fn read_playlist_segments(path: &Path) -> Vec<(String, f64)> {
    let Ok(content) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut pending_duration: Option<f64> = None;
    let mut segments = Vec::new();
    for line in content.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("#EXTINF:") {
            pending_duration = rest.split(',').next().and_then(|value| value.parse().ok());
            continue;
        }
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.ends_with(".ts") {
            let name = Path::new(line)
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(line)
                .to_string();
            segments.push((name, pending_duration.take().unwrap_or(1.0)));
        }
    }
    segments
}

/// 把一个 HLS 通道的实际分片转换成证据段；缺失文件跳过（已被保洁删除）。
fn channel_evidence(dir: &Path, channel: &str) -> Vec<EvidenceSegment> {
    let playlist = dir.join(format!("stream_{channel}.m3u8"));
    let mut cursor_ms = 0i64;
    let mut segments = Vec::new();
    for (file, duration) in read_playlist_segments(&playlist) {
        let path = dir.join(&file);
        let start_pts_ms = cursor_ms;
        cursor_ms = cursor_ms.saturating_add((duration.max(0.0) * 1000.0).round() as i64);
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        let Ok(sha256) = evidence::sha256_file(&path) else {
            continue;
        };
        segments.push(EvidenceSegment {
            file,
            sha256,
            size_bytes: meta.len(),
            start_pts_ms,
            end_pts_ms: cursor_ms,
        });
    }
    segments
}

/// 收集流任务证据：优先烧框流（证据源），没有分片时回退原始流。
pub fn collect_stream_evidence(dir: &Path) -> Vec<EvidenceSegment> {
    let mut segments: Vec<EvidenceSegment> = PRIMARY_EVIDENCE_CHANNELS
        .iter()
        .flat_map(|channel| channel_evidence(dir, channel))
        .collect();
    if segments.is_empty() {
        segments = FALLBACK_EVIDENCE_CHANNELS
            .iter()
            .flat_map(|channel| channel_evidence(dir, channel))
            .collect();
    }
    segments
}

fn write_manifest(
    dir: &Path,
    task_id: &str,
    session_id: &str,
    segments: Vec<EvidenceSegment>,
) -> anyhow::Result<EvidenceManifest> {
    std::fs::create_dir_all(dir)?;
    let manifest = evidence::build_manifest(
        task_id,
        session_id,
        fg_domain::time::now_epoch_ms(),
        segments,
    );
    let json = serde_json::to_vec_pretty(&manifest)?;
    std::fs::write(dir.join(EVIDENCE_MANIFEST_FILE), json)?;
    Ok(manifest)
}

/// 生成并落盘流任务证据清单（停止时与下载导出时各调用一次）。
pub fn write_stream_evidence_manifest(
    dir: &Path,
    task_id: &str,
    session_id: &str,
) -> anyhow::Result<EvidenceManifest> {
    write_manifest(dir, task_id, session_id, collect_stream_evidence(dir))
}

/// 生成文件任务（图片/视频）结果目录的证据清单。
///
/// 结果文件没有媒体时间轴，`start/end` 统一为 0；清单本身不进入清单，
/// 重复生成不会自我嵌套。
pub fn write_file_evidence_manifest(
    dir: &Path,
    task_id: &str,
    session_id: &str,
) -> anyhow::Result<EvidenceManifest> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok())
                .map(|entry| entry.file_name().to_string_lossy().to_string())
                .collect()
        })
        .unwrap_or_default();
    names.sort();

    let mut segments = Vec::new();
    for name in names {
        if name == EVIDENCE_MANIFEST_FILE {
            continue;
        }
        let path = dir.join(&name);
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let Ok(sha256) = evidence::sha256_file(&path) else {
            continue;
        };
        segments.push(EvidenceSegment {
            file: name,
            sha256,
            size_bytes: meta.len(),
            start_pts_ms: 0,
            end_pts_ms: 0,
        });
    }
    write_manifest(dir, task_id, session_id, segments)
}

/// 目录内所有 `.ts` 分片的大小与修改时间（epoch 毫秒）。
pub fn collect_segment_stats(dir: &Path) -> Vec<SegmentStat> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut stats = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("ts") {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let modified_at_ms = meta
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|elapsed| elapsed.as_millis() as i64)
            .unwrap_or(0);
        stats.push(SegmentStat {
            file: entry.file_name().to_string_lossy().to_string(),
            size_bytes: meta.len(),
            modified_at_ms,
        });
    }
    stats
}

/// 生命周期决策的纯函数包装：只输出保留/删除名单，不执行删除。
pub fn plan_stopped_segments(
    policy: &EvidencePolicy,
    now_ms: i64,
    stats: &[SegmentStat],
    active_refs: &[String],
) -> LifecycleAction {
    evidence::plan_lifecycle(policy, now_ms, stats, active_refs)
}

/// 只删除决策 `delete` 名单里的分片，返回释放字节；`keep` 永不触碰。
pub fn apply_lifecycle_action(dir: &Path, action: &LifecycleAction) -> u64 {
    let mut freed = 0u64;
    for file in &action.delete {
        let path = dir.join(file);
        if let Ok(meta) = std::fs::metadata(&path) {
            if std::fs::remove_file(&path).is_ok() {
                freed = freed.saturating_add(meta.len());
            }
        }
    }
    freed
}

/// 统计目录总大小与最新文件时间。
fn dir_usage(path: &std::path::Path) -> (u64, Option<SystemTime>) {
    let mut size = 0u64;
    let mut newest: Option<SystemTime> = None;
    let Ok(entries) = std::fs::read_dir(path) else {
        return (0, None);
    };
    for entry in entries.filter_map(|e| e.ok()) {
        let Ok(meta) = entry.metadata() else { continue };
        if meta.is_file() {
            size += meta.len();
            if let Ok(modified) = meta.modified() {
                newest = Some(newest.map_or(modified, |t| t.max(modified)));
            }
        }
    }
    (size, newest)
}

/// 删除目录内已不被 m3u8 引用的分片（保留最近 grace 内的文件，避免误删刚写入的分片）。
fn sweep_unlisted_segments(dir: &std::path::Path, grace: Duration) -> u64 {
    let mut referenced: HashSet<String> = HashSet::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("m3u8") {
            continue;
        }
        if let Ok(content) = std::fs::read_to_string(&path) {
            for line in content.lines() {
                let line = line.trim();
                if line.ends_with(".ts") {
                    referenced.insert(line.to_string());
                }
            }
        }
    }
    if referenced.is_empty() {
        return 0;
    }

    let now = SystemTime::now();
    let mut freed = 0u64;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("ts") {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if referenced.contains(&name) {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        let old_enough = meta
            .modified()
            .map(|t| now.duration_since(t).unwrap_or_default() > grace)
            .unwrap_or(false);
        if old_enough && std::fs::remove_file(&path).is_ok() {
            freed += meta.len();
        }
    }
    freed
}

/// 记录写线程：把短时间内的多条记录合并成一次事务提交。
async fn run_record_writer(mut rx: mpsc::Receiver<RecordJob>, pool: Database) {
    loop {
        let Some(first) = rx.recv().await else { break };
        let mut detections: Vec<DetectionInsert> = Vec::new();
        let mut tracks: Vec<TrackInsert> = Vec::new();
        collect(first, &mut detections, &mut tracks);

        // 再等 30ms 收集同批记录，最多 512 条，兼顾吞吐与延迟。
        while detections.len() + tracks.len() < 512 {
            match tokio::time::timeout(Duration::from_millis(30), rx.recv()).await {
                Ok(Some(job)) => collect(job, &mut detections, &mut tracks),
                _ => break,
            }
        }

        let repo = fg_store::repo::RecordRepository::from_database(pool.clone());
        if let Err(err) = repo.write_batch(&detections, &tracks).await {
            tracing::error!("[DB] 检测批次提交失败: {err}");
        }
    }
}

fn collect(job: RecordJob, detections: &mut Vec<DetectionInsert>, tracks: &mut Vec<TrackInsert>) {
    match job {
        RecordJob::Detections(mut rows) => detections.append(&mut rows),
        RecordJob::Track(row) => tracks.push(*row),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn sweeper_removes_segments_not_in_playlist() {
        let dir = std::env::temp_dir().join(format!("fg-sweep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("p.m3u8"), "#EXTM3U\n#EXTINF:1,\ns1.ts\n").unwrap();
        for name in ["s1.ts", "s2.ts"] {
            let mut file = std::fs::File::create(dir.join(name)).unwrap();
            file.write_all(b"xxxx").unwrap();
        }
        std::thread::sleep(Duration::from_millis(20));
        let freed = sweep_unlisted_segments(&dir, Duration::from_millis(1));
        assert!(freed > 0);
        assert!(dir.join("s1.ts").exists(), "被引用的分片不能删");
        assert!(!dir.join("s2.ts").exists(), "未被引用的分片应删除");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
