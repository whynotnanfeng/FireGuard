//! 系统状态接口：健康检查、GPU 探测。

use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};

use crate::auth::AuthUser;
use crate::error::ApiResult;
use fg_app::state::AppState;

/// 运行形态信息：前端据此决定是否展示 Worker 调度等平台侧入口。
///
/// 便携版（portable-desktop / portable-edge 且分发模式为 local）所有任务都在本进程执行，
/// Worker 调度页没有实际作用，界面应隐藏该入口而不是让用户面对空表。
pub async fn info(
    axum::extract::State(state): axum::extract::State<AppState>,
    AuthUser { user: _ }: AuthUser,
) -> ApiResult<Json<Value>> {
    let dispatch_mode = crate::dispatch::DispatchConfig::from_env()
        .map(|cfg| cfg.mode.as_str().to_string())
        .unwrap_or_else(|_| "local".to_string());
    let profile = state.cfg.profile.as_str();
    let portable = matches!(profile, "portable-desktop" | "portable-edge");
    Ok(Json(json!({
        "profile": profile,
        "mode": state.cfg.mode,
        "dispatch_mode": dispatch_mode,
        "portable": portable,
        "worker_scheduling": dispatch_mode == "worker",
        "registration_enabled": !crate::routes::auth::registration_disabled(),
        "version": env!("CARGO_PKG_VERSION"),
    })))
}

pub async fn gpu_status(AuthUser { user: _ }: AuthUser) -> ApiResult<Json<Value>> {
    let mut checks = serde_json::Map::new();
    let mut reasons: Vec<String> = Vec::new();

    // onnxruntime GPU 运行时是否随安装包提供（DirectML 或 CUDA provider）
    let mut gpu_runtime = false;
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            gpu_runtime = dir.join("DirectML.dll").is_file()
                || dir.join("onnxruntime_providers_cuda.dll").is_file()
                || dir.join("onnxruntime_providers_dml.dll").is_file();
        }
    }
    checks.insert("onnx_gpu".into(), json!(gpu_runtime));
    if !gpu_runtime {
        reasons.push("ONNX Runtime GPU provider 未安装".to_string());
    }

    // 控制台子进程统一经平台层隐藏，避免 GUI 子系统闪黑窗。
    let mut smi_cmd = std::process::Command::new("nvidia-smi");
    smi_cmd.args([
        "--query-gpu=name,memory.total",
        "--format=csv,noheader,nounits",
    ]);
    fg_platform::process::hide_console(&mut smi_cmd);
    let smi = smi_cmd.output();
    let mut device_name = String::new();
    let mut vram_mb = 0i64;
    if let Ok(output) = smi {
        if output.status.success() {
            let text = String::from_utf8_lossy(&output.stdout);
            if let Some(line) = text.lines().next() {
                let mut parts = line.split(',').map(|p| p.trim());
                device_name = parts.next().unwrap_or_default().to_string();
                vram_mb = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
            }
        }
    }
    let cuda_available = !device_name.is_empty();
    checks.insert("cuda_available".into(), json!(cuda_available));
    checks.insert("device_name".into(), json!(device_name));
    checks.insert("vram_mb".into(), json!(vram_mb));
    checks.insert("vram_sufficient".into(), json!(vram_mb >= 512));
    if !cuda_available {
        reasons.push("未检测到 NVIDIA GPU".to_string());
    } else if vram_mb < 512 {
        reasons.push(format!("显存不足（当前 {vram_mb}MB，需要 512MB）"));
    }

    let available = gpu_runtime && cuda_available && vram_mb >= 512;
    Ok(Json(json!({
        "available": available,
        "checks": checks,
        "reason": if available { String::new() } else { reasons.join("; ") },
    })))
}

pub async fn health(axum::extract::State(state): axum::extract::State<AppState>) -> Json<Value> {
    Json(json!({
        "status": "ok",
        "service": "Fire Detection API",
        // 登录页等未登录界面据此决定是否显示「退出后台服务」。
        "portable": matches!(
            state.cfg.profile.as_str(),
            "portable-desktop" | "portable-edge"
        ),
        "pid": std::process::id(),
    }))
}

fn header_text(headers: &axum::http::HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// Origin 与 Host 是否同源（无 Origin 的本地 CLI 调用视为通过）。
fn origin_matches_host(headers: &axum::http::HeaderMap) -> bool {
    let Some(origin) = header_text(headers, "origin") else {
        return true;
    };
    let Some(host) = header_text(headers, "host") else {
        return false;
    };
    let origin_host = origin
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(origin.as_str())
        .trim_end_matches('/');
    origin_host.eq_ignore_ascii_case(&host)
}

fn host_is_loopback(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "::1" | "[::1]")
}

/// `POST /api/system/shutdown`：显式退出后台服务。
///
/// 放行条件（任一）：
/// 1. 携带 `runtime.json` 里的本地退出令牌（`FireGuard.exe stop` 用）；
/// 2. 已登录用户的请求（界面右上角「退出后台服务」），且 Origin 同源；
/// 3. 便携版绑定在回环地址 + Origin 同源（登录页的退出按钮）。
///
/// 跨站页面（Origin 与 Host 不一致）一律拒绝，避免任意网页通过表单/脚本停掉本地服务。
pub async fn shutdown(
    axum::extract::State(state): axum::extract::State<AppState>,
    headers: axum::http::HeaderMap,
) -> ApiResult<Json<Value>> {
    if !origin_matches_host(&headers) {
        return Err(crate::error::ApiError::forbidden("跨站请求被拒绝"));
    }
    let expected = fg_app::boot::read_local_token(&state.cfg);
    let token_ok = match (header_text(&headers, "x-fireguard-local-token"), expected) {
        (Some(provided), Some(expected)) => provided == expected,
        _ => false,
    };
    let user = crate::auth::extract_access_token(&headers)
        .and_then(|token| crate::auth::decode_token(&token, &state.cfg.secret_key).ok());
    let user_id = match &user {
        Some(claims) => fg_store::repo::UserRepository::from_database(state.pool.clone())
            .find_by_id(&claims.sub)
            .await
            .ok()
            .flatten()
            .map(|u| u.id),
        None => None,
    };
    let portable_loopback = matches!(
        state.cfg.profile.as_str(),
        "portable-desktop" | "portable-edge"
    ) && host_is_loopback(&state.cfg.host);
    if !(token_ok || user_id.is_some() || portable_loopback) {
        return Err(crate::error::ApiError::unauthorized(
            "需要登录后才能退出服务",
        ));
    }
    let ip = crate::audit::client_ip(&headers);
    let actor = user_id.as_deref();
    crate::audit::record_actor(
        &state,
        actor.unwrap_or(""),
        actor.unwrap_or("local-cli"),
        "system.shutdown",
        "service",
        if token_ok {
            "via=local-token"
        } else {
            "via=web"
        },
        &ip,
        "success",
    )
    .await;
    tracing::info!(
        "[System] 收到显式退出请求（{}），即将停止服务",
        if token_ok { "本地令牌" } else { "界面" }
    );
    // 先让响应发回客户端，再触发优雅退出（停任务、关 MediaMTX、释放端口）。
    tokio::spawn(async {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        fg_app::state::request_shutdown();
    });
    Ok(Json(json!({ "ok": true, "message": "服务正在退出" })))
}

pub async fn health_pixel() -> Response {
    const PIXEL: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];
    ([(header::CONTENT_TYPE, "image/png")], PIXEL).into_response()
}
