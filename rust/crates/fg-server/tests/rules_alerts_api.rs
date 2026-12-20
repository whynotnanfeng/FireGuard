//! 规则/告警 API 测试（M5-01 / M5-02）。
//!
//! 用真实临时 SQLite + `build_router` + `tower::ServiceExt::oneshot`，
//! 覆盖：鉴权、规则批量覆盖/删除、告警列表过滤、ack/investigate/resolve
//! 状态机与冲突语义。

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
use fg_store::repo::{AlertRecord, AlertRepository};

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

fn alert_record(id: &str, status: &str, task_id: &str) -> AlertRecord {
    AlertRecord {
        id: id.to_string(),
        dedupe_key: format!("r1|{task_id}|fire"),
        rule_id: "r1".to_string(),
        task_id: task_id.to_string(),
        severity: "warning".to_string(),
        status: status.to_string(),
        created_at_ms: 1_000,
        updated_at_ms: 1_000,
        escalation_level: 0,
        hit_count: 1,
        evidence_json: "[\"track=1 class=fire\"]".to_string(),
        acked_by: String::new(),
        resolved_at_ms: 0,
    }
}

#[tokio::test]
async fn rules_and_alerts_api_flow() {
    ratelimit::install(RatelimitPolicy::disabled());
    let (_dir, state) = new_state().await;
    let router = build_router(state.clone());

    fg_store::repo::UserRepository::from_database(state.pool.clone())
        .insert("u1", "alice", "not-a-real-hash", 1_767_225_600_000)
        .await
        .expect("写入用户");
    let token = create_token("u1", "alice", &state.cfg.secret_key, 60).expect("签发 token");

    // 未登录必须被统一鉴权中间件拒绝。
    let (status, _) = call(&router, request("GET", "/api/rules", None, None)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = call(&router, request("GET", "/api/alerts", None, None)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // 批量 upsert；裸数组与 {"rules": [...]} 都应被接受。
    let body = json!({
        "rules": [{
            "id": "r1",
            "name": "火焰告警",
            "enabled": true,
            "target_classes": ["fire"],
            "debounce_ms": 5000,
            "severity": "warning"
        }]
    });
    let (status, body) = call(
        &router,
        request("PUT", "/api/rules", Some(&token), Some(body)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let body = json_body(&body);
    assert_eq!(body["updated"], 1);

    let (status, body) = call(&router, request("GET", "/api/rules", Some(&token), None)).await;
    assert_eq!(status, StatusCode::OK);
    let body = json_body(&body);
    assert_eq!(body["rules"].as_array().expect("规则数组").len(), 1);
    assert_eq!(body["rules"][0]["id"], "r1");
    assert_eq!(body["rules"][0]["target_classes"][0], "fire");

    // 新建接口：重复 ID 必须 409，不静默覆盖。
    let create_body = json!({
        "rules": [{
            "id": "r2",
            "name": "烟雾告警",
            "enabled": true,
            "target_classes": ["smoke"],
            "debounce_ms": 5000,
            "severity": "warning"
        }]
    });
    let (status, body) = call(
        &router,
        request(
            "POST",
            "/api/rules",
            Some(&token),
            Some(create_body.clone()),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = call(
        &router,
        request("POST", "/api/rules", Some(&token), Some(create_body)),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // 空 id 必须 400。
    let (status, _) = call(
        &router,
        request(
            "PUT",
            "/api/rules",
            Some(&token),
            Some(json!([{ "id": "", "name": "x", "severity": "warning" }])),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // 新建时 id 留空由服务端生成，返回的规则带有不可变的 rule_ 前缀 ID。
    let (status, body) = call(
        &router,
        request(
            "POST",
            "/api/rules",
            Some(&token),
            Some(json!([{ "id": "", "name": "自动编号规则", "severity": "warning" }])),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let body = json_body(&body);
    let auto_rule = body["rules"]
        .as_array()
        .expect("规则数组")
        .iter()
        .find(|rule| rule["name"] == "自动编号规则")
        .expect("应返回新建的自动编号规则");
    let auto_rule_id = auto_rule["id"]
        .as_str()
        .expect("自动生成的规则 ID")
        .to_string();
    assert!(
        auto_rule_id.starts_with("rule_"),
        "自动 ID 应带 rule_ 前缀: {auto_rule_id}"
    );

    // 告警列表：按状态与任务过滤。
    let repo = AlertRepository::from_database(state.pool.clone());
    repo.insert(&alert_record("a1", "new", "t1"))
        .await
        .expect("写入告警 a1");
    repo.insert(&alert_record("a2", "new", "t2"))
        .await
        .expect("写入告警 a2");

    let (status, body) = call(
        &router,
        request(
            "GET",
            "/api/alerts?status=new&task_id=t1",
            Some(&token),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body = json_body(&body);
    assert_eq!(body["total"], 1);
    assert_eq!(body["alerts"][0]["id"], "a1");

    let (status, _) = call(
        &router,
        request("GET", "/api/alerts?status=unknown", Some(&token), None),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // 处警状态机：new -> acked -> investigating -> resolved，每步都要带处置信息。
    // 未认领不能直接进入处置，也不能跳过认领直接办结。
    let (status, _) = call(
        &router,
        request(
            "POST",
            "/api/alerts/a1/investigate",
            Some(&token),
            Some(json!({})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = call(
        &router,
        request(
            "POST",
            "/api/alerts/a1/resolve",
            Some(&token),
            Some(json!({ "disposition": "false_alarm", "note": "跳过认领直接办结" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    let (status, body) = call(
        &router,
        request(
            "POST",
            "/api/alerts/a1/ack",
            Some(&token),
            Some(json!({ "note": "值班员已接警" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let body = json_body(&body);
    assert_eq!(body["status"], "acked");
    assert_eq!(body["acked_by"], "alice");
    assert!(body["ack_at_ms"].is_number());
    assert_eq!(body["timeline"].as_array().expect("处置时间线").len(), 1);

    // 并发编辑保护：携带过期 updated_at_ms 的操作返回 409，不覆盖他人更新。
    let stale = body["updated_at_ms"].as_i64().expect("updated_at_ms");
    let (status, _) = call(
        &router,
        request(
            "POST",
            "/api/alerts/a1/investigate",
            Some(&token),
            Some(json!({ "note": "过期操作", "expected_updated_at_ms": stale - 1 })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    let (status, body) = call(
        &router,
        request(
            "POST",
            "/api/alerts/a1/investigate",
            Some(&token),
            Some(json!({ "note": "已通知现场核查", "expected_updated_at_ms": stale })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body = json_body(&body);
    assert_eq!(body["status"], "investigating");
    assert_eq!(body["timeline"].as_array().expect("处置时间线").len(), 2);
    assert!(body["evidence_timeline"].is_array());

    // 办结必须给处置结论与说明。
    let (status, _) = call(
        &router,
        request(
            "POST",
            "/api/alerts/a1/resolve",
            Some(&token),
            Some(json!({})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = call(
        &router,
        request(
            "POST",
            "/api/alerts/a1/resolve",
            Some(&token),
            Some(json!({ "disposition": "false_alarm" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, body) = call(
        &router,
        request(
            "POST",
            "/api/alerts/a1/resolve",
            Some(&token),
            Some(json!({ "disposition": "false_alarm", "note": "现场核查为焊接火花，误报" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let resolved = json_body(&body);
    assert_eq!(resolved["status"], "resolved");
    assert_eq!(resolved["disposition"], "false_alarm");
    assert_eq!(resolved["resolved_by"], "alice");
    assert_eq!(resolved["resolution_note"], "现场核查为焊接火花，误报");
    assert!(resolved["resolved_at_ms"].is_number());
    assert_eq!(
        resolved["timeline"].as_array().expect("处置时间线").len(),
        3
    );

    // 已解决后不能再认领，且解决本身幂等。
    let (status, _) = call(
        &router,
        request("POST", "/api/alerts/a1/ack", Some(&token), Some(json!({}))),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, body) = call(
        &router,
        request(
            "POST",
            "/api/alerts/a1/resolve",
            Some(&token),
            Some(json!({ "disposition": "false_alarm", "note": "重复提交" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        json_body(&body)["resolved_at_ms"],
        resolved["resolved_at_ms"]
    );

    // 删除规则后列表为空；重复删除 404。
    for rule_id in ["r1", "r2", auto_rule_id.as_str()] {
        let (status, _) = call(
            &router,
            request(
                "DELETE",
                &format!("/api/rules/{rule_id}"),
                Some(&token),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }
    let (status, body) = call(&router, request("GET", "/api/rules", Some(&token), None)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(json_body(&body)["rules"]
        .as_array()
        .expect("规则数组")
        .is_empty());
    let (status, _) = call(
        &router,
        request("DELETE", "/api/rules/r1", Some(&token), None),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
