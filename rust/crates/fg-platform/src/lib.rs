//! 平台抽象层：把 Windows 专有机制（Job Object、MessageBox、控制台附着、
//! 浏览器打开、`%ProgramData%`）与生命周期 profile、密钥托管收在这一层。
//!
//! 依赖规则：平台层是最底层，只依赖 std 与少量基础库，可被 `fg-media` /
//! `fg-app` / `fg-server` / `fireguardd` 依赖；禁止反向依赖任何 `fg-*` 业务 crate。

pub mod paths;
pub mod process;
pub mod profile;
pub mod secret;
pub mod tray;
