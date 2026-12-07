//! 数据目录解析：显式环境变量 > 便携包标记 > 程序目录可写则就地存 > 平台默认目录。
//!
//! 规则从 `fg-contracts` 的 `Config::load` 迁移而来，Windows 行为逐字节保持一致：
//! 便携包（程序目录带 `portable.txt`）把数据放在程序目录 `data\`；安装版回退到
//! `%ProgramData%\FireGuard\data`。非 Windows 平台最后一级回退到用户数据目录
//! （`$XDG_DATA_HOME` 或 `~/.local/share`），因为不存在 `%ProgramData%` 语义。

use std::path::{Path, PathBuf};

/// 数据目录的决策来源，便于日志排查"数据到底落在哪"。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataDirSource {
    /// `FIREGUARD_DATA_DIR` 显式指定。
    Env,
    /// 程序目录存在 `portable.txt`（便携包）。
    PortableMarker,
    /// 程序目录可写（绿色部署/开发目录）。
    WritableProgramDir,
    /// 平台默认位置（Windows `%ProgramData%`，Linux 用户数据目录）。
    PlatformDefault,
}

impl DataDirSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Env => "FIREGUARD_DATA_DIR",
            Self::PortableMarker => "portable.txt",
            Self::WritableProgramDir => "program-dir",
            Self::PlatformDefault => "platform-default",
        }
    }
}

/// 数据目录决策结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataDirDecision {
    pub path: PathBuf,
    pub source: DataDirSource,
}

/// 纯决策函数：不触碰文件系统，便于单测覆盖全部优先级分支。
///
/// `has_portable_marker` 对应 `resource_dir/portable.txt` 是否为文件；
/// `program_dir_writable` 对应向 `resource_dir/.fireguard_write_test` 写入是否成功。
pub fn decide_data_dir(
    env_data_dir: Option<PathBuf>,
    has_portable_marker: bool,
    program_dir_writable: bool,
    platform_default: PathBuf,
    resource_dir: &Path,
) -> DataDirDecision {
    if let Some(path) = env_data_dir {
        return DataDirDecision {
            path,
            source: DataDirSource::Env,
        };
    }
    let local = resource_dir.join("data");
    if has_portable_marker {
        return DataDirDecision {
            path: local,
            source: DataDirSource::PortableMarker,
        };
    }
    if program_dir_writable {
        return DataDirDecision {
            path: local,
            source: DataDirSource::WritableProgramDir,
        };
    }
    DataDirDecision {
        path: platform_default,
        source: DataDirSource::PlatformDefault,
    }
}

/// 解析数据目录（包含文件系统探测）。
pub fn resolve_data_dir(resource_dir: &Path) -> DataDirDecision {
    let env_data_dir = std::env::var("FIREGUARD_DATA_DIR")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let has_portable_marker = resource_dir.join("portable.txt").is_file();
    let program_dir_writable = {
        let probe = resource_dir.join(".fireguard_write_test");
        match std::fs::write(&probe, b"1") {
            Ok(()) => {
                let _ = std::fs::remove_file(&probe);
                true
            }
            Err(_) => false,
        }
    };
    decide_data_dir(
        env_data_dir,
        has_portable_marker,
        program_dir_writable,
        platform_default_dir(),
        resource_dir,
    )
}

/// 平台默认数据目录。
///
/// Windows：`%ProgramData%\FireGuard\data`（缺失时沿用历史字面量 `C:\ProgramData`）。
/// 其他平台：`$XDG_DATA_HOME/fireguard/data`，否则 `$HOME/.local/share/fireguard/data`。
pub fn platform_default_dir() -> PathBuf {
    #[cfg(windows)]
    {
        let program_data =
            std::env::var("ProgramData").unwrap_or_else(|_| "C:\\ProgramData".to_string());
        PathBuf::from(program_data).join("FireGuard").join("data")
    }
    #[cfg(not(windows))]
    {
        if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
            if !xdg.trim().is_empty() {
                return PathBuf::from(xdg).join("fireguard").join("data");
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            if !home.trim().is_empty() {
                return PathBuf::from(home)
                    .join(".local")
                    .join("share")
                    .join("fireguard")
                    .join("data");
            }
        }
        PathBuf::from("data")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resource_dir() -> PathBuf {
        PathBuf::from("C:\\FireGuard")
    }

    #[test]
    fn env_has_top_priority() {
        let decision = decide_data_dir(
            Some(PathBuf::from("D:\\custom-data")),
            true,
            true,
            PathBuf::from("C:\\ProgramData\\FireGuard\\data"),
            &resource_dir(),
        );
        assert_eq!(decision.path, PathBuf::from("D:\\custom-data"));
        assert_eq!(decision.source, DataDirSource::Env);
    }

    #[test]
    fn portable_marker_uses_program_dir() {
        let decision = decide_data_dir(
            None,
            true,
            false,
            PathBuf::from("C:\\ProgramData\\FireGuard\\data"),
            &resource_dir(),
        );
        assert_eq!(decision.path, resource_dir().join("data"));
        assert_eq!(decision.source, DataDirSource::PortableMarker);
    }

    #[test]
    fn writable_program_dir_uses_local_data() {
        let decision = decide_data_dir(
            None,
            false,
            true,
            PathBuf::from("C:\\ProgramData\\FireGuard\\data"),
            &resource_dir(),
        );
        assert_eq!(decision.path, resource_dir().join("data"));
        assert_eq!(decision.source, DataDirSource::WritableProgramDir);
    }

    #[test]
    fn falls_back_to_platform_default_when_program_dir_read_only() {
        let default = PathBuf::from("C:\\ProgramData\\FireGuard\\data");
        let decision = decide_data_dir(None, false, false, default.clone(), &resource_dir());
        assert_eq!(decision.path, default);
        assert_eq!(decision.source, DataDirSource::PlatformDefault);
    }

    #[test]
    fn source_labels_are_stable() {
        assert_eq!(DataDirSource::Env.as_str(), "FIREGUARD_DATA_DIR");
        assert_eq!(DataDirSource::PortableMarker.as_str(), "portable.txt");
    }
}
