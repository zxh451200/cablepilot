//! 缆擎 CablePilot 业务核心。
//!
//! - `domain`：业务规则（盘号、库存、数量精度、使用方式判断）。
//! - `repository`：数据库接口（trait），由 `cablepilot-storage` 实现 SQLite 和 PostgreSQL 版本。
//! - `services`：业务用例（入库、零切、整盘出库、首次启动配置），桌面端和服务端都调用这里。

pub mod ai;
pub mod ai_control;
pub mod ai_evaluation;
pub mod ai_provider;
pub mod domain;
pub mod error;
pub mod export;
pub mod repository;
pub mod services;

pub use error::AppError;
