//! 启动装配（M1-03）。
//!
//! 把 fireguardd 的启动流程抽成可复用的 [`boot`]：加载配置、打开数据库并执行迁移、
//! 清理上次异常退出的残留任务、构造 `AppState` / `Engine` / `MediaServer`，
//! 需要时启动存储保洁。中心版 `fg-platformd` 的 control 角色与未来的 worker
//! 共享同一套装配，避免"all-in-one 能跑、拆进程就行为不一致"。
//!
//! 日志初始化不在本模块：`fg-app` 不依赖 `tracing-subscriber`，由调用方
//! （`fg-platformd` / `fireguardd`）在调用 [`boot`] 前完成。
//!
//! 已知差异：`verify_runtime` / pid 文件 / 单实例探测 / 浏览器自动打开属于
//! 便携桌面版的入口逻辑，仍留在 `fireguardd/src/main.rs`；待 fireguardd 收编
//! 到本模块后统一删除重复实现。

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tokio::sync::Notify;

use fg_contracts::config::Config;
use fg_media::mediamtx::MediaServer;
use fg_platform::profile::Profile;
use fg_store::db;
use fg_store::Database;

use crate::bus::NotificationBus;
use crate::engine::Engine;
use crate::state::{AppState, Heartbeat};

/// 数据库连接目标：`FIREGUARD_DATABASE_URL` 优先，否则用数据目录下的 SQLite。
///
/// 中心版通过该变量传入 `postgres://...`；便携版不设置时行为与旧版本完全一致。
pub fn database_target(cfg: &Config) -> String {
    match std::env::var("FIREGUARD_DATABASE_URL") {
        Ok(value) if !value.trim().is_empty() => value.trim().to_string(),
        _ => format!("sqlite://{}", cfg.db_path.display()),
    }
}

/// 校验当前二进制是否支持目标后端。
///
/// 便携版（未启用 `postgres` feature）配置 PG 连接串时必须在启动阶段明确失败，
/// 而不是等到迁移阶段才报出难以理解的驱动错误。
pub fn ensure_backend_supported(target: &str) -> Result<()> {
    #[cfg(not(feature = "postgres"))]
    {
        let trimmed = target.trim_start();
        if trimmed.starts_with("postgres://") || trimmed.starts_with("postgresql://") {
            anyhow::bail!(
                "检测到 PostgreSQL 连接串（FIREGUARD_DATABASE_URL），但当前为便携版二进制、\
                 未启用 postgres feature；请改用中心版二进制 fg-platformd"
            );
        }
    }
    #[cfg(feature = "postgres")]
    {
        let _ = target;
    }
    Ok(())
}

/// 打开数据库并迁移到最新结构。
///
/// SQLite 额外执行上次异常退出的任务清理与旧库空间回收；PostgreSQL 由数据库
/// 自身维护，跳过这两步。
pub async fn open_database(cfg: &Config) -> Result<Database> {
    let target = database_target(cfg);
    ensure_backend_supported(&target)?;
    let database = fg_store::init_database(&target)
        .await
        .context("初始化数据库失败")?;
    if let Some(pool) = database.as_sqlite() {
        // 上次关机/强杀遗留的 running/initializing/queued 任务在本进程里并不存在，
        // 必须在这里改掉，否则前端会一直显示"运行中"。
        match db::reconcile_stale_tasks(pool).await {
            Ok(0) => {}
            Ok(count) => tracing::warn!("检测到 {count} 个上次异常退出的残留任务，已标记为失败"),
            Err(err) => tracing::error!("清理残留任务失败: {err:#}"),
        }
        db::compact_if_needed(pool).await;
    }
    Ok(database)
}

/// 运行时信息文件路径：记录当前实例的 pid/端口/本地退出令牌。
///
/// 供 `FireGuard.exe stop`、托盘脚本与启动时占用诊断读取；退出时删除。
pub fn runtime_file_path(cfg: &Config) -> PathBuf {
    cfg.data_dir.join("runtime.json")
}

/// 写入运行时信息并返回本次生成的本地退出令牌（启动时调用一次）。
pub fn write_runtime_info(cfg: &Config) -> String {
    let token = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let value = serde_json::json!({
        "pid": std::process::id(),
        "host": cfg.host,
        "port": cfg.port,
        "profile": cfg.profile.as_str(),
        "token": token,
        "started_at_ms": fg_domain::time::now_epoch_ms(),
    });
    let path = runtime_file_path(cfg);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Err(err) = std::fs::write(&path, serde_json::to_vec_pretty(&value).unwrap_or_default()) {
        tracing::warn!("写入 runtime.json 失败: {err}");
    }
    token
}

/// 读取运行时信息；文件缺失或损坏返回 None。
pub fn read_runtime_info(cfg: &Config) -> Option<serde_json::Value> {
    let raw = std::fs::read_to_string(runtime_file_path(cfg)).ok()?;
    serde_json::from_str(&raw).ok()
}

/// 读取本地退出令牌（`/api/system/shutdown` 与 `FireGuard.exe stop` 共用）。
pub fn read_local_token(cfg: &Config) -> Option<String> {
    read_runtime_info(cfg)?
        .get("token")?
        .as_str()
        .map(str::to_string)
        .filter(|value| !value.is_empty())
}

/// 删除 runtime.json：只删除属于当前进程的那份，避免误删新实例刚写入的信息。
pub fn remove_runtime_info(cfg: &Config) {
    let path = runtime_file_path(cfg);
    if let Some(info) = read_runtime_info(cfg) {
        let owner_pid = info.get("pid").and_then(|v| v.as_u64()).unwrap_or(0);
        if owner_pid != 0 && owner_pid != u64::from(std::process::id()) {
            return;
        }
    }
    let _ = std::fs::remove_file(path);
}

/// 装配参数。默认值保持便携桌面版语义；中心版必须显式指定 profile。
#[derive(Debug, Clone)]
pub struct BootOptions {
    /// 覆盖环境变量解析出的 profile。中心版由 `--role` 决定。
    pub profile: Option<Profile>,
    /// 常驻模式（忽略浏览器心跳）。平台版与 edge 恒为 true。
    pub keep_alive: bool,
    /// 监听地址覆盖（`--bind`）；None 时使用 `Config` 的环境变量/默认值。
    pub host: Option<String>,
    pub port: Option<u16>,
    /// 是否启动存储保洁（清理过期录像/检测记录）。control 需要，纯 worker 不需要。
    pub with_housekeeping: bool,
}

impl Default for BootOptions {
    fn default() -> Self {
        Self {
            profile: None,
            keep_alive: false,
            host: None,
            port: None,
            with_housekeeping: true,
        }
    }
}

/// 装配后的进程句柄。
pub struct BootHandles {
    pub cfg: Arc<Config>,
    /// 供 `build_router` 使用；worker 角色不消费。
    pub state: AppState,
    pub engine: Arc<Engine>,
    pub media: Arc<MediaServer>,
    /// 内部退出信号（空闲看门狗、运维接口等）；Ctrl+C/SIGTERM 由调用方处理。
    pub shutdown: Arc<Notify>,
    /// GB28181 SIP 服务（仅在配置了 `GB28181_SIP_ID` 时启动）。
    pub gb28181: Option<fg_media::gb28181::GbServiceHandle>,
}

impl BootHandles {
    /// 通知所有等待者退出（不保证进程立即结束，由 HTTP 服务的优雅关闭处理）。
    pub fn request_shutdown(&self) {
        self.shutdown.notify_waiters();
    }

    /// 停止全部任务与媒体进程。顺序与 fireguardd 保持一致：
    /// 先取消文件任务，再停流任务，最后关闭 MediaMTX。
    pub fn stop(&self) {
        if let Some(gb) = &self.gb28181 {
            gb.shutdown();
        }
        tracing::info!("正在停止所有任务...");
        self.engine.cancel_all_file_tasks();
        self.engine.stop_all_streams();
        self.media.shutdown();
    }
}

/// 启动内核（不绑定 HTTP 端口）。
///
/// 调用方负责：
/// 1. 在调用前初始化 tracing；
/// 2. 用返回的 [`BootHandles::state`] 装配路由并监听端口；
/// 3. 退出时调用 [`BootHandles::stop`]。
///
/// # Errors
///
/// 配置非法（如未知 profile）、数据目录不可写、数据库迁移失败时返回错误。
pub async fn boot(options: BootOptions) -> Result<BootHandles> {
    let started_at = Instant::now();

    let mut cfg = Config::load().context("加载运行时配置失败")?;
    if let Some(profile) = options.profile {
        cfg.profile = profile;
    }
    if let Some(host) = options.host {
        cfg.host = host;
    }
    if let Some(port) = options.port {
        cfg.port = port;
    }

    let cfg = Arc::new(cfg);
    tracing::info!(
        "装配内核：profile={}，监听={}:{}，数据目录={}",
        cfg.profile,
        cfg.host,
        cfg.port,
        cfg.data_dir.display()
    );

    // 中心版必须常驻；portable-desktop 仍按心跳退出。
    let keep_alive = options.keep_alive || !cfg.profile.idle_exit_enabled();
    let idle_secs = std::env::var("FIREGUARD_IDLE_TIMEOUT")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(120);
    let heartbeat = Heartbeat::with_profile(
        cfg.profile,
        keep_alive,
        Duration::from_secs(idle_secs.max(10)),
    );

    let database = open_database(&cfg).await?;

    let bus = NotificationBus::from_env()
        .await
        .context("初始化事件总线失败")?;
    let media = MediaServer::new(crate::media_config(&cfg));
    let onnxruntime = resolve_onnxruntime(&cfg);
    let engine = Engine::new(
        cfg.clone(),
        database.clone(),
        bus.clone(),
        media.clone(),
        onnxruntime,
    );

    if options.with_housekeeping {
        engine.spawn_housekeeping();
    }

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

    if !cfg.frontend_dist.join("index.html").is_file() {
        tracing::warn!(
            "未找到前端构建产物（{}），control 角色将无法提供界面",
            cfg.frontend_dist.display()
        );
    }

    // GB28181 是平台侧能力：只有显式配置了本机 SIP ID 才监听 UDP。
    let gb28181 = match fg_media::gb28181::GbServiceConfig::from_env() {
        Some(gb_cfg) => match fg_media::gb28181::spawn(gb_cfg).await {
            Ok(handle) => {
                tracing::info!("[GB28181] SIP 服务已启动: {}", handle.local_addr);
                Some(handle)
            }
            Err(err) => {
                tracing::warn!("[GB28181] SIP 服务启动失败（不影响其余功能）: {err}");
                None
            }
        },
        None => None,
    };

    tracing::info!(
        "内核装配完成（{:.0}ms，DB schema 已迁移）",
        started_at.elapsed().as_millis()
    );

    Ok(BootHandles {
        cfg,
        state,
        engine,
        gb28181,
        media,
        shutdown: Arc::new(Notify::new()),
    })
}

/// 解析推理运行时动态库路径。
///
/// 复制自 `fireguardd/src/main.rs`（该文件的实现是私有的）；待 fireguardd
/// 收编到本模块后删除重复实现。非 Windows 平台额外探测 `libonnxruntime.so`。
fn resolve_onnxruntime(cfg: &Config) -> PathBuf {
    for key in ["ONNXRUNTIME_DLL", "ONNXRUNTIME_LIB"] {
        if let Ok(path) = std::env::var(key) {
            let path = PathBuf::from(path);
            if path.is_file() {
                return path;
            }
        }
    }
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."));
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
