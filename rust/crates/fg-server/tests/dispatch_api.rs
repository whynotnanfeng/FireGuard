//! 任务分发协议测试（M1-03 / M3-02）。
//!
//! - 用 `std::net::TcpListener` 起最小 HTTP mock worker，验证 execute/stop 的
//!   请求形状、HMAC 签名、202/409/500 映射与超时；
//! - 用真实临时 SQLite + `build_router` 验证 `execute` 的 fallback 策略：
//!   默认 local 不变；worker 模式无可用 worker 时按配置回退或 503。
//!
//! 不联网、不启动 FFmpeg/MediaMTX。

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::Router;
use hmac::{Hmac, Mac};
use http_body_util::BodyExt;
use serde_json::Value;
use sha2::Sha256;
use tempfile::TempDir;
use tower::ServiceExt;

use fg_app::bus::EventBus;
use fg_app::engine::Engine;
use fg_app::state::{AppState, Heartbeat};
use fg_contracts::config::Config;
use fg_media::mediamtx::MediaServer;
use fg_server::auth::create_token;
use fg_server::dispatch::{self, DispatchConfig, DispatchError, DispatchOutcome, DispatchRole};
use fg_server::ratelimit::{self, RatelimitPolicy};
use fg_server::routes::build_router;
use fg_store::repo::{NewTask, TaskRepository, UserRepository};

type HmacSha256 = Hmac<Sha256>;

const SECRET: &str = "integration-secret-123456";

// ---------- mock worker ----------

#[derive(Debug, Clone)]
struct CapturedRequest {
    request_line: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl CapturedRequest {
    fn header(&self, name: &str) -> Option<String> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
    }

    fn path(&self) -> String {
        self.request_line
            .split_whitespace()
            .nth(1)
            .unwrap_or_default()
            .to_string()
    }
}

/// 最小 HTTP mock：按计划返回状态码（用尽后 200），记录请求。
struct MockWorker {
    addr: SocketAddr,
    captured: Arc<Mutex<Vec<CapturedRequest>>>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl MockWorker {
    fn start(plan: Vec<u16>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("绑定 mock 端口");
        let addr = listener.local_addr().expect("获取本地地址");
        listener.set_nonblocking(true).expect("设为非阻塞");
        let captured = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));

        let cap = captured.clone();
        let stop_flag = stop.clone();
        let join = thread::spawn(move || {
            let mut plan = plan;
            while !stop_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                        if let Some(request) = read_request(&mut stream) {
                            cap.lock().unwrap().push(request);
                        }
                        let status = if plan.is_empty() { 200 } else { plan.remove(0) };
                        let reason = if (200..300).contains(&status) {
                            "OK"
                        } else {
                            "Error"
                        };
                        let response = format!(
                            "HTTP/1.1 {status} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(ref err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            addr,
            captured,
            stop,
            join: Some(join),
        }
    }

    fn address(&self) -> String {
        self.addr.to_string()
    }

    fn finish(mut self) -> Vec<CapturedRequest> {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
        self.captured.lock().unwrap().clone()
    }
}

fn read_request(stream: &mut TcpStream) -> Option<CapturedRequest> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(position) = find_subslice(&buffer, b"\r\n\r\n") {
            break position + 4;
        }
        if buffer.len() > 1 << 20 {
            return None;
        }
    };

    let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or("").to_string();
    let mut headers = Vec::new();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((key, value)) = line.split_once(':') {
            let key = key.trim().to_ascii_lowercase();
            let value = value.trim().to_string();
            if key == "content-length" {
                content_length = value.parse().unwrap_or(0);
            }
            headers.push((key, value));
        }
    }

    let mut body = buffer[header_end..].to_vec();
    while body.len() < content_length {
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    body.truncate(content_length);

    Some(CapturedRequest {
        request_line,
        headers,
        body,
    })
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn expected_signature(secret: &str, timestamp: &str, path: &str) -> String {
    let message = format!("{timestamp}\nPOST\n{path}");
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC");
    mac.update(message.as_bytes());
    mac.finalize()
        .into_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>()
}

fn config(timeout_ms: u64) -> DispatchConfig {
    DispatchConfig {
        mode: dispatch::DispatchMode::Worker,
        secret: Some(SECRET.to_string()),
        timeout: Duration::from_millis(timeout_ms),
        allow_local_fallback: true,
    }
}

fn assert_signed(request: &CapturedRequest, expected_path: &str) {
    assert_eq!(
        request.path(),
        expected_path,
        "请求行路径不符：{}",
        request.request_line
    );
    let timestamp = request
        .header(dispatch::TIMESTAMP_HEADER.to_ascii_lowercase().as_str())
        .expect("必须带时间戳头");
    let signature = request
        .header(dispatch::SIGNATURE_HEADER.to_ascii_lowercase().as_str())
        .expect("必须带签名头");
    assert_eq!(
        signature,
        format!(
            "sha256={}",
            expected_signature(SECRET, &timestamp, expected_path)
        ),
        "签名必须覆盖 timestamp/method/path"
    );
}

#[tokio::test]
async fn execute_request_shape_and_outcomes() {
    let worker = MockWorker::start(vec![202]);
    let outcome = dispatch::dispatch_execute_with(
        &config(2_000),
        &worker.address(),
        "task-1",
        DispatchRole::MediaWorker,
    )
    .await
    .expect("202 应映射为 Accepted");
    assert_eq!(outcome, DispatchOutcome::Accepted);

    let captured = worker.finish();
    assert_eq!(captured.len(), 1);
    let request = &captured[0];
    assert!(
        request
            .request_line
            .starts_with("POST /internal/tasks/task-1/execute "),
        "{}",
        request.request_line
    );
    assert_signed(request, "/internal/tasks/task-1/execute");
    let body: Value = serde_json::from_slice(&request.body).expect("请求体是 JSON");
    assert_eq!(body["task_id"], "task-1");
    assert_eq!(body["role"], "media-worker");

    // 409 → AlreadyHeld。
    let worker = MockWorker::start(vec![409]);
    let outcome = dispatch::dispatch_execute_with(
        &config(2_000),
        &worker.address(),
        "task-1",
        DispatchRole::MediaWorker,
    )
    .await
    .expect("409 应映射为 AlreadyHeld");
    assert_eq!(outcome, DispatchOutcome::AlreadyHeld);
    let _ = worker.finish();

    // 500 → 明确的 Http 错误（不 panic、不误报成功）。
    let worker = MockWorker::start(vec![500]);
    let err = dispatch::dispatch_execute_with(
        &config(2_000),
        &worker.address(),
        "task-1",
        DispatchRole::MediaWorker,
    )
    .await
    .expect_err("500 必须映射为错误");
    match err {
        DispatchError::Http { status, .. } => assert_eq!(status, 500),
        other => panic!("应映射为 Http 错误，实际 {other}"),
    }
    let _ = worker.finish();
}

#[tokio::test]
async fn stop_request_shape() {
    let worker = MockWorker::start(vec![202]);
    let outcome = dispatch::dispatch_stop_with(&config(2_000), &worker.address(), "task-9")
        .await
        .expect("stop 202");
    assert_eq!(outcome, DispatchOutcome::Accepted);

    let captured = worker.finish();
    let request = &captured[0];
    assert!(
        request
            .request_line
            .starts_with("POST /internal/tasks/task-9/stop "),
        "{}",
        request.request_line
    );
    assert_signed(request, "/internal/tasks/task-9/stop");
    let body: Value = serde_json::from_slice(&request.body).expect("请求体是 JSON");
    assert_eq!(body["task_id"], "task-9");
}

#[tokio::test]
async fn timeout_and_connection_failure_are_explicit() {
    // 只绑定不 accept：连接建立但永不响应，必须按超时映射。
    let listener = TcpListener::bind("127.0.0.1:0").expect("绑定端口");
    let addr = listener.local_addr().expect("本地地址");
    let err = dispatch::dispatch_execute_with(
        &config(150),
        &addr.to_string(),
        "task-1",
        DispatchRole::MediaWorker,
    )
    .await
    .expect_err("无响应必须超时");
    assert!(matches!(err, DispatchError::Timeout), "实际 {err}");
    drop(listener);

    // 端口不可用：连接拒绝或超时，都必须映射为明确错误而不是误报成功。
    let err = dispatch::dispatch_execute_with(
        &config(500),
        &addr.to_string(),
        "task-1",
        DispatchRole::MediaWorker,
    )
    .await
    .expect_err("端口不可用必须报错");
    assert!(
        matches!(
            err,
            DispatchError::Connect(_) | DispatchError::Request(_) | DispatchError::Timeout
        ),
        "实际 {err}"
    );
}

// ---------- 控制面 fallback ----------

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

fn execute_request(token: &str, task_id: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(format!("/api/tasks/{task_id}/execute"))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .expect("构建请求")
}

/// 分发相关的环境变量；Drop 时恢复原值，避免污染同进程的其他测试。
struct DispatchEnv {
    saved: Vec<(&'static str, Option<String>)>,
}

impl DispatchEnv {
    const KEYS: [&'static str; 4] = [
        "FIREGUARD_DISPATCH_MODE",
        "FIREGUARD_DISPATCH_SECRET",
        "FIREGUARD_DISPATCH_TIMEOUT_MS",
        "FIREGUARD_DISPATCH_ALLOW_LOCAL_FALLBACK",
    ];

    fn capture() -> Self {
        Self {
            saved: Self::KEYS
                .iter()
                .map(|key| (*key, std::env::var(key).ok()))
                .collect(),
        }
    }

    fn local_mode(&self) {
        for key in Self::KEYS {
            std::env::remove_var(key);
        }
    }

    fn worker_mode(&self, fallback: bool) {
        std::env::set_var("FIREGUARD_DISPATCH_MODE", "worker");
        std::env::set_var("FIREGUARD_DISPATCH_SECRET", SECRET);
        std::env::set_var(
            "FIREGUARD_DISPATCH_ALLOW_LOCAL_FALLBACK",
            if fallback { "1" } else { "0" },
        );
    }
}

impl Drop for DispatchEnv {
    fn drop(&mut self) {
        for (key, value) in &self.saved {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
}

#[tokio::test]
async fn execute_falls_back_or_returns_503() {
    let env = DispatchEnv::capture();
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
    let token = create_token("u1", "admin", &state.cfg.secret_key, 60).expect("签发 token");

    let tasks = TaskRepository::from_database(state.pool.clone());
    tasks
        .insert_task(&NewTask {
            id: "task-image",
            user_id: "u1",
            name: "task-image",
            task_type: "image",
            input_types: "[\"rgb\"]",
            source_type: "upload",
            description: "",
            detection_config: "{}",
            use_gpu: 0,
            org_id: "",
            tenant_id: "",
            created_at: "2026-01-01 00:00:00",
        })
        .await
        .expect("写入任务");
    tasks
        .stop_stream("task-image", "2026-01-01 00:00:00")
        .await
        .expect("置为 pending");

    // 默认 local：与引入分发前一致，直接走本地执行；未绑定模型 → 400。
    env.local_mode();
    let (status, body) = call(&router, execute_request(&token, "task-image")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("未绑定模型"), "{body}");
    // 文件任务在 build_plans 之前就已置为 queued；回退测试需要恢复 pending。
    tasks
        .stop_stream("task-image", "2026-01-01 00:00:00")
        .await
        .expect("恢复 pending");

    // worker 模式、无可用 worker、允许回退 → 仍走本地执行（400 证明已回退）。
    env.worker_mode(true);
    let (status, body) = call(&router, execute_request(&token, "task-image")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("未绑定模型"), "{body}");
    tasks
        .stop_stream("task-image", "2026-01-01 00:00:00")
        .await
        .expect("恢复 pending");

    // worker 模式、无可用 worker、禁止回退 → 503。
    env.worker_mode(false);
    let (status, body) = call(&router, execute_request(&token, "task-image")).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(body.contains("没有可用的 worker"), "{body}");
}
