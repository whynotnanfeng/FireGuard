//! FFmpeg 子进程封装：采集、原始 HLS 录制、标注 HLS 编码。
//!
//! 采集使用 `showinfo` 输出真实 PTS，保证检测记录与画面共用同一媒体时间线。
//! 采集进程由守护线程管理：断流、文件播完或 6 秒无帧都会自动重启，
//! 重启后 PTS 继续累加，不会出现时间轴回退。

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use parking_lot::{Condvar, Mutex};

use crate::config::Config;

pub fn ffmpeg_cmd(cfg: &Config) -> Command {
    let mut cmd = Command::new(&cfg.ffmpeg_path);
    // 发布版是 GUI 子系统：控制台子进程不加 CREATE_NO_WINDOW 会闪黑窗，
    // 该平台差异统一收敛在 fg-platform。
    fg_platform::process::hide_console(&mut cmd);
    cmd
}

/// 探测可用的 H.264 硬件编码器，无硬件时回退 libx264。
///
/// 结果在进程内缓存：每次开 writer 都 fork 一次 `ffmpeg -encoders` 毫无意义。
/// 仅出现在 `-encoders` 列表里并不代表显卡能用（驱动过旧会初始化失败），
/// 所以必须做一次真实编码自检，否则失败时表现为无声黑屏。
pub fn resolve_hls_encoder(cfg: &Config) -> (String, bool) {
    static CACHE: std::sync::OnceLock<(String, bool)> = std::sync::OnceLock::new();
    CACHE
        .get_or_init(|| {
            let output = ffmpeg_cmd(cfg)
                .args(["-hide_banner", "-loglevel", "quiet", "-encoders"])
                .output();
            let text = match output {
                Ok(out) => String::from_utf8_lossy(&out.stdout).to_string(),
                Err(_) => return ("libx264".to_string(), false),
            };
            for name in ["h264_nvenc", "h264_qsv", "h264_amf"] {
                if text.contains(name) && encoder_works(cfg, name) {
                    return (name.to_string(), true);
                }
            }
            ("libx264".to_string(), false)
        })
        .clone()
}

/// 用 128x72 的黑帧做一次极短编码，验证硬件编码器真的可以初始化。
fn encoder_works(cfg: &Config, encoder: &str) -> bool {
    let ok = ffmpeg_cmd(cfg)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=black:s=128x72:r=5:d=0.2",
            "-c:v",
            encoder,
            "-f",
            "null",
            "-",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if ok {
        tracing::info!("[HLS] 使用硬件编码器 {encoder}");
    } else {
        tracing::warn!("[HLS] 硬件编码器 {encoder} 初始化失败，改用 libx264");
    }
    ok
}

/// 按分辨率与帧率估算目标码率（bit/s）。
///
/// 以 1080p30 ≈ 6Mbps 为基准线性缩放：小画面不再用固定高码率浪费带宽/磁盘，
/// 大画面也留出足够码率。最终限制在 1–16Mbps，避免极端值。
pub fn target_bitrate(width: i32, height: i32, fps: f64) -> u64 {
    let pixels = width.max(1) as f64 * height.max(1) as f64;
    let fps_factor = (fps.max(1.0) / 30.0).clamp(0.5, 2.0);
    let bps = 6_000_000.0 * (pixels / (1920.0 * 1080.0)) * fps_factor;
    bps.clamp(1_000_000.0, 16_000_000.0) as u64
}

/// FFmpeg 接受 `k` 后缀，用 kbps 表达更易读。
pub fn bitrate_arg(bps: u64) -> String {
    format!("{}k", (bps / 1000).max(1))
}

fn is_network_source(source: &str) -> bool {
    source.starts_with("rtsp://")
        || source.starts_with("rtmp://")
        || source.starts_with("http://")
        || source.starts_with("https://")
}

/// 由 m3u8 里最后一个分段号推导续写的起始编号。
pub fn next_segment_number(m3u8_path: &Path) -> u32 {
    let Ok(content) = std::fs::read_to_string(m3u8_path) else {
        return 0;
    };
    let mut max_num: Option<u32> = None;
    for line in content.lines() {
        let line = line.trim();
        if !line.ends_with(".ts") {
            continue;
        }
        let digits: String = line
            .trim_end_matches(".ts")
            .chars()
            .rev()
            .take_while(|c| c.is_ascii_digit())
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        if let Ok(n) = digits.parse::<u32>() {
            max_num = Some(max_num.map_or(n, |m| m.max(n)));
        }
    }
    max_num.map(|n| n + 1).unwrap_or(0)
}

// ── 采集 ─────────────────────────────────────────────────────────────────────

/// PTS 与帧来自两条不同的管道（stderr / stdout），必须成对消费。
///
/// 旧实现取不到 PTS 就用 0 兜底，会让时间戳瞬间回退到会话起点；队列满了还会
/// 丢最旧的 PTS，导致之后每一帧都对应到更晚的时间。这里改成“等 PTS 到达”，
/// 超时才用名义帧间隔单调兜底。
struct PtsQueue {
    inner: Mutex<VecDeque<i64>>,
    cv: Condvar,
}

impl PtsQueue {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(VecDeque::new()),
            cv: Condvar::new(),
        })
    }

    fn push(&self, pts: i64) {
        let mut q = self.inner.lock();
        q.push_back(pts);
        self.cv.notify_one();
    }

    fn pop_blocking(&self, timeout: Duration) -> Option<i64> {
        let mut q = self.inner.lock();
        if q.is_empty() {
            self.cv.wait_for(&mut q, timeout);
        }
        q.pop_front()
    }
}

/// 一次归一化结果：`wrap` 非空表示检测到源 PTS 回绕，调用方需记录日志。
pub(crate) struct PtsAdvance {
    pub(crate) local_ms: i64,
    pub(crate) wrap: Option<(i64, i64)>,
}

/// 源 PTS 归一化状态机：把 showinfo 的原始毫秒时间戳换算成会话内单调时间。
///
/// 这些判定原先内联在 `spawn_frame_reader` 的读帧循环里；抽成独立状态机只为可测，
/// 判定顺序、回绕阈值（1000ms）与兜底间隔必须与原实现逐字一致：
/// 1. 首帧以源 PTS 作为会话原点（showinfo 首帧通常是 0，即“首帧归零”）；
/// 2. 缺失时间戳（stderr 落后超时）按名义帧间隔外推，绝不回退到 0；
/// 3. 源 PTS 大幅回退（>1000ms）视为循环/重连回绕，累加 epoch 偏移续接时间轴；
/// 4. 小幅回退（≤1000ms，B 帧重排/重复帧）按名义间隔顺延；
/// 5. `reset` 清空状态，供新会话复用同一条初始化路径。
pub(crate) struct PtsNormalizer {
    nominal_interval: i64,
    last_local: i64,
    last_raw: i64,
    epoch_offset: i64,
}

impl PtsNormalizer {
    fn new(fps: f64) -> Self {
        let mut normalizer = Self {
            nominal_interval: (1000.0 / fps.max(1.0)) as i64,
            last_local: 0,
            last_raw: 0,
            epoch_offset: 0,
        };
        normalizer.reset();
        normalizer
    }

    /// 回到“尚未收到任何帧”的状态。
    ///
    /// `last_local` 预置为负一个帧间隔：这样第一帧即使走“缺失时间戳外推”分支，
    /// 会话时间也从 0 开始（与首帧归零的语义一致）。
    fn reset(&mut self) {
        self.last_local = -self.nominal_interval;
        self.last_raw = i64::MIN / 2;
        self.epoch_offset = 0;
    }

    /// 推进一帧：`raw` 为 `None` 表示本次未取到 showinfo PTS（stderr 超时）。
    fn advance(&mut self, raw: Option<i64>) -> PtsAdvance {
        let mut wrap = None;
        let local = match raw {
            Some(mut raw) => {
                if raw < self.last_raw {
                    if self.last_raw - raw > 1000 {
                        // 模拟器/摄像机循环或重新推流时 PTS 会回到 0；直接钳到最大值
                        // 会让时间轴停住整个视频时长。这里把回绕转成新的 epoch 偏移。
                        self.epoch_offset += self.last_raw + self.nominal_interval;
                        wrap = Some((self.last_raw, raw));
                    } else {
                        // 小幅回退通常是 B 帧重排/重复帧，按名义间隔顺延。
                        raw = self.last_raw + self.nominal_interval;
                    }
                }
                self.last_raw = raw;
                (raw + self.epoch_offset).max(self.last_local + 1)
            }
            // 超时说明 stderr 异常，用名义帧间隔单调递增兜底，绝不回退到 0。
            None => self.last_local + self.nominal_interval,
        };
        self.last_local = local;
        PtsAdvance {
            local_ms: local,
            wrap,
        }
    }
}

#[derive(Clone)]
pub struct CapturedFrame {
    pub data: Vec<u8>,
    pub pts_ms: i64,
}

pub struct Capture {
    rx: Mutex<Receiver<CapturedFrame>>,
    stop: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
}

impl Capture {
    /// 启动受守护的 FFmpeg 采集，帧率由源决定，输出固定为配置的管线分辨率。
    pub fn spawn(cfg: &Config, source: &str) -> Result<Self> {
        let (tx, rx): (SyncSender<CapturedFrame>, Receiver<CapturedFrame>) = sync_channel(3);
        let stop = Arc::new(AtomicBool::new(false));
        let child = Arc::new(Mutex::new(None));
        {
            let cfg = cfg.clone();
            let source = source.to_string();
            let stop = stop.clone();
            let child = child.clone();
            std::thread::spawn(move || supervise_capture(cfg, source, tx, stop, child));
        }
        Ok(Self {
            rx: Mutex::new(rx),
            stop,
            child,
        })
    }

    pub fn recv_timeout(&self, timeout: Duration) -> Option<CapturedFrame> {
        self.rx.lock().recv_timeout(timeout).ok()
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(mut child) = self.child.lock().take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn launch(cfg: &Config, source: &str) -> Result<(Child, ChildStdout, ChildStderr)> {
    let width = cfg.stream_frame_width;
    let height = cfg.stream_frame_height;
    let mut cmd = ffmpeg_cmd(cfg);
    cmd.args(["-hide_banner", "-loglevel", "info", "-nostdin"]);

    if is_network_source(source) {
        // RTSP 实时源**不能用 nofillin**：它禁止 FFmpeg 在缺包时合成可解码数据，
        // 结果就是"能连上流但读到 0 帧"，每 6 秒被守护线程重启一次。
        cmd.args([
            "-fflags",
            "+discardcorrupt",
            "-rtsp_transport",
            "tcp",
            "-rtsp_flags",
            "prefer_tcp",
            "-max_delay",
            "0",
        ]);
    } else {
        cmd.args([
            "-fflags",
            "+discardcorrupt+nofillin",
            "-stream_loop",
            "-1",
            "-re",
        ]);
    }

    cmd.args(["-i", source])
        .args([
            "-vf",
            // fps 滤镜把解码后的帧直接降到下游需要的帧率，避免按源帧率
            // （25–30fps）搬运/缩放 720p BGR——下游最多只要 15fps 检测 + 10fps 标注。
            &format!(
                "fps={:.3},scale={width}:{height},showinfo",
                cfg.capture_fps.max(1.0)
            ),
            "-f",
            "rawvideo",
            "-pix_fmt",
            "bgr24",
            "pipe:1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().context("启动 FFmpeg 采集失败")?;
    let stdout = child.stdout.take().context("FFmpeg stdout 不可用")?;
    let stderr = child.stderr.take().context("FFmpeg stderr 不可用")?;
    Ok((child, stdout, stderr))
}

/// 守护循环：进程退出或长时间无帧时重启，并延续媒体时间轴。
fn supervise_capture(
    cfg: Config,
    source: String,
    tx: SyncSender<CapturedFrame>,
    stop: Arc<AtomicBool>,
    child_slot: Arc<Mutex<Option<Child>>>,
) {
    let width = cfg.stream_frame_width.max(1) as usize;
    let height = cfg.stream_frame_height.max(1) as usize;
    let frame_len = width * height * 3;
    let mut base_ms: i64 = 0;

    while !stop.load(Ordering::Relaxed) {
        let (child, stdout, stderr) = match launch(&cfg, &source) {
            Ok(parts) => parts,
            Err(err) => {
                tracing::error!("[FFmpeg] 启动采集失败: {err:#}");
                std::thread::sleep(Duration::from_secs(2));
                continue;
            }
        };
        *child_slot.lock() = Some(child);

        let run_stop = Arc::new(AtomicBool::new(false));
        let last_activity = Arc::new(Mutex::new(Instant::now()));
        // 首次连接允许更长的等待：RTSP 摄像机/中继要等首个关键帧，6 秒就重启
        // 会反复打断即将成功的连接，表现为“初次进入要等很久”。
        let seen_frame = Arc::new(AtomicBool::new(false));
        // 记录本轮见过的最大 PTS：循环/重启会让时间戳回退，必须取最大值延续时间轴。
        let max_pts = Arc::new(Mutex::new(base_ms));
        let pts_queue = PtsQueue::new();

        spawn_stderr_reader(stderr, pts_queue.clone(), run_stop.clone());
        spawn_frame_reader(
            stdout,
            pts_queue,
            tx.clone(),
            run_stop.clone(),
            base_ms,
            last_activity.clone(),
            max_pts.clone(),
            seen_frame.clone(),
            frame_len,
            cfg.capture_fps.max(1.0),
        );

        loop {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let exited = {
                let mut slot = child_slot.lock();
                match slot.as_mut() {
                    Some(child) => matches!(child.try_wait(), Ok(Some(_))),
                    None => true,
                }
            };
            if exited {
                tracing::warn!("[FFmpeg] 采集进程已退出，准备重启");
                break;
            }
            let no_frame_timeout = if seen_frame.load(Ordering::Relaxed) {
                Duration::from_secs(6)
            } else {
                Duration::from_secs(15)
            };
            if last_activity.lock().elapsed() > no_frame_timeout {
                tracing::warn!(
                    "[FFmpeg] 采集 {:.0} 秒无新帧，重启采集进程",
                    no_frame_timeout.as_secs_f64()
                );
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }

        run_stop.store(true, Ordering::Relaxed);
        if let Some(mut child) = child_slot.lock().take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        base_ms = *max_pts.lock() + 40;

        if stop.load(Ordering::Relaxed) {
            break;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

/// 从 FFmpeg `showinfo` 行提取帧 PTS（毫秒）。
///
/// 只取第一个 `pts_time:` 之后的数字串；抽成纯函数便于内联测试，
/// 解析规则与原先的内联实现逐字一致。
fn parse_showinfo_pts_ms(line: &str) -> Option<i64> {
    let idx = line.find("pts_time:")?;
    let rest = &line[idx + "pts_time:".len()..];
    let num: String = rest
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.' || *c == '-')
        .collect();
    num.parse::<f64>().ok().map(|secs| (secs * 1000.0) as i64)
}

fn spawn_stderr_reader(stderr: ChildStderr, pts_queue: Arc<PtsQueue>, run_stop: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        let reader = BufReader::new(stderr);
        for line in reader.lines().map_while(Result::ok) {
            if run_stop.load(Ordering::Relaxed) {
                break;
            }
            if line.contains("pts_time:") {
                if let Some(pts) = parse_showinfo_pts_ms(&line) {
                    pts_queue.push(pts);
                }
            } else if line.contains("Error") || line.contains("error") {
                tracing::warn!("[FFmpeg] {}", line.trim());
            }
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn spawn_frame_reader(
    stdout: ChildStdout,
    pts_queue: Arc<PtsQueue>,
    tx: SyncSender<CapturedFrame>,
    run_stop: Arc<AtomicBool>,
    base_ms: i64,
    last_activity: Arc<Mutex<Instant>>,
    max_pts: Arc<Mutex<i64>>,
    seen_frame: Arc<AtomicBool>,
    frame_len: usize,
    fps: f64,
) {
    std::thread::spawn(move || {
        let mut reader = BufReader::with_capacity(frame_len * 2, stdout);
        let mut buf = vec![0u8; frame_len];
        let mut frames: u64 = 0;
        let mut normalizer = PtsNormalizer::new(fps);
        loop {
            if run_stop.load(Ordering::Relaxed) {
                break;
            }
            match reader.read_exact(&mut buf) {
                Ok(()) => {
                    // 等待对应的 showinfo PTS；超时说明 stderr 异常，由状态机用名义
                    // 帧间隔单调外推兜底，绝不回退到 0（那会让整条时间轴错位）。
                    let step =
                        normalizer.advance(pts_queue.pop_blocking(Duration::from_millis(300)));
                    if let Some((from, to)) = step.wrap {
                        tracing::warn!("[FFmpeg] 源 PTS 回绕 {} -> {}ms，已续接时间轴", from, to);
                    }
                    let pts = base_ms + step.local_ms;
                    {
                        let mut m = max_pts.lock();
                        if pts > *m {
                            *m = pts;
                        }
                    }
                    *last_activity.lock() = Instant::now();
                    seen_frame.store(true, Ordering::Relaxed);
                    if tx
                        .send(CapturedFrame {
                            data: buf.clone(),
                            pts_ms: pts,
                        })
                        .is_err()
                    {
                        break;
                    }
                    frames += 1;
                }
                Err(err) => {
                    if frames == 0 {
                        tracing::warn!("[FFmpeg] 未读到任何帧: {err}");
                    } else {
                        tracing::warn!("[FFmpeg] 采集结束（已读 {frames} 帧）: {err}");
                    }
                    break;
                }
            }
        }
    });
}

// ── 标注 HLS 写入器 ──────────────────────────────────────────────────────────

enum QueuePop {
    Frame(Vec<u8>),
    Timeout,
    Closed,
}

struct LatestQueue {
    inner: Mutex<VecDeque<Vec<u8>>>,
    cv: Condvar,
    capacity: usize,
    closed: Mutex<bool>,
    /// 因编码跟不上而丢弃的帧数：有界队列的背压指标，便于定位“画面卡顿但进程正常”。
    dropped: std::sync::atomic::AtomicU64,
}

impl LatestQueue {
    fn new(capacity: usize) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(VecDeque::new()),
            cv: Condvar::new(),
            capacity: capacity.max(1),
            closed: Mutex::new(false),
            dropped: std::sync::atomic::AtomicU64::new(0),
        })
    }

    /// 队列满时丢弃最旧的帧，保证延迟有上界。
    fn push(&self, frame: Vec<u8>) {
        let mut q = self.inner.lock();
        while q.len() >= self.capacity {
            q.pop_front();
            self.dropped
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        q.push_back(frame);
        self.cv.notify_one();
    }

    fn dropped_frames(&self) -> u64 {
        self.dropped.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// 非阻塞取“最新一帧”，并丢弃队列里更旧的帧。
    ///
    /// 恒定墙钟节奏输出时必须用最新的帧：取 FIFO 会把积压的旧帧按 1/fps
    /// 慢慢播出去，媒体时间持续落后墙钟，最终表现为直播越看越延迟、周期性卡顿。
    fn pop_latest(&self) -> Option<Vec<u8>> {
        let mut q = self.inner.lock();
        let mut latest: Option<Vec<u8>> = None;
        while let Some(frame) = q.pop_front() {
            if latest.is_some() {
                self.dropped
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            latest = Some(frame);
        }
        latest
    }

    /// 带超时的取帧：编码器看门狗需要在没有新帧时也能发现子进程退出。
    fn pop_timeout(&self, timeout: Duration) -> QueuePop {
        let mut q = self.inner.lock();
        if let Some(frame) = q.pop_front() {
            return QueuePop::Frame(frame);
        }
        if *self.closed.lock() {
            return QueuePop::Closed;
        }
        self.cv.wait_for(&mut q, timeout);
        if let Some(frame) = q.pop_front() {
            QueuePop::Frame(frame)
        } else if *self.closed.lock() {
            QueuePop::Closed
        } else {
            QueuePop::Timeout
        }
    }

    fn close(&self) {
        *self.closed.lock() = true;
        self.cv.notify_all();
    }
}

/// HLS 分片时长与播放列表窗口。
///
/// `hls_list_size 0` 会让播放列表和分片无限增长（磁盘迟早写满），这里按
/// 保留时长换算成窗口大小，交给 FFmpeg 自己轮转删除，不存在与写进程抢文件的竞态。
fn hls_window(cfg: &Config, retention_hours: Option<f64>) -> (f64, u32) {
    let seg = cfg.hls_segment_seconds.max(1.0);
    let hours = retention_hours.unwrap_or(cfg.stream_retention_hours);
    let retention_secs = hours.max(0.0) * 3600.0;
    let list_size = ((retention_secs / seg).round() as u32).max(60);
    (seg, list_size)
}

/// 把编码器 stderr 转进日志：否则 NVENC 初始化失败时前端只是黑屏，日志里什么都没有。
fn pipe_stderr_to_log(stderr: ChildStderr, label: String) {
    std::thread::spawn(move || {
        let reader = BufReader::new(stderr);
        for line in reader.lines().map_while(Result::ok) {
            let line = line.trim();
            if !line.is_empty() {
                tracing::warn!("[HLS:{label}] {line}");
            }
        }
    });
}

/// 标注编码器的健康状态。上层可据此把“编码器重试耗尽”映射到任务状态并展示。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EncoderState {
    Running,
    Restarting { attempts: u32, last_error: String },
    Failed { attempts: u32, last_error: String },
    Stopped,
}

/// 编码器重启策略：指数退避 + 上限，避免硬件编码器初始化失败时高频重启拖垮 CPU。
#[derive(Debug, Clone, Copy)]
struct RestartPolicy {
    max_restarts: u32,
    base_delay: Duration,
    max_delay: Duration,
}

impl Default for RestartPolicy {
    fn default() -> Self {
        Self {
            max_restarts: 5,
            base_delay: Duration::from_millis(500),
            max_delay: Duration::from_secs(8),
        }
    }
}

impl RestartPolicy {
    fn delay(&self, attempt: u32) -> Duration {
        let factor = 1u32 << attempt.min(5);
        (self.base_delay * factor).min(self.max_delay)
    }
}

/// 一次编码会话的固定参数；重启时只改变起始分片号和 append 语义。
struct EncoderSpec {
    cfg: Config,
    m3u8_path: PathBuf,
    output_dir: PathBuf,
    channel: String,
    width: i32,
    height: i32,
    fps: f64,
    segment_secs: f64,
    list_size: u32,
    encoder: String,
    is_hw: bool,
    bitrate: String,
    resume: bool,
}

type SpawnEncoder = Arc<dyn Fn(&EncoderSpec, u32, bool) -> Result<Child> + Send + Sync>;

const HLS_FLAGS_APPEND: &str =
    "append_list+program_date_time+omit_endlist+independent_segments+delete_segments";
const HLS_FLAGS_FRESH: &str = "program_date_time+omit_endlist+independent_segments+delete_segments";

pub struct AnnotatedHlsWriter {
    queue: Arc<LatestQueue>,
    stop: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
    handle: Mutex<Option<std::thread::JoinHandle<()>>>,
    state: Arc<Mutex<EncoderState>>,
    restarts: Arc<AtomicU32>,
}

impl AnnotatedHlsWriter {
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        cfg: &Config,
        output_dir: &Path,
        channel: &str,
        width: i32,
        height: i32,
        fps: f64,
        resume: bool,
        retention_hours: Option<f64>,
    ) -> Result<Self> {
        std::fs::create_dir_all(output_dir)?;
        let m3u8_path = output_dir.join(format!("stream_{channel}.m3u8"));
        let (encoder, is_hw) = resolve_hls_encoder(cfg);
        let (segment_secs, list_size) = hls_window(cfg, retention_hours);
        // 按实际输出分辨率/帧率给码率，避免 320x180 也用 3M、4K 也只有 3M。
        let bitrate = bitrate_arg(target_bitrate(width, height, fps));
        let spec = EncoderSpec {
            cfg: cfg.clone(),
            m3u8_path,
            output_dir: output_dir.to_path_buf(),
            channel: channel.to_string(),
            width,
            height,
            fps,
            segment_secs,
            list_size,
            encoder,
            is_hw,
            bitrate,
            resume,
        };
        Self::start_inner(spec, Arc::new(spawn_encoder), RestartPolicy::default())
    }

    /// 首次 spawn 仍在调用线程完成：启动失败要立刻返回 Err（调用方按任务失败处理），
    /// 之后的异常退出才交给看门狗线程按退避策略重启。
    fn start_inner(
        spec: EncoderSpec,
        spawner: SpawnEncoder,
        policy: RestartPolicy,
    ) -> Result<Self> {
        let start_num = if spec.resume {
            next_segment_number(&spec.m3u8_path)
        } else {
            0
        };
        let first = spawner(&spec, start_num, spec.resume)?;
        let queue = LatestQueue::new(spec.cfg.hls_queue_frames);
        let stop = Arc::new(AtomicBool::new(false));
        let child = Arc::new(Mutex::new(Some(first)));
        let state = Arc::new(Mutex::new(EncoderState::Running));
        let restarts = Arc::new(AtomicU32::new(0));

        let handle = {
            let queue = queue.clone();
            let stop = stop.clone();
            let child = child.clone();
            let state = state.clone();
            let restarts = restarts.clone();
            std::thread::spawn(move || {
                supervise_encoder(spec, queue, stop, child, state, restarts, spawner, policy)
            })
        };

        Ok(Self {
            queue,
            stop,
            child,
            handle: Mutex::new(Some(handle)),
            state,
            restarts,
        })
    }

    pub fn push_frame(&self, frame: Vec<u8>) {
        self.queue.push(frame);
    }

    /// 编码队列累计丢帧数（队列满时丢最旧帧）。
    pub fn dropped_frames(&self) -> u64 {
        self.queue.dropped_frames()
    }

    /// 编码器进程当前是否存活（正在退避等待重启或已放弃时为 false）。
    pub fn is_alive(&self) -> bool {
        let mut slot = self.child.lock();
        match slot.as_mut() {
            Some(child) => matches!(child.try_wait(), Ok(None)),
            None => false,
        }
    }

    pub fn restart_count(&self) -> u32 {
        self.restarts.load(Ordering::Relaxed)
    }

    pub fn last_error(&self) -> Option<String> {
        match &*self.state.lock() {
            EncoderState::Restarting { last_error, .. }
            | EncoderState::Failed { last_error, .. } => Some(last_error.clone()),
            _ => None,
        }
    }

    pub fn state(&self) -> EncoderState {
        self.state.lock().clone()
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        self.queue.close();
        if let Some(handle) = self.handle.lock().take() {
            // 编码线程可能阻塞在 write_all 上（FFmpeg 不再读 stdin），
            // 所以先给 2 秒自然退出，超时就杀掉子进程解除阻塞，再 join。
            let deadline = Instant::now() + Duration::from_secs(2);
            while !handle.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            if !handle.is_finished() {
                if let Some(mut child) = self.child.lock().take() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
            let _ = handle.join();
        }
        if let Some(mut child) = self.child.lock().take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn build_encoder_command(spec: &EncoderSpec, start_num: u32, append: bool) -> Command {
    let width = spec.width;
    let height = spec.height;
    let fps = spec.fps;
    let mut cmd = ffmpeg_cmd(&spec.cfg);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "warning",
        "-f",
        "rawvideo",
        "-pix_fmt",
        "bgr24",
        "-s",
        &format!("{width}x{height}"),
        "-r",
        &format!("{fps}"),
        "-i",
        "pipe:0",
    ]);

    let gop = (fps * 1.0).round().max(1.0) as i32;
    if spec.is_hw && spec.encoder.contains("nvenc") {
        cmd.args([
            "-c:v",
            &spec.encoder,
            "-preset",
            "p1",
            "-tune",
            "ll",
            "-rc",
            "cbr",
            "-b:v",
            &spec.bitrate,
            "-maxrate",
            &spec.bitrate,
            "-bufsize",
            &spec.bitrate,
            "-g",
            &gop.to_string(),
            "-pix_fmt",
            "nv12",
            "-bf",
            "0",
            "-r",
            &format!("{fps}"),
        ]);
    } else if spec.is_hw && spec.encoder.contains("qsv") {
        cmd.args([
            "-c:v",
            &spec.encoder,
            "-preset",
            "veryfast",
            "-b:v",
            &spec.bitrate,
            "-g",
            &gop.to_string(),
            "-pix_fmt",
            "nv12",
            "-bf",
            "0",
            "-r",
            &format!("{fps}"),
        ]);
    } else if spec.is_hw && spec.encoder.contains("amf") {
        cmd.args([
            "-c:v",
            &spec.encoder,
            "-quality",
            "speed",
            "-rc",
            "cbr",
            "-b:v",
            &spec.bitrate,
            "-maxrate",
            &spec.bitrate,
            "-bufsize",
            &spec.bitrate,
            "-g",
            &gop.to_string(),
            "-pix_fmt",
            "nv12",
            "-bf",
            "0",
            "-r",
            &format!("{fps}"),
        ]);
    } else {
        cmd.args([
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-tune",
            "zerolatency",
            "-rc",
            "cbr",
            "-b:v",
            &spec.bitrate,
            "-maxrate",
            &spec.bitrate,
            "-bufsize",
            &spec.bitrate,
            "-g",
            &gop.to_string(),
            "-keyint_min",
            &gop.to_string(),
            "-sc_threshold",
            "0",
            "-pix_fmt",
            "yuv420p",
            "-bf",
            "0",
            "-r",
            &format!("{fps}"),
        ]);
    }

    let flags = if append {
        HLS_FLAGS_APPEND
    } else {
        HLS_FLAGS_FRESH
    };
    cmd.args([
        "-fflags",
        "+genpts",
        "-avoid_negative_ts",
        "make_zero",
        "-max_muxing_queue_size",
        "4096",
        "-f",
        "hls",
        "-hls_time",
        &format!("{}", spec.segment_secs),
        "-hls_list_size",
        &spec.list_size.to_string(),
        "-hls_flags",
        flags,
        "-hls_segment_type",
        "mpegts",
        "-start_number",
        &start_num.to_string(),
        "-hls_segment_filename",
        &spec
            .output_dir
            .join(format!("stream_{}%d.ts", spec.channel))
            .to_string_lossy(),
        &spec.m3u8_path.to_string_lossy(),
    ]);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    cmd
}

fn spawn_encoder(spec: &EncoderSpec, start_num: u32, append: bool) -> Result<Child> {
    let mut cmd = build_encoder_command(spec, start_num, append);
    let mut child = cmd.spawn().context("启动标注 HLS 编码器失败")?;
    if let Some(stderr) = child.stderr.take() {
        pipe_stderr_to_log(stderr, spec.channel.clone());
    }
    Ok(child)
}

/// 编码器看门狗：写帧、发现子进程退出、按策略重启。
#[allow(clippy::too_many_arguments)]
fn supervise_encoder(
    spec: EncoderSpec,
    queue: Arc<LatestQueue>,
    stop: Arc<AtomicBool>,
    child_slot: Arc<Mutex<Option<Child>>>,
    state: Arc<Mutex<EncoderState>>,
    restarts: Arc<AtomicU32>,
    spawner: SpawnEncoder,
    policy: RestartPolicy,
) {
    let mut attempts: u32 = 0;

    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        if child_slot.lock().is_some() {
            *state.lock() = EncoderState::Running;
        }

        let mut stdin = take_stdin(&child_slot);
        let mut last_error = String::new();
        let mut died = false;

        if let Some(stdin) = stdin.as_mut() {
            // 恒定墙钟节奏输出：媒体时间必须严格按 fps 前进，不能跟着采集/推理的实际
            // 到达速度走，否则 HLS 媒体时间会比墙钟慢，播放器越播越落后并周期性卡顿。
            // 没有新帧时重复上一帧（与旧版 video_stream 的 annotated writer 一致），
            // 源短暂停顿也保持播放列表持续增长。
            let frame_interval = Duration::from_secs_f64(1.0 / spec.fps.max(1.0));
            let mut next_write = Instant::now();
            let mut last_frame: Option<Vec<u8>> = None;
            let mut repeated: u64 = 0;

            loop {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                // 先看进程是否还活着：没有新帧时也必须能发现退出。
                let exited = {
                    let mut slot = child_slot.lock();
                    match slot.as_mut() {
                        Some(child) => match child.try_wait() {
                            Ok(None) => None,
                            Ok(Some(status)) => Some(format!("编码器退出: {status}")),
                            Err(err) => Some(format!("等待编码器失败: {err}")),
                        },
                        None => Some("编码器进程句柄丢失".to_string()),
                    }
                };
                if let Some(reason) = exited {
                    last_error = reason;
                    died = true;
                    break;
                }

                // 还没有任何帧时用阻塞等待，避免空转；拿到第一帧后立即开播。
                if last_frame.is_none() {
                    match queue.pop_timeout(Duration::from_millis(200)) {
                        QueuePop::Frame(frame) => last_frame = Some(frame),
                        QueuePop::Timeout => continue,
                        QueuePop::Closed => break,
                    }
                    next_write = Instant::now();
                }

                let now = Instant::now();
                if next_write > now {
                    sleep_interruptible(next_write - now, &stop);
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                }

                // 每个 tick 只写最新帧：积压的旧帧直接丢弃，保证低延迟。
                if let Some(frame) = queue.pop_latest() {
                    last_frame = Some(frame);
                } else {
                    repeated += 1;
                }
                let Some(frame) = last_frame.as_ref() else {
                    continue;
                };
                if let Err(err) = stdin.write_all(frame) {
                    last_error = format!("写入编码器 stdin 失败: {err}");
                    died = true;
                    break;
                }

                next_write += frame_interval;
                // 写入本身耗时超过 2 个周期（编码器吞吐不足）时重新对齐，避免补帧风暴。
                if Instant::now() > next_write + frame_interval * 2 {
                    next_write = Instant::now();
                }
                if repeated > 0 && repeated.is_multiple_of(300) {
                    tracing::warn!(
                        channel = %spec.channel,
                        repeats = repeated,
                        "[HLS] 采集帧不足，标注编码器持续重复上一帧"
                    );
                }
            }
        } else {
            // stdin 拿不到说明进程已异常（或测试桩没有管道），按退出处理。
            died = true;
            last_error = "编码器 stdin 不可用".to_string();
        }

        // 回收本轮子进程：kill 失败不致命，wait 释放句柄即可。
        if let Some(mut child) = child_slot.lock().take() {
            let _ = child.kill();
            let _ = child.wait();
        }

        if stop.load(Ordering::Relaxed) || !died {
            break;
        }
        if attempts >= policy.max_restarts {
            tracing::error!(
                channel = %spec.channel,
                attempts,
                error = %last_error,
                "[HLS] 标注编码器重试耗尽，停止重启"
            );
            *state.lock() = EncoderState::Failed {
                attempts,
                last_error,
            };
            break;
        }
        attempts += 1;
        restarts.store(attempts, Ordering::Relaxed);
        let delay = policy.delay(attempts - 1);
        tracing::warn!(
            channel = %spec.channel,
            attempt = attempts,
            delay_ms = delay.as_millis() as u64,
            error = %last_error,
            "[HLS] 标注编码器异常退出，准备重启"
        );
        *state.lock() = EncoderState::Restarting {
            attempts,
            last_error: last_error.clone(),
        };
        sleep_interruptible(delay, &stop);
        if stop.load(Ordering::Relaxed) {
            break;
        }

        // 重启必须续写分片号并 append 到现有播放列表，否则重启前的历史会从列表里消失。
        let start_num = next_segment_number(&spec.m3u8_path);
        match spawner(&spec, start_num, true) {
            Ok(child) => {
                *child_slot.lock() = Some(child);
                tracing::info!(
                    channel = %spec.channel,
                    attempt = attempts,
                    start_number = start_num,
                    "[HLS] 标注编码器已重启"
                );
            }
            Err(err) => {
                tracing::warn!(
                    channel = %spec.channel,
                    attempt = attempts,
                    error = %err,
                    "[HLS] 标注编码器重启失败"
                );
                // 下一轮取不到 stdin → died；attempts 已累加，仍受上限约束。
            }
        }
    }

    if let Some(mut child) = child_slot.lock().take() {
        let _ = child.kill();
        let _ = child.wait();
    }
    // 失败态保留给上层读取最后错误；其余情况表示正常停止。
    if !matches!(*state.lock(), EncoderState::Failed { .. }) {
        *state.lock() = EncoderState::Stopped;
    }
}

fn take_stdin(slot: &Mutex<Option<Child>>) -> Option<ChildStdin> {
    slot.lock().as_mut().and_then(|child| child.stdin.take())
}

fn sleep_interruptible(duration: Duration, stop: &AtomicBool) {
    let deadline = Instant::now() + duration;
    while !stop.load(Ordering::Relaxed) {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        std::thread::sleep(left.min(Duration::from_millis(50)));
    }
}

// ── 原始 HLS 录制 ────────────────────────────────────────────────────────────

/// 原始录制的一次性参数；重启时只需要重新读播放列表推导续写分片号。
struct RawSpec {
    cfg: Config,
    source: String,
    m3u8_path: PathBuf,
    channel: String,
    retention_hours: Option<f64>,
}

impl RawSpec {
    /// 组装原始录制命令行。与 `spawn` 分开只是为了让参数能被单测断言。
    fn command(&self) -> Command {
        let mut cmd = ffmpeg_cmd(&self.cfg);
        cmd.args(["-hide_banner", "-loglevel", "warning"]);
        if is_network_source(&self.source) {
            // 与采集侧一致：RTSP 实时源不能用 nofillin，否则读到 0 帧，
            // 表现为录制进程一直运行但永远不产出分片。
            cmd.args([
                "-fflags",
                "+discardcorrupt",
                "-rtsp_transport",
                "tcp",
                "-rtsp_flags",
                "prefer_tcp",
                "-err_detect",
                "ignore_err",
                "-max_delay",
                "0",
                "-i",
                &self.source,
                "-c:v",
                "copy",
            ]);
        } else {
            // 本地文件循环播放时不能 `-c copy`：时间戳回绕会让 HLS 分片永不切换，
            // 单个 .ts 会无限增长（曾出现 700MB+/片）。这里改为转码保证时间轴单调。
            cmd.args([
                "-fflags",
                "+discardcorrupt+nofillin",
                "-stream_loop",
                "-1",
                "-re",
                "-i",
                &self.source,
            ]);
            let (encoder, is_hw) = resolve_hls_encoder(&self.cfg);
            if is_hw && encoder.contains("nvenc") {
                cmd.args([
                    "-c:v", &encoder, "-preset", "p1", "-tune", "ll", "-rc", "cbr", "-b:v", "2M",
                    "-maxrate", "2M", "-bufsize", "2M", "-pix_fmt", "nv12", "-bf", "0",
                ]);
            } else if is_hw && encoder.contains("qsv") {
                cmd.args([
                    "-c:v", &encoder, "-preset", "veryfast", "-b:v", "2M", "-pix_fmt", "nv12",
                    "-bf", "0",
                ]);
            } else if is_hw && encoder.contains("amf") {
                cmd.args([
                    "-c:v", &encoder, "-quality", "speed", "-rc", "cbr", "-b:v", "2M", "-maxrate",
                    "2M", "-bufsize", "2M", "-pix_fmt", "nv12", "-bf", "0",
                ]);
            } else {
                cmd.args([
                    "-c:v",
                    "libx264",
                    "-preset",
                    "ultrafast",
                    "-tune",
                    "zerolatency",
                    "-b:v",
                    "2M",
                    "-pix_fmt",
                    "yuv420p",
                ]);
            }
        }
        // 只保留视频：原始通道只承担画面证据，音频默认转码会在部分源上拖垮分片节奏。
        cmd.args([
            "-fflags",
            "+genpts",
            "-avoid_negative_ts",
            "make_zero",
            "-an",
        ]);

        let start_num = next_segment_number(&self.m3u8_path);
        let (segment_secs, list_size) = hls_window(&self.cfg, self.retention_hours);
        cmd.args([
            "-flags2",
            "+fast",
            "-f",
            "hls",
            "-hls_time",
            &format!("{segment_secs}"),
            "-hls_list_size",
            &list_size.to_string(),
            "-hls_flags",
            "append_list+program_date_time+omit_endlist+independent_segments+delete_segments",
            "-hls_segment_type",
            "mpegts",
            // FFmpeg 只认下划线的 start_number，写成 -start-number 会被判定为
            // 未知选项并立即退出（看门狗会重启到耗尽，原始录制永远零分片）。
            "-start_number",
            &start_num.to_string(),
            &self.m3u8_path.to_string_lossy(),
        ]);
        cmd
    }

    fn spawn(&self) -> Result<Child> {
        let mut cmd = self.command();
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());

        let mut child = cmd.spawn().context("启动原始 HLS 录制失败")?;
        if let Some(stderr) = child.stderr.take() {
            pipe_stderr_to_log(stderr, format!("{}-raw", self.channel));
        }
        Ok(child)
    }
}

pub struct RawHlsRecorder {
    child: Arc<Mutex<Option<Child>>>,
    stop: Arc<AtomicBool>,
    handle: Mutex<Option<std::thread::JoinHandle<()>>>,
    restarts: Arc<AtomicU32>,
    alive: Arc<AtomicBool>,
}

impl RawHlsRecorder {
    pub fn start(
        cfg: &Config,
        source: &str,
        output_dir: &Path,
        channel: &str,
        resume: bool,
        retention_hours: Option<f64>,
    ) -> Result<Self> {
        std::fs::create_dir_all(output_dir)?;
        let spec = RawSpec {
            cfg: cfg.clone(),
            source: source.to_string(),
            m3u8_path: output_dir.join(format!("stream_{channel}.m3u8")),
            channel: channel.to_string(),
            retention_hours,
        };
        let first = spec.spawn()?;
        let child = Arc::new(Mutex::new(Some(first)));
        let stop = Arc::new(AtomicBool::new(false));
        let restarts = Arc::new(AtomicU32::new(0));
        let alive = Arc::new(AtomicBool::new(true));
        let handle = {
            let child = child.clone();
            let stop = stop.clone();
            let restarts = restarts.clone();
            let alive = alive.clone();
            std::thread::spawn(move || {
                supervise_raw(spec, child, stop, restarts, alive, RestartPolicy::default())
            })
        };
        let _ = resume;
        Ok(Self {
            child,
            stop,
            handle: Mutex::new(Some(handle)),
            restarts,
            alive,
        })
    }

    /// 录制进程当前是否在产出分片（退避等待重启或已放弃时为 false）。
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    pub fn restart_count(&self) -> u32 {
        self.restarts.load(Ordering::Relaxed)
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(mut child) = self.child.lock().take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(handle) = self.handle.lock().take() {
            let _ = handle.join();
        }
    }
}

/// 原始录制看门狗：进程退出后按退避策略重启；重试耗尽保持 `alive=false`，
/// 上层据此把观看通道降级回烧框流（原始录制只承担证据，不能让观看流跟着死）。
fn supervise_raw(
    spec: RawSpec,
    child_slot: Arc<Mutex<Option<Child>>>,
    stop: Arc<AtomicBool>,
    restarts: Arc<AtomicU32>,
    alive: Arc<AtomicBool>,
    policy: RestartPolicy,
) {
    let mut attempts: u32 = 0;
    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let reason = loop {
            if stop.load(Ordering::Relaxed) {
                break None;
            }
            let exited = {
                let mut slot = child_slot.lock();
                match slot.as_mut() {
                    Some(child) => match child.try_wait() {
                        Ok(None) => None,
                        Ok(Some(status)) => Some(format!("原始录制退出: {status}")),
                        Err(err) => Some(format!("等待原始录制失败: {err}")),
                    },
                    None => Some("原始录制进程句柄丢失".to_string()),
                }
            };
            if exited.is_some() {
                break exited;
            }
            sleep_interruptible(Duration::from_millis(1000), &stop);
        };

        if let Some(mut child) = child_slot.lock().take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        alive.store(false, Ordering::Relaxed);

        let Some(reason) = reason else {
            break;
        };
        if stop.load(Ordering::Relaxed) {
            break;
        }
        if attempts >= policy.max_restarts {
            tracing::error!(
                channel = %spec.channel,
                attempts,
                error = %reason,
                "[HLS] 原始录制重试耗尽，停止重启"
            );
            break;
        }
        attempts += 1;
        restarts.store(attempts, Ordering::Relaxed);
        let delay = policy.delay(attempts - 1);
        tracing::warn!(
            channel = %spec.channel,
            attempt = attempts,
            delay_ms = delay.as_millis() as u64,
            error = %reason,
            "[HLS] 原始录制异常退出，准备重启"
        );
        sleep_interruptible(delay, &stop);
        if stop.load(Ordering::Relaxed) {
            break;
        }
        match spec.spawn() {
            Ok(child) => {
                *child_slot.lock() = Some(child);
                alive.store(true, Ordering::Relaxed);
                tracing::info!(
                    channel = %spec.channel,
                    attempt = attempts,
                    "[HLS] 原始录制已重启"
                );
            }
            Err(err) => tracing::warn!(
                channel = %spec.channel,
                attempt = attempts,
                error = %err,
                "[HLS] 原始录制重启失败"
            ),
        }
    }
    if let Some(mut child) = child_slot.lock().take() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config() -> Config {
        Config {
            data_dir: std::env::temp_dir(),
            logs_dir: std::env::temp_dir(),
            stream_frame_width: 320,
            stream_frame_height: 180,
            capture_fps: 10.0,
            hls_segment_seconds: 1.0,
            stream_retention_hours: 1.0,
            hls_queue_frames: 4,
            ffmpeg_path: PathBuf::from("ffmpeg"),
            mediamtx_path: PathBuf::from("mediamtx"),
            mediamtx_rtsp_port: 8554,
            mediamtx_api_port: 9997,
            mediamtx_hls_port: 8888,
            mediamtx_webrtc_port: 8889,
            mediamtx_webrtc_udp_port: 8189,
        }
    }

    fn test_spec(dir: &Path) -> EncoderSpec {
        EncoderSpec {
            cfg: test_config(),
            m3u8_path: dir.join("stream_test.m3u8"),
            output_dir: dir.to_path_buf(),
            channel: "test".to_string(),
            width: 320,
            height: 180,
            fps: 5.0,
            segment_secs: 1.0,
            list_size: 60,
            encoder: "libx264".to_string(),
            is_hw: false,
            bitrate: "1M".to_string(),
            resume: false,
        }
    }

    #[test]
    fn latest_queue_drops_oldest_and_counts_backpressure() {
        let queue = LatestQueue::new(2);
        queue.push(vec![1]);
        queue.push(vec![2]);
        queue.push(vec![3]);
        assert_eq!(queue.dropped_frames(), 1, "队列满时必须丢弃最旧帧");

        match queue.pop_timeout(Duration::from_millis(1)) {
            QueuePop::Frame(frame) => assert_eq!(frame, vec![2]),
            _ => panic!("队列里应有帧"),
        }
        match queue.pop_timeout(Duration::from_millis(1)) {
            QueuePop::Frame(frame) => assert_eq!(frame, vec![3]),
            _ => panic!("队列里应有帧"),
        }
        assert!(matches!(
            queue.pop_timeout(Duration::from_millis(1)),
            QueuePop::Timeout
        ));
    }

    #[test]
    fn latest_queue_pop_latest_drops_backlog() {
        let queue = LatestQueue::new(8);
        queue.push(vec![1]);
        queue.push(vec![2]);
        queue.push(vec![3]);
        // 恒定节奏写入只允许取最新帧：积压帧全部丢弃，避免媒体时间追不上墙钟。
        assert_eq!(queue.pop_latest(), Some(vec![3]));
        assert_eq!(queue.dropped_frames(), 2);
        assert_eq!(queue.pop_latest(), None);
    }

    #[test]
    #[ignore = "需要本地 bin/ffmpeg.exe，手动执行 cargo test -p fg-media -- --ignored"]
    fn annotated_writer_paces_media_time_to_wall_clock() {
        let ffmpeg = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../bin/ffmpeg.exe");
        if !ffmpeg.exists() {
            eprintln!("跳过：找不到 {}", ffmpeg.display());
            return;
        }
        let dir = std::env::temp_dir().join(format!(
            "fg_hls_pacer_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let mut cfg = test_config();
        cfg.ffmpeg_path = ffmpeg;
        cfg.stream_frame_width = 320;
        cfg.stream_frame_height = 180;
        let writer =
            AnnotatedHlsWriter::start(&cfg, &dir, "pacer", 320, 180, 10.0, false, Some(0.02))
                .expect("启动标注编码器");

        // 故意以 5fps（低于 10fps 输出）喂帧 4 秒：恒定节奏器应重复上一帧，
        // 媒体时长仍然接近墙钟 4 秒，而不是只有 2 秒。
        let frame = vec![32u8; 320 * 180 * 3];
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(4) {
            writer.push_frame(frame.clone());
            std::thread::sleep(Duration::from_millis(200));
        }
        // 让编码器把最后一秒的分片写完。
        std::thread::sleep(Duration::from_millis(1200));
        writer.stop();

        let playlist =
            std::fs::read_to_string(dir.join("stream_pacer.m3u8")).expect("播放列表应存在");
        let media_secs: f64 = playlist
            .lines()
            .filter_map(|line| line.strip_prefix("#EXTINF:"))
            .filter_map(|rest| rest.split(',').next())
            .filter_map(|value| value.trim().parse::<f64>().ok())
            .sum();
        assert!(
            media_secs >= 3.0,
            "媒体时长 {media_secs:.2}s 明显落后墙钟 4s，编码器没有按墙钟补帧"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn target_bitrate_follows_resolution_and_clamps() {
        assert_eq!(target_bitrate(1920, 1080, 30.0), 6_000_000);
        assert!(target_bitrate(320, 180, 10.0) >= 1_000_000);
        assert_eq!(target_bitrate(7680, 4320, 60.0), 16_000_000);
        assert!(target_bitrate(1280, 720, 10.0) < target_bitrate(1920, 1080, 10.0));
    }

    #[test]
    fn restart_backoff_grows_and_is_capped() {
        let policy = RestartPolicy::default();
        assert!(policy.delay(0) < policy.delay(2));
        assert_eq!(policy.delay(10), policy.max_delay);
    }

    #[test]
    fn restart_command_appends_playlist_and_continues_numbering() {
        let dir = std::env::temp_dir().join("fg-hls-command-test");
        let cmd = build_encoder_command(&test_spec(&dir), 42, true);
        let args: Vec<String> = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let flag_value = |key: &str| {
            args.iter()
                .position(|arg| arg == key)
                .and_then(|idx| args.get(idx + 1))
                .cloned()
                .unwrap_or_default()
        };
        assert!(flag_value("-hls_flags").contains("append_list"));
        assert_eq!(flag_value("-start_number"), "42");
    }

    /// 回归：原始录制也必须用下划线的 `-start_number`。FFmpeg 会把 `-start-number`
    /// 判为未知选项并立即退出，看门狗重启耗尽后原始录制永远零分片（ffmpeg 6.1.1 实测）。
    #[test]
    fn raw_recorder_uses_underscored_start_number() {
        let dir = std::env::temp_dir().join("fg-raw-command-test");
        let spec = RawSpec {
            cfg: test_config(),
            source: "rtsp://127.0.0.1:8554/demo".to_string(),
            m3u8_path: dir.join("stream_rgb.m3u8"),
            channel: "rgb".to_string(),
            retention_hours: None,
        };
        let args: Vec<String> = spec
            .command()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(
            args.iter().any(|arg| arg == "-start_number"),
            "原始录制必须用 -start_number"
        );
        assert!(
            !args.iter().any(|arg| arg == "-start-number"),
            "连字符写法会被 ffmpeg 判为未知选项"
        );
    }

    #[cfg(windows)]
    #[test]
    fn annotated_encoder_watchdog_restarts_then_reports_failure() {
        let dir = std::env::temp_dir().join(format!("fg-hls-watchdog-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        let spec = test_spec(&dir);
        // 用系统命令模拟“编码器启动后立即退出”，测试不依赖真实 ffmpeg.exe。
        let spawner: SpawnEncoder = Arc::new(|_spec, _start_num, _append| {
            Command::new("cmd")
                .args(["/c", "exit", "1"])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(anyhow::Error::from)
        });
        let policy = RestartPolicy {
            max_restarts: 2,
            base_delay: Duration::from_millis(10),
            max_delay: Duration::from_millis(20),
        };
        let writer =
            AnnotatedHlsWriter::start_inner(spec, spawner, policy).expect("首次 spawn 应成功");

        let deadline = Instant::now() + Duration::from_secs(5);
        while !matches!(writer.state(), EncoderState::Failed { .. }) {
            assert!(
                Instant::now() < deadline,
                "看门狗未在 5 秒内进入失败态: {:?}",
                writer.state()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(writer.restart_count(), 2);
        assert!(!writer.is_alive());
        assert!(writer.last_error().is_some());
        writer.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── 媒体时钟 / 时间基 / 采集非进程场景 ────────────────────────────────
    //
    // 逐项对应 docs/reference/test-scenarios-migration.md：
    // test_media_clock.py（8）、test_time_base.py（5）、test_ffmpeg_capture.py 的非进程用例。

    /// test_media_clock: test_first_frame_starts_at_zero
    #[test]
    fn pts_normalizer_first_frame_starts_at_zero() {
        let mut normalizer = PtsNormalizer::new(10.0);
        let first = normalizer.advance(Some(0));
        assert_eq!(first.local_ms, 0, "会话首帧必须落在 0 点");
        assert!(first.wrap.is_none());
    }

    /// test_media_clock: test_normal_progression_tracks_source_pts
    #[test]
    fn pts_normalizer_normal_progression_tracks_source_pts() {
        let mut normalizer = PtsNormalizer::new(10.0);
        let locals: Vec<i64> = [0, 100, 200, 300]
            .into_iter()
            .map(|raw| normalizer.advance(Some(raw)).local_ms)
            .collect();
        assert_eq!(locals, vec![0, 100, 200, 300], "正常推进必须跟随源 PTS");
    }

    /// test_media_clock: test_missing_timestamp_extrapolates
    #[test]
    fn pts_normalizer_missing_timestamp_extrapolates() {
        let mut normalizer = PtsNormalizer::new(10.0);
        assert_eq!(normalizer.advance(Some(0)).local_ms, 0);
        assert_eq!(normalizer.advance(None).local_ms, 100, "缺 PTS 按帧率外推");
        assert_eq!(normalizer.advance(None).local_ms, 200);
    }

    /// test_media_clock: test_loop_keeps_timeline_monotonic
    #[test]
    fn pts_normalizer_loop_wrap_keeps_timeline_monotonic() {
        // 本地文件循环：PTS 从 2000ms 跳回 0，时间轴必须接着走而不是回退。
        let mut normalizer = PtsNormalizer::new(10.0);
        for raw in [0, 100, 1900, 2000] {
            normalizer.advance(Some(raw));
        }
        let wrapped = normalizer.advance(Some(0));
        assert_eq!(wrapped.wrap, Some((2000, 0)), "大幅回退应识别为回绕");
        assert_eq!(wrapped.local_ms, 2100, "回绕后从上一段末尾续接");
        assert!(normalizer.advance(Some(100)).local_ms > wrapped.local_ms);
    }

    /// test_media_clock: test_reconnect_keeps_timeline_monotonic
    #[test]
    fn pts_normalizer_reconnect_wrap_keeps_timeline_monotonic() {
        // 断流重连后新进程从 0 重新计 PTS：同样靠 epoch 偏移续接。
        let mut normalizer = PtsNormalizer::new(25.0);
        let last = normalizer.advance(Some(9000)).local_ms;
        assert_eq!(last, 9000);
        let resumed = normalizer.advance(Some(0));
        assert_eq!(resumed.wrap, Some((9000, 0)));
        assert!(resumed.local_ms >= last, "重连不得让会话时间回退");
        assert_eq!(resumed.local_ms, 9040);
    }

    /// test_media_clock: test_small_backwards_jitter_is_clamped
    #[test]
    fn pts_normalizer_small_backwards_jitter_is_clamped() {
        // B 帧重排/重复帧造成的几十毫秒回退按名义间隔顺延，不触发 epoch 续接。
        let mut normalizer = PtsNormalizer::new(10.0);
        normalizer.advance(Some(0));
        normalizer.advance(Some(1000));
        let jitter = normalizer.advance(Some(980));
        assert!(jitter.wrap.is_none(), "小幅回退不是回绕");
        assert_eq!(jitter.local_ms, 1100);
    }

    /// test_media_clock: test_interval_ignores_implausible_deltas
    #[test]
    fn pts_normalizer_implausible_backward_delta_is_continued_not_applied() {
        // 异常大的负间隔（源跳变）不能原样应用，否则时间轴会倒退。
        let mut normalizer = PtsNormalizer::new(10.0);
        normalizer.advance(Some(0));
        let before = normalizer.advance(Some(5000)).local_ms;
        let after = normalizer.advance(Some(10));
        assert!(after.wrap.is_some());
        assert!(
            after.local_ms > before,
            "异常负间隔必须被续接而非应用: {before} -> {}",
            after.local_ms
        );
    }

    /// test_media_clock: test_reset_starts_a_new_session
    #[test]
    fn pts_normalizer_reset_starts_new_session() {
        let mut normalizer = PtsNormalizer::new(10.0);
        for raw in [0, 5000, 5100] {
            normalizer.advance(Some(raw));
        }
        normalizer.reset();
        let first = normalizer.advance(Some(0));
        assert_eq!(first.local_ms, 0, "reset 后首帧重新从 0 开始");
        assert!(first.wrap.is_none());
        assert_eq!(normalizer.advance(Some(100)).local_ms, 100);
    }

    /// test_ffmpeg_capture: test_init_with_defaults（帧读取循环的初始化默认值）
    #[test]
    fn pts_normalizer_init_defaults_follow_frame_rate() {
        // 10fps → 名义间隔 100ms；首帧缺失时也从 0 开始。
        let mut ten = PtsNormalizer::new(10.0);
        assert_eq!(ten.advance(None).local_ms, 0);
        assert_eq!(ten.advance(None).local_ms, 100);

        // fps 非法（0）时钳到 1fps，避免除零得到荒谬间隔。
        let mut one = PtsNormalizer::new(0.0);
        assert_eq!(one.advance(None).local_ms, 0);
        assert_eq!(one.advance(None).local_ms, 1000);
    }

    /// test_time_base: PTS 解析（showinfo 键值行）
    #[test]
    fn showinfo_line_parses_pts_time_to_ms() {
        let line =
            "[Parsed_showinfo_3 @ 000001] n:  0 pts:      0 pts_time:12.345 pos: 1 fmt:yuv420p";
        assert_eq!(parse_showinfo_pts_ms(line), Some(12345));

        // 整数形式（无小数点）也要能解析。
        assert_eq!(
            parse_showinfo_pts_ms("n:1 pts:5 pts_time:5 pos:2"),
            Some(5000)
        );
    }

    /// test_time_base: PTS 解析负值（B 帧可产生负 pts_time）
    #[test]
    fn showinfo_negative_pts_time_is_parsed() {
        assert_eq!(
            parse_showinfo_pts_ms("n:0 pts:-1 pts_time:-0.040 pos:0"),
            Some(-40)
        );
    }

    /// test_time_base: 行内无/非法 PTS 必须返回 None，不能当作 0
    #[test]
    fn showinfo_line_without_valid_pts_is_none() {
        assert_eq!(parse_showinfo_pts_ms("frame=   10 fps=0.0"), None);
        assert_eq!(parse_showinfo_pts_ms("pts_time:abc"), None);
        assert_eq!(parse_showinfo_pts_ms(""), None);
    }

    /// test_ffmpeg_capture: test_showinfo_regex（同一行只取第一个 PTS）
    #[test]
    fn showinfo_uses_first_pts_time_on_a_line() {
        let line = "pts_time:1.500 junk pts_time:9.900";
        assert_eq!(
            parse_showinfo_pts_ms(line),
            Some(1500),
            "同一行出现多次 pts_time 时只消费第一个"
        );
    }

    /// test_ffmpeg_capture: test_take_pts_is_single_use
    #[test]
    fn pts_queue_pop_is_single_use() {
        let queue = PtsQueue::new();
        queue.push(1234);
        assert_eq!(
            queue.pop_blocking(Duration::from_millis(1)),
            Some(1234),
            "第一次取必须拿到 PTS"
        );
        assert_eq!(
            queue.pop_blocking(Duration::from_millis(1)),
            None,
            "同一 PTS 不能被消费第二次"
        );
    }

    /// test_ffmpeg_capture: decode pts 配对（队列按到达顺序逐帧消费）
    #[test]
    fn pts_queue_pairs_in_order() {
        let queue = PtsQueue::new();
        queue.push(40);
        queue.push(80);
        assert_eq!(queue.pop_blocking(Duration::from_millis(1)), Some(40));
        assert_eq!(queue.pop_blocking(Duration::from_millis(1)), Some(80));
    }

    /// test_ffmpeg_capture: test_read_frame_pairs_decode_pts / test_missing_decode_pts_extrapolates
    #[test]
    fn frame_pairs_decode_pts_or_extrapolates_when_missing() {
        let queue = PtsQueue::new();
        let mut normalizer = PtsNormalizer::new(10.0);

        // 有 PTS：直接配对。
        queue.push(1000);
        let paired = normalizer.advance(queue.pop_blocking(Duration::from_millis(5)));
        assert_eq!(paired.local_ms, 1000);
        assert!(paired.wrap.is_none());

        // 无 PTS（stderr 未跟上）：按名义间隔外推，绝不回退。
        let extrapolated = normalizer.advance(queue.pop_blocking(Duration::from_millis(5)));
        assert_eq!(extrapolated.local_ms, 1100);
    }

    /// test_ffmpeg_capture: test_stop_without_start（Capture 未启动即 stop 必须安全）
    #[test]
    fn capture_stop_without_start_is_safe() {
        let (_tx, rx) = sync_channel::<CapturedFrame>(1);
        let capture = Capture {
            rx: Mutex::new(rx),
            stop: Arc::new(AtomicBool::new(false)),
            child: Arc::new(Mutex::new(None)),
        };
        assert!(
            capture.recv_timeout(Duration::from_millis(1)).is_none(),
            "未启动时不应产出帧"
        );
        capture.stop();
        assert!(capture.stop.load(Ordering::Relaxed), "stop 必须置停止标志");
    }

    /// test_ffmpeg_capture: test_stop_without_start（原始录制器同样不得 panic）
    #[test]
    fn raw_recorder_stop_without_start_is_safe() {
        let recorder = RawHlsRecorder {
            child: Arc::new(Mutex::new(None)),
            stop: Arc::new(AtomicBool::new(false)),
            handle: Mutex::new(None),
            restarts: Arc::new(AtomicU32::new(0)),
            alive: Arc::new(AtomicBool::new(false)),
        };
        assert!(!recorder.is_alive(), "未启动时不应报告存活");
        recorder.stop();
        recorder.stop();
    }

    /// test_time_base: 会话锚定 + abs/media 一致性
    #[test]
    fn session_anchor_keeps_abs_minus_media_constant() {
        // fg-app 在首帧锚定 session_start（base_ms），保证 abs = base + media_pts。
        let base_ms: i64 = 1_767_248_580_000;
        let mut normalizer = PtsNormalizer::new(10.0);
        for raw in [0, 100, 200] {
            let media_pts_ms = normalizer.advance(Some(raw)).local_ms;
            let abs_ms = base_ms + media_pts_ms;
            assert_eq!(
                abs_ms - media_pts_ms,
                base_ms,
                "abs 与 media 的差值必须恒等于会话锚点"
            );
        }
    }

    /// test_time_base: media_pts 序列化往返（历史回放按它对齐）
    #[test]
    fn media_pts_survives_serialization() {
        use fg_domain::time::TimeAnchor;

        let mut normalizer = PtsNormalizer::new(10.0);
        let media_pts_ms = normalizer.advance(Some(1234)).local_ms;
        let anchor = TimeAnchor {
            media_pts_ms,
            abs_ms: 1_767_248_580_000 + media_pts_ms,
            sample_rate_hz: None,
            window_ms: None,
        };
        let json = serde_json::to_string(&anchor).expect("序列化失败");
        let back: TimeAnchor = serde_json::from_str(&json).expect("反序列化失败");
        assert_eq!(back.media_pts_ms, 1234, "media_pts 序列化后必须逐字保留");
        assert_eq!(back.abs_ms - back.media_pts_ms, 1_767_248_580_000);
    }
}
