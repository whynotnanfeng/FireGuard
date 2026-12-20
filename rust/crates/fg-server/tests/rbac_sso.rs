//! RBAC / 组织 / 审计链 / OIDC 接线测试。
//!
//! 全部使用真实临时 SQLite + `build_router` + `tower::ServiceExt::oneshot`；
//! OIDC 用 `std::net::TcpListener` 起本地 mock IdP，不访问外网。

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::thread;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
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

const NOW: i64 = 1_767_225_600_000;

/// 仅用于测试签名的 RSA 私钥（PKCS#8）；不得用于生产。
const TEST_RSA_PRIVATE_KEY_PEM: &str = r#"-----BEGIN PRIVATE KEY-----
MIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKgwggSkAgEAAoIBAQCoIc5l9LEbzeyW
2PTYdv4jQ1NnihiRNatASWEQ/AuaOa0afrTHrGplCjhh7qPc0AnteHzJ+vnQhnA5
IrMwuEkE1/ELbHbtOwO6K9vbQB4dxdquYLL3wFyoi809SKFeC866CTtIRys6P2IN
f4xhDMFhgQqIDYush4aztW8rBz4cLx5Rl1iit4AzsyeCuGtw1sx9dus3paguB5pt
D1JY3iB+klYxBrxcNC6M+Fq/fktLMTz697eRa1JJIThEHsFiZVkyRYNmnlc1C7XO
TpjNPL8IVNYXIp2CM75w9+k57T6LGEG3uRC1yBa6gb00nyWKMmarm55tb8Ua0BiT
k97KQ3KhAgMBAAECggEAAtCZE+TRjm4ncjw/jNG2Lhk0v+NPHLxAfxmou+fvr5/x
qC5GS3WqoivWVzu6HNU9+06veSgKuhKMIFrBPlUxghjK7BvqDvf0V0/gFQw+YirO
NH9BiSC8dGUYdS3pJ18iJtlxd4ObLh/CSJ38bSIGvqGyT1DkaB8B6BznIkS+EJWe
6qm/ZoktqCgH11nfD1amBbO3zH43COq+ZHmElA8DHibEGThE67jMPpB9xEGapbBX
T6kMCjJUA8TcIF6qstgk9S5YjfSt+eLDxPsq6jOaKYQ/ZCMC7fPjW06jhjbYc8ut
eBQYAu4oc7Ohtd3TobpvzHdxWpVZDPAMx+EE0UzDaQKBgQDRXOWCTcvEPa5zS0u+
Rg+RNrWXlr9R6rMt50XSH+iluao3sN9eKVX+2ZSxxyuTIyqIAhNpkE/JT0bSUip1
36ZSe5Nm6Fpqjt4xiaNjs3WEIQOqHucqPetHdyMnp1MeAsttW3TQk6m27/dA4Txo
pQdJ4c46ry/FyTsjjItnMsNKOQKBgQDNla+Es3SC+22wRJirDqJSYXZ6xGjh5LFR
3Q9MswqmqcCK14Ych/WENEg8XsBX+te93gFzvEooy+sf2NzDKX/QTbCCtsVuvRWJ
Oiyi7+myKRDu5+S3vp+2XTJxrPVpz3YdKhQbfxsCQMuBSz1yMOTMm3iPxDEDovKw
20EyGF8LqQKBgQCjgGXoXjMM/ZK4jYwIe5R6tnwYd2zQX3cxGRVI5Qx+KEILngDC
+4siLO/X6pBYJzV25BAe98mnkFbht7NbPJ8aeVGDI2BBKXPSwgesvCDBYDsJZ3rm
XVbaB+uXczARFuOhcrQGk9sNd9fjfkL8Ai1wAH1bDSdE0kNyHrdbj6Q92QKBgFtU
FecDucy+WVom/xNuqtmiBno/asB/Ue6mH7fZCfBEFQ8Y87EVDRKwDy8SgKwU+WaV
i1uY1/ELteYt9tSUSP2GpdVL0KWDRl/yAgZYQh8tcyJOziJ6goUHHfO1/EgHK9eE
6+3TJ3J2ynEjtaZW5i2nG4XyiDuvVdUPcgUJIqARAoGBAI7Mk7bz3RGpguk3IPsm
XFLZsBEQWsKCbL4Ui/JjmmtVTDowGZQIjtqIjNwIIUB6wYERaHDWo14SqN6KCHEt
pdWZaq75FD5+dxzW6bN28rHZd5JuwCXgZsJlgxHV4en+h50WWT8P7XNdo5u+u3pO
lx/2sVG0mBxllZcs8iKvbv9N
-----END PRIVATE KEY-----"#;

/// 与上面的测试私钥配对的公钥 JWKS（kid = `test-key`）。
const TEST_JWKS_JSON: &str = r#"{"keys":[{"kty":"RSA","kid":"test-key","use":"sig","alg":"RS256","n":"qCHOZfSxG83sltj02Hb-I0NTZ4oYkTWrQElhEPwLmjmtGn60x6xqZQo4Ye6j3NAJ7Xh8yfr50IZwOSKzMLhJBNfxC2x27TsDuivb20AeHcXarmCy98BcqIvNPUihXgvOugk7SEcrOj9iDX-MYQzBYYEKiA2LrIeGs7VvKwc-HC8eUZdYoreAM7MngrhrcNbMfXbrN6WoLgeabQ9SWN4gfpJWMQa8XDQujPhav35LSzE8-ve3kWtSSSE4RB7BYmVZMkWDZp5XNQu1zk6YzTy_CFTWFyKdgjO-cPfpOe0-ixhBt7kQtcgWuoG9NJ8lijJmq5uebW_FGtAYk5PeykNyoQ","e":"AQAB"}]}"#;
const TEST_KEY_ID: &str = "test-key";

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
            created_at: NOW,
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
                "POST",
                "/api/organizations",
                Some(&admin),
                Some(json!({"id": "org-root", "name": "总部"})),
            )
        )
        .await
        .0,
        StatusCode::OK
    );
    // 重复 ID 必须冲突，不能静默覆盖已有组织。
    assert_eq!(
        call(
            &router,
            request(
                "POST",
                "/api/organizations",
                Some(&admin),
                Some(json!({"id": "org-root", "name": "重复总部"})),
            )
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        call(
            &router,
            request(
                "POST",
                "/api/organizations",
                Some(&admin),
                Some(json!({"id": "org-child", "name": "分部", "parent_id": "org-root"})),
            )
        )
        .await
        .0,
        StatusCode::OK
    );
    // 新建组织时 ID 留空由服务端生成；显式传入仍兼容。
    let (status, _, auto_body) = call(
        &router,
        request(
            "POST",
            "/api/organizations",
            Some(&admin),
            Some(json!({"name": "自动编号分部", "parent_id": "org-root"})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{auto_body}");
    let auto_org = json_body(&auto_body);
    let auto_org_id = auto_org["id"]
        .as_str()
        .expect("自动生成的组织 ID")
        .to_string();
    assert!(
        auto_org_id.starts_with("org_"),
        "自动组织 ID 应带 org_ 前缀: {auto_org_id}"
    );
    assert_eq!(auto_org["parent_id"], "org-root");
    assert_eq!(
        call(
            &router,
            request(
                "DELETE",
                &format!("/api/organizations/{auto_org_id}"),
                Some(&admin),
                None,
            )
        )
        .await
        .0,
        StatusCode::OK
    );

    // 更新走路径参数，ID 不可变。
    assert_eq!(
        call(
            &router,
            request(
                "PUT",
                "/api/organizations/org-child",
                Some(&admin),
                Some(json!({"id": "org-child", "name": "分部（改名）", "parent_id": "org-root"})),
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
    let items = json_body(&body)["items"].as_array().expect("items").clone();
    assert_eq!(
        items.iter().filter(|item| item["id"] == "org_root").count(),
        0,
        "默认根组织不应下发到组织列表"
    );
    // 原有的两个业务组织仍可见（首个顶层组织自动挂在隐藏根组织下）。
    assert_eq!(items.len(), 2);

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

    // 超级管理员身份只能系统内置：任何接口分配 system_admin 都被拒绝。
    assert_eq!(
        call(
            &router,
            request(
                "PUT",
                "/api/users/u-target/access",
                Some(&admin),
                Some(json!({"org_id": "org-root", "roles": ["system_admin"]})),
            )
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );

    // 多角色权限取并集：审计管理员与操作员并存是合法组合（不拒绝），任一角色授予的
    // 动作即生效——“无权限”不会抵消另一角色的“有权限”。
    let (status, _, body) = call(
        &router,
        request(
            "PUT",
            "/api/users/u-target/access",
            Some(&admin),
            Some(json!({"org_id": "org-root", "roles": ["audit_admin", "operator"]})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let combined = json_body(&body);
    assert_eq!(combined["roles"], json!(["audit_admin", "operator"]));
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

#[tokio::test]
async fn custom_roles_and_admin_delegation() {
    let _gate = gate().await;
    ratelimit::install(RatelimitPolicy::disabled());
    let (_dir, state) = new_state().await;
    let router = build_router(state.clone());

    let super_token = seed_user(&state, "u-root", "rootadmin", "", "system_admin").await;
    seed_org(&state, "org-root", "总部", "").await;
    seed_org(&state, "org-b", "一分部", "org-root").await;
    seed_org(&state, "org-c", "二分部", "org-root").await;
    let org_admin = seed_user(&state, "u-orgadmin", "orgadmin", "org-b", "org_admin").await;
    let operator = seed_user(&state, "u-op", "operator", "org-b", "operator").await;
    let viewer = seed_user(&state, "u-viewer", "viewer", "org-c", "viewer").await;

    // 超级管理员新建自定义角色（只能看任务与告警、不能管规则/用户）。
    let (status, _, body) = call(
        &router,
        request(
            "POST",
            "/api/roles",
            Some(&super_token),
            Some(json!({
                "code": "guard",
                "name": "门岗值班",
                "description": "只看任务与告警",
                "actions": ["task_read", "alert_read", "alert_ack"],
                "data_scope": "org_self"
            })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let role = json_body(&body);
    assert_eq!(role["builtin"], false);
    assert_eq!(role["code"], "guard");

    // 新建角色不传 code 时由服务端生成 role_ 前缀代码。
    let (status, _, body) = call(
        &router,
        request(
            "POST",
            "/api/roles",
            Some(&super_token),
            Some(json!({
                "name": "自动编号角色",
                "description": "不手填代码",
                "actions": ["task_read"],
                "data_scope": "org_self"
            })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let auto_role = json_body(&body);
    let auto_role_code = auto_role["code"]
        .as_str()
        .expect("自动生成的角色代码")
        .to_string();
    assert!(
        auto_role_code.starts_with("role_"),
        "自动角色代码应带 role_ 前缀: {auto_role_code}"
    );
    assert_eq!(auto_role["builtin"], false);
    assert_eq!(
        call(
            &router,
            request(
                "DELETE",
                &format!("/api/roles/{auto_role_code}"),
                Some(&super_token),
                None,
            )
        )
        .await
        .0,
        StatusCode::OK
    );

    // 内置角色只读：不能改、不能删。
    let (status, _, _) = call(
        &router,
        request(
            "PUT",
            "/api/roles/operator",
            Some(&super_token),
            Some(json!({"name": "改名", "actions": ["task_read"], "data_scope": "own"})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _, _) = call(
        &router,
        request("DELETE", "/api/roles/viewer", Some(&super_token), None),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // 把自定义角色分配给 operator 账号。
    let (status, _, body) = call(
        &router,
        request(
            "PUT",
            "/api/users/u-op/access",
            Some(&super_token),
            Some(json!({"org_id": "org-b", "roles": ["guard"]})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // 只含自定义角色的账号按自定义权限生效（不再默认附带 viewer 的读取规则权限）。
    assert_eq!(
        call(&router, request("GET", "/api/tasks", Some(&operator), None))
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        call(&router, request("GET", "/api/rules", Some(&operator), None))
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(
            &router,
            request("GET", "/api/alerts", Some(&operator), None)
        )
        .await
        .0,
        StatusCode::OK
    );

    // 角色仍被用户引用时不可删除；换回 viewer 后可删。
    let (status, _, _) = call(
        &router,
        request("DELETE", "/api/roles/guard", Some(&super_token), None),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _, _) = call(
        &router,
        request(
            "PUT",
            "/api/users/u-op/access",
            Some(&super_token),
            Some(json!({"org_id": "org-b", "roles": ["operator"]})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // 组织管理员（UserManage）只能分配非管理员角色，且不能越权/跨组织/动管理员。
    let (status, _, body) = call(
        &router,
        request(
            "PUT",
            "/api/users/u-op/access",
            Some(&org_admin),
            Some(json!({"org_id": "org-b", "roles": ["viewer"]})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // 不能授予管理员角色（安全管理员）。
    assert_eq!(
        call(
            &router,
            request(
                "PUT",
                "/api/users/u-op/access",
                Some(&org_admin),
                Some(json!({"org_id": "org-b", "roles": ["security_admin"]})),
            )
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    // 不能授予系统管理员。
    assert_eq!(
        call(
            &router,
            request(
                "PUT",
                "/api/users/u-op/access",
                Some(&org_admin),
                Some(json!({"org_id": "org-b", "roles": ["system_admin"]})),
            )
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    // 不能修改其他组织用户。
    assert_eq!(
        call(
            &router,
            request(
                "PUT",
                "/api/users/u-viewer/access",
                Some(&org_admin),
                Some(json!({"org_id": "org-c", "roles": ["viewer"]})),
            )
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    // 不能修改管理员账号。
    let _ = viewer;
    assert_eq!(
        call(
            &router,
            request(
                "PUT",
                "/api/users/u-root/access",
                Some(&org_admin),
                Some(json!({"org_id": "org-b", "roles": ["viewer"]})),
            )
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    // 内置超管角色固定为 system_admin：改角色被拒绝，但可设置所属组织。
    fg_server::auth::ensure_builtin_admin(&state).await;
    let (status, _, _) = call(
        &router,
        request(
            "PUT",
            "/api/users/builtin-fireadmin/access",
            Some(&super_token),
            Some(json!({"org_id": "org-root", "roles": ["viewer"]})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // 先以未归属组织状态创建任务，再把内置超管归入组织：历史游离任务随组织归位，
    // 同组织操作员即可看到共享任务。
    seed_task(&state, "task-fireadmin-orphan", "builtin-fireadmin", "").await;
    let (status, _, body) = call(
        &router,
        request(
            "PUT",
            "/api/users/builtin-fireadmin/access",
            Some(&super_token),
            Some(json!({"org_id": "org-b", "roles": ["system_admin"]})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let updated = json_body(&body);
    assert_eq!(updated["org_id"], "org-b");
    assert_eq!(updated["roles"], json!(["system_admin"]));
    let claimed = TaskRepository::from_database(state.pool.clone())
        .find("task-fireadmin-orphan")
        .await
        .expect("读取任务")
        .expect("任务存在");
    assert_eq!(claimed.org_id, "org-b");
    let (status, _, body) =
        call(&router, request("GET", "/api/tasks", Some(&operator), None)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let tasks = json_body(&body);
    assert!(
        tasks["items"]
            .as_array()
            .map(|items| items
                .iter()
                .any(|item| item["id"] == "task-fireadmin-orphan"))
            .unwrap_or(false),
        "同组织操作员应能看到内置超管归属组织后的任务: {tasks}"
    );

    // 内置角色不可被非超管新建/删除/修改：组织管理员没有 SystemManage，接口直接 403。
    assert_eq!(
        call(
            &router,
            request(
                "POST",
                "/api/roles",
                Some(&org_admin),
                Some(json!({"code": "hack", "name": "越权", "actions": ["system_manage"]})),
            )
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );

    // 数据范围层级：超级管理员建两个同动作、不同数据范围的自定义角色，
    // 组织管理员（org_subtree）只能授予自己的可见范围（org_self/own），
    // 不能授予不高于自身的 org_subtree 之外的范围（all）或超出范围的角色。
    for (code, scope) in [("scope_all", "all"), ("scope_sub", "org_subtree")] {
        let (status, _, body) = call(
            &router,
            request(
                "POST",
                "/api/roles",
                Some(&super_token),
                Some(json!({
                    "code": code,
                    "name": code,
                    "actions": ["task_read"],
                    "data_scope": scope
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    // org_admin 授予 org_self 角色（与操作员同范围）：允许。
    let (status, _, body) = call(
        &router,
        request(
            "PUT",
            "/api/users/u-op/access",
            Some(&org_admin),
            Some(json!({"org_id": "org-b", "roles": ["scope_sub"]})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // org_admin 不能授予 all 范围角色（越权）。
    let (status, _, _) = call(
        &router,
        request(
            "PUT",
            "/api/users/u-op/access",
            Some(&org_admin),
            Some(json!({"org_id": "org-b", "roles": ["scope_all"]})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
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
        Self::start_with_token(email, None)
    }

    /// `/token` 返回的 id_token 由共享槽位动态提供：测试在拿到 `/start` 下发的 nonce
    /// 之后才写入签名好的 token，因此不能在启动 mock 时固定。
    fn start_with_token(email: &str, id_token: Option<Arc<StdMutex<Option<String>>>>) -> Self {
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
                                "jwks_uri": format!("{issuer_for_thread}/jwks"),
                                "token_endpoint_auth_methods_supported": ["client_secret_post"],
                            })
                            .to_string()
                        } else if path.starts_with("/jwks") {
                            TEST_JWKS_JSON.to_string()
                        } else if path.starts_with("/token") {
                            let token = id_token.as_ref().and_then(|slot| {
                                slot.lock().unwrap_or_else(|err| err.into_inner()).clone()
                            });
                            match token {
                                Some(token) => json!({
                                    "access_token": "mock-access-token",
                                    "id_token": token,
                                })
                                .to_string(),
                                None => json!({"access_token": "mock-access-token"}).to_string(),
                            }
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
        ("OIDC_REQUIRE_ID_TOKEN", None),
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

// ------------------------------------------------------- OIDC id_token 验签

fn test_claims(issuer: &str, nonce: &str) -> Value {
    let now = chrono::Utc::now().timestamp();
    json!({
        "iss": issuer,
        "aud": "fg-client",
        "sub": "external-1",
        "email": "alice@example.com",
        "preferred_username": "alice",
        "nonce": nonce,
        "iat": now,
        "exp": now + 300,
    })
}

fn sign_rs256(claims: &Value, kid: &str) -> String {
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some(kid.to_string());
    let key =
        EncodingKey::from_rsa_pem(TEST_RSA_PRIVATE_KEY_PEM.as_bytes()).expect("加载测试 RSA 私钥");
    encode(&header, claims, &key).expect("签名 id_token")
}

fn sign_hs256(claims: &Value, kid: &str) -> String {
    let mut header = Header::new(Algorithm::HS256);
    header.kid = Some(kid.to_string());
    let key = EncodingKey::from_secret(b"test-secret");
    encode(&header, claims, &key).expect("签名 HS256 id_token")
}

fn tamper_signature(token: &str) -> String {
    let mut parts: Vec<String> = token.split('.').map(str::to_string).collect();
    if let Some(signature) = parts.get_mut(2) {
        if let Some(last) = signature.pop() {
            signature.push(if last == 'A' { 'B' } else { 'A' });
        }
    }
    parts.join(".")
}

fn set_oidc_env(idp: &MockIdp, require_id_token: bool) -> EnvGuard {
    EnvGuard::set(&[
        ("OIDC_ISSUER", Some(idp.issuer.as_str())),
        ("OIDC_CLIENT_ID", Some("fg-client")),
        ("OIDC_CLIENT_SECRET", Some("fg-secret")),
        ("OIDC_REDIRECT_URI", Some("http://127.0.0.1/callback")),
        ("OIDC_AUTO_PROVISION", Some("1")),
        (
            "OIDC_REQUIRE_ID_TOKEN",
            if require_id_token { Some("1") } else { None },
        ),
    ])
}

/// 发起 `/start` 并从 302 Location 中取出 state 与 nonce。
async fn oidc_start_state_nonce(router: &Router) -> (String, String) {
    let (status, headers, body) =
        call(router, request("GET", "/api/auth/oidc/start", None, None)).await;
    assert_eq!(status, StatusCode::FOUND, "{body}");
    let location = headers
        .get(header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .expect("缺少 Location")
        .to_string();
    let state = query_param(&location, "state").expect("缺少 state");
    let nonce = query_param(&location, "nonce").expect("缺少 nonce");
    (state, nonce)
}

async fn oidc_callback_with_state(router: &Router, state: &str) -> (StatusCode, String) {
    let (status, _headers, body) = call(
        router,
        request(
            "GET",
            &format!("/api/auth/oidc/callback?code=abc&state={state}"),
            None,
            None,
        ),
    )
    .await;
    (status, body)
}

/// 用 `build(issuer, nonce)` 生成 token，写入 mock 的 token 槽位并完成一次回调；
/// 断言被 401 拒绝且错误码稳定。
async fn rejected_login(
    router: &Router,
    idp: &MockIdp,
    token_slot: &Arc<StdMutex<Option<String>>>,
    build: impl FnOnce(&str, &str) -> String,
) -> String {
    let (state_param, nonce) = oidc_start_state_nonce(router).await;
    *token_slot.lock().unwrap_or_else(|err| err.into_inner()) = Some(build(&idp.issuer, &nonce));
    let (status, body) = oidc_callback_with_state(router, &state_param).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert!(body.contains("oidc_invalid_id_token"), "{body}");
    body
}

#[tokio::test]
async fn oidc_id_token_valid_login_uses_verified_claims() {
    let _gate = gate().await;
    ratelimit::install(RatelimitPolicy::disabled());
    let (_dir, state) = new_state().await;
    let router = build_router(state.clone());

    let token_slot = Arc::new(StdMutex::new(None));
    // userinfo 故意返回不同邮箱：身份必须来自已验签的 id_token。
    let idp = MockIdp::start_with_token("userinfo@example.com", Some(token_slot.clone()));
    let _env = set_oidc_env(&idp, false);

    let (state_param, nonce) = oidc_start_state_nonce(&router).await;
    let token = sign_rs256(&test_claims(&idp.issuer, &nonce), TEST_KEY_ID);
    *token_slot.lock().unwrap_or_else(|err| err.into_inner()) = Some(token);

    let (status, body) = oidc_callback_with_state(&router, &state_param).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let value = json_body(&body);
    assert_eq!(value["result"], "sso");
    assert_eq!(value["username"], "alice@example.com");
    let local = value["access_token"].as_str().expect("缺少 access_token");
    let local_claims = decode_token(local, &state.cfg.secret_key).expect("本地 token 可解析");
    assert_eq!(local_claims.roles, vec!["viewer".to_string()]);
}

#[tokio::test]
async fn oidc_id_token_rejects_invalid_tokens() {
    let _gate = gate().await;
    ratelimit::install(RatelimitPolicy::disabled());
    let (_dir, state) = new_state().await;
    let router = build_router(state.clone());

    let token_slot = Arc::new(StdMutex::new(None));
    let idp = MockIdp::start_with_token("userinfo@example.com", Some(token_slot.clone()));
    let _env = set_oidc_env(&idp, false);

    // 签名被篡改。
    rejected_login(&router, &idp, &token_slot, |issuer, nonce| {
        tamper_signature(&sign_rs256(&test_claims(issuer, nonce), TEST_KEY_ID))
    })
    .await;
    // kid 不在 JWKS 中。
    rejected_login(&router, &idp, &token_slot, |issuer, nonce| {
        sign_rs256(&test_claims(issuer, nonce), "unknown-kid")
    })
    .await;
    // aud 不匹配。
    rejected_login(&router, &idp, &token_slot, |issuer, nonce| {
        let mut claims = test_claims(issuer, nonce);
        claims["aud"] = json!("other-client");
        sign_rs256(&claims, TEST_KEY_ID)
    })
    .await;
    // 已过期（超出 60s skew）。
    rejected_login(&router, &idp, &token_slot, |issuer, nonce| {
        let mut claims = test_claims(issuer, nonce);
        claims["exp"] = json!(chrono::Utc::now().timestamp() - 3_600);
        sign_rs256(&claims, TEST_KEY_ID)
    })
    .await;
    // nonce 不匹配。
    rejected_login(&router, &idp, &token_slot, |issuer, _nonce| {
        sign_rs256(&test_claims(issuer, "forged-nonce"), TEST_KEY_ID)
    })
    .await;
    // iss 不匹配。
    rejected_login(&router, &idp, &token_slot, |_issuer, nonce| {
        sign_rs256(&test_claims("https://evil.example", nonce), TEST_KEY_ID)
    })
    .await;
    // 不支持的算法（HS256）。
    rejected_login(&router, &idp, &token_slot, |issuer, nonce| {
        sign_hs256(&test_claims(issuer, nonce), TEST_KEY_ID)
    })
    .await;

    let entries = AuditRepository::from_database(state.pool.clone())
        .list(200, 0)
        .await
        .expect("读取审计");
    let denied = entries
        .iter()
        .filter(|entry| entry.action == "login" && entry.result == "sso_denied")
        .count();
    assert_eq!(denied, 7, "每个被拒绝的 id_token 都要写审计");
}

#[tokio::test]
async fn oidc_require_id_token_rejects_userinfo_fallback() {
    let _gate = gate().await;
    ratelimit::install(RatelimitPolicy::disabled());
    let (_dir, state) = new_state().await;
    let router = build_router(state.clone());

    // token 槽位保持为空：mock 的 /token 不返回 id_token。
    let token_slot = Arc::new(StdMutex::new(None));
    let idp = MockIdp::start_with_token("alice@example.com", Some(token_slot));
    let _env = set_oidc_env(&idp, true);

    let (state_param, _nonce) = oidc_start_state_nonce(&router).await;
    let (status, body) = oidc_callback_with_state(&router, &state_param).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert!(body.contains("oidc_invalid_id_token"), "{body}");

    let entries = AuditRepository::from_database(state.pool.clone())
        .list(20, 0)
        .await
        .expect("读取审计");
    assert!(
        entries.iter().any(|entry| {
            entry.action == "login"
                && entry.result == "sso_denied"
                && entry.detail.contains("missing_id_token")
        }),
        "缺少 id_token 时必须记录原因类别"
    );
}

// ------------------------------------------------------------ WebSocket 鉴权

/// 原始 HTTP WebSocket 握手：返回状态码（101 = 升级成功，其他 = 被拒绝）。
///
/// 只读到响应头为止：升级成功后服务端会持续推送，直接关闭连接即可。
async fn ws_handshake(addr: std::net::SocketAddr, path: &str) -> u16 {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(addr)
        .await
        .expect("连接测试服务");
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
         Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
    );
    stream
        .write_all(req.as_bytes())
        .await
        .expect("发送握手请求");
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        let n = match tokio::time::timeout(Duration::from_secs(5), stream.read(&mut chunk)).await {
            Ok(Ok(0)) | Err(_) => break,
            Ok(Ok(n)) => n,
            Ok(Err(_)) => break,
        };
        buf.extend_from_slice(&chunk[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    let head = String::from_utf8_lossy(&buf);
    let first_line = head.lines().next().unwrap_or_default();
    first_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0)
}

#[tokio::test]
async fn ws_stream_allows_org_members_and_rejects_outsiders() {
    let _gate = gate().await;
    ratelimit::install(RatelimitPolicy::disabled());
    let (_dir, state) = new_state().await;

    seed_org(&state, "org-a", "A", "").await;
    seed_org(&state, "org-b", "B", "org-a").await;
    seed_user(&state, "u-owner", "owner", "org-a", "operator").await;
    seed_user(&state, "u-member", "member", "org-a", "operator").await;
    seed_user(&state, "u-outsider", "outsider", "org-b", "operator").await;
    seed_task(&state, "task-a", "u-owner", "org-a").await;

    let secret = state.cfg.secret_key.clone();
    let ticket_for =
        |uid: &str| fg_server::auth::create_ws_ticket(uid, &secret, 60).expect("签发 ws 票据");

    // 真实监听端口：WebSocket 握手需要可升级的 TCP 连接，oneshot 不适用。
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑定测试端口");
    let addr = listener.local_addr().expect("读取测试端口");
    let router = build_router(state.clone());
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    // 属主本人：可升级。
    assert_eq!(
        ws_handshake(
            addr,
            &format!("/ws/stream/task-a?ticket={}", ticket_for("u-owner"))
        )
        .await,
        101,
        "属主应能建立检测 WS"
    );
    // 同组织成员（数据范围内可见）：此前只认属主会被 403 拒掉，导致同组织成员
    // 打开共享任务时播放器永远停在“网络不稳定，尝试重连中”。
    assert_eq!(
        ws_handshake(
            addr,
            &format!("/ws/stream/task-a?ticket={}", ticket_for("u-member"))
        )
        .await,
        101,
        "同组织成员应能建立检测 WS"
    );
    // 其它组织的成员：不可见，返回 404（不暴露任务存在性）。
    assert_eq!(
        ws_handshake(
            addr,
            &format!("/ws/stream/task-a?ticket={}", ticket_for("u-outsider"))
        )
        .await,
        404,
        "其它组织成员不得建立检测 WS"
    );
    // 无效票据：401。
    assert_eq!(
        ws_handshake(addr, "/ws/stream/task-a?ticket=bad-ticket").await,
        401,
        "无效票据必须被拒绝"
    );

    server.abort();
}
