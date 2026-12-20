//! 低延迟实时观看编码与分发。
//!
//! 观看链路：采集线程把**未烧框**的干净帧交给这里 → 低延迟编码器（fMP4，
//! 0.5 秒一个关键帧/分片）→ `fg-server` 的 WebSocket 把 init 段、分片与
//! 「媒体时间 → 绝对时间」映射推给浏览器 → 前端 MSE 播放并按媒体时钟叠加检测框。
//!
//! HLS（`AnnotatedHlsWriter`）继续负责录像与历史回放：画质稳定、可拖拽、可导出。
//! 两者互相独立，低延迟观看失败时前端自动回退 HLS 直播窗口。
//!
//! ## 时间映射
//! 编码器按墙钟恒定帧率写帧（没有新帧时重复上一帧），第 N 帧的媒体时间 = N/fps；
//! 输出的 MP4 使用 `-video_track_timescale 1000`，每个分片 `moof/tfdt` 的
//! `baseMediaDecodeTime` 就是毫秒。写帧线程按帧序号记录该帧的采集绝对时间
//! （`session_start_ms + pts_ms`）；分片到达时按 `tfdt` 查出起始帧对应的绝对时间。

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use parking_lot::{Condvar, Mutex};
use tokio::sync::broadcast;

use crate::config::Config;
use crate::ffmpeg::{bitrate_arg, ffmpeg_cmd, resolve_hls_encoder, target_bitrate};

/// 每个分片/关键帧的时长：直接影响延迟（越小越低延迟、码率略高）。
const LIVE_GOP_SECONDS: f64 = 0.5;
/// 给新观众/重连者缓存最近一个分片（约 0.5 秒）用于秒开。
///
/// 每个分片以关键帧起始（`frag_keyframe`），单个分片即可独立解码；缓存过多会让
/// 新观众一进来先看几秒前的旧画面、延迟被拉大，所以只保留最近 2 片（≤1 秒）。
const RECENT_FRAGMENT_CAPACITY: usize = 2;
/// 帧序号 → 绝对时间 的映射环容量（约 10 分钟 @ 10fps），足够覆盖任何编码积压。
const TIMELINE_CAPACITY: usize = 6000;

#[derive(Clone)]
pub struct LiveFragment {
    /// 分片首个解码帧的媒体时间（毫秒，MSE 时间轴）。
    pub media_ms: i64,
    /// 该帧对应的采集绝对时间（UTC epoch 毫秒），前端叠框按它对时。
    pub abs_ms: i64,
    /// 该分片首帧写入编码器时的真实墙钟（UTC epoch 毫秒）；用于度量真实端到端延迟
    /// （`abs_ms` 与会话内 PTS 同轴，含采集启动偏移，不能直接与墙钟相减）。
    pub written_wall_ms: i64,
    /// `moof + mdat` 原始字节。
    pub data: Arc<Vec<u8>>,
}

#[derive(Clone)]
pub enum LiveEvent {
    Init(Arc<Vec<u8>>),
    Fragment(LiveFragment),
}

/// 新观众接入时拿到的快照：init 段 + 最近分片 + 实时事件订阅。
pub struct LiveJoin {
    pub init: Option<Arc<Vec<u8>>>,
    pub recent: Vec<LiveFragment>,
    pub receiver: broadcast::Receiver<LiveEvent>,
}

struct FrameSlot {
    latest: Mutex<Option<(i64, Vec<u8>)>>,
    cv: Condvar,
}

impl FrameSlot {
    fn new() -> Self {
        Self {
            latest: Mutex::new(None),
            cv: Condvar::new(),
        }
    }

    fn push(&self, pts_ms: i64, data: Vec<u8>) {
        *self.latest.lock() = Some((pts_ms, data));
        self.cv.notify_one();
    }

    /// 等一帧与 `last_pts` 不同的新帧；超时返回 None（调用方重复上一帧）。
    fn take_new(
        &self,
        last_pts: Option<i64>,
        timeout: Duration,
        stop: &AtomicBool,
    ) -> Option<(i64, Vec<u8>)> {
        let mut guard = self.latest.lock();
        let deadline = Instant::now() + timeout;
        loop {
            if stop.load(Ordering::Relaxed) {
                return None;
            }
            if let Some(slot) = guard.as_ref() {
                if last_pts != Some(slot.0) {
                    return guard.take();
                }
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            self.cv.wait_for(&mut guard, deadline - now);
        }
    }
}

/// 写帧线程维护的对照表：`(媒体时间 ms, 采集绝对时间 ms, 写入编码器时的墙钟 ms)`。
type Timeline = Arc<Mutex<VecDeque<(i64, i64, i64)>>>;

pub struct LiveMp4Stream {
    frames: Arc<FrameSlot>,
    stop: Arc<AtomicBool>,
    init: Arc<Mutex<Option<Arc<Vec<u8>>>>>,
    recent: Arc<Mutex<VecDeque<LiveFragment>>>,
    sender: broadcast::Sender<LiveEvent>,
    state: Arc<Mutex<LiveStreamState>>,
    child: Arc<Mutex<Option<Child>>>,
}

#[derive(Debug, Clone)]
pub enum LiveStreamState {
    Running,
    Stopped,
    Failed(String),
}

impl LiveMp4Stream {
    /// 启动一路低延迟编码器；`session_start_ms` 用来把采集 PTS 换算成绝对时间。
    pub fn start(
        cfg: &Config,
        channel: &str,
        width: i32,
        height: i32,
        fps: f64,
        session_start_ms: i64,
    ) -> Result<Arc<Self>> {
        let fps = fps.max(1.0);
        let (encoder, is_hw) = resolve_hls_encoder(cfg);
        let bitrate = bitrate_arg(target_bitrate(width, height, fps));
        let gop = ((fps * LIVE_GOP_SECONDS).round() as i32).max(1);
        let spec = LiveSpec {
            cfg: cfg.clone(),
            width,
            height,
            fps,
            encoder,
            is_hw,
            bitrate,
        };
        let mut child = spawn_encoder(&spec, gop)?;
        let stdout = child.stdout.take().context("低延迟编码器缺少 stdout")?;
        let stdin = child.stdin.take().context("低延迟编码器缺少 stdin")?;
        if let Some(stderr) = child.stderr.take() {
            let label = format!("LIVE:{channel}");
            std::thread::spawn(move || {
                let reader = BufReader::new(stderr);
                for line in reader.lines().map_while(|line| line.ok()) {
                    let line = line.trim();
                    if !line.is_empty() {
                        tracing::warn!("[{label}] {line}");
                    }
                }
            });
        }

        let (sender, _) = broadcast::channel(256);
        let frames = Arc::new(FrameSlot::new());
        let stop = Arc::new(AtomicBool::new(false));
        let init: Arc<Mutex<Option<Arc<Vec<u8>>>>> = Arc::new(Mutex::new(None));
        let recent: Arc<Mutex<VecDeque<LiveFragment>>> = Arc::new(Mutex::new(
            VecDeque::with_capacity(RECENT_FRAGMENT_CAPACITY),
        ));
        let state = Arc::new(Mutex::new(LiveStreamState::Running));
        let timeline: Timeline = Arc::new(Mutex::new(VecDeque::with_capacity(TIMELINE_CAPACITY)));
        let child = Arc::new(Mutex::new(Some(child)));

        // 写帧线程：按墙钟节奏写入最新帧（或重复上一帧），同时记录帧序号对应的绝对时间。
        {
            let frames = frames.clone();
            let stop = stop.clone();
            let state = state.clone();
            let timeline = timeline.clone();
            let channel = channel.to_string();
            std::thread::spawn(move || {
                write_loop(
                    frames,
                    stdin,
                    fps,
                    session_start_ms,
                    stop,
                    state,
                    timeline,
                    channel,
                );
            });
        }
        // 读分片线程：解析 stdout 的 fMP4 box，拿到 init / moof+mdat 并按 tfdt 换算绝对时间。
        {
            let init = init.clone();
            let recent = recent.clone();
            let sender = sender.clone();
            let stop = stop.clone();
            let state = state.clone();
            let timeline = timeline.clone();
            let channel = channel.to_string();
            std::thread::spawn(move || {
                read_loop(
                    stdout, fps, init, recent, sender, stop, state, timeline, channel,
                );
            });
        }

        Ok(Arc::new(Self {
            frames,
            stop,
            init,
            recent,
            sender,
            state,
            child,
        }))
    }

    /// 新帧入队：只保留最新帧（`pts_ms` 为会话内媒体 PTS 毫秒）。
    pub fn push_frame(&self, pts_ms: i64, data: Vec<u8>) {
        self.frames.push(pts_ms, data);
    }

    /// 新观众接入：拿 init/最近分片快照与实时事件流。
    pub fn join(&self) -> LiveJoin {
        let receiver = self.sender.subscribe();
        let init = self.init.lock().clone();
        let recent: Vec<LiveFragment> = self.recent.lock().iter().cloned().collect();
        LiveJoin {
            init,
            recent,
            receiver,
        }
    }

    pub fn state(&self) -> LiveStreamState {
        self.state.lock().clone()
    }

    pub fn stop(&self) {
        if self.stop.swap(true, Ordering::SeqCst) {
            return;
        }
        self.frames.cv.notify_all();
        if let Some(mut child) = self.child.lock().take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for LiveMp4Stream {
    fn drop(&mut self) {
        self.stop();
    }
}

struct LiveSpec {
    cfg: Config,
    width: i32,
    height: i32,
    fps: f64,
    encoder: String,
    is_hw: bool,
    bitrate: String,
}

fn spawn_encoder(spec: &LiveSpec, gop: i32) -> Result<Child> {
    let mut cmd: Command = ffmpeg_cmd(&spec.cfg);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "warning",
        "-f",
        "rawvideo",
        "-pix_fmt",
        "bgr24",
        "-s",
        &format!("{}x{}", spec.width, spec.height),
        "-r",
        &format!("{}", spec.fps),
        "-i",
        "pipe:0",
    ]);
    let gop_s = gop.to_string();
    let fps_s = format!("{}", spec.fps);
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
            &gop_s,
            "-pix_fmt",
            "nv12",
            "-bf",
            "0",
            "-r",
            &fps_s,
        ]);
    } else if spec.is_hw && (spec.encoder.contains("qsv") || spec.encoder.contains("amf")) {
        cmd.args([
            "-c:v",
            &spec.encoder,
            "-b:v",
            &spec.bitrate,
            "-g",
            &gop_s,
            "-pix_fmt",
            "nv12",
            "-bf",
            "0",
            "-r",
            &fps_s,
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
            &gop_s,
            "-keyint_min",
            &gop_s,
            "-sc_threshold",
            "0",
            "-pix_fmt",
            "yuv420p",
            "-bf",
            "0",
            "-r",
            &fps_s,
            "-threads",
            "2",
        ]);
    }
    cmd.args([
        "-fflags",
        "+genpts",
        "-f",
        "mp4",
        "-movflags",
        "frag_keyframe+empty_moov+default_base_moof",
        "-video_track_timescale",
        "1000",
        "-flush_packets",
        "1",
        "pipe:1",
    ]);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd.spawn()
        .with_context(|| format!("启动低延迟编码器失败: {}", spec.cfg.ffmpeg_path.display()))
}

#[allow(clippy::too_many_arguments)]
fn write_loop(
    frames: Arc<FrameSlot>,
    mut stdin: ChildStdin,
    fps: f64,
    session_start_ms: i64,
    stop: Arc<AtomicBool>,
    state: Arc<Mutex<LiveStreamState>>,
    timeline: Timeline,
    channel: String,
) {
    let interval = Duration::from_secs_f64(1.0 / fps.max(1.0));
    let mut next_write = Instant::now();
    let mut last: Option<(i64, Vec<u8>)> = None;
    let mut last_pts: Option<i64> = None;
    let mut frame_index: u64 = 0;
    while !stop.load(Ordering::Relaxed) {
        // 等新帧（最多等一个帧间隔）；超时或没有新帧就用上一帧重复，保证媒体时间跟墙钟走。
        if let Some(frame) =
            frames.take_new(last_pts, interval.min(Duration::from_millis(200)), &stop)
        {
            last_pts = Some(frame.0);
            last = Some(frame);
        }
        let now = Instant::now();
        if next_write > now {
            std::thread::sleep((next_write - now).min(interval));
            if stop.load(Ordering::Relaxed) {
                break;
            }
        }
        let Some((pts_ms, data)) = last.as_ref() else {
            continue;
        };
        if let Err(err) = stdin.write_all(data) {
            if !stop.load(Ordering::Relaxed) {
                tracing::warn!("[Live:{channel}] 写入低延迟编码器失败: {err}");
                *state.lock() = LiveStreamState::Failed(format!("写入编码器失败: {err}"));
            }
            break;
        }
        // 记录第 frame_index 帧的媒体时间、采集绝对时间与写入编码器时的真实墙钟，
        // 供读线程换算分片时间与真实端到端延迟。
        let media_ms = ((frame_index as f64) * 1000.0 / fps).round() as i64;
        let abs_ms = session_start_ms + *pts_ms;
        let written_wall_ms = fg_domain::time::now_epoch_ms();
        {
            let mut ring = timeline.lock();
            if ring.len() >= TIMELINE_CAPACITY {
                ring.pop_front();
            }
            ring.push_back((media_ms, abs_ms, written_wall_ms));
        }
        frame_index += 1;
        next_write += interval;
        let now = Instant::now();
        if now > next_write + interval * 3 {
            next_write = now;
        }
    }
    let _ = stdin.flush();
    drop(stdin);
    let mut guard = state.lock();
    if !matches!(*guard, LiveStreamState::Failed(_)) {
        *guard = LiveStreamState::Stopped;
    }
    tracing::debug!("[Live:{channel}] 写帧线程结束（共 {frame_index} 帧）");
}

#[allow(clippy::too_many_arguments)]
fn read_loop(
    mut stdout: ChildStdout,
    fps: f64,
    init: Arc<Mutex<Option<Arc<Vec<u8>>>>>,
    recent: Arc<Mutex<VecDeque<LiveFragment>>>,
    sender: broadcast::Sender<LiveEvent>,
    stop: Arc<AtomicBool>,
    state: Arc<Mutex<LiveStreamState>>,
    timeline: Timeline,
    channel: String,
) {
    let mut buffer: Vec<u8> = Vec::with_capacity(256 * 1024);
    let mut chunk = vec![0u8; 64 * 1024];
    let mut init_published = init.lock().is_some();
    // init 段需要 ftyp + moov 拼齐；先累积，看到 moov 后整体发布。
    let mut pending_init: Vec<u8> = Vec::new();
    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        match stdout.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => buffer.extend_from_slice(&chunk[..n]),
            Err(err) => {
                if !stop.load(Ordering::Relaxed) {
                    tracing::warn!("[Live:{channel}] 读取低延迟编码器输出失败: {err}");
                    *state.lock() = LiveStreamState::Failed(format!("读取编码器失败: {err}"));
                }
                break;
            }
        }
        while let Some((start, size, kind)) = next_box(&buffer) {
            match kind {
                BoxKind::Moof => {
                    // 分片必须等 moof 之后的 mdat 也完整到齐才能发布（MSE 需要完整媒体段）。
                    if buffer.len() < start + size {
                        break;
                    }
                    let mut cursor = start + size;
                    let mut mdat_end: Option<usize> = None;
                    let mut malformed = false;
                    while cursor + 8 <= buffer.len() {
                        let box_size = u32::from_be_bytes([
                            buffer[cursor],
                            buffer[cursor + 1],
                            buffer[cursor + 2],
                            buffer[cursor + 3],
                        ]) as usize;
                        let box_kind = &buffer[cursor + 4..cursor + 8];
                        if box_size < 8 || !box_kind.iter().all(|b| b.is_ascii_graphic()) {
                            malformed = true;
                            break;
                        }
                        let Some(total) = box_total_len(&buffer, cursor, box_size) else {
                            break;
                        };
                        if buffer.len() < cursor + total {
                            break; // 等 mdat 剩余字节
                        }
                        cursor += total;
                        if box_kind == b"mdat" {
                            mdat_end = Some(cursor);
                            break;
                        }
                    }
                    let Some(end) = mdat_end else {
                        if malformed {
                            // 损坏的 moof：丢弃后继续解析后续数据。
                            buffer.drain(..start + size);
                            continue;
                        }
                        // 未等到 mdat，或字节未收全：等下一次读取（防止异常流把缓冲撑爆）。
                        if buffer.len().saturating_sub(start) > 2 * 1024 * 1024 {
                            buffer.drain(..start + size);
                            continue;
                        }
                        break;
                    };
                    let fragment = buffer[start..end].to_vec();
                    buffer.drain(..end);
                    if !init_published {
                        continue;
                    }
                    let Some(first_ms) = find_tfdt_ms(&fragment) else {
                        continue;
                    };
                    let (abs_ms, written_wall_ms) = map_media_to_abs(&timeline, first_ms, fps);
                    let frag = LiveFragment {
                        media_ms: first_ms,
                        abs_ms,
                        written_wall_ms,
                        data: Arc::new(fragment),
                    };
                    {
                        let mut ring = recent.lock();
                        if ring.len() >= RECENT_FRAGMENT_CAPACITY {
                            ring.pop_front();
                        }
                        ring.push_back(frag.clone());
                    }
                    let _ = sender.send(LiveEvent::Fragment(frag));
                }
                _ => {
                    let Some(total) = box_total_len(&buffer, start, size) else {
                        break;
                    };
                    if buffer.len() < start + total {
                        break; // box 不完整，等更多数据
                    }
                    let box_bytes = buffer[start..start + total].to_vec();
                    buffer.drain(..start + total);
                    if init_published || matches!(kind, BoxKind::Mdat) {
                        continue;
                    }
                    pending_init.extend_from_slice(&box_bytes);
                    let is_moov = &box_bytes[4..8] == b"moov";
                    if is_moov {
                        let init_arc = Arc::new(std::mem::take(&mut pending_init));
                        *init.lock() = Some(init_arc.clone());
                        init_published = true;
                        let _ = sender.send(LiveEvent::Init(init_arc));
                    }
                }
            }
        }
    }
    let mut guard = state.lock();
    if !matches!(*guard, LiveStreamState::Failed(_)) {
        *guard = LiveStreamState::Stopped;
    }
    tracing::debug!("[Live:{channel}] 读分片线程结束");
}

enum BoxKind {
    Init,
    Moof,
    Mdat,
    Other,
}

fn fourcc(kind: &[u8]) -> &[u8] {
    kind
}

/// 读取 buffer 中第一个合法 box：返回 `(start, size, kind)`。
///
/// 允许前导垃圾：向后搜索 `size>=8` 且 type 为可打印 ASCII 的 box 头。
fn next_box(buffer: &[u8]) -> Option<(usize, usize, BoxKind)> {
    if buffer.len() < 8 {
        return None;
    }
    let mut offset = 0usize;
    while offset + 8 <= buffer.len() {
        let size = u32::from_be_bytes([
            buffer[offset],
            buffer[offset + 1],
            buffer[offset + 2],
            buffer[offset + 3],
        ]) as usize;
        let kind = fourcc(&buffer[offset + 4..offset + 8]);
        let printable = kind.iter().all(|b| b.is_ascii_graphic());
        if size >= 8 && printable {
            let classify = match kind {
                b"ftyp" | b"moov" | b"free" | b"wide" | b"styp" | b"sidx" => BoxKind::Init,
                b"moof" => BoxKind::Moof,
                b"mdat" => BoxKind::Mdat,
                _ => BoxKind::Other,
            };
            return Some((offset, size, classify));
        }
        offset += 1;
    }
    None
}

/// box 的实际字节数：支持 64 位 largesize（size==1 时后 8 字节）与 size==0（到末尾）。
fn box_total_len(buffer: &[u8], start: usize, size: usize) -> Option<usize> {
    if size == 1 {
        if buffer.len() < start + 16 {
            return None;
        }
        let mut arr = [0u8; 8];
        arr.copy_from_slice(&buffer[start + 8..start + 16]);
        let large = u64::from_be_bytes(arr) as usize;
        if large < 16 {
            return None;
        }
        return Some(large);
    }
    if size == 0 {
        return Some(buffer.len() - start);
    }
    Some(size)
}

/// 在 moof 里找 `tfdt` 的 baseMediaDecodeTime（timescale=1000 时即毫秒）。
fn find_tfdt_ms(fragment: &[u8]) -> Option<i64> {
    let needle = b"tfdt";
    let pos = fragment.windows(4).position(|w| w == needle)?;
    let idx = pos + 4; // type 之后是 version(1)+flags(3)
    if idx + 8 > fragment.len() {
        return None;
    }
    let version = fragment[idx];
    if version == 1 {
        if idx + 12 > fragment.len() {
            return None;
        }
        let mut arr = [0u8; 8];
        arr.copy_from_slice(&fragment[idx + 4..idx + 12]);
        Some(i64::from_be_bytes(arr))
    } else {
        let mut arr = [0u8; 4];
        arr.copy_from_slice(&fragment[idx + 4..idx + 8]);
        Some(u32::from_be_bytes(arr) as i64)
    }
}

/// 按时间对照表把分片媒体时间换算为 `(采集绝对时间, 写入编码器时的墙钟)`。
///
/// 找不到对应帧（刚启动 / 表被挤出）时退回「会话起点 + 媒体时间」的线性估算。
fn map_media_to_abs(timeline: &Timeline, media_ms: i64, fps: f64) -> (i64, i64) {
    let ring = timeline.lock();
    if let Some((base_media, base_abs, base_wall)) = ring
        .iter()
        .rev()
        .find(|(media, _, _)| *media <= media_ms)
        .copied()
    {
        let delta = media_ms - base_media;
        return (base_abs + delta, base_wall + delta);
    }
    if let Some((base_media, base_abs, base_wall)) = ring.front().copied() {
        let delta = base_media - media_ms;
        return (base_abs - delta, base_wall - delta);
    }
    let _ = fps;
    (media_ms, media_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tfdt_version0_and_1() {
        let mut v0 = Vec::new();
        v0.extend_from_slice(&24u32.to_be_bytes());
        v0.extend_from_slice(b"moof");
        v0.extend_from_slice(&16u32.to_be_bytes());
        v0.extend_from_slice(b"tfdt");
        v0.extend_from_slice(&[0, 0, 0, 0]);
        v0.extend_from_slice(&1234u32.to_be_bytes());
        assert_eq!(find_tfdt_ms(&v0), Some(1234));

        let mut v1 = Vec::new();
        v1.extend_from_slice(&24u32.to_be_bytes());
        v1.extend_from_slice(b"moof");
        v1.extend_from_slice(&20u32.to_be_bytes());
        v1.extend_from_slice(b"tfdt");
        v1.extend_from_slice(&[1, 0, 0, 0]);
        v1.extend_from_slice(&9_000_000_000u64.to_be_bytes());
        assert_eq!(find_tfdt_ms(&v1), Some(9_000_000_000));
        assert_eq!(find_tfdt_ms(b"nothing here"), None);
    }

    #[test]
    fn parses_box_stream_and_skips_garbage() {
        let mut buf = Vec::new();
        buf.extend_from_slice(b"junk");
        buf.extend_from_slice(&16u32.to_be_bytes());
        buf.extend_from_slice(b"ftyp");
        buf.extend_from_slice(b"isom0000");
        let (start, size, kind) = next_box(&buf).expect("box");
        assert_eq!(start, 4);
        assert_eq!(size, 16);
        assert!(matches!(kind, BoxKind::Init));
    }

    #[test]
    fn media_time_maps_to_capture_absolute_time() {
        let timeline: Timeline = Arc::new(Mutex::new(VecDeque::new()));
        {
            let mut ring = timeline.lock();
            ring.push_back((0, 1_000_000, 5_000_000));
            ring.push_back((100, 1_000_100, 5_000_100));
            ring.push_back((200, 1_000_190, 5_000_190)); // 采集抖动：pts 比墙钟慢 10ms
        }
        assert_eq!(map_media_to_abs(&timeline, 0, 10.0), (1_000_000, 5_000_000));
        assert_eq!(
            map_media_to_abs(&timeline, 150, 10.0),
            (1_000_150, 5_000_150)
        );
        assert_eq!(
            map_media_to_abs(&timeline, 200, 10.0),
            (1_000_190, 5_000_190)
        );
        let empty: Timeline = Arc::new(Mutex::new(VecDeque::new()));
        assert_eq!(map_media_to_abs(&empty, 500, 10.0), (500, 500));
    }
}
