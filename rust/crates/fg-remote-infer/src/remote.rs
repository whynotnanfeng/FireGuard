//! 远程模型后端（M1-06）：默认关闭，开启后必须经过出域校验、审计、配额与降级策略。
//!
//! 安全边界：
//! - 只允许 `http`/`https`，拒绝带 userinfo 的 URL、loopback（sidecar 例外）、
//!   link-local、未指定地址与常见云元数据地址；
//! - `allow_hosts` 非空时按主机名白名单放行，为空且未允许 loopback 时一律拒绝（fail closed）；
//! - 重试只针对幂等错误（超时、5xx），熔断打开后快速失败；
//! - 限流与配额超限返回明确错误，不静默降级；
//! - 审计只记录动作、模型、主机、出域等级、耗时与结果类别，不含画面与凭据。

use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use fg_contracts::events::HealthStatus;
use fg_contracts::ports::inference_runtime::{InferenceRequest, LoadedModel, RuntimeModelSpec};
use fg_contracts::ports::model_backend::{
    BackendCapabilities, BackendError, BackendHealth, EgressClass, ModelBackend,
};
use fg_domain::provenance::BackendKind;
use fg_domain::result::InferenceOutput;
use fg_domain::time::now_epoch_ms;
use parking_lot::Mutex;
use reqwest::Url;
use serde::{Deserialize, Serialize};

use crate::audit::{AuditResult, AuditSink, RemoteAction, RemoteAudit};
use crate::transport::HttpTransport;

/// 远端凭据；`Debug` 输出固定脱敏，避免日志与 panic 信息泄露 token。
#[derive(Clone, Default)]
pub struct RemoteAuth {
    token: Option<String>,
}

impl RemoteAuth {
    pub fn none() -> Self {
        Self::default()
    }

    /// 以原始 token 构造；调用方负责轮换与安全存储。
    pub fn bearer(token: impl Into<String>) -> Self {
        let token = token.into();
        Self {
            token: if token.trim().is_empty() {
                None
            } else {
                Some(token)
            },
        }
    }

    /// 从环境变量读取 token；未设置时视为无凭据。
    pub fn from_env(var: &str) -> Self {
        match std::env::var(var) {
            Ok(value) => Self::bearer(value),
            Err(_) => Self::default(),
        }
    }

    pub fn is_configured(&self) -> bool {
        self.token.is_some()
    }

    fn token(&self) -> Option<&str> {
        self.token.as_deref()
    }
}

impl std::fmt::Debug for RemoteAuth {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RemoteAuth")
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// 熔断参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BreakerConfig {
    pub failure_threshold: u32,
    pub cooldown_ms: u64,
}

impl Default for BreakerConfig {
    fn default() -> Self {
        Self {
            failure_threshold: 5,
            cooldown_ms: 30_000,
        }
    }
}

/// 限流参数；`None` 表示该维度不限制。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RateLimitConfig {
    pub per_sec: Option<u32>,
    pub per_min: Option<u32>,
}

/// 调用配额；按次数与字节数分别计量，任一超限即拒绝。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Quota {
    pub max_calls: Option<u64>,
    pub max_bytes: Option<u64>,
}

/// 远程不可用时的显式降级策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DegradationPolicy {
    /// 跳过本批推理并返回空结果（审计与日志必须留痕）。
    Skip,
    /// 回退到注入的本地后端；未注入时返回显式错误。
    FallbackLocal,
    /// 让任务失败并把错误上抛。
    #[default]
    FailTask,
}

/// 数据出域策略。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataEgressPolicy {
    /// 全局数据出域开关；false 时所有调用被拒绝。
    pub allowed: bool,
    /// 是否允许 loopback（sidecar 需要，remote 默认禁止）。
    pub allow_loopback: bool,
    /// 是否要求远端对入参做脱敏（通过请求头告知对端）。
    pub mask_inputs: bool,
}

impl Default for DataEgressPolicy {
    fn default() -> Self {
        Self {
            allowed: false,
            allow_loopback: false,
            mask_inputs: true,
        }
    }
}

/// 远程后端配置。
#[derive(Debug, Clone)]
pub struct RemoteBackendConfig {
    pub enabled: bool,
    pub endpoint: String,
    pub auth: RemoteAuth,
    pub timeout_ms: u64,
    pub max_retries: u32,
    pub retry_base_ms: u64,
    pub breaker: BreakerConfig,
    pub rate_limit: RateLimitConfig,
    pub allow_hosts: Vec<String>,
    pub data_egress: DataEgressPolicy,
    pub degradation: DegradationPolicy,
    pub quota: Quota,
}

impl Default for RemoteBackendConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            endpoint: String::new(),
            auth: RemoteAuth::none(),
            timeout_ms: 5_000,
            max_retries: 2,
            retry_base_ms: 50,
            breaker: BreakerConfig::default(),
            rate_limit: RateLimitConfig::default(),
            allow_hosts: Vec::new(),
            data_egress: DataEgressPolicy::default(),
            degradation: DegradationPolicy::default(),
            quota: Quota::default(),
        }
    }
}

struct Breaker {
    failure_threshold: u32,
    cooldown: Duration,
    failures: u32,
    open_until: Option<Instant>,
}

impl Breaker {
    fn new(config: &BreakerConfig) -> Self {
        Self {
            failure_threshold: config.failure_threshold.max(1),
            cooldown: Duration::from_millis(config.cooldown_ms),
            failures: 0,
            open_until: None,
        }
    }

    fn allow(&mut self) -> bool {
        match self.open_until {
            Some(until) if Instant::now() < until => false,
            Some(_) => {
                // 冷却结束：半开状态下放行一次，成功即完全恢复。
                self.open_until = None;
                self.failures = 0;
                true
            }
            None => true,
        }
    }

    fn record_failure(&mut self) {
        if self.open_until.is_some() {
            return;
        }
        self.failures = self.failures.saturating_add(1);
        if self.failures >= self.failure_threshold {
            self.open_until = Some(Instant::now() + self.cooldown);
        }
    }

    fn record_success(&mut self) {
        self.failures = 0;
        self.open_until = None;
    }
}

struct Window {
    start: Instant,
    count: u32,
}

impl Window {
    fn new() -> Self {
        Self {
            start: Instant::now(),
            count: 0,
        }
    }

    fn try_acquire(&mut self, limit: Option<u32>, span: Duration, now: Instant) -> bool {
        if now.duration_since(self.start) >= span {
            self.start = now;
            self.count = 0;
        }
        match limit {
            Some(limit) if self.count >= limit => false,
            _ => {
                self.count = self.count.saturating_add(1);
                true
            }
        }
    }
}

struct RateLimiter {
    per_sec: Option<u32>,
    per_min: Option<u32>,
    second: Window,
    minute: Window,
}

impl RateLimiter {
    fn new(config: &RateLimitConfig) -> Self {
        Self {
            per_sec: config.per_sec,
            per_min: config.per_min,
            second: Window::new(),
            minute: Window::new(),
        }
    }

    fn check(&mut self) -> Result<(), BackendError> {
        let now = Instant::now();
        if !self
            .second
            .try_acquire(self.per_sec, Duration::from_secs(1), now)
        {
            return Err(BackendError::RateLimited);
        }
        if !self
            .minute
            .try_acquire(self.per_min, Duration::from_secs(60), now)
        {
            return Err(BackendError::RateLimited);
        }
        Ok(())
    }
}

struct QuotaTracker {
    max_calls: Option<u64>,
    max_bytes: Option<u64>,
    calls: u64,
    bytes: u64,
}

impl QuotaTracker {
    fn new(quota: &Quota) -> Self {
        Self {
            max_calls: quota.max_calls,
            max_bytes: quota.max_bytes,
            calls: 0,
            bytes: 0,
        }
    }

    fn check(&self, projected_bytes: u64) -> Result<(), BackendError> {
        if let Some(max_calls) = self.max_calls {
            if self.calls >= max_calls {
                return Err(BackendError::QuotaExceeded);
            }
        }
        if let Some(max_bytes) = self.max_bytes {
            if self.bytes.saturating_add(projected_bytes) > max_bytes {
                return Err(BackendError::QuotaExceeded);
            }
        }
        Ok(())
    }

    fn record(&mut self, bytes: u64) {
        self.calls = self.calls.saturating_add(1);
        self.bytes = self.bytes.saturating_add(bytes);
    }
}

struct RemoteState {
    breaker: Breaker,
    rate_limit: RateLimiter,
    quota: QuotaTracker,
}

impl RemoteState {
    fn new(config: &RemoteBackendConfig) -> Self {
        Self {
            breaker: Breaker::new(&config.breaker),
            rate_limit: RateLimiter::new(&config.rate_limit),
            quota: QuotaTracker::new(&config.quota),
        }
    }
}

/// 远程模型后端。
pub struct RemoteBackend {
    kind: BackendKind,
    config: RemoteBackendConfig,
    transport: HttpTransport,
    state: Mutex<RemoteState>,
    fallback: Option<Arc<dyn ModelBackend>>,
    audit: Option<Arc<dyn AuditSink>>,
}

impl RemoteBackend {
    pub fn new(config: RemoteBackendConfig) -> Self {
        let transport = HttpTransport::new(
            Duration::from_millis(config.timeout_ms.max(1)),
            config.auth.token().map(str::to_string),
        );
        let state = RemoteState::new(&config);
        Self {
            kind: BackendKind::Remote,
            config,
            transport,
            state: Mutex::new(state),
            fallback: None,
            audit: None,
        }
    }

    /// sidecar 复用同一实现，只改部署形态与出域等级。
    pub(crate) fn with_kind(mut self, kind: BackendKind) -> Self {
        self.kind = kind;
        self
    }

    pub fn with_fallback(mut self, fallback: Arc<dyn ModelBackend>) -> Self {
        self.set_fallback(fallback);
        self
    }

    pub fn with_audit(mut self, sink: Arc<dyn AuditSink>) -> Self {
        self.set_audit(sink);
        self
    }

    pub(crate) fn set_fallback(&mut self, fallback: Arc<dyn ModelBackend>) {
        self.fallback = Some(fallback);
    }

    pub(crate) fn set_audit(&mut self, sink: Arc<dyn AuditSink>) {
        self.audit = Some(sink);
    }

    pub fn config(&self) -> &RemoteBackendConfig {
        &self.config
    }

    fn egress_class(&self) -> EgressClass {
        match self.kind {
            BackendKind::Remote => EgressClass::ThirdParty,
            BackendKind::Edge => EgressClass::OrgBoundary,
            _ => EgressClass::None,
        }
    }

    fn endpoint_host(&self) -> String {
        Url::parse(&self.config.endpoint)
            .ok()
            .and_then(|url| url.host_str().map(str::to_string))
            .unwrap_or_else(|| "<invalid>".to_string())
    }

    fn endpoint(&self, path: &str) -> Result<Url, BackendError> {
        let mut base = Url::parse(&self.config.endpoint)
            .map_err(|_| BackendError::Unavailable("endpoint 不是合法 URL".to_string()))?;
        if !base.path().ends_with('/') {
            let with_slash = format!("{}/", base.path());
            base.set_path(&with_slash);
        }
        base.join(path)
            .map_err(|_| BackendError::Unavailable("endpoint 拼接失败".to_string()))
    }

    fn validate_endpoint(&self, url: &Url) -> Result<(), BackendError> {
        if !matches!(url.scheme(), "http" | "https") {
            return Err(BackendError::Unauthorized);
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(BackendError::Unauthorized);
        }
        let host = url
            .host_str()
            .ok_or(BackendError::Unauthorized)?
            .to_ascii_lowercase();
        if matches!(
            host.as_str(),
            "metadata" | "metadata.google.internal" | "metadata.azure.internal"
        ) {
            return Err(BackendError::Unauthorized);
        }

        let ip = host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<IpAddr>()
            .ok();
        if let Some(ip) = ip {
            if is_metadata_ip(ip) || ip.is_unspecified() || is_link_local(ip) {
                return Err(BackendError::Unauthorized);
            }
        }

        let loopback = host == "localhost" || ip.map(|value| value.is_loopback()).unwrap_or(false);
        if loopback && !self.config.data_egress.allow_loopback {
            return Err(BackendError::Unauthorized);
        }

        let whitelisted = self.config.allow_hosts.iter().any(|allowed| {
            let allowed = allowed.to_ascii_lowercase();
            allowed == "*" || allowed == host
        });
        // 空白名单且未允许 loopback 时 fail closed，避免“忘记配置”变成任意出域。
        if !whitelisted && !(loopback && self.config.data_egress.allow_loopback) {
            return Err(BackendError::Unauthorized);
        }
        Ok(())
    }

    fn record_audit(
        &self,
        action: RemoteAction,
        model: Option<(&str, &str)>,
        started: Instant,
        result: AuditResult,
        outputs: usize,
    ) {
        let Some(sink) = &self.audit else {
            return;
        };
        let (model_id, model_version) = match model {
            Some((id, version)) => (Some(id.to_string()), Some(version.to_string())),
            None => (None, None),
        };
        sink.record(RemoteAudit {
            at_ms: now_epoch_ms(),
            action,
            model_id,
            model_version,
            endpoint_host: self.endpoint_host(),
            egress: self.egress_class(),
            latency_ms: started.elapsed().as_millis() as u64,
            result,
            outputs,
        });
    }

    fn should_retry(&self, error: &BackendError, attempt: u32) -> bool {
        error.is_retryable() && attempt < self.config.max_retries
    }

    async fn backoff(&self, attempt: u32) {
        let factor = 1u64 << attempt.min(10);
        let delay_ms = self.config.retry_base_ms.saturating_mul(factor).max(1);
        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
    }

    async fn infer_inner(
        &self,
        request: &InferenceRequest,
    ) -> Result<Vec<InferenceOutput>, BackendError> {
        if !self.config.enabled {
            return Err(BackendError::Disabled);
        }
        if !self.config.data_egress.allowed {
            return Err(BackendError::Unauthorized);
        }
        let url = self.endpoint("v1/infer")?;
        self.validate_endpoint(&url)?;

        let body = serde_json::to_vec(request)
            .map_err(|err| BackendError::InvalidResponse(format!("推理请求序列化失败: {err}")))?;
        let body_len = body.len() as u64;

        {
            let mut state = self.state.lock();
            state.rate_limit.check()?;
            state.quota.check(body_len)?;
            if !state.breaker.allow() {
                return Err(BackendError::Unavailable("熔断器已打开".to_string()));
            }
        }

        let mut attempt = 0;
        loop {
            let failure = match self
                .transport
                .post_json(
                    url.clone(),
                    body.clone(),
                    self.config.data_egress.mask_inputs,
                )
                .await
            {
                Ok(response) if response.status().is_success() => {
                    let bytes = response
                        .bytes()
                        .await
                        .map_err(crate::transport::map_transport_error)?;
                    let outputs: Vec<InferenceOutput> =
                        serde_json::from_slice(&bytes).map_err(|err| {
                            BackendError::InvalidResponse(format!("无法解析推理响应: {err}"))
                        })?;
                    if outputs.iter().any(|output| !output.is_consistent()) {
                        return Err(BackendError::InvalidResponse(
                            "推理响应的 output_kind 与 payload 不一致".to_string(),
                        ));
                    }
                    {
                        let mut state = self.state.lock();
                        state.breaker.record_success();
                        state.quota.record(body_len);
                    }
                    return Ok(outputs);
                }
                Ok(response) => BackendError::Remote {
                    status: response.status().as_u16(),
                    message: response
                        .status()
                        .canonical_reason()
                        .unwrap_or("远端错误")
                        .to_string(),
                },
                Err(error) => error,
            };

            self.state.lock().breaker.record_failure();
            if !self.should_retry(&failure, attempt) {
                return Err(failure);
            }
            attempt = attempt.saturating_add(1);
            self.backoff(attempt).await;
        }
    }

    async fn load_inner(&self, spec: &RuntimeModelSpec) -> Result<LoadedModel, BackendError> {
        if !self.config.enabled {
            return Err(BackendError::Disabled);
        }
        if !self.config.data_egress.allowed {
            return Err(BackendError::Unauthorized);
        }
        let url = self.endpoint("v1/models/load")?;
        self.validate_endpoint(&url)?;
        let body = serde_json::to_vec(spec)
            .map_err(|err| BackendError::LoadFailed(format!("加载请求序列化失败: {err}")))?;

        let response = self
            .transport
            .post_json(url, body, self.config.data_egress.mask_inputs)
            .await?;
        let status = response.status();
        if matches!(status.as_u16(), 401 | 403) {
            return Err(BackendError::Unauthorized);
        }
        if !status.is_success() {
            return Err(BackendError::LoadFailed(format!(
                "远端加载失败（状态码 {}）",
                status.as_u16()
            )));
        }

        let bytes = response
            .bytes()
            .await
            .map_err(crate::transport::map_transport_error)?;
        if bytes.is_empty() {
            return Ok(LoadedModel {
                model_id: spec.model_id.clone(),
                version: spec.version.clone(),
                backend: self.kind,
                loaded_at_ms: now_epoch_ms(),
            });
        }
        let mut loaded: LoadedModel = serde_json::from_slice(&bytes)
            .map_err(|err| BackendError::LoadFailed(format!("无法解析加载响应: {err}")))?;
        loaded.backend = self.kind;
        Ok(loaded)
    }

    async fn unload_inner(&self, model_id: &str, version: &str) -> Result<(), BackendError> {
        if !self.config.enabled {
            return Err(BackendError::Disabled);
        }
        if !self.config.data_egress.allowed {
            return Err(BackendError::Unauthorized);
        }
        let url = self.endpoint("v1/models/unload")?;
        self.validate_endpoint(&url)?;
        let body = serde_json::to_vec(&serde_json::json!({
            "model_id": model_id,
            "version": version,
        }))
        .map_err(|err| BackendError::LoadFailed(format!("卸载请求序列化失败: {err}")))?;

        let response = self
            .transport
            .post_json(url, body, self.config.data_egress.mask_inputs)
            .await?;
        let status = response.status();
        if matches!(status.as_u16(), 401 | 403) {
            return Err(BackendError::Unauthorized);
        }
        if !status.is_success() {
            return Err(BackendError::Unavailable(format!(
                "远端卸载失败（状态码 {}）",
                status.as_u16()
            )));
        }
        Ok(())
    }

    async fn health_inner(&self) -> BackendHealth {
        if !self.config.enabled {
            return BackendHealth::unhealthy("远程后端未启用");
        }
        if !self.config.data_egress.allowed {
            return BackendHealth::unhealthy("数据出域未获授权");
        }
        let url = match self.endpoint("v1/health") {
            Ok(url) => url,
            Err(err) => return BackendHealth::unhealthy(err.to_string()),
        };
        if let Err(err) = self.validate_endpoint(&url) {
            return BackendHealth::unhealthy(err.to_string());
        }
        {
            let mut state = self.state.lock();
            if !state.breaker.allow() {
                return BackendHealth::degraded("熔断器已打开");
            }
        }
        match self.transport.get(url).await {
            Ok(response) if response.status().is_success() => BackendHealth::healthy(),
            Ok(response) => BackendHealth::unhealthy(format!(
                "健康检查返回状态码 {}",
                response.status().as_u16()
            )),
            Err(err) => BackendHealth::unhealthy(err.to_string()),
        }
    }

    async fn capabilities_inner(&self) -> BackendCapabilities {
        BackendCapabilities {
            // 远程服务是否支持批处理由对端决定，契约层先保守声明为不支持。
            supports_batching: false,
            max_batch: 1,
            supports_dynamic_shape: true,
            execution_providers: Vec::new(),
            backends: vec![self.kind],
            egress: self.egress_class(),
        }
    }
}

#[async_trait]
impl ModelBackend for RemoteBackend {
    fn kind(&self) -> BackendKind {
        self.kind
    }

    async fn health(&self) -> BackendHealth {
        let started = Instant::now();
        let health = self.health_inner().await;
        let result = if health.status == HealthStatus::Healthy {
            AuditResult::Success
        } else {
            AuditResult::Failure {
                kind: format!("health_{:?}", health.status).to_lowercase(),
            }
        };
        self.record_audit(RemoteAction::Health, None, started, result, 0);
        health
    }

    async fn load(&self, spec: &RuntimeModelSpec) -> Result<LoadedModel, BackendError> {
        let started = Instant::now();
        let result = self.load_inner(spec).await;
        let audit_result = match &result {
            Ok(_) => AuditResult::Success,
            Err(err) => AuditResult::Failure {
                kind: failure_kind(err),
            },
        };
        self.record_audit(
            RemoteAction::Load,
            Some((&spec.model_id, &spec.version)),
            started,
            audit_result,
            0,
        );
        result
    }

    async fn infer(&self, request: InferenceRequest) -> Result<Vec<InferenceOutput>, BackendError> {
        let started = Instant::now();
        let model_id = request.model_id.clone();
        let model_version = request.model_version.clone();

        match self.infer_inner(&request).await {
            Ok(outputs) => {
                self.record_audit(
                    RemoteAction::Infer,
                    Some((&model_id, &model_version)),
                    started,
                    AuditResult::Success,
                    outputs.len(),
                );
                Ok(outputs)
            }
            Err(error) => {
                if error.is_degradable() {
                    match self.config.degradation {
                        DegradationPolicy::Skip => {
                            tracing::warn!(
                                model_id = %model_id,
                                reason = %error,
                                "远程推理不可用，按 Skip 策略跳过本批"
                            );
                            self.record_audit(
                                RemoteAction::Infer,
                                Some((&model_id, &model_version)),
                                started,
                                AuditResult::Degraded {
                                    policy: "skip".to_string(),
                                },
                                0,
                            );
                            return Ok(Vec::new());
                        }
                        DegradationPolicy::FallbackLocal => {
                            if let Some(fallback) = &self.fallback {
                                return match fallback.infer(request).await {
                                    Ok(outputs) => {
                                        tracing::warn!(
                                            model_id = %model_id,
                                            reason = %error,
                                            "远程推理不可用，已回退本地后端"
                                        );
                                        self.record_audit(
                                            RemoteAction::Infer,
                                            Some((&model_id, &model_version)),
                                            started,
                                            AuditResult::Degraded {
                                                policy: "fallback_local".to_string(),
                                            },
                                            outputs.len(),
                                        );
                                        Ok(outputs)
                                    }
                                    Err(fallback_error) => {
                                        tracing::error!(
                                            model_id = %model_id,
                                            reason = %fallback_error,
                                            "本地回退同样失败"
                                        );
                                        self.record_audit(
                                            RemoteAction::Infer,
                                            Some((&model_id, &model_version)),
                                            started,
                                            AuditResult::Failure {
                                                kind: failure_kind(&fallback_error),
                                            },
                                            0,
                                        );
                                        Err(fallback_error)
                                    }
                                };
                            }
                            let error = BackendError::Unavailable(
                                "降级策略为 FallbackLocal，但未注入本地后端".to_string(),
                            );
                            self.record_audit(
                                RemoteAction::Infer,
                                Some((&model_id, &model_version)),
                                started,
                                AuditResult::Failure {
                                    kind: failure_kind(&error),
                                },
                                0,
                            );
                            return Err(error);
                        }
                        DegradationPolicy::FailTask => {}
                    }
                }

                self.record_audit(
                    RemoteAction::Infer,
                    Some((&model_id, &model_version)),
                    started,
                    AuditResult::Failure {
                        kind: failure_kind(&error),
                    },
                    0,
                );
                Err(error)
            }
        }
    }

    async fn unload(&self, model_id: &str, version: &str) -> Result<(), BackendError> {
        let started = Instant::now();
        let result = self.unload_inner(model_id, version).await;
        let audit_result = match &result {
            Ok(()) => AuditResult::Success,
            Err(err) => AuditResult::Failure {
                kind: failure_kind(err),
            },
        };
        self.record_audit(
            RemoteAction::Unload,
            Some((model_id, version)),
            started,
            audit_result,
            0,
        );
        result
    }

    async fn capabilities(&self) -> BackendCapabilities {
        self.capabilities_inner().await
    }
}

fn is_metadata_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let octets = v4.octets();
            octets == [169, 254, 169, 254] || octets == [100, 100, 100, 200]
        }
        IpAddr::V6(v6) => v6.segments() == [0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254],
    }
}

fn is_link_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_link_local(),
        IpAddr::V6(v6) => (v6.segments()[0] & 0xffc0) == 0xfe80,
    }
}

fn failure_kind(error: &BackendError) -> String {
    match error {
        BackendError::Disabled => "disabled".to_string(),
        BackendError::Unauthorized => "unauthorized".to_string(),
        BackendError::Timeout => "timeout".to_string(),
        BackendError::Transport(_) => "transport".to_string(),
        BackendError::Remote { status, .. } => format!("remote_status_{status}"),
        BackendError::RateLimited => "rate_limited".to_string(),
        BackendError::QuotaExceeded => "quota_exceeded".to_string(),
        BackendError::InvalidResponse(_) => "invalid_response".to_string(),
        BackendError::LoadFailed(_) => "load_failed".to_string(),
        BackendError::Unavailable(_) => "unavailable".to_string(),
    }
}
