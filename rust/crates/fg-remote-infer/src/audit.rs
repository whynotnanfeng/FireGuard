//! 远程调用审计：只记录“谁在何时调用了哪个后端、是否出域、耗时与结果类别”。
//!
//! 审计字段刻意不包含画面字节、请求体、凭据或远端堆栈，避免审计日志本身
//! 成为新的泄露面；需要排查时应结合脱敏后的 trace 日志定位。

use fg_contracts::ports::model_backend::EgressClass;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
/// 审计动作类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteAction {
    Load,
    Unload,
    Infer,
    Health,
}

/// 审计结果摘要；只保存类别与策略名，不保存原始响应。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum AuditResult {
    Success,
    Degraded { policy: String },
    Failure { kind: String },
}

/// 一条远程调用审计记录。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RemoteAudit {
    pub at_ms: i64,
    pub action: RemoteAction,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub model_version: Option<String>,
    /// 只记录主机名（不含端口、路径与查询串）。
    pub endpoint_host: String,
    pub egress: EgressClass,
    pub latency_ms: u64,
    pub result: AuditResult,
    /// 本次调用产出的推理结果条数；失败时为 0。
    pub outputs: usize,
}

/// 审计落地端口；生产可接数据库/日志系统，测试用 [`MemoryAudit`]。
pub trait AuditSink: Send + Sync {
    fn record(&self, event: RemoteAudit);
}

/// 内存审计，仅用于测试与诊断。
#[derive(Debug, Default)]
pub struct MemoryAudit {
    events: Mutex<Vec<RemoteAudit>>,
}

impl MemoryAudit {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn events(&self) -> Vec<RemoteAudit> {
        self.events.lock().clone()
    }

    pub fn len(&self) -> usize {
        self.events.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl AuditSink for MemoryAudit {
    fn record(&self, event: RemoteAudit) {
        self.events.lock().push(event);
    }
}
