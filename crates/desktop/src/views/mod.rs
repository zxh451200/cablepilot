//! 页面。每个功能页一个模块，由 `workbench.rs` 按当前页签调用；
//! `setup_wizard` / `business_pending` 是启动流程页，由 `app.rs` 调用。

pub mod ai;
pub mod attachments;
pub mod cut;
pub mod cut_plan;
pub mod finance;
pub mod fulfillment;
pub mod import;
pub mod invoices;
pub mod issue_whole;
pub mod locations;
pub mod opening_stock;
pub mod partners;
pub mod printing;
pub mod purchase;
pub mod quality;
pub mod quotes;
pub mod receive;
pub mod reel_asset;
pub mod reel_table;
pub mod reel_trace;
pub mod reports;
pub mod reserve;
pub mod returns;
pub mod sales;
pub mod settings;
pub mod setup_wizard;
pub mod shipments;
pub mod skus;
pub mod stock_policy;
pub mod task_center;
pub mod transfers;
pub mod users;
