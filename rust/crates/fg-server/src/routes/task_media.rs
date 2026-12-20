//! 任务媒体查询与下载：历史视频、VOD 播放列表、回放日志、结果打包。

use std::path::PathBuf;

use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_util::stream::{self, BoxStream};
use futures_util::StreamExt;
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio_util::io::ReaderStream;

use crate::audit;
use crate::auth::AuthUser;
use crate::error::{ApiError, ApiResult};
use fg_app::state::{AppState, BlobKind};
use fg_domain::time::{ms_to_iso, now_epoch_ms, parse_epoch_ms};
use fg_store::models::EventRow;
use fg_store::repo::{EventQuery, RecordQuery, RecordRepository};

use super::tasks::{load_task, record_abs_ms, record_iso, sanitize_filename};

pub async fn result(
    State(state): State<AppState>,
    AuthUser { user }: AuthUser,
    Path(task_id): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let row = load_task(&state, &task_id, &user.id).await?;
    if row.task_type == "stream" {
        if row.status != "running" {
            return Err(ApiError::bad_request("Stream task is not running"));
        }
        let host = headers
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("localhost:8000");
        return Ok(Json(json!({
            "type": "stream",
            "websocket_url": format!("ws://{host}/ws/stream/{task_id}"),
        }))
        .into_response());
    }
    if row.status != "completed" {
        return Err(ApiError::bad_request("Task is not completed yet"));
    }
    let result_row = RecordRepository::from_database(state.pool.clone())
        .result_detections(&task_id)
        .await?;
    let Some((_, detections)) = result_row else {
        return Err(ApiError::not_found("Result not found"));
    };

    let result_dir = state.cfg.results_dir.join(&user.id).join(&task_id);
    let mut filenames: Vec<String> = Vec::new();
    let mut ir_filenames: Vec<String> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&result_dir) {
        for entry in entries.filter_map(|e| e.ok()) {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with("annotated_") {
                filenames.push(name);
            } else if name.starts_with("ir_annotated_") {
                ir_filenames.push(name);
            }
        }
    }
    filenames.sort();
    ir_filenames.sort();
    // 媒体 URL 统一由 BlobBackend 生成：local 返回 /results 路径，S3 返回预签名直连 URL。
    // 结果媒体由顶层 /results 提供（在 JSON 压缩层之外），避免对图片/视频再做无意义压缩。
    let mut urls: Vec<String> = Vec::with_capacity(filenames.len());
    for f in &filenames {
        urls.push(
            state
                .blob()
                .url_for(BlobKind::Results, &user.id, &task_id, f)
                .await,
        );
    }
    let mut ir_urls: Vec<String> = Vec::with_capacity(ir_filenames.len());
    for f in &ir_filenames {
        ir_urls.push(
            state
                .blob()
                .url_for(BlobKind::Results, &user.id, &task_id, f)
                .await,
        );
    }

    let base_json = json!({
        "type": row.task_type,
        "url": urls.first().cloned().unwrap_or_default(),
        "urls": urls,
        "ir_urls": ir_urls,
        "filenames": filenames,
        "ir_filenames": ir_filenames,
    });

    // 旧格式把整个 {filename: [...]} 存在 DB 单行；新格式只存索引，帧数据在
    // 结果目录的 sidecar JSON 里。响应结构对前端保持不变。
    match parse_detections_payload(&detections) {
        DetectionsPayload::Legacy(value) => {
            let mut body = base_json;
            body["detections"] = value;
            Ok(Json(body).into_response())
        }
        DetectionsPayload::Indexed(entries) => {
            Ok(indexed_detections_response(base_json, entries, &result_dir).await)
        }
    }
}

/// 新结果索引中的一条：`name` 是源文件名（前端按它取检测框），`file` 是同目录的 sidecar。
#[derive(Debug, PartialEq, Eq)]
struct IndexEntry {
    name: String,
    file: String,
}

enum DetectionsPayload {
    Legacy(Value),
    Indexed(Vec<IndexEntry>),
}

/// 索引里的文件名只允许是纯文件名，防止借 DB 注入读到目录外文件。
fn is_safe_sidecar_name(file: &str) -> bool {
    !file.is_empty()
        && !file.contains('/')
        && !file.contains('\\')
        && !file.contains("..")
        && file != "."
}

fn parse_detections_payload(raw: &str) -> DetectionsPayload {
    let value: Value = match serde_json::from_str(raw) {
        Ok(value) => value,
        Err(_) => return DetectionsPayload::Legacy(json!([])),
    };
    if value.get("format").and_then(Value::as_str) != Some("detections-files-v1") {
        return DetectionsPayload::Legacy(value);
    }
    let entries = value
        .get("files")
        .and_then(Value::as_array)
        .map(|files| {
            files
                .iter()
                .filter_map(|item| {
                    let name = item.get("name").and_then(Value::as_str)?;
                    let file = item.get("file").and_then(Value::as_str)?;
                    is_safe_sidecar_name(file).then(|| IndexEntry {
                        name: name.to_string(),
                        file: file.to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    DetectionsPayload::Indexed(entries)
}

/// 按索引把 sidecar 文件拼成与原响应一致的 `detections` 对象。
/// 用流式 Body 逐块发送，长视频不会把所有帧一次性读进内存。
async fn indexed_detections_response(
    base: Value,
    entries: Vec<IndexEntry>,
    result_dir: &std::path::Path,
) -> Response {
    type ByteStream = BoxStream<'static, Result<Bytes, std::io::Error>>;
    let mut parts: Vec<ByteStream> = Vec::new();

    let mut prefix = serde_json::to_string(&base).unwrap_or_else(|_| "{}".to_string());
    if prefix.ends_with('}') {
        prefix.pop();
    }
    prefix.push_str(",\"detections\":{");
    parts.push(stream::once(async move { Ok::<_, std::io::Error>(Bytes::from(prefix)) }).boxed());

    let mut first = true;
    for entry in entries {
        let mut key = String::new();
        if !first {
            key.push(',');
        }
        first = false;
        key.push_str(
            &serde_json::to_string(&entry.name).unwrap_or_else(|_| "\"unknown\"".to_string()),
        );
        key.push(':');
        parts.push(stream::once(async move { Ok::<_, std::io::Error>(Bytes::from(key)) }).boxed());
        match tokio::fs::File::open(result_dir.join(&entry.file)).await {
            Ok(file) => parts.push(ReaderStream::new(file).boxed()),
            Err(err) => {
                tracing::warn!("[Result] 结果分片缺失 {}: {err}", entry.file);
                parts.push(
                    stream::once(async { Ok::<_, std::io::Error>(Bytes::from_static(b"[]")) })
                        .boxed(),
                );
            }
        }
    }
    parts.push(stream::once(async { Ok::<_, std::io::Error>(Bytes::from_static(b"}}")) }).boxed());

    Body::from_stream(stream::iter(parts).flatten()).into_response()
}

#[derive(Deserialize)]
pub struct DetectionsQuery {
    pub start_time: f64,
    pub end_time: f64,
}

pub async fn detections(
    State(state): State<AppState>,
    AuthUser { user }: AuthUser,
    Path(task_id): Path<String>,
    Query(q): Query<DetectionsQuery>,
) -> ApiResult<Json<Value>> {
    load_task(&state, &task_id, &user.id).await?;
    let start = q.start_time as i64;
    let end = q.end_time as i64;
    let rows = RecordRepository::from_database(state.pool.clone())
        .records_between(&task_id, start, end)
        .await?;

    let mut grouped: std::collections::BTreeMap<i64, Vec<Value>> =
        std::collections::BTreeMap::new();
    for r in rows {
        let box_data: Vec<i64> = serde_json::from_str(&r.bbox).unwrap_or_default();
        if box_data.len() < 4 {
            continue;
        }
        let ts = record_abs_ms(&r);
        grouped.entry(ts).or_default().push(json!({
            "x": box_data[0],
            "y": box_data[1],
            "w": box_data[2] - box_data[0],
            "h": box_data[3] - box_data[1],
            "conf": r.confidence,
            "label": r.class_name,
        }));
    }
    let out: Vec<Value> = grouped
        .into_iter()
        .map(|(ts, boxes)| json!({ "timestamp": ts, "timestamp_ms": ts, "boxes": boxes }))
        .collect();
    Ok(Json(json!(out)))
}

#[derive(Deserialize)]
pub struct RecordsQuery {
    #[serde(default)]
    pub skip: Option<i64>,
    #[serde(default)]
    pub limit: Option<i64>,
    pub order: Option<String>,
    pub start_time: Option<String>,
    pub end_time: Option<String>,
}

pub async fn detection_records(
    State(state): State<AppState>,
    AuthUser { user }: AuthUser,
    Path(task_id): Path<String>,
    Query(q): Query<RecordsQuery>,
) -> ApiResult<Json<Value>> {
    load_task(&state, &task_id, &user.id).await?;
    let rows = RecordRepository::from_database(state.pool.clone())
        .records_page(
            &task_id,
            &RecordQuery {
                start_time: q.start_time.as_deref().and_then(parse_epoch_ms),
                end_time: q.end_time.as_deref().and_then(parse_epoch_ms),
                order_asc: q.order.as_deref() == Some("asc"),
                limit: q.limit.unwrap_or(500).clamp(1, 5000),
                skip: q.skip.unwrap_or(0).max(0),
            },
        )
        .await?;

    let records: Vec<Value> = rows
        .iter()
        .map(|r| {
            json!({
                "id": r.id,
                "class_name": r.class_name,
                "confidence": r.confidence,
                "box": serde_json::from_str::<Value>(&r.bbox).unwrap_or(json!([])),
                "detected_at": record_iso(r),
                "timestamp_ms": record_abs_ms(r),
                "media_pts_ms": r.media_pts_ms,
                "model_id": r.model_id,
                "model_version": r.model_version,
                "modality": r.modality,
                "backend": r.backend,
                "output_kind": r.output_kind,
            })
        })
        .collect();
    Ok(Json(json!({ "records": records })))
}

#[derive(Deserialize)]
pub struct EventsQuery {
    #[serde(default)]
    pub skip: Option<i64>,
    #[serde(default)]
    pub limit: Option<i64>,
    pub event_type: Option<String>,
    pub class_name: Option<String>,
    pub order: Option<String>,
    /// 历史回放时刻（Unix 毫秒）。给出时按该时刻还原目标状态，
    /// 而不是返回本次运行结束后的最终状态。
    pub at_time: Option<i64>,
}

/// 事件接口的 at_time 已是 UTC 毫秒；非正数视为未指定。
fn event_at_time(at_time: Option<i64>) -> Option<i64> {
    at_time.filter(|ms| *ms > 0)
}

fn event_to_json(e: &EventRow) -> Value {
    json!({
        "id": e.id,
        "track_id": e.track_id,
        "event_type": e.event_type,
        "class_name": e.class_name,
        "confidence": e.confidence,
        "box": serde_json::from_str::<Value>(&e.bbox).unwrap_or(json!([])),
        "entered_at": if e.entered_at > 0 { ms_to_iso(e.entered_at) } else { String::new() },
        "left_at": e.left_at.filter(|ms| *ms > 0).map(ms_to_iso),
        "duration_ms": e.duration_ms,
        "max_confidence": e.max_confidence,
        "avg_confidence": e.avg_confidence,
        "update_count": e.update_count,
        "model_id": e.model_id,
        "model_version": e.model_version,
        "modality": e.modality,
        "backend": e.backend,
        "output_kind": e.output_kind,
        "models": e.models,
    })
}

pub async fn detection_events(
    State(state): State<AppState>,
    AuthUser { user }: AuthUser,
    Path(task_id): Path<String>,
    Query(q): Query<EventsQuery>,
) -> ApiResult<Json<Value>> {
    load_task(&state, &task_id, &user.id).await?;
    let at_time = event_at_time(q.at_time);
    let (total, rows) = RecordRepository::from_database(state.pool.clone())
        .events_page(
            &task_id,
            &EventQuery {
                event_type: q.event_type.as_deref(),
                class_name: q.class_name.as_deref(),
                at_time,
                order_asc: q.order.as_deref() == Some("asc"),
                limit: q.limit.unwrap_or(200).clamp(1, 2000),
                skip: q.skip.unwrap_or(0).max(0),
            },
        )
        .await?;

    Ok(Json(json!({
        "events": rows.iter().map(event_to_json).collect::<Vec<_>>(),
        "total": total,
        "at_time": q.at_time.filter(|ms| *ms > 0),
    })))
}

#[derive(Deserialize)]
pub struct EventsSummaryQuery {
    pub at_time: Option<i64>,
}

pub async fn detection_events_summary(
    State(state): State<AppState>,
    AuthUser { user }: AuthUser,
    Path(task_id): Path<String>,
    Query(q): Query<EventsSummaryQuery>,
) -> ApiResult<Json<Value>> {
    load_task(&state, &task_id, &user.id).await?;
    let at_time = event_at_time(q.at_time);
    let (rows, total_targets, active_targets) = RecordRepository::from_database(state.pool.clone())
        .events_summary(&task_id, at_time)
        .await?;

    let class_stats: serde_json::Map<String, Value> = rows
        .into_iter()
        .map(|(name, count, duration, conf)| {
            let c = count.max(1) as f64;
            (
                name,
                json!({
                    "count": count,
                    "avg_duration_ms": duration as f64 / c,
                    "avg_confidence": conf / c,
                }),
            )
        })
        .collect();

    Ok(Json(json!({
        "total_targets": total_targets,
        "active_targets": active_targets,
        "completed_targets": (total_targets - active_targets).max(0),
        "class_stats": class_stats,
    })))
}

#[derive(Deserialize)]
pub struct VideosQuery {
    #[serde(default)]
    pub start_sec: Option<f64>,
    #[serde(default)]
    pub end_sec: Option<f64>,
    #[serde(default)]
    pub offset: Option<usize>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub include_segments: Option<bool>,
    /// 汇总哪个通道；缺省按烧框证据流（`annotated`）。
    /// 双光任务切到 IR 时必须按 `ir_annotated` 汇总，否则时长与会话映射都是 RGB 的。
    #[serde(default)]
    pub channel: Option<String>,
}

pub async fn videos(
    State(state): State<AppState>,
    AuthUser { user }: AuthUser,
    Path(task_id): Path<String>,
    Query(q): Query<VideosQuery>,
) -> ApiResult<Json<Value>> {
    let row = load_task(&state, &task_id, &user.id).await?;
    let channel = q.channel.clone().unwrap_or_else(default_channel);
    if !VOD_CHANNELS.contains(&channel.as_str()) {
        return Err(ApiError::bad_request(format!(
            "不支持的 channel 参数: {channel}（允许 rgb/ir/annotated/ir_annotated）"
        )));
    }
    let dir = state.cfg.video_storage_dir.join(&task_id);
    let base_ms = row.first_session_start_time.or(row.session_start_time);
    let mut out = fg_media::vod::summarize(&dir, &channel, base_ms);
    // 默认只给摘要；需要明细时再按时间窗口/分页取，避免一次返回数万条。
    let want_segments = q.include_segments.unwrap_or(false)
        || q.limit.is_some()
        || q.start_sec.is_some()
        || q.end_sec.is_some();
    if want_segments {
        let segments = fg_media::vod::segments_range(
            &dir,
            &channel,
            q.start_sec,
            q.end_sec,
            q.offset.unwrap_or(0),
            q.limit.map(|v| v.clamp(1, 20_000)),
        );
        out["segments"] = serde_json::to_value(segments).unwrap_or(json!([]));
    }

    // 分片 URL 统一由 BlobBackend 生成：local 与旧路径一致，S3 返回预签名直连地址。
    if let Some(segments) = out.get_mut("segments").and_then(Value::as_array_mut) {
        for seg in segments.iter_mut() {
            if let Some(name) = seg
                .get("filename")
                .and_then(Value::as_str)
                .map(str::to_string)
            {
                let url = state
                    .blob()
                    .url_for(BlobKind::Storage, &user.id, &task_id, &name)
                    .await;
                if let Some(obj) = seg.as_object_mut() {
                    obj.insert("url".to_string(), Value::String(url));
                }
            }
        }
    }
    Ok(Json(out))
}

#[derive(Deserialize)]
pub struct VodQuery {
    #[serde(default = "default_channel")]
    pub channel: String,
    pub end_time: f64,
}

fn default_channel() -> String {
    "rgb".to_string()
}

/// 只允许已知的标注/原始通道。`channel` 会拼进 `stream_{channel}.m3u8`，
/// 不限定枚举就能用 `../` 读取任意文件（P-A03）。
const VOD_CHANNELS: [&str; 4] = ["rgb", "ir", "annotated", "ir_annotated"];

pub async fn vod_stream(
    State(state): State<AppState>,
    Path(task_id): Path<String>,
    Query(q): Query<VodQuery>,
) -> ApiResult<Response> {
    if !VOD_CHANNELS.contains(&q.channel.as_str()) {
        return Err(ApiError::bad_request(format!(
            "不支持的 channel 参数: {}（允许 rgb/ir/annotated/ir_annotated）",
            q.channel
        )));
    }
    let dir = state.cfg.video_storage_dir.join(&task_id);
    let content = fg_media::vod::generate_snapshot(&dir, &q.channel, q.end_time)?;
    Ok((
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
        content,
    )
        .into_response())
}

#[derive(Deserialize)]
pub struct LiveWindowQuery {
    #[serde(default = "default_channel")]
    pub channel: String,
    /// 窗口长度（秒）；默认 120，限制在 10–600 秒。
    #[serde(default)]
    pub window: Option<f64>,
}

/// 实时观看播放列表：只返回最近窗口内的分片。
///
/// 归档 `stream_*.m3u8` 按保留时长滚动（最长可达数万条），直播模式下 hls.js
/// 每秒重载整条列表会拖垮前端。实时观看改用这个短窗口接口，历史回放仍走
/// `/videos` 汇总 + `/vod-stream` 快照。
pub async fn live_stream(
    State(state): State<AppState>,
    AuthUser { user }: AuthUser,
    Path(task_id): Path<String>,
    Query(q): Query<LiveWindowQuery>,
) -> ApiResult<Response> {
    let row = load_task(&state, &task_id, &user.id).await?;
    if !VOD_CHANNELS.contains(&q.channel.as_str()) {
        return Err(ApiError::bad_request(format!(
            "不支持的 channel 参数: {}（允许 rgb/ir/annotated/ir_annotated）",
            q.channel
        )));
    }
    let dir = state.cfg.video_storage_dir.join(&task_id);
    let window = q.window.unwrap_or(120.0).clamp(10.0, 600.0);
    // 续存任务只取当前会话产生的分片：否则新一轮刚启动、首片未落盘时会回放上一轮的录像。
    let since_ms = row.session_start_time;
    // 尚未写出首个分片时返回 404，前端 hls.js 按清单 404 的重试策略等待。
    let content = fg_media::vod::generate_live_window_since(&dir, &q.channel, window, since_ms)
        .map_err(|_| ApiError::not_found("播放列表尚未生成"))?;
    Ok((
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
        content,
    )
        .into_response())
}

pub async fn playback_log(
    State(state): State<AppState>,
    AuthUser { user }: AuthUser,
    Path(task_id): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let path = state.cfg.logs_dir.join("playback.log");
    let entry = json!({
        "time": ms_to_iso(now_epoch_ms()),
        "task_id": task_id,
        "user_id": user.id,
        "event_type": body.get("event_type").cloned().unwrap_or(Value::Null),
        "client_timestamp": body.get("timestamp").cloned().unwrap_or(Value::Null),
        "details": body.get("details").cloned().unwrap_or(Value::Null),
    });
    use std::io::Write;
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(file, "{entry}");
    }
    Ok(Json(json!({ "status": "ok" })))
}

/// 临时 zip 的清理守卫：流结束、客户端断开或构建失败时都会触发。
///
/// Windows 上文件句柄关闭是异步的，删除可能短暂失败，因此带重试；
/// 清理在独立线程执行，不阻塞响应流的 drop。
struct TempZipGuard(PathBuf);

impl Drop for TempZipGuard {
    fn drop(&mut self) {
        let path = self.0.clone();
        std::thread::spawn(move || {
            for _ in 0..50 {
                match std::fs::remove_file(&path) {
                    Ok(()) => return,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => return,
                    Err(_) => std::thread::sleep(std::time::Duration::from_millis(20)),
                }
            }
            tracing::warn!("[Download] 临时文件清理失败: {}", path.display());
        });
    }
}

/// 把目录内所有文件打包成 zip（含下载前生成的 evidence_manifest.json）。
///
/// 逐文件流式拷贝，避免把图片/视频整包读入内存。
fn build_zip(source_dir: &std::path::Path, zip_path: &std::path::Path) -> std::io::Result<()> {
    let file = std::fs::File::create(zip_path)?;
    let mut zip = zip::ZipWriter::new(file);
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    for entry in std::fs::read_dir(source_dir)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        zip.start_file(name, options)
            .map_err(|err| std::io::Error::other(format!("打包失败: {err}")))?;
        let mut src = std::fs::File::open(&path)?;
        std::io::copy(&mut src, &mut zip)?;
    }
    zip.finish()
        .map_err(|err| std::io::Error::other(format!("打包失败: {err}")))?;
    Ok(())
}

/// 生成 Content-Disposition。
///
/// HTTP 头只允许可见 ASCII：任务名含中文时直接写入会让响应构造失败（500），
/// 因此 ASCII 回退名 + RFC 5987 的 `filename*` 各带一份。
fn content_disposition(task_name: &str, suffix: &str) -> String {
    let safe_name = sanitize_filename(task_name);
    let ascii_name: String = safe_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ' ') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let encoded = utf8_percent_encode(&safe_name, NON_ALPHANUMERIC).to_string();
    format!("attachment; filename=\"{ascii_name}_{suffix}\"; filename*=UTF-8''{encoded}_{suffix}")
}

pub async fn download(
    State(state): State<AppState>,
    auth: AuthUser,
    headers: HeaderMap,
    Path(task_id): Path<String>,
) -> ApiResult<Response> {
    let row = load_task(&state, &task_id, &auth.user.id).await?;

    // 流任务的证据在 video_storage（已停止后才能导出）；文件任务在 results。
    let (source_dir, manifest) = if row.task_type == "stream" {
        if matches!(row.status.as_str(), "running" | "initializing") {
            return Err(ApiError::bad_request("流任务运行中，请先停止后再导出证据"));
        }
        let dir = state.cfg.video_storage_dir.join(&task_id);
        if !dir.is_dir() {
            return Err(ApiError::not_found("Evidence directory not found"));
        }
        let manifest =
            fg_app::engine::write_stream_evidence_manifest(&dir, &task_id, &row.session_id)
                .map_err(|err| {
                    tracing::warn!("[Download] task={task_id} 生成证据清单失败: {err:#}");
                    ApiError::internal("生成证据清单失败")
                })?;
        (dir, manifest)
    } else {
        if row.status != "completed" {
            return Err(ApiError::bad_request("Task not completed"));
        }
        let dir = state.cfg.results_dir.join(&auth.user.id).join(&task_id);
        if !dir.is_dir() {
            return Err(ApiError::not_found("Results directory not found"));
        }
        let manifest =
            fg_app::engine::write_file_evidence_manifest(&dir, &task_id, &row.session_id).map_err(
                |err| {
                    tracing::warn!("[Download] task={task_id} 生成结果清单失败: {err:#}");
                    ApiError::internal("生成证据清单失败")
                },
            )?;
        (dir, manifest)
    };

    // 导出前逐段校验摘要与链根；任何缺失/篡改都必须中止导出并留审计。
    if let Err(err) = fg_media::evidence::verify_manifest(&manifest, |file| source_dir.join(file)) {
        tracing::error!("[Download] task={task_id} 证据校验失败: {err}");
        audit::record(
            &state,
            Some(&auth),
            "task.export",
            &format!("task:{task_id}"),
            &format!("verify failed: {err}"),
            &audit::client_ip(&headers),
            "failed",
        )
        .await;
        return Err(ApiError::internal("证据清单校验失败，导出已中止"));
    }

    // 唯一临时名：并发下载同一任务时不会互相覆盖/删除。
    let zip_path =
        std::env::temp_dir().join(format!("fireguard_{task_id}_{}.zip", uuid::Uuid::new_v4()));
    let build_path = zip_path.clone();
    let build_dir = source_dir.clone();
    let built = tokio::task::spawn_blocking(move || build_zip(&build_dir, &build_path)).await;

    match built {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            tracing::warn!("[Download] task={task_id} 打包失败: {err}");
            let _ = std::fs::remove_file(&zip_path);
            return Err(ApiError::internal(format!("打包失败: {err}")));
        }
        Err(err) => {
            tracing::warn!("[Download] task={task_id} 打包任务异常: {err}");
            let _ = std::fs::remove_file(&zip_path);
            return Err(ApiError::internal(format!("打包任务异常: {err}")));
        }
    }

    let file = tokio::fs::File::open(&zip_path).await?;
    // 守卫随流状态一起存活：正常结束、客户端断开都会删除临时文件。
    let guarded = stream::unfold(
        (ReaderStream::new(file), TempZipGuard(zip_path)),
        |(mut stream, guard)| async move { stream.next().await.map(|item| (item, (stream, guard))) },
    );

    // 审计 detail 带链根/段数/总字节，便于事后追溯导出的到底是哪一版证据。
    let audit_detail = format!(
        "download results: {}",
        serde_json::to_string(&fg_media::evidence::export_audit_payload(&manifest))
            .unwrap_or_default()
    );
    audit::record(
        &state,
        Some(&auth),
        "task.export",
        &format!("task:{task_id}"),
        &audit_detail,
        &audit::client_ip(&headers),
        "success",
    )
    .await;

    let disposition = content_disposition(&row.name, "results.zip");
    Ok((
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                "application/x-zip-compressed".to_string(),
            ),
            (header::CONTENT_DISPOSITION, disposition),
        ],
        Body::from_stream(guarded),
    )
        .into_response())
}

/// `GET /api/tasks/{task_id}/alert-snapshots/{file}`：告警证据截图（带检测框的现场帧）。
///
/// 仅允许访问本任务可见的用户；文件名白名单校验，防止路径穿越。
pub async fn alert_snapshot(
    State(state): State<AppState>,
    AuthUser { user }: AuthUser,
    Path((task_id, file)): Path<(String, String)>,
) -> ApiResult<Response> {
    let _ = load_task(&state, &task_id, &user.id).await?;
    let safe = !file.is_empty()
        && file.len() <= 160
        && file.ends_with(".jpg")
        && file
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        && !file.contains("..");
    if !safe {
        return Err(ApiError::bad_request("非法截图文件名"));
    }
    let path = state
        .cfg
        .video_storage_dir
        .join(&task_id)
        .join("alert_snapshots")
        .join(&file);
    let bytes = tokio::fs::read(&path)
        .await
        .map_err(|_| ApiError::not_found("证据截图不存在或已被清理"))?;
    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "image/jpeg"),
            (header::CACHE_CONTROL, "private, max-age=300"),
        ],
        bytes,
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_legacy_detections_object() {
        let legacy = r#"{"annotated_a.jpg": [{"x":1}], "annotated_b.jpg": []}"#;
        match parse_detections_payload(legacy) {
            DetectionsPayload::Legacy(value) => {
                assert_eq!(value["annotated_a.jpg"][0]["x"], 1);
            }
            DetectionsPayload::Indexed(_) => panic!("旧格式不应识别为索引"),
        }
    }

    #[test]
    fn parses_indexed_detections_and_skips_unsafe_names() {
        let raw = r#"{"format":"detections-files-v1","files":[
            {"name":"a.jpg","file":"detections_a.jpg.json"},
            {"name":"b.jpg","file":"../escape.json"},
            {"name":"c.jpg","file":"sub/dir.json"}
        ]}"#;
        match parse_detections_payload(raw) {
            DetectionsPayload::Indexed(entries) => {
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0].name, "a.jpg");
                assert_eq!(entries[0].file, "detections_a.jpg.json");
            }
            DetectionsPayload::Legacy(_) => panic!("索引格式不应回退为旧格式"),
        }
    }

    #[test]
    fn indexed_format_without_files_yields_empty_index() {
        let raw = r#"{"format":"detections-files-v1"}"#;
        match parse_detections_payload(raw) {
            DetectionsPayload::Indexed(entries) => assert!(entries.is_empty()),
            DetectionsPayload::Legacy(_) => panic!("format 命中时应按索引处理"),
        }
    }

    #[test]
    fn rejects_path_traversal_sidecar_names() {
        assert!(is_safe_sidecar_name("detections_a.jpg.json"));
        assert!(!is_safe_sidecar_name("../a.json"));
        assert!(!is_safe_sidecar_name("sub/a.json"));
        assert!(!is_safe_sidecar_name(".."));
        assert!(!is_safe_sidecar_name(""));
    }

    #[test]
    fn only_known_vod_channels_are_accepted() {
        assert!(VOD_CHANNELS.contains(&"annotated"));
        assert!(VOD_CHANNELS.contains(&"ir_annotated"));
        assert!(!VOD_CHANNELS.contains(&"../secret"));
        assert!(!VOD_CHANNELS.contains(&"stream_rgb"));
    }

    #[test]
    fn evidence_zip_contains_manifest_and_segments() {
        let dir = tempfile::tempdir().expect("临时目录");
        std::fs::write(dir.path().join("evidence_manifest.json"), b"{}").expect("写清单");
        std::fs::write(dir.path().join("stream_annotated1.ts"), b"ts").expect("写分片");
        let zip_path = dir.path().join("evidence.zip");

        build_zip(dir.path(), &zip_path).expect("打包");

        let file = std::fs::File::open(&zip_path).expect("打开 zip");
        let mut archive = zip::ZipArchive::new(file).expect("解析 zip");
        assert!(archive.by_name("evidence_manifest.json").is_ok());
        assert!(archive.by_name("stream_annotated1.ts").is_ok());
    }

    #[test]
    fn content_disposition_handles_non_ascii_task_names() {
        // 中文任务名曾是 500 的来源：HeaderValue 只接受可见 ASCII。
        let value = content_disposition("双光 双模型 / 测试", "results.zip");
        let header = axum::http::HeaderValue::from_str(&value).expect("必须是合法头值");
        let text = header.to_str().unwrap();
        assert!(text.contains("filename*="), "{text}");
        assert!(text.contains("_results.zip"), "{text}");
    }
}
