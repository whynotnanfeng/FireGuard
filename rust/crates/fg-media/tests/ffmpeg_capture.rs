//! FFmpeg 采集器回归：迁移自 `docs/reference/test-scenarios-migration.md` 的
//! `test_ffmpeg_capture.py`（14 个场景）。
//!
//! Rust 侧对应实现是 `fg_media::ffmpeg`，但 Python `FFmpegCapture` 的公开面在 Rust
//! 被拆成：公开的纯函数（本文件可测）+ 私有的 `PtsQueue` / `spawn_frame_reader` /
//! `supervise_capture`（集成测试无法触达，需 src 内联测试）。
//!
//! 覆盖状态：
//! - `test_init_with_defaults` / `test_init_with_custom_params`：**部分**。Rust 没有
//!   `FFmpegCapture` 构造器，这里改为验证 `Config` 投影与 `ffmpeg_cmd` 使用配置路径。
//! - `test_start_success` / `test_start_failure` / `test_stop_terminates_process` /
//!   `test_start_creates_log_file`：**需真实 FFmpeg**，用 `#[ignore]` 标注并说明前提。
//! - `test_read_frame_process_not_running` / `test_read_frame_before_start` /
//!   `test_stop_without_start`：**需内联测试**。Rust 的 `Capture` 只能经私有
//!   `supervise_capture` 启动，没有“未启动”状态可构造。
//! - `test_restart_resets_counters`：**部分**。重启后的分片续写由公开的
//!   `next_segment_number` 保证（本文件覆盖）；帧计数/守护重启在私有循环内，需内联。
//! - `test_showinfo_regex` / `test_take_pts_is_single_use` / `test_read_frame_pairs_decode_pts`
//!   / `test_missing_decode_pts_extrapolates`：**需内联测试**。解析与配对逻辑是
//!   `spawn_stderr_reader` / `spawn_frame_reader` 的私有实现。

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use fg_media::config::Config;
use fg_media::ffmpeg::{
    bitrate_arg, ffmpeg_cmd, next_segment_number, resolve_hls_encoder, Capture,
};

/// 测试用临时目录：只写 `%TEMP%`，Drop 时清理，不落进项目 `data/`。
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("fg-it-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("创建临时目录失败");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn test_config(ffmpeg_path: &str) -> Config {
    Config {
        data_dir: std::env::temp_dir(),
        logs_dir: std::env::temp_dir(),
        stream_frame_width: 320,
        stream_frame_height: 180,
        capture_fps: 10.0,
        hls_segment_seconds: 1.0,
        stream_retention_hours: 1.0,
        hls_queue_frames: 4,
        ffmpeg_path: PathBuf::from(ffmpeg_path),
        mediamtx_path: PathBuf::from("mediamtx"),
        mediamtx_rtsp_port: 8554,
        mediamtx_api_port: 9997,
        mediamtx_hls_port: 8888,
        mediamtx_webrtc_port: 8889,
        mediamtx_webrtc_udp_port: 8189,
    }
}

#[test]
fn config_projection_feeds_cli_and_api_url() {
    let cfg = test_config("C:/tools/ffmpeg.exe");
    let cmd = ffmpeg_cmd(&cfg);
    assert_eq!(
        cmd.get_program(),
        OsStr::new("C:/tools/ffmpeg.exe"),
        "必须使用配置的 ffmpeg 路径启动子进程"
    );
    assert_eq!(
        cfg.mediamtx_api_url(),
        "http://127.0.0.1:9997",
        "MediaMTX API 必须绑定本机配置端口"
    );
}

#[test]
fn next_segment_number_continues_after_last_segment() {
    let dir = TempDir::new("segments");
    let m3u8 = dir.path().join("stream_rgb.m3u8");
    std::fs::write(
        &m3u8,
        "#EXTM3U\n#EXT-X-VERSION:3\n#EXTINF:1.000,\nstream_rgb10.ts\n\
         #EXTINF:1.000,\nstream_rgb12.ts\n#EXTINF:1.000,\nstream_rgb11.ts\n",
    )
    .expect("写播放列表失败");

    // 取最大值 + 1，而不是最后一行或字典序：重启后追加分片不能覆盖历史。
    assert_eq!(next_segment_number(&m3u8), 13);
}

#[test]
fn next_segment_number_is_zero_without_numeric_segments() {
    let dir = TempDir::new("segments-empty");

    // 文件不存在 → 从 0 开始。
    assert_eq!(next_segment_number(&dir.path().join("missing.m3u8")), 0);

    let m3u8 = dir.path().join("stream_rgb.m3u8");
    std::fs::write(&m3u8, "#EXTM3U\n#EXTINF:1.000,\nstream_rgb.ts\n").expect("写播放列表失败");
    assert_eq!(next_segment_number(&m3u8), 0, "无数字后缀不得panic或误判");
}

#[test]
fn bitrate_argument_uses_kbps_and_never_zero() {
    assert_eq!(bitrate_arg(6_000_000), "6000k");
    assert_eq!(bitrate_arg(1_500_500), "1500k");
    // FFmpeg 不接受 0k，极低码率至少给 1k。
    assert_eq!(bitrate_arg(0), "1k");
}

#[test]
#[ignore = "需要真实 ffmpeg（bin/ffmpeg.exe 或 PATH 中的 ffmpeg）；验证硬件编码器探测/回退"]
fn resolve_encoder_with_real_ffmpeg_returns_known_encoder() {
    let cfg = test_config("ffmpeg");
    let (encoder, _is_hw) = resolve_hls_encoder(&cfg);
    assert!(
        matches!(
            encoder.as_str(),
            "h264_nvenc" | "h264_qsv" | "h264_amf" | "libx264"
        ),
        "未知编码器: {encoder}"
    );
}

#[test]
#[ignore = "需要真实 ffmpeg：以不存在的源验证守护线程不 panic、无帧且 stop 安全"]
fn capture_with_missing_source_has_no_frames_and_stops() {
    let cfg = test_config("ffmpeg");
    let capture =
        Capture::spawn(&cfg, "Z:/fireguard-no-such-source.mp4").expect("守护线程应已启动");
    assert!(
        capture.recv_timeout(Duration::from_millis(800)).is_none(),
        "不可达源不应产出帧"
    );
    capture.stop();
}

#[test]
#[ignore = "需要真实 ffmpeg + testdata/video/fire1.avi（原 Python 用例的 start/read/stop 链路）"]
fn capture_reads_frames_with_non_decreasing_pts() {
    let video = std::env::var_os("FIREGUARD_TEST_VIDEO")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../testdata/video/fire1.avi")
        });
    assert!(video.is_file(), "缺少测试素材: {}", video.display());

    let cfg = test_config("ffmpeg");
    let capture = Capture::spawn(&cfg, &video.to_string_lossy()).expect("启动采集失败");

    let width = cfg.stream_frame_width as usize;
    let height = cfg.stream_frame_height as usize;
    let first = capture
        .recv_timeout(Duration::from_secs(15))
        .expect("15 秒内必须出首帧");
    assert_eq!(first.data.len(), width * height * 3);

    let second = capture
        .recv_timeout(Duration::from_secs(5))
        .expect("必须有后续帧");
    assert!(
        second.pts_ms >= first.pts_ms,
        "会话内 PTS 不得回退: {} -> {}",
        first.pts_ms,
        second.pts_ms
    );
    capture.stop();
}
