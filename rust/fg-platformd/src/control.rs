//! control 角色：完整内核 + Web 控制面。
//!
//! 与 fireguardd 的单进程行为保持一致（同样的路由、同样的清理顺序），
//! 但不做 Windows 图形子系统、不弹消息框、不自动打开浏览器。

use anyhow::{Context, Result};
use tokio::net::TcpListener;

use fg_app::boot::{self, BootOptions};
use fg_platform::profile::Profile;
use fg_server::routes::build_router;

use crate::cli::Cli;
use crate::signal;

/// 启动控制面并阻塞到收到退出信号。
pub async fn run(cli: Cli) -> Result<()> {
    let handles = boot::boot(BootOptions {
        profile: Some(Profile::PlatformControl),
        // 平台版恒常驻：忽略浏览器心跳，避免控制面因无人打开页面而退出。
        keep_alive: true,
        host: Some(cli.bind.host.clone()),
        port: Some(cli.bind.port),
        with_housekeeping: true,
    })
    .await?;

    let state = handles.state.clone();
    // 内置超级管理员（fireadmin / fireadmin）：首次启动自动创建，已存在则跳过。
    fg_server::auth::ensure_builtin_admin(&state).await;
    fg_app::boot::write_runtime_info(&handles.cfg);
    let router = build_router(state);
    let addr = format!("{}:{}", handles.cfg.host, handles.cfg.port);
    let listener = TcpListener::bind((handles.cfg.host.as_str(), handles.cfg.port))
        .await
        .with_context(|| format!("端口 {addr} 绑定失败，请检查 --bind 或容器端口映射"))?;
    tracing::info!("[control] HTTP 已就绪 http://{addr}");

    // MediaMTX 在后台启动，不阻塞 HTTP 就绪（与 fireguardd 一致）。
    {
        let media = handles.media.clone();
        tokio::spawn(async move {
            if let Err(err) = media.ensure_started().await {
                tracing::error!("[MediaMTX] 启动失败: {err}");
            }
        });
    }

    let shutdown = handles.shutdown.clone();
    axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            tokio::select! {
                _ = signal::terminate() => {}
                _ = shutdown.notified() => tracing::info!("收到内部退出请求"),
                _ = fg_app::state::wait_for_shutdown() => tracing::info!("收到显式退出请求"),
            }
        })
        .await
        .context("HTTP 服务异常退出")?;

    handles.stop();
    fg_app::boot::remove_runtime_info(&handles.cfg);
    Ok(())
}
