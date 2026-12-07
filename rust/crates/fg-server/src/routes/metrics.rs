//! 可观测性端点（P-C11）：Prometheus 指标、liveness / readiness 探针。
//!
//! - `GET /api/metrics`：Prometheus 文本，**要求登录**（经统一鉴权中间件）；
//! - `GET /api/health/live`：进程存活，匿名可访问；
//! - `GET /api/health/ready`：DB 可用 + 数据目录可写，匿名可访问，失败返回 503。

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;

use fg_app::state::AppState;

/// Prometheus 文本格式的 `Content-Type`（OpenMetrics 兼容的经典版本）。
const PROMETHEUS_CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

/// 指标导出：只读进程内缓存值，不做目录扫描或外部命令调用。
///
/// 引擎的丢弃计数与队列深度是权威值，导出前同步一次，避免两套计数器漂移。
pub async fn metrics(State(state): State<AppState>) -> Response {
    fg_app::metrics::set_dropped_records(state.engine.dropped_record_count());
    let (remaining, capacity) = state.engine.record_queue_stats();
    fg_app::metrics::set_record_queue(remaining, capacity);
    let body = fg_app::metrics::render_prometheus();
    ([(header::CONTENT_TYPE, PROMETHEUS_CONTENT_TYPE)], body).into_response()
}

/// 存活探针：能返回响应即代表进程与 HTTP 栈正常。
pub async fn live() -> Json<serde_json::Value> {
    Json(json!({ "status": "alive" }))
}

/// 就绪探针：数据库可查询、数据目录可写才返回 200，否则 503。
pub async fn ready(State(state): State<AppState>) -> Response {
    let db_ok = fg_store::db::ping(&state.pool).await;
    if !db_ok {
        tracing::warn!("[Ready] 数据库探测失败");
    }

    let data_dir = state.cfg.data_dir.clone();
    let dir_ok = match tokio::task::spawn_blocking(move || probe_writable(&data_dir)).await {
        Ok(Ok(())) => true,
        Ok(Err(err)) => {
            tracing::warn!("[Ready] 数据目录不可写: {err}");
            false
        }
        Err(err) => {
            tracing::warn!("[Ready] 数据目录探测线程异常: {err}");
            false
        }
    };

    let mut reasons: Vec<&str> = Vec::new();
    if !db_ok {
        reasons.push("database_unavailable");
    }
    if !dir_ok {
        reasons.push("data_dir_not_writable");
    }
    let ready = reasons.is_empty();
    let status = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    let body = json!({
        "ready": ready,
        "checks": { "database": db_ok, "data_dir": dir_ok },
        "reasons": reasons,
    });
    (status, Json(body)).into_response()
}

/// 在数据目录创建并删除一个临时文件，验证真实可写（只有写权限位不够）。
fn probe_writable(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|err| format!("无法创建目录: {err}"))?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let probe = dir.join(format!(".fg-ready-{}-{nanos}.tmp", std::process::id()));
    std::fs::write(&probe, b"ok").map_err(|err| format!("无法写入: {err}"))?;
    let _ = std::fs::remove_file(&probe);
    Ok(())
}
