//! 契约层：运行配置指纹、类型化事件 schema 与六个端口 trait（实现由各层装配注入）。
//!
//! 依赖规则：只依赖 `fg-domain` 与轻量基础库（serde / async-trait / thiserror /
//! tokio-sync），不依赖 `axum`/`sqlx`/`ort`/`reqwest` 等具体实现框架。

pub mod audit_chain;
pub mod config;
pub mod events;
pub mod ports;
pub mod runmeta;
