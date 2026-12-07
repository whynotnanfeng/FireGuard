//! RBAC / 组织 / 审计链 / OIDC 接线测试（M5-03 / M5-04）。
//!
//! 全部使用真实临时 SQLite + `build_router` + `tower::ServiceExt::oneshot`；
//! OIDC 用 `std::net::TcpListener` 起本地 mock IdP，不访问外网。

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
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
use fg_server::auth::{create_token, decode_token};
use fg_server::ratelimit::{self, RatelimitPolicy};
use fg_server::routes::build_router;
use fg_store::audit::{AuditEntry, AuditRepository};
use fg_store::repo::{OrgRepository, TaskRepository, UserRepository};

/// 环境变量与全局限流器都是进程级状态，测试统一串行。
static GATE: Mutex<()> = Mutex::const_new(());

async fn gate() -> MutexGuard<'static, ()> {
    GATE.lock().await
}

const NOW: &str = "2026-01-01 00:00:00";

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

/// 创建用户并分配组织/角色；返回该用户的访问 token。
async fn seed_user(
    state: &AppState,
    id: &str,
    username: &str,
    org_id: &str,
    roles: &str,
) -> String {
    let repo = UserRepository::from_database(state.pool.clone());
    repo.insert(id, username, "not-a-real-hash", NOW)
        .await
        .expect("写入用户");
    repo.update_access(id, org_id, roles)
        .await
        .expect("分配角色");
    create_token(id, username, &state.cfg.secret_key, 60).expect("签发 token")
}

async fn seed_org(state: &AppState, id: &str, name: &str, parent_id: &str) {
    OrgRepository::from_database(state.pool.clone())
        .upsert(&fg_store::models::OrgRow {
            id: id.to_string(),
            name: name.to_string(),
            parent_id: parent_id.to_string(),
            tenant_id: String::new(),
            created_at: NOW.to_string(),
        })
        .await
        .expect("写入组织");
}

async fn seed_task(state: &AppState, id: &str, user_id: &str, org_id: &str) {
    TaskRepository::from_database(state.pool.clone())
        .insert_task(&fg_store::repo::NewTask {
            id,
            user_id,
            name: id,
            task_type: "stream",
            input_types: "rgb",
            source_type: "rtsp",
            description: "",
            detection_config: "{}",
            use_gpu: 0,
            org_id,
            tenant_id: "",
            created_at: NOW,
        })
        .await
        .expect("写入任务");
}

// ------------------------------------------------------------------ RBAC 矩阵

#[tokio::test]
async fn rbac_matrix_by_role() {
    let _gate = gate().await;
    ratelimit::install(RatelimitPolicy::disabled());
    let (_dir, state) = new_state().await;
    let router = build_router(state.clone());

    let admin = seed_user(&state, "u-admin", "admin", "", "system_admin").await;
    let viewer = seed_user(&state, "u-viewer", "viewer", "", "viewer").await;
    let auditor = seed_user(&state, "u-audit", "auditor", "", "audit_admin").await;
    let operator = seed_user(&state, "u-op", "operator", "", "operator").await;

    // (method, uri, body) × 期望状态（仅断言 200/403 两档）。
    let checks: &[(&str, &str, Option<Value>, [&str; 3])] = &[
        // 只读任务：viewer/operator/auditor? auditor 无 TaskRead。
        ("GET", "/api/tasks", None, ["ok", "ok", "deny"]),
        ("GET", "/api/rules", None, ["ok", "ok", "deny"]),
        // 写规则：只有 system_admin（viewer 无 RuleWrite）。
        (
            "PUT",
            "/api/rules",
            Some(json!({"rules": []})),
            ["ok", "deny", "deny"],
        ),
        // 用户管理：仅 system_admin。
        ("GET", "/api/users", None, ["ok", "deny", "deny"]),
        // 审计读取：只有 audit_admin（以及 system_admin）。
        ("GET", "/api/audit-logs", None, ["ok", "deny", "ok"]),
        ("GET", "/api/audit-logs/verify", None, ["ok", "deny", "ok"]),
    ];
    let tokens: [(&str, &str); 3] = [
        ("system_admin", &admin),
        ("viewer", &viewer),
        ("audit_admin", &auditor),
    ];
    for (method, uri, body, expected) in checks {
        for (index, (role, token)) in tokens.iter().enumerate() {
            let (status, _, response) =
                call(&router, request(method, uri, Some(token), body.clone())).await;
            match expected[index] {
                "ok" => assert_ne!(
                    status,
                    StatusCode::FORBIDDEN,
                    "{role} {method} {uri} 不应被 403 拒绝: {response}"
                ),
                _ => {
                    assert_eq!(
                        status,
                        StatusCode::FORBIDDEN,
                        "{role} {method} {uri} 应被 403 拒绝: {response}"
                    );
                    assert!(
                        response.contains("权限不足"),
                        "403 响应应包含动作名: {response}"
                    );
                }
            }
        }
    }

    // operator 可以读任务（不是 403），但不能写规则。
    assert_ne!(
        call(&router, request("GET", "/api/tasks", Some(&operator), None))
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(
            &router,
            request(
                "PUT",
                "/api/rules",
                Some(&operator),
                Some(json!({"rules": []}))
            )
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
}

// ---------------------------------------------------------------- 数据范围过滤

#[tokio::test]
async fn data_scope_filters_tasks_by_org() {
    let _gate = gate().await;
    ratelimit::install(RatelimitPolicy::disabled());
    let (_dir, state) = new_state().await;
    let router = build_router(state.clone());

    seed_org(&state, "org-a", "A", "").await;
    seed_org(&state, "org-b", "B", "").await;
    // 组织树必须恰好一个根；把 org-b 挂到 org-a 之下。
    seed_org(&state, "org-b", "B", "org-a").await;

    let admin = seed_user(&state, "u-admin", "admin", "", "system_admin").await;
    let org_admin = seed_user(&state, "u-org", "orgadmin", "org-a", "org_admin").await;
    let viewer_a = seed_user(&state, "u-va", "viewer-a", "org-a", "viewer").await;
    let viewer_b = seed_user(&state, "u-vb", "viewer-b", "org-b", "viewer").await;

    seed_task(&state, "task-a", "u-va", "org-a").await;
    seed_task(&state, "task-b", "u-vb", "org-b").await;

    let ids = |body: &str| -> Vec<String> {
        json_body(body)["items"]
            .as_array()
            .expect("items")
            .iter()
            .map(|item| item["id"].as_str().unwrap_or_default().to_string())
            .collect()
    };

    let (_, _, body) = call(&router, request("GET", "/api/tasks", Some(&admin), None)).await;
    let all = ids(&body);
    assert!(all.contains(&"task-a".to_string()) && all.contains(&"task-b".to_string()));

    let (_, _, body) = call(
        &router,
        request("GET", "/api/tasks", Some(&org_admin), None),
    )
    .await;
    let subtree = ids(&body);
    assert!(subtree.contains(&"task-a".to_string()));
    assert!(
        subtree.contains(&"task-b".to_string()),
        "org-a 子树包含 org-b"
    );

    // viewer 为 Own 范围：只能看到自己创建的任务。
    let (_, _, body) = call(&router, request("GET", "/api/tasks", Some(&viewer_a), None)).await;
    assert_eq!(ids(&body), vec!["task-a".to_string()]);

    // viewer_b 在自己的组织里也只能看到自己创建的任务（Own 范围）。
    let (_, _, body) = call(&router, request("GET", "/api/tasks", Some(&viewer_b), None)).await;
    assert_eq!(ids(&body), vec!["task-b".to_string()]);

    // 详情同样按数据范围收窄：viewer_a 看不到 task-b。
    assert_eq!(
        call(
            &router,
            request("GET", "/api/tasks/task-b", Some(&viewer_a), None)
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_ne!(
        call(
            &router,
            request("GET", "/api/tasks/task-b", Some(&admin), None)
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
}

// ------------------------------------------------------------ 用户 / 组织 API

#[tokio::test]
async fn users_and_organizations_api() {
    let _gate = gate().await;
    ratelimit::install(RatelimitPolicy::disabled());
    let (_dir, state) = new_state().await;
    let router = build_router(state.clone());

    let admin = seed_user(&state, "u-admin", "admin", "", "system_admin").await;
    let target = seed_user(&state, "u-target", "target", "", "viewer").await;
    assert!(!target.is_empty());

    // 创建根组织与子组织。
    assert_eq!(
        call(
            &router,
            request(
                "PUT",
                "/api/organizations",
                Some(&admin),
                Some(json!({"id": "org-root", "name": "总部"})),
            )
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        call(
            &router,
            request(
                "PUT",
                "/api/organizations",
                Some(&admin),
                Some(json!({"id": "org-child", "name": "分部", "parent_id": "org-root"})),
            )
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, _, body) = call(
        &router,
        request("GET", "/api/organizations", Some(&admin), None),
    )
    .await;
    assert_eq!(
        json_body(&body)["items"].as_array().map(|v| v.len()),
        Some(2)
    );

    // 有子节点时删除返回 409。
    assert_eq!(
        call(
            &router,
            request("DELETE", "/api/organizations/org-root", Some(&admin), None)
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        call(
            &router,
            request("DELETE", "/api/organizations/org-child", Some(&admin), None)
        )
        .await
        .0,
        StatusCode::OK
    );

    // 用户列表不得包含 password_hash。
    let (_, _, body) = call(&router, request("GET", "/api/users", Some(&admin), None)).await;
    let users = json_body(&body);
    assert_eq!(users["total"].as_i64(), Some(2));
    for item in users["items"].as_array().expect("items") {
        assert!(item.get("password_hash").is_none());
    }

    // 角色 + 组织分配。
    assert_eq!(
        call(
            &router,
            request(
                "PUT",
                "/api/users/u-target/access",
                Some(&admin),
                Some(json!({"org_id": "org-root", "roles": ["operator"]})),
            )
        )
        .await
        .0,
        StatusCode::OK
    );

    // 三员分立：系统管理员 + 审计管理员并存被拒绝。
    assert_eq!(
        call(
            &router,
            request(
                "PUT",
                "/api/users/u-target/access",
                Some(&admin),
                Some(json!({"org_id": "org-root", "roles": ["system_admin", "audit_admin"]})),
            )
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    // 未知角色代码。
    assert_eq!(
        call(
            &router,
            request(
                "PUT",
                "/api/users/u-target/access",
                Some(&admin),
                Some(json!({"roles": ["wizard"]})),
            )
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    // 组织不存在。
    assert_eq!(
        call(
            &router,
            request(
                "PUT",
                "/api/users/u-target/access",
                Some(&admin),
                Some(json!({"org_id": "missing", "roles": ["viewer"]})),
            )
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
}

// -------------------------------------------------------------- 审计链校验

#[tokio::test]
async fn audit_chain_detects_tampering() {
    let _gate = gate().await;
    ratelimit::install(RatelimitPolicy::disabled());
    let (_dir, state) = new_state().await;
    let router = build_router(state.clone());

    let admin = seed_user(&state, "u-admin", "admin", "", "system_admin").await;
    let repo = AuditRepository::from_database(state.pool.clone());
    for (id, ts) in [("a1", 100_i64), ("a2", 200)] {
        repo.insert(&AuditEntry {
            id: id.to_string(),
            occurred_at_ms: ts,
            user_id: "u-admin".to_string(),
            username: "admin".to_string(),
            action: "test".to_string(),
            resource: "unit".to_string(),
            detail: "ok".to_string(),
            ip: "127.0.0.1".to_string(),
            result: "success".to_string(),
            ..Default::default()
        })
        .await
        .expect("写入审计");
    }

    let (status, _, body) = call(
        &router,
        request("GET", "/api/audit-logs/verify", Some(&admin), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let value = json_body(&body);
    assert_eq!(value["ok"], true);
    assert_eq!(
        value["tampered_positions"].as_array().map(|v| v.len()),
        Some(0)
    );

    // 直接改库模拟篡改：重新计算摘要会不一致。
    let pool = state.pool.as_sqlite().expect("SQLite 测试库").clone();
    sqlx::query("UPDATE audit_logs SET detail = 'tampered' WHERE id = 'a1'")
        .execute(&pool)
        .await
        .expect("篡改审计");
    let (status, _, body) = call(
        &router,
        request("GET", "/api/audit-logs/verify", Some(&admin), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let value = json_body(&body);
    assert_eq!(value["ok"], false);
    let positions = value["tampered_positions"]
        .as_array()
        .expect("tampered_positions");
    assert!(
        positions.contains(&json!(0)),
        "篡改位置必须包含首条: {value}"
    );
    pool.close().await;
}

// ----------------------------------------------------------------- OIDC / SSO

struct EnvGuard {
    saved: Vec<(&'static str, Option<String>)>,
}

impl EnvGuard {
    fn set(pairs: &[(&'static str, Option<&str>)]) -> Self {
        let saved = pairs
            .iter()
            .map(|(key, value)| {
                let old = std::env::var(key).ok();
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
                (*key, old)
            })
            .collect();
        Self { saved }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, old) in &self.saved {
            match old {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
}

/// 本地 mock IdP：只实现 discovery / token / userinfo 三个端点。
struct MockIdp {
    issuer: String,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockIdp {
    fn start(email: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("绑定 mock IdP");
        listener.set_nonblocking(true).expect("设置非阻塞");
        let issuer = format!("http://{}", listener.local_addr().expect("本地地址"));
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let issuer_for_thread = issuer.clone();
        let email = email.to_string();
        let handle = thread::spawn(move || {
            while !flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        // Windows 上 accept 出的 socket 会继承监听器的非阻塞模式，
                        // 读取半包时直接 WouldBlock 会让响应为空（OIDC 用例偶发 502）。
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut data = Vec::new();
                        let mut buf = [0u8; 2048];
                        loop {
                            match stream.read(&mut buf) {
                                Ok(0) => break,
                                Ok(n) => {
                                    data.extend_from_slice(&buf[..n]);
                                    if data.windows(4).any(|w| w == b"\r\n\r\n") {
                                        break;
                                    }
                                }
                                Err(_) => break,
                            }
                        }
                        let text = String::from_utf8_lossy(&data);
                        let path = text
                            .lines()
                            .next()
                            .unwrap_or_default()
                            .split_whitespace()
                            .nth(1)
                            .unwrap_or_default()
                            .to_string();
                        let body = if path.starts_with("/.well-known/openid-configuration") {
                            json!({
                                "issuer": issuer_for_thread,
                                "authorization_endpoint": format!("{issuer_for_thread}/authorize"),
                                "token_endpoint": format!("{issuer_for_thread}/token"),
                                "userinfo_endpoint": format!("{issuer_for_thread}/userinfo"),
                                "token_endpoint_auth_methods_supported": ["client_secret_post"],
                            })
                            .to_string()
                        } else if path.starts_with("/token") {
                            json!({"access_token": "mock-access-token"}).to_string()
                        } else if path.starts_with("/userinfo") {
                            json!({
                                "sub": "external-1",
                                "email": email,
                                "preferred_username": email,
                            })
                            .to_string()
                        } else {
                            "{}".to_string()
                        };
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(response.as_bytes());
                    }
                    Err(ref err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            issuer,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for MockIdp {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn query_param(location: &str, name: &str) -> Option<String> {
    let query = location.split('?').nth(1)?;
    for pair in query.split('&') {
        if let Some(value) = pair.strip_prefix(&format!("{name}=")) {
            return Some(value.to_string());
        }
    }
    None
}

#[tokio::test]
async fn oidc_unconfigured_returns_501() {
    let _gate = gate().await;
    ratelimit::install(RatelimitPolicy::disabled());
    let (_dir, state) = new_state().await;
    let router = build_router(state);
    let _env = EnvGuard::set(&[
        ("OIDC_ISSUER", None),
        ("OIDC_CLIENT_ID", None),
        ("OIDC_CLIENT_SECRET", None),
        ("OIDC_REDIRECT_URI", None),
    ]);
    let (status, _, body) = call(&router, request("GET", "/api/auth/oidc/start", None, None)).await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{body}");
    assert!(body.contains("OIDC"), "{body}");
}

#[tokio::test]
async fn oidc_login_flow_against_mock_idp() {
    let _gate = gate().await;
    ratelimit::install(RatelimitPolicy::disabled());
    let (_dir, state) = new_state().await;
    let router = build_router(state.clone());

    let idp = MockIdp::start("alice@example.com");
    let _env = EnvGuard::set(&[
        ("OIDC_ISSUER", Some(idp.issuer.as_str())),
        ("OIDC_CLIENT_ID", Some("fg-client")),
        ("OIDC_CLIENT_SECRET", Some("fg-secret")),
        ("OIDC_REDIRECT_URI", Some("http://127.0.0.1/callback")),
        ("OIDC_AUTO_PROVISION", Some("1")),
    ]);

    // start：匿名拿到 302 与 state。
    let (status, headers, body) =
        call(&router, request("GET", "/api/auth/oidc/start", None, None)).await;
    assert_eq!(status, StatusCode::FOUND, "{body}");
    let location = headers
        .get(header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .expect("缺少 Location");
    assert!(location.starts_with(&format!("{}/authorize", idp.issuer)));
    assert!(query_param(location, "state").is_some(), "缺少 state");

    // state 不匹配必须被拒绝。
    assert_eq!(
        call(
            &router,
            request(
                "GET",
                "/api/auth/oidc/callback?code=abc&state=forged",
                None,
                None
            )
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );

    // 取一个新的 state 完成回调。
    let (_, headers, _) = call(&router, request("GET", "/api/auth/oidc/start", None, None)).await;
    let location = headers
        .get(header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .expect("缺少 Location")
        .to_string();
    let state_param = query_param(&location, "state").expect("缺少 state");
    assert!(!state_param.is_empty());

    let (status, headers, body) = call(
        &router,
        request(
            "GET",
            &format!("/api/auth/oidc/callback?code=abc&state={state_param}"),
            None,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        headers.get(header::SET_COOKIE).is_some(),
        "SSO 登录也要下发媒体 Cookie"
    );
    let value = json_body(&body);
    assert_eq!(value["result"], "sso");
    let token = value["access_token"].as_str().expect("缺少 access_token");
    let claims = decode_token(token, &state.cfg.secret_key).expect("本地 token 可解析");
    assert_eq!(
        claims.roles,
        vec!["viewer".to_string()],
        "自动创建按 viewer"
    );
    assert!(claims.org_id.is_none());

    // 新用户已落地本地库，且 /auth/me 返回同样角色。
    let (status, _, body) = call(&router, request("GET", "/api/auth/me", Some(token), None)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let me = json_body(&body);
    assert_eq!(me["username"], "alice@example.com");
    assert_eq!(me["roles"], json!(["viewer"]));

    // 审计记录 login / sso。
    let entries = AuditRepository::from_database(state.pool.clone())
        .list(50, 0)
        .await
        .expect("读取审计");
    assert!(
        entries
            .iter()
            .any(|entry| entry.action == "login" && entry.detail == "sso"),
        "SSO 登录必须写审计"
    );
}
