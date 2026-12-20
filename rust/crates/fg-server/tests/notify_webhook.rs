//! 告警通知渠道测试（M5-02）：Webhook 签名/payload/重试/去重/未配置不发送。
//!
//! 用 `std::net::TcpListener` 起一个最小 HTTP mock 服务端，不联网、不依赖 Docker。
//! 签名用独立实现的 HMAC-SHA256 复算，避免和被测代码共用同一份签名逻辑。

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use hmac::{Hmac, Mac};
use serde_json::Value;
use sha2::Sha256;
use tempfile::TempDir;

use fg_server::notify::{
    AlertNotificationPayload, DedupeSet, DeliveryResult, Notifier, NotifierConfig, NotifyState,
};
use fg_store::models::AlertRow;
use fg_store::repo::{AlertRecord, AlertRepository};

type HmacSha256 = Hmac<Sha256>;

const SECRET: &str = "s3cr3t-signature";

#[derive(Debug, Clone)]
struct CapturedRequest {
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
}

/// 最小 HTTP mock：按顺序返回预设状态码（用尽后默认 200），记录全部请求。
struct MockServer {
    addr: SocketAddr,
    captured: Arc<Mutex<Vec<CapturedRequest>>>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl MockServer {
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
                        let reason = if status == 200 { "OK" } else { "Error" };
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

    fn url(&self) -> String {
        format!("http://{}/webhook", self.addr)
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
    let mut headers = Vec::new();
    let mut content_length = 0usize;
    for line in head.split("\r\n").skip(1) {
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

    Some(CapturedRequest { headers, body })
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn expected_signature(secret: &str, body: &[u8]) -> String {
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC");
    mac.update(body);
    let bytes = mac.finalize().into_bytes();
    bytes
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>()
}

fn sample_row() -> AlertRow {
    AlertRow {
        id: "alert-1".to_string(),
        dedupe_key: "r1|task-1|fire".to_string(),
        rule_id: "r1".to_string(),
        task_id: "task-1".to_string(),
        severity: "warning".to_string(),
        status: "new".to_string(),
        created_at_ms: 1_000,
        updated_at_ms: 1_000,
        escalation_level: 0,
        hit_count: 1,
        evidence_json: "[\"track=1 class=fire\"]".to_string(),
        acked_by: String::new(),
        resolved_at_ms: 0,
        disposition: String::new(),
        resolution_note: String::new(),
        resolved_by: String::new(),
        ack_at_ms: 0,
        timeline_json: "[]".to_string(),
    }
}

fn notifier_config(url: String) -> NotifierConfig {
    NotifierConfig {
        webhook_url: Some(url),
        webhook_secret: Some(SECRET.to_string()),
        timeout: Duration::from_secs(2),
        interval: Duration::from_secs(60),
        console: false,
    }
}

#[tokio::test]
async fn webhook_signature_and_payload() {
    let server = MockServer::start(vec![200]);
    let notifier = Notifier::new(notifier_config(server.url()));

    let payload = AlertNotificationPayload::from_row(&sample_row());
    let result = notifier.deliver(&payload).await;
    assert_eq!(
        result,
        DeliveryResult::Delivered {
            attempts: 1,
            status: 200
        }
    );

    let captured = server.finish();
    assert_eq!(captured.len(), 1, "应只发一次");
    let request = &captured[0];

    let signature = request
        .header("x-fireguard-signature")
        .expect("必须带签名头");
    assert_eq!(
        signature,
        format!("sha256={}", expected_signature(SECRET, &request.body)),
        "签名必须是对原始请求体的 HMAC-SHA256"
    );
    assert_eq!(
        request.header("content-type").as_deref(),
        Some("application/json")
    );

    let body: Value = serde_json::from_slice(&request.body).expect("请求体是 JSON");
    assert_eq!(body["alert_id"], "alert-1");
    assert_eq!(body["task_id"], "task-1");
    assert_eq!(body["rule_id"], "r1");
    assert_eq!(body["severity"], "warning");
    assert_eq!(body["status"], "new");
    assert_eq!(body["escalation_level"], 0);
    assert_eq!(body["title"], "规则 r1 触发告警");
    assert_eq!(body["detail"], "track=1 class=fire");
    // 通知摘要不含画面/证据框。
    assert!(body.get("boxes").is_none());
}

#[tokio::test]
async fn webhook_retries_then_succeeds() {
    // 前两次 500，第三次 200。
    let server = MockServer::start(vec![500, 500, 200]);
    let notifier = Notifier::new(notifier_config(server.url()));

    let payload = AlertNotificationPayload::from_row(&sample_row());
    let result = notifier.deliver(&payload).await;
    assert_eq!(
        result,
        DeliveryResult::Delivered {
            attempts: 3,
            status: 200
        },
        "前两次失败后第三次应成功"
    );

    let captured = server.finish();
    assert_eq!(captured.len(), 3, "应恰好尝试 3 次");
}

#[tokio::test]
async fn webhook_reports_final_failure() {
    let server = MockServer::start(vec![500, 500, 500]);
    let notifier = Notifier::new(notifier_config(server.url()));

    let payload = AlertNotificationPayload::from_row(&sample_row());
    let result = notifier.deliver(&payload).await;
    match result {
        DeliveryResult::Failed {
            attempts,
            status,
            error,
        } => {
            assert_eq!(attempts, 3);
            assert_eq!(status, Some(500));
            assert!(error.contains("500"), "{error}");
        }
        other => panic!("应最终失败，实际 {other:?}"),
    }
    assert_eq!(server.finish().len(), 3);
}

#[tokio::test]
async fn dedupe_skips_same_alert_and_level() {
    let (_dir, state) = new_state().await;
    AlertRepository::from_database(state.pool.clone())
        .insert(&alert_record("alert-1", "new", 1_000))
        .await
        .expect("写入告警");

    let server = MockServer::start(vec![200]);
    let notifier = Notifier::new(notifier_config(server.url()));

    let mut cursor = NotifyState::default();
    let first = notifier.poll_once(&state, &mut cursor).await;
    assert_eq!(first.len(), 1);
    assert!(first[0].delivered());

    // 把游标拨回起点强制重新扫描：同一 (alert_id, escalation_level) 不应重复投递。
    cursor.last_seen_ms = 0;
    let second = notifier.poll_once(&state, &mut cursor).await;
    assert!(second.is_empty(), "同级别告警必须去重");

    assert_eq!(server.finish().len(), 1, "去重后只应有一次 HTTP 请求");
}

#[test]
fn dedupe_set_is_bounded() {
    let mut set = DedupeSet::new(2);
    assert!(set.insert(("a".into(), 0)));
    assert!(set.insert(("b".into(), 0)));
    assert!(!set.insert(("a".into(), 0)), "重复插入返回 false");
    // 插入第三条淘汰最旧的 a，再插 a 视为新项。
    assert!(set.insert(("c".into(), 0)));
    assert!(set.insert(("a".into(), 0)), "被淘汰后可重新投递");
}

#[tokio::test]
async fn disabled_config_does_not_send() {
    let config = NotifierConfig::default();
    assert!(!config.enabled(), "未配置 URL 时不应启用");

    let notifier = Notifier::new(config);
    let payload = AlertNotificationPayload::from_row(&sample_row());
    match notifier.deliver(&payload).await {
        DeliveryResult::Failed {
            attempts, status, ..
        } => {
            assert_eq!(attempts, 0, "未配置 URL 时不应发起任何请求");
            assert_eq!(status, None);
        }
        other => panic!("未配置 URL 时不应投递成功，实际 {other:?}"),
    }
}

fn alert_record(id: &str, status: &str, updated_at_ms: i64) -> AlertRecord {
    AlertRecord {
        id: id.to_string(),
        dedupe_key: "r1|task-1|fire".to_string(),
        rule_id: "r1".to_string(),
        task_id: "task-1".to_string(),
        severity: "warning".to_string(),
        status: status.to_string(),
        created_at_ms: 1_000,
        updated_at_ms,
        escalation_level: 0,
        hit_count: 1,
        evidence_json: "[\"track=1 class=fire\"]".to_string(),
        acked_by: String::new(),
        resolved_at_ms: 0,
    }
}

// ---- AppState 构造（复制自 rules_alerts_api，仅供本测试使用） ----

use std::time::Instant;

use fg_app::bus::EventBus;
use fg_app::engine::Engine;
use fg_app::state::{AppState, Heartbeat};
use fg_contracts::config::Config;
use fg_media::mediamtx::MediaServer;

async fn new_state() -> (TempDir, AppState) {
    let dir = tempfile::tempdir().expect("创建临时目录");
    std::env::set_var(
        "FIREGUARD_DATA_DIR",
        dir.path().to_str().expect("临时目录必须是 UTF-8"),
    );
    let mut cfg = Config::load().expect("加载测试配置");
    cfg.host = "127.0.0.1".to_string();
    cfg.port = 0;
    cfg.mode = "test".to_string();
    cfg.secret_key = "test-secret-key".to_string();
    cfg.db_path = dir.path().join("test.db");
    cfg.storage_janitor_interval_secs = 3600;
    cfg.retention_sweep_seconds = 3600;
    let cfg = Arc::new(cfg);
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
