//! worker 角色骨架（media / inference / fusion）。
//!
//! **M1-03 完成度**：本文件只完成"角色进程能独立启动、能力探测、健康端点、
//! 优雅关闭"四件事。调度协议（control 派发任务、worker 领取与回报）依赖
//! M1-01 的端口注入，尚未实现，因此：
//!
//! - `dispatcher_configured` 恒为 `false`，`/health/ready` 如实返回 503；
//! - 启动日志打印 `dispatcher not configured`，不伪造"可接任务"；
//! - 进程进入空闲循环，收到信号后干净退出，不拉起 FFMpeg / MediaMTX。
//!
//! 后续接入调度器时应替换本文件的 `run` 空闲循环，并让 `/health/ready`
//! 反映真实的任务领取状态，而不是当前的固定值。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result};
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::Serialize;
use serde_json::json;
use tokio::net::TcpListener;

use crate::cli::{BindAddr, Role};
use crate::signal;

/// 当前进程的能力快照。字段只做"探测结果"报告，不承诺能力可用：
/// 推理运行时是懒加载的，路径存在 ≠ 能成功创建 Session。
#[derive(Debug, Clone, Serialize)]
pub struct Capabilities {
    pub role: String,
    /// 媒体链路：ffmpeg 可执行文件路径（PATH 或环境变量解析）。
    pub ffmpeg: Option<String>,
    /// 推理链路：onnxruntime 动态库路径（仅路径探测，未实际加载）。
    pub onnxruntime: Option<String>,
    /// 推理 provider 列表；来自环境变量覆盖，默认 `cpu`。
    pub providers: Vec<String>,
    /// provider 信息来源：`env` / `default`。
    pub provider_source: String,
    /// 在运行时同目录发现了 CUDA provider 库（仅探测，不代表 GPU 可用）。
    pub cuda_libraries_detected: bool,
}

impl Capabilities {
    /// 角色自身的依赖是否齐全（不含调度器）。
    pub fn role_ready(&self, role: Role) -> bool {
        match role {
            Role::MediaWorker => self.ffmpeg.is_some(),
            Role::InferenceWorker => self.onnxruntime.is_some(),
            // 融合是无状态 CPU 计算，不依赖外部二进制。
            Role::FusionWorker => true,
            Role::Control => false,
        }
    }
}

struct WorkerState {
    role: Role,
    capabilities: Capabilities,
    /// 调度协议未实现，固定 false；接入 M1-01 后改为真实状态。
    dispatcher_configured: bool,
    started_at: Instant,
}

/// 启动 worker 并阻塞到收到退出信号。
pub async fn run(role: Role, bind: BindAddr) -> Result<()> {
    let capabilities = detect_capabilities(role);
    tracing::info!(role = role.as_str(), "worker 启动，正在探测能力");
    tracing::info!(
        ffmpeg = ?capabilities.ffmpeg,
        "媒体能力：{}",
        if capabilities.ffmpeg.is_some() {
            "已找到 ffmpeg"
        } else {
            "未找到 ffmpeg"
        }
    );
    tracing::info!(
        onnxruntime = ?capabilities.onnxruntime,
        "推理能力：{}",
        if capabilities.onnxruntime.is_some() {
            "已找到 onnxruntime（未加载）"
        } else {
            "未找到 onnxruntime"
        }
    );
    tracing::info!(
        providers = ?capabilities.providers,
        source = %capabilities.provider_source,
        cuda_libraries = capabilities.cuda_libraries_detected,
        "推理 provider"
    );

    if !capabilities.role_ready(role) {
        tracing::warn!(
            role = role.as_str(),
            "角色依赖缺失：readiness 将保持 503，请补齐二进制后再上线"
        );
    }

    // 不伪造可接任务：调度协议尚未实现。
    tracing::warn!(
        role = role.as_str(),
        "dispatcher not configured：当前 worker 不接任务；等待 M1-01 端口注入与调度协议"
    );

    let state = Arc::new(WorkerState {
        role,
        capabilities,
        dispatcher_configured: false,
        started_at: Instant::now(),
    });

    let app = Router::new()
        .route("/health/live", get(live))
        .route("/health/ready", get(ready))
        .route("/role", get(role_info))
        .with_state(state);

    let addr = format!("{}:{}", bind.host, bind.port);
    let listener = TcpListener::bind((bind.host.as_str(), bind.port))
        .await
        .with_context(|| format!("worker 健康端点绑定失败：{addr}"))?;
    tracing::info!(
        "[{}] 健康端点已就绪 http://{addr}/health/live",
        role.as_str()
    );

    axum::serve(listener, app)
        .with_graceful_shutdown(signal::terminate())
        .await
        .context("worker HTTP 服务异常退出")?;

    tracing::info!(role = role.as_str(), "worker 已退出");
    Ok(())
}

async fn live(State(state): State<Arc<WorkerState>>) -> Json<serde_json::Value> {
    Json(json!({
        "status": "alive",
        "role": state.role.as_str(),
        "uptime_secs": state.started_at.elapsed().as_secs(),
    }))
}

/// 就绪探针：角色依赖齐全 **且** 调度器已配置才返回 200。
///
/// 骨架阶段调度器必然未配置，因此固定 503；这样编排系统不会把"不能接任务"
/// 的 worker 送进负载均衡。
async fn ready(State(state): State<Arc<WorkerState>>) -> Response {
    let role_ready = state.capabilities.role_ready(state.role);
    let ready = role_ready && state.dispatcher_configured;
    let status = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    let mut reasons: Vec<&str> = Vec::new();
    if !role_ready {
        reasons.push("role_dependencies_missing");
    }
    if !state.dispatcher_configured {
        reasons.push("dispatcher_not_configured");
    }
    (
        status,
        Json(json!({
            "ready": ready,
            "role": state.role.as_str(),
            "role_ready": role_ready,
            "dispatcher_configured": state.dispatcher_configured,
            "reasons": reasons,
        })),
    )
        .into_response()
}

async fn role_info(State(state): State<Arc<WorkerState>>) -> Json<serde_json::Value> {
    Json(json!({
        "role": state.role.as_str(),
        "profile": state.role.profile().as_str(),
        "dispatcher_configured": state.dispatcher_configured,
        "uptime_secs": state.started_at.elapsed().as_secs(),
        "capabilities": state.capabilities,
    }))
}

fn detect_capabilities(role: Role) -> Capabilities {
    let ffmpeg = find_ffmpeg();
    let onnxruntime = find_onnxruntime();
    let cuda_libraries_detected = detect_cuda_libraries(onnxruntime.as_deref());
    let (providers, provider_source) = detect_providers(cuda_libraries_detected);
    Capabilities {
        role: role.as_str().to_string(),
        ffmpeg: ffmpeg.map(|p| p.display().to_string()),
        onnxruntime: onnxruntime.map(|p| p.display().to_string()),
        providers,
        provider_source,
        cuda_libraries_detected,
    }
}

/// 解析 ffmpeg：显式环境变量 > 资源目录 `bin/` > PATH。
fn find_ffmpeg() -> Option<PathBuf> {
    for key in ["FIREGUARD_FFMPEG", "FFMPEG_PATH"] {
        if let Ok(value) = std::env::var(key) {
            let path = PathBuf::from(value.trim());
            if path.is_file() {
                return Some(path);
            }
        }
    }
    if let Ok(resource) = std::env::var("FIREGUARD_RESOURCE_DIR") {
        let base = PathBuf::from(resource).join("bin");
        for name in ["ffmpeg.exe", "ffmpeg"] {
            let candidate = base.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    find_in_path("ffmpeg")
}

/// 解析 onnxruntime：显式环境变量 > 可执行文件同目录 > 资源目录。
fn find_onnxruntime() -> Option<PathBuf> {
    for key in ["ONNXRUNTIME_DLL", "ONNXRUNTIME_LIB"] {
        if let Ok(value) = std::env::var(key) {
            let path = PathBuf::from(value.trim());
            if path.is_file() {
                return Some(path);
            }
        }
    }
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."));
    let mut candidates = vec![
        exe_dir.join("onnxruntime.dll"),
        exe_dir.join("libonnxruntime.so"),
        exe_dir.join("lib").join("libonnxruntime.so"),
    ];
    if let Ok(resource) = std::env::var("FIREGUARD_RESOURCE_DIR") {
        let base = PathBuf::from(resource);
        candidates.extend([
            base.join("bin").join("onnxruntime.dll"),
            base.join("bin").join("libonnxruntime.so"),
            base.join("lib").join("libonnxruntime.so"),
        ]);
    }
    candidates.into_iter().find(|p| p.is_file())
}

fn detect_cuda_libraries(onnxruntime: Option<&Path>) -> bool {
    let Some(lib) = onnxruntime else {
        return false;
    };
    let Some(dir) = lib.parent() else {
        return false;
    };
    [
        "onnxruntime_providers_cuda.dll",
        "libonnxruntime_providers_cuda.so",
    ]
    .iter()
    .any(|name| dir.join(name).is_file())
}

/// provider 以环境变量为准；未设置时默认 CPU。CUDA 库只作为"存在"信号报告，
/// 不推测 GPU 可用（真正加载时 ORT 仍可能失败并回退）。
fn detect_providers(cuda_libraries_detected: bool) -> (Vec<String>, String) {
    for key in ["FIREGUARD_INFER_PROVIDER", "ONNXRUNTIME_PROVIDER"] {
        if let Ok(value) = std::env::var(key) {
            let list: Vec<String> = value
                .split(',')
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
                .collect();
            if !list.is_empty() {
                return (list, "env".to_string());
            }
        }
    }
    let providers = if cuda_libraries_detected {
        vec!["cpu".to_string(), "cuda".to_string()]
    } else {
        vec!["cpu".to_string()]
    };
    (providers, "default".to_string())
}

/// 在 PATH 中查找可执行文件（Windows 追加 `.exe`）。
fn find_in_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let exts: &[&str] = if cfg!(windows) { &["", ".exe"] } else { &[""] };
    for dir in std::env::split_paths(&path) {
        for ext in exts {
            let candidate = dir.join(format!("{name}{ext}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps(ffmpeg: Option<&str>, onnx: Option<&str>) -> Capabilities {
        Capabilities {
            role: "test".to_string(),
            ffmpeg: ffmpeg.map(str::to_string),
            onnxruntime: onnx.map(str::to_string),
            providers: vec!["cpu".to_string()],
            provider_source: "default".to_string(),
            cuda_libraries_detected: false,
        }
    }

    #[test]
    fn role_readiness_requires_own_dependencies() {
        let media = caps(Some("/usr/bin/ffmpeg"), None);
        assert!(media.role_ready(Role::MediaWorker));
        assert!(!media.role_ready(Role::InferenceWorker));

        let inference = caps(None, Some("/usr/lib/libonnxruntime.so"));
        assert!(inference.role_ready(Role::InferenceWorker));
        assert!(!inference.role_ready(Role::MediaWorker));

        let none = caps(None, None);
        assert!(none.role_ready(Role::FusionWorker));
        assert!(!none.role_ready(Role::Control));
    }
}
