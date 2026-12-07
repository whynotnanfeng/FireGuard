//! 跨流动态批处理、GPU 共享预算与优先级抢占降级（M4-01..M4-03）。
//!
//! # 与 M0 基准的关系
//!
//! [`BatchConfig`] 的 `max_batch` / `wait_window_ms` / `latency_budget_ms` 是**设计输入**，
//! 必须由 M0 的「动态批处理延迟-吞吐曲线」实测决定（见 `development-plan.md` 第 6 章 M4、
//! 第 8.2 节）。本文件提供的默认值只是保守占位值，用于让模块可编译、可单测，
//! **不得**作为验收指标，也不得据此宣称达到 M4 吞吐目标。
//!
//! 同理，[`GpuSharingConfig`] 的显存预算与会话数默认值仅作保守回落，
//! 真实取值由 M0 的显存占用 / 单卡多进程竞争基准推导。
//!
//! # 实现边界（重要）
//!
//! - 这里只有**逻辑实现**：真正的推理由注入的 [`BatchRunner`] 完成。
//!   生产接线点是「把 `Detector::detect` 包装成同步 runner，并在线程池 / `spawn_blocking`
//!   中执行」，本模块不直接依赖 ONNX Runtime。
//! - [`BatchRunner::run`] 是同步接口，方便单测；worker 在独立 OS 线程中调用它，
//!   因此不会占用 Tokio 运行时线程。真实 ORT 调用方仍需自行处理长耗时（见
//!   `fg-infer` 的会话池与 Rayon 线程池）。
//! - MPS / MIG **没有调用任何厂商 API**：只是对「部署侧是否已启用共享」做布尔/预算校验，
//!   并给出排队、串行复用或拒绝等明确决策。
//! - 未实现：CUDA Stream 级并发、跨进程显存核算、动态重平衡、真实 GPU OOM 回调。
//!   这些都需要目标硬件（M0 的 C 档）到位后补齐。

use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use tokio::sync::oneshot;

/// 注入时钟：所有等待窗口 / 截止时间计算都走它，便于测试替身。
pub trait Clock: Send + Sync {
    /// 当前时间（Unix epoch 毫秒）。
    fn now_ms(&self) -> i64;
}

/// 系统时钟（生产默认）。
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|d| i64::try_from(d.as_millis()).ok())
            .unwrap_or(0)
    }
}

/// 手动时钟：单测可显式推进时间，避免依赖真实 sleep。
#[derive(Debug)]
pub struct ManualClock {
    inner: AtomicI64,
}

impl ManualClock {
    /// 以指定毫秒值创建。
    pub fn new(now_ms: i64) -> Self {
        Self {
            inner: AtomicI64::new(now_ms),
        }
    }

    /// 向前推进 `delta_ms` 毫秒。
    pub fn advance(&self, delta_ms: i64) {
        self.inner.fetch_add(delta_ms, Ordering::SeqCst);
    }

    /// 直接设置当前时间。
    pub fn set(&self, now_ms: i64) {
        self.inner.store(now_ms, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now_ms(&self) -> i64 {
        self.inner.load(Ordering::SeqCst)
    }
}

/// 一帧输入的张量描述。
///
/// 只保留批处理调度需要的元信息与原始字节；如何解释字节由 [`BatchRunner`] 决定
/// （可对照 `fg_contracts::ports::inference_runtime::FrameInput`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchPayload {
    pub width: u32,
    pub height: u32,
    pub channels: u32,
    pub bytes: Vec<u8>,
}

impl BatchPayload {
    /// 构造一帧描述。
    pub fn new(width: u32, height: u32, channels: u32, bytes: Vec<u8>) -> Self {
        Self {
            width,
            height,
            channels,
            bytes,
        }
    }
}

/// 进入批处理的一次推理请求。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchRequest {
    /// 请求 id（同一流内唯一，用于把结果投递回对应等待者）。
    pub id: String,
    /// 来源视频流 id；多流共享同一批。
    pub stream_id: String,
    /// 帧数据描述。
    pub payload: BatchPayload,
    /// 入队时间（毫秒）；等待窗口与延迟预算都从这一刻起算。
    pub enqueued_at_ms: i64,
    /// 调用方显式截止时间；与 `latency_budget_ms` 取更早者。
    pub deadline_ms: Option<i64>,
    /// 优先级，数值越大越高。
    pub priority: u8,
}

impl BatchRequest {
    /// 构造请求（默认优先级 0、无显式截止时间）。
    pub fn new(
        id: impl Into<String>,
        stream_id: impl Into<String>,
        payload: BatchPayload,
        enqueued_at_ms: i64,
    ) -> Self {
        Self {
            id: id.into(),
            stream_id: stream_id.into(),
            payload,
            enqueued_at_ms,
            deadline_ms: None,
            priority: 0,
        }
    }

    /// 设置显式截止时间。
    pub fn with_deadline(mut self, deadline_ms: i64) -> Self {
        self.deadline_ms = Some(deadline_ms);
        self
    }

    /// 设置优先级。
    pub fn with_priority(mut self, priority: u8) -> Self {
        self.priority = priority;
        self
    }

    /// 本请求允许的最晚执行时间：`enqueued_at + latency_budget` 与显式 deadline 取小。
    pub fn effective_deadline_ms(&self, latency_budget_ms: u64) -> i64 {
        let budget = self
            .enqueued_at_ms
            .saturating_add(i64::try_from(latency_budget_ms).unwrap_or(i64::MAX));
        match self.deadline_ms {
            Some(deadline) => deadline.min(budget),
            None => budget,
        }
    }
}

/// 批处理配置。
///
/// 默认值为保守占位，必须按 M0 曲线覆盖，见模块文档。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatchConfig {
    /// 单批最多请求数（上限）。
    pub max_batch: usize,
    /// 从该批第一个请求入队起，最多再等多久凑批。
    pub wait_window_ms: u64,
    /// 任何请求从入队到开始执行的最大允许延迟。
    pub latency_budget_ms: u64,
    /// 排队等待通道容量；满时按 `allow_degrade` 处理。
    pub queue_capacity: usize,
    /// 队列满时是否允许降级为 batch=1 直跑；false 则直接返回 `QueueFull`。
    pub allow_degrade: bool,
}

impl Default for BatchConfig {
    fn default() -> Self {
        Self {
            max_batch: 4,
            wait_window_ms: 10,
            latency_budget_ms: 50,
            queue_capacity: 64,
            allow_degrade: true,
        }
    }
}

impl BatchConfig {
    /// 修正非法/危险取值，保证 worker 不会因 0 容量或 0 批大小卡死。
    pub fn sanitized(mut self) -> Self {
        self.max_batch = self.max_batch.max(1);
        self.queue_capacity = self.queue_capacity.max(1);
        self
    }
}

/// 单条推理结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchOutput {
    /// 对应请求 id。
    pub id: String,
    /// 来源视频流 id。
    pub stream_id: String,
    /// 推理结果载荷（真实实现为序列化后的检测结果；单测用占位字节）。
    pub payload: Vec<u8>,
    /// 是否由降级路径（batch=1 直跑）产生。
    pub degraded: bool,
}

/// 单个请求的结果接收端。
///
/// 外层 `Result` 来自 `submit`；内层 `Result` 表示该请求的执行结果。
pub type BatchReceiver = oneshot::Receiver<Result<BatchOutput, BatchError>>;

/// 批处理错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchError {
    /// 队列已满且不允许降级。
    QueueFull { capacity: usize },
    /// 批处理器已关闭。
    Shutdown,
    /// runner 返回的结果数量少于请求数量。
    MissingResult(String),
    /// runner 显式报告的执行失败。
    Runner(String),
}

impl fmt::Display for BatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::QueueFull { capacity } => write!(f, "批处理队列已满（容量 {capacity}）"),
            Self::Shutdown => write!(f, "批处理器已关闭"),
            Self::MissingResult(id) => write!(f, "缺少请求 {id} 的执行结果"),
            Self::Runner(message) => write!(f, "批处理执行失败：{message}"),
        }
    }
}

impl std::error::Error for BatchError {}

/// 可注入的批次执行器。
///
/// 约定：返回结果的**数量与顺序必须与 `batch` 一致**；少返回的请求会收到
/// [`BatchError::MissingResult`]。实现必须是 `Send + Sync`，因为降级直跑会在
/// 调用线程之外执行。
pub trait BatchRunner: Send + Sync + 'static {
    /// 同步执行一批请求；真实 ORT 调用方可在线程池中实现本方法。
    fn run(&self, batch: &[BatchRequest]) -> Vec<Result<BatchOutput, BatchError>>;
}

impl<F> BatchRunner for F
where
    F: Fn(&[BatchRequest]) -> Vec<Result<BatchOutput, BatchError>> + Send + Sync + 'static,
{
    fn run(&self, batch: &[BatchRequest]) -> Vec<Result<BatchOutput, BatchError>> {
        self(batch)
    }
}

/// 单批执行的观测记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchRecord {
    /// 本批请求数。
    pub size: usize,
    /// 从最早入队到开始执行的时间。
    pub wait_ms: u64,
    /// runner 执行耗时。
    pub exec_ms: u64,
    /// 是否为降级直跑。
    pub degraded: bool,
    /// 开始执行的时间戳。
    pub at_ms: i64,
}

/// 批处理统计快照。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BatchStatsSnapshot {
    pub submitted: u64,
    pub executed_batches: u64,
    pub executed_requests: u64,
    pub degraded_runs: u64,
    pub rejected_queue_full: u64,
    pub rejected_shutdown: u64,
    pub max_batch_size: usize,
    pub total_wait_ms: u64,
    pub total_exec_ms: u64,
    /// 最近若干批（最多 32 条，先进先出）。
    pub recent: Vec<BatchRecord>,
}

impl BatchStatsSnapshot {
    /// 平均批大小。
    pub fn avg_batch_size(&self) -> f64 {
        if self.executed_batches == 0 {
            0.0
        } else {
            self.executed_requests as f64 / self.executed_batches as f64
        }
    }

    /// 平均凑批等待时间（毫秒）。
    pub fn avg_wait_ms(&self) -> f64 {
        if self.executed_batches == 0 {
            0.0
        } else {
            self.total_wait_ms as f64 / self.executed_batches as f64
        }
    }

    /// 平均执行耗时（毫秒）。
    pub fn avg_exec_ms(&self) -> f64 {
        if self.executed_batches == 0 {
            0.0
        } else {
            self.total_exec_ms as f64 / self.executed_batches as f64
        }
    }
}

const RECENT_LIMIT: usize = 32;

#[derive(Debug, Default)]
struct StatsInner {
    submitted: u64,
    executed_batches: u64,
    executed_requests: u64,
    degraded_runs: u64,
    rejected_queue_full: u64,
    rejected_shutdown: u64,
    max_batch_size: usize,
    total_wait_ms: u64,
    total_exec_ms: u64,
    recent: VecDeque<BatchRecord>,
}

impl StatsInner {
    fn snapshot(&self) -> BatchStatsSnapshot {
        BatchStatsSnapshot {
            submitted: self.submitted,
            executed_batches: self.executed_batches,
            executed_requests: self.executed_requests,
            degraded_runs: self.degraded_runs,
            rejected_queue_full: self.rejected_queue_full,
            rejected_shutdown: self.rejected_shutdown,
            max_batch_size: self.max_batch_size,
            total_wait_ms: self.total_wait_ms,
            total_exec_ms: self.total_exec_ms,
            recent: self.recent.iter().cloned().collect(),
        }
    }

    fn record(&mut self, record: BatchRecord) {
        self.executed_batches += 1;
        self.executed_requests += record.size as u64;
        self.max_batch_size = self.max_batch_size.max(record.size);
        self.total_wait_ms += record.wait_ms;
        self.total_exec_ms += record.exec_ms;
        if record.degraded {
            self.degraded_runs += 1;
        }
        if self.recent.len() >= RECENT_LIMIT {
            self.recent.pop_front();
        }
        self.recent.push_back(record);
    }
}

struct Envelope {
    request: BatchRequest,
    tx: oneshot::Sender<Result<BatchOutput, BatchError>>,
}

/// 跨流动态批处理器。
///
/// 构造时启动一个独立 worker 线程：收集请求 → 排序 → 调用 [`BatchRunner`] →
/// 通过 `oneshot` 把结果投递回各自等待者。`submit` 本身不阻塞。
pub struct DynamicBatcher {
    config: BatchConfig,
    runner: Arc<dyn BatchRunner>,
    clock: Arc<dyn Clock>,
    tx: Mutex<Option<SyncSender<Envelope>>>,
    stats: Arc<Mutex<StatsInner>>,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
    closed: AtomicBool,
}

impl DynamicBatcher {
    /// 用系统时钟创建并启动 worker。
    pub fn new(config: BatchConfig, runner: Arc<dyn BatchRunner>) -> Self {
        Self::with_clock(config, runner, Arc::new(SystemClock))
    }

    /// 用可注入时钟创建（单测/仿真用）。
    pub fn with_clock(
        config: BatchConfig,
        runner: Arc<dyn BatchRunner>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        let config = config.sanitized();
        let (tx, rx) = sync_channel(config.queue_capacity);
        let stats = Arc::new(Mutex::new(StatsInner::default()));

        let worker_runner = Arc::clone(&runner);
        let worker_clock = Arc::clone(&clock);
        let worker_stats = Arc::clone(&stats);
        let handle = std::thread::Builder::new()
            .name("fg-batcher".into())
            .spawn(move || worker_loop(rx, config, worker_runner, worker_clock, worker_stats))
            .expect("创建批处理工作线程失败");

        Self {
            config,
            runner,
            clock,
            tx: Mutex::new(Some(tx)),
            stats,
            worker: Mutex::new(Some(handle)),
            closed: AtomicBool::new(false),
        }
    }

    /// 便捷入口：直接传入同步闭包 / runner 实现。
    pub fn start(config: BatchConfig, runner: impl BatchRunner) -> Self {
        let runner: Arc<dyn BatchRunner> = Arc::new(runner);
        Self::new(config, runner)
    }

    /// 当前生效配置。
    pub fn config(&self) -> BatchConfig {
        self.config
    }

    /// 统计快照。
    pub fn stats(&self) -> BatchStatsSnapshot {
        self.stats.lock().snapshot()
    }

    /// 提交一个请求，返回结果通道；不阻塞调用线程。
    ///
    /// 队列满时：`allow_degrade=false` 返回 [`BatchError::QueueFull`]；
    /// `allow_degrade=true` 则把该请求降级为 batch=1 直跑（抢占式绕过排队）。
    ///
    /// # Errors
    /// - [`BatchError::QueueFull`]：队列已满且禁止降级。
    /// - [`BatchError::Shutdown`]：批处理器已关闭。
    pub fn submit(&self, request: BatchRequest) -> Result<BatchReceiver, BatchError> {
        let (tx, rx) = oneshot::channel();
        let envelope = Envelope { request, tx };

        let sender = {
            let guard = self.tx.lock();
            if self.closed.load(Ordering::SeqCst) {
                None
            } else {
                guard.clone()
            }
        };

        let Some(sender) = sender else {
            self.stats.lock().rejected_shutdown += 1;
            return Err(BatchError::Shutdown);
        };

        match sender.try_send(envelope) {
            Ok(()) => {
                self.stats.lock().submitted += 1;
                Ok(rx)
            }
            Err(TrySendError::Full(envelope)) => {
                if !self.config.allow_degrade {
                    self.stats.lock().rejected_queue_full += 1;
                    return Err(BatchError::QueueFull {
                        capacity: self.config.queue_capacity,
                    });
                }
                self.spawn_degraded(envelope);
                self.stats.lock().submitted += 1;
                Ok(rx)
            }
            Err(TrySendError::Disconnected(_)) => {
                self.stats.lock().rejected_shutdown += 1;
                Err(BatchError::Shutdown)
            }
        }
    }

    /// 优雅关闭：关闭入口，让 worker 把已入队请求处理完后退出。
    ///
    /// 调用后 [`submit`](Self::submit) 返回 [`BatchError::Shutdown`]。
    /// 需要等待 worker 退出时再调用 [`join`](Self::join)。
    pub fn shutdown(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let sender = self.tx.lock().take();
        drop(sender);
    }

    /// 等待 worker 线程退出；应在 [`shutdown`](Self::shutdown) 之后调用。
    pub fn join(&self) {
        let handle = self.worker.lock().take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }

    /// 关闭并等待 worker 退出（单测常用）。
    pub fn shutdown_blocking(&self) {
        self.shutdown();
        self.join();
    }

    /// 队列满且允许降级时，在独立线程中以 batch=1 执行。
    fn spawn_degraded(&self, envelope: Envelope) {
        let runner = Arc::clone(&self.runner);
        let clock = Arc::clone(&self.clock);
        let stats = Arc::clone(&self.stats);

        let _ = std::thread::Builder::new()
            .name("fg-batcher-degraded".into())
            .spawn(move || {
                let Envelope { request, tx } = envelope;
                let started = clock.now_ms();
                let mut outputs = runner.run(std::slice::from_ref(&request)).into_iter();
                let exec_ms = elapsed_ms(clock.as_ref(), started);
                let result = match outputs.next() {
                    Some(Ok(mut output)) => {
                        output.degraded = true;
                        Ok(output)
                    }
                    Some(Err(err)) => Err(err),
                    None => Err(BatchError::MissingResult(request.id.clone())),
                };
                record_batch(
                    &stats,
                    BatchRecord {
                        size: 1,
                        wait_ms: 0,
                        exec_ms,
                        degraded: true,
                        at_ms: started,
                    },
                );
                let _ = tx.send(result);
            });
    }
}

impl Drop for DynamicBatcher {
    fn drop(&mut self) {
        // 关闭入口，让 worker 处理完缓冲后自然退出；不在此 join，避免析构阻塞。
        self.closed.store(true, Ordering::SeqCst);
    }
}

fn elapsed_ms(clock: &dyn Clock, started_ms: i64) -> u64 {
    u64::try_from(clock.now_ms() - started_ms).unwrap_or(0)
}

fn ms_to_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn record_batch(stats: &Mutex<StatsInner>, record: BatchRecord) {
    stats.lock().record(record);
}

fn worker_loop(
    rx: Receiver<Envelope>,
    config: BatchConfig,
    runner: Arc<dyn BatchRunner>,
    clock: Arc<dyn Clock>,
    stats: Arc<Mutex<StatsInner>>,
) {
    loop {
        let first = match rx.recv() {
            Ok(envelope) => envelope,
            Err(_) => break,
        };
        let mut batch = vec![first];

        // 凑批：满批立即触发；否则等窗口，但任何请求都不得越过延迟预算/显式 deadline。
        while batch.len() < config.max_batch {
            let now = clock.now_ms();
            let earliest_enqueued = batch
                .iter()
                .map(|e| e.request.enqueued_at_ms)
                .min()
                .unwrap_or(now);
            let window_deadline =
                earliest_enqueued.saturating_add(ms_to_i64(config.wait_window_ms));
            let earliest_deadline = batch
                .iter()
                .map(|e| e.request.effective_deadline_ms(config.latency_budget_ms))
                .min()
                .unwrap_or(i64::MAX);
            let wake_at = window_deadline.min(earliest_deadline);

            if now >= wake_at {
                break;
            }

            let remaining = u64::try_from(wake_at - now).unwrap_or(0);
            let wait = remaining.min(5_000);
            match rx.recv_timeout(Duration::from_millis(wait.max(1))) {
                Ok(envelope) => batch.push(envelope),
                Err(RecvTimeoutError::Timeout) => {
                    // 若只是保护性短等待，继续按窗口累计；否则窗口已到。
                    if remaining <= 5_000 {
                        break;
                    }
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }

        execute_batch(batch, runner.as_ref(), clock.as_ref(), &stats);
    }
}

fn execute_batch(
    batch: Vec<Envelope>,
    runner: &dyn BatchRunner,
    clock: &dyn Clock,
    stats: &Mutex<StatsInner>,
) {
    if batch.is_empty() {
        return;
    }

    let now = clock.now_ms();
    let earliest_enqueued = batch
        .iter()
        .map(|e| e.request.enqueued_at_ms)
        .min()
        .unwrap_or(now);
    let wait_ms = u64::try_from(now - earliest_enqueued).unwrap_or(0);
    let size = batch.len();

    // priority 降序、入队时间升序；`sort_by` 是稳定排序，同优先级保持提交顺序。
    let mut items: Vec<(
        BatchRequest,
        oneshot::Sender<Result<BatchOutput, BatchError>>,
    )> = batch.into_iter().map(|e| (e.request, e.tx)).collect();
    items.sort_by(|a, b| {
        b.0.priority
            .cmp(&a.0.priority)
            .then(a.0.enqueued_at_ms.cmp(&b.0.enqueued_at_ms))
    });

    let (requests, senders): (Vec<_>, Vec<_>) = items.into_iter().unzip();
    let started = clock.now_ms();
    let mut outputs = runner.run(&requests).into_iter();
    let exec_ms = elapsed_ms(clock, started);

    for (request, tx) in requests.into_iter().zip(senders) {
        let result = match outputs.next() {
            Some(result) => result,
            None => Err(BatchError::MissingResult(request.id.clone())),
        };
        let _ = tx.send(result);
    }

    record_batch(
        stats,
        BatchRecord {
            size,
            wait_ms,
            exec_ms,
            degraded: false,
            at_ms: started,
        },
    );
}

/// 排队中的请求摘要，用于抢占决策。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingRequest {
    pub id: String,
    pub stream_id: String,
    pub priority: u8,
    pub enqueued_at_ms: i64,
}

impl PendingRequest {
    /// 从 [`BatchRequest`] 生成摘要。
    pub fn from_request(request: &BatchRequest) -> Self {
        Self {
            id: request.id.clone(),
            stream_id: request.stream_id.clone(),
            priority: request.priority,
            enqueued_at_ms: request.enqueued_at_ms,
        }
    }
}

/// 抢占决策。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreemptionDecision {
    /// 无更低优先级的排队请求，无需抢占。
    None,
    /// 高优先级到达：低优先级请求降级为 batch=1 立即执行。
    DegradeToSingle { victims: Vec<String> },
    /// 高优先级到达但禁止降级：低优先级请求继续排队。
    Defer { victims: Vec<String> },
}

/// 根据新到高优先级请求，计划对排队中低优先级请求的处置。
///
/// `allow_degrade=true` 时把低优先级请求降级为 batch=1 直跑，否则延后。
/// 只影响严格低于新请求优先级的元素；同优先级不抢占（保持 FIFO 公平）。
pub fn decide_preemption(
    pending: &[PendingRequest],
    newcomer: &PendingRequest,
    config: &BatchConfig,
) -> PreemptionDecision {
    let victims: Vec<String> = pending
        .iter()
        .filter(|item| item.id != newcomer.id && item.priority < newcomer.priority)
        .map(|item| item.id.clone())
        .collect();

    if victims.is_empty() {
        return PreemptionDecision::None;
    }

    if config.allow_degrade {
        PreemptionDecision::DegradeToSingle { victims }
    } else {
        PreemptionDecision::Defer { victims }
    }
}

/// GPU 共享模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuSharingMode {
    /// 不启用多进程共享（单进程独占 / 串行复用）。
    None,
    /// NVIDIA Multi-Process Service。
    Mps,
    /// NVIDIA MIG 实例分区。
    Mig,
}

/// GPU 共享与显存预算配置。
///
/// 默认值只是保守占位，必须由 M0 的显存基准覆盖，见模块文档。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuSharingConfig {
    pub mode: GpuSharingMode,
    /// 允许本进程使用的显存上限（MB）。
    pub vram_budget_mb: u64,
    /// 同时在册的推理会话上限。
    pub max_concurrent_sessions: u32,
    /// 每个会话的预估显存占用（MB）；请求可覆盖。
    pub per_session_vram_mb: u64,
}

impl Default for GpuSharingConfig {
    fn default() -> Self {
        // 保守占位：小显存消费级显卡也能跑起来。真实值按 M0 曲线设置。
        Self {
            mode: GpuSharingMode::None,
            vram_budget_mb: 2048,
            max_concurrent_sessions: 2,
            per_session_vram_mb: 768,
        }
    }
}

/// 申请一个推理会话。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionRequest {
    pub session_id: u64,
    /// 覆盖默认单会话显存估算（MB）。
    pub vram_mb: Option<u64>,
}

impl SessionRequest {
    /// 使用默认会话显存估算。
    pub fn new(session_id: u64) -> Self {
        Self {
            session_id,
            vram_mb: None,
        }
    }

    /// 显式指定该会话显存占用。
    pub fn with_vram(session_id: u64, vram_mb: u64) -> Self {
        Self {
            session_id,
            vram_mb: Some(vram_mb),
        }
    }
}

/// 资源压力原因，便于调用方记录/告警。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpuPressure {
    /// 预测会超出显存预算（OOM 预测）。
    VramExceeded {
        requested_mb: u64,
        used_mb: u64,
        budget_mb: u64,
    },
    /// 已达到并发会话上限。
    SessionLimitReached { active: u32, max: u32 },
    /// 未启用共享，只能串行复用已有会话。
    NoSharingSupport { active: u32 },
    /// 配置或请求非法。
    InvalidRequest(String),
}

/// 降级动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DegradeAction {
    /// 降级为 batch=1 立即执行。
    ImmediateSingle,
    /// 保持排队，等资源释放后重试。
    Deferred,
    /// 复用单会话串行执行。
    Serialized,
    /// 明确拒绝。
    Reject,
}

/// 显存预算准入结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpuDecision {
    /// 允许新建会话。
    Admit { session_id: u64, vram_mb: u64 },
    /// 资源不足但可降级（排队 / 串行复用），不是静默失败。
    Degraded {
        action: DegradeAction,
        reason: GpuPressure,
    },
    /// 硬约束拒绝（OOM 预测超预算、非法请求）。
    Reject { reason: GpuPressure },
}

impl GpuDecision {
    /// 是否允许立即新建会话。
    pub fn is_admitted(&self) -> bool {
        matches!(self, Self::Admit { .. })
    }

    /// 若为降级决策，返回对应动作。
    pub fn degrade_action(&self) -> Option<DegradeAction> {
        match self {
            Self::Degraded { action, .. } => Some(*action),
            _ => None,
        }
    }
}

/// 显存预算快照。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuBudgetSnapshot {
    pub used_vram_mb: u64,
    pub active_sessions: u32,
    pub free_vram_mb: u64,
}

#[derive(Debug, Clone, Copy)]
struct SessionAllocation {
    session_id: u64,
    vram_mb: u64,
}

/// 单进程内的 GPU 显存预算账本。
///
/// 只做逻辑准入/释放，不调用 MPS/MIG API；部署侧是否真的启用了共享由
/// [`GpuSharingConfig::mode`] 声明，本结构据此选择排队或串行。
pub struct GpuBudget {
    config: GpuSharingConfig,
    sessions: Mutex<Vec<SessionAllocation>>,
}

impl GpuBudget {
    /// 用给定配置创建账本。
    pub fn new(config: GpuSharingConfig) -> Self {
        Self {
            config,
            sessions: Mutex::new(Vec::new()),
        }
    }

    /// 当前配置。
    pub fn config(&self) -> GpuSharingConfig {
        self.config
    }

    /// 已占用显存（MB）。
    pub fn used_vram_mb(&self) -> u64 {
        self.sessions.lock().iter().map(|s| s.vram_mb).sum()
    }

    /// 活跃会话数。
    pub fn active_sessions(&self) -> u32 {
        self.sessions.lock().len().try_into().unwrap_or(u32::MAX)
    }

    /// 快照。
    pub fn snapshot(&self) -> GpuBudgetSnapshot {
        let sessions = self.sessions.lock();
        let used: u64 = sessions.iter().map(|s| s.vram_mb).sum();
        GpuBudgetSnapshot {
            used_vram_mb: used,
            active_sessions: sessions.len().try_into().unwrap_or(u32::MAX),
            free_vram_mb: self.config.vram_budget_mb.saturating_sub(used),
        }
    }

    /// 申请一个会话并原子地更新账本。
    ///
    /// 判定顺序：已存在 → 直接复用；会话数上限 → 降级；显存预测超预算 → 拒绝。
    pub fn admission(&self, request: SessionRequest) -> GpuDecision {
        let mut sessions = self.sessions.lock();

        if let Some(existing) = sessions.iter().find(|s| s.session_id == request.session_id) {
            return GpuDecision::Admit {
                session_id: existing.session_id,
                vram_mb: existing.vram_mb,
            };
        }

        let per_session = request.vram_mb.unwrap_or(self.config.per_session_vram_mb);
        if per_session == 0
            || self.config.max_concurrent_sessions == 0
            || self.config.vram_budget_mb == 0
        {
            return GpuDecision::Reject {
                reason: GpuPressure::InvalidRequest("会话显存、并发上限或显存预算为 0".to_string()),
            };
        }

        let active: u32 = sessions.len().try_into().unwrap_or(u32::MAX);
        if active >= self.config.max_concurrent_sessions {
            let (action, reason) = match self.config.mode {
                GpuSharingMode::None => (
                    DegradeAction::Serialized,
                    GpuPressure::NoSharingSupport { active },
                ),
                GpuSharingMode::Mps | GpuSharingMode::Mig => (
                    DegradeAction::Deferred,
                    GpuPressure::SessionLimitReached {
                        active,
                        max: self.config.max_concurrent_sessions,
                    },
                ),
            };
            return GpuDecision::Degraded { action, reason };
        }

        let used: u64 = sessions.iter().map(|s| s.vram_mb).sum();
        let predicted = used.saturating_add(per_session);
        if predicted > self.config.vram_budget_mb {
            return GpuDecision::Reject {
                reason: GpuPressure::VramExceeded {
                    requested_mb: per_session,
                    used_mb: used,
                    budget_mb: self.config.vram_budget_mb,
                },
            };
        }

        sessions.push(SessionAllocation {
            session_id: request.session_id,
            vram_mb: per_session,
        });
        GpuDecision::Admit {
            session_id: request.session_id,
            vram_mb: per_session,
        }
    }

    /// 是否可立即新建会话（不推动账本）。
    pub fn can_admit(&self, request: SessionRequest) -> bool {
        // 这里只做查询，不能修改账本；`admission` 的 Admit 分支才有副作用。
        let sessions = self.sessions.lock();
        let per_session = request.vram_mb.unwrap_or(self.config.per_session_vram_mb);
        if per_session == 0
            || self.config.max_concurrent_sessions == 0
            || self.config.vram_budget_mb == 0
        {
            return false;
        }
        if sessions.iter().any(|s| s.session_id == request.session_id) {
            return true;
        }
        let active: u32 = sessions.len().try_into().unwrap_or(u32::MAX);
        if active >= self.config.max_concurrent_sessions {
            return false;
        }
        let used: u64 = sessions.iter().map(|s| s.vram_mb).sum();
        used.saturating_add(per_session) <= self.config.vram_budget_mb
    }

    /// 释放会话，返回释放的显存（MB）；不存在返回 `None`。
    pub fn release(&self, session_id: u64) -> Option<u64> {
        let mut sessions = self.sessions.lock();
        let index = sessions.iter().position(|s| s.session_id == session_id)?;
        Some(sessions.remove(index).vram_mb)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    // ---------- 测试替身 ----------

    fn echo_outputs(batch: &[BatchRequest]) -> Vec<Result<BatchOutput, BatchError>> {
        batch
            .iter()
            .map(|request| {
                Ok(BatchOutput {
                    id: request.id.clone(),
                    stream_id: request.stream_id.clone(),
                    payload: request.payload.bytes.clone(),
                    degraded: false,
                })
            })
            .collect()
    }

    struct EchoRunner;

    impl BatchRunner for EchoRunner {
        fn run(&self, batch: &[BatchRequest]) -> Vec<Result<BatchOutput, BatchError>> {
            echo_outputs(batch)
        }
    }

    struct RecordingRunner {
        batches: Arc<Mutex<Vec<Vec<String>>>>,
    }

    impl BatchRunner for RecordingRunner {
        fn run(&self, batch: &[BatchRequest]) -> Vec<Result<BatchOutput, BatchError>> {
            self.batches
                .lock()
                .push(batch.iter().map(|r| r.id.clone()).collect());
            echo_outputs(batch)
        }
    }

    struct ShapeRunner {
        a_ms: u64,
        b_ms: u64,
    }

    impl BatchRunner for ShapeRunner {
        fn run(&self, batch: &[BatchRequest]) -> Vec<Result<BatchOutput, BatchError>> {
            let cost = self.a_ms + self.b_ms * batch.len() as u64;
            std::thread::sleep(Duration::from_millis(cost));
            echo_outputs(batch)
        }
    }

    /// 首批执行时阻塞，用于确定性地制造「worker 忙 + 队列满」。
    struct GateRunner {
        started: Arc<AtomicBool>,
        gate: Arc<Mutex<Option<std::sync::mpsc::Receiver<()>>>>,
    }

    impl BatchRunner for GateRunner {
        fn run(&self, batch: &[BatchRequest]) -> Vec<Result<BatchOutput, BatchError>> {
            let gate = self.gate.lock().take();
            self.started.store(true, Ordering::SeqCst);
            if let Some(gate) = gate {
                let _ = gate.recv();
            }
            echo_outputs(batch)
        }
    }

    fn request(id: &str, priority: u8, enqueued_at_ms: i64) -> BatchRequest {
        BatchRequest::new(
            id,
            "stream-1",
            BatchPayload::new(2, 2, 1, vec![1, 2, 3, 4]),
            enqueued_at_ms,
        )
        .with_priority(priority)
    }

    async fn recv_within(rx: BatchReceiver) -> BatchOutput {
        tokio::time::timeout(Duration::from_secs(3), rx)
            .await
            .expect("等待批处理结果超时")
            .expect("批处理结果通道被关闭")
            .expect("批处理执行失败")
    }

    async fn wait_started(flag: &AtomicBool) {
        for _ in 0..400 {
            if flag.load(Ordering::SeqCst) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("等待 runner 启动超时");
    }

    // ---------- M4-01 动态批处理 ----------

    #[tokio::test]
    async fn full_batch_triggers_immediately() {
        let runner = Arc::new(RecordingRunner {
            batches: Arc::new(Mutex::new(Vec::new())),
        });
        let captured = Arc::clone(&runner.batches);
        let batcher = DynamicBatcher::new(
            BatchConfig {
                max_batch: 2,
                wait_window_ms: 500,
                latency_budget_ms: 1_000,
                queue_capacity: 16,
                allow_degrade: false,
            },
            runner,
        );

        let now = SystemClock.now_ms();
        let started = Instant::now();
        let r1 = batcher.submit(request("a", 0, now)).unwrap();
        let r2 = batcher.submit(request("b", 0, now)).unwrap();
        let _ = recv_within(r1).await;
        let _ = recv_within(r2).await;
        let elapsed = started.elapsed();
        batcher.shutdown_blocking();

        assert!(
            elapsed < Duration::from_millis(400),
            "满批应立即触发，实际耗时 {elapsed:?}"
        );
        assert_eq!(
            captured.lock().as_slice(),
            &[vec!["a".to_string(), "b".to_string()]]
        );
    }

    #[tokio::test]
    async fn window_triggers_after_wait() {
        let batcher = DynamicBatcher::new(
            BatchConfig {
                max_batch: 8,
                wait_window_ms: 60,
                latency_budget_ms: 1_000,
                queue_capacity: 16,
                allow_degrade: false,
            },
            Arc::new(EchoRunner),
        );

        let now = SystemClock.now_ms();
        let started = Instant::now();
        let r1 = batcher.submit(request("a", 0, now)).unwrap();
        let r2 = batcher.submit(request("b", 0, now)).unwrap();
        let _ = recv_within(r1).await;
        let _ = recv_within(r2).await;
        let elapsed = started.elapsed();

        let stats = batcher.stats();
        batcher.shutdown_blocking();

        assert!(
            elapsed >= Duration::from_millis(45),
            "应等待凑批窗口，实际耗时 {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_millis(400),
            "不应超过窗口太多，实际耗时 {elapsed:?}"
        );
        assert_eq!(stats.executed_batches, 1);
        assert_eq!(stats.max_batch_size, 2);
    }

    #[tokio::test]
    async fn latency_budget_bounds_wait() {
        let batcher = DynamicBatcher::new(
            BatchConfig {
                max_batch: 8,
                wait_window_ms: 500,
                latency_budget_ms: 40,
                queue_capacity: 16,
                allow_degrade: false,
            },
            Arc::new(EchoRunner),
        );

        let now = SystemClock.now_ms();
        let started = Instant::now();
        let rx = batcher.submit(request("a", 0, now)).unwrap();
        let _ = recv_within(rx).await;
        let elapsed = started.elapsed();
        let stats = batcher.stats();
        batcher.shutdown_blocking();

        assert!(
            elapsed >= Duration::from_millis(30),
            "至少应等满延迟预算附近，实际耗时 {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_millis(300),
            "不得等到完整窗口，实际耗时 {elapsed:?}"
        );
        assert!(stats.recent[0].wait_ms < 300, "记录的等待不应接近窗口");
    }

    #[tokio::test]
    async fn explicit_deadline_bounds_wait() {
        let batcher = DynamicBatcher::new(
            BatchConfig {
                max_batch: 8,
                wait_window_ms: 500,
                latency_budget_ms: 500,
                queue_capacity: 16,
                allow_degrade: false,
            },
            Arc::new(EchoRunner),
        );

        let now = SystemClock.now_ms();
        let started = Instant::now();
        let rx = batcher
            .submit(request("a", 0, now).with_deadline(now + 30))
            .unwrap();
        let _ = recv_within(rx).await;
        let elapsed = started.elapsed();
        batcher.shutdown_blocking();

        assert!(
            elapsed >= Duration::from_millis(20),
            "应等到显式截止时间，实际耗时 {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_millis(300),
            "不得等满窗口，实际耗时 {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn batch_sorted_by_priority() {
        let runner = Arc::new(RecordingRunner {
            batches: Arc::new(Mutex::new(Vec::new())),
        });
        let captured = Arc::clone(&runner.batches);
        let batcher = DynamicBatcher::new(
            BatchConfig {
                max_batch: 8,
                wait_window_ms: 100,
                latency_budget_ms: 1_000,
                queue_capacity: 16,
                allow_degrade: false,
            },
            runner,
        );

        let now = SystemClock.now_ms();
        let r1 = batcher.submit(request("low", 1, now)).unwrap();
        let r2 = batcher.submit(request("high", 9, now)).unwrap();
        let r3 = batcher.submit(request("mid", 5, now)).unwrap();
        let _ = recv_within(r1).await;
        let _ = recv_within(r2).await;
        let _ = recv_within(r3).await;
        batcher.shutdown_blocking();

        assert_eq!(
            captured.lock().as_slice(),
            &[vec![
                "high".to_string(),
                "mid".to_string(),
                "low".to_string()
            ]]
        );
    }

    #[tokio::test]
    async fn equal_priority_preserves_fifo() {
        let runner = Arc::new(RecordingRunner {
            batches: Arc::new(Mutex::new(Vec::new())),
        });
        let captured = Arc::clone(&runner.batches);
        let batcher = DynamicBatcher::new(
            BatchConfig {
                max_batch: 8,
                wait_window_ms: 100,
                latency_budget_ms: 1_000,
                queue_capacity: 16,
                allow_degrade: false,
            },
            runner,
        );

        let now = SystemClock.now_ms();
        let r1 = batcher.submit(request("a", 5, now)).unwrap();
        let r2 = batcher.submit(request("b", 5, now)).unwrap();
        let r3 = batcher.submit(request("c", 5, now)).unwrap();
        let _ = recv_within(r1).await;
        let _ = recv_within(r2).await;
        let _ = recv_within(r3).await;
        batcher.shutdown_blocking();

        assert_eq!(
            captured.lock().as_slice(),
            &[vec!["a".to_string(), "b".to_string(), "c".to_string()]]
        );
    }

    #[tokio::test]
    async fn queue_full_rejects_without_degrade() {
        let started = Arc::new(AtomicBool::new(false));
        let (gate_tx, gate_rx) = std::sync::mpsc::channel();
        let runner = Arc::new(GateRunner {
            started: Arc::clone(&started),
            gate: Arc::new(Mutex::new(Some(gate_rx))),
        });
        let batcher = DynamicBatcher::new(
            BatchConfig {
                max_batch: 8,
                wait_window_ms: 5,
                latency_budget_ms: 1_000,
                queue_capacity: 1,
                allow_degrade: false,
            },
            runner,
        );

        let now = SystemClock.now_ms();
        let r_a = batcher.submit(request("a", 0, now)).unwrap();
        wait_started(&started).await;

        let r_b = batcher.submit(request("b", 0, now)).unwrap();
        let rejected = batcher.submit(request("c", 0, now));
        assert!(matches!(
            rejected,
            Err(BatchError::QueueFull { capacity: 1 })
        ));

        gate_tx.send(()).unwrap();
        let _ = recv_within(r_a).await;
        let _ = recv_within(r_b).await;
        batcher.shutdown_blocking();

        assert_eq!(batcher.stats().rejected_queue_full, 1);
    }

    #[tokio::test]
    async fn queue_full_degrades_to_single() {
        let started = Arc::new(AtomicBool::new(false));
        let (gate_tx, gate_rx) = std::sync::mpsc::channel();
        let runner = Arc::new(GateRunner {
            started: Arc::clone(&started),
            gate: Arc::new(Mutex::new(Some(gate_rx))),
        });
        let batcher = DynamicBatcher::new(
            BatchConfig {
                max_batch: 8,
                wait_window_ms: 5,
                latency_budget_ms: 1_000,
                queue_capacity: 1,
                allow_degrade: true,
            },
            runner,
        );

        let now = SystemClock.now_ms();
        let r_a = batcher.submit(request("a", 0, now)).unwrap();
        wait_started(&started).await;

        let r_b = batcher.submit(request("b", 0, now)).unwrap();
        let r_c = batcher
            .submit(request("c", 9, now))
            .expect("允许降级时不应拒绝");

        let output_c = recv_within(r_c).await;
        assert!(output_c.degraded, "队列满时应降级为 batch=1 直跑");
        assert_eq!(output_c.id, "c");

        gate_tx.send(()).unwrap();
        let _ = recv_within(r_a).await;
        let _ = recv_within(r_b).await;
        batcher.shutdown_blocking();

        assert_eq!(batcher.stats().degraded_runs, 1);
    }

    #[tokio::test]
    async fn slow_runner_respects_latency_budget() {
        let runner = Arc::new(ShapeRunner { a_ms: 5, b_ms: 0 });
        let batcher = DynamicBatcher::new(
            BatchConfig {
                max_batch: 16,
                wait_window_ms: 500,
                latency_budget_ms: 40,
                queue_capacity: 16,
                allow_degrade: false,
            },
            runner,
        );

        let now = SystemClock.now_ms();
        let rx = batcher.submit(request("a", 0, now)).unwrap();
        let started = Instant::now();
        let _ = recv_within(rx).await;
        let elapsed = started.elapsed();
        let stats = batcher.stats();
        batcher.shutdown_blocking();

        assert!(
            stats.recent[0].wait_ms <= 120,
            "凑批等待必须受延迟预算约束，实际 {}ms",
            stats.recent[0].wait_ms
        );
        assert!(elapsed < Duration::from_millis(400));
    }

    #[tokio::test]
    async fn batch_throughput_shape_beats_single() {
        // 形状：批量耗时 = a + b*batch。只验证方向，不写死任何真实基准值。
        let batcher = DynamicBatcher::new(
            BatchConfig {
                max_batch: 4,
                wait_window_ms: 100,
                latency_budget_ms: 1_000,
                queue_capacity: 16,
                allow_degrade: false,
            },
            Arc::new(ShapeRunner { a_ms: 20, b_ms: 2 }),
        );
        let now = SystemClock.now_ms();
        let started = Instant::now();
        let mut receivers = Vec::new();
        for i in 0..4 {
            receivers.push(batcher.submit(request(&format!("b{i}"), 1, now)).unwrap());
        }
        for rx in receivers {
            let _ = recv_within(rx).await;
        }
        let batch_elapsed = started.elapsed();
        batcher.shutdown_blocking();

        let single = DynamicBatcher::new(
            BatchConfig {
                max_batch: 1,
                ..BatchConfig::default()
            },
            Arc::new(ShapeRunner { a_ms: 20, b_ms: 2 }),
        );
        let started = Instant::now();
        let mut receivers = Vec::new();
        for i in 0..4 {
            receivers.push(single.submit(request(&format!("s{i}"), 1, now)).unwrap());
        }
        for rx in receivers {
            let _ = recv_within(rx).await;
        }
        let single_elapsed = started.elapsed();
        single.shutdown_blocking();

        assert!(
            batch_elapsed * 2 < single_elapsed,
            "batch=4 的吞吐应优于 batch=1：batch={batch_elapsed:?}, single={single_elapsed:?}"
        );
    }

    #[tokio::test]
    async fn stats_accumulate() {
        let batcher = DynamicBatcher::new(
            BatchConfig {
                max_batch: 8,
                wait_window_ms: 20,
                latency_budget_ms: 1_000,
                queue_capacity: 16,
                allow_degrade: false,
            },
            Arc::new(EchoRunner),
        );

        let now = SystemClock.now_ms();
        let mut receivers = Vec::new();
        for i in 0..3 {
            receivers.push(batcher.submit(request(&format!("r{i}"), 0, now)).unwrap());
        }
        for rx in receivers {
            let _ = recv_within(rx).await;
        }
        let stats = batcher.stats();
        batcher.shutdown_blocking();

        assert_eq!(stats.submitted, 3);
        assert_eq!(stats.executed_requests, 3);
        assert!(stats.executed_batches >= 1);
        assert_eq!(stats.max_batch_size, 3);
        assert!(!stats.recent.is_empty());
        assert!(stats.avg_batch_size() > 0.0);
    }

    #[tokio::test]
    async fn shutdown_drains_pending() {
        let batcher = DynamicBatcher::new(
            BatchConfig {
                max_batch: 8,
                wait_window_ms: 50,
                latency_budget_ms: 1_000,
                queue_capacity: 8,
                allow_degrade: false,
            },
            Arc::new(EchoRunner),
        );

        let now = SystemClock.now_ms();
        let r1 = batcher.submit(request("a", 0, now)).unwrap();
        let r2 = batcher.submit(request("b", 0, now)).unwrap();

        batcher.shutdown();
        batcher.join();

        let out1 = recv_within(r1).await;
        let out2 = recv_within(r2).await;
        assert_eq!(out1.id, "a");
        assert_eq!(out2.id, "b");
    }

    #[tokio::test]
    async fn submit_after_shutdown_rejected() {
        let batcher = DynamicBatcher::new(BatchConfig::default(), Arc::new(EchoRunner));
        batcher.shutdown_blocking();

        let now = SystemClock.now_ms();
        assert!(matches!(
            batcher.submit(request("a", 0, now)),
            Err(BatchError::Shutdown)
        ));
    }

    #[test]
    fn effective_deadline_uses_earlier_bound() {
        let now = 1_000;
        let with_deadline = request("a", 0, now).with_deadline(1_050);
        assert_eq!(with_deadline.effective_deadline_ms(100), 1_050);
        assert_eq!(with_deadline.effective_deadline_ms(20), 1_020);

        let without = request("b", 0, now);
        assert_eq!(without.effective_deadline_ms(100), 1_100);
    }

    #[test]
    fn manual_clock_advances() {
        let clock = ManualClock::new(100);
        assert_eq!(clock.now_ms(), 100);
        clock.advance(25);
        assert_eq!(clock.now_ms(), 125);
        clock.set(5);
        assert_eq!(clock.now_ms(), 5);
    }

    // ---------- M4-02 GPU 共享与显存预算 ----------

    fn gpu_config(mode: GpuSharingMode) -> GpuSharingConfig {
        GpuSharingConfig {
            mode,
            vram_budget_mb: 2_048,
            max_concurrent_sessions: 2,
            per_session_vram_mb: 512,
        }
    }

    #[test]
    fn gpu_admission_within_budget() {
        let budget = GpuBudget::new(gpu_config(GpuSharingMode::Mps));
        assert!(budget.admission(SessionRequest::new(1)).is_admitted());
        assert!(budget.admission(SessionRequest::new(2)).is_admitted());
        assert_eq!(budget.active_sessions(), 2);
        assert_eq!(budget.used_vram_mb(), 1_024);
        assert_eq!(budget.snapshot().free_vram_mb, 1_024);
    }

    #[test]
    fn gpu_session_limit_degrades() {
        let budget = GpuBudget::new(gpu_config(GpuSharingMode::Mps));
        assert!(budget.admission(SessionRequest::new(1)).is_admitted());
        assert!(budget.admission(SessionRequest::new(2)).is_admitted());

        let decision = budget.admission(SessionRequest::new(3));
        match decision {
            GpuDecision::Degraded { action, reason } => {
                assert_eq!(action, DegradeAction::Deferred);
                assert!(matches!(
                    reason,
                    GpuPressure::SessionLimitReached { active: 2, max: 2 }
                ));
            }
            other => panic!("应降级排队，实际 {other:?}"),
        }
    }

    #[test]
    fn gpu_no_sharing_degrades_to_serial() {
        let budget = GpuBudget::new(gpu_config(GpuSharingMode::None));
        assert!(budget.admission(SessionRequest::new(1)).is_admitted());
        assert!(budget.admission(SessionRequest::new(2)).is_admitted());

        let decision = budget.admission(SessionRequest::new(3));
        assert_eq!(decision.degrade_action(), Some(DegradeAction::Serialized));
        assert!(matches!(
            decision,
            GpuDecision::Degraded {
                reason: GpuPressure::NoSharingSupport { active: 2 },
                ..
            }
        ));
    }

    #[test]
    fn gpu_oom_prediction_rejects() {
        let budget = GpuBudget::new(GpuSharingConfig {
            mode: GpuSharingMode::Mps,
            vram_budget_mb: 1_000,
            max_concurrent_sessions: 8,
            per_session_vram_mb: 800,
        });
        assert!(budget.admission(SessionRequest::new(1)).is_admitted());

        let decision = budget.admission(SessionRequest::new(2));
        match decision {
            GpuDecision::Reject {
                reason:
                    GpuPressure::VramExceeded {
                        requested_mb: 800,
                        used_mb: 800,
                        budget_mb: 1_000,
                    },
            } => {}
            other => panic!("应因 OOM 预测拒绝，实际 {other:?}"),
        }
        assert_eq!(budget.active_sessions(), 1);
        assert!(!budget.can_admit(SessionRequest::new(2)));
    }

    #[test]
    fn gpu_release_frees_capacity() {
        let budget = GpuBudget::new(GpuSharingConfig {
            mode: GpuSharingMode::Mps,
            vram_budget_mb: 1_000,
            max_concurrent_sessions: 8,
            per_session_vram_mb: 800,
        });
        assert!(budget.admission(SessionRequest::new(1)).is_admitted());
        assert!(is_rejected_for_oom(
            &budget.admission(SessionRequest::new(2))
        ));

        assert_eq!(budget.release(1), Some(800));
        assert!(budget.admission(SessionRequest::new(2)).is_admitted());
        assert_eq!(budget.release(999), None);
    }

    #[test]
    fn gpu_invalid_request_rejected() {
        let budget = GpuBudget::new(GpuSharingConfig {
            mode: GpuSharingMode::None,
            vram_budget_mb: 1_024,
            max_concurrent_sessions: 2,
            per_session_vram_mb: 0,
        });
        assert!(matches!(
            budget.admission(SessionRequest::new(1)),
            GpuDecision::Reject {
                reason: GpuPressure::InvalidRequest(_)
            }
        ));
    }

    // ---------- M4-03 抢占与降级 ----------

    #[test]
    fn preemption_degrades_lower_priority() {
        let pending = vec![
            PendingRequest {
                id: "low-1".into(),
                stream_id: "s1".into(),
                priority: 1,
                enqueued_at_ms: 0,
            },
            PendingRequest {
                id: "high-1".into(),
                stream_id: "s1".into(),
                priority: 9,
                enqueued_at_ms: 0,
            },
        ];
        let newcomer = PendingRequest {
            id: "new".into(),
            stream_id: "s2".into(),
            priority: 5,
            enqueued_at_ms: 10,
        };
        let config = BatchConfig {
            allow_degrade: true,
            ..BatchConfig::default()
        };

        assert_eq!(
            decide_preemption(&pending, &newcomer, &config),
            PreemptionDecision::DegradeToSingle {
                victims: vec!["low-1".to_string()]
            }
        );
    }

    #[test]
    fn preemption_defers_when_degrade_disabled() {
        let pending = vec![PendingRequest {
            id: "low".into(),
            stream_id: "s1".into(),
            priority: 1,
            enqueued_at_ms: 0,
        }];
        let newcomer = PendingRequest {
            id: "new".into(),
            stream_id: "s2".into(),
            priority: 8,
            enqueued_at_ms: 1,
        };
        let config = BatchConfig {
            allow_degrade: false,
            ..BatchConfig::default()
        };

        assert_eq!(
            decide_preemption(&pending, &newcomer, &config),
            PreemptionDecision::Defer {
                victims: vec!["low".to_string()]
            }
        );
    }

    #[test]
    fn preemption_none_without_lower_priority() {
        let pending = vec![PendingRequest {
            id: "same".into(),
            stream_id: "s1".into(),
            priority: 5,
            enqueued_at_ms: 0,
        }];
        let newcomer = PendingRequest {
            id: "new".into(),
            stream_id: "s2".into(),
            priority: 5,
            enqueued_at_ms: 1,
        };
        assert_eq!(
            decide_preemption(&pending, &newcomer, &BatchConfig::default()),
            PreemptionDecision::None
        );
    }

    fn is_rejected_for_oom(decision: &GpuDecision) -> bool {
        matches!(
            decision,
            GpuDecision::Reject {
                reason: GpuPressure::VramExceeded { .. }
            }
        )
    }
}
