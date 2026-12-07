//! 统一的 API 错误类型：输出 `{"detail": "..."}`，与前端 axios 拦截器约定一致。

use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;

#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub detail: String,
    /// 限流/锁定时的建议重试秒数；同时写入 `Retry-After` 头与响应体。
    pub retry_after_secs: Option<u64>,
}

impl ApiError {
    pub fn new(status: StatusCode, detail: impl Into<String>) -> Self {
        Self {
            status,
            detail: detail.into(),
            retry_after_secs: None,
        }
    }

    pub fn bad_request(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, detail)
    }

    pub fn unauthorized(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, detail)
    }

    /// 频率超限（429）：`retry_after_secs` 供前端/客户端退避。
    pub fn too_many(detail: impl Into<String>, retry_after_secs: u64) -> Self {
        Self::new(StatusCode::TOO_MANY_REQUESTS, detail).with_retry_after(retry_after_secs)
    }

    /// 账号锁定（423）：与限流区分，前端可提示“稍后再试”。
    pub fn locked(detail: impl Into<String>, retry_after_secs: u64) -> Self {
        Self::new(StatusCode::LOCKED, detail).with_retry_after(retry_after_secs)
    }

    fn with_retry_after(mut self, secs: u64) -> Self {
        self.retry_after_secs = Some(secs.max(1));
        self
    }

    pub fn not_found(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, detail)
    }

    pub fn forbidden(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, detail)
    }

    pub fn conflict(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, detail)
    }

    pub fn internal(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, detail)
    }

    /// 功能未配置/未启用（501），如未设置 OIDC 环境变量时的 SSO 入口。
    pub fn not_implemented(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_IMPLEMENTED, detail)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let retry = self.retry_after_secs;
        let mut body = json!({ "detail": self.detail });
        if let Some(secs) = retry {
            body["retry_after_secs"] = json!(secs);
        }
        let mut response = (self.status, Json(body)).into_response();
        if let Some(secs) = retry {
            if let Ok(value) = HeaderValue::from_str(&secs.to_string()) {
                response.headers_mut().insert(header::RETRY_AFTER, value);
            }
        }
        response
    }
}

impl From<fg_store::DbError> for ApiError {
    fn from(err: fg_store::DbError) -> Self {
        tracing::error!("数据库错误: {err}");
        ApiError::internal("数据库操作失败")
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(err: anyhow::Error) -> Self {
        tracing::error!("内部错误: {err:#}");
        ApiError::internal("服务器内部错误")
    }
}

impl From<std::io::Error> for ApiError {
    fn from(err: std::io::Error) -> Self {
        tracing::error!("IO 错误: {err}");
        ApiError::internal("文件操作失败")
    }
}

pub type ApiResult<T> = Result<T, ApiError>;
