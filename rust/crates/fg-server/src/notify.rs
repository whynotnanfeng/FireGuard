//! 告警通知渠道（M5-02）：Webhook（HMAC 签名）+ 控制台导出。
//!
//! ## 与 `fg_app::alerts` 的分工
//! `fg_app::alerts` 负责告警状态机与进程内分发（去重/升级/处警），并把告警写入
//! `alerts` 表。本模块是**落库之后**的通知侧：后台 worker 轮询 `alerts` 表增量，
//! 把“新增 / 升级”的告警投递到外部系统。这样通知不依赖某个进程内回调，进程重启也
//! 能按持久化游标补发，且不会把网络 I/O 塞进采集线程。
//!
//! ## 触发语义
//! - 只投递 `status == "new"` 且 `updated_at_ms >` 内存游标的行（启动时游标为 0，
//!   最多回补最近 100 条）；已认领/处置/解决的告警不再通知。
//! - 去重键 = `(alert_id, escalation_level)`：同一条告警的同一级别只发一次；升级后
//!   级别变化会再发一次。内存 LRU 集合有容量上限，长期运行不会无限增长。
//!
//! ## 投递语义
//! - HTTP POST JSON（告警摘要，不含画面），可配置 HMAC-SHA256 签名头
//!   [`SIGNATURE_HEADER`]（`sha256=<hex>`，对原始请求体字节签名）。
//! - 最多 3 次尝试，指数退避（100ms、200ms）；全部失败只记日志与审计，不阻塞后续。
//! - 每次投递写一条 `alert.notify` 审计，detail 含 channel/status。
//!
//! ## 启用条件
//! 仅在配置了 `ALERT_WEBHOOK_URL` 时启动 worker；未配置时记录一条说明日志后退出
//! （控制台渠道是“同时输出”，不是独立启动条件）。

use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;

use crate::audit;
use fg_app::state::AppState;
use fg_store::models::AlertRow;
use fg_store::repo::AlertRepository;

type HmacSha256 = Hmac<Sha256>;

/// 签名头名称；值为 `sha256=<hex>`。
pub const SIGNATURE_HEADER: &str = "X-FireGuard-Signature";

/// 启动时最多回补的最近告警条数。
const BACKFILL_LIMIT: i64 = 100;
/// 去重集合容量上限。
const DEDUPE_CAPACITY: usize = 4096;
/// 单条通知的最大尝试次数（含首次）。
const MAX_ATTEMPTS: u32 = 3;
/// 指数退避基数（毫秒）。
const BACKOFF_BASE_MS: u64 = 100;

/// 通知配置。
#[derive(Debug, Clone)]
pub struct NotifierConfig {
    /// Webhook 地址；`None` 时 worker 不启动。
    pub webhook_url: Option<String>,
    /// 可选 HMAC 密钥；`None` 时不带签名头。
    pub webhook_secret: Option<String>,
    /// 单次 HTTP 请求超时。
    pub timeout: Duration,
    /// 轮询间隔。
    pub interval: Duration,
    /// 是否同时把通知以结构化日志输出。
    pub console: bool,
}

impl Default for NotifierConfig {
    fn default() -> Self {
        Self {
            webhook_url: None,
            webhook_secret: None,
            timeout: Duration::from_millis(5_000),
            interval: Duration::from_secs(5),
            console: false,
        }
    }
}

impl NotifierConfig {
    /// 从环境变量装配。
    pub fn from_env() -> Self {
        let webhook_url = std::env::var("ALERT_WEBHOOK_URL")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        let webhook_secret = std::env::var("ALERT_WEBHOOK_SECRET")
            .ok()
            .filter(|value| !value.is_empty());
        let timeout = Duration::from_millis(env_u64("ALERT_WEBHOOK_TIMEOUT_MS", 5_000).max(1));
        let interval = Duration::from_secs(env_u64("ALERT_NOTIFY_INTERVAL_SECS", 5).max(1));
        let console = env_flag("ALERT_CONSOLE");
        Self {
            webhook_url,
            webhook_secret,
            timeout,
            interval,
            console,
        }
    }

    /// 是否具备启动条件（配置了 webhook 地址）。
    pub fn enabled(&self) -> bool {
        self.webhook_url.is_some()
    }
}

fn env_u64(key: &str, default: u64) -> u64 {
    std::env::var(key)
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(default)
}

fn env_flag(key: &str) -> bool {
    std::env::var(key)
        .ok()
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes"
            )
        })
        .unwrap_or(false)
}

/// 投递载荷：告警摘要，不含画面/证据框。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlertNotificationPayload {
    pub alert_id: String,
    pub task_id: String,
    pub rule_id: String,
    pub severity: String,
    pub status: String,
    pub escalation_level: u32,
    pub hit_count: u64,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub occurred_at_ms: i64,
}

impl AlertNotificationPayload {
    /// 由数据库行构造；证据链文本拼进 `detail`，不携带任何图像数据。
    pub fn from_row(row: &AlertRow) -> Self {
        let evidence: Vec<String> = serde_json::from_str(&row.evidence_json).unwrap_or_default();
        let detail = if evidence.is_empty() {
            None
        } else {
            Some(evidence.join("；"))
        };
        Self {
            alert_id: row.id.clone(),
            task_id: row.task_id.clone(),
            rule_id: row.rule_id.clone(),
            severity: row.severity.clone(),
            status: row.status.clone(),
            escalation_level: row.escalation_level.max(0) as u32,
            hit_count: row.hit_count.max(0) as u64,
            title: format!("规则 {} 触发告警", row.rule_id),
            detail,
            occurred_at_ms: row.updated_at_ms,
        }
    }
}

/// 单条通知的投递结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryResult {
    Delivered {
        attempts: u32,
        status: u16,
    },
    Failed {
        attempts: u32,
        status: Option<u16>,
        error: String,
    },
}

/// 一轮轮询中单条告警的处理结果。
#[derive(Debug, Clone)]
pub struct NotifyOutcome {
    pub alert_id: String,
    pub escalation_level: u32,
    pub result: DeliveryResult,
}

impl NotifyOutcome {
    pub fn delivered(&self) -> bool {
        matches!(self.result, DeliveryResult::Delivered { .. })
    }
}

/// 去重集合：`(alert_id, escalation_level)` 的插入即返回是否首次出现；
/// 超出容量按插入顺序淘汰最旧项。
pub struct DedupeSet {
    capacity: usize,
    order: VecDeque<(String, u32)>,
    seen: HashSet<(String, u32)>,
}

impl DedupeSet {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            order: VecDeque::new(),
            seen: HashSet::new(),
        }
    }

    /// 首次插入返回 `true`（需要投递）；重复返回 `false`。
    pub fn insert(&mut self, key: (String, u32)) -> bool {
        if !self.seen.insert(key.clone()) {
            return false;
        }
        self.order.push_back(key);
        while self.order.len() > self.capacity {
            if let Some(oldest) = self.order.pop_front() {
                self.seen.remove(&oldest);
            }
        }
        true
    }
}

impl Default for DedupeSet {
    fn default() -> Self {
        Self::new(DEDUPE_CAPACITY)
    }
}

/// 通知 worker 的内存游标：上次扫描到的最大 `updated_at_ms` 与去重集合。
#[derive(Default)]
pub struct NotifyState {
    pub last_seen_ms: i64,
    pub seen: DedupeSet,
}

/// 通知投递器。无内部可变状态，可跨任务共享；游标由调用方持有。
pub struct Notifier {
    config: NotifierConfig,
    client: reqwest::Client,
}

impl Notifier {
    pub fn new(config: NotifierConfig) -> Self {
        let client = reqwest::Client::builder()
            .timeout(config.timeout)
            .build()
            .unwrap_or_else(|err| {
                tracing::warn!("[Notify] HTTP 客户端构建失败（{err}），回退默认客户端");
                reqwest::Client::new()
            });
        Self { config, client }
    }

    pub fn config(&self) -> &NotifierConfig {
        &self.config
    }

    /// 扫描最近告警并按游标/去重投递；返回本轮实际投递的告警结果。
    pub async fn poll_once(
        &self,
        state: &AppState,
        cursor: &mut NotifyState,
    ) -> Vec<NotifyOutcome> {
        let repo = AlertRepository::from_database(state.pool.clone());
        let (_total, rows) = match repo.list(None, None, BACKFILL_LIMIT, 0).await {
            Ok(result) => result,
            Err(err) => {
                tracing::error!("[Notify] 查询告警失败: {err}");
                return Vec::new();
            }
        };

        // 查询按 updated_at_ms DESC；按时间从旧到新处理，保证通知顺序稳定。
        let mut fresh: Vec<&AlertRow> = rows
            .iter()
            .filter(|row| row.status == "new" && row.updated_at_ms > cursor.last_seen_ms)
            .collect();
        fresh.sort_by(|a, b| {
            a.updated_at_ms
                .cmp(&b.updated_at_ms)
                .then_with(|| a.id.cmp(&b.id))
        });

        let mut outcomes = Vec::new();
        for row in fresh {
            let payload = AlertNotificationPayload::from_row(row);
            cursor.last_seen_ms = cursor.last_seen_ms.max(row.updated_at_ms);
            if !cursor
                .seen
                .insert((payload.alert_id.clone(), payload.escalation_level))
            {
                continue;
            }
            outcomes.push(self.notify_one(state, &payload).await);
        }

        // 即使本轮没有新告警，也把扫描窗口内的最大更新时间记为游标，
        // 避免已认领/已解决的行每轮都被重新过滤。
        if let Some(max_updated) = rows.iter().map(|row| row.updated_at_ms).max() {
            cursor.last_seen_ms = cursor.last_seen_ms.max(max_updated);
        }
        outcomes
    }

    async fn notify_one(
        &self,
        state: &AppState,
        payload: &AlertNotificationPayload,
    ) -> NotifyOutcome {
        if self.config.console {
            let line = serde_json::to_string(payload).unwrap_or_else(|_| "{}".to_string());
            tracing::warn!(target: "alert.notify", alert_id = %payload.alert_id, "{line}");
        }

        let result = self.deliver(payload).await;
        let (audit_result, detail) = match &result {
            DeliveryResult::Delivered { attempts, status } => (
                "success",
                format!("channel=webhook status={status} attempts={attempts}"),
            ),
            DeliveryResult::Failed {
                attempts,
                status,
                error,
            } => (
                "failed",
                format!(
                    "channel=webhook status={} attempts={attempts} error={error}",
                    status
                        .map(|code| code.to_string())
                        .unwrap_or_else(|| "-".to_string())
                ),
            ),
        };
        audit::record_actor(
            state,
            "",
            "",
            "alert.notify",
            &payload.alert_id,
            &detail,
            "system",
            audit_result,
        )
        .await;

        NotifyOutcome {
            alert_id: payload.alert_id.clone(),
            escalation_level: payload.escalation_level,
            result,
        }
    }

    /// 投递单条通知：最多 [`MAX_ATTEMPTS`] 次、指数退避；返回最终结论。
    pub async fn deliver(&self, payload: &AlertNotificationPayload) -> DeliveryResult {
        let Some(url) = self.config.webhook_url.as_deref() else {
            return DeliveryResult::Failed {
                attempts: 0,
                status: None,
                error: "未配置 ALERT_WEBHOOK_URL".to_string(),
            };
        };
        let body = match serde_json::to_vec(payload) {
            Ok(body) => body,
            Err(err) => {
                return DeliveryResult::Failed {
                    attempts: 0,
                    status: None,
                    error: format!("序列化失败: {err}"),
                };
            }
        };
        let signature = self
            .config
            .webhook_secret
            .as_deref()
            .map(|secret| format!("sha256={}", hmac_sha256_hex(secret, &body)));

        let mut last_status = None;
        let mut last_error = String::new();
        for attempt in 1..=MAX_ATTEMPTS {
            let mut request = self
                .client
                .post(url)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body.clone());
            if let Some(signature) = &signature {
                request = request.header(SIGNATURE_HEADER, signature);
            }

            match request.send().await {
                Ok(response) => {
                    let status = response.status();
                    if status.is_success() {
                        return DeliveryResult::Delivered {
                            attempts: attempt,
                            status: status.as_u16(),
                        };
                    }
                    last_status = Some(status.as_u16());
                    last_error = format!("HTTP {}", status.as_u16());
                }
                Err(err) => {
                    last_status = None;
                    last_error = err.to_string();
                }
            }

            if attempt < MAX_ATTEMPTS {
                let backoff = BACKOFF_BASE_MS.saturating_mul(1u64 << (attempt - 1));
                tokio::time::sleep(Duration::from_millis(backoff)).await;
            }
        }

        DeliveryResult::Failed {
            attempts: MAX_ATTEMPTS,
            status: last_status,
            error: last_error,
        }
    }
}

/// 对原始请求体计算 HMAC-SHA256，返回小写十六进制。
pub fn hmac_sha256_hex(secret: &str, body: &[u8]) -> String {
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC 接受任意长度密钥");
    mac.update(body);
    let bytes = mac.finalize().into_bytes();
    let mut hex = String::with_capacity(bytes.len() * 2);
    for byte in bytes.iter() {
        use std::fmt::Write;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// 由 `build_router` 调用：读环境配置，未配置 URL 时记录说明并退出；
/// 进程内只启动一次（`OnceLock` 守卫）。
pub fn spawn_notifier(state: AppState) {
    let config = NotifierConfig::from_env();
    if !config.enabled() {
        tracing::info!("[Notify] 未配置 ALERT_WEBHOOK_URL，告警通知 worker 未启动");
        return;
    }
    static SPAWNED: OnceLock<()> = OnceLock::new();
    if SPAWNED.set(()).is_err() {
        return;
    }
    if !spawn_with_config(state, config) {
        tracing::warn!("[Notify] 通知 worker 启动失败");
    }
}

/// 以显式配置启动通知 worker（供测试/后续管理面复用）；返回是否成功启动。
pub fn spawn_with_config(state: AppState, config: NotifierConfig) -> bool {
    if !config.enabled() {
        return false;
    }
    let notifier = Arc::new(Notifier::new(config));
    let interval = notifier.config.interval;
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        tracing::warn!("[Notify] 当前没有 tokio 运行时，通知 worker 未启动");
        return false;
    };
    handle.spawn(async move {
        let mut cursor = NotifyState::default();
        loop {
            let outcomes = notifier.poll_once(&state, &mut cursor).await;
            if !outcomes.is_empty() {
                tracing::debug!("[Notify] 本轮投递 {} 条告警通知", outcomes.len());
            }
            tokio::time::sleep(interval).await;
        }
    });
    true
}
