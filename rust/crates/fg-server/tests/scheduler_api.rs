//! 调度 API 测试（M3）：worker 注册/心跳/列表/排水/failover 与 RBAC。
//!
//! 用真实临时 SQLite + `build_router` + `tower::ServiceExt::oneshot`。
//! 用一个测试函数串起全部用例：全局 `Scheduler` 是进程单例，并发测试会互相污染；
//! 环境变量也只在首次初始化前读取，因此必须在同一测试里设置。

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tempfile::TempDir;
use tower::ServiceExt;

use fg_app::bus::EventBus;
use fg_app::engine::Engine;
use fg_app::state::{AppState, Heartbeat};
use fg_contracts::config::Config;
use fg_media::mediamtx::MediaServer;
use fg_server::auth::create_token;
use fg_server::ratelimit::{self, RatelimitPolicy};
use fg_server::routes::build_router;
use fg_store::repo::UserRepository;

fn test_config(root: &Path) -> Config {
    let _guard = EnvVarGuard::set(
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
    cfg.storage_janitor_interval_secs = 3600;
    cfg.retention_sweep_seconds = 3600;
    cfg
}

async fn new_state() -> (TempDir, AppState) {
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

async fn call(router: &Router, req: Request<Body>) -> (StatusCode, String) {
    let response = router.clone().oneshot(req).await.expect("请求应被处理");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("读取响应体")
        .to_bytes();
    (status, String::from_utf8_lossy(&bytes).to_string())
}

fn request(method: &str, uri: &str, token: Option<&str>, body: Option<Value>) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    match body {
        Some(body) => builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .expect("构建请求"),
        None => builder.body(Body::empty()).expect("构建请求"),
    }
}

fn json_body(body: &str) -> Value {
    serde_json::from_str(body).unwrap_or_else(|err| panic!("响应不是 JSON: {err}\n{body}"))
}

struct EnvVarGuard {
    key: &'static str,
    old: Option<String>,
}

impl EnvVarGuard {
    fn set(key: &'static str, value: &str) -> Self {
        let old = std::env::var(key).ok();
        std::env::set_var(key, value);
        Self { key, old }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        match &self.old {
            Some(value) => std::env::set_var(self.key, value),
            None => std::env::remove_var(self.key),
        }
    }
}

#[tokio::test]
async fn scheduler_worker_api_flow() {
    // 心跳 2s（保证常规操作期间不被误判失联），排水宽限 50ms（用于快速验证强制迁移判定）。
    let _hb = EnvVarGuard::set("WORKER_HEARTBEAT_TIMEOUT_MS", "2000");
    let _grace = EnvVarGuard::set("WORKER_DRAIN_GRACE_MS", "50");
    ratelimit::install(RatelimitPolicy::disabled());

    let (_dir, state) = new_state().await;
    let router = build_router(state.clone());

    let users = UserRepository::from_database(state.pool.clone());
    users
        .insert("u1", "admin", "not-a-real-hash", "2026-01-01 00:00:00")
        .await
        .expect("写入管理员");
    users
        .update_access("u1", "", "system_admin")
        .await
        .expect("授予系统管理员");
    let admin = create_token("u1", "admin", &state.cfg.secret_key, 60).expect("签发管理员 token");

    users
        .insert("u2", "viewer", "not-a-real-hash", "2026-01-01 00:00:00")
        .await
        .expect("写入普通用户");
    users
        .update_access("u2", "", "viewer")
        .await
        .expect("授予只读角色");
    let viewer = create_token("u2", "viewer", &state.cfg.secret_key, 60).expect("签发只读 token");

    // 未登录 401；只读角色访问系统管理动作 403。
    let (status, _) = call(&router, request("GET", "/api/workers", None, None)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = call(&router, request("GET", "/api/workers", Some(&viewer), None)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // 注册 worker。
    let (status, body) = call(
        &router,
        request(
            "POST",
            "/api/workers",
            Some(&admin),
            Some(json!({
                "worker_id": "w1",
                "address": "127.0.0.1:9000",
                "capabilities": {
                    "gpu_model": "NVIDIA GeForce RTX 4090",
                    "vram_mb": 8192,
                    "execution_providers": ["CUDAExecutionProvider"],
                    "max_stream_tasks": 2,
                    "max_file_tasks": 2
                }
            })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let created = json_body(&body);
    assert_eq!(created["worker_id"], "w1");
    assert_eq!(created["state"], "ready");
    assert_eq!(created["online"], true);

    // 列表：1 个 worker，在线。
    let (status, body) = call(&router, request("GET", "/api/workers", Some(&admin), None)).await;
    assert_eq!(status, StatusCode::OK);
    let listed = json_body(&body);
    assert_eq!(listed["total"], 1);
    assert_eq!(listed["workers"][0]["worker_id"], "w1");
    assert_eq!(listed["workers"][0]["online"], true);

    // 心跳：已注册 200，未知 404。
    let (status, body) = call(
        &router,
        request("POST", "/api/workers/w1/heartbeat", Some(&admin), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(json_body(&body)["ok"], true);
    let (status, _) = call(
        &router,
        request("POST", "/api/workers/ghost/heartbeat", Some(&admin), None),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // 分配与队列此时都为空；failover 无失联 worker 时不产生决策。
    let (status, body) = call(
        &router,
        request("GET", "/api/scheduler/assignments", Some(&admin), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["total"], 0);
    let (status, body) = call(
        &router,
        request("GET", "/api/scheduler/pending", Some(&admin), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["total"], 0);
    let (status, body) = call(
        &router,
        request("POST", "/api/scheduler/failover", Some(&admin), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(json_body(&body)["total"], 0);

    // 强制排水：置 Draining，仍在线；未知 worker 404。
    let (status, body) = call(
        &router,
        request(
            "POST",
            "/api/workers/w1/drain",
            Some(&admin),
            Some(json!({ "force": true })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(json_body(&body)["state"], "draining");
    let (status, _) = call(
        &router,
        request(
            "POST",
            "/api/workers/ghost/drain",
            Some(&admin),
            Some(json!({})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // 排水宽限期（50ms）过后，failover 把 worker 判为 Unhealthy。
    tokio::time::sleep(Duration::from_millis(80)).await;
    let (status, body) = call(
        &router,
        request("POST", "/api/scheduler/failover", Some(&admin), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = call(&router, request("GET", "/api/workers", Some(&admin), None)).await;
    assert_eq!(status, StatusCode::OK);
    let listed = json_body(&body);
    assert_eq!(listed["workers"][0]["state"], "unhealthy");
    assert_eq!(listed["workers"][0]["online"], false);

    // 重新注册同一 worker 视为节点重启：恢复 Ready 且清空排水计时。
    let (status, body) = call(
        &router,
        request(
            "POST",
            "/api/workers",
            Some(&admin),
            Some(json!({ "worker_id": "w1", "address": "127.0.0.1:9000" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(json_body(&body)["state"], "ready");
}
