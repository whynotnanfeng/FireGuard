//! 远程后端契约测试：用 std TcpListener 手写 HTTP mock，不引入 axum 等框架。

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use async_trait::async_trait;
use fg_contracts::ports::inference_runtime::{
    FrameInput, InferenceRequest, LoadedModel, RuntimeModelSpec,
};
use fg_contracts::ports::model_backend::{
    BackendCapabilities, BackendError, BackendHealth, EgressClass, ModelBackend,
};
use fg_domain::provenance::{BackendKind, Provenance};
use fg_domain::result::{ConfidenceSemantics, InferenceOutput, InferencePayload};
use fg_domain::time::TimeAnchor;
use fg_remote_infer::{
    AuditResult, BreakerConfig, DataEgressPolicy, DegradationPolicy, EdgeBackend, MemoryAudit,
    Quota, RateLimitConfig, RemoteAuth, RemoteBackend, RemoteBackendConfig, SidecarBackend,
};

struct MockServer {
    addr: SocketAddr,
}

impl MockServer {
    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

fn spawn_mock<F>(handler: F) -> MockServer
where
    F: Fn(usize, TcpStream) + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
    let addr = listener.local_addr().expect("mock server addr");
    let handler = Arc::new(handler);
    thread::spawn(move || {
        for (index, stream) in listener.incoming().enumerate() {
            match stream {
                Ok(stream) => {
                    let handler = Arc::clone(&handler);
                    thread::spawn(move || handler(index, stream));
                }
                Err(_) => break,
            }
        }
    });
    MockServer { addr }
}

fn find_header_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

fn read_request(stream: &mut TcpStream) -> String {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => {
                buffer.extend_from_slice(&chunk[..read]);
                if let Some(header_end) = find_header_end(&buffer) {
                    let header_text = String::from_utf8_lossy(&buffer[..header_end]).to_lowercase();
                    let content_length = header_text
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .and_then(|value| value.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    let body_start = header_end + 4;
                    while buffer.len() < body_start + content_length {
                        match stream.read(&mut chunk) {
                            Ok(0) => break,
                            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
                            Err(_) => break,
                        }
                    }
                    break;
                }
            }
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&buffer).into_owned()
}

fn respond(stream: &mut TcpStream, status: u16, reason: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

fn respond_ok(stream: &mut TcpStream) {
    respond(stream, 200, "OK", "[]");
}

fn respond_error(stream: &mut TcpStream, status: u16, reason: &str) {
    respond(stream, status, reason, "{\"error\":\"remote failure\"}");
}

fn sample_request() -> InferenceRequest {
    InferenceRequest {
        model_id: "fire".to_string(),
        model_version: "1".to_string(),
        frames: vec![FrameInput {
            width: 2,
            height: 2,
            rgb: Some(vec![0u8; 12]),
            ir: None,
            audio: None,
        }],
        time: TimeAnchor {
            media_pts_ms: 0,
            abs_ms: 0,
            sample_rate_hz: None,
            window_ms: None,
        },
    }
}

fn sample_output() -> InferenceOutput {
    InferenceOutput::new(
        InferencePayload::Bbox { boxes: Vec::new() },
        None,
        ConfidenceSemantics::Probability,
        TimeAnchor {
            media_pts_ms: 0,
            abs_ms: 0,
            sample_rate_hz: None,
            window_ms: None,
        },
        Provenance {
            model_id: "local".to_string(),
            model_version: "1".to_string(),
            modality: "rgb".to_string(),
            backend: BackendKind::InProcess,
            run_id: "run-local".to_string(),
            latency_ms: 0.0,
            worker_id: None,
        },
    )
}

fn remote_config(endpoint: &str) -> RemoteBackendConfig {
    RemoteBackendConfig {
        enabled: true,
        endpoint: endpoint.to_string(),
        data_egress: DataEgressPolicy {
            allowed: true,
            allow_loopback: true,
            mask_inputs: true,
        },
        allow_hosts: vec!["127.0.0.1".to_string()],
        timeout_ms: 2_000,
        max_retries: 0,
        retry_base_ms: 1,
        ..Default::default()
    }
}

struct StubBackend {
    outputs: Vec<InferenceOutput>,
}

#[async_trait]
impl ModelBackend for StubBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::InProcess
    }

    async fn health(&self) -> BackendHealth {
        BackendHealth::healthy()
    }

    async fn load(&self, _spec: &RuntimeModelSpec) -> Result<LoadedModel, BackendError> {
        Err(BackendError::Disabled)
    }

    async fn infer(
        &self,
        _request: InferenceRequest,
    ) -> Result<Vec<InferenceOutput>, BackendError> {
        Ok(self.outputs.clone())
    }

    async fn unload(&self, _model_id: &str, _version: &str) -> Result<(), BackendError> {
        Ok(())
    }

    async fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            supports_batching: false,
            max_batch: 1,
            supports_dynamic_shape: true,
            execution_providers: Vec::new(),
            backends: vec![BackendKind::InProcess],
            egress: EgressClass::None,
        }
    }
}

#[tokio::test]
async fn disabled_backend_returns_disabled() {
    let backend = RemoteBackend::new(RemoteBackendConfig::default());
    let error = backend
        .infer(sample_request())
        .await
        .expect_err("默认配置必须禁用远程推理");
    assert_eq!(error, BackendError::Disabled);
}

#[tokio::test]
async fn egress_denied_returns_unauthorized() {
    let mut config = remote_config("http://example.com");
    config.data_egress.allowed = false;
    let backend = RemoteBackend::new(config);
    let error = backend
        .infer(sample_request())
        .await
        .expect_err("未授权出域必须失败");
    assert_eq!(error, BackendError::Unauthorized);
}

#[tokio::test]
async fn whitelist_blocks_non_allowlisted_host() {
    let mut config = remote_config("http://example.com");
    config.allow_hosts = vec!["allowed.example".to_string()];
    let backend = RemoteBackend::new(config);
    let error = backend
        .infer(sample_request())
        .await
        .expect_err("白名单外主机必须被拦截");
    assert_eq!(error, BackendError::Unauthorized);
}

#[tokio::test]
async fn loopback_is_blocked_for_remote_by_default() {
    let server = spawn_mock(|_, _stream| {});
    let mut config = remote_config(&server.url());
    config.data_egress.allow_loopback = false;
    let backend = RemoteBackend::new(config);
    let error = backend
        .infer(sample_request())
        .await
        .expect_err("remote 默认不允许 loopback");
    assert_eq!(error, BackendError::Unauthorized);
}

#[tokio::test]
async fn metadata_address_is_blocked() {
    let mut config = remote_config("http://169.254.169.254");
    config.allow_hosts = vec!["169.254.169.254".to_string()];
    config.timeout_ms = 200;
    let backend = RemoteBackend::new(config);
    let error = backend
        .infer(sample_request())
        .await
        .expect_err("云元数据地址必须被拒绝");
    assert_eq!(error, BackendError::Unauthorized);
}

#[tokio::test]
async fn timeout_then_retry_succeeds() {
    let server = spawn_mock(|index, mut stream| {
        let _ = read_request(&mut stream);
        if index == 0 {
            thread::sleep(Duration::from_millis(250));
        }
        respond_ok(&mut stream);
    });
    let mut config = remote_config(&server.url());
    config.timeout_ms = 100;
    config.max_retries = 2;
    config.retry_base_ms = 1;
    let backend = RemoteBackend::new(config);

    let outputs = backend
        .infer(sample_request())
        .await
        .expect("超时后应重试成功");
    assert!(outputs.is_empty());
}

#[tokio::test]
async fn repeated_5xx_opens_breaker() {
    let server = spawn_mock(|_, mut stream| {
        let _ = read_request(&mut stream);
        respond_error(&mut stream, 500, "Internal Server Error");
    });
    let mut config = remote_config(&server.url());
    config.breaker = BreakerConfig {
        failure_threshold: 2,
        cooldown_ms: 60_000,
    };
    let backend = RemoteBackend::new(config);

    let first = backend.infer(sample_request()).await.expect_err("首次 5xx");
    assert!(matches!(first, BackendError::Remote { status: 500, .. }));
    let second = backend.infer(sample_request()).await.expect_err("再次 5xx");
    assert!(matches!(second, BackendError::Remote { status: 500, .. }));
    let third = backend
        .infer(sample_request())
        .await
        .expect_err("熔断打开后快速失败");
    assert!(matches!(third, BackendError::Unavailable(_)));
}

#[tokio::test]
async fn rate_limit_returns_explicit_error() {
    let server = spawn_mock(|_, mut stream| {
        let _ = read_request(&mut stream);
        respond_ok(&mut stream);
    });
    let mut config = remote_config(&server.url());
    config.rate_limit = RateLimitConfig {
        per_sec: Some(1),
        per_min: None,
    };
    let backend = RemoteBackend::new(config);

    backend
        .infer(sample_request())
        .await
        .expect("首次调用应放行");
    let error = backend
        .infer(sample_request())
        .await
        .expect_err("超限必须返回限流错误");
    assert_eq!(error, BackendError::RateLimited);
}

#[tokio::test]
async fn quota_exceeded_returns_explicit_error() {
    let server = spawn_mock(|_, mut stream| {
        let _ = read_request(&mut stream);
        respond_ok(&mut stream);
    });
    let mut config = remote_config(&server.url());
    config.quota = Quota {
        max_calls: Some(1),
        max_bytes: None,
    };
    let backend = RemoteBackend::new(config);

    backend
        .infer(sample_request())
        .await
        .expect("首次调用应计入配额");
    let error = backend
        .infer(sample_request())
        .await
        .expect_err("配额用尽必须返回明确错误");
    assert_eq!(error, BackendError::QuotaExceeded);
}

#[tokio::test]
async fn invalid_response_returns_error() {
    let server = spawn_mock(|_, mut stream| {
        let _ = read_request(&mut stream);
        respond(&mut stream, 200, "OK", "not-json");
    });
    let backend = RemoteBackend::new(remote_config(&server.url()));
    let error = backend
        .infer(sample_request())
        .await
        .expect_err("非法响应必须报错");
    assert!(matches!(error, BackendError::InvalidResponse(_)));
}

#[tokio::test]
async fn degradation_skip_returns_empty_and_audits() {
    let audit = Arc::new(MemoryAudit::new());
    let server = spawn_mock(|_, mut stream| {
        let _ = read_request(&mut stream);
        respond_error(&mut stream, 503, "Service Unavailable");
    });
    let mut config = remote_config(&server.url());
    config.degradation = DegradationPolicy::Skip;
    let backend = RemoteBackend::new(config).with_audit(audit.clone());

    let outputs = backend
        .infer(sample_request())
        .await
        .expect("Skip 策略返回空结果");
    assert!(outputs.is_empty());

    let events = audit.events();
    assert_eq!(events.len(), 1);
    assert!(matches!(events[0].result, AuditResult::Degraded { .. }));
    assert_eq!(events[0].outputs, 0);
    assert_eq!(events[0].egress, EgressClass::ThirdParty);
}

#[tokio::test]
async fn degradation_fail_task_returns_error() {
    let server = spawn_mock(|_, mut stream| {
        let _ = read_request(&mut stream);
        respond_error(&mut stream, 500, "Internal Server Error");
    });
    let mut config = remote_config(&server.url());
    config.degradation = DegradationPolicy::FailTask;
    let backend = RemoteBackend::new(config);

    let error = backend
        .infer(sample_request())
        .await
        .expect_err("FailTask 必须把错误上抛");
    assert!(matches!(error, BackendError::Remote { status: 500, .. }));
}

#[tokio::test]
async fn degradation_fallback_local_delegates() {
    let server = spawn_mock(|_, mut stream| {
        let _ = read_request(&mut stream);
        respond_error(&mut stream, 500, "Internal Server Error");
    });
    let mut config = remote_config(&server.url());
    config.degradation = DegradationPolicy::FallbackLocal;
    let fallback = Arc::new(StubBackend {
        outputs: vec![sample_output()],
    });
    let backend = RemoteBackend::new(config).with_fallback(fallback);

    let outputs = backend
        .infer(sample_request())
        .await
        .expect("FallbackLocal 应返回本地结果");
    assert_eq!(outputs.len(), 1);
}

#[tokio::test]
async fn audit_redacts_credentials_and_keeps_host() {
    let audit = Arc::new(MemoryAudit::new());
    let server = spawn_mock(|_, mut stream| {
        let _ = read_request(&mut stream);
        respond_error(&mut stream, 500, "Internal Server Error");
    });
    let mut config = remote_config(&server.url());
    config.auth = RemoteAuth::bearer("unit-test-token");
    let config_debug = format!("{config:?}");
    assert!(!config_debug.contains("unit-test-token"));

    let backend = RemoteBackend::new(config).with_audit(audit.clone());
    let _ = backend.infer(sample_request()).await;

    let events = audit.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].endpoint_host, "127.0.0.1");
    assert_eq!(events[0].model_id.as_deref(), Some("fire"));

    let serialized = serde_json::to_string(&events[0]).expect("审计可序列化");
    assert!(!serialized.contains("unit-test-token"));
    assert!(!serialized.contains("frames"));
}

#[tokio::test]
async fn sidecar_allows_loopback() {
    let server = spawn_mock(|_, mut stream| {
        let _ = read_request(&mut stream);
        respond_ok(&mut stream);
    });
    let backend = SidecarBackend::new(server.url(), 2_000);
    let outputs = backend
        .infer(sample_request())
        .await
        .expect("sidecar 允许 loopback");
    assert!(outputs.is_empty());
}

#[tokio::test]
async fn edge_backend_is_explicitly_unavailable() {
    let error = EdgeBackend::new()
        .infer(sample_request())
        .await
        .expect_err("边缘后端尚未接入");
    match error {
        BackendError::Unavailable(message) => {
            assert!(message.contains("edge dispatcher not configured"))
        }
        other => panic!("unexpected error: {other:?}"),
    }
}
