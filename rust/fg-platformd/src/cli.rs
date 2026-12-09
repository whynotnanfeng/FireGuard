//! 命令行参数与角色解析。
//!
//! 手工解析而非引入 clap：参数面很小，且需要与 fireguardd 的
//! `--no-open` / `--keep-alive` 语义保持同名，避免运维脚本出现两套写法。

use anyhow::{bail, Result};

use fg_platform::profile::Profile;

/// 进程角色。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Control,
    MediaWorker,
    InferenceWorker,
    FusionWorker,
}

impl Role {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().replace('_', "-").as_str() {
            "control" => Ok(Self::Control),
            "media-worker" | "media" => Ok(Self::MediaWorker),
            "inference-worker" | "inference" | "infer" => Ok(Self::InferenceWorker),
            "fusion-worker" | "fusion" => Ok(Self::FusionWorker),
            other => bail!(
                "未知角色 \"{other}\"；可选：control / media-worker / inference-worker / fusion-worker"
            ),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Control => "control",
            Self::MediaWorker => "media-worker",
            Self::InferenceWorker => "inference-worker",
            Self::FusionWorker => "fusion-worker",
        }
    }

    pub fn is_worker(self) -> bool {
        !matches!(self, Self::Control)
    }

    /// 角色对应的生命周期 profile。
    pub fn profile(self) -> Profile {
        if self.is_worker() {
            Profile::PlatformWorker
        } else {
            Profile::PlatformControl
        }
    }
}

/// 监听地址；`--bind` 接受 `PORT` 或 `HOST:PORT`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindAddr {
    pub host: String,
    pub port: u16,
}

impl Default for BindAddr {
    fn default() -> Self {
        // 平台版默认监听所有网卡，便于容器/多节点访问；桌面版仍由 Config 默认 127.0.0.1。
        Self {
            host: "0.0.0.0".to_string(),
            port: 8000,
        }
    }
}

impl BindAddr {
    pub fn parse(raw: &str) -> Result<Self> {
        let raw = raw.trim();
        if raw.is_empty() {
            bail!("--bind 不能为空");
        }
        if let Ok(port) = raw.parse::<u16>() {
            return Ok(Self {
                host: Self::default().host,
                port,
            });
        }
        let (host, port) = raw
            .rsplit_once(':')
            .ok_or_else(|| anyhow::anyhow!("--bind 需要 PORT 或 HOST:PORT，收到 \"{raw}\""))?;
        let port = port
            .parse::<u16>()
            .map_err(|_| anyhow::anyhow!("--bind 端口非法：\"{port}\""))?;
        let host = host.trim_start_matches('[').trim_end_matches(']');
        if host.is_empty() {
            bail!("--bind 主机不能为空");
        }
        Ok(Self {
            host: host.to_string(),
            port,
        })
    }
}

/// 解析后的启动参数。
#[derive(Debug, Clone)]
pub struct Cli {
    pub role: Role,
    pub bind: BindAddr,
    /// 与 fireguardd 同名：平台版恒常驻，该参数仅用于兼容启动脚本。
    pub keep_alive: bool,
    /// 与 fireguardd 同名：平台版从不拉起浏览器，该参数仅用于兼容启动脚本。
    pub no_open: bool,
}

impl Cli {
    /// 解析参数（不含程序名）。`--help` 由调用方先行处理。
    pub fn parse(args: &[String]) -> Result<Self> {
        let mut cli = Self {
            role: Role::Control,
            bind: BindAddr::default(),
            keep_alive: false,
            no_open: false,
        };
        let mut iter = args.iter();
        while let Some(arg) = iter.next() {
            match arg.as_str() {
                "--role" => {
                    let value = iter
                        .next()
                        .ok_or_else(|| anyhow::anyhow!("--role 缺少取值"))?;
                    cli.role = Role::parse(value)?;
                }
                "--bind" => {
                    let value = iter
                        .next()
                        .ok_or_else(|| anyhow::anyhow!("--bind 缺少取值"))?;
                    cli.bind = BindAddr::parse(value)?;
                }
                "--keep-alive" => cli.keep_alive = true,
                "--no-open" => cli.no_open = true,
                other if other.starts_with("--role=") => {
                    cli.role = Role::parse(&other["--role=".len()..])?;
                }
                other if other.starts_with("--bind=") => {
                    cli.bind = BindAddr::parse(&other["--bind=".len()..])?;
                }
                other => bail!("未知参数 \"{other}\"（使用 --help 查看用法）"),
            }
        }
        Ok(cli)
    }
}

pub const USAGE: &str = "\
fg-platformd — FireGuard 中心版 role 进程

用法：
  fg-platformd [--role control|media-worker|inference-worker|fusion-worker]
               [--bind PORT|HOST:PORT] [--keep-alive] [--no-open]

参数：
  --role ROLE   进程角色（默认 control）
  --bind ADDR   HTTP 监听地址（默认 0.0.0.0:8000；worker 健康端点使用同一端口）
  --keep-alive  兼容参数：平台版恒常驻，始终生效
  --no-open     兼容参数：平台版从不拉起浏览器
  -h, --help    显示本帮助

说明：
  control 角色启动完整内核与 Web 控制面；
  worker 角色提供 /health/live、/health/ready、/role，并在
  FIREGUARD_DISPATCH_MODE=worker 且配置 FIREGUARD_DISPATCH_SECRET 后
  接受 control 的 HMAC 签名任务派发（内部端点 /internal/tasks/*）。
";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_roles_and_aliases() {
        assert_eq!(Role::parse("control").unwrap(), Role::Control);
        assert_eq!(Role::parse("media-worker").unwrap(), Role::MediaWorker);
        assert_eq!(Role::parse("media_worker").unwrap(), Role::MediaWorker);
        assert_eq!(Role::parse("infer").unwrap(), Role::InferenceWorker);
        assert_eq!(Role::parse("fusion").unwrap(), Role::FusionWorker);
        assert!(Role::parse("scheduler").is_err());
        assert!(!Role::Control.is_worker());
        assert_eq!(Role::InferenceWorker.profile(), Profile::PlatformWorker);
    }

    #[test]
    fn parses_bind_addr() {
        assert_eq!(
            BindAddr::parse("9000").unwrap(),
            BindAddr {
                host: "0.0.0.0".to_string(),
                port: 9000
            }
        );
        assert_eq!(
            BindAddr::parse("127.0.0.1:8081").unwrap(),
            BindAddr {
                host: "127.0.0.1".to_string(),
                port: 8081
            }
        );
        assert_eq!(
            BindAddr::parse("[::]:8082").unwrap(),
            BindAddr {
                host: "::".to_string(),
                port: 8082
            }
        );
        assert!(BindAddr::parse("localhost").is_err());
        assert!(BindAddr::parse(":8000").is_err());
    }

    #[test]
    fn parses_flags_in_both_forms() {
        let args: Vec<String> = [
            "--role",
            "inference-worker",
            "--bind=8082",
            "--keep-alive",
            "--no-open",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let cli = Cli::parse(&args).unwrap();
        assert_eq!(cli.role, Role::InferenceWorker);
        assert_eq!(cli.bind.port, 8082);
        assert!(cli.keep_alive);
        assert!(cli.no_open);

        let err = Cli::parse(&["--bogus".to_string()]).unwrap_err();
        assert!(err.to_string().contains("--bogus"));
    }
}
