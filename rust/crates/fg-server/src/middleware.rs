//! 统一鉴权/限流中间件（P-A03/P-A06）。
//!
//! 所有 `/api` 路由都必须先经过 [`auth_guard`]：除显式白名单外，请求必须带
//! 有效访问 token（`Authorization: Bearer` 或登录 Cookie `fg_token`）。
//! 校验通过后把 [`AuthUser`] 放进 extensions，处理器通过提取器复用，不再重复查库。
//!
//! 白名单只包含健康检查（含 liveness/readiness 探针）、启动状态与登录/注册本身；
//! 日志上报、心跳、WebRTC 信令、WebSocket 票据、指标导出等都要求登录态。

use axum::extract::{Request, State};
use axum::http::Method;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use crate::auth::{decode_token, extract_access_token, AuthUser};
use crate::error::ApiError;
use crate::ratelimit;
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
    let user = match UserRepository::new(state.pool.clone())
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

    req.extensions_mut().insert(AuthUser { user });
    next.run(req).await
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
        assert!(!is_public("/metrics"));
        assert!(!is_public("/logs/diag"));
        assert!(!is_public("/auth/me"));
        assert!(!is_public("/heartbeat"));
    }
}
