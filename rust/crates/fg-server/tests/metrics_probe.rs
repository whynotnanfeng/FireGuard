//! 可观测性端点测试（P-C11）：Prometheus 指标与 liveness/readiness 探针。
//!
//! 用真实的临时 SQLite + `AppState` + `build_router`，通过 `tower::ServiceExt::oneshot`
//! 验证：指标要求登录、指标文本格式、探针匿名可用、数据库不可用时 ready 返回 503。

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use serde_json::Value;
use tempfile::TempDir;
use tokio::sync::{Mutex, MutexGuard};
use tower::ServiceExt;

use fg_app::bus::EventBus;
use fg_app::engine::Engine;
use fg_app::state::{AppState, Heartbeat};
use fg_contracts::config::Config;
use fg_media::mediamtx::MediaServer;
use fg_server::auth::create_token;
use fg_server::routes::build_router;

/// `FIREGUARD_DATA_DIR` 是进程级环境变量，并行构造配置会互相覆盖。
static ENV_GATE: Mutex<()> = Mutex::const_new(());

async fn gate() -> MutexGuard<'static, ()> {
    ENV_GATE.lock().await
}

fn test_config(root: &Path) -> Config {
    std::env::set_var(
        "FIREGUARD_DATA_DIR",
        root.to_str().expect("临时目录必须是 UTF-8"),
    );
    let mut cfg = Config::load().expect("加载测试配置");
    cfg.host = "127.0.0.1".to_string();
    cfg.port = 0;
    cfg.mode = "test".to_string();
    cfg.secret_key = "test-secret-key".to_string();
    cfg.token_expire_minutes = 60;
    cfg.db_path = root.join("test.db");
    cfg.max_storage_bytes = 8 * 1024 * 1024;
    cfg.storage_janitor_interval_secs = 3600;
    cfg.retention_sweep_seconds = 3600;
    cfg.record_raw_hls = false;
    cfg
}

async fn new_state() -> (TempDir, AppState) {
    let _gate = gate().await;
    let dir = tempfile::tempdir().expect("创建临时目录");
    let cfg = Arc::new(test_config(dir.path()));
    for path in [
        &cfg.uploads_dir,
        &cfg.models_dir,
        &cfg.results_dir,
        &cfg.video_storage_dir,
        &cfg.logs_dir,
    ] {
        std::fs::create_dir_all(path).expect("创建目录");
    }
    let pool = fg_store::db::init_pool(&cfg.db_path)
        .await
        .expect("初始化测试数据库");
    let database = fg_store::Database::Sqlite(pool);
    let bus = EventBus::new();
    let media = MediaServer::new(fg_app::media_config(&cfg));
    let engine = Engine::new(
        cfg.clone(),
        database.clone(),
        bus.clone(),
        media.clone(),
        PathBuf::from("onnxruntime.dll"),
    );
    let state = AppState {
        cfg,
        pool: database,
        bus,
        media,
        engine,
        started_at: Instant::now(),
        heartbeat: Heartbeat::new(true, Duration::from_secs(3600)),
        busy: Arc::new(AtomicBool::new(false)),
    };
    (dir, state)
}

async fn seed_user(state: &AppState, id: &str, username: &str) -> String {
    fg_store::repo::UserRepository::from_database(state.pool.clone())
        .insert(id, username, "not-a-real-hash", "2026-01-01 00:00:00")
        .await
        .expect("写入用户");
    create_token(id, username, &state.cfg.secret_key, 60).expect("签发测试 token")
}

async fn call(router: &Router, req: Request<Body>) -> (StatusCode, HeaderMap, String) {
    let response = router.clone().oneshot(req).await.expect("请求应被处理");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("读取响应体")
        .to_bytes();
    (status, headers, String::from_utf8_lossy(&bytes).to_string())
}

fn get(uri: &str, token: Option<&str>) -> Request<Body> {
    let mut builder = Request::builder().method("GET").uri(uri);
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    builder.body(Body::empty()).expect("构建请求")
}

fn json_body(body: &str) -> Value {
    serde_json::from_str(body).unwrap_or_else(|err| panic!("响应不是 JSON: {err}\n{body}"))
}

#[tokio::test]
async fn metrics_requires_login() {
    let (_dir, state) = new_state().await;
    let router = build_router(state);

    let (status, _, body) = call(&router, get("/api/metrics", None)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
}

#[tokio::test]
async fn metrics_renders_prometheus_text() {
    let (_dir, state) = new_state().await;
    let token = seed_user(&state, "user-metrics", "metrics").await;
    let router = build_router(state);

    let (status, headers, body) = call(&router, get("/api/metrics", Some(&token))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    assert!(
        content_type.starts_with("text/plain"),
        "Content-Type 应为 text/plain，实际 {content_type}"
    );
    for name in [
        "fireguard_active_streams",
        "fireguard_detection_frames_total",
        "fireguard_detection_latency_ms_sum",
        "fireguard_dropped_records_total",
        "fireguard_disk_usage_bytes",
    ] {
        assert!(
            body.contains(&format!("# TYPE {name} ")),
            "指标文本缺少 {name}:\n{body}"
        );
    }
}

#[tokio::test]
async fn liveness_is_public() {
    let (_dir, state) = new_state().await;
    let router = build_router(state);

    let (status, _, body) = call(&router, get("/api/health/live", None)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(json_body(&body)["status"], "alive");
}

#[tokio::test]
async fn readiness_ok_with_temp_database() {
    let (_dir, state) = new_state().await;
    let router = build_router(state);

    let (status, _, body) = call(&router, get("/api/health/ready", None)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let value = json_body(&body);
    assert!(value["ready"].as_bool().unwrap_or(false));
    assert!(value["checks"]["database"].as_bool().unwrap_or(false));
    assert!(value["checks"]["data_dir"].as_bool().unwrap_or(false));
}

#[tokio::test]
async fn readiness_returns_503_when_database_unavailable() {
    let (_dir, state) = new_state().await;
    let router = build_router(state.clone());
    // 关闭连接池模拟数据库不可用；数据目录仍然可写，503 只能来自 DB 分支。
    state.pool.close().await;

    let (status, _, body) = call(&router, get("/api/health/ready", None)).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    let value = json_body(&body);
    assert!(!value["ready"].as_bool().unwrap_or(true));
    assert!(!value["checks"]["database"].as_bool().unwrap_or(true));
    assert!(value["reasons"]
        .as_array()
        .expect("reasons 应为数组")
        .iter()
        .any(|r| r == "database_unavailable"));
}
