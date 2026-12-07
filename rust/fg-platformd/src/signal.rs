//! 优雅关闭信号：Ctrl+C 与 SIGTERM（Linux 容器/编排系统）。
//!
//! 只负责"等到信号"，实际清理由调用方在 `serve` 返回后执行。

/// 等待 Ctrl+C；Unix 上同时等待 SIGTERM。
pub async fn terminate() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut sigterm) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => tracing::info!("收到 Ctrl+C"),
                    _ = sigterm.recv() => tracing::info!("收到 SIGTERM"),
                }
            }
            Err(err) => {
                tracing::warn!("无法注册 SIGTERM 处理（{err}），只等待 Ctrl+C");
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
        tracing::info!("收到 Ctrl+C");
    }
}
