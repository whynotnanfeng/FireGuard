//! 鉴权矩阵与限流锁定的端到端测试（P-A02/P-A03/P-A05/P-A06/P-A07）。
//!
//! 用真实的临时 SQLite + `AppState` + `build_router`，通过 `tower::ServiceExt::oneshot`
//! 发请求，覆盖：匿名拒绝、登录/注册/me 场景、跨用户越权、`/webrtc` 路径校验、
//! 心跳登录要求、审计查询与登录锁定。
//!
//! 依赖 MediaMTX/FFmpeg 的用例（合法 WebRTC 转发）不在本文件覆盖，见交付说明。

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::sync::{Mutex, MutexGuard};
use tower::ServiceExt;

use fg_app::bus::EventBus;
use fg_app::engine::Engine;
use fg_app::state::{AppState, Heartbeat};
use fg_contracts::config::Config;
use fg_media::mediamtx::MediaServer;
use fg_server::auth::create_token;
use fg_server::ratelimit::{self, RatelimitPolicy};
use fg_server::routes::build_router;

/// 所有测试共享一个门闩：限流器是进程级全局状态，并行测试会互相污染。
static GATE: Mutex<()> = Mutex::const_new(());

async fn gate() -> MutexGuard<'static, ()> {
    GATE.lock().await
}

/// 构造测试配置。
///
/// `Config` 会随配置契约演进（最近新增了 profile/密钥来源字段），为避免测试
/// 跟随字段增删反复修改，这里把 `FIREGUARD_DATA_DIR` 指到临时目录后走
/// `Config::load()`，只覆盖与鉴权行为相关的字段。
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
    cfg.max_storage_bytes = 8 * 1024 * 1024;
    cfg.storage_janitor_interval_secs = 3600;
    cfg.retention_sweep_seconds = 3600;
    cfg.record_raw_hls = false;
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
        // 测试不需要自动退出，避免心跳相关断言受后台逻辑影响。
        heartbeat: Heartbeat::new(true, Duration::from_secs(3600)),
        busy: Arc::new(AtomicBool::new(false)),
    };
    (dir, state)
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

fn builder(method: &str, uri: &str, token: Option<&str>) -> axum::http::request::Builder {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    builder
}

fn get(uri: &str, token: Option<&str>) -> Request<Body> {
    builder("GET", uri, token)
        .body(Body::empty())
        .expect("构建请求")
}

fn get_with_cookie(uri: &str, token: &str) -> Request<Body> {
    Request::builder()
        .method("GET")
        .uri(uri)
        .header(header::COOKIE, format!("fg_token={token}"))
        .body(Body::empty())
        .expect("构建请求")
}

fn post_empty(uri: &str, token: Option<&str>) -> Request<Body> {
    builder("POST", uri, token)
        .body(Body::empty())
        .expect("构建请求")
}

fn post_json(uri: &str, body: Value, token: Option<&str>) -> Request<Body> {
    builder("POST", uri, token)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .expect("构建请求")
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

async fn seed_user(state: &AppState, id: &str, username: &str) {
    fg_store::repo::UserRepository::from_database(state.pool.clone())
        .insert(id, username, "not-a-real-hash", 1_767_225_600_000)
        .await
        .expect("写入用户");
}

async fn seed_model(state: &AppState, id: &str, user_id: &str) {
    fg_store::repo::ModelRepository::from_database(state.pool.clone())
        .insert_model(&fg_store::repo::NewModel {
            id,
            user_id,
            name: id,
            input_types: "rgb",
            file_path: "models/test.onnx",
            description: "",
            label_config: None,
            class_names: "[\"fire\"]",
            created_at: 1_767_225_600_000,
        })
        .await
        .expect("写入模型");
}

async fn seed_task(state: &AppState, id: &str, user_id: &str, model_id: &str) {
    let repo = fg_store::repo::TaskRepository::from_database(state.pool.clone());
    repo.insert_task(&fg_store::repo::NewTask {
        id,
        user_id,
        name: id,
        task_type: "stream",
        input_types: "rgb",
        source_type: "rtsp",
        description: "",
        detection_config: "{}",
        use_gpu: 0,
        org_id: "",
        tenant_id: "",
        created_at: 1_767_225_600_000,
    })
    .await
    .expect("写入任务");
    // tasks.model_id 已删除，主模型通过 junction 绑定，API 的 model_id 由它派生。
    repo.insert_task_model(
        &format!("{id}-primary"),
        id,
        model_id,
        1.0,
        "{}",
        "[]",
        0,
        1_767_225_600_000,
    )
    .await
    .expect("写入任务主模型");
}

#[tokio::test]
async fn anonymous_protected_routes_are_rejected() {
    let _gate = gate().await;
    ratelimit::install(RatelimitPolicy::disabled());
    let (_dir, state) = new_state().await;
    let router = build_router(state);

    // 白名单必须保持匿名可用，否则启动自检与登录页会失效。
    assert_eq!(
        call(&router, get("/api/health", None)).await.0,
        StatusCode::OK
    );
    assert_eq!(
        call(&router, get("/api/startup/status", None)).await.0,
        StatusCode::OK
    );

    let protected: &[(&str, &str)] = &[
        ("GET", "/api/tasks"),
        ("POST", "/api/tasks"),
        ("GET", "/api/models"),
        ("GET", "/api/auth/me"),
        ("POST", "/api/auth/ws-ticket"),
        ("POST", "/api/auth/media-ticket"),
        ("GET", "/api/audit-logs"),
        ("POST", "/api/heartbeat"),
        ("POST", "/api/logs/diag"),
        ("POST", "/api/logs/batch"),
        ("POST", "/api/webrtc?stream=fg_abc_rgb"),
        ("POST", "/api/onvif/discover"),
        ("POST", "/api/onvif/stream-uri"),
        ("GET", "/api/tasks/gpu/status"),
        ("GET", "/api/tasks/abc/detection-records"),
        ("GET", "/api/tasks/abc/videos"),
        ("GET", "/api/tasks/abc/result"),
        ("GET", "/api/tasks/abc/snapshot"),
        ("GET", "/storage/abc/stream_annotated.m3u8"),
        ("GET", "/results/u1/abc/annotated_1.png"),
    ];

    for (method, uri) in protected {
        let request = if *method == "GET" {
            get(uri, None)
        } else {
            post_empty(uri, None)
        };
        let (status, _, body) = call(&router, request).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "{method} {uri} 应要求登录，实际 {status}: {body}"
        );
    }
}

#[tokio::test]
async fn auth_scenarios_match_python_suite() {
    let _gate = gate().await;
    ratelimit::install(RatelimitPolicy::disabled());
    let (_dir, state) = new_state().await;
    let router = build_router(state);

    // test_register_success
    let (status, _, body) = call(
        &router,
        post_json(
            "/api/auth/register",
            json!({ "username": "alice", "password": "secret123" }),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    // test_login_success：返回 access_token 且下发 HttpOnly Cookie。
    let (status, headers, body) = call(
        &router,
        post_json(
            "/api/auth/login",
            json!({ "username": "alice", "password": "secret123" }),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let token = json_body(&body)["access_token"]
        .as_str()
        .expect("登录响应缺少 access_token")
        .to_string();
    let cookie = headers
        .get(header::SET_COOKIE)
        .and_then(|v| v.to_str().ok())
        .expect("登录响应缺少 Set-Cookie");
    assert!(cookie.contains("fg_token="), "Cookie 内容: {cookie}");
    assert!(
        !cookie.contains("Secure"),
        "HTTP 直连不应加 Secure: {cookie}"
    );

    // P-A05：反向代理声明 HTTPS 时 Cookie 必须带 Secure。
    let (status, headers, body) = call(
        &router,
        Request::builder()
            .method("POST")
            .uri("/api/auth/login")
            .header(header::CONTENT_TYPE, "application/json")
            .header("x-forwarded-proto", "https")
            .body(Body::from(
                json!({ "username": "alice", "password": "secret123" }).to_string(),
            ))
            .expect("构建请求"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let secure_cookie = headers
        .get(header::SET_COOKIE)
        .and_then(|v| v.to_str().ok())
        .expect("登录响应缺少 Set-Cookie")
        .to_string();
    assert!(
        secure_cookie.contains("Secure"),
        "HTTPS 请求 Cookie 应带 Secure: {secure_cookie}"
    );

    // test_get_me_success：Bearer 与 Cookie 两种通道都必须可用（心跳依赖 Cookie）。
    assert_eq!(
        call(&router, get("/api/auth/me", Some(&token))).await.0,
        StatusCode::OK
    );
    assert_eq!(
        call(&router, get_with_cookie("/api/auth/me", &token))
            .await
            .0,
        StatusCode::OK
    );

    // test_get_me_no_token / test_get_me_invalid_token
    assert_eq!(
        call(&router, get("/api/auth/me", None)).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(&router, get("/api/auth/me", Some("not-a-jwt")))
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );

    // test_login_wrong_password / test_login_nonexistent_user
    assert_eq!(
        call(
            &router,
            post_json(
                "/api/auth/login",
                json!({ "username": "alice", "password": "wrong-pass" }),
                None,
            ),
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(
            &router,
            post_json(
                "/api/auth/login",
                json!({ "username": "nobody", "password": "whatever" }),
                None,
            ),
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn registration_rules_and_validation() {
    let _gate = gate().await;
    ratelimit::install(RatelimitPolicy::disabled());
    let (_dir, state) = new_state().await;
    let router = build_router(state);

    // test_register_short_username / short_password / long_username
    assert_eq!(
        call(
            &router,
            post_json(
                "/api/auth/register",
                json!({ "username": "a", "password": "secret123" }),
                None,
            ),
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        call(
            &router,
            post_json(
                "/api/auth/register",
                json!({ "username": "alice", "password": "123" }),
                None,
            ),
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    let long_username = "x".repeat(51);
    assert_eq!(
        call(
            &router,
            post_json(
                "/api/auth/register",
                json!({ "username": long_username, "password": "secret123" }),
                None,
            ),
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );

    // 自助注册默认开放：第一个注册者也与后来者一致，默认为「操作员」，不授予管理员。
    let (status, _, body) = call(
        &router,
        post_json(
            "/api/auth/register",
            json!({ "username": "alice", "password": "secret123" }),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(json_body(&body)["roles"][0], "operator");

    // 已有用户后仍允许自助注册（操作员权限）。
    let (status, _, body) = call(
        &router,
        post_json(
            "/api/auth/register",
            json!({ "username": "bob", "password": "secret123" }),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(json_body(&body)["roles"][0], "operator");

    // 重复用户名返回 409（与组织/规则一致）。
    assert_eq!(
        call(
            &router,
            post_json(
                "/api/auth/register",
                json!({ "username": "bob", "password": "secret123" }),
                None,
            ),
        )
        .await
        .0,
        StatusCode::CONFLICT
    );

    // 内置管理员用户名保留，不允许通过注册抢占。
    assert_eq!(
        call(
            &router,
            post_json(
                "/api/auth/register",
                json!({ "username": "fireadmin", "password": "secret123" }),
                None,
            ),
        )
        .await
        .0,
        StatusCode::CONFLICT
    );

    // 运维显式关闭后拒绝注册。
    let _env = EnvVarGuard::set("SECURITY_DISABLE_REGISTRATION", "1");
    assert_eq!(
        call(
            &router,
            post_json(
                "/api/auth/register",
                json!({ "username": "carol", "password": "secret123" }),
                None,
            ),
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn user_cannot_access_other_users_task_or_media() {
    let _gate = gate().await;
    ratelimit::install(RatelimitPolicy::disabled());
    let (_dir, state) = new_state().await;

    seed_user(&state, "ua", "alice").await;
    seed_user(&state, "ub", "bob").await;
    // 新库默认第一个用户是系统管理员；本用例验证普通用户的越权边界，
    // 显式降级为 viewer（最小权限）。
    let users = fg_store::repo::UserRepository::from_database(state.pool.clone());
    users
        .update_access("ua", "", "viewer")
        .await
        .expect("设置 A 为 viewer");
    users
        .update_access("ub", "", "viewer")
        .await
        .expect("设置 B 为 viewer");
    seed_model(&state, "ma", "ua").await;
    seed_model(&state, "mb", "ub").await;
    seed_task(&state, "task-a", "ua", "ma").await;
    seed_task(&state, "task-b", "ub", "mb").await;

    let secret = state.cfg.secret_key.clone();
    let token_a = create_token("ua", "alice", &secret, 60).expect("签发 A token");
    let router = build_router(state.clone());

    // 本人任务可访问。
    assert_eq!(
        call(
            &router,
            get("/api/tasks/task-a/detection-records", Some(&token_a))
        )
        .await
        .0,
        StatusCode::OK
    );

    // 他人任务接口：404（不暴露存在性）。
    for uri in [
        "/api/tasks/task-b/detection-records",
        "/api/tasks/task-b/videos",
        "/api/tasks/task-b/result",
    ] {
        let (status, _, body) = call(&router, get(uri, Some(&token_a))).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri} 应拒绝访问: {body}");
    }

    // 媒体 Cookie 通道：本人 404（文件不存在但鉴权通过），他人 403。
    assert_eq!(
        call(
            &router,
            get_with_cookie("/storage/task-a/stream_annotated.m3u8", &token_a)
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        call(
            &router,
            get_with_cookie("/storage/task-b/stream_annotated.m3u8", &token_a)
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(
            &router,
            get_with_cookie("/results/ub/task-b/annotated_1.png", &token_a)
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );

    // 访问 token 不能作为 ?token=（长期 JWT 禁止进 URL）。
    assert_eq!(
        call(
            &router,
            get(
                &format!("/storage/task-a/stream_annotated.m3u8?token={token_a}"),
                None
            ),
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );

    // 60 秒媒体票据：本人可用，他人 403。
    let (status, _, body) = call(
        &router,
        post_empty("/api/auth/media-ticket", Some(&token_a)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let ticket = json_body(&body)["ticket"]
        .as_str()
        .expect("缺少媒体票据")
        .to_string();
    assert_eq!(
        call(
            &router,
            get(
                &format!("/storage/task-a/stream_annotated.m3u8?token={ticket}"),
                None
            ),
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        call(
            &router,
            get(
                &format!("/storage/task-b/stream_annotated.m3u8?token={ticket}"),
                None
            ),
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );

    // 审计查询需要 AuditRead；viewer 不具备，返回 403（RBAC 生效后的合理行为）。
    assert_eq!(
        call(&router, get("/api/audit-logs", Some(&token_a)))
            .await
            .0,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn webrtc_stream_name_and_heartbeat_require_login() {
    let _gate = gate().await;
    ratelimit::install(RatelimitPolicy::disabled());
    let (_dir, state) = new_state().await;

    seed_user(&state, "ua", "alice").await;
    seed_user(&state, "ub", "bob").await;
    seed_model(&state, "ma", "ua").await;
    seed_model(&state, "mb", "ub").await;
    seed_task(&state, "task-a", "ua", "ma").await;
    seed_task(&state, "task-b", "ub", "mb").await;

    let secret = state.cfg.secret_key.clone();
    let token_a = create_token("ua", "alice", &secret, 60).expect("签发 A token");
    let router = build_router(state);

    // 未登录心跳不再续命。
    assert_eq!(
        call(&router, post_empty("/api/heartbeat", None)).await.0,
        StatusCode::UNAUTHORIZED
    );
    // 登录心跳保持原有响应字段。
    let (status, _, body) = call(&router, post_empty("/api/heartbeat", Some(&token_a))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let value = json_body(&body);
    for key in ["ok", "keep_alive", "busy", "idle_timeout_secs"] {
        assert!(value.get(key).is_some(), "心跳响应缺少字段 {key}: {body}");
    }

    // 非法 stream 名（路径穿越/任意 MediaMTX 路径）直接拒绝。
    for bad in [
        "anything",
        "fg_task-a",
        "fg_task-a_hls",
        "fg__rgb",
        "fg_a/../b_rgb",
    ] {
        let uri = format!("/api/webrtc?stream={bad}");
        assert_eq!(
            call(&router, post_empty(&uri, Some(&token_a))).await.0,
            StatusCode::BAD_REQUEST,
            "非法 stream 名 {bad} 应被拒绝"
        );
    }

    // 借代理访问他人任务被拒绝。
    assert_eq!(
        call(
            &router,
            post_empty("/api/webrtc?stream=fg_task-b_rgb", Some(&token_a))
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    // 不存在的任务返回 404。
    assert_eq!(
        call(
            &router,
            post_empty("/api/webrtc?stream=fg_missing_rgb", Some(&token_a))
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn login_lockout_after_failures() {
    let _gate = gate().await;
    let mut policy = RatelimitPolicy::disabled();
    policy.enabled = true;
    policy.login_max_failures = 5;
    policy.login_window = Duration::from_secs(60);
    policy.login_lock = Duration::from_secs(60);
    policy.register_max = 2;
    policy.register_window = Duration::from_secs(60);
    ratelimit::install(policy);

    let (_dir, state) = new_state().await;
    let router = build_router(state);

    assert_eq!(
        call(
            &router,
            post_json(
                "/api/auth/register",
                json!({ "username": "alice", "password": "secret123" }),
                None,
            ),
        )
        .await
        .0,
        StatusCode::CREATED
    );

    // 前 5 次失败仍返回 401，第 6 次进入锁定。
    for attempt in 1..=5 {
        let (status, _, body) = call(
            &router,
            post_json(
                "/api/auth/login",
                json!({ "username": "alice", "password": "wrong-pass" }),
                None,
            ),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "第 {attempt} 次失败: {body}"
        );
    }
    let (status, headers, body) = call(
        &router,
        post_json(
            "/api/auth/login",
            json!({ "username": "alice", "password": "wrong-pass" }),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::LOCKED, "{body}");
    assert!(
        headers.get(header::RETRY_AFTER).is_some(),
        "缺少 Retry-After"
    );
    assert!(
        json_body(&body).get("retry_after_secs").is_some(),
        "锁定响应应给出 retry_after_secs: {body}"
    );

    // 锁定期间即使密码正确也拒绝。
    assert_eq!(
        call(
            &router,
            post_json(
                "/api/auth/login",
                json!({ "username": "alice", "password": "secret123" }),
                None,
            ),
        )
        .await
        .0,
        StatusCode::LOCKED
    );

    // 注册限流：本测试已注册 1 次，放开匿名注册后再允许 1 次，第 3 次触发 429。
    let _env = EnvVarGuard::set("SECURITY_ALLOW_REGISTRATION", "1");
    assert_eq!(
        call(
            &router,
            post_json(
                "/api/auth/register",
                json!({ "username": "bob", "password": "secret123" }),
                None,
            ),
        )
        .await
        .0,
        StatusCode::CREATED
    );
    let (status, _, body) = call(
        &router,
        post_json(
            "/api/auth/register",
            json!({ "username": "carol", "password": "secret123" }),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
}

#[tokio::test]
async fn notifications_are_isolated_per_user() {
    let _gate = gate().await;
    ratelimit::install(RatelimitPolicy::disabled());
    let (_dir, state) = new_state().await;

    seed_user(&state, "ua", "alice").await;
    seed_user(&state, "ub", "bob").await;
    seed_model(&state, "ma", "ua").await;
    seed_model(&state, "mb", "ub").await;
    seed_task(&state, "task-a", "ua", "ma").await;
    seed_task(&state, "task-b", "ub", "mb").await;

    let mut rx_a = state.bus.subscribe("notifications:ua");
    let mut rx_b = state.bus.subscribe("notifications:ub");

    state.engine.broadcast_status("task-b", "running", "");

    let received = tokio::time::timeout(Duration::from_secs(2), rx_b.recv())
        .await
        .expect("B 应收到自己的任务状态")
        .expect("B 的消息应可读");
    assert_eq!(received["task_id"], "task-b");

    let leaked = tokio::time::timeout(Duration::from_millis(400), rx_a.recv()).await;
    assert!(leaked.is_err(), "用户 A 不应收到用户 B 的任务通知");
}

/// P-B11：`tasks.model_id` 列已删除，API 兼容字段必须由主模型绑定派生。
#[tokio::test]
async fn task_api_derives_model_id_from_primary_binding() {
    let _gate = gate().await;
    ratelimit::install(RatelimitPolicy::disabled());
    let (_dir, state) = new_state().await;

    seed_user(&state, "ua", "alice").await;
    seed_model(&state, "ma", "ua").await;
    seed_model(&state, "mb", "ua").await;
    seed_task(&state, "task-a", "ua", "ma").await;
    // 追加第二模型：主模型仍应是 order_index 最小的 ma。
    fg_store::repo::TaskRepository::from_database(state.pool.clone())
        .insert_task_model(
            "task-a-second",
            "task-a",
            "mb",
            1.0,
            "{}",
            "[]",
            1,
            1_767_225_600_000,
        )
        .await
        .expect("写入第二模型");

    let token = create_token("ua", "alice", &state.cfg.secret_key, 60).expect("签发 token");
    let router = build_router(state.clone());

    let (status, _, body) = call(&router, get("/api/tasks", Some(&token))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let payload = json_body(&body);
    let items = payload["items"].as_array().expect("items 数组");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["model_id"], "ma", "列表 model_id 必须是主模型");
    assert_eq!(items[0]["model_name"], "ma");

    let (status, _, body) = call(&router, get("/api/tasks/task-a", Some(&token))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let detail = json_body(&body);
    assert_eq!(detail["model_id"], "ma", "详情 model_id 必须与列表一致");
    assert_eq!(detail["task_models"].as_array().map(|v| v.len()), Some(2));

    // 无绑定任务：字段仍存在，值为空字符串（前端依赖该字段判断）。
    fg_store::repo::TaskRepository::from_database(state.pool.clone())
        .insert_task(&fg_store::repo::NewTask {
            id: "task-empty",
            user_id: "ua",
            name: "task-empty",
            task_type: "stream",
            input_types: "rgb",
            source_type: "rtsp",
            description: "",
            detection_config: "{}",
            use_gpu: 0,
            org_id: "",
            tenant_id: "",
            created_at: 1_767_225_600_000,
        })
        .await
        .expect("写入无模型任务");
    let (status, _, body) = call(&router, get("/api/tasks/task-empty", Some(&token))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(json_body(&body)["model_id"], "");
}

#[tokio::test]
async fn builtin_admin_is_seeded_and_can_manage_users() {
    let _gate = gate().await;
    ratelimit::install(RatelimitPolicy::disabled());
    let (_dir, state) = new_state().await;
    // 服务启动装配时会异步补建内置超管；测试里直接调用同一函数并等待完成。
    assert!(fg_server::auth::ensure_builtin_admin(&state).await);
    // 幂等：重复调用不会重建或覆盖。
    assert!(!fg_server::auth::ensure_builtin_admin(&state).await);

    let router = build_router(state);
    let (status, _, body) = call(
        &router,
        post_json(
            "/api/auth/login",
            json!({ "username": "fireadmin", "password": "fireadmin" }),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let token = json_body(&body)["access_token"]
        .as_str()
        .expect("登录响应缺少 access_token")
        .to_string();

    // 内置账号具备系统管理员角色，可访问用户管理接口。
    let (status, _, body) = call(&router, get("/api/auth/me", Some(&token))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["roles"][0], "system_admin");

    let (status, _, _) = call(&router, get("/api/users", Some(&token))).await;
    assert_eq!(status, StatusCode::OK);

    // 自助注册的普通账号默认是操作员：能看告警规则，但不能管理用户。
    assert_eq!(
        call(
            &router,
            post_json(
                "/api/auth/register",
                json!({ "username": "operator1", "password": "secret123" }),
                None,
            ),
        )
        .await
        .0,
        StatusCode::CREATED
    );
    let (status, _, body) = call(
        &router,
        post_json(
            "/api/auth/login",
            json!({ "username": "operator1", "password": "secret123" }),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let op_token = json_body(&body)["access_token"]
        .as_str()
        .expect("登录响应缺少 access_token")
        .to_string();
    assert_eq!(
        call(&router, get("/api/rules", Some(&op_token))).await.0,
        StatusCode::OK
    );
    assert_eq!(
        call(&router, get("/api/alerts", Some(&op_token))).await.0,
        StatusCode::OK
    );
    assert_eq!(
        call(&router, get("/api/users", Some(&op_token))).await.0,
        StatusCode::FORBIDDEN
    );
    let (status, _, body) = call(&router, get("/api/system/info", Some(&op_token))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(json_body(&body)["worker_scheduling"], false);
}
