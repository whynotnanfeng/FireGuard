//! 数据库迁移 CLI（M0-04）。
//!
//! 用法：
//!   cargo run -p fg-store --example migrate -- --db data/fireguard.db --status
//!   cargo run -p fg-store --example migrate -- --db data/fireguard.db --to latest
//!   cargo run -p fg-store --example migrate -- --db data/fireguard.db --down 1

use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use fg_store::{db, migrate};

enum Mode {
    /// 升级到指定版本；`latest` 解析为 `LATEST_VERSION`。
    Up(i64),
    /// 回滚 n 个版本。
    Down(i64),
    /// 只看版本，不改库。
    Status,
}

fn main() -> Result<()> {
    let (path, mode) = parse_args()?;
    // CLI 需要在升级前读取版本、回滚或按目标版本升级，因此这里用不自动迁移的 open_pool。
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("创建 Tokio 运行时失败")?;
    runtime.block_on(run(path, mode))
}

async fn run(path: PathBuf, mode: Mode) -> Result<()> {
    if matches!(mode, Mode::Status) && !path.exists() {
        println!("数据库不存在：{}", path.display());
        return Ok(());
    }

    let pool = db::open_pool(&path).await?;
    match mode {
        Mode::Status => print_status(&pool).await?,
        Mode::Up(target) => {
            let before = migrate::current_status(&pool).await?;
            let status = migrate::run_migrations_to(&pool, target).await?;
            println!(
                "升级完成：v{} -> v{}（最新 v{}）",
                before.current_version, status.current_version, status.latest_version
            );
            print_status(&pool).await?;
        }
        Mode::Down(count) => {
            let before = migrate::current_status(&pool).await?;
            if count <= 0 {
                bail!("--down 需要正整数");
            }
            let target = (before.current_version - count).max(0);
            let status = migrate::migrate_down_to(&pool, target).await?;
            println!(
                "回滚完成：v{} -> v{}",
                before.current_version, status.current_version
            );
            print_status(&pool).await?;
        }
    }
    Ok(())
}

async fn print_status(pool: &sqlx::SqlitePool) -> Result<()> {
    let status = migrate::current_status(pool).await?;
    println!(
        "当前版本：{} / 最新版本：{}",
        status.current_version, status.latest_version
    );
    println!("{:<6} {:<8} 说明", "版本", "状态");
    for migration in migrate::migrations() {
        let applied = status
            .applied
            .iter()
            .find(|row| row.version == migration.version);
        let state = if applied.is_some() {
            "已应用"
        } else {
            "未应用"
        };
        let rollback = if migration.reversible() {
            ""
        } else {
            "（不可回滚）"
        };
        println!(
            "{:<6} {:<8} {}{}",
            migration.version, state, migration.description, rollback
        );
    }
    Ok(())
}

fn parse_args() -> Result<(PathBuf, Mode)> {
    let mut db_path: Option<PathBuf> = None;
    let mut mode: Option<Mode> = None;
    let mut args = std::env::args().skip(1);

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--db" => {
                db_path = Some(PathBuf::from(args.next().context("--db 需要一个路径参数")?));
            }
            "--to" => {
                let value = args.next().context("--to 需要一个版本号或 latest")?;
                let target = if value == "latest" {
                    migrate::LATEST_VERSION
                } else {
                    value
                        .parse::<i64>()
                        .with_context(|| format!("无效版本号: {value}"))?
                };
                mode = Some(Mode::Up(target));
            }
            "--down" => {
                let value = args.next().context("--down 需要一个正整数")?;
                let count = value
                    .parse::<i64>()
                    .with_context(|| format!("无效回滚步数: {value}"))?;
                mode = Some(Mode::Down(count));
            }
            "--status" => mode = Some(Mode::Status),
            "-h" | "--help" => {
                println!(
                    "用法：migrate --db <path> [--status | --to <version|latest> | --down <n>]\n\
                     \n\
                     默认行为为 --to latest。"
                );
                std::process::exit(0);
            }
            other => bail!("未知参数 {other}（--help 查看用法）"),
        }
    }

    let db_path = db_path.context("缺少 --db <path>")?;
    Ok((db_path, mode.unwrap_or(Mode::Up(migrate::LATEST_VERSION))))
}
