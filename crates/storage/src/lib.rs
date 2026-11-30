//! CablePilot 数据库实现。
//!
//! - [`SqliteDatabase`]：Solo 单机模式，数据文件在本机用户目录。
//! - [`PostgresDatabase`]：Business 模式，只在 CablePilot Server 内使用，桌面客户端不直连。
//! - [`FileSystemAttachmentStore`]：Solo 本地附件对象存储，只接受服务端生成的不可变对象键。
//!
//! 两个实现各自维护 SQL 和迁移（`migrations/sqlite`、`migrations/postgres`），业务规则只在 `cablepilot-core`。

mod ai_control;
mod invoice_postgres;
mod invoice_sqlite;
mod knowledge_postgres;
mod knowledge_sqlite;
mod object_store;
mod postgres;
mod reel_asset_postgres;
mod reel_asset_sqlite;
mod sqlite;

pub use ai_control::{PostgresAiUsageStore, SqliteAiUsageStore};
pub use knowledge_postgres::PostgresKnowledgeStore;
pub use knowledge_sqlite::SqliteKnowledgeStore;
pub use object_store::FileSystemAttachmentStore;
pub use postgres::PostgresDatabase;
pub use sqlite::SqliteDatabase;

use cablepilot_core::AppError;

/// 把 sqlx 错误转换成业务错误：唯一约束冲突 → Conflict，其余 → Storage。
pub(crate) fn db_err(e: sqlx::Error) -> AppError {
    if let sqlx::Error::Database(db) = &e {
        if db.is_unique_violation() {
            return AppError::Conflict(db.message().to_string());
        }
    }
    AppError::Storage(e.to_string())
}

/// 从数据库读出的值不符合业务规则，说明数据已损坏。
pub(crate) fn invalid_data(e: impl std::fmt::Display) -> AppError {
    AppError::Storage(format!("数据库中的数据不合法：{e}"))
}

/// 存储时间戳对应的日历日；打印 DTO 不暴露完整创建时间。
pub(crate) fn document_date(value: &str) -> Result<String, AppError> {
    let timestamp =
        time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339)
            .map_err(|e| invalid_data(e.to_string()))?;
    Ok(timestamp.date().to_string())
}

/// 内置角色的默认数据范围：(资源、范围类型、范围键)。
pub(crate) fn builtin_scope_defaults(
    role_code: &str,
) -> &'static [(&'static str, &'static str, &'static str)] {
    match role_code {
        "admin" | "manager" | "purchaser" | "finance" => &[("*", "tenant", "")],
        "sales" => &[
            ("sku", "tenant", ""),
            ("warehouse", "tenant", ""),
            ("reel", "tenant", ""),
            ("partner", "tenant", ""),
            ("sales_order", "tenant", ""),
            ("sales_quote", "tenant", ""),
            ("sales_delivery", "tenant", ""),
            ("sales_return", "tenant", ""),
            ("shipment", "tenant", ""),
            ("delivery_signoff", "tenant", ""),
            ("delivery_exception", "tenant", ""),
            ("quality_inspection", "tenant", ""),
            ("attachment", "tenant", ""),
        ],
        "warehouse" => &[
            ("sku", "tenant", ""),
            ("warehouse", "tenant", ""),
            ("reel", "tenant", ""),
            ("fulfillment_plan", "tenant", ""),
            ("fulfillment_delivery", "tenant", ""),
            ("fulfillment_task", "tenant", ""),
            ("goods_receipt", "tenant", ""),
            ("transfer_order", "tenant", ""),
            ("stock_count", "tenant", ""),
            ("sales_delivery", "tenant", ""),
            ("shipment", "tenant", ""),
            ("delivery_signoff", "tenant", ""),
            ("delivery_exception", "tenant", ""),
            ("quality_inspection", "tenant", ""),
            ("attachment", "tenant", ""),
        ],
        _ => &[],
    }
}

/// 内置角色的默认敏感字段权限；自定义角色和 warehouse 默认拒绝。
pub(crate) fn builtin_field_defaults(role_code: &str) -> &'static [&'static str] {
    match role_code {
        "admin" | "manager" | "finance" => &["*"],
        "sales" => &[
            "sales_margin",
            "sales.unit_price",
            "partner.tax_identifier",
            "partner.phone",
            "partner.email",
            "partner.credit_limit",
        ],
        "purchaser" => &[
            "purchase_price",
            "partner.tax_identifier",
            "partner.phone",
            "partner.email",
        ],
        _ => &[],
    }
}

#[cfg(test)]
mod tests {
    use super::builtin_scope_defaults;

    #[test]
    fn warehouse_default_scopes_cover_first_release_print_sources() {
        let scopes = builtin_scope_defaults("warehouse");
        for resource in [
            "reel",
            "goods_receipt",
            "sales_delivery",
            "transfer_order",
            "stock_count",
        ] {
            assert!(
                scopes.contains(&(resource, "tenant", "")),
                "warehouse role is missing {resource} scope"
            );
        }
    }

    #[test]
    fn custom_roles_do_not_inherit_builtin_scopes() {
        assert!(builtin_scope_defaults("custom").is_empty());
    }
}
