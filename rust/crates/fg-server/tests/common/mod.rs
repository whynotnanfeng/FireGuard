//! 故障重调度测试的共享夹具：临时 SQLite + `build_router` + 最小 HTTP mock worker。
//!
//! 全局 `Scheduler` 是进程单例，调度配置也只在首次初始化时读取环境变量，因此
//! **每个状态相关的测试必须独占一个测试二进制**（cargo 的每个 `tests/*.rs` 都是
//! 独立进程）。本模块只提供无状态的工具，不持有任何全局单例。

#![allow(dead_code)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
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
use fg_store::repo::{NewTask, TaskRepository, UserRepository};

/// 与 `DispatchConfig` 校验的最小长度（16）保持一致的测试密钥。
pub const SECRET: &str = "integration-secret-123456";

/// 本进程的调度/巡检环境变量。
///
/// `SchedulerConfig` 是 `OnceLock`，进程内只读一次，所以必须在任何调度调用前设置；
/// 同一进程的多个测试写入相同值也不会改变结果。
pub fn install_env(heartbeat_timeout_ms: u64) {
    std::env::set_var(
        "WORKER_HEARTBEAT_TIMEOUT_MS",
        heartbeat_timeout_ms.to_string(),
    );
    std::env::set_var("WORKER_DRAIN_GRACE_MS", "0");
    std::env::set_var("MAX_TASKS_PER_TENANT", "0");
    // 测试不启动后台循环，改为直接调用 `run_failover_cycle`，保证时序确定。
    std::env::set_var("SCHEDULER_FAILOVER_INTERVAL_SECS", "0");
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
    cfg.storage_janitor_interval_secs = 3600;
    cfg.retention_sweep_seconds = 3600;
    cfg
}

pub struct Harness {
    pub dir: TempDir,
    pub state: AppState,
    pub router: Router,
    pub admin: String,
}

pub async fn harness() -> Harness {
    ratelimit::install(RatelimitPolicy::disabled());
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
        std::path::PathBuf::from("onnxruntime.dll"),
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

    let users = UserRepository::from_database(state.pool.clone());
    users
        .insert("u1", "admin", "not-a-real-hash", 1_767_225_600_000)
        .await
        .expect("写入管理员");
    users
        .update_access("u1", "", "system_admin")
        .await
        .expect("授予系统管理员");
    let admin = create_token("u1", "admin", &state.cfg.secret_key, 60).expect("签发管理员 token");
    let router = build_router(state.clone());

    Harness {
        dir,
        state,
        router,
        admin,
    }
}

/// 写入一个 pending 状态的任务（`insert_task` 默认是 `creating`）。
pub async fn create_task(state: &AppState, id: &str, task_type: &str) {
    let tasks = TaskRepository::from_database(state.pool.clone());
    tasks
        .insert_task(&NewTask {
            id,
            user_id: "u1",
            name: id,
            task_type,
            input_types: "[\"rgb\"]",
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
    tasks
        .stop_stream(id, 1_767_225_600_000)
        .await
        .expect("置为 pending");
}

pub async fn call(router: &Router, request: Request<Body>) -> (StatusCode, String) {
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

pub fn request(method: &str, uri: &str, token: Option<&str>, body: Option<Value>) -> Request<Body> {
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

pub fn json_body(body: &str) -> Value {
    serde_json::from_str(body).unwrap_or_else(|err| panic!("响应不是 JSON: {err}\n{body}"))
}

pub fn worker_caps(stream: usize, file: usize) -> Value {
    json!({
        "execution_providers": ["CPUExecutionProvider"],
        "max_stream_tasks": stream,
        "max_file_tasks": file
    })
}

/// 注册 worker；注册即视为此刻上线。
pub async fn register_worker(harness: &Harness, worker_id: &str, address: &str, caps: Value) {
    let (status, body) = call(
        &harness.router,
        request(
            "POST",
            "/api/workers",
            Some(&harness.admin),
            Some(json!({ "worker_id": worker_id, "address": address, "capabilities": caps })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "注册 {worker_id} 失败: {body}");
}

pub async fn heartbeat(harness: &Harness, worker_id: &str) {
    let (status, body) = call(
        &harness.router,
        request(
            "POST",
            &format!("/api/workers/{worker_id}/heartbeat"),
            Some(&harness.admin),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "心跳 {worker_id} 失败: {body}");
}

/// 分发相关环境变量；`Drop` 时恢复，避免同进程后续用例受污染。
pub struct DispatchEnv {
    saved: Vec<(&'static str, Option<String>)>,
}

impl DispatchEnv {
    const KEYS: [&'static str; 4] = [
        "FIREGUARD_DISPATCH_MODE",
        "FIREGUARD_DISPATCH_SECRET",
        "FIREGUARD_DISPATCH_TIMEOUT_MS",
        "FIREGUARD_DISPATCH_ALLOW_LOCAL_FALLBACK",
    ];

    pub fn capture() -> Self {
        Self {
            saved: Self::KEYS
                .iter()
                .map(|key| (*key, std::env::var(key).ok()))
                .collect(),
        }
    }

    pub fn local(&self) {
        for key in Self::KEYS {
            std::env::remove_var(key);
        }
    }

    pub fn worker(&self) {
        std::env::set_var("FIREGUARD_DISPATCH_MODE", "worker");
        std::env::set_var("FIREGUARD_DISPATCH_SECRET", SECRET);
        std::env::set_var("FIREGUARD_DISPATCH_TIMEOUT_MS", "2000");
        std::env::set_var("FIREGUARD_DISPATCH_ALLOW_LOCAL_FALLBACK", "0");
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

// ---------- mock worker ----------

#[derive(Debug, Clone)]
pub struct CapturedRequest {
    pub request_line: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl CapturedRequest {
    pub fn header(&self, name: &str) -> Option<String> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
    }

    pub fn path(&self) -> String {
        self.request_line
            .split_whitespace()
            .nth(1)
            .unwrap_or_default()
            .to_string()
    }

    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).expect("请求体是 JSON")
    }
}

/// 最小 HTTP mock：按计划返回状态码（用尽后 200），记录请求。
pub struct MockWorker {
    addr: SocketAddr,
    captured: Arc<Mutex<Vec<CapturedRequest>>>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl MockWorker {
    pub fn start(plan: Vec<u16>) -> Self {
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

    pub fn address(&self) -> String {
        self.addr.to_string()
    }

    pub fn captured(&self) -> Vec<CapturedRequest> {
        self.captured.lock().unwrap().clone()
    }

    pub fn finish(mut self) -> Vec<CapturedRequest> {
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

/// 断言请求路径正确且签名（timestamp + method + path）有效。
pub fn assert_signed(request: &CapturedRequest, expected_path: &str) {
    assert_eq!(
        request.path(),
        expected_path,
        "请求行路径不符：{}",
        request.request_line
    );
    let timestamp = request
        .header("x-fireguard-timestamp")
        .expect("必须带时间戳头");
    let signature = request
        .header("x-fireguard-signature")
        .expect("必须带签名头");
    let timestamp_ms: i64 = timestamp.parse().expect("时间戳是整数");
    fg_server::dispatch::verify_signature(
        SECRET,
        Some(&timestamp),
        Some(&signature),
        fg_server::dispatch::DISPATCH_METHOD,
        expected_path,
        timestamp_ms,
    )
    .expect("签名必须覆盖 timestamp/method/path");
}
