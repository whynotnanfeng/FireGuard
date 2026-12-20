//! HLS 播放列表处理：历史分段列表与“冻结帧”VOD 快照。
//!
//! 本模块已从 `fireguardd` 迁入 `fg-media`，只做文件解析，不接触任务状态。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::SystemTime;

use anyhow::Result;
use parking_lot::Mutex;
use serde_json::{json, Value};

#[derive(Debug, Clone)]
struct Segment {
    duration: f64,
    name: String,
    discontinuity: bool,
    abs_ms: Option<i64>,
}

#[derive(Clone)]
struct ParsedPlaylist {
    header: Vec<String>,
    segments: Vec<Segment>,
}

/// 按 m3u8 的 mtime 缓存解析结果。
///
/// 历史模式会反复请求分片列表；播放列表 12 小时保留时可达数万行，
/// 每次重新解析既费 CPU 又会产生大量临时字符串。
fn cached_playlist(path: &Path) -> Option<ParsedPlaylist> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, (SystemTime, ParsedPlaylist)>>> = OnceLock::new();
    let mtime = std::fs::metadata(path).ok()?.modified().ok()?;
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some((cached_at, parsed)) = cache.lock().get(path) {
        if *cached_at == mtime {
            return Some(parsed.clone());
        }
    }
    let content = std::fs::read_to_string(path).ok()?;
    let (header, segments) = parse_playlist(&content);
    let parsed = ParsedPlaylist { header, segments };
    let mut guard = cache.lock();
    if guard.len() > 128 {
        guard.clear();
    }
    guard.insert(path.to_path_buf(), (mtime, parsed.clone()));
    Some(parsed)
}

fn parse_playlist(content: &str) -> (Vec<String>, Vec<Segment>) {
    let mut header = Vec::new();
    let mut segments = Vec::new();
    let mut pending_duration: Option<f64> = None;
    let mut pending_discontinuity = false;
    let mut pending_abs_ms: Option<i64> = None;

    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if line == "#EXT-X-DISCONTINUITY" {
            pending_discontinuity = true;
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-PROGRAM-DATE-TIME:") {
            pending_abs_ms = parse_program_date_time(rest);
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXTINF:") {
            let value = rest.split(',').next().unwrap_or("0");
            pending_duration = value.parse::<f64>().ok();
            continue;
        }
        if line.starts_with('#') {
            // #EXTM3U 由调用方统一补一次；重复写入会让播放列表不合规。
            if pending_duration.is_none()
                && !line.starts_with("#EXT-X-ENDLIST")
                && line != "#EXTM3U"
            {
                header.push(line.to_string());
            }
            continue;
        }
        if line.ends_with(".ts") {
            segments.push(Segment {
                duration: pending_duration.take().unwrap_or(1.0),
                name: line.to_string(),
                discontinuity: pending_discontinuity,
                abs_ms: pending_abs_ms.take(),
            });
            pending_discontinuity = false;
        }
    }
    (header, segments)
}

/// 解析 `#EXT-X-PROGRAM-DATE-TIME` 的时间串。
///
/// FFmpeg 实际写出的是 `2026-12-15T12:57:30.430+0800`（偏移量没有冒号，不符合 RFC3339），
/// 只调 `parse_from_rfc3339` 会全部解析失败，导致分片 abs_ms 恒为 None、续存会话无法
/// 按时间隔离、历史回放也拿不到 PDT。这里先按 RFC3339 解析，失败再兼容无冒号偏移。
fn parse_program_date_time(raw: &str) -> Option<i64> {
    let raw = raw.trim();
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(raw) {
        return Some(dt.timestamp_millis());
    }
    chrono::DateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S%.f%z")
        .or_else(|_| chrono::DateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S%z"))
        .ok()
        .map(|dt| dt.timestamp_millis())
}

fn segment_json(dir: &Path, seg: &Segment, start: f64) -> Value {
    json!({
        "filename": seg.name,
        "url": format!("/storage/{}/{}", dir.file_name().and_then(|n| n.to_str()).unwrap_or_default(), seg.name),
        "duration": seg.duration,
        "first_session_start_time": Value::Null,
        "session_count": if seg.discontinuity { 1 } else { 0 },
        "session_map": [{ "index": 0, "start_offset_sec": start, "start_abs_time_ms": 0 }],
    })
}

/// 历史片段列表（测试/兼容用；线上默认走 `summarize` + `segments_range`）。
#[cfg(test)]
pub fn list_segments(dir: &Path, channel: &str) -> Vec<Value> {
    let playlist = dir.join(format!("stream_{channel}.m3u8"));
    let Some(parsed) = cached_playlist(&playlist) else {
        return Vec::new();
    };
    let mut offset = 0.0;
    let mut out = Vec::new();
    for seg in &parsed.segments {
        out.push(segment_json(dir, seg, offset));
        offset += seg.duration;
    }
    out
}

/// 历史摘要：只返回总时长、会话边界，不再下发全部数万个分片。
///
/// 前端时间轴只需要 `total_duration` / `session_map` / 首个绝对时间；
/// 具体分片交给 HLS 播放列表，避免历史很长的任务一次返回数 MB JSON。
pub fn summarize(dir: &Path, channel: &str, base_start_ms: Option<i64>) -> Value {
    let playlist = dir.join(format!("stream_{channel}.m3u8"));
    let Some(parsed) = cached_playlist(&playlist) else {
        return json!({
            "segments": [],
            "total": 0,
            "total_duration": 0.0,
            "first_session_start_time": Value::Null,
            "session_count": 0,
            "session_map": [],
        });
    };

    let mut offset = 0.0;
    let mut first_abs: Option<i64> = None;
    let mut sessions: Vec<Value> = Vec::new();
    let mut prev_end_abs: Option<i64> = None;
    for seg in &parsed.segments {
        let abs = seg
            .abs_ms
            .or_else(|| base_start_ms.map(|base| base + (offset * 1000.0) as i64));
        if first_abs.is_none() {
            first_abs = abs;
        }
        // 续存追加时 FFmpeg 不一定写入 #EXT-X-DISCONTINUITY；用 program-date-time
        // 的跳变识别新会话，保证前端 offset -> 绝对时间映射不串会话。
        let pdt_jump = match (abs, prev_end_abs) {
            (Some(current), Some(prev_end)) => {
                (current - prev_end).abs() > (seg.duration * 3000.0) as i64 + 2000
            }
            _ => false,
        };
        if sessions.is_empty() || seg.discontinuity || pdt_jump {
            sessions.push(json!({
                "index": sessions.len(),
                "start_offset_sec": offset,
                "start_abs_time_ms": abs.unwrap_or(0),
            }));
        }
        if let Some(current) = abs {
            prev_end_abs = Some(current + (seg.duration * 1000.0) as i64);
        }
        offset += seg.duration;
    }

    json!({
        "segments": [],
        "total": parsed.segments.len(),
        "total_duration": offset,
        "first_session_start_time": first_abs.map(fg_domain::time::ms_to_iso),
        "session_count": sessions.len(),
        "session_map": sessions,
    })
}

/// 按时间窗口/分页返回分片，供确实需要明细的调用方使用。
pub fn segments_range(
    dir: &Path,
    channel: &str,
    start_sec: Option<f64>,
    end_sec: Option<f64>,
    offset: usize,
    limit: Option<usize>,
) -> Vec<Value> {
    let playlist = dir.join(format!("stream_{channel}.m3u8"));
    let Some(parsed) = cached_playlist(&playlist) else {
        return Vec::new();
    };
    let mut cursor = 0.0;
    let mut skipped = 0usize;
    let mut out = Vec::new();
    for seg in &parsed.segments {
        let seg_start = cursor;
        let seg_end = cursor + seg.duration;
        cursor = seg_end;
        if let Some(start) = start_sec {
            if seg_end < start {
                continue;
            }
        }
        if let Some(end) = end_sec {
            if seg_start > end {
                break;
            }
        }
        if skipped < offset {
            skipped += 1;
            continue;
        }
        out.push(segment_json(dir, seg, seg_start));
        if let Some(max) = limit {
            if out.len() >= max {
                break;
            }
        }
    }
    out
}

/// 生成实时观看用的短窗口 m3u8。
///
/// 归档播放列表按保留时长（默认 12 小时）滚动，可能有数万条分片；hls.js 在直播
/// 模式下每个目标时长都会重载并解析整条列表，长时间运行后浏览器主线程会被
/// 拖垮，表现为画面卡死、切换模态迟钝。实时观看只关心直播边缘，这里只返回最近
/// `window_secs` 秒的分片，归档列表仍保留完整历史供回放使用。
///
/// 输出必须是 **live** 播放列表：不带 `#EXT-X-ENDLIST`，并带与窗口首片匹配的
/// `#EXT-X-MEDIA-SEQUENCE`，否则 hls.js 会把它当成点播从 0 开始播。
pub fn generate_live_window(dir: &Path, channel: &str, window_secs: f64) -> Result<String> {
    generate_live_window_since(dir, channel, window_secs, None)
}

/// 带“当前会话起点”过滤的实时窗口。
///
/// 续存任务在停止后保留上一轮录制的分片，重新执行时归档播放列表会追加在新分片后面。
/// 新一轮刚启动、首个新分片还没落盘前，若不按 `since_ms` 过滤，实时窗口会全是
/// 上一轮会话的旧分片，表现就是“继续任务后看到的是历史录像而不是实时画面”。
/// 因此实时观看只取 program-date-time 不早于当前会话起点的分片；新会话还没产出
/// 分片时返回错误，由前端按“播放列表尚未生成”继续重试。
pub fn generate_live_window_since(
    dir: &Path,
    channel: &str,
    window_secs: f64,
    since_ms: Option<i64>,
) -> Result<String> {
    let playlist = dir.join(format!("stream_{channel}.m3u8"));
    let parsed =
        cached_playlist(&playlist).ok_or_else(|| anyhow::anyhow!("播放列表不存在或不可读"))?;
    if parsed.segments.is_empty() {
        return Err(anyhow::anyhow!("播放列表尚未生成分片"));
    }

    // 归档列表里混有上一轮会话的分片：找到第一条属于当前会话的分片（按 PDT 判断）。
    // 完全没有任何 PDT 的旧文件无法区分会话，退回“整条列表都算当前会话”。
    let mut first_idx = 0usize;
    if let Some(since) = since_ms {
        let has_pdt = parsed.segments.iter().any(|seg| seg.abs_ms.is_some());
        if has_pdt {
            match parsed.segments.iter().position(|seg| {
                seg.abs_ms
                    .map(|abs| abs >= since.saturating_sub(250))
                    .unwrap_or(false)
            }) {
                Some(idx) => first_idx = idx,
                None => return Err(anyhow::anyhow!("当前会话尚未生成分片")),
            }
        }
    }

    let window = window_secs.max(1.0);
    let mut start_idx = parsed.segments.len() - 1;
    let mut total = 0.0;
    for (idx, seg) in parsed.segments.iter().enumerate().skip(first_idx).rev() {
        total += seg.duration;
        start_idx = idx;
        if total >= window {
            break;
        }
    }

    let dropped = start_idx as u64;
    let base_sequence = parsed
        .header
        .iter()
        .find_map(|line| line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:"))
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(0);

    let task_id = dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_string();

    let mut lines: Vec<String> = parsed
        .header
        .iter()
        .filter(|line| {
            !line.starts_with("#EXT-X-MEDIA-SEQUENCE") && !line.starts_with("#EXT-X-ENDLIST")
        })
        .cloned()
        .collect();
    lines.insert(0, "#EXTM3U".to_string());
    lines.insert(
        1,
        format!("#EXT-X-MEDIA-SEQUENCE:{}", base_sequence + dropped),
    );

    for seg in parsed.segments.iter().skip(start_idx) {
        if seg.discontinuity {
            lines.push("#EXT-X-DISCONTINUITY".to_string());
        }
        if let Some(abs_ms) = seg.abs_ms {
            let iso = fg_domain::time::ms_to_iso(abs_ms);
            if !iso.is_empty() {
                lines.push(format!("#EXT-X-PROGRAM-DATE-TIME:{iso}"));
            }
        }
        lines.push(format!("#EXTINF:{:.3},", seg.duration));
        lines.push(format!("/storage/{task_id}/{}", seg.name));
    }
    Ok(lines.join("\n"))
}

/// 生成截断到 `end_time` 秒的 m3u8，历史模式用它冻结播放进度。
///
/// 分片地址必须写绝对路径 `/storage/<task>/xxx.ts`：这个播放列表由
/// `/api/tasks/{id}/vod-stream` 提供，如果沿用相对文件名，浏览器会向
/// `/api/tasks/{id}/xxx.ts` 请求，直接 404，表现就是"历史视频数据不可用"。
///
/// `#EXT-X-PROGRAM-DATE-TIME` 必须逐段保留：历史回放要靠它把播放位置还原成
/// 绝对时间（事件面板 at_time、检测框匹配都依赖这条时间线）。丢掉它前端只能
/// 按会话起点推算，再叠加固定延迟补偿，回放时刻会整体偏移数秒。
pub fn generate_snapshot(dir: &Path, channel: &str, end_time: f64) -> Result<String> {
    let playlist = dir.join(format!("stream_{channel}.m3u8"));
    let parsed =
        cached_playlist(&playlist).ok_or_else(|| anyhow::anyhow!("播放列表不存在或不可读"))?;
    let header = parsed.header;
    let segments = parsed.segments;
    let task_id = dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_string();

    let mut lines: Vec<String> = header
        .into_iter()
        .filter(|l| !l.starts_with("#EXT-X-MEDIA-SEQUENCE"))
        .collect();
    lines.insert(0, "#EXTM3U".to_string());

    let mut total = 0.0;
    for seg in &segments {
        if total >= end_time && end_time > 0.0 {
            break;
        }
        if seg.discontinuity {
            lines.push("#EXT-X-DISCONTINUITY".to_string());
        }
        if let Some(abs_ms) = seg.abs_ms {
            let iso = fg_domain::time::ms_to_iso(abs_ms);
            if !iso.is_empty() {
                lines.push(format!("#EXT-X-PROGRAM-DATE-TIME:{iso}"));
            }
        }
        lines.push(format!("#EXTINF:{:.3},", seg.duration));
        lines.push(format!("/storage/{task_id}/{}", seg.name));
        total += seg.duration;
    }
    lines.push("#EXT-X-ENDLIST".to_string());
    Ok(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAYLIST: &str = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:10\n#EXTINF:1.000,\nstream_rgb10.ts\n#EXTINF:1.000,\nstream_rgb11.ts\n#EXTINF:1.000,\nstream_rgb12.ts\n";

    #[test]
    fn lists_segments_in_order() {
        let dir = std::env::temp_dir().join(format!("fg_vod_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("stream_rgb.m3u8"), PLAYLIST).unwrap();
        let segments = list_segments(&dir, "rgb");
        assert_eq!(segments.len(), 3);
        assert_eq!(segments[0]["filename"], "stream_rgb10.ts");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn summary_builds_session_map_from_program_date_time() {
        let dir = std::env::temp_dir().join(format!("fg_vod_sum_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let playlist = "#EXTM3U\n#EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:00:00+08:00\n#EXTINF:1.000,\na.ts\n#EXT-X-DISCONTINUITY\n#EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:01:00+08:00\n#EXTINF:1.000,\nb.ts\n";
        std::fs::write(dir.join("stream_rgb.m3u8"), playlist).unwrap();
        let summary = summarize(&dir, "rgb", None);
        assert_eq!(summary["session_count"], 2);
        assert_eq!(summary["total_duration"], 2.0);
        let map = summary["session_map"].as_array().unwrap();
        assert_eq!(map[1]["start_offset_sec"], 1.0);
        assert!(map[1]["start_abs_time_ms"].as_i64().unwrap() > 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn live_window_keeps_only_recent_segments_and_stays_live() {
        let dir = std::env::temp_dir().join(format!("fg_vod_live_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let playlist = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:10\n#EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:00:00+08:00\n#EXTINF:1.000,\nstream_annotated10.ts\n#EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:00:01+08:00\n#EXTINF:1.000,\nstream_annotated11.ts\n#EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:00:02+08:00\n#EXTINF:1.000,\nstream_annotated12.ts\n#EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:00:03+08:00\n#EXTINF:1.000,\nstream_annotated13.ts\n";
        std::fs::write(dir.join("stream_annotated.m3u8"), playlist).unwrap();

        let live = generate_live_window(&dir, "annotated", 1.5).expect("生成窗口");
        assert!(live.starts_with("#EXTM3U"));
        assert!(!live.contains("#EXT-X-ENDLIST"), "实时列表不能带 ENDLIST");
        assert!(
            live.contains("#EXT-X-MEDIA-SEQUENCE:12"),
            "序列号要跟窗口首片对齐: {live}"
        );
        assert!(!live.contains("stream_annotated10.ts"));
        assert!(!live.contains("stream_annotated11.ts"));
        assert!(live.contains("stream_annotated12.ts"));
        assert!(live.contains("stream_annotated13.ts"));
        let task = dir.file_name().unwrap().to_str().unwrap();
        assert!(live.contains(&format!("/storage/{task}/stream_annotated12.ts")));
        assert_eq!(live.matches("#EXT-X-PROGRAM-DATE-TIME:").count(), 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn live_window_skips_previous_session_segments_on_resume() {
        let dir = std::env::temp_dir().join(format!("fg_vod_resume_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // 上一轮会话（00:00:00~00:00:02）后间隔 10 秒追加了新一轮会话（00:00:12 起）。
        let playlist = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:0\n\
#EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:00:00.430+0800\n#EXTINF:1.000,\nstream_annotated0.ts\n\
#EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:00:01.430+0800\n#EXTINF:1.000,\nstream_annotated1.ts\n\
#EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:00:02.430+0800\n#EXTINF:1.000,\nstream_annotated2.ts\n\
#EXT-X-DISCONTINUITY\n#EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:00:12.430+0800\n#EXTINF:1.000,\nstream_annotated3.ts\n\
#EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:00:13.430+0800\n#EXTINF:1.000,\nstream_annotated4.ts\n";
        std::fs::write(dir.join("stream_annotated.m3u8"), playlist).unwrap();
        let since = parse_program_date_time("2026-01-01T00:00:12.430+0800").expect("解析会话起点");
        let live = generate_live_window_since(&dir, "annotated", 120.0, Some(since))
            .expect("当前会话分片应可返回");
        assert!(live.contains("stream_annotated3.ts"));
        assert!(live.contains("stream_annotated4.ts"));
        assert!(
            !live.contains("stream_annotated2.ts"),
            "上一轮会话的分片不能出现在实时窗口: {live}"
        );
        assert!(
            live.contains("#EXT-X-MEDIA-SEQUENCE:3"),
            "序列号应与窗口首片对齐: {live}"
        );
        // 新一轮首个分片还没写出时返回错误，前端继续重试而不是回放旧录像。
        let future = since + 30_000;
        assert!(generate_live_window_since(&dir, "annotated", 120.0, Some(future)).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn live_window_rejects_playlist_without_segments() {
        let dir = std::env::temp_dir().join(format!("fg_vod_live_empty_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("stream_annotated.m3u8"), "#EXTM3U\n").unwrap();
        assert!(generate_live_window(&dir, "annotated", 60.0).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn snapshot_truncates_and_closes_playlist() {
        let dir = std::env::temp_dir().join(format!("fg_vod_snap_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("stream_rgb.m3u8"), PLAYLIST).unwrap();
        let snapshot = generate_snapshot(&dir, "rgb", 1.5).unwrap();
        assert!(snapshot.starts_with("#EXTM3U"));
        assert_eq!(snapshot.matches("#EXTM3U").count(), 1);
        assert!(snapshot.ends_with("#EXT-X-ENDLIST"));
        assert!(snapshot.contains("stream_rgb10.ts"));
        assert!(!snapshot.contains("stream_rgb12.ts"));
        // 分片必须是绝对路径，否则从 /api/tasks/{id}/vod-stream 加载时会 404。
        let task = dir.file_name().unwrap().to_str().unwrap();
        assert!(snapshot.contains(&format!("/storage/{task}/stream_rgb10.ts")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn snapshot_keeps_program_date_time_per_segment() {
        let dir = std::env::temp_dir().join(format!("fg_vod_pdt_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let playlist = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:00:00+08:00\n#EXTINF:1.000,\nstream_annotated0.ts\n#EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:00:01+08:00\n#EXTINF:1.000,\nstream_annotated1.ts\n";
        std::fs::write(dir.join("stream_annotated.m3u8"), playlist).unwrap();

        let snapshot = generate_snapshot(&dir, "annotated", 0.0).unwrap();
        assert_eq!(
            snapshot.matches("#EXT-X-PROGRAM-DATE-TIME:").count(),
            2,
            "每个分片都要带绝对时间，否则历史回放只能靠会话起点推算"
        );
        // 生成的 PDT 必须能被同一解析器读回（前端与 summarize 都走它）。
        let (_, segments) = parse_playlist(&snapshot);
        assert_eq!(segments.len(), 2);
        assert!(segments.iter().all(|seg| seg.abs_ms.is_some()));

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
