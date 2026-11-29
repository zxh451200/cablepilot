//! CablePilot Server 库入口：把路由和状态暴露给集成测试和未来的其它部署形态。
//!
//! 二进制入口见 `main.rs`（clap 子命令：init / serve）。

pub mod ai_runtime;
pub mod auth;
pub mod error;
pub mod migration;
pub mod routes;
pub mod state;
