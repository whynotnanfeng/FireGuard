//! 中心版 role 二进制（M1-03）。
//!
//! - `control`：完整内核 + Web 控制面（复用 `fg_app::boot`）；
//! - `media-worker` / `inference-worker` / `fusion-worker`：能力探测 + 健康端点，
//!   配置分发后接受 control 的 HMAC 签名任务派发（见 `worker.rs`）。

mod cli;
mod control;
mod signal;
mod worker;

use std::process::ExitCode;

use tracing_subscriber::EnvFilter;

fn main() -> ExitCode {
    // Windows 上把进程放进 KILL_ON_JOB_CLOSE 的 Job，异常退出时连带结束
    // MediaMTX/FFmpeg 子进程；非 Windows 是空实现。守卫必须活到进程退出。
    let _job = fg_platform::process::JobGuard::install();

    init_tracing();

    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        print!("{}", cli::USAGE);
        return ExitCode::SUCCESS;
    }

    let cli = match cli::Cli::parse(&args) {
        Ok(cli) => cli,
        Err(err) => {
            tracing::error!("参数错误：{err:#}");
            eprintln!("参数错误：{err:#}\n\n{}", cli::USAGE);
            return ExitCode::from(2);
        }
    };

    // 分发配置在启动阶段校验：worker 模式缺 secret 或 secret 过短时直接失败，
    // 避免带着半配置运行到第一次派发才发现。
    if let Err(err) = fg_server::dispatch::DispatchConfig::from_env() {
        tracing::error!("任务分发配置无效：{err}");
        eprintln!("任务分发配置无效：{err}");
        return ExitCode::from(2);
    }

    tracing::info!(
        role = cli.role.as_str(),
        bind = %format!("{}:{}", cli.bind.host, cli.bind.port),
        keep_alive = cli.keep_alive,
        no_open = cli.no_open,
        "fg-platformd 启动（平台版恒常驻、不拉起浏览器）"
    );

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(
            (std::thread::available_parallelism()
                .map(|v| v.get())
                .unwrap_or(4))
            .clamp(2, 16),
        )
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            tracing::error!("创建 Tokio 运行时失败: {err}");
            return ExitCode::FAILURE;
        }
    };

    let result = runtime.block_on(async {
        if cli.role.is_worker() {
            worker::run(cli.role, cli.bind).await
        } else {
            control::run(cli).await
        }
    });

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            tracing::error!("fg-platformd 退出：{err:#}");
            ExitCode::FAILURE
        }
    }
}

/// 初始化 tracing（env-filter）。容器内只写 stdout，由 Docker/编排系统收集。
fn init_tracing() {
    let filter = EnvFilter::try_from_env("FIREGUARD_LOG")
        .unwrap_or_else(|_| EnvFilter::new("info,fg_platformd=info"));
    let json = std::env::var("LOG_FORMAT")
        .map(|value| value.trim().eq_ignore_ascii_case("json"))
        .unwrap_or(false);

    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_writer(std::io::stdout);
    let initialized = if json {
        builder.json().try_init().is_ok()
    } else {
        builder.try_init().is_ok()
    };
    if !initialized {
        eprintln!("tracing 订阅器已初始化，跳过重复初始化");
    }
}
