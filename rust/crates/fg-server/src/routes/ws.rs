//! WebSocket：任务状态通知与实时检测推送。

use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::response::Response;
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::auth::decode_ws_ticket;
use crate::error::ApiError;
use crate::routes::tasks::record_iso;
use fg_app::state::AppState;

#[derive(Deserialize)]
pub struct TicketQuery {
    pub ticket: String,
}

pub async fn notifications(
    State(state): State<AppState>,
    Query(q): Query<TicketQuery>,
    ws: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    let claims = decode_ws_ticket(&q.ticket, &state.cfg.secret_key)
        .map_err(|_| ApiError::unauthorized("Invalid or missing ws ticket"))?;
    // 主题按用户隔离：任务状态只发给属主，避免多账号部署时互相看到通知。
    let topic = format!("notifications:{}", claims.sub);
    let mut rx = state.bus.subscribe(&topic);
    Ok(ws.on_upgrade(move |socket| async move {
        let (mut sender, mut receiver) = socket.split();
        loop {
            tokio::select! {
                msg = rx.recv() => {
                    match msg {
                        Some(value) => {
                            if sender.send(Message::Text(value.to_string().into())).await.is_err() {
                                break;
                            }
                        }
                        None => break,
                    }
                }
                incoming = receiver.next() => {
                    match incoming {
                        Some(Ok(Message::Close(_))) | None => break,
                        Some(Ok(Message::Text(text))) => {
                            if text == "ping" {
                                let _ = sender.send(Message::Text("pong".into())).await;
                            }
                        }
                        Some(Err(_)) => break,
                        _ => {}
                    }
                }
            }
        }
    }))
}

pub async fn stream(
    State(state): State<AppState>,
    Path(task_id): Path<String>,
    Query(q): Query<TicketQuery>,
    ws: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    let claims = decode_ws_ticket(&q.ticket, &state.cfg.secret_key)?;
    let owner = fg_store::repo::TaskRepository::from_database(state.pool.clone())
        .owner_id(&task_id)
        .await?;
    match owner {
        Some(user_id) if user_id == claims.sub => {}
        _ => return Err(ApiError::forbidden("Forbidden: Task unreachable")),
    }

    let pool = state.pool.clone();
    let mut rx = state.bus.subscribe(&format!("detections:{task_id}"));
    let recent = state.bus.recent(&format!("detections:{task_id}"));

    Ok(ws.on_upgrade(move |socket| async move {
        let (mut sender, mut receiver) = socket.split();

        // 热启动快照：进入监控页立刻拿到最近的检测记录
        let records = fg_store::repo::RecordRepository::from_database(pool.clone())
            .recent_records(&task_id, 50)
            .await
            .unwrap_or_default();
        let snapshot: Vec<Value> = records
            .iter()
            .map(|r| {
                json!({
                    "id": r.id,
                    "class_name": r.class_name,
                    "confidence": r.confidence,
                    "box": serde_json::from_str::<Value>(&r.bbox).unwrap_or(json!([])),
                    "detected_at": record_iso(r),
                    "timestamp_ms": r.abs_ms,
                    "media_pts_ms": r.media_pts_ms,
                })
            })
            .collect();
        let _ = sender
            .send(Message::Text(
                json!({ "type": "snapshot", "records": snapshot }).to_string().into(),
            ))
            .await;

        // 页面可能在任务启动之后才连上来，此时补发一次 running 状态，
        // 否则前端拿不到 hls_url，会一直停在“正在连接视频服务”。
        let meta = fg_store::repo::TaskRepository::from_database(pool.clone())
            .status_meta(&task_id)
            .await
            .ok()
            .flatten();
        if let Some((status, cumulative, session_start)) = meta {
            if status == "running" {
                // 观看/证据地址由流会话在启动时写入状态快照；这里只做兜底，
                // 避免猜错通道文件名（原始流与烧框流是两条独立 HLS）。
                let cached = state
                    .bus
                    .get_status(&format!("status:{task_id}"))
                    .unwrap_or_else(|| json!({}));
                let hls_url = cached
                    .get("hls_url")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("/storage/{task_id}/stream_annotated.m3u8"));
                let annotated_url = cached
                    .get("annotated_hls_url")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("/storage/{task_id}/stream_annotated.m3u8"));
                let watch_mode = cached
                    .get("watch_mode")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        if hls_url.contains("annotated") {
                            "annotated".to_string()
                        } else {
                            "raw".to_string()
                        }
                    });
                let _ = sender
                    .send(Message::Text(
                        json!({
                            "type": "running",
                            "status": "running",
                            "message": "",
                            "server_time": fg_domain::time::now_epoch_ms(),
                            "hls_url": hls_url,
                            "annotated_hls_url": annotated_url,
                            "watch_mode": watch_mode,
                            "webrtc_url": "",
                            "cumulative_running_seconds": cumulative,
                            "session_start_time": session_start.map(fg_domain::time::ms_to_iso),
                        })
                        .to_string()
                        .into(),
                    ))
                    .await;
            }
        }

        for cached in recent {
            if sender.send(Message::Text(cached.to_string().into())).await.is_err() {
                return;
            }
        }

        loop {
            tokio::select! {
                msg = rx.recv() => {
                    match msg {
                        Some(value) => {
                            if sender.send(Message::Text(value.to_string().into())).await.is_err() {
                                break;
                            }
                        }
                        None => break,
                    }
                }
                incoming = receiver.next() => {
                    match incoming {
                        Some(Ok(Message::Close(_))) | None => break,
                        Some(Ok(Message::Text(text))) => {
                            if let Ok(value) = serde_json::from_str::<Value>(&text) {
                                if value.get("type").and_then(|v| v.as_str()) == Some("restart_detection") {
                                    tracing::info!("[WS] 客户端请求重启检测: {task_id}");
                                }
                            }
                        }
                        Some(Err(_)) => break,
                        _ => {}
                    }
                }
            }
        }
    }))
}

#[derive(Deserialize)]
pub struct LiveQuery {
    pub ticket: String,
    /// `rgb`（主路，默认）或 `ir`（热成像副路）。
    #[serde(default)]
    pub channel: Option<String>,
}

async fn send_live_fragment(
    sender: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    frag: &fg_media::live_mp4::LiveFragment,
) -> Result<(), ()> {
    // 先发元数据（媒体时间 → 采集绝对时间），再发二进制分片；WS 保序保证前端先记录映射。
    let meta = json!({
        "type": "meta",
        "media_ms": frag.media_ms,
        "abs_ms": frag.abs_ms,
        "written_wall_ms": frag.written_wall_ms,
        "bytes": frag.data.len(),
    });
    sender
        .send(Message::Text(meta.to_string().into()))
        .await
        .map_err(|_| ())?;
    sender
        .send(Message::Binary(Bytes::from(frag.data.as_ref().clone())))
        .await
        .map_err(|_| ())
}

/// `/ws/live/{task_id}`：低延迟观看通道（fMP4 over WebSocket）。
///
/// 协议：服务端先发 init 段（二进制，`ftyp+moov`），随后每片先发一条文本
/// `{"type":"meta","media_ms":..,"abs_ms":..}`，紧跟一条二进制 `moof+mdat`。
/// 前端用 MSE 播放并按 `abs_ms` 对齐检测框；失败时回退 HLS 直播窗口。
pub async fn live(
    State(state): State<AppState>,
    Path(task_id): Path<String>,
    Query(q): Query<LiveQuery>,
    ws: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    let claims = decode_ws_ticket(&q.ticket, &state.cfg.secret_key)?;
    let owner = fg_store::repo::TaskRepository::from_database(state.pool.clone())
        .owner_id(&task_id)
        .await?;
    match owner {
        Some(user_id) if user_id == claims.sub => {}
        _ => return Err(ApiError::forbidden("Forbidden: Task unreachable")),
    }
    let channel_idx = match q.channel.as_deref().unwrap_or("rgb") {
        "ir" => 1usize,
        _ => 0usize,
    };
    let session = state.engine.streams.lock().get(&task_id).cloned();
    let Some(session) = session else {
        return Err(ApiError::not_found("任务未在运行，无法观看低延迟实时流"));
    };
    let Some(mut join) = session.live_join(channel_idx) else {
        return Err(ApiError::not_found("低延迟观看通道不可用"));
    };
    Ok(ws.on_upgrade(move |socket| async move {
        let (mut sender, mut receiver) = socket.split();
        if let Some(init) = join.init.take() {
            if sender
                .send(Message::Binary(Bytes::from(init.as_ref().clone())))
                .await
                .is_err()
            {
                return;
            }
        }
        for frag in join.recent.drain(..) {
            if send_live_fragment(&mut sender, &frag).await.is_err() {
                return;
            }
        }
        loop {
            tokio::select! {
                event = join.receiver.recv() => match event {
                    Ok(fg_media::live_mp4::LiveEvent::Init(bytes)) => {
                        if sender
                            .send(Message::Binary(Bytes::from(bytes.as_ref().clone())))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Ok(fg_media::live_mp4::LiveEvent::Fragment(frag)) => {
                        if send_live_fragment(&mut sender, &frag).await.is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::debug!("[Live] task={task_id} 订阅者落后 {skipped} 个分片，已跳过");
                        continue;
                    }
                    Err(_) => break,
                },
                incoming = receiver.next() => match incoming {
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(Message::Text(text))) => {
                        if text == "ping" {
                            let _ = sender.send(Message::Text("pong".into())).await;
                        }
                    }
                    Some(Err(_)) => break,
                    _ => {}
                }
            }
        }
    }))
}
