//! 生命周期 profile（配置契约 4.7 的第一层）。
//!
//! profile 决定进程"活多久、要不要界面、是否自动拉起浏览器"，不决定业务逻辑：
//! 同一份内核通过不同装配运行成便携桌面版、便携边缘版或平台版的控制/工作节点。
//!
//! 选择顺序：`FIREGUARD_PROFILE`（非法值直接报错，不静默 clamp）→ 旧
//! `FIREGUARD_MODE` 兼容映射 → 默认 `portable-desktop`。

use std::fmt;

/// 生命周期 profile。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Profile {
    /// 便携桌面版：双击启动，关浏览器即退出（v3.0.0 现有行为）。
    #[default]
    PortableDesktop,
    /// 便携边缘版：常驻、忽略心跳自动退出，可无 UI 运行（P-C04 / 5.4）。
    PortableEdge,
    /// 平台版控制节点：Web 控制面，常驻。
    PlatformControl,
    /// 平台版工作节点：无界面，只跑媒体/推理，常驻。
    PlatformWorker,
}

impl Profile {
    /// 环境变量名。
    pub const ENV_KEY: &'static str = "FIREGUARD_PROFILE";

    /// 解析显式值。大小写不敏感，`_` 视同 `-`。
    pub fn parse(raw: &str) -> Result<Self, ProfileError> {
        let normalized = raw.trim().to_ascii_lowercase().replace('_', "-");
        match normalized.as_str() {
            "portable-desktop" | "desktop" => Ok(Self::PortableDesktop),
            "portable-edge" | "edge" => Ok(Self::PortableEdge),
            "platform-control" | "control" => Ok(Self::PlatformControl),
            "platform-worker" | "worker" => Ok(Self::PlatformWorker),
            _ => Err(ProfileError::Unknown(raw.trim().to_string())),
        }
    }

    /// 从环境变量读取；未设置时返回默认 profile。
    pub fn from_env() -> Result<Self, ProfileError> {
        match std::env::var(Self::ENV_KEY) {
            Ok(raw) if !raw.trim().is_empty() => Self::parse(&raw),
            _ => Ok(Self::default()),
        }
    }

    /// 组合选择：显式 `FIREGUARD_PROFILE` 优先且严格校验；否则用旧 `FIREGUARD_MODE` 映射。
    pub fn resolve(
        explicit: Option<&str>,
        legacy_mode: Option<&str>,
    ) -> Result<Self, ProfileError> {
        if let Some(raw) = explicit {
            if !raw.trim().is_empty() {
                return Self::parse(raw);
            }
        }
        Ok(legacy_mode
            .and_then(Self::from_legacy_mode)
            .unwrap_or_default())
    }

    /// 旧 `FIREGUARD_MODE` 的兼容映射。
    ///
    /// `mode` 目前只用于 `/api/startup-status` 回显（显示用途），历史默认值是
    /// `production`；因此未知值不再报错，一律回退到桌面版，避免升级后启动失败。
    pub fn from_legacy_mode(mode: &str) -> Option<Self> {
        match mode.trim().to_ascii_lowercase().as_str() {
            "production" | "prod" | "development" | "dev" | "desktop" | "portable" => {
                Some(Self::PortableDesktop)
            }
            "edge" => Some(Self::PortableEdge),
            "platform" | "platform-control" | "control" => Some(Self::PlatformControl),
            "platform-worker" | "worker" => Some(Self::PlatformWorker),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::PortableDesktop => "portable-desktop",
            Self::PortableEdge => "portable-edge",
            Self::PlatformControl => "platform-control",
            Self::PlatformWorker => "platform-worker",
        }
    }

    /// 是否启用"关掉浏览器 = 关掉服务"的空闲自动退出。
    ///
    /// 只有便携桌面版启用；边缘版/平台版必须常驻（5.4：edge profile 关闭该行为）。
    pub fn idle_exit_enabled(&self) -> bool {
        matches!(self, Self::PortableDesktop)
    }

    /// 是否对外提供 Web 界面（静态资源 + API）。工作节点只跑任务，不提供界面。
    pub fn ui_enabled(&self) -> bool {
        !matches!(self, Self::PlatformWorker)
    }

    /// 启动后是否自动拉起系统浏览器。只有桌面版需要。
    pub fn auto_open_browser(&self) -> bool {
        matches!(self, Self::PortableDesktop)
    }

    pub fn is_portable(&self) -> bool {
        matches!(self, Self::PortableDesktop | Self::PortableEdge)
    }

    pub fn is_platform(&self) -> bool {
        matches!(self, Self::PlatformControl | Self::PlatformWorker)
    }
}

impl fmt::Display for Profile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// profile 值非法。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileError {
    Unknown(String),
}

impl fmt::Display for ProfileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unknown(value) => write!(
                f,
                "未知的 {} 值 \"{}\"；可选：portable-desktop / portable-edge / platform-control / platform-worker",
                Profile::ENV_KEY,
                value
            ),
        }
    }
}

impl std::error::Error for ProfileError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_four_profiles() {
        assert_eq!(
            Profile::parse("portable-desktop"),
            Ok(Profile::PortableDesktop)
        );
        assert_eq!(Profile::parse("portable-edge"), Ok(Profile::PortableEdge));
        assert_eq!(
            Profile::parse("platform-control"),
            Ok(Profile::PlatformControl)
        );
        assert_eq!(
            Profile::parse("platform-worker"),
            Ok(Profile::PlatformWorker)
        );
        assert_eq!(Profile::parse(" EDGE "), Ok(Profile::PortableEdge));
        assert_eq!(
            Profile::parse("platform_worker"),
            Ok(Profile::PlatformWorker)
        );
    }

    #[test]
    fn rejects_unknown_value() {
        let err = Profile::parse("portable-flux").expect_err("非法 profile 必须失败");
        assert!(matches!(err, ProfileError::Unknown(_)));
        assert!(err.to_string().contains("portable-flux"));
    }

    #[test]
    fn resolve_prefers_explicit_and_rejects_invalid() {
        assert_eq!(
            Profile::resolve(Some("portable-edge"), Some("production")),
            Ok(Profile::PortableEdge)
        );
        assert!(Profile::resolve(Some("nope"), None).is_err());
        assert_eq!(
            Profile::resolve(None, Some("edge")),
            Ok(Profile::PortableEdge)
        );
        assert_eq!(
            Profile::resolve(None, Some("production")),
            Ok(Profile::PortableDesktop)
        );
        assert_eq!(Profile::resolve(None, None), Ok(Profile::PortableDesktop));
    }

    #[test]
    fn idle_exit_only_for_portable_desktop() {
        assert!(Profile::PortableDesktop.idle_exit_enabled());
        assert!(!Profile::PortableEdge.idle_exit_enabled());
        assert!(!Profile::PlatformControl.idle_exit_enabled());
        assert!(!Profile::PlatformWorker.idle_exit_enabled());
    }

    #[test]
    fn ui_and_browser_flags() {
        assert!(Profile::PortableDesktop.ui_enabled());
        assert!(Profile::PortableEdge.ui_enabled());
        assert!(Profile::PlatformControl.ui_enabled());
        assert!(!Profile::PlatformWorker.ui_enabled());

        assert!(Profile::PortableDesktop.auto_open_browser());
        assert!(!Profile::PortableEdge.auto_open_browser());
        assert!(!Profile::PlatformControl.auto_open_browser());
    }

    #[test]
    fn legacy_mode_mapping_is_backwards_compatible() {
        assert_eq!(
            Profile::from_legacy_mode("production"),
            Some(Profile::PortableDesktop)
        );
        assert_eq!(
            Profile::from_legacy_mode("edge"),
            Some(Profile::PortableEdge)
        );
        assert_eq!(
            Profile::from_legacy_mode("worker"),
            Some(Profile::PlatformWorker)
        );
        assert_eq!(Profile::from_legacy_mode("something-else"), None);
    }
}
