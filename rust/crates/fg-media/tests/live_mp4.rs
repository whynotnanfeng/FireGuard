//! 低延迟 fMP4 编码器集成测试：用真实 FFmpeg 验证 init/moof/tfdt/mdat 切分与时间映射。
//!
//! 找不到 FFmpeg 可执行文件时跳过（CI 本地 bin 未随仓库分发）。

use std::path::PathBuf;
use std::time::{Duration, Instant};

use fg_media::config::Config;
use fg_media::live_mp4::LiveMp4Stream;

fn ffmpeg_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("FFMPEG_BIN") {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
    }
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    // rust/crates/fg-media -> workspace root/bin/ffmpeg.exe
    let local = manifest
        .join("..")
        .join("..")
        .join("..")
        .join("bin")
        .join("ffmpeg.exe");
    if local.is_file() {
        return Some(local);
    }
    let which = std::process::Command::new("ffmpeg")
        .arg("-version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    match which {
        Ok(status) if status.success() => Some(PathBuf::from("ffmpeg")),
        _ => None,
    }
}

fn test_config(ffmpeg: &std::path::Path, data_dir: &std::path::Path) -> Config {
    Config {
        data_dir: data_dir.to_path_buf(),
        logs_dir: data_dir.join("logs"),
        stream_frame_width: 320,
        stream_frame_height: 180,
        capture_fps: 10.0,
        hls_segment_seconds: 1.0,
        stream_retention_hours: 1.0,
        hls_queue_frames: 4,
        ffmpeg_path: ffmpeg.to_path_buf(),
        mediamtx_path: PathBuf::from("mediamtx"),
        mediamtx_rtsp_port: 8554,
        mediamtx_api_port: 9997,
        mediamtx_hls_port: 8888,
        mediamtx_webrtc_port: 8889,
        mediamtx_webrtc_udp_port: 8189,
    }
}

#[test]
fn encodes_raw_frames_into_fmp4_fragments_with_abs_time() {
    let Some(ffmpeg) = ffmpeg_path() else {
        eprintln!("跳过：未找到 ffmpeg（设置 FFMPEG_BIN 指定）");
        return;
    };
    let dir = tempfile::tempdir().expect("临时目录");
    for sub in ["logs", "data"] {
        std::fs::create_dir_all(dir.path().join(sub)).expect("创建目录");
    }
    let cfg = test_config(&ffmpeg, dir.path());
    let (w, h, fps) = (160usize, 96usize, 10.0f64);
    let session_start_ms = 1_700_000_000_000i64;
    let stream = LiveMp4Stream::start(&cfg, "rgb", w as i32, h as i32, fps, session_start_ms)
        .expect("启动低延迟编码器");
    let mut join = stream.join();

    // 以 100ms 间隔推 15 帧（1.5 秒）：首帧 pts=0，逐帧递增。
    let frame_len = w * h * 3;
    for i in 0..15 {
        let mut frame = vec![0u8; frame_len];
        // 填一个随帧号变化的灰色，避免全零帧被编码器合成副作用影响判断。
        let shade = (30 + i * 12 % 200) as u8;
        frame.fill(shade);
        stream.push_frame(i as i64 * 100, frame);
        let deadline = Instant::now() + Duration::from_millis(100);
        let mut seen = 0usize;
        while Instant::now() < deadline {
            match join.receiver.try_recv() {
                Ok(fg_media::live_mp4::LiveEvent::Fragment(f)) => {
                    // 分片必须是完整的 moof+mdat，且元数据带绝对时间与媒体时间。
                    assert_eq!(&f.data[4..8], b"moof", "分片应以 moof 开头");
                    assert!(f.data.windows(4).any(|x| x == b"mdat"), "分片应包含 mdat");
                    assert!(f.media_ms >= 0);
                    assert!(
                        f.abs_ms >= session_start_ms,
                        "分片绝对时间应基于会话起点: {}",
                        f.abs_ms
                    );
                    // 媒体时间与绝对时间同轴推进（误差不超过 1 秒的启动抖动）
                    let delta = (f.abs_ms - session_start_ms) - f.media_ms;
                    assert!(delta.abs() <= 1000, "媒体/绝对时间映射偏差过大: {delta}ms");
                    seen += 1;
                }
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::TryRecvError::Empty) => {
                    std::thread::sleep(Duration::from_millis(15));
                }
                Err(_) => break,
            }
        }
        let _ = seen;
    }

    // 等最后一个分片出来（GOP=0.5s，最多等 2 秒）。
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if join.init.is_some() && !stream.join().recent.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let snapshot = stream.join();
    let init = snapshot.init.expect("应产出 init 段");
    assert_eq!(&init[4..8], b"ftyp", "init 段应以 ftyp 开头");
    assert!(
        init.windows(4).any(|x| x == b"moov"),
        "init 段必须包含 moov"
    );
    assert!(!snapshot.recent.is_empty(), "应有缓存分片供新观众秒开");
    let first = &snapshot.recent[0];
    assert_eq!(&first.data[4..8], b"moof");
    stream.stop();
}

#[test]
fn live_fragments_are_wall_clock_paced() {
    let Some(ffmpeg) = ffmpeg_path() else {
        eprintln!("跳过：未找到 ffmpeg");
        return;
    };
    let dir = tempfile::tempdir().expect("临时目录");
    std::fs::create_dir_all(dir.path().join("logs")).expect("创建目录");
    let cfg = test_config(&ffmpeg, dir.path());
    let (w, h, fps) = (160usize, 96usize, 10.0f64);
    let stream = LiveMp4Stream::start(&cfg, "rgb", w as i32, h as i32, fps, 1_700_000_000_000)
        .expect("启动低延迟编码器");
    let mut join = stream.join();
    let frame_len = w * h * 3;
    let started = std::time::Instant::now();
    let mut samples: Vec<(u128, i64, i64)> = Vec::new();
    let mut next_push = started;
    let mut i = 0i64;
    while started.elapsed() < std::time::Duration::from_millis(2500) {
        let now = std::time::Instant::now();
        if now >= next_push {
            let mut frame = vec![0u8; frame_len];
            frame.fill((30 + (i * 7) % 200) as u8);
            stream.push_frame(i * 100, frame);
            i += 1;
            next_push += std::time::Duration::from_millis(100);
        }
        match join.receiver.try_recv() {
            Ok(fg_media::live_mp4::LiveEvent::Fragment(f)) => {
                samples.push((started.elapsed().as_millis(), f.media_ms, f.abs_ms));
            }
            Ok(_) => {}
            Err(tokio::sync::broadcast::error::TryRecvError::Empty) => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(_) => break,
        }
    }
    eprintln!("pushed={i} samples={samples:?}");
    assert!(samples.len() >= 2, "至少应有 2 个分片");
    let (first_wall, first_media, _) = samples[0];
    let (last_wall, last_media, _) = samples[samples.len() - 1];
    let media_span = (last_media - first_media) as f64;
    let wall_span = last_wall.saturating_sub(first_wall) as f64;
    assert!(
        (media_span - wall_span).abs() <= 800.0,
        "媒体时间跨度({media_span}ms)应与墙钟({wall_span}ms)一致: {samples:?}"
    );
    stream.stop();
}
