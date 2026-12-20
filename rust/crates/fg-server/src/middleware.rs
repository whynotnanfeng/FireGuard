//! 统一鉴权/限流中间件（P-A03/P-A06）与 RBAC 授权（M5-03/M5-04）。
//!
//! 所有 `/api` 路由都必须先经过 [`auth_guard`]：除显式白名单外，请求必须带
//! 有效访问 token（`Authorization: Bearer` 或登录 Cookie `fg_token`）。
//! 校验通过后把 [`AuthUser`] 放进 extensions，处理器通过提取器复用，不再重复查库。
//!
//! 鉴权之后按路由前缀映射到受控动作（见 [`action_for`]），用
//! `fg_app::rbac::RbacPolicy` 做动作级授权；拒绝时返回 403（含动作名）并写审计
//! `rbac.deny`。数据范围在具体 handler 内按主体组织落地。
//!
//! 白名单只包含健康检查（含 liveness/readiness 探针）、启动状态、登录/注册与
//! OIDC 回调；日志上报、心跳、WebRTC 信令、WebSocket 票据、指标导出等都要求登录态。

use axum::extract::{Request, State};
use axum::http::Method;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use crate::auth::{decode_token, extract_access_token, AuthUser};
use crate::error::ApiError;
use crate::ratelimit;
use fg_app::rbac::Action;
use fg_app::state::AppState;
use fg_store::repo::UserRepository;

/// 无需登录即可访问的 `/api` 路径（含 nest 剥前缀后的形式）。
const PUBLIC_PATHS: &[&str] = &[
    "/health",
    "/health/pixel",
    // 探针必须匿名可访问，否则容器/负载均衡无法判断进程状态。
    "/health/live",
    "/health/ready",
    "/startup/status",
    "/auth/login",
    "/auth/register",
    // OIDC 登录链路：start 需要匿名发起，callback 由 IdP 重定向回来（无本地 Cookie）。
    "/auth/oidc/start",
    "/auth/oidc/callback",
    // 显式退出：处理器内部自行校验本地令牌 / 登录态 / 同源，不能要求预先登录
    // （登录页与 `FireGuard.exe stop` 都要能调用）。
    "/system/shutdown",
];

pub async fn auth_guard(State(state): State<AppState>, mut req: Request, next: Next) -> Response {
    let path = normalize_path(req.uri().path());
    if is_public(&path) {
        return next.run(req).await;
    }

    let Some(token) = extract_access_token(req.headers()) else {
        return ApiError::unauthorized("Not authenticated").into_response();
    };
    let claims = match decode_token(&token, &state.cfg.secret_key) {
        Ok(claims) => claims,
        Err(err) => return err.into_response(),
    };
    let user = match UserRepository::from_database(state.pool.clone())
        .find_by_id(&claims.sub)
        .await
    {
        Ok(Some(user)) => user,
        Ok(None) => return ApiError::unauthorized("User not found").into_response(),
        Err(err) => {
            tracing::error!("[Auth] 查询用户失败: {err}");
            return ApiError::internal("数据库操作失败").into_response();
        }
    };

    // 通过鉴权后再做资源型限流，避免匿名请求把正常用户的配额打满。
    let ip = crate::audit::client_ip(req.headers());
    let limiter = ratelimit::global();
    if path == "/logs/diag" || path == "/logs/batch" {
        if let Some(retry) = limiter.check_logs(&ip) {
            return ApiError::too_many("日志上报过于频繁", retry.as_secs().max(1)).into_response();
        }
    }
    if req.method() == Method::POST
        && matches!(path.as_str(), "/models" | "/models/analyze" | "/tasks")
    {
        if let Some(retry) = limiter.check_upload(&ip) {
            return ApiError::too_many("上传或建任务过于频繁", retry.as_secs().max(1))
                .into_response();
        }
    }

    let auth_user = AuthUser { user };

    // 动作级授权：组织树只影响数据范围，不影响角色权限矩阵，因此这里用默认矩阵即可。
    if let Some(action) = action_for(&path, req.method()) {
        let principal = auth_user.principal();
        // 权限策略必须包含自定义角色与最新组织树（不能再用默认矩阵，否则自定义角色无权）。
        let policy = match crate::routes::organizations::load_policy(&state).await {
            Ok(policy) => policy,
            Err(err) => {
                tracing::error!("[RBAC] 加载权限策略失败: {err:?}");
                return ApiError::internal("加载权限策略失败").into_response();
            }
        };
        if !policy.authorize(&principal, action).is_allowed() {
            crate::audit::record_actor(
                &state,
                &auth_user.user.id,
                &auth_user.user.username,
                "rbac.deny",
                action.code(),
                &format!("{} {}", req.method(), path),
                &ip,
                "denied",
            )
            .await;
            return ApiError::forbidden(format!("权限不足：需要 {} 权限", action.code()))
                .into_response();
        }
    }

    req.extensions_mut().insert(auth_user);
    next.run(req).await
}

/// 路由前缀 → 受控动作。
///
/// 读请求映射只读动作（`GET`/`HEAD`），其余按写动作处理；任务删除单独映射
/// `TaskDelete`。未列出的路由只要求登录态，便于渐进接入。
pub fn action_for(path: &str, method: &Method) -> Option<Action> {
    // 运行形态信息只读且所有登录用户都需要（前端据此决定是否展示 Worker 调度入口）；
    // 退出接口在处理器内自行校验令牌/登录态/同源。
    if path == "/system/info" || path == "/system/shutdown" {
        return None;
    }
    let head = path.trim_start_matches('/').split('/').next().unwrap_or("");
    let read = method == Method::GET || method == Method::HEAD;
    match head {
        "tasks" => Some(if method == Method::DELETE {
            Action::TaskDelete
        } else if read {
            Action::TaskRead
        } else {
            Action::TaskWrite
        }),
        "models" => Some(if read {
            Action::ModelRead
        } else {
            Action::ModelWrite
        }),
        "rules" => Some(if read {
            Action::RuleRead
        } else {
            Action::RuleWrite
        }),
        "alerts" => Some(if read {
            Action::AlertRead
        } else {
            Action::AlertAck
        }),
        "users" => Some(Action::UserManage),
        // 组织/角色读取供登录用户下拉与权限矩阵展示；写入仅系统管理员。
        "organizations" | "roles" => {
            if read {
                None
            } else {
                Some(Action::SystemManage)
            }
        }
        "audit-logs" => Some(Action::AuditRead),
        "config" => Some(Action::ConfigWrite),
        "system" => Some(Action::SystemManage),
        // 调度 worker 注册/排水与 failover 属于系统级运维动作。
        "workers" | "scheduler" => Some(Action::SystemManage),
        _ => None,
    }
}

/// `nest("/api")` 会让内层中间件看到剥掉前缀的路径；这里同时兼容两种形式，
/// 避免中间件挂载位置变化后白名单失效（失效会导致健康检查 401，启动自检失败）。
fn normalize_path(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("/api") {
        if rest.is_empty() {
            return "/".to_string();
        }
        if rest.starts_with('/') {
            return rest.to_string();
        }
    }
    path.to_string()
}

fn is_public(path: &str) -> bool {
    PUBLIC_PATHS.contains(&path)
}

/// 媒体路径的任务归属校验：属主或角色数据范围可见。
///
/// 媒体标签只能依赖登录 Cookie，无法携带角色信息，因此这里重新加载用户行；
/// HLS 播放会频繁请求分片，但每次仍必须做一次归属校验，避免跨组织读取录像。
pub(crate) async fn media_can_view(
    state: &AppState,
    user_id: &str,
    task: &fg_store::models::TaskRow,
) -> bool {
    if task.user_id == user_id {
        return true;
    }
    let Ok(Some(user)) = UserRepository::from_database(state.pool.clone())
        .find_by_id(user_id)
        .await
    else {
        return false;
    };
    let principal = AuthUser { user }.principal();
    let policy = match crate::routes::organizations::load_policy(state).await {
        Ok(policy) => policy,
        Err(err) => {
            tracing::error!("[RBAC] 加载组织树失败: {err:?}");
            return false;
        }
    };
    policy.can_see_task(&principal, &task.user_id, Some(&task.org_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_both_prefixed_and_stripped_paths() {
        assert_eq!(normalize_path("/api/health"), "/health");
        assert_eq!(normalize_path("/api"), "/");
        assert_eq!(normalize_path("/health"), "/health");
        assert_eq!(normalize_path("/apiary"), "/apiary");
    }

    #[test]
    fn whitelist_is_exact() {
        assert!(is_public("/health"));
        assert!(is_public("/health/live"));
        assert!(is_public("/health/ready"));
        assert!(is_public("/auth/login"));
        assert!(is_public("/auth/register"));
        assert!(is_public("/auth/oidc/start"));
        assert!(is_public("/auth/oidc/callback"));
        assert!(!is_public("/metrics"));
        assert!(!is_public("/logs/diag"));
        assert!(!is_public("/auth/me"));
        assert!(!is_public("/heartbeat"));
    }

    #[test]
    fn maps_routes_to_actions() {
        let cases = [
            ("/tasks", Method::GET, Action::TaskRead),
            ("/tasks/t1", Method::DELETE, Action::TaskDelete),
            ("/tasks/t1/execute", Method::POST, Action::TaskWrite),
            ("/models", Method::GET, Action::ModelRead),
            ("/models/analyze", Method::POST, Action::ModelWrite),
            ("/rules", Method::GET, Action::RuleRead),
            ("/rules", Method::PUT, Action::RuleWrite),
            ("/alerts", Method::GET, Action::AlertRead),
            ("/alerts/a1/ack", Method::POST, Action::AlertAck),
            ("/users", Method::GET, Action::UserManage),
            ("/organizations", Method::PUT, Action::SystemManage),
            ("/roles", Method::PUT, Action::SystemManage),
            ("/audit-logs", Method::GET, Action::AuditRead),
            ("/audit-logs/verify", Method::GET, Action::AuditRead),
            ("/config", Method::PUT, Action::ConfigWrite),
            ("/system/restart", Method::POST, Action::SystemManage),
            ("/workers", Method::GET, Action::SystemManage),
            ("/workers/w1/heartbeat", Method::POST, Action::SystemManage),
            ("/scheduler/failover", Method::POST, Action::SystemManage),
        ];
        for (path, method, expected) in cases {
            assert_eq!(action_for(path, &method), Some(expected), "{method} {path}");
        }
        assert_eq!(action_for("/organizations", &Method::GET), None);
        assert_eq!(action_for("/roles", &Method::GET), None);
        assert_eq!(action_for("/health", &Method::GET), None);
        assert_eq!(action_for("/heartbeat", &Method::POST), None);
        assert_eq!(action_for("/metrics", &Method::GET), None);
    }
}
