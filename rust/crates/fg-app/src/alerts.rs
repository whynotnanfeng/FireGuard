//! 告警闭环（M5-02）：去重合并、升级、处警状态机与通知分发。
//!
//! ## 位置与边界
//! 上游是 [`crate::rules`] 的 [`RuleHit`]；本模块把命中聚合成可处警的 [`Alert`]，
//! 再通过 [`NotificationChannel`] 分发。核心逻辑纯内存、同步，便于注入时钟做确定性测试；
//! 网络投递全部下沉到 [`AlertDispatcher`]（有界队列 + 重试 + 背压），绝不阻塞采集线程。
//!
//! ## 状态机
//! ```text
//! New --ack--> Acked --investigate--> Investigating --resolve--> Resolved
//!  |             |                       |
//!  +-------------+-----------------------+--resolve--> Resolved
//! ```
//! 只有 `New` 告警参与自动升级；`Acked` / `Investigating` 表示已有人接手，
//! 不再对空升级。`Resolved` 是终态，之后同去重键再命中会新建一条告警。
//!
//! ## 去重与升级
//! - 去重键 = 规则 + 任务 + 命中类别集合（由 [`RuleHit::dedupe_key`] 生成）。
//! - 去重窗口内同键命中合并到同一条告警，累加命中次数与证据，不重复通知。
//! - 自动升级从 `created_at_ms` 起算，每 `escalation_after_ms` 提升一级；
//!   规则层已判定升级（`RuleHit::escalated`）的命中在创建时直接处于 1 级。
//!
//! ## 当前边界
//! 尚无持久化与 RBAC：告警只存在于内存，`ack` 只记录用户名而不校验权限；
//! 后续由 store / API wave 接入审计与鉴权（见开发计划 M5-02）。

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use fg_contracts::events::{Severity, TaskAlertEvent};

use crate::rules::RuleHit;

/// 告警处警状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlertStatus {
    New,
    Acked,
    Investigating,
    Resolved,
}

/// 告警实体。`hit_count` 记录被去重合并的命中次数，便于前端展示持续时长。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Alert {
    pub id: String,
    pub dedupe_key: String,
    pub rule_id: String,
    pub task_id: String,
    pub severity: Severity,
    pub status: AlertStatus,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub escalation_level: u32,
    pub evidence: Vec<String>,
    pub acked_by: Option<String>,
    pub resolved_at_ms: Option<i64>,
    /// 去重合并的命中次数（新建时为 1）。
    #[serde(default = "default_hit_count")]
    pub hit_count: u64,
}

fn default_hit_count() -> u64 {
    1
}

/// 告警状态机错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AlertError {
    NotFound(String),
    InvalidTransition { from: AlertStatus, to: AlertStatus },
}

impl fmt::Display for AlertError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(id) => write!(f, "告警不存在: {id}"),
            Self::InvalidTransition { from, to } => {
                write!(f, "告警状态不允许从 {from:?} 转到 {to:?}")
            }
        }
    }
}

impl std::error::Error for AlertError {}

/// `ingest` / `escalate` 产生的动作，调用方可据此触发通知或刷新界面。
#[derive(Debug, Clone, PartialEq)]
pub enum AlertAction {
    Created(Alert),
    Merged(Alert),
    Escalated(Alert),
}

impl AlertAction {
    /// 动作对应的告警快照。
    pub fn alert(&self) -> &Alert {
        match self {
            Self::Created(alert) | Self::Merged(alert) | Self::Escalated(alert) => alert,
        }
    }

    /// 取出告警快照。
    pub fn into_alert(self) -> Alert {
        match self {
            Self::Created(alert) | Self::Merged(alert) | Self::Escalated(alert) => alert,
        }
    }

    /// 是否需要通知渠道投递：合并只更新既有告警，不重复打扰。
    pub fn should_notify(&self) -> bool {
        !matches!(self, Self::Merged(_))
    }
}

/// 告警管理器配置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AlertConfig {
    /// 去重窗口：距上次更新不超过该值时合并。
    pub dedupe_window_ms: i64,
    /// 单条告警保留的证据条数上限；0 表示不限制。
    pub max_evidence: usize,
    /// 未处理告警的自动升级间隔。
    pub escalation_after_ms: i64,
    /// 最高升级等级。
    pub max_escalation_level: u32,
}

impl Default for AlertConfig {
    fn default() -> Self {
        Self {
            dedupe_window_ms: 60_000,
            max_evidence: 32,
            escalation_after_ms: 60_000,
            max_escalation_level: 3,
        }
    }
}

/// 告警查询过滤器。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AlertFilter {
    pub task_id: Option<String>,
    pub rule_id: Option<String>,
    pub status: Option<AlertStatus>,
    pub min_severity: Option<Severity>,
    pub limit: Option<usize>,
}

/// 告警闭环管理器。
pub struct AlertManager {
    config: AlertConfig,
    alerts: HashMap<String, Alert>,
    /// 去重键 -> 最近一条告警 ID；告警解决后仍保留，直到被同键新告警覆盖。
    by_dedupe: HashMap<String, String>,
    next_id: u64,
}

impl AlertManager {
    pub fn new(config: AlertConfig) -> Self {
        Self {
            config,
            alerts: HashMap::new(),
            by_dedupe: HashMap::new(),
            next_id: 0,
        }
    }

    /// 读取告警快照。
    pub fn get(&self, alert_id: &str) -> Option<&Alert> {
        self.alerts.get(alert_id)
    }

    /// 吸收一次规则命中：去重窗口内合并，否则新建。
    ///
    /// `now_ms` 由调用方注入，测试可精确控制时间，不依赖系统时钟。
    pub fn ingest(&mut self, hit: &RuleHit, now_ms: i64) -> AlertAction {
        let key = hit.dedupe_key();

        let merge_target = self.by_dedupe.get(&key).and_then(|id| {
            let alert = self.alerts.get(id)?;
            let fresh = alert.status != AlertStatus::Resolved
                && now_ms.saturating_sub(alert.updated_at_ms) <= self.config.dedupe_window_ms;
            if fresh {
                Some(id.clone())
            } else {
                None
            }
        });

        let max_evidence = self.config.max_evidence;
        let merged = merge_target
            .as_deref()
            .and_then(|id| self.alerts.get_mut(id))
            .map(|alert| {
                alert.updated_at_ms = now_ms;
                alert.hit_count += 1;
                alert.severity = alert.severity.max(hit.severity);
                if hit.escalated && alert.escalation_level == 0 {
                    alert.escalation_level = 1;
                    alert.severity = bump_severity(alert.severity);
                }
                merge_evidence(alert, &hit.evidence, max_evidence);
                alert.clone()
            });
        if let Some(alert) = merged {
            return AlertAction::Merged(alert);
        }

        self.next_id += 1;
        let id = format!("alert-{}-{}", hit.task_id, self.next_id);
        let mut severity = hit.severity;
        let mut escalation_level = 0;
        if hit.escalated {
            escalation_level = 1;
            severity = bump_severity(severity);
        }
        let mut alert = Alert {
            id: id.clone(),
            dedupe_key: key.clone(),
            rule_id: hit.rule_id.clone(),
            task_id: hit.task_id.clone(),
            severity,
            status: AlertStatus::New,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            escalation_level,
            evidence: Vec::new(),
            acked_by: None,
            resolved_at_ms: None,
            hit_count: 1,
        };
        merge_evidence(&mut alert, &hit.evidence, self.config.max_evidence);

        self.alerts.insert(id.clone(), alert.clone());
        self.by_dedupe.insert(key, id);
        AlertAction::Created(alert)
    }

    /// 扫描未处理告警并按时间升级；返回需要通知的升级动作。
    ///
    /// 仅 `New` 状态参与升级；级别按 `created_at_ms` 到 `now_ms` 的间隔一次性补齐，
    /// 避免定时器抖动导致漏升。输出按告警 ID 排序，保证结果确定。
    pub fn escalate(&mut self, now_ms: i64) -> Vec<AlertAction> {
        let interval = self.config.escalation_after_ms.max(1);
        let max_level = self.config.max_escalation_level;

        let mut ids: Vec<String> = self.alerts.keys().cloned().collect();
        ids.sort();

        let mut actions = Vec::new();
        for id in ids {
            let Some(alert) = self.alerts.get_mut(&id) else {
                continue;
            };
            if alert.status != AlertStatus::New || alert.escalation_level >= max_level {
                continue;
            }
            let target = escalation_due(alert, now_ms, interval, max_level);
            if target <= alert.escalation_level {
                continue;
            }
            let steps = target - alert.escalation_level;
            for _ in 0..steps {
                alert.severity = bump_severity(alert.severity);
            }
            alert.escalation_level = target;
            alert.updated_at_ms = now_ms;
            actions.push(AlertAction::Escalated(alert.clone()));
        }
        actions
    }

    /// 认领告警；重复认领幂等，已解决告警拒绝。
    pub fn ack(&mut self, alert_id: &str, user: &str, now_ms: i64) -> Result<Alert, AlertError> {
        let alert = self
            .alerts
            .get_mut(alert_id)
            .ok_or_else(|| AlertError::NotFound(alert_id.to_string()))?;
        if alert.status == AlertStatus::Resolved {
            return Err(AlertError::InvalidTransition {
                from: alert.status,
                to: AlertStatus::Acked,
            });
        }
        alert.status = AlertStatus::Acked;
        alert.acked_by = Some(user.to_string());
        alert.updated_at_ms = now_ms;
        Ok(alert.clone())
    }

    /// 进入处置中；已解决告警拒绝。
    pub fn investigate(
        &mut self,
        alert_id: &str,
        user: &str,
        now_ms: i64,
    ) -> Result<Alert, AlertError> {
        let alert = self
            .alerts
            .get_mut(alert_id)
            .ok_or_else(|| AlertError::NotFound(alert_id.to_string()))?;
        if alert.status == AlertStatus::Resolved {
            return Err(AlertError::InvalidTransition {
                from: alert.status,
                to: AlertStatus::Investigating,
            });
        }
        alert.status = AlertStatus::Investigating;
        alert.acked_by = Some(user.to_string());
        alert.updated_at_ms = now_ms;
        Ok(alert.clone())
    }

    /// 解决告警；已解决时幂等返回。
    pub fn resolve(&mut self, alert_id: &str, now_ms: i64) -> Result<Alert, AlertError> {
        let alert = self
            .alerts
            .get_mut(alert_id)
            .ok_or_else(|| AlertError::NotFound(alert_id.to_string()))?;
        if alert.status == AlertStatus::Resolved {
            return Ok(alert.clone());
        }
        alert.status = AlertStatus::Resolved;
        alert.resolved_at_ms = Some(now_ms);
        alert.updated_at_ms = now_ms;
        Ok(alert.clone())
    }

    /// 自动解决：目标消失超过阈值时调用，把原因追加到证据链，便于事后追溯。
    pub fn resolve_with_reason(
        &mut self,
        alert_id: &str,
        reason: &str,
        now_ms: i64,
    ) -> Result<Alert, AlertError> {
        let max_evidence = self.config.max_evidence;
        let alert = self
            .alerts
            .get_mut(alert_id)
            .ok_or_else(|| AlertError::NotFound(alert_id.to_string()))?;
        if alert.status == AlertStatus::Resolved {
            return Ok(alert.clone());
        }
        alert.status = AlertStatus::Resolved;
        alert.resolved_at_ms = Some(now_ms);
        alert.updated_at_ms = now_ms;
        merge_evidence(alert, &[format!("auto_resolve: {reason}")], max_evidence);
        Ok(alert.clone())
    }

    /// 按过滤器查询，结果按更新时间倒序、同时间按 ID 升序。
    pub fn list(&self, filter: &AlertFilter) -> Vec<Alert> {
        let mut alerts: Vec<Alert> = self
            .alerts
            .values()
            .filter(|alert| {
                filter
                    .task_id
                    .as_deref()
                    .is_none_or(|task_id| alert.task_id == task_id)
                    && filter
                        .rule_id
                        .as_deref()
                        .is_none_or(|rule_id| alert.rule_id == rule_id)
                    && filter.status.is_none_or(|status| alert.status == status)
                    && filter
                        .min_severity
                        .is_none_or(|severity| alert.severity >= severity)
            })
            .cloned()
            .collect();
        alerts.sort_by(|a, b| {
            b.updated_at_ms
                .cmp(&a.updated_at_ms)
                .then_with(|| a.id.cmp(&b.id))
        });
        if let Some(limit) = filter.limit {
            alerts.truncate(limit);
        }
        alerts
    }
}

impl Default for AlertManager {
    fn default() -> Self {
        Self::new(AlertConfig::default())
    }
}

fn bump_severity(severity: Severity) -> Severity {
    match severity {
        Severity::Info => Severity::Warning,
        Severity::Warning => Severity::Critical,
        Severity::Critical => Severity::Critical,
    }
}

fn escalation_due(alert: &Alert, now_ms: i64, interval_ms: i64, max_level: u32) -> u32 {
    let elapsed = now_ms.saturating_sub(alert.created_at_ms).max(0);
    let due = elapsed / interval_ms;
    due.clamp(0, i64::from(max_level)) as u32
}

fn merge_evidence(alert: &mut Alert, incoming: &[String], max: usize) {
    for item in incoming {
        if !alert.evidence.contains(item) {
            alert.evidence.push(item.clone());
        }
    }
    if max > 0 && alert.evidence.len() > max {
        let excess = alert.evidence.len() - max;
        alert.evidence.drain(0..excess);
    }
}

/// 通知载荷：与 [`Alert`] 解耦，避免渠道层持有可变状态。
#[derive(Debug, Clone, PartialEq)]
pub struct AlertNotification {
    pub alert_id: String,
    pub dedupe_key: String,
    pub rule_id: String,
    pub task_id: String,
    pub severity: Severity,
    pub status: AlertStatus,
    pub escalation_level: u32,
    pub title: String,
    pub detail: Option<String>,
    pub occurred_at_ms: i64,
}

impl AlertNotification {
    /// 由告警快照生成通知，时间取最近一次更新时间。
    pub fn from_alert(alert: &Alert) -> Self {
        Self {
            alert_id: alert.id.clone(),
            dedupe_key: alert.dedupe_key.clone(),
            rule_id: alert.rule_id.clone(),
            task_id: alert.task_id.clone(),
            severity: alert.severity,
            status: alert.status,
            escalation_level: alert.escalation_level,
            title: format!("规则 {} 触发告警", alert.rule_id),
            detail: if alert.evidence.is_empty() {
                None
            } else {
                Some(alert.evidence.join("；"))
            },
            occurred_at_ms: alert.updated_at_ms,
        }
    }
}

/// 映射为跨进程事件契约（不直接发送网络）。
///
/// 证据当前是文本链，`boxes` 留空；后续接入证据框后由调用方补充。
pub fn to_task_alert_event(alert: &Alert, org_id: impl Into<String>) -> TaskAlertEvent {
    TaskAlertEvent {
        alert_id: alert.id.clone(),
        task_id: alert.task_id.clone(),
        org_id: org_id.into(),
        severity: alert.severity,
        title: format!("规则 {} 触发告警", alert.rule_id),
        detail: if alert.evidence.is_empty() {
            None
        } else {
            Some(alert.evidence.join("；"))
        },
        boxes: Vec::new(),
    }
}

/// 通知渠道端口。
#[async_trait]
pub trait NotificationChannel: Send + Sync {
    async fn send(&self, notification: &AlertNotification) -> Result<(), String>;
}

/// 控制台渠道：把通知写到日志，供便携版默认使用。
pub struct ConsoleChannel;

#[async_trait]
impl NotificationChannel for ConsoleChannel {
    async fn send(&self, notification: &AlertNotification) -> Result<(), String> {
        tracing::warn!(
            "[Alert] {} task={} rule={} severity={:?} level={}",
            notification.alert_id,
            notification.task_id,
            notification.rule_id,
            notification.severity,
            notification.escalation_level
        );
        Ok(())
    }
}

/// 内存渠道：测试用，记录成功投递的通知并可注入连续失败次数。
pub struct MemoryChannel {
    sent: Mutex<Vec<AlertNotification>>,
    remaining_failures: Mutex<usize>,
}

impl MemoryChannel {
    pub fn new() -> Self {
        Self {
            sent: Mutex::new(Vec::new()),
            remaining_failures: Mutex::new(0),
        }
    }

    /// 前 `times` 次发送失败，之后成功；用于验证重试。
    pub fn failing(times: usize) -> Self {
        Self {
            sent: Mutex::new(Vec::new()),
            remaining_failures: Mutex::new(times),
        }
    }

    /// 已成功投递的通知。
    pub fn sent(&self) -> Vec<AlertNotification> {
        self.sent.lock().clone()
    }

    /// 剩余注入失败次数。
    pub fn remaining_failures(&self) -> usize {
        *self.remaining_failures.lock()
    }
}

impl Default for MemoryChannel {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl NotificationChannel for MemoryChannel {
    async fn send(&self, notification: &AlertNotification) -> Result<(), String> {
        {
            let mut remaining = self.remaining_failures.lock();
            if *remaining > 0 {
                *remaining -= 1;
                return Err("模拟通知失败".to_string());
            }
        }
        self.sent.lock().push(notification.clone());
        Ok(())
    }
}

/// 通知分发配置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DispatchConfig {
    /// 有界队列容量，满时丢弃新通知而不是阻塞采集线程。
    pub queue_capacity: usize,
    /// 首次失败后的额外重试次数。
    pub max_retries: u32,
    /// 线性退避基数（毫秒）；0 表示立即重试。
    pub retry_backoff_ms: u64,
}

impl Default for DispatchConfig {
    fn default() -> Self {
        Self {
            queue_capacity: 256,
            max_retries: 2,
            retry_backoff_ms: 200,
        }
    }
}

/// 入队结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchOutcome {
    Enqueued,
    Dropped,
}

/// 单条通知的投递结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryOutcome {
    Delivered { attempts: u32 },
    Failed { attempts: u32 },
}

/// 分发统计，便于暴露到指标与诊断日志。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DispatchStats {
    pub sent: u64,
    pub failed: u64,
    pub dropped: u64,
    pub retried: u64,
}

/// 告警通知分发器：有界队列 + 重试 + 背压。
///
/// [`Self::enqueue`] 使用 `try_send`，队列满时立即返回 [`DispatchOutcome::Dropped`]
/// 并累加丢弃计数，永远不阻塞采集线程。
pub struct AlertDispatcher {
    tx: mpsc::Sender<AlertNotification>,
    config: DispatchConfig,
    sent: AtomicU64,
    failed: AtomicU64,
    dropped: AtomicU64,
    retried: AtomicU64,
}

impl AlertDispatcher {
    /// 创建分发器与消费端；消费端交给 [`Self::run`] 在 tokio 任务中驱动。
    pub fn new(config: DispatchConfig) -> (Arc<Self>, mpsc::Receiver<AlertNotification>) {
        let capacity = config.queue_capacity.max(1);
        let (tx, rx) = mpsc::channel(capacity);
        let dispatcher = Arc::new(Self {
            tx,
            config,
            sent: AtomicU64::new(0),
            failed: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            retried: AtomicU64::new(0),
        });
        (dispatcher, rx)
    }

    /// 非阻塞入队；队列满或已关闭时计数丢弃并告警。
    pub fn enqueue(&self, notification: AlertNotification) -> DispatchOutcome {
        match self.tx.try_send(notification) {
            Ok(()) => DispatchOutcome::Enqueued,
            Err(mpsc::error::TrySendError::Full(_)) => {
                let dropped = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
                tracing::warn!("[Alert] 通知队列已满，丢弃一条（累计 {dropped}）");
                DispatchOutcome::Dropped
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                DispatchOutcome::Dropped
            }
        }
    }

    /// 把动作转成通知并入队；合并动作不通知。
    pub fn dispatch(&self, action: &AlertAction) -> Option<DispatchOutcome> {
        match action {
            AlertAction::Created(alert) | AlertAction::Escalated(alert) => {
                Some(self.enqueue(AlertNotification::from_alert(alert)))
            }
            AlertAction::Merged(_) => None,
        }
    }

    /// 投递单条通知并执行重试；失败只记录日志，不向上传播。
    pub async fn deliver(
        &self,
        notification: &AlertNotification,
        channel: &dyn NotificationChannel,
    ) -> DeliveryOutcome {
        let mut attempt = 0u32;
        loop {
            match channel.send(notification).await {
                Ok(()) => {
                    self.sent.fetch_add(1, Ordering::Relaxed);
                    return DeliveryOutcome::Delivered {
                        attempts: attempt + 1,
                    };
                }
                Err(err) => {
                    if attempt >= self.config.max_retries {
                        self.failed.fetch_add(1, Ordering::Relaxed);
                        tracing::error!(
                            "[Alert] 通知最终失败 alert={} 重试={} 原因={}",
                            notification.alert_id,
                            attempt,
                            err
                        );
                        return DeliveryOutcome::Failed {
                            attempts: attempt + 1,
                        };
                    }
                    attempt += 1;
                    self.retried.fetch_add(1, Ordering::Relaxed);
                    if self.config.retry_backoff_ms > 0 {
                        let backoff = self
                            .config
                            .retry_backoff_ms
                            .saturating_mul(u64::from(attempt));
                        tokio::time::sleep(Duration::from_millis(backoff)).await;
                    }
                }
            }
        }
    }

    /// 消费队列直到所有发送端关闭。
    pub async fn run(
        &self,
        mut rx: mpsc::Receiver<AlertNotification>,
        channel: Arc<dyn NotificationChannel>,
    ) {
        while let Some(notification) = rx.recv().await {
            self.deliver(&notification, channel.as_ref()).await;
        }
    }

    pub fn stats(&self) -> DispatchStats {
        DispatchStats {
            sent: self.sent.load(Ordering::Relaxed),
            failed: self.failed.load(Ordering::Relaxed),
            dropped: self.dropped.load(Ordering::Relaxed),
            retried: self.retried.load(Ordering::Relaxed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manager() -> AlertManager {
        AlertManager::new(AlertConfig::default())
    }

    fn hit(rule_id: &str, task_id: &str, class_name: &str) -> RuleHit {
        RuleHit {
            rule_id: rule_id.into(),
            rule_name: rule_id.into(),
            task_id: task_id.into(),
            at_ms: 0,
            severity: Severity::Warning,
            escalated: false,
            classes: vec![class_name.into()],
            track_ids: vec![1],
            evidence: vec![format!("track=1 class={class_name}")],
        }
    }

    fn sample_alert() -> Alert {
        Alert {
            id: "alert-sample".into(),
            dedupe_key: "r1|task-1|fire".into(),
            rule_id: "r1".into(),
            task_id: "task-1".into(),
            severity: Severity::Warning,
            status: AlertStatus::New,
            created_at_ms: 1000,
            updated_at_ms: 1000,
            escalation_level: 0,
            evidence: vec!["track=1 class=fire".into()],
            acked_by: None,
            resolved_at_ms: None,
            hit_count: 1,
        }
    }

    fn notification(id: &str) -> AlertNotification {
        AlertNotification {
            alert_id: id.into(),
            dedupe_key: "k".into(),
            rule_id: "r1".into(),
            task_id: "task-1".into(),
            severity: Severity::Warning,
            status: AlertStatus::New,
            escalation_level: 0,
            title: "t".into(),
            detail: None,
            occurred_at_ms: 0,
        }
    }

    fn create(manager: &mut AlertManager, rule_id: &str, task_id: &str, at_ms: i64) -> Alert {
        match manager.ingest(&hit(rule_id, task_id, "fire"), at_ms) {
            AlertAction::Created(alert) => alert,
            other => panic!("应新建告警: {other:?}"),
        }
    }

    #[test]
    fn ingest_creates_new_alert() {
        let mut manager = manager();
        let alert = create(&mut manager, "r1", "task-1", 1000);
        assert_eq!(alert.status, AlertStatus::New);
        assert_eq!(alert.hit_count, 1);
        assert_eq!(alert.created_at_ms, 1000);
        assert_eq!(alert.updated_at_ms, 1000);
        assert_eq!(manager.get(&alert.id), Some(&alert));
    }

    #[test]
    fn ingest_merges_within_dedupe_window() {
        let mut manager = manager();
        let first = create(&mut manager, "r1", "task-1", 1000);

        let mut second_hit = hit("r1", "task-1", "fire");
        second_hit.evidence.push("extra-evidence".into());
        match manager.ingest(&second_hit, 2000) {
            AlertAction::Merged(alert) => {
                assert_eq!(alert.id, first.id, "窗口内必须合并到同一条告警");
                assert_eq!(alert.hit_count, 2);
                assert_eq!(alert.updated_at_ms, 2000);
                assert!(alert.evidence.contains(&"extra-evidence".to_string()));
            }
            other => panic!("应合并告警: {other:?}"),
        }
    }

    #[test]
    fn ingest_creates_new_after_window() {
        let mut manager = manager();
        let first = create(&mut manager, "r1", "task-1", 0);
        let later = create(&mut manager, "r1", "task-1", 70_000);
        assert_ne!(first.id, later.id, "超出窗口必须新建");
    }

    #[test]
    fn ingest_after_resolved_creates_new() {
        let mut manager = manager();
        let first = create(&mut manager, "r1", "task-1", 0);
        manager.resolve(&first.id, 1000).expect("应能解决");
        let second = create(&mut manager, "r1", "task-1", 2000);
        assert_ne!(first.id, second.id);
    }

    #[test]
    fn escalate_bumps_level_and_severity() {
        let mut manager = manager();
        let alert = create(&mut manager, "r1", "task-1", 0);
        assert_eq!(alert.severity, Severity::Warning);

        let actions = manager.escalate(61_000);
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            AlertAction::Escalated(escalated) => {
                assert_eq!(escalated.escalation_level, 1);
                assert_eq!(escalated.severity, Severity::Critical);
            }
            other => panic!("应升级: {other:?}"),
        }
    }

    #[test]
    fn escalate_catches_up_multiple_levels() {
        let mut manager = manager();
        create(&mut manager, "r1", "task-1", 0);
        let actions = manager.escalate(200_000);
        match &actions[0] {
            AlertAction::Escalated(escalated) => {
                assert_eq!(escalated.escalation_level, 3);
                assert_eq!(escalated.severity, Severity::Critical);
            }
            other => panic!("应升级: {other:?}"),
        }
    }

    #[test]
    fn escalate_skips_acknowledged_alerts() {
        let mut manager = manager();
        let alert = create(&mut manager, "r1", "task-1", 0);
        manager.ack(&alert.id, "alice", 1000).expect("应能认领");
        assert!(manager.escalate(200_000).is_empty());
    }

    #[test]
    fn ack_records_user() {
        let mut manager = manager();
        let alert = create(&mut manager, "r1", "task-1", 0);
        let acked = manager.ack(&alert.id, "alice", 2000).expect("应能认领");
        assert_eq!(acked.status, AlertStatus::Acked);
        assert_eq!(acked.acked_by.as_deref(), Some("alice"));
        assert_eq!(acked.updated_at_ms, 2000);
    }

    #[test]
    fn ack_missing_alert_errors() {
        let mut manager = manager();
        assert_eq!(
            manager.ack("missing", "alice", 0),
            Err(AlertError::NotFound("missing".into()))
        );
    }

    #[test]
    fn resolve_sets_resolved_at() {
        let mut manager = manager();
        let alert = create(&mut manager, "r1", "task-1", 0);
        let resolved = manager.resolve(&alert.id, 5000).expect("应能解决");
        assert_eq!(resolved.status, AlertStatus::Resolved);
        assert_eq!(resolved.resolved_at_ms, Some(5000));
        // 幂等：再次解决不改变结果。
        assert_eq!(
            manager.resolve(&alert.id, 6000).expect("幂等解决"),
            resolved
        );
    }

    #[test]
    fn ack_after_resolved_errors() {
        let mut manager = manager();
        let alert = create(&mut manager, "r1", "task-1", 0);
        manager.resolve(&alert.id, 1000).expect("应能解决");
        assert!(matches!(
            manager.ack(&alert.id, "alice", 2000),
            Err(AlertError::InvalidTransition {
                from: AlertStatus::Resolved,
                to: AlertStatus::Acked
            })
        ));
    }

    #[test]
    fn investigate_moves_to_investigating() {
        let mut manager = manager();
        let alert = create(&mut manager, "r1", "task-1", 0);
        let investigating = manager
            .investigate(&alert.id, "bob", 3000)
            .expect("应能进入处置");
        assert_eq!(investigating.status, AlertStatus::Investigating);
        assert_eq!(investigating.acked_by.as_deref(), Some("bob"));
    }

    #[test]
    fn list_filters_by_task_and_status() {
        let mut manager = manager();
        create(&mut manager, "r1", "task-1", 0);
        create(&mut manager, "r2", "task-2", 1000);

        let by_task = manager.list(&AlertFilter {
            task_id: Some("task-1".into()),
            ..AlertFilter::default()
        });
        assert_eq!(by_task.len(), 1);
        assert_eq!(by_task[0].task_id, "task-1");

        let all_new = manager.list(&AlertFilter {
            status: Some(AlertStatus::New),
            ..AlertFilter::default()
        });
        assert_eq!(all_new.len(), 2);

        let by_severity = manager.list(&AlertFilter {
            min_severity: Some(Severity::Critical),
            ..AlertFilter::default()
        });
        assert!(by_severity.is_empty());
    }

    #[test]
    fn list_is_sorted_by_update_time() {
        let mut manager = manager();
        let older = create(&mut manager, "r1", "task-1", 0);
        let newer = create(&mut manager, "r2", "task-2", 1000);
        let listed = manager.list(&AlertFilter::default());
        assert_eq!(listed[0].id, newer.id);
        assert_eq!(listed[1].id, older.id);
    }

    #[test]
    fn escalated_hit_starts_at_level_one() {
        let mut manager = manager();
        let mut escalated_hit = hit("r1", "task-1", "fire");
        escalated_hit.escalated = true;
        match manager.ingest(&escalated_hit, 1000) {
            AlertAction::Created(alert) => {
                assert_eq!(alert.escalation_level, 1);
                assert_eq!(alert.severity, Severity::Critical);
            }
            other => panic!("应新建并升级: {other:?}"),
        }
    }

    #[test]
    fn merges_are_not_notified() {
        let alert = sample_alert();
        assert!(!AlertAction::Merged(alert.clone()).should_notify());
        assert!(AlertAction::Created(alert.clone()).should_notify());
        assert!(AlertAction::Escalated(alert).should_notify());
    }

    #[test]
    fn maps_to_task_alert_event() {
        let alert = sample_alert();
        let event = to_task_alert_event(&alert, "org-1");
        assert_eq!(event.alert_id, alert.id);
        assert_eq!(event.task_id, alert.task_id);
        assert_eq!(event.org_id, "org-1");
        assert_eq!(event.severity, alert.severity);
        assert!(event.boxes.is_empty());
        assert!(event.detail.is_some());
    }

    #[test]
    fn notification_from_alert_keeps_identity() {
        let alert = sample_alert();
        let notification = AlertNotification::from_alert(&alert);
        assert_eq!(notification.alert_id, alert.id);
        assert_eq!(notification.dedupe_key, alert.dedupe_key);
        assert_eq!(notification.occurred_at_ms, alert.updated_at_ms);
    }

    #[tokio::test]
    async fn dispatcher_retries_then_succeeds() {
        let channel = MemoryChannel::failing(1);
        let config = DispatchConfig {
            max_retries: 2,
            retry_backoff_ms: 0,
            ..DispatchConfig::default()
        };
        let (dispatcher, _rx) = AlertDispatcher::new(config);
        let alert = sample_alert();
        let outcome = dispatcher
            .deliver(&AlertNotification::from_alert(&alert), &channel)
            .await;

        assert_eq!(outcome, DeliveryOutcome::Delivered { attempts: 2 });
        assert_eq!(channel.sent().len(), 1);
        assert_eq!(channel.remaining_failures(), 0);
        let stats = dispatcher.stats();
        assert_eq!(stats.sent, 1);
        assert_eq!(stats.retried, 1);
        assert_eq!(stats.failed, 0);
    }

    #[tokio::test]
    async fn dispatcher_reports_final_failure() {
        let channel = MemoryChannel::failing(5);
        let config = DispatchConfig {
            max_retries: 1,
            retry_backoff_ms: 0,
            ..DispatchConfig::default()
        };
        let (dispatcher, _rx) = AlertDispatcher::new(config);
        let outcome = dispatcher
            .deliver(&notification("alert-fail"), &channel)
            .await;

        assert_eq!(outcome, DeliveryOutcome::Failed { attempts: 2 });
        assert!(channel.sent().is_empty());
        let stats = dispatcher.stats();
        assert_eq!(stats.failed, 1);
        assert_eq!(stats.retried, 1);
        assert_eq!(stats.sent, 0);
    }

    #[tokio::test]
    async fn dispatcher_drops_when_queue_is_full() {
        let config = DispatchConfig {
            queue_capacity: 1,
            ..DispatchConfig::default()
        };
        let (dispatcher, _rx) = AlertDispatcher::new(config);

        assert_eq!(
            dispatcher.enqueue(notification("alert-1")),
            DispatchOutcome::Enqueued
        );
        assert_eq!(
            dispatcher.enqueue(notification("alert-2")),
            DispatchOutcome::Dropped,
            "队列满时必须丢弃而不是阻塞"
        );
        assert_eq!(dispatcher.stats().dropped, 1);
    }

    #[tokio::test]
    async fn dispatch_only_emits_for_new_or_escalated() {
        let (dispatcher, _rx) = AlertDispatcher::new(DispatchConfig::default());
        let alert = sample_alert();

        assert_eq!(
            dispatcher.dispatch(&AlertAction::Created(alert.clone())),
            Some(DispatchOutcome::Enqueued)
        );
        assert_eq!(
            dispatcher.dispatch(&AlertAction::Merged(alert.clone())),
            None
        );
        assert_eq!(
            dispatcher.dispatch(&AlertAction::Escalated(alert)),
            Some(DispatchOutcome::Enqueued)
        );
    }

    #[tokio::test]
    async fn console_channel_accepts_notification() {
        let channel = ConsoleChannel;
        assert!(channel.send(&notification("alert-console")).await.is_ok());
    }
}
