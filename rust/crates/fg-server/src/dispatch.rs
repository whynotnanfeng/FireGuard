//! 任务分发协议（M1-03 / M2-03 / M3-02）：control 把任务派发到已注册 worker。
//!
//! ## 默认行为不变
//! `FIREGUARD_DISPATCH_MODE` 默认 `local`：本模块不参与执行路径，control 仍在本机
//! 运行任务，行为与引入分发前完全一致。只有显式 `worker` 模式才会改变
//! `routes::tasks::lifecycle` 的 execute/stop 走向。
//!
//! ## 协议
//! - `POST http://{worker.address}/internal/tasks/{task_id}/execute`
//!   body `{"role":"media-worker"|"inference-worker","task_id":"..."}`；
//! - `POST http://{worker.address}/internal/tasks/{task_id}/stop`
//!   body `{"task_id":"..."}`；
//! - 头 `X-FireGuard-Timestamp: <epoch_ms>`、`X-FireGuard-Signature: sha256=<hex>`；
//! - 签名内容 `"{timestamp}\n{method}\n{path}"`，HMAC-SHA256(secret)。
//!
//! ## 防重放
//! worker 侧拒绝时间戳偏差超过 [`MAX_CLOCK_SKEW_MS`]（30s）的请求；签名比较交给
//! `hmac` 的 `verify_slice` 完成（常量时间）。secret 与完整签名都不写日志。
//!
//! ## 共享前提
//! worker 与 control 必须指向同一个数据库（`FIREGUARD_DATABASE_URL`，SQLite 共享
//! 文件或 PostgreSQL）与同一份存储。任务状态、会话归属和产物目录都按 task_id 定位，
//! 不做跨主机对象存储同步（见交付说明的未实现边界）。

use std::fmt;
use std::time::Duration;

use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;

use fg_app::scheduler::{ScheduleError, TaskKind, TaskRequirement};
use fg_app::state::AppState;
use fg_domain::time::now_epoch_ms;
use fg_store::models::TaskRow;
use fg_store::repo::TaskRepository;

type HmacSha256 = Hmac<Sha256>;

/// 时间戳头；值为 epoch 毫秒。
pub const TIMESTAMP_HEADER: &str = "X-FireGuard-Timestamp";
/// 签名头；值为 `sha256=<hex>`。
pub const SIGNATURE_HEADER: &str = "X-FireGuard-Signature";
/// 请求方法；execute 与 stop 都是 POST。
pub const DISPATCH_METHOD: &str = "POST";
/// 允许的时钟偏差（毫秒）。超过即拒绝，避免旧请求被重放。
pub const MAX_CLOCK_SKEW_MS: i64 = 30_000;
/// worker 模式要求的 secret 最小长度。
pub const MIN_SECRET_LEN: usize = 16;

/// 分发模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchMode {
    /// 进程内执行（默认）。分发代码不参与任何请求路径。
    Local,
    /// 把任务派发到已注册 worker。
    Worker,
}

impl DispatchMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Worker => "worker",
        }
    }

    fn parse(raw: &str) -> Result<Self, DispatchConfigError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "local" | "in-process" | "inprocess" => Ok(Self::Local),
            "worker" | "remote" | "distributed" => Ok(Self::Worker),
            other => Err(DispatchConfigError::InvalidMode(other.to_string())),
        }
    }
}

/// 分发配置。
#[derive(Debug, Clone)]
pub struct DispatchConfig {
    pub mode: DispatchMode,
    /// worker 模式必填；local 模式可缺省。
    pub secret: Option<String>,
    /// 单次派发 HTTP 超时。
    pub timeout: Duration,
    /// 无可用 worker / 派发失败时是否回退本地执行。
    pub allow_local_fallback: bool,
}

impl Default for DispatchConfig {
    fn default() -> Self {
        Self {
            mode: DispatchMode::Local,
            secret: None,
            timeout: Duration::from_millis(10_000),
            allow_local_fallback: true,
        }
    }
}

impl DispatchConfig {
    /// 从环境变量装配。
    ///
    /// # Errors
    ///
    /// `FIREGUARD_DISPATCH_MODE` 非 `local|worker`、或 worker 模式下
    /// `FIREGUARD_DISPATCH_SECRET` 缺失/短于 [`MIN_SECRET_LEN`] 时返回错误，
    /// 调用方（启动入口）应直接失败而不是带着半配置运行。
    pub fn from_env() -> Result<Self, DispatchConfigError> {
        let mode = DispatchMode::parse(&env_string("FIREGUARD_DISPATCH_MODE", ""))?;
        let secret = env_string("FIREGUARD_DISPATCH_SECRET", "")
            .trim()
            .to_string();
        let secret = if secret.is_empty() {
            None
        } else {
            Some(secret)
        };
        if mode == DispatchMode::Worker {
            match &secret {
                None => return Err(DispatchConfigError::SecretMissing),
                Some(value) if value.len() < MIN_SECRET_LEN => {
                    return Err(DispatchConfigError::SecretTooShort {
                        len: value.len(),
                        min: MIN_SECRET_LEN,
                    })
                }
                Some(_) => {}
            }
        }
        let timeout_ms = env_u64("FIREGUARD_DISPATCH_TIMEOUT_MS", 10_000).max(1);
        let allow_local_fallback = env_flag("FIREGUARD_DISPATCH_ALLOW_LOCAL_FALLBACK", true);
        Ok(Self {
            mode,
            secret,
            timeout: Duration::from_millis(timeout_ms),
            allow_local_fallback,
        })
    }

    /// 当前 secret（仅 worker 模式有意义）。
    pub fn worker_secret(&self) -> Option<&str> {
        self.secret.as_deref()
    }
}

/// 分发配置错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchConfigError {
    InvalidMode(String),
    SecretMissing,
    SecretTooShort { len: usize, min: usize },
}

impl fmt::Display for DispatchConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidMode(value) => write!(
                f,
                "FIREGUARD_DISPATCH_MODE 取值非法 \"{value}\"；可选 local / worker"
            ),
            Self::SecretMissing => write!(
                f,
                "FIREGUARD_DISPATCH_MODE=worker 时必须设置 FIREGUARD_DISPATCH_SECRET"
            ),
            Self::SecretTooShort { len, min } => write!(
                f,
                "FIREGUARD_DISPATCH_SECRET 过短（{len} 字符），至少需要 {min} 字符"
            ),
        }
    }
}

impl std::error::Error for DispatchConfigError {}

fn env_string(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}

fn env_u64(key: &str, default: u64) -> u64 {
    std::env::var(key)
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(default)
}

fn env_flag(key: &str, default: bool) -> bool {
    match std::env::var(key) {
        Ok(value) => match value.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" => false,
            _ => default,
        },
        Err(_) => default,
    }
}

/// 分发角色：与 worker 进程的 `--role` 对齐。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DispatchRole {
    MediaWorker,
    InferenceWorker,
}

impl DispatchRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MediaWorker => "media-worker",
            Self::InferenceWorker => "inference-worker",
        }
    }

    /// 流任务交给 media-worker，图片/视频任务交给 inference-worker。
    ///
    /// 调度与派发两条路径共用这一份映射：`TaskKind` 直接决定角色，
    /// 字符串任务类型先归一化成 `TaskKind` 再判断。
    pub fn for_task_kind(kind: TaskKind) -> Self {
        match kind {
            TaskKind::Stream => Self::MediaWorker,
            TaskKind::File => Self::InferenceWorker,
        }
    }

    /// 按数据库任务类型（`stream` / `image` / `video`）映射角色。
    pub fn for_task_type(task_type: &str) -> Self {
        let kind = if task_type == "stream" {
            TaskKind::Stream
        } else {
            TaskKind::File
        };
        Self::for_task_kind(kind)
    }

    /// 角色能否承接该类型的任务；worker 侧据此拒绝跑错角色。
    pub fn accepts_task_type(self, task_type: &str) -> bool {
        match self {
            Self::MediaWorker => task_type == "stream",
            Self::InferenceWorker => task_type != "stream",
        }
    }
}

/// 签名错误。worker 侧只需返回 401，不向调用方暴露具体分支以外的信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignatureError {
    MissingTimestamp,
    InvalidTimestamp,
    ClockSkew { skew_ms: i64 },
    MissingSignature,
    MalformedSignature,
    Mismatch,
}

impl fmt::Display for SignatureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingTimestamp => write!(f, "缺少时间戳"),
            Self::InvalidTimestamp => write!(f, "时间戳非法"),
            Self::ClockSkew { skew_ms } => write!(f, "时间戳偏差 {skew_ms}ms 超出窗口"),
            Self::MissingSignature => write!(f, "缺少签名"),
            Self::MalformedSignature => write!(f, "签名格式非法"),
            Self::Mismatch => write!(f, "签名不匹配"),
        }
    }
}

impl std::error::Error for SignatureError {}

/// 被签名覆盖的原始消息：`"{timestamp}\n{method}\n{path}"`。
pub fn signature_message(timestamp_ms: i64, method: &str, path: &str) -> String {
    format!("{timestamp_ms}\n{}\n{path}", method.to_ascii_uppercase())
}

/// 计算签名十六进制串。
pub fn signature_hex(secret: &str, timestamp_ms: i64, method: &str, path: &str) -> String {
    let message = signature_message(timestamp_ms, method, path);
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC 接受任意长度密钥");
    mac.update(message.as_bytes());
    hex_encode(&mac.finalize().into_bytes())
}

/// 计算完整签名头值：`sha256=<hex>`。
pub fn signature_header(secret: &str, timestamp_ms: i64, method: &str, path: &str) -> String {
    format!(
        "sha256={}",
        signature_hex(secret, timestamp_ms, method, path)
    )
}

/// 校验签名与时间戳。
///
/// # Errors
///
/// 时间戳缺失/非法、偏差超过 [`MAX_CLOCK_SKEW_MS`]、签名缺失/格式非法/不匹配时返回
/// 对应错误。签名比较使用 HMAC 的常量时间校验。
pub fn verify_signature(
    secret: &str,
    timestamp_header: Option<&str>,
    signature_header: Option<&str>,
    method: &str,
    path: &str,
    now_ms: i64,
) -> Result<(), SignatureError> {
    let timestamp = timestamp_header
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or(SignatureError::MissingTimestamp)?;
    let timestamp_ms: i64 = timestamp
        .parse()
        .map_err(|_| SignatureError::InvalidTimestamp)?;
    let skew_ms = now_ms.saturating_sub(timestamp_ms);
    if skew_ms.abs() > MAX_CLOCK_SKEW_MS {
        return Err(SignatureError::ClockSkew { skew_ms });
    }

    let signature = signature_header
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or(SignatureError::MissingSignature)?;
    let hex = signature
        .strip_prefix("sha256=")
        .ok_or(SignatureError::MalformedSignature)?;
    let provided = hex_decode(hex).ok_or(SignatureError::MalformedSignature)?;

    let message = signature_message(timestamp_ms, method, path);
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC 接受任意长度密钥");
    mac.update(message.as_bytes());
    mac.verify_slice(&provided)
        .map_err(|_| SignatureError::Mismatch)
}

/// execute 路径。
pub fn execute_path(task_id: &str) -> String {
    format!("/internal/tasks/{task_id}/execute")
}

/// stop 路径。
pub fn stop_path(task_id: &str) -> String {
    format!("/internal/tasks/{task_id}/stop")
}

/// 派发请求体。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InternalExecuteRequest {
    pub role: DispatchRole,
    pub task_id: String,
}

/// 停止请求体。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InternalStopRequest {
    pub task_id: String,
}

/// worker 内部 API 的统一响应：`{accepted, task_id, role, error?}`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InternalAck {
    pub accepted: bool,
    pub task_id: String,
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl InternalAck {
    pub fn ok(task_id: &str, role: &str) -> Self {
        Self {
            accepted: true,
            task_id: task_id.to_string(),
            role: role.to_string(),
            error: None,
        }
    }

    pub fn rejected(task_id: &str, role: &str, error: impl Into<String>) -> Self {
        Self {
            accepted: false,
            task_id: task_id.to_string(),
            role: role.to_string(),
            error: Some(error.into()),
        }
    }
}

/// 派发结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchOutcome {
    /// worker 返回 202：已接受。
    Accepted,
    /// worker 返回 409：任务已被持有（重复派发）。
    AlreadyHeld,
}

/// 派发客户端错误。
#[derive(Debug)]
pub enum DispatchError {
    NotConfigured(String),
    Connect(String),
    Timeout,
    Request(String),
    Http { status: u16, body: String },
}

impl fmt::Display for DispatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotConfigured(detail) => write!(f, "分发未配置：{detail}"),
            Self::Connect(detail) => write!(f, "worker 连接失败：{detail}"),
            Self::Timeout => write!(f, "worker 响应超时"),
            Self::Request(detail) => write!(f, "worker 请求失败：{detail}"),
            Self::Http { status, body } => write!(f, "worker 返回 HTTP {status}：{body}"),
        }
    }
}

impl std::error::Error for DispatchError {}

/// 用环境配置派发一次 execute。
///
/// # Errors
///
/// 未配置 secret、连接失败、超时、worker 返回非 202/409 时返回 [`DispatchError`]。
pub async fn dispatch_execute(
    worker_addr: &str,
    task_id: &str,
    role: DispatchRole,
) -> Result<DispatchOutcome, DispatchError> {
    let config =
        DispatchConfig::from_env().map_err(|err| DispatchError::NotConfigured(err.to_string()))?;
    dispatch_execute_with(&config, worker_addr, task_id, role).await
}

/// 用环境配置派发一次 stop。
pub async fn dispatch_stop(
    worker_addr: &str,
    task_id: &str,
) -> Result<DispatchOutcome, DispatchError> {
    let config =
        DispatchConfig::from_env().map_err(|err| DispatchError::NotConfigured(err.to_string()))?;
    dispatch_stop_with(&config, worker_addr, task_id).await
}

/// 用显式配置派发 execute（测试/管理面复用，不读环境）。
pub async fn dispatch_execute_with(
    config: &DispatchConfig,
    worker_addr: &str,
    task_id: &str,
    role: DispatchRole,
) -> Result<DispatchOutcome, DispatchError> {
    let secret = config.secret.as_deref().ok_or_else(|| {
        DispatchError::NotConfigured("worker 模式缺少 FIREGUARD_DISPATCH_SECRET".to_string())
    })?;
    let path = execute_path(task_id);
    let body = InternalExecuteRequest {
        role,
        task_id: task_id.to_string(),
    };
    post_signed(config, secret, worker_addr, &path, &body).await
}

/// 用显式配置派发 stop（测试/管理面复用，不读环境）。
pub async fn dispatch_stop_with(
    config: &DispatchConfig,
    worker_addr: &str,
    task_id: &str,
) -> Result<DispatchOutcome, DispatchError> {
    let secret = config.secret.as_deref().ok_or_else(|| {
        DispatchError::NotConfigured("worker 模式缺少 FIREGUARD_DISPATCH_SECRET".to_string())
    })?;
    let path = stop_path(task_id);
    let body = InternalStopRequest {
        task_id: task_id.to_string(),
    };
    post_signed(config, secret, worker_addr, &path, &body).await
}

async fn post_signed<T: Serialize>(
    config: &DispatchConfig,
    secret: &str,
    worker_addr: &str,
    path: &str,
    body: &T,
) -> Result<DispatchOutcome, DispatchError> {
    let url = build_url(worker_addr, path);
    let timestamp = now_epoch_ms();
    let signature = signature_header(secret, timestamp, DISPATCH_METHOD, path);

    let client = reqwest::Client::builder()
        .timeout(config.timeout)
        .build()
        .map_err(|err| DispatchError::Request(err.to_string()))?;
    let response = client
        .post(&url)
        .header(TIMESTAMP_HEADER, timestamp.to_string())
        .header(SIGNATURE_HEADER, signature)
        .json(body)
        .send()
        .await
        .map_err(map_reqwest_error)?;

    match response.status().as_u16() {
        202 => Ok(DispatchOutcome::Accepted),
        409 => Ok(DispatchOutcome::AlreadyHeld),
        status => {
            let body = response.text().await.unwrap_or_default();
            Err(DispatchError::Http {
                status,
                body: truncate(&body, 512),
            })
        }
    }
}

fn build_url(worker_addr: &str, path: &str) -> String {
    let base = worker_addr.trim().trim_end_matches('/');
    if base.contains("://") {
        format!("{base}{path}")
    } else {
        format!("http://{base}{path}")
    }
}

fn map_reqwest_error(err: reqwest::Error) -> DispatchError {
    if err.is_timeout() {
        DispatchError::Timeout
    } else if err.is_connect() {
        DispatchError::Connect(err.to_string())
    } else {
        DispatchError::Request(err.to_string())
    }
}

fn truncate(value: &str, max: usize) -> String {
    if value.chars().count() <= max {
        return value.to_string();
    }
    value.chars().take(max).collect()
}

fn hex_encode(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn hex_decode(hex: &str) -> Option<Vec<u8>> {
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    let mut bytes = Vec::with_capacity(hex.len() / 2);
    let raw = hex.as_bytes();
    let (pairs, _) = raw.as_chunks::<2>();
    for pair in pairs {
        let text = std::str::from_utf8(pair).ok()?;
        bytes.push(u8::from_str_radix(text, 16).ok()?);
    }
    Some(bytes)
}

/// 选中的派发目标。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchTarget {
    pub worker_id: String,
    pub address: String,
}

/// worker 选择失败：调度约束（配额/容量）与数据库读取分开表达。
#[derive(Debug)]
pub enum SelectError {
    Schedule(ScheduleError),
    Db(String),
}

impl fmt::Display for SelectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Schedule(err) => write!(f, "{err}"),
            Self::Db(err) => write!(f, "读取任务模型失败：{err}"),
        }
    }
}

impl std::error::Error for SelectError {}

/// 按任务需求（kind / 模型列表 / GPU 要求 / 租户）从全局调度器挑一个 worker。
///
/// 返回 `Ok(None)` 表示当前没有满足约束的空闲 worker（调用方按 fallback 策略处理）；
/// `Err` 只用于数据库读取失败或配额错误。
pub async fn select_worker(
    state: &AppState,
    row: &TaskRow,
) -> Result<Option<DispatchTarget>, SelectError> {
    let repo = TaskRepository::from_database(state.pool.clone());
    let models = repo
        .task_models(&row.id)
        .await
        .map_err(|err| SelectError::Db(err.to_string()))?
        .into_iter()
        .map(|task_model| task_model.model_id)
        .collect();
    let requirement = requirement_for(row, models);
    let now_ms = now_epoch_ms().max(0) as u64;
    let target = crate::routes::scheduler::dispatch_target(&requirement, now_ms)
        .map_err(SelectError::Schedule)?;
    Ok(target.map(|(assignment, address)| DispatchTarget {
        worker_id: assignment.worker_id.as_str().to_string(),
        address,
    }))
}

fn requirement_for(row: &TaskRow, models: Vec<String>) -> TaskRequirement {
    // 租户用于配额统计：优先 tenant_id，其次组织，最后退回属主，保证单租户部署也有稳定键。
    let tenant = if !row.tenant_id.trim().is_empty() {
        row.tenant_id.clone()
    } else if !row.org_id.trim().is_empty() {
        row.org_id.clone()
    } else {
        row.user_id.clone()
    };
    TaskRequirement {
        task_id: row.id.clone(),
        kind: if row.task_type == "stream" {
            TaskKind::Stream
        } else {
            TaskKind::File
        },
        models,
        gpu_required: row.use_gpu != 0,
        vram_need_mb: 0,
        priority: 5,
        tenant,
        preferred_labels: Default::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// 环境变量是进程级全局状态，环境相关用例串行执行。
    static ENV: Mutex<()> = Mutex::new(());

    const DISPATCH_KEYS: [&str; 4] = [
        "FIREGUARD_DISPATCH_MODE",
        "FIREGUARD_DISPATCH_SECRET",
        "FIREGUARD_DISPATCH_TIMEOUT_MS",
        "FIREGUARD_DISPATCH_ALLOW_LOCAL_FALLBACK",
    ];

    fn clear_dispatch_env() {
        for key in DISPATCH_KEYS {
            std::env::remove_var(key);
        }
    }

    struct EnvGuard {
        saved: Vec<(&'static str, Option<String>)>,
    }

    impl EnvGuard {
        fn set(vars: &[(&'static str, &str)]) -> Self {
            let mut saved = Vec::new();
            for key in DISPATCH_KEYS {
                saved.push((key, std::env::var(key).ok()));
                std::env::remove_var(key);
            }
            for (key, value) in vars {
                std::env::set_var(key, value);
            }
            Self { saved }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (key, value) in &self.saved {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    #[test]
    fn config_env_matrix() {
        let _guard = ENV.lock().unwrap_or_else(|err| err.into_inner());

        {
            let _env = EnvGuard::set(&[]);
            let config = DispatchConfig::from_env().expect("默认应可用");
            assert_eq!(config.mode, DispatchMode::Local);
            assert!(config.secret.is_none());
            assert_eq!(config.timeout, Duration::from_millis(10_000));
            assert!(config.allow_local_fallback);
        }

        {
            let _env = EnvGuard::set(&[("FIREGUARD_DISPATCH_MODE", "worker")]);
            let err = DispatchConfig::from_env().expect_err("worker 模式缺 secret 必须报错");
            assert_eq!(err, DispatchConfigError::SecretMissing);
        }

        {
            let _env = EnvGuard::set(&[
                ("FIREGUARD_DISPATCH_MODE", "worker"),
                ("FIREGUARD_DISPATCH_SECRET", "short"),
            ]);
            let err = DispatchConfig::from_env().expect_err("secret 过短必须报错");
            assert!(matches!(
                err,
                DispatchConfigError::SecretTooShort { min: 16, .. }
            ));
        }

        {
            let _env = EnvGuard::set(&[
                ("FIREGUARD_DISPATCH_MODE", "worker"),
                ("FIREGUARD_DISPATCH_SECRET", "0123456789abcdef"),
                ("FIREGUARD_DISPATCH_TIMEOUT_MS", "250"),
                ("FIREGUARD_DISPATCH_ALLOW_LOCAL_FALLBACK", "0"),
            ]);
            let config = DispatchConfig::from_env().expect("完整 worker 配置应可用");
            assert_eq!(config.mode, DispatchMode::Worker);
            assert_eq!(config.worker_secret(), Some("0123456789abcdef"));
            assert_eq!(config.timeout, Duration::from_millis(250));
            assert!(!config.allow_local_fallback);
        }

        {
            let _env = EnvGuard::set(&[("FIREGUARD_DISPATCH_MODE", "bogus")]);
            assert!(matches!(
                DispatchConfig::from_env(),
                Err(DispatchConfigError::InvalidMode(_))
            ));
        }
    }

    #[test]
    fn signature_roundtrip_and_rejections() {
        let secret = "0123456789abcdef";
        let timestamp = 1_700_000_000_000;
        let path = execute_path("task-1");
        let header = signature_header(secret, timestamp, DISPATCH_METHOD, &path);
        assert!(header.starts_with("sha256="));

        verify_signature(
            secret,
            Some(&timestamp.to_string()),
            Some(&header),
            DISPATCH_METHOD,
            &path,
            timestamp,
        )
        .expect("正确签名应通过");

        // 路径不同：签名不覆盖 → 不匹配。
        let wrong_path = execute_path("task-2");
        assert_eq!(
            verify_signature(
                secret,
                Some(&timestamp.to_string()),
                Some(&header),
                DISPATCH_METHOD,
                &wrong_path,
                timestamp,
            ),
            Err(SignatureError::Mismatch)
        );

        // 时间戳过期（>30s）。
        assert_eq!(
            verify_signature(
                secret,
                Some(&timestamp.to_string()),
                Some(&header),
                DISPATCH_METHOD,
                &path,
                timestamp + MAX_CLOCK_SKEW_MS + 1,
            ),
            Err(SignatureError::ClockSkew {
                skew_ms: MAX_CLOCK_SKEW_MS + 1
            })
        );

        // 缺时间戳 / 缺签名 / 格式非法。
        assert_eq!(
            verify_signature(
                secret,
                None,
                Some(&header),
                DISPATCH_METHOD,
                &path,
                timestamp
            ),
            Err(SignatureError::MissingTimestamp)
        );
        assert_eq!(
            verify_signature(
                secret,
                Some(&timestamp.to_string()),
                None,
                DISPATCH_METHOD,
                &path,
                timestamp
            ),
            Err(SignatureError::MissingSignature)
        );
        assert_eq!(
            verify_signature(
                secret,
                Some(&timestamp.to_string()),
                Some("deadbeef"),
                DISPATCH_METHOD,
                &path,
                timestamp
            ),
            Err(SignatureError::MalformedSignature)
        );
    }

    #[test]
    fn signature_message_includes_method_and_path() {
        assert_eq!(
            signature_message(42, "post", "/internal/tasks/t/execute"),
            "42\nPOST\n/internal/tasks/t/execute"
        );
    }

    #[test]
    fn dispatch_role_maps_task_type() {
        assert_eq!(
            DispatchRole::for_task_type("stream"),
            DispatchRole::MediaWorker
        );
        assert_eq!(
            DispatchRole::for_task_type("image"),
            DispatchRole::InferenceWorker
        );
        assert_eq!(
            DispatchRole::for_task_type("video"),
            DispatchRole::InferenceWorker
        );
        assert!(DispatchRole::MediaWorker.accepts_task_type("stream"));
        assert!(!DispatchRole::MediaWorker.accepts_task_type("image"));
        assert!(DispatchRole::InferenceWorker.accepts_task_type("video"));
        assert!(!DispatchRole::InferenceWorker.accepts_task_type("stream"));
    }

    #[test]
    fn build_url_handles_scheme_and_trailing_slash() {
        assert_eq!(
            build_url("127.0.0.1:9000", "/internal/tasks/a/execute"),
            "http://127.0.0.1:9000/internal/tasks/a/execute"
        );
        assert_eq!(
            build_url("https://worker-1/", "/internal/tasks/a/stop"),
            "https://worker-1/internal/tasks/a/stop"
        );
    }

    #[test]
    fn clear_env_leaves_no_residue() {
        let _guard = ENV.lock().unwrap_or_else(|err| err.into_inner());
        let _env = EnvGuard::set(&[("FIREGUARD_DISPATCH_MODE", "worker")]);
        clear_dispatch_env();
        for key in DISPATCH_KEYS {
            assert!(std::env::var(key).is_err());
        }
    }
}
