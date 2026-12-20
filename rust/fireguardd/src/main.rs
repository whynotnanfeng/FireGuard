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
use fg_platform::tray::{Tray, TrayEvent};
use fg_server::routes::build_router;

fn main() {
    // 进程退出（包括被强杀）时，Windows Job 会连带结束所有 FFmpeg/MediaMTX 子进程，
    // 避免残留的录制进程继续写盘。自动化/调试场景可用 FIREGUARD_NO_JOB=1 关闭。
    // 守卫必须绑定到 `main` 的局部变量，保证 Job 句柄活到进程退出。
    let _job = process::JobGuard::install();

    if let Err(err) = run() {
        let detail = format!("{err:#}");
        tracing::error!("FireGuard 启动失败: {detail}");
        // 脚本/服务方式启动（--no-open/--console/--no-dialog）不能弹模态框：自动化会一直挂着。
        // 这类场景把错误写到 stderr（被重定向时可见）并直接以非零码退出。
        let non_interactive = std::env::args()
            .any(|a| matches!(a.as_str(), "--no-open" | "--console" | "--no-dialog"));
        if non_interactive {
            eprintln!("FireGuard 启动失败: {detail}");
        } else {
            process::show_error_dialog("FireGuard 启动失败", &detail);
        }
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
        stop_instance(&cfg).await;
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

    // 内置超级管理员（fireadmin / fireadmin）：首次启动自动创建，已存在则跳过。
    fg_server::auth::ensure_builtin_admin(&state).await;

    // 发布版双击即用：默认启动后自动打开浏览器；`--no-open` 可关闭，便于脚本/服务方式运行。
    // 只有便携桌面版需要自动拉起浏览器，边缘/平台 profile 不弹窗。
    let auto_open = profile.auto_open_browser()
        && (cfg!(not(debug_assertions)) || args.iter().any(|a| a == "--open"));
    let quiet = args.iter().any(|a| a == "--no-open") || args.iter().any(|a| a == "--console");
    let interactive = auto_open && !quiet;

    let addr = format!("{}:{}", cfg.host, cfg.port);
    let listener = match acquire_listener(&cfg, &addr, interactive).await? {
        ListenerOutcome::Listening(listener) => listener,
        // 用户选择直接打开已在运行的旧实例界面（不重启）。
        ListenerOutcome::AttachedExisting => return Ok(()),
    };
    // 写入运行时信息（pid/端口/本地退出令牌），供 `FireGuard.exe stop` 与占用诊断使用。
    fg_app::boot::write_runtime_info(&cfg);
    let router = build_router(state.clone());

    // 系统托盘（Windows）：桌面应用常驻后台的标准做法——关闭浏览器只是关闭界面，
    // 托盘图标始终可见（悬停看任务数），双击重新打开控制台，右键可显式退出。
    // `FIREGUARD_TRAY=0` 关闭；`FIREGUARD_TRAY=1` 可在 `--no-open` 模式下强制开启（测试用）。
    let tray_enabled = match std::env::var("FIREGUARD_TRAY") {
        Ok(raw) => !matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        ),
        Err(_) => interactive,
    };
    let tray: Option<Tray> = if tray_enabled {
        let tray_host = cfg.host.clone();
        let tray_port = cfg.port;
        fg_platform::tray::spawn("FireGuard 后台运行中", move |event| match event {
            TrayEvent::Open => open_browser(tray_host.clone(), tray_port),
            TrayEvent::Exit => {
                tracing::info!("[Tray] 用户选择退出后台服务");
                fg_app::state::request_shutdown();
            }
        })
    } else {
        None
    };
    if tray.is_some() {
        tracing::info!("系统托盘图标已创建（双击打开控制台，右键可退出）");
    }

    tracing::info!(
        "HTTP 已就绪 http://{addr}（{:.0}ms）",
        started_at.elapsed().as_millis()
    );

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
        let watchdog_tray = tray.clone();
        tokio::spawn(async move {
            let mut busy_hint_logged = false;
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                let active = active_task_count(&watchdog.pool).await;
                let busy = active > 0;
                watchdog.set_busy(busy);
                if let Some(tray) = watchdog_tray.as_ref() {
                    let tip = if busy {
                        format!("FireGuard 后台运行中 · {active} 个任务")
                    } else {
                        "FireGuard 后台运行中 · 空闲".to_string()
                    };
                    tray.set_tooltip(&tip);
                }
                if busy {
                    // 有任务时保持运行（后台监控不能因为关浏览器就中断），但必须有可见提示与
                    // 退出通道：日志写明，托盘图标同步弹出通知，避免用户以为"关不掉"。
                    if !busy_hint_logged && watchdog.heartbeat.should_exit() {
                        tracing::info!(
                            "浏览器页面已关闭，但仍有 {active} 个任务在运行，服务保持运行；可双击系统托盘图标重新打开控制台，右键托盘图标选择「退出 FireGuard」，或在界面右上角选择「退出后台服务」、运行 StopFireGuard.bat、执行 `FireGuard.exe stop`"
                        );
                        if let Some(tray) = watchdog_tray.as_ref() {
                            tray.notify(
                                "FireGuard 仍在后台运行",
                                &format!(
                                    "还有 {active} 个任务正在运行。双击托盘图标可重新打开控制台，右键菜单可退出服务。"
                                ),
                            );
                        }
                        busy_hint_logged = true;
                    }
                    continue;
                }
                busy_hint_logged = false;
                if !watchdog.heartbeat.should_exit() {
                    continue;
                }
                tracing::info!("浏览器已关闭且无运行任务，自动退出");
                notify.notify_one();
                fg_app::state::request_shutdown();
                break;
            }
        });
    }

    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal(shutdown))
        .await
        .context("HTTP 服务异常退出")?;

    if let Some(tray) = tray.as_ref() {
        tray.shutdown();
    }
    tracing::info!("正在停止所有流任务...");
    shutdown_engine.cancel_all_file_tasks();
    shutdown_engine.stop_all_streams();
    shutdown_media.shutdown();
    fg_app::boot::remove_runtime_info(&cfg);
    remove_pid_file(&cfg);
    tracing::info!("FireGuard 已退出");
    Ok(())
}

/// 监听端口；端口被占用时区分「自有旧实例」与「其他程序」并给出可操作的处理。
enum ListenerOutcome {
    Listening(TcpListener),
    /// 已有 FireGuard 实例在运行，用户选择直接打开旧实例界面。
    AttachedExisting,
}

async fn acquire_listener(cfg: &Config, addr: &str, interactive: bool) -> Result<ListenerOutcome> {
    let first_err = match TcpListener::bind(addr).await {
        Ok(listener) => return Ok(ListenerOutcome::Listening(listener)),
        Err(err) => err,
    };

    if instance_alive(cfg.port).await {
        let owner = process::port_owner(cfg.port);
        let owner_text = match &owner {
            Some((pid, name)) => format!("PID {pid}，进程 {name}"),
            None => format!("占用端口 {}", cfg.port),
        };
        tracing::warn!("检测到已有 FireGuard 实例在运行（{owner_text}）");
        if !interactive {
            return Err(anyhow::anyhow!(
                "FireGuard 已在运行（{owner_text}）并占用端口 {}。\n请先停止旧实例（界面右上角「退出后台服务」、运行 StopFireGuard.bat 或执行 FireGuard.exe stop），或设置 FIREGUARD_PORT 换一个端口。",
                cfg.port
            ));
        }
        let message = format!(
            "检测到 FireGuard 后台服务已经在运行：\n{owner_text}\n\n这通常是上一次关闭浏览器后残留的旧实例，它占用了端口 {}。\n\n「是」：退出旧实例，并用当前版本重新启动（推荐，可确保使用最新程序）\n「否」：直接打开已运行的服务界面",
            cfg.port
        );
        if !process::show_choice_dialog("FireGuard 已在运行", &message) {
            tracing::info!("用户选择打开已有实例界面");
            open_browser(cfg.host.clone(), cfg.port);
            return Ok(ListenerOutcome::AttachedExisting);
        }
        tracing::info!("用户选择重启旧实例");
        if let Some((pid, _)) = owner {
            let _ = process::kill_pid(pid);
        }
        // 等旧实例（及其 MediaMTX/FFmpeg 子进程）释放端口；最多 12 秒。
        for _ in 0..120 {
            if let Ok(listener) = TcpListener::bind(addr).await {
                tracing::info!("旧实例已退出，已接管端口 {addr}");
                return Ok(ListenerOutcome::Listening(listener));
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        return Err(anyhow::anyhow!(
            "旧 FireGuard 实例未能退出（{owner_text}），端口 {addr} 仍被占用。\n请用任务管理器结束该进程，或执行 `FireGuard.exe stop` 后重试。"
        ));
    }

    // 端口被其他程序占用：把占用者写清楚，便于用户定位。
    let holder = match process::port_owner(cfg.port) {
        Some((pid, name)) => format!("（PID {pid}，进程 {name}）"),
        None => String::new(),
    };
    Err(anyhow::anyhow!(
        "端口 {addr} 正被其他程序占用{holder}。\n请关闭占用该端口的程序，或设置环境变量 FIREGUARD_PORT 换一个端口后重试。\n\n原始错误：{first_err}"
    ))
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
        _ = shutdown.notified() => tracing::info!("看门狗请求退出"),
        _ = fg_app::state::wait_for_shutdown() => tracing::info!("收到显式退出请求，正在退出"),
    }
}

/// 正在执行/排队中的任务数量（供看门狗与托盘提示共用）。
///
/// SQL 只允许出现在 `fg-store`，这里通过仓储查询，避免业务层绕过分层。
async fn active_task_count(pool: &fg_store::Database) -> i64 {
    fg_store::repo::TaskRepository::from_database(pool.clone())
        .count_active()
        .await
        .unwrap_or(0)
}

/// 进程映像名是否是 FireGuard 自己（用于结束没有 runtime.json 的旧版实例）。
fn is_fireguard_image(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    lower == "fireguard.exe"
        || lower == "fireguardd.exe"
        || lower == process::current_image_name().to_ascii_lowercase()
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

/// `FireGuard.exe stop`：显式停止后台服务并退出。
///
/// 优先调用本机退出接口（优雅停止任务与 MediaMTX 子进程，释放端口）；
/// 接口不可用（旧版本没有该接口 / 进程卡死）时退回按 pid 文件强制结束。
async fn stop_instance(cfg: &Config) {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(1500))
        .build()
        .ok();
    let mut graceful = false;
    if let (Some(client), Some(token)) = (client, fg_app::boot::read_local_token(cfg)) {
        let url = format!("http://127.0.0.1:{}/api/system/shutdown", cfg.port);
        if let Ok(resp) = client
            .post(&url)
            .header("X-FireGuard-Local-Token", token)
            .send()
            .await
        {
            if resp.status().is_success() {
                // 等服务真正释放端口（最多约 12 秒）。
                for _ in 0..80 {
                    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                    if !instance_alive(cfg.port).await {
                        graceful = true;
                        break;
                    }
                }
            }
        }
    }

    let message = if graceful {
        let _ = std::fs::remove_file(pid_path(cfg));
        format!("已停止 FireGuard 后台服务（端口 {}）", cfg.port)
    } else {
        let mut killed = false;
        let mut pid_read = String::new();

        // 旧版实例没有 runtime.json / 新退出接口：按端口占用者定位 FireGuard 进程并结束，
        // 这样即使旧版残留也能用新版目录里的 StopFireGuard.bat / `FireGuard.exe stop` 清掉。
        if instance_alive(cfg.port).await {
            if let Some((pid, name)) = process::port_owner(cfg.port) {
                if is_fireguard_image(&name) && process::kill_pid(pid) {
                    killed = true;
                    pid_read = pid.to_string();
                }
            }
        }

        // 端口上没找到（例如服务绑定了其他端口/地址）再退回 pid 文件。
        if !killed {
            if let Ok(raw) = std::fs::read_to_string(pid_path(cfg)) {
                let pid = raw.trim().to_string();
                pid_read = pid.clone();
                if let Ok(parsed) = pid.parse::<u32>() {
                    killed = fg_platform::process::kill_pid(parsed);
                    if !killed {
                        #[cfg(not(windows))]
                        {
                            let _ = std::process::Command::new("kill")
                                .args(["-9", &pid])
                                .status();
                            killed = true;
                        }
                    }
                }
            }
        }
        if killed {
            // 等端口真正释放（旧实例带 FFmpeg/MediaMTX 子进程被杀时可能稍慢）。
            for _ in 0..50 {
                if !instance_alive(cfg.port).await {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            let _ = std::fs::remove_file(pid_path(cfg));
            fg_app::boot::remove_runtime_info(cfg);
            format!(
                "已停止 FireGuard 后台服务（pid={pid_read}，端口 {}）",
                cfg.port
            )
        } else if instance_alive(cfg.port).await {
            "FireGuard 正在运行但无法定位进程，请在任务管理器结束 FireGuard.exe".to_string()
        } else {
            "FireGuard 后台服务未在运行".to_string()
        }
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
