//! 路由装配：REST + WebSocket + 静态资源（单端口部署）。

pub mod alerts;
pub mod auth;
pub mod logs;
pub mod metrics;
pub mod models;
pub mod onvif;
pub mod organizations;
pub mod roles;
pub mod rules;
pub mod scheduler;
pub mod system;
pub mod task_media;
pub mod tasks;
pub mod upload;
pub mod users;
pub mod ws;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;
use tower_http::compression::CompressionLayer;
use tower_http::cors::{AllowOrigin, Any, CorsLayer};
use tower_http::services::{ServeDir, ServeFile};

use fg_app::state::AppState;

use crate::auth::{decode_media_ticket, decode_token, CurrentUser};

/// 仅上传接口允许大 body；其余接口回到 axum 默认的 2MB。
const UPLOAD_BODY_LIMIT: usize = 8 * 1024 * 1024 * 1024;

pub fn build_router(state: AppState) -> Router {
    let dist = state.cfg.frontend_dist.clone();
    let storage_dir = state.cfg.video_storage_dir.clone();
    let results_dir = state.cfg.results_dir.clone();
    let guard_state = state.clone();

    // 慢变量（磁盘水位/CPU/GPU）由后台采样线程刷新，HTTP 请求只读缓存；重复调用幂等。
    fg_app::metrics::spawn_disk_sampler(storage_dir.clone(), results_dir.clone());

    // 告警通知 worker（M5-02）：仅在配置 ALERT_WEBHOOK_URL 时启动；进程内只起一次。
    crate::notify::spawn_notifier(state.clone());

    // 故障巡检 worker（M3-04）：周期 failover；worker 模式自动重派发，进程内只起一次。
    scheduler::spawn_failover_loop(state.clone());

    let api = Router::new()
        .route("/health", get(system::health))
        .route("/health/live", get(metrics::live))
        .route("/health/ready", get(metrics::ready))
        .route("/health/pixel", get(system::health_pixel))
        .route("/metrics", get(metrics::metrics))
        .route("/heartbeat", post(heartbeat))
        .route("/startup/status", get(startup_status))
        .route("/auth/register", post(auth::register))
        .route("/auth/login", post(auth::login))
        .route("/auth/me", get(auth::me))
        .route("/auth/ws-ticket", post(auth::ws_ticket))
        .route("/auth/media-ticket", post(auth::media_ticket))
        // SSO（OIDC）：start 匿名发起，callback 由 IdP 重定向回来（白名单放行）。
        .route("/auth/oidc/start", get(crate::oidc::start))
        .route("/auth/oidc/callback", get(crate::oidc::callback))
        // 用户/组织与审计链（M5-03/M5-04）。
        .route("/users", get(users::list))
        .route("/users/{user_id}/access", put(users::update_access))
        .route("/roles", get(roles::list).post(roles::create))
        .route(
            "/roles/{code}",
            axum::routing::put(roles::update).delete(roles::delete),
        )
        .route(
            "/organizations",
            get(organizations::list).post(organizations::create),
        )
        .route(
            "/organizations/{org_id}",
            put(organizations::update).delete(organizations::delete),
        )
        .route(
            "/models",
            get(models::list)
                .post(models::create)
                .layer(DefaultBodyLimit::max(UPLOAD_BODY_LIMIT)),
        )
        .route(
            "/models/analyze",
            post(models::analyze).layer(DefaultBodyLimit::max(UPLOAD_BODY_LIMIT)),
        )
        .route(
            "/models/{model_id}",
            get(models::get).put(models::update).delete(models::delete),
        )
        .route(
            "/tasks",
            get(tasks::list)
                .post(tasks::create)
                .layer(DefaultBodyLimit::max(UPLOAD_BODY_LIMIT)),
        )
        .route("/tasks/gpu/status", get(system::gpu_status))
        .route("/system/info", get(system::info))
        .route("/system/shutdown", post(system::shutdown))
        .route("/onvif/discover", post(onvif::discover))
        .route("/onvif/stream-uri", post(onvif::stream_uri))
        .route(
            "/tasks/{task_id}",
            get(tasks::get).put(tasks::update).delete(tasks::delete),
        )
        .route(
            "/tasks/{task_id}/detection-config",
            put(tasks::update_detection_config),
        )
        // 运行时热变更模型分支/权重/阈值，无需 stop→execute。
        .route("/tasks/{task_id}/models", put(tasks::update_models))
        .route("/tasks/{task_id}/execute", post(tasks::execute))
        // 暂停/停止统一：旧客户端的 /pause 仍可用，行为等同停止。
        .route("/tasks/{task_id}/pause", post(tasks::stop))
        .route("/tasks/{task_id}/stop", post(tasks::stop))
        .route("/tasks/{task_id}/snapshot", get(tasks::snapshot))
        .route(
            "/tasks/{task_id}/alert-snapshots/{file}",
            get(task_media::alert_snapshot),
        )
        .route("/tasks/{task_id}/result", get(task_media::result))
        .route("/tasks/{task_id}/detections", get(task_media::detections))
        .route(
            "/tasks/{task_id}/detection-records",
            get(task_media::detection_records),
        )
        .route(
            "/tasks/{task_id}/detection-events",
            get(task_media::detection_events),
        )
        .route(
            "/tasks/{task_id}/detection-events/summary",
            get(task_media::detection_events_summary),
        )
        .route("/tasks/{task_id}/videos", get(task_media::videos))
        .route("/tasks/{task_id}/vod-stream", get(task_media::vod_stream))
        // 实时观看只取最近窗口，避免长时间运行后 hls.js 每秒解析数万条分片。
        .route("/tasks/{task_id}/live-stream", get(task_media::live_stream))
        .route(
            "/tasks/{task_id}/playback-log",
            post(task_media::playback_log),
        )
        .route("/tasks/{task_id}/download", get(task_media::download))
        .route("/logs/diag", post(logs::diag))
        .route("/logs/batch", post(logs::batch))
        .route("/audit-logs", get(logs::audit_logs))
        .route("/audit-logs/verify", get(logs::audit_verify))
        // 规则/告警（M5-01/M5-02）：规则批量覆盖，告警查询与处警流转。
        .route(
            "/rules",
            get(rules::list).post(rules::create).put(rules::upsert),
        )
        .route("/rules/{rule_id}", delete(rules::delete))
        // 调度（M3）：worker 注册/心跳/排水与分配查询，供后续调度客户端消费。
        .route("/workers", get(scheduler::list).post(scheduler::register))
        .route("/workers/{worker_id}/heartbeat", post(scheduler::heartbeat))
        .route("/workers/{worker_id}/drain", post(scheduler::drain))
        .route("/scheduler/assignments", get(scheduler::assignments))
        .route("/scheduler/pending", get(scheduler::pending))
        .route("/scheduler/failover", post(scheduler::failover))
        .route("/alerts", get(alerts::list))
        .route("/alerts/summary", get(alerts::summary))
        .route("/alerts/{alert_id}/ack", post(alerts::ack))
        .route("/alerts/{alert_id}/investigate", post(alerts::investigate))
        .route("/alerts/{alert_id}/resolve", post(alerts::resolve))
        .route("/webrtc", post(webrtc_proxy))
        // 历史分片列表/检测记录在长时间运行后可能很大，压缩只作用于 JSON API；
        // /storage（HLS）与 /results（媒体文件）在压缩层之外，避免白白消耗 CPU。
        .layer(CompressionLayer::new())
        // 统一鉴权放在最外层：健康检查/登录注册之外全部要求有效登录态。
        .layer(middleware::from_fn_with_state(
            guard_state,
            crate::middleware::auth_guard,
        ));

    let spa = ServeDir::new(&dist).fallback(ServeFile::new(dist.join("index.html")));

    // S3 模式：媒体由预签名 URL 直连对象存储，不再代理本地目录；
    // 本地模式行为不变，仍由 ServeDir 提供 /storage 与 /results。
    let media = if state.blob().is_local() {
        let results = Router::new().fallback_service(ServeDir::new(results_dir));

        // HLS 资源必须带正确的 MIME 且禁用缓存，否则浏览器会播放旧分片或拒绝播放。
        let storage = Router::new()
            .fallback_service(ServeDir::new(storage_dir))
            .layer(axum::middleware::from_fn(storage_headers));

        // 鉴权放在 nest 外层：nest 会剥离前缀，内层中间件拿不到完整任务路径。
        Router::new()
            .nest("/results", results)
            .nest("/storage", storage)
            .layer(middleware::from_fn_with_state(state.clone(), media_auth))
    } else {
        Router::new()
    };

    Router::new()
        .nest("/api", api)
        .route("/ws/notifications", get(ws::notifications))
        .route("/ws/stream/{task_id}", get(ws::stream))
        .route("/ws/live/{task_id}", get(ws::live))
        .merge(media)
        .fallback_service(spa)
        .layer(
            CorsLayer::new()
                // 生产是同源访问；只放开 Vite 开发服务器的两个本地来源。
                .allow_origin(AllowOrigin::list([
                    HeaderValue::from_static("http://localhost:5173"),
                    HeaderValue::from_static("http://127.0.0.1:5173"),
                ]))
                .allow_methods(Any)
                .allow_headers(Any),
        )
        .layer(axum::middleware::from_fn(static_cache))
        .with_state(state)
}

/// 从 query 中取 `token=`：只接受短期媒体票据（60 秒），长期 JWT 不允许进 URL。
fn query_token(req: &Request) -> Option<String> {
    let query = req.uri().query()?;
    for kv in query.split('&') {
        if let Some(value) = kv.strip_prefix("token=") {
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

/// 从媒体路径提取任务 ID：`/storage/{task}/...`、`/results/{user}/{task}/...`。
fn media_task_id(path: &str) -> Option<String> {
    let mut parts = path.trim_start_matches('/').split('/');
    match parts.next()? {
        "storage" => parts.next().map(str::to_string),
        "results" => {
            parts.next();
            parts.next().map(str::to_string)
        }
        _ => None,
    }
}

/// `/storage` 与 `/results` 的鉴权。
///
/// 媒体标签只能依赖登录时下发的 HttpOnly Cookie，或显式 `?token=`；
/// query token 仅接受 60 秒媒体票据，避免长期 JWT 进入浏览器历史与代理日志。
/// 除凭证有效外，还必须校验当前用户拥有该 task，避免任意账号读取他人媒体。
async fn media_auth(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let ip = crate::audit::client_ip(req.headers());
    let claims = if let Some(ticket) = query_token(&req) {
        match decode_media_ticket(&ticket, &state.cfg.secret_key) {
            Ok(claims) => claims,
            Err(err) => return err.into_response(),
        }
    } else if let Some(token) = crate::auth::extract_access_token(req.headers()) {
        match decode_token(&token, &state.cfg.secret_key) {
            Ok(claims) => claims,
            Err(err) => return err.into_response(),
        }
    } else {
        return crate::error::ApiError::unauthorized("Unauthorized").into_response();
    };

    let path = req.uri().path().to_string();
    if let Some(task_id) = media_task_id(&path) {
        match fg_store::repo::TaskRepository::from_database(state.pool.clone())
            .find(&task_id)
            .await
        {
            Ok(Some(task)) => {
                // 属主或角色数据范围内可见（组织范围），否则拒绝。
                if !crate::middleware::media_can_view(&state, &claims.sub, &task).await {
                    return crate::error::ApiError::forbidden("Forbidden").into_response();
                }
            }
            Ok(None) => return crate::error::ApiError::not_found("Not found").into_response(),
            Err(err) => {
                tracing::error!("[Auth] 查询媒体任务失败: {err}");
                return crate::error::ApiError::internal("数据库操作失败").into_response();
            }
        }

        // HLS 每分钟有数十个分片请求，按 user+task+分钟去重，避免审计表被打爆。
        if crate::audit::media_access_first(&claims.sub, &task_id) {
            crate::audit::record_actor(
                &state,
                &claims.sub,
                claims.username.as_deref().unwrap_or(""),
                "media_access",
                &task_id,
                &path,
                &ip,
                "success",
            )
            .await;
        }
    }

    next.run(req).await
}

/// 前端构建产物带内容哈希，可以长缓存；index.html 必须每次校验，
/// 否则升级后浏览器还拿着旧入口，表现为“改了没生效”。
async fn static_cache(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let path = req.uri().path().to_string();
    let mut response = next.run(req).await;
    if path.starts_with("/assets/") {
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("public, max-age=31536000, immutable"),
        );
        return response;
    }
    // SPA 的所有前端路由（/tasks、/login…）都由 fallback 返回同一份 index.html。
    // 只给 "/" 和 "*.html" 加 no-cache 会漏掉这些路径：浏览器按启发式缓存旧
    // index.html，升级后就继续加载旧 assets，表现为"新包里的改动看不到"。
    let is_html = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.starts_with("text/html"))
        .unwrap_or(false);
    if is_html {
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("no-cache, must-revalidate"),
        );
    }
    response
}

async fn storage_headers(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let path = req.uri().path().to_string();
    let mut response = next.run(req).await;
    if path.ends_with(".m3u8") {
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("application/vnd.apple.mpegurl"),
        );
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("no-cache, no-store, must-revalidate"),
        );
    } else if path.ends_with(".ts") {
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("video/mp2t"),
        );
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("no-cache, no-store, must-revalidate"),
        );
    }
    response
}

#[derive(Deserialize)]
pub struct HeartbeatQuery {
    /// `leaving=1` 表示页面正在卸载（关闭/刷新），用于快速判定退出。
    pub leaving: Option<u8>,
}

/// 前端心跳：证明已经有浏览器页面在用这个服务。
///
/// 必须携带登录态（Cookie 或 Bearer）。未登录心跳不续命，登录页停留超过
/// idle timeout 后进程退出属于预期行为；`leaving=1` 同样只在登录态生效。
async fn heartbeat(
    State(state): State<AppState>,
    Query(q): Query<HeartbeatQuery>,
    _user: CurrentUser,
) -> Json<serde_json::Value> {
    if q.leaving == Some(1) {
        state.heartbeat.mark_leaving();
    } else {
        state.heartbeat.touch();
    }
    Json(json!({
        "ok": true,
        "keep_alive": state.heartbeat.keep_alive(),
        "busy": state.is_busy(),
        "idle_timeout_secs": state.heartbeat.idle_timeout.as_secs(),
    }))
}

async fn startup_status(State(state): State<AppState>) -> Json<serde_json::Value> {
    Json(json!({
        "phase": "ready",
        "ready": true,
        "mode": state.cfg.mode,
        "uptime_ms": state.started_at.elapsed().as_millis() as u64,
        "mediamtx_ready": state.media.is_ready(),
    }))
}

#[derive(Deserialize)]
pub struct WebrtcQuery {
    pub stream: String,
}

/// 校验 MediaMTX 路径名 `fg_{task_id}_{rgb|ir}`，返回任务 ID。
///
/// 旧实现把 `stream` 原样拼进 MediaMTX 的 API URL，任何登录用户都能借代理
/// 访问任意 MediaMTX 路径；这里先限定格式与属主，再转发信令。
fn parse_stream_path(stream: &str) -> Option<String> {
    let rest = stream.strip_prefix("fg_")?;
    let (task_id, channel) = rest.rsplit_once('_')?;
    if !matches!(channel, "rgb" | "ir") {
        return None;
    }
    let valid = !task_id.is_empty()
        && task_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    valid.then(|| task_id.to_string())
}

/// 把前端的 SDP offer 转发给 MediaMTX，避免浏览器跨端口访问。
pub async fn webrtc_proxy(
    State(state): State<AppState>,
    CurrentUser { user }: CurrentUser,
    Query(q): Query<WebrtcQuery>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let ip = crate::audit::client_ip(&headers);
    let Some(task_id) = parse_stream_path(&q.stream) else {
        return crate::error::ApiError::bad_request("Invalid stream name").into_response();
    };
    match fg_store::repo::TaskRepository::from_database(state.pool.clone())
        .owner_id(&task_id)
        .await
    {
        Ok(Some(owner)) if owner == user.id => {}
        Ok(Some(_)) => {
            crate::audit::record_actor(
                &state,
                &user.id,
                &user.username,
                "webrtc_proxy",
                &task_id,
                &q.stream,
                &ip,
                "denied",
            )
            .await;
            return crate::error::ApiError::forbidden("Forbidden").into_response();
        }
        Ok(None) => return crate::error::ApiError::not_found("Task not found").into_response(),
        Err(err) => {
            tracing::error!("[WebRTC] 查询任务属主失败: {err}");
            return crate::error::ApiError::internal("数据库操作失败").into_response();
        }
    }
    crate::audit::record_actor(
        &state,
        &user.id,
        &user.username,
        "webrtc_proxy",
        &task_id,
        &q.stream,
        &ip,
        "success",
    )
    .await;

    let url = format!("{}/api/webrtc?stream={}", state.media.api_url(), q.stream);
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/sdp")
        .to_string();

    let client = reqwest::Client::new();
    match client
        .post(&url)
        .header(header::CONTENT_TYPE, content_type)
        .body(body.to_vec())
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
    {
        Ok(resp) => {
            let status = resp.status();
            let content_type = resp
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("application/sdp")
                .to_string();
            let bytes = resp.bytes().await.unwrap_or_default();
            (
                StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY),
                [(header::CONTENT_TYPE, content_type)],
                bytes,
            )
                .into_response()
        }
        Err(err) => {
            tracing::error!("[WebRTC] 代理失败: {err}");
            (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "error": "WebRTC signaling failed" })),
            )
                .into_response()
        }
    }
}
