//! FireGuard 核心服务入口（Rust 重写版）。
//!
//! 启动路径刻意保持极短：配置 → SQLite → 监听端口，MediaMTX 与推理运行时
//! 都在后台按需加载，HTTP 就绪通常 <300ms。
//!
//! 发布版使用 Windows 图形子系统：双击不弹黑色控制台，启动成功后直接打开浏览器；
//! 出错时用消息框提示，避免出现"双击了但什么都没发生"。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(test)]
mod golden;

use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result};
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

use fg_app::bus::NotificationBus;
use fg_app::engine::Engine;
use fg_app::state::{AppState, Heartbeat};
use fg_contracts::config::Config;
use fg_media::mediamtx::MediaServer;
use fg_platform::process;
use fg_platform::secret::SecretStatus;
use fg_server::routes::build_router;

fn main() {
    // 进程退出（包括被强杀）时，Windows Job 会连带结束所有 FFmpeg/MediaMTX 子进程，
    // 避免残留的录制进程继续写盘。自动化/调试场景可用 FIREGUARD_NO_JOB=1 关闭。
    // 守卫必须绑定到 `main` 的局部变量，保证 Job 句柄活到进程退出。
    let _job = process::JobGuard::install();

    if let Err(err) = run() {
        let detail = format!("{err:#}");
        tracing::error!("FireGuard 启动失败: {detail}");
        process::show_error_dialog("FireGuard 启动失败", &detail);
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(
            (std::thread::available_parallelism()
                .map(|v| v.get())
                .unwrap_or(4))
            .clamp(2, 16),
        )
        .build()
        .context("创建 Tokio 运行时失败")?;
    rt.block_on(async_main())
}

async fn async_main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let cfg = Arc::new(Config::load()?);

    if args.iter().any(|a| a == "stop") {
        stop_instance(&cfg);
        return Ok(());
    }

    // 日志同时落到 data/logs/fireguardd.log，便于打包后排查问题。
    let file_appender = tracing_appender::rolling::daily(&cfg.logs_dir, "fireguardd.log");
    let (file_writer, _guard) = tracing_appender::non_blocking(file_appender);
    std::mem::forget(_guard);

    // 结构化日志（P-C11）：`LOG_FORMAT=json` 时输出 JSON 行；默认保持原文本格式，
    // 不改变现有日志的阅读与采集方式。
    let json_logs = std::env::var("LOG_FORMAT")
        .map(|value| value.trim().eq_ignore_ascii_case("json"))
        .unwrap_or(false);
    let env_filter = || {
        EnvFilter::try_from_env("FIREGUARD_LOG")
            .unwrap_or_else(|_| EnvFilter::new("info,fireguardd=info"))
    };

    // 图形子系统下 stdout 不可见，日志只写文件；显式 `--console` 时同时输出到控制台。
    if args.iter().any(|a| a == "--console") {
        process::attach_console();
        let builder = tracing_subscriber::fmt()
            .with_env_filter(env_filter())
            .with_target(false)
            .with_writer(std::io::stdout);
        if json_logs {
            builder.json().init();
        } else {
            builder.init();
        }
    } else {
        let builder = tracing_subscriber::fmt()
            .with_env_filter(env_filter())
            .with_target(false)
            .with_writer(file_writer);
        if json_logs {
            builder.json().init();
        } else {
            builder.init();
        }
    }

    let started_at = Instant::now();
    tracing::info!(
        "FireGuard 核心服务启动中（Rust {}）",
        env!("CARGO_PKG_VERSION")
    );

    // profile 在 Config::load 中已严格校验；非法值会在这里之前就启动失败。
    let profile = cfg.profile;
    tracing::info!(
        "生命周期 profile: {profile}（idle_exit={}，ui={}，自动打开浏览器={}）",
        profile.idle_exit_enabled(),
        profile.ui_enabled(),
        profile.auto_open_browser()
    );
    match cfg.secret_status {
        SecretStatus::Migrated => {
            tracing::warn!("检测到 instance.json 中的明文 JWT 密钥，已加密重写（P-A08）")
        }
        SecretStatus::Generated => tracing::info!("已生成新的 JWT 签名密钥（密文存储）"),
        SecretStatus::Explicit => tracing::info!("JWT 密钥来自 SECRET_KEY 环境变量（不落盘）"),
        SecretStatus::Existing => {}
    }

    // 关键资源缺失时必须在启动阶段就说清楚，而不是等用户建了任务才在日志里报错。
    verify_runtime(&cfg)?;

    // 桌面默认"关掉浏览器 = 关掉服务"：靠前端心跳判定。`--keep-alive` 常驻（服务/自启）。
    // 边缘/平台 profile 必须常驻，因此同样忽略心跳自动退出（5.4）。
    let keep_alive = args.iter().any(|a| a == "--keep-alive") || !profile.idle_exit_enabled();
    let idle_secs = std::env::var("FIREGUARD_IDLE_TIMEOUT")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(120);
    let heartbeat = Heartbeat::with_profile(
        profile,
        keep_alive,
        std::time::Duration::from_secs(idle_secs.max(10)),
    );

    // 数据库按 FIREGUARD_DATABASE_URL 选择后端（默认数据目录下的 SQLite）；
    // 便携版配置 PG 连接串会在这里明确报错，而不是等到迁移阶段。
    let database = fg_app::boot::open_database(&cfg).await?;
    write_pid_file(&cfg);

    // 总线后端由 FIREGUARD_BUS_BACKEND 决定（默认 local）；中心版装配 Redis 时
    // 未启用对应 feature 会明确失败，而不是静默退回进程内。
    let bus = NotificationBus::from_env()
        .await
        .context("初始化事件总线失败")?;
    let media = MediaServer::new(fg_app::media_config(&cfg));
    let onnxruntime_dll = resolve_onnxruntime(&cfg);
    let engine = Engine::new(
        cfg.clone(),
        database.clone(),
        bus.clone(),
        media.clone(),
        onnxruntime_dll.clone(),
    );
    engine.spawn_housekeeping();

    let state = AppState {
        cfg: cfg.clone(),
        pool: database,
        bus,
        media: media.clone(),
        engine: engine.clone(),
        started_at,
        heartbeat,
        busy: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    };

    let router = build_router(state.clone());
    let addr = format!("{}:{}", cfg.host, cfg.port);
    let listener = match TcpListener::bind(&addr).await {
        Ok(listener) => listener,
        Err(err) => {
            // 重复双击是很常见的操作：如果端口上已经是我们自己的实例，
            // 直接再打开一次界面并退出，而不是弹一个"端口被占用"的错误。
            if instance_alive(cfg.port).await {
                tracing::info!("检测到已有 FireGuard 实例在运行，直接打开界面");
                open_browser(cfg.host.clone(), cfg.port);
                return Ok(());
            }
            return Err(anyhow::anyhow!("端口 {addr} 被占用（{err}），请关闭占用该端口的程序，或设置环境变量 FIREGUARD_PORT 换一个端口"));
        }
    };
    tracing::info!(
        "HTTP 已就绪 http://{addr}（{:.0}ms）",
        started_at.elapsed().as_millis()
    );

    // 发布版双击即用：默认启动后自动打开浏览器；`--no-open` 可关闭，便于脚本/服务方式运行。
    // 只有便携桌面版需要自动拉起浏览器，边缘/平台 profile 不弹窗。
    let auto_open = profile.auto_open_browser()
        && (cfg!(not(debug_assertions)) || args.iter().any(|a| a == "--open"));
    if auto_open && !args.iter().any(|a| a == "--no-open") {
        open_browser(cfg.host.clone(), cfg.port);
    }

    // MediaMTX 在后台启动，不阻塞 HTTP 就绪
    {
        let media = media.clone();
        tokio::spawn(async move {
            if let Err(err) = media.ensure_started().await {
                tracing::error!("[MediaMTX] 启动失败: {err}");
            }
        });
    }

    let shutdown_engine = engine.clone();
    let shutdown_media = media.clone();
    let shutdown = Arc::new(tokio::sync::Notify::new());

    // 空闲看门狗：浏览器走了且没有任务在跑时自动退出，避免"关掉页面后进程挂在后台"。
    if !keep_alive {
        let watchdog = state.clone();
        let notify = shutdown.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                let busy = has_active_tasks(&watchdog.pool).await;
                watchdog.set_busy(busy);
                if busy || !watchdog.heartbeat.should_exit() {
                    continue;
                }
                tracing::info!("浏览器已关闭且无运行任务，自动退出");
                notify.notify_one();
                break;
            }
        });
    }

    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal(shutdown))
        .await
        .context("HTTP 服务异常退出")?;

    tracing::info!("正在停止所有流任务...");
    shutdown_engine.cancel_all_file_tasks();
    shutdown_engine.stop_all_streams();
    shutdown_media.shutdown();
    remove_pid_file(&cfg);
    Ok(())
}

/// 启动期校验：缺哪个文件就明确说哪个，避免用户面对"启动成功但功能全失效"。
fn verify_runtime(cfg: &Config) -> Result<()> {
    let mut missing: Vec<String> = Vec::new();
    if !cfg.frontend_dist.join("index.html").is_file() {
        missing.push(format!("前端界面目录（{}）", cfg.frontend_dist.display()));
    }
    for (label, path) in [
        ("FFmpeg", &cfg.ffmpeg_path),
        ("FFprobe", &cfg.ffprobe_path),
        ("MediaMTX", &cfg.mediamtx_path),
    ] {
        if !binary_available(path) {
            missing.push(format!("{label}（{}）", path.display()));
        }
    }
    if missing.is_empty() {
        // 推理运行时是懒加载的（首次推理才载入），这里只提示不阻断，
        // 但把解析到的路径写进日志，便于排查"上传模型失败"。
        let dll = resolve_onnxruntime(cfg);
        if dll.is_file() {
            tracing::info!("推理运行时: {}", dll.display());
        } else {
            tracing::warn!(
                "未找到 onnxruntime 动态库（{}），AI 推理将不可用",
                dll.display()
            );
        }
        Ok(())
    } else {
        Err(anyhow::anyhow!(
            "程序目录不完整，缺少：\n\n{}\n\n请重新完整解压安装包（不要只复制 exe）。",
            missing.join("\n")
        ))
    }
}

/// 可执行文件是否可用：显式路径要求文件存在；裸文件名还允许经 PATH 解析。
///
/// 容器/系统包安装的 ffmpeg、mediamtx 只在 PATH 上，用 `is_file()` 会误报缺失。
fn binary_available(path: &std::path::Path) -> bool {
    if path.is_file() {
        return true;
    }
    let is_bare = path
        .parent()
        .map(|parent| parent.as_os_str().is_empty())
        .unwrap_or(true);
    if !is_bare {
        return false;
    }
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&paths).any(|dir| dir.join(name).is_file())
}

fn resolve_onnxruntime(cfg: &Config) -> std::path::PathBuf {
    for key in ["ONNXRUNTIME_DLL", "ONNXRUNTIME_LIB"] {
        if let Ok(path) = std::env::var(key) {
            let p = std::path::PathBuf::from(path);
            if p.is_file() {
                return p;
            }
        }
    }
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    let candidates = [
        exe_dir.join("onnxruntime.dll"),
        exe_dir.join("libonnxruntime.so"),
        exe_dir.join("onnxruntime").join("onnxruntime.dll"),
        exe_dir.join("lib").join("libonnxruntime.so"),
        cfg.resource_dir.join("bin").join("onnxruntime.dll"),
        cfg.resource_dir.join("bin").join("libonnxruntime.so"),
        cfg.resource_dir.join("onnxruntime").join("onnxruntime.dll"),
        cfg.resource_dir.join("lib").join("libonnxruntime.so"),
    ];
    candidates
        .into_iter()
        .find(|p| p.is_file())
        .unwrap_or_else(|| exe_dir.join("onnxruntime.dll"))
}

async fn shutdown_signal(shutdown: Arc<tokio::sync::Notify>) {
    tokio::select! {
        _ = tokio::signal::ctrl_c() => tracing::info!("收到退出信号"),
        _ = shutdown.notified() => tracing::info!("空闲超时，正在退出"),
    }
}

/// 是否存在需要保护的任务（运行中/初始化/排队）。有任务时即使浏览器关闭也不退出。
///
/// SQL 只允许出现在 `fg-store`，这里通过仓储查询，避免业务层绕过分层。
async fn has_active_tasks(pool: &fg_store::Database) -> bool {
    fg_store::repo::TaskRepository::from_database(pool.clone())
        .count_active()
        .await
        .map(|n| n > 0)
        .unwrap_or(false)
}

fn pid_path(cfg: &Config) -> std::path::PathBuf {
    cfg.data_dir.join("fireguardd.pid")
}

fn write_pid_file(cfg: &Config) {
    let _ = std::fs::write(pid_path(cfg), std::process::id().to_string());
}

fn remove_pid_file(cfg: &Config) {
    let _ = std::fs::remove_file(pid_path(cfg));
}

/// `fireguardd stop`：显式停止后台服务并退出。
fn stop_instance(cfg: &Config) {
    let message = match std::fs::read_to_string(pid_path(cfg)) {
        Ok(raw) => {
            let pid = raw.trim().to_string();
            if pid.is_empty() {
                "FireGuard 后台服务未在运行".to_string()
            } else {
                #[cfg(windows)]
                {
                    let mut cmd = std::process::Command::new("taskkill");
                    cmd.args(["/PID", &pid, "/F"]);
                    process::hide_console(&mut cmd);
                    let _ = cmd.status();
                }
                #[cfg(not(windows))]
                let _ = std::process::Command::new("kill")
                    .args(["-9", &pid])
                    .status();
                let _ = std::fs::remove_file(pid_path(cfg));
                format!("已停止 FireGuard 后台服务（pid={pid}）")
            }
        }
        Err(_) => "FireGuard 后台服务未在运行".to_string(),
    };
    tracing::info!("{message}");
    process::show_error_dialog("FireGuard", &message);
}

/// 探测端口上是否已经运行着我们自己的实例。
async fn instance_alive(port: u16) -> bool {
    let url = format!("http://127.0.0.1:{port}/api/health");
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(800))
        .build()
    {
        Ok(client) => client,
        Err(_) => return false,
    };
    match client.get(&url).send().await {
        Ok(resp) => resp
            .json::<serde_json::Value>()
            .await
            .map(|v| v.get("service").and_then(|s| s.as_str()).is_some())
            .unwrap_or(false),
        Err(_) => false,
    }
}

/// 等端口就绪后用默认浏览器打开界面（不阻塞主线程）。
fn open_browser(host: String, port: u16) {
    std::thread::spawn(move || {
        let probe = if host == "0.0.0.0" {
            "127.0.0.1"
        } else {
            &host
        };
        for _ in 0..200 {
            if std::net::TcpStream::connect((probe, port)).is_ok() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let url = format!("http://{probe}:{port}/");
        tracing::info!("打开界面 {url}");
        process::open_browser(&url);
    });
}
