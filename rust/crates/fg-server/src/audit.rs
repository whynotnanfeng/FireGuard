//! 审计写入的统一入口（P-A07）。
//!
//! 路由层只调用本模块，不直接拼装 `AuditEntry`：登录、媒体访问、导出、
//! 配置变更、模型上传等动作的字段口径必须一致，否则后续查询/留存统计失真。
//! 写入失败只记录错误日志，不影响主流程——审计不能成为可用性的单点。

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use axum::http::HeaderMap;
use uuid::Uuid;

use crate::auth::AuthUser;
use fg_app::state::AppState;
use fg_store::audit::{AuditEntry, AuditRepository};

/// 记录一条审计。`actor` 为空表示匿名操作（如登录失败）。
pub async fn record(
    state: &AppState,
    actor: Option<&AuthUser>,
    action: &str,
    resource: &str,
    detail: &str,
    ip: &str,
    result: &str,
) {
    match actor {
        Some(actor) => {
            record_actor(
                state,
                &actor.user.id,
                &actor.user.username,
                action,
                resource,
                detail,
                ip,
                result,
            )
            .await
        }
        None => record_actor(state, "", "", action, resource, detail, ip, result).await,
    }
}

/// 直接按身份字段写审计：媒体路径只解析出 claims，没有完整的 `UserRow`，
/// 不能为写一条审计再去查库，因此提供这个不依赖 `AuthUser` 的入口。
#[allow(clippy::too_many_arguments)]
pub async fn record_actor(
    state: &AppState,
    user_id: &str,
    username: &str,
    action: &str,
    resource: &str,
    detail: &str,
    ip: &str,
    result: &str,
) {
    let entry = AuditEntry {
        id: Uuid::new_v4().to_string(),
        occurred_at_ms: fg_domain::time::now_epoch_ms(),
        user_id: user_id.to_string(),
        username: username.to_string(),
        action: action.to_string(),
        resource: resource.to_string(),
        detail: detail.to_string(),
        ip: ip.to_string(),
        result: result.to_string(),
        // 链字段（seq/prev_hash/hash/entry_digest）由仓储在插入事务内计算。
        ..Default::default()
    };
    if let Err(err) = AuditRepository::from_database(state.pool.clone())
        .insert(&entry)
        .await
    {
        tracing::error!("[Audit] 写入失败 action={action} resource={resource}: {err}");
    }
}

static MEDIA_AUDIT: OnceLock<Mutex<HashMap<String, i64>>> = OnceLock::new();

/// 媒体访问审计去重：同一 `user + task` 每分钟只写一条。
///
/// HLS 播放会按分片连续请求（每分钟可达数十次），逐条写审计会迅速淹没审计表；
/// 这里只保留“谁在什么时间访问了哪个任务的媒体”这一粒度。
pub fn media_access_first(user_id: &str, task_id: &str) -> bool {
    let bucket = fg_domain::time::now_epoch_ms() / 60_000;
    let cache = MEDIA_AUDIT.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = cache.lock().unwrap_or_else(|err| err.into_inner());
    // 顺手清理过期分钟桶，避免长期运行后 map 无界增长。
    map.retain(|_, seen| *seen >= bucket - 5);
    map.insert(format!("{user_id}\u{1f}{task_id}"), bucket) != Some(bucket)
}

/// 从代理头提取客户端地址。
///
/// 直连场景 axum 未注入 peer 地址时这里拿不到真实 IP；只有在受信代理后
/// （由部署方设置 X-Forwarded-For）才是准确的，未部署代理时仅作占位。
pub fn client_ip(headers: &HeaderMap) -> String {
    for name in ["x-forwarded-for", "x-real-ip"] {
        if let Some(value) = headers.get(name).and_then(|v| v.to_str().ok()) {
            let first = value.split(',').next().unwrap_or("").trim();
            if !first.is_empty() {
                return first.to_string();
            }
        }
    }
    "unknown".to_string()
}
