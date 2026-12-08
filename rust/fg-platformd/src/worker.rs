//! worker 角色（media / inference / fusion）。
//!
//! **M1-03 / M2-03 / M3-02 接线**：worker 与 control 共用 `fg_app::boot` 装配的内核
//! 与数据库，在健康端点之外新增 `/internal/tasks/{id}/execute|stop`，由 control 用
//! HMAC-SHA256 签名派发任务。默认 `FIREGUARD_DISPATCH_MODE=local` 时 control 不走
//! 这里，worker 的 `/health/ready` 也如实报告 dispatcher 未配置。
//!
//! ## 角色策略（不允许静默跑错角色）
//! - `media-worker` 只接受 `{"role":"media-worker"}` 且任务类型为 `stream`；
//! - `inference-worker` 只接受 `{"role":"inference-worker"}` 且任务类型非 `stream`；
//! - `fusion-worker` 当前不承接任务（没有对应的任务类型），一律 409。
//!
//! ## 共享前提
//! worker 与 control 必须指向同一数据库（`FIREGUARD_DATABASE_URL`）与同一份存储；
//! 会话抢占（`claim_session`）由 worker 执行，control 在分发模式下不预先 claim，
//! 否则 worker 会拿到 409。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result};
use axum::body::Bytes;
use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Serialize;
use serde_json::json;
use tokio::net::TcpListener;

use fg_app::boot::{self, BootOptions};
use fg_app::state::AppState;
use fg_server::dispatch::{self, DispatchConfig, DispatchMode, DispatchRole, InternalAck};
use fg_store::repo::TaskRepository;

use crate::cli::{BindAddr, Role};
use crate::signal;

/// 当前进程的能力快照。字段只做"探测结果"报告，不承诺能力可用：
/// 推理运行时是懒加载的，路径存在 ≠ 能成功创建 Session。
#[derive(Debug, Clone, Serialize)]
pub struct Capabilities {
    pub role: String,
    /// 媒体链路：ffmpeg 可执行文件路径（PATH 或环境变量解析）。
    pub ffmpeg: Option<String>,
    /// 推理链路：onnxruntime 动态库路径（仅路径探测，未实际加载）。
    pub onnxruntime: Option<String>,
    /// 推理 provider 列表；来自环境变量覆盖，默认 `cpu`。
    pub providers: Vec<String>,
    /// provider 信息来源：`env` / `default`。
    pub provider_source: String,
    /// 在运行时同目录发现了 CUDA provider 库（仅探测，不代表 GPU 可用）。
    pub cuda_libraries_detected: bool,
}

impl Capabilities {
    /// 角色自身的依赖是否齐全（不含调度器）。
    pub fn role_ready(&self, role: Role) -> bool {
        match role {
            Role::MediaWorker => self.ffmpeg.is_some(),
            Role::InferenceWorker => self.onnxruntime.is_some(),
            // 融合是无状态 CPU 计算，不依赖外部二进制。
            Role::FusionWorker => true,
            Role::Control => false,
        }
    }
}

struct WorkerState {
    role: Role,
    capabilities: Capabilities,
    /// worker 模式且 secret 已配置时为 true；健康就绪还要求角色依赖齐全。
    dispatcher_configured: bool,
    started_at: Instant,
}

/// 内部任务 API 的共享状态：完整内核（引擎/数据库）与分发配置。
#[derive(Clone)]
struct InternalState {
    role: Role,
    app: AppState,
    dispatch: DispatchConfig,
}

/// 启动 worker 并阻塞到收到退出信号。
pub async fn run(role: Role, bind: BindAddr) -> Result<()> {
    let dispatch = DispatchConfig::from_env().context("加载任务分发配置失败")?;
    if dispatch.mode != DispatchMode::Worker {
        tracing::warn!(
            role = role.as_str(),
            "FIREGUARD_DISPATCH_MODE 不是 worker：control 不会把任务派发到本进程"
        );
    }

    let capabilities = detect_capabilities(role);
    tracing::info!(role = role.as_str(), "worker 启动，正在探测能力");
    tracing::info!(
        ffmpeg = ?capabilities.ffmpeg,
        "媒体能力：{}",
        if capabilities.ffmpeg.is_some() {
            "已找到 ffmpeg"
        } else {
            "未找到 ffmpeg"
        }
    );
    tracing::info!(
        onnxruntime = ?capabilities.onnxruntime,
        "推理能力：{}",
        if capabilities.onnxruntime.is_some() {
            "已找到 onnxruntime（未加载）"
        } else {
            "未找到 onnxruntime"
        }
    );
    tracing::info!(
        providers = ?capabilities.providers,
        source = %capabilities.provider_source,
        cuda_libraries = capabilities.cuda_libraries_detected,
        "推理 provider"
    );

    if !capabilities.role_ready(role) {
        tracing::warn!(
            role = role.as_str(),
            "角色依赖缺失：readiness 将保持 503，请补齐二进制后再上线"
        );
    }

    let dispatcher_configured = dispatch.mode == DispatchMode::Worker && dispatch.secret.is_some();
    if dispatcher_configured {
        tracing::info!(
            role = role.as_str(),
            "dispatcher configured：开始接受内部任务派发"
        );
    } else {
        tracing::warn!(
            role = role.as_str(),
            "dispatcher not configured：内部任务端点将拒绝请求"
        );
    }

    // worker 与控制面共用同一套内核装配；不启动存储保洁：保留策略由 control 统一
    // 执行，多进程同时按保留期删共享分片会互相抢删。
    let handles = boot::boot(BootOptions {
        profile: Some(role.profile()),
        keep_alive: true,
        host: Some(bind.host.clone()),
        port: Some(bind.port),
        with_housekeeping: false,
    })
    .await
    .context("worker 内核装配失败")?;

    // 媒体 worker 需要 MediaMTX 做 RTSP/WebRTC 代理；推理 worker 只跑文件任务。
    if matches!(role, Role::MediaWorker) {
        let media = handles.media.clone();
        tokio::spawn(async move {
            if let Err(err) = media.ensure_started().await {
                tracing::error!("[MediaMTX] 启动失败: {err}");
            }
        });
    }

    let health_state = Arc::new(WorkerState {
        role,
        capabilities,
        dispatcher_configured,
        started_at: Instant::now(),
    });
    let internal_state = InternalState {
        role,
        app: handles.state.clone(),
        dispatch,
    };

    let app = Router::new()
        .route("/health/live", get(live))
        .route("/health/ready", get(ready))
        .route("/role", get(role_info))
        .with_state(health_state)
        .merge(internal_router(internal_state));

    let addr = format!("{}:{}", bind.host, bind.port);
    let listener = TcpListener::bind((bind.host.as_str(), bind.port))
        .await
        .with_context(|| format!("worker 端点绑定失败：{addr}"))?;
    tracing::info!("[{}] 端点已就绪 http://{addr}/health/live", role.as_str());

    let shutdown = handles.shutdown.clone();
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            tokio::select! {
                _ = signal::terminate() => {}
                _ = shutdown.notified() => {}
            }
        })
        .await
        .context("worker HTTP 服务异常退出")?;

    handles.stop();
    tracing::info!(role = role.as_str(), "worker 已退出");
    Ok(())
}

/// 内部任务端点。仅 worker 角色挂载；`/internal/*` 不走登录鉴权，只认 HMAC 签名。
fn internal_router(state: InternalState) -> Router {
    Router::new()
        .route("/internal/tasks/{task_id}/execute", post(internal_execute))
        .route("/internal/tasks/{task_id}/stop", post(internal_stop))
        .with_state(state)
}

/// 校验时间戳与 HMAC 签名；失败原因只用于响应体，不记录签名或 secret。
fn verify_internal_request(
    state: &InternalState,
    headers: &HeaderMap,
    path: &str,
) -> Result<(), String> {
    let secret = state
        .dispatch
        .secret
        .as_deref()
        .ok_or_else(|| "分发未配置 secret".to_string())?;
    let timestamp = headers
        .get(dispatch::TIMESTAMP_HEADER)
        .and_then(|value| value.to_str().ok());
    let signature = headers
        .get(dispatch::SIGNATURE_HEADER)
        .and_then(|value| value.to_str().ok());
    dispatch::verify_signature(
        secret,
        timestamp,
        signature,
        dispatch::DISPATCH_METHOD,
        path,
        fg_domain::time::now_epoch_ms(),
    )
    .map_err(|err| err.to_string())
}

fn ack(status: StatusCode, payload: InternalAck) -> Response {
    (status, Json(payload)).into_response()
}

fn is_active_status(status: &str) -> bool {
    matches!(status, "running" | "initializing" | "queued" | "creating")
}

/// worker 角色是否接受该派发角色。fusion-worker 当前不承接任务。
fn role_accepts(role: Role, requested: DispatchRole) -> bool {
    matches!(
        (role, requested),
        (Role::MediaWorker, DispatchRole::MediaWorker)
            | (Role::InferenceWorker, DispatchRole::InferenceWorker)
    )
}

async fn internal_execute(
    State(state): State<InternalState>,
    AxumPath(task_id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let path = dispatch::execute_path(&task_id);
    if let Err(err) = verify_internal_request(&state, &headers, &path) {
        return ack(
            StatusCode::UNAUTHORIZED,
            InternalAck::rejected(&task_id, state.role.as_str(), err),
        );
    }
    let request: dispatch::InternalExecuteRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(err) => {
            return ack(
                StatusCode::BAD_REQUEST,
                InternalAck::rejected(&task_id, state.role.as_str(), format!("请求体非法：{err}")),
            )
        }
    };
    if request.task_id != task_id {
        return ack(
            StatusCode::BAD_REQUEST,
            InternalAck::rejected(&task_id, request.role.as_str(), "task_id 与路径不一致"),
        );
    }
    if !role_accepts(state.role, request.role) {
        return ack(
            StatusCode::CONFLICT,
            InternalAck::rejected(
                &task_id,
                request.role.as_str(),
                format!(
                    "{} 不接受 {} 任务",
                    state.role.as_str(),
                    request.role.as_str()
                ),
            ),
        );
    }

    let row = match TaskRepository::from_database(state.app.pool.clone())
        .find(&task_id)
        .await
    {
        Ok(Some(row)) => row,
        Ok(None) => {
            return ack(
                StatusCode::NOT_FOUND,
                InternalAck::rejected(&task_id, request.role.as_str(), "任务不存在"),
            )
        }
        Err(err) => {
            tracing::error!("[Worker] 读取任务 {task_id} 失败: {err}");
            return ack(
                StatusCode::INTERNAL_SERVER_ERROR,
                InternalAck::rejected(&task_id, request.role.as_str(), "数据库操作失败"),
            );
        }
    };
    if !request.role.accepts_task_type(&row.task_type) {
        return ack(
            StatusCode::CONFLICT,
            InternalAck::rejected(
                &task_id,
                request.role.as_str(),
                format!("{} 不能执行 {} 任务", request.role.as_str(), row.task_type),
            ),
        );
    }
    if is_active_status(&row.status) {
        return ack(
            StatusCode::CONFLICT,
            InternalAck::rejected(
                &task_id,
                request.role.as_str(),
                format!("任务已处于 {} 状态", row.status),
            ),
        );
    }

    match fg_server::routes::tasks::execute_task(&state.app, &task_id).await {
        Ok(_) => ack(
            StatusCode::ACCEPTED,
            InternalAck::ok(&task_id, request.role.as_str()),
        ),
        Err(err) => ack(
            err.status,
            InternalAck::rejected(&task_id, request.role.as_str(), err.detail),
        ),
    }
}

async fn internal_stop(
    State(state): State<InternalState>,
    AxumPath(task_id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let path = dispatch::stop_path(&task_id);
    if let Err(err) = verify_internal_request(&state, &headers, &path) {
        return ack(
            StatusCode::UNAUTHORIZED,
            InternalAck::rejected(&task_id, state.role.as_str(), err),
        );
    }
    match fg_server::routes::tasks::stop_task(&state.app, &task_id).await {
        Ok(_) => ack(
            StatusCode::ACCEPTED,
            InternalAck::ok(&task_id, state.role.as_str()),
        ),
        Err(err) => ack(
            err.status,
            InternalAck::rejected(&task_id, state.role.as_str(), err.detail),
        ),
    }
}

async fn live(State(state): State<Arc<WorkerState>>) -> Json<serde_json::Value> {
    Json(json!({
        "status": "alive",
        "role": state.role.as_str(),
        "uptime_secs": state.started_at.elapsed().as_secs(),
    }))
}

/// 就绪探针：角色依赖齐全 **且** 分发已配置（worker 模式 + secret）才返回 200。
///
/// 未配置分发时保持 503，这样编排系统不会把“不能接任务”的 worker 送进负载均衡。
async fn ready(State(state): State<Arc<WorkerState>>) -> Response {
    let role_ready = state.capabilities.role_ready(state.role);
    let ready = role_ready && state.dispatcher_configured;
    let status = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    let mut reasons: Vec<&str> = Vec::new();
    if !role_ready {
        reasons.push("role_dependencies_missing");
    }
    if !state.dispatcher_configured {
        reasons.push("dispatcher_not_configured");
    }
    (
        status,
        Json(json!({
            "ready": ready,
            "role": state.role.as_str(),
            "role_ready": role_ready,
            "dispatcher_configured": state.dispatcher_configured,
            "reasons": reasons,
        })),
    )
        .into_response()
}

async fn role_info(State(state): State<Arc<WorkerState>>) -> Json<serde_json::Value> {
    Json(json!({
        "role": state.role.as_str(),
        "profile": state.role.profile().as_str(),
        "dispatcher_configured": state.dispatcher_configured,
        "uptime_secs": state.started_at.elapsed().as_secs(),
        "capabilities": state.capabilities,
    }))
}

fn detect_capabilities(role: Role) -> Capabilities {
    let ffmpeg = find_ffmpeg();
    let onnxruntime = find_onnxruntime();
    let cuda_libraries_detected = detect_cuda_libraries(onnxruntime.as_deref());
    let (providers, provider_source) = detect_providers(cuda_libraries_detected);
    Capabilities {
        role: role.as_str().to_string(),
        ffmpeg: ffmpeg.map(|p| p.display().to_string()),
        onnxruntime: onnxruntime.map(|p| p.display().to_string()),
        providers,
        provider_source,
        cuda_libraries_detected,
    }
}

/// 解析 ffmpeg：显式环境变量 > 资源目录 `bin/` > PATH。
fn find_ffmpeg() -> Option<PathBuf> {
    for key in ["FIREGUARD_FFMPEG", "FFMPEG_PATH"] {
        if let Ok(value) = std::env::var(key) {
            let path = PathBuf::from(value.trim());
            if path.is_file() {
                return Some(path);
            }
        }
    }
    if let Ok(resource) = std::env::var("FIREGUARD_RESOURCE_DIR") {
        let base = PathBuf::from(resource).join("bin");
        for name in ["ffmpeg.exe", "ffmpeg"] {
            let candidate = base.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    find_in_path("ffmpeg")
}

/// 解析 onnxruntime：显式环境变量 > 可执行文件同目录 > 资源目录。
fn find_onnxruntime() -> Option<PathBuf> {
    for key in ["ONNXRUNTIME_DLL", "ONNXRUNTIME_LIB"] {
        if let Ok(value) = std::env::var(key) {
            let path = PathBuf::from(value.trim());
            if path.is_file() {
                return Some(path);
            }
        }
    }
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."));
    let mut candidates = vec![
        exe_dir.join("onnxruntime.dll"),
        exe_dir.join("libonnxruntime.so"),
        exe_dir.join("lib").join("libonnxruntime.so"),
    ];
    if let Ok(resource) = std::env::var("FIREGUARD_RESOURCE_DIR") {
        let base = PathBuf::from(resource);
        candidates.extend([
            base.join("bin").join("onnxruntime.dll"),
            base.join("bin").join("libonnxruntime.so"),
            base.join("lib").join("libonnxruntime.so"),
        ]);
    }
    candidates.into_iter().find(|p| p.is_file())
}

fn detect_cuda_libraries(onnxruntime: Option<&Path>) -> bool {
    let Some(lib) = onnxruntime else {
        return false;
    };
    let Some(dir) = lib.parent() else {
        return false;
    };
    [
        "onnxruntime_providers_cuda.dll",
        "libonnxruntime_providers_cuda.so",
    ]
    .iter()
    .any(|name| dir.join(name).is_file())
}

/// provider 以环境变量为准；未设置时默认 CPU。CUDA 库只作为"存在"信号报告，
/// 不推测 GPU 可用（真正加载时 ORT 仍可能失败并回退）。
fn detect_providers(cuda_libraries_detected: bool) -> (Vec<String>, String) {
    for key in ["FIREGUARD_INFER_PROVIDER", "ONNXRUNTIME_PROVIDER"] {
        if let Ok(value) = std::env::var(key) {
            let list: Vec<String> = value
                .split(',')
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
                .collect();
            if !list.is_empty() {
                return (list, "env".to_string());
            }
        }
    }
    let providers = if cuda_libraries_detected {
        vec!["cpu".to_string(), "cuda".to_string()]
    } else {
        vec!["cpu".to_string()]
    };
    (providers, "default".to_string())
}

/// 在 PATH 中查找可执行文件（Windows 追加 `.exe`）。
fn find_in_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let exts: &[&str] = if cfg!(windows) { &["", ".exe"] } else { &[""] };
    for dir in std::env::split_paths(&path) {
        for ext in exts {
            let candidate = dir.join(format!("{name}{ext}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps(ffmpeg: Option<&str>, onnx: Option<&str>) -> Capabilities {
        Capabilities {
            role: "test".to_string(),
            ffmpeg: ffmpeg.map(str::to_string),
            onnxruntime: onnx.map(str::to_string),
            providers: vec!["cpu".to_string()],
            provider_source: "default".to_string(),
            cuda_libraries_detected: false,
        }
    }

    #[test]
    fn role_readiness_requires_own_dependencies() {
        let media = caps(Some("/usr/bin/ffmpeg"), None);
        assert!(media.role_ready(Role::MediaWorker));
        assert!(!media.role_ready(Role::InferenceWorker));

        let inference = caps(None, Some("/usr/lib/libonnxruntime.so"));
        assert!(inference.role_ready(Role::InferenceWorker));
        assert!(!inference.role_ready(Role::MediaWorker));

        let none = caps(None, None);
        assert!(none.role_ready(Role::FusionWorker));
        assert!(!none.role_ready(Role::Control));
    }
}

/// 内部任务 API 的鉴权/角色/重复占用测试。
///
/// 用临时 SQLite + 真实 `boot` 装配的 `AppState`，通过 axum `oneshot` 发请求；
/// 不触发任何实际执行（FFmpeg/推理）。
#[cfg(test)]
mod internal_api_tests {
    use super::*;
    use std::time::Duration;

    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    use fg_store::repo::{NewTask, TaskRepository, UserRepository};

    const SECRET: &str = "unit-test-secret-123456";

    struct EnvGuard {
        key: &'static str,
        old: Option<String>,
    }

    impl EnvGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let old = std::env::var(key).ok();
            std::env::set_var(key, value);
            Self { key, old }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.old {
                Some(value) => std::env::set_var(self.key, value),
                None => std::env::remove_var(self.key),
            }
        }
    }

    async fn test_app() -> (tempfile::TempDir, AppState) {
        let dir = tempfile::tempdir().expect("创建临时目录");
        let _data = EnvGuard::set(
            "FIREGUARD_DATA_DIR",
            dir.path().to_str().expect("临时目录必须是 UTF-8"),
        );
        // 开发者环境可能指向 PG；测试固定用临时 SQLite。
        let _db = EnvGuard::set("FIREGUARD_DATABASE_URL", "");
        let handles = boot::boot(BootOptions {
            profile: Some(Role::MediaWorker.profile()),
            keep_alive: true,
            host: None,
            port: None,
            with_housekeeping: false,
        })
        .await
        .expect("worker 内核装配");
        (dir, handles.state.clone())
    }

    async fn seed_tasks(app: &AppState) {
        let users = UserRepository::from_database(app.pool.clone());
        users
            .insert("u1", "tester", "not-a-real-hash", "2026-01-01 00:00:00")
            .await
            .expect("写入用户");
        let repo = TaskRepository::from_database(app.pool.clone());
        for id in ["task-pending", "task-active"] {
            repo.insert_task(&NewTask {
                id,
                user_id: "u1",
                name: id,
                task_type: "stream",
                input_types: "[\"rgb\"]",
                source_type: "rtsp",
                description: "",
                detection_config: "{}",
                use_gpu: 0,
                org_id: "",
                tenant_id: "",
                created_at: "2026-01-01 00:00:00",
            })
            .await
            .expect("写入任务");
            // insert_task 初始为 creating；stop_stream 把它置回 pending。
            repo.stop_stream(id, "2026-01-01 00:00:00")
                .await
                .expect("置为 pending");
        }
        repo.begin_stream_session("task-active", "2026-01-01 00:00:01", "2026-01-01 00:00:01")
            .await
            .expect("置为 initializing");
    }

    fn router(app: AppState) -> Router {
        internal_router(InternalState {
            role: Role::MediaWorker,
            app,
            dispatch: DispatchConfig {
                mode: DispatchMode::Worker,
                secret: Some(SECRET.to_string()),
                timeout: Duration::from_secs(2),
                allow_local_fallback: true,
            },
        })
    }

    fn signed_request(path: &str, timestamp: i64, body: &str) -> Request<Body> {
        let signature = dispatch::signature_header(SECRET, timestamp, "POST", path);
        Request::builder()
            .method("POST")
            .uri(path)
            .header(dispatch::TIMESTAMP_HEADER, timestamp.to_string())
            .header(dispatch::SIGNATURE_HEADER, signature)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .expect("构建请求")
    }

    fn plain_request(path: &str, body: &str) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri(path)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .expect("构建请求")
    }

    async fn call(router: &Router, request: Request<Body>) -> (StatusCode, String) {
        let response = router.clone().oneshot(request).await.expect("请求应被处理");
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("读取响应体")
            .to_bytes();
        (status, String::from_utf8_lossy(&bytes).to_string())
    }

    fn execute_body(task_id: &str, role: &str) -> String {
        format!("{{\"role\":\"{role}\",\"task_id\":\"{task_id}\"}}")
    }

    #[tokio::test]
    async fn internal_api_rejects_and_conflicts() {
        let (_dir, app) = test_app().await;
        seed_tasks(&app).await;
        let router = router(app);
        let now = fg_domain::time::now_epoch_ms();

        // 无签名 → 401。
        let path = dispatch::execute_path("task-pending");
        let (status, body) = call(
            &router,
            plain_request(&path, &execute_body("task-pending", "media-worker")),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert!(body.contains("\"accepted\":false"), "{body}");

        // 时间戳过期（>30s）→ 401。
        let (status, body) = call(
            &router,
            signed_request(
                &path,
                now - dispatch::MAX_CLOCK_SKEW_MS - 1_000,
                &execute_body("task-pending", "media-worker"),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");

        // 未知任务 → 404。
        let missing = dispatch::execute_path("missing");
        let (status, body) = call(
            &router,
            signed_request(&missing, now, &execute_body("missing", "media-worker")),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        // 角色不匹配（media-worker 收到 inference-worker 请求）→ 409，不能静默跑错角色。
        let (status, body) = call(
            &router,
            signed_request(
                &path,
                now,
                &execute_body("task-pending", "inference-worker"),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");

        // 已在运行/初始化 → 409，避免重复启动。
        let active = dispatch::execute_path("task-active");
        let (status, body) = call(
            &router,
            signed_request(&active, now, &execute_body("task-active", "media-worker")),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(body.contains("initializing"), "{body}");

        // stop 同样必须带签名。
        let stop = dispatch::stop_path("task-pending");
        let (status, body) = call(
            &router,
            Request::builder()
                .method("POST")
                .uri(&stop)
                .body(Body::empty())
                .expect("构建请求"),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    }
}
