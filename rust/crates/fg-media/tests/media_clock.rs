//! 媒体时间线回归：迁移自 `docs/reference/test-scenarios-migration.md` 的
//! `test_media_clock.py`（8 个场景）。
//!
//! **重要缺口**：Rust 侧没有公开的 `MediaClock`。采集 PTS 归一化实现在
//! `fg_media::ffmpeg` 的私有 `PtsQueue` / `spawn_frame_reader`
//! （首帧归零、缺失时间戳外推、回绕续接、小幅回退钳制、`advance` 语义全部在其中），
//! 集成测试无法触达，需在 src 内联测试。
//!
//! 覆盖状态：
//! - `test_first_frame_starts_at_zero`：需内联
//! - `test_normal_progression_tracks_source_pts`：需内联
//! - `test_missing_timestamp_extrapolates`：需内联
//! - `test_loop_keeps_timeline_monotonic`：**部分**。分片续写由 `next_segment_number`
//!   覆盖（见 `ffmpeg_capture.rs`），此处在公开的 HLS 时间轴上验证偏移单调递增。
//! - `test_reconnect_keeps_timeline_monotonic`：**部分**（同上，追加分片不制造回退）。
//! - `test_small_backwards_jitter_is_clamped`：需内联
//! - `test_reset_starts_a_new_session`：**部分**。公开的 `vod::summarize` 用
//!   `#EXT-X-DISCONTINUITY` / program-date-time 跳变切分新会话，会话偏移必须递增。
//! - `test_interval_ignores_implausible_deltas`：需内联（回绕阈值判断在私有帧读取循环内）

use std::path::{Path, PathBuf};

use fg_media::vod::{segments_range, summarize};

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

fn write_playlist(dir: &Path, content: &str) {
    std::fs::write(dir.join("stream_rgb.m3u8"), content).expect("写播放列表失败");
}

#[test]
fn continuous_recording_offsets_are_monotonic() {
    let dir = TempDir::new("clock-continuous");
    // 循环/重连后分片号继续递增（10 → 11 → 12），时间轴上不能出现回退。
    write_playlist(
        dir.path(),
        "#EXTM3U\n#EXTINF:1.000,\nstream_rgb10.ts\n\
         #EXTINF:1.000,\nstream_rgb11.ts\n#EXTINF:1.000,\nstream_rgb12.ts\n",
    );

    let items = segments_range(dir.path(), "rgb", None, None, 0, None);
    let offsets: Vec<f64> = items
        .iter()
        .map(|item| {
            item["session_map"][0]["start_offset_sec"]
                .as_f64()
                .expect("分片必须带会话偏移")
        })
        .collect();
    assert_eq!(offsets, vec![0.0, 1.0, 2.0], "分片偏移必须逐段递增");

    let summary = summarize(dir.path(), "rgb", None);
    assert_eq!(summary["total_duration"].as_f64(), Some(3.0));
    assert_eq!(summary["session_count"].as_u64(), Some(1));
}

#[test]
fn discontinuity_starts_new_session_with_increasing_offset() {
    let dir = TempDir::new("clock-reset");
    // 断流重连：新会话从 2.0s 开始，绝对时间由 program-date-time 重新锚定。
    write_playlist(
        dir.path(),
        "#EXTM3U\n\
         #EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:00:00+08:00\n\
         #EXTINF:1.000,\nstream_rgb10.ts\n\
         #EXTINF:1.000,\nstream_rgb11.ts\n\
         #EXT-X-DISCONTINUITY\n\
         #EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:00:05+08:00\n\
         #EXTINF:1.000,\nstream_rgb12.ts\n",
    );

    let summary = summarize(dir.path(), "rgb", None);
    assert_eq!(summary["total_duration"].as_f64(), Some(3.0));
    assert_eq!(summary["session_count"].as_u64(), Some(2));
    assert_eq!(
        summary["first_session_start_time"].as_str(),
        Some("2026-01-01T00:00:00.000+08:00")
    );

    let sessions = summary["session_map"]
        .as_array()
        .expect("session_map 必须是数组");
    let offsets: Vec<f64> = sessions
        .iter()
        .map(|session| {
            session["start_offset_sec"]
                .as_f64()
                .expect("偏移必须是数字")
        })
        .collect();
    assert_eq!(offsets, vec![0.0, 2.0], "新会话不得回退时间轴");
}
