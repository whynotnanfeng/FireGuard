//! 接口层：Axum 路由、认证与资源归属校验、WebSocket、静态资源。

pub mod audit;
pub mod auth;
pub mod dispatch;
pub mod error;
pub mod middleware;
pub mod model_guard;
pub mod notify;
pub mod oidc;
pub mod onnx_scan;
pub mod openapi;
pub mod ratelimit;
pub mod routes;
