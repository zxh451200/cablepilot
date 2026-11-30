mod common;

use cablepilot_storage::PostgresDatabase;
use std::sync::Arc;

/// 无需数据库即可验证 PostgreSQL 财务锁与分配写入没有退回池外快照。
/// 运行时行为仍由下方带 CABLEPILOT_TEST_DATABASE_URL 的测试覆盖。
#[test]
fn postgres_finance_allocation_static_contract() {
    let postgres = include_str!("../src/postgres.rs");
    let lock = postgres
        .split_once("async fn find_finance_payment_for_update(")
        .unwrap()
        .1
        .split_once("async fn insert_payment(")
        .unwrap()
        .0;
    assert!(lock.contains("FOR UPDATE"));
    assert!(lock.contains("fetch_optional(&mut *self.tx)"));
    assert!(lock.contains("finance_payment_allocations"));

    let insert = postgres
        .split_once("async fn insert_payment(")
        .unwrap()
        .1
        .split_once("async fn mark_finance_payment_reversed(")
        .unwrap()
        .0;
    assert!(insert.contains("INSERT INTO finance_payments"));
    assert!(insert.contains("INSERT INTO finance_payment_allocations"));
    assert!(insert.contains("self.tx"), "表头和分配必须写入同一事务连接");
    assert!(
        insert.contains("payment.amount.value()"),
        "必须校验 Decimal 总额守恒"
    );
    assert!(
        insert.contains("< Decimal::ZERO"),
        "必须校验负向冲销总额守恒"
    );

    let sqlite = include_str!("../src/sqlite.rs");
    assert!(sqlite.contains("begin_with(\"BEGIN IMMEDIATE\")"));
    let migration = include_str!("../migrations/postgres/0018_finance_allocations_aging.sql");
    assert!(migration.contains("ALTER COLUMN finance_document_id DROP NOT NULL"));
    assert!(migration.contains("CREATE UNIQUE INDEX uq_finance_payment_reversal"));
    assert!(migration.contains("CHECK (amount <> 0)"));

    let snapshot = postgres
        .split_once("async fn list_finance_document_snapshots_as_of(")
        .unwrap()
        .1
        .split_once("async fn list_finance_payments(")
        .unwrap()
        .0;
    assert!(snapshot.contains("a.created_at < $1::timestamptz"));
    assert!(snapshot.contains("d.created_at < $2::timestamptz"));
    assert!(snapshot.contains("d.organization_id = $4"));
    assert!(snapshot.contains("d.voided_at"));

    let snapshot_mapping = postgres
        .split_once("impl FinanceDocumentSnapshotRow")
        .unwrap()
        .1
        .split_once("struct FinanceDocumentPrintStorageRow")
        .unwrap()
        .0;
    assert!(snapshot_mapping.contains("at >= snapshot_before"));
    assert!(snapshot_mapping.contains("FinanceStatus::Open"));

    let migration = include_str!("../migrations/postgres/0046_finance_voided_at.sql");
    assert!(migration.contains("voided_at TIMESTAMPTZ NULL"));
    assert!(migration.contains("Existing void rows keep NULL"));
}

/// 无需数据库即可验证 PostgreSQL 信用路径没有退回默认空锁/池外快照。
/// 运行时行为仍由下方带 CABLEPILOT_TEST_DATABASE_URL 的测试覆盖。
#[test]
fn postgres_sales_credit_transaction_static_contract() {
    let repository = include_str!("../../core/src/repository.rs");
    let lock_default = repository
        .split_once("async fn lock_partner_for_update(")
        .unwrap()
        .1
        .split_once("/// 新建用户账号")
        .unwrap()
        .0;
    let exposure_default = repository
        .split_once("async fn sales_credit_exposure(")
        .unwrap()
        .1
        .split_once("/// 新建用户账号")
        .unwrap()
        .0;
    assert!(
        lock_default.contains("update_partner"),
        "兼容客户锁不能为空"
    );
    assert!(
        exposure_default.contains("AppError::Storage"),
        "未实现的信用查询必须报错"
    );

    let postgres = include_str!("../src/postgres.rs");
    let lock_impl = postgres
        .split_once("async fn lock_partner_for_update(")
        .unwrap()
        .1
        .split_once("async fn sales_credit_exposure(")
        .unwrap()
        .0;
    assert!(lock_impl.contains("FOR UPDATE"));
    assert!(lock_impl.contains("fetch_optional(&mut *self.tx)"));
    assert!(!lock_impl.contains("update_partner"));

    let exposure_impl = postgres
        .split_once("async fn sales_credit_exposure(")
        .unwrap()
        .1
        .split_once("async fn insert_partner(")
        .unwrap()
        .0;
    assert_eq!(
        exposure_impl.matches("fetch_all(&mut *self.tx)").count(),
        2,
        "应收和订单查询都必须使用当前事务连接"
    );
    assert!(exposure_impl.contains("amount - settled_amount"));
    assert!(exposure_impl.contains("direction = 'receivable'"));
    assert!(exposure_impl.contains("status NOT IN ('settled', 'void')"));
    assert!(exposure_impl.contains("l.ordered_qty - l.delivered_qty"));
    assert!(exposure_impl.contains("o.id <> $3"));
    assert!(exposure_impl.contains("'partially_delivered'"));
    assert!(exposure_impl.contains("Money::rounded"));

    let sales = include_str!("../../core/src/services/sales.rs");
    let confirm_impl = sales
        .split_once("pub async fn confirm_order(")
        .unwrap()
        .1
        .split_once("/// 审批通过")
        .unwrap()
        .0;
    assert!(confirm_impl.contains("lock_partner_for_update"));
    assert!(confirm_impl.contains("sales_credit_exposure"));
    assert!(!confirm_impl.contains("self.db.list_finance_documents"));
    assert!(!confirm_impl.contains("self.db.list_sales_orders"));
    assert!(!confirm_impl.contains("snapshot_customer"));
}

#[test]
fn postgres_sku_lock_static_contract() {
    let postgres = include_str!("../src/postgres.rs");
    let lock_impl = postgres
        .split_once("async fn lock_sku_for_update(")
        .unwrap()
        .1
        .split_once("async fn update_sku(")
        .unwrap()
        .0;
    assert!(lock_impl.contains("FOR UPDATE"));
    assert!(lock_impl.contains("fetch_optional(&mut *self.tx)"));
    assert!(
        !lock_impl.contains("ensure_active"),
        "维护锁必须能读取停用 SKU"
    );

    let update_impl = postgres
        .split_once("async fn update_sku(")
        .unwrap()
        .1
        .split_once("async fn get_warehouse(")
        .unwrap()
        .0;
    assert!(update_impl.contains("AND version = $9"));
    assert!(update_impl.contains("rows_affected() != 1"));
    assert!(!update_impl.contains("code ="));
    assert!(!update_impl.contains("base_unit_code ="));

    let sqlite = include_str!("../src/sqlite.rs");
    assert!(sqlite.contains("begin_with(\"BEGIN IMMEDIATE\")"));
}

#[test]
fn postgres_reel_transfer_freeze_static_contract() {
    let postgres = include_str!("../src/postgres.rs");
    let reel_lock = postgres
        .split_once("async fn lock_reel(")
        .unwrap()
        .1
        .split_once("async fn update_reel(")
        .unwrap()
        .0;
    assert!(reel_lock.contains("FOR UPDATE"));
    assert!(reel_lock.contains("fetch_optional(&mut *self.tx)"));

    let balance_lock = postgres
        .split_once("async fn lock_balance(")
        .unwrap()
        .1
        .split_once("async fn save_balance(")
        .unwrap()
        .0;
    assert!(balance_lock.contains("FOR UPDATE"));
    assert!(balance_lock.contains("fetch_optional(&mut *self.tx)"));

    let update = postgres
        .split_once("async fn update_reel(")
        .unwrap()
        .1
        .split_once("async fn lock_balance(")
        .unwrap()
        .0;
    assert!(update.contains("SET warehouse_id = $1"));
    assert!(update.contains("AND version = $12"));

    let sqlite = include_str!("../src/sqlite.rs");
    assert!(sqlite.contains("begin_with(\"BEGIN IMMEDIATE\")"));
}

#[test]
fn postgres_quality_inspection_lock_static_contract() {
    let postgres = include_str!("../src/postgres.rs");
    let quality_impl = postgres
        .split_once("async fn insert_quality_inspection(")
        .unwrap()
        .1
        .split_once("async fn append_reel_event(")
        .unwrap()
        .0;
    let inspection_lock = quality_impl
        .split_once("async fn find_quality_inspection_for_update(")
        .unwrap()
        .1
        .split_once("async fn list_quality_inspections_in_transaction(")
        .unwrap()
        .0;
    assert!(inspection_lock.contains("FOR UPDATE"));
    assert!(inspection_lock.contains("fetch_optional(&mut *self.tx)"));
    let list_lock = quality_impl
        .split_once("async fn list_quality_inspections_in_transaction(")
        .unwrap()
        .1
        .split_once("async fn transition_quality_inspection(")
        .unwrap()
        .0;
    assert!(list_lock.contains("FOR UPDATE"));
    assert!(list_lock.contains("fetch_all(&mut *self.tx)"));
    let transition = quality_impl
        .split_once("async fn transition_quality_inspection(")
        .unwrap()
        .1;
    assert!(transition.contains(
        "WHERE tenant_id = $7 AND organization_id = $8 AND id = $9 AND status = $10 AND version = $11"
    ));
    assert!(transition.contains("rows_affected() != 1"));

    let service = include_str!("../../core/src/services/quality.rs");
    let approval = service
        .split_once("pub async fn approve_inspection(")
        .unwrap()
        .1
        .split_once("pub async fn get_inspection(")
        .unwrap()
        .0;
    let reel_lock = approval.find("lock_reel(&mut tx").unwrap();
    let inspection_lock = approval
        .find("find_quality_inspection_for_update(")
        .unwrap();
    assert!(reel_lock < inspection_lock, "必须先锁盘号再锁质检记录");
    assert!(approval.contains("QualityInspectionStatus::PendingApproval"));

    let sqlite = include_str!("../src/sqlite.rs");
    assert!(sqlite.contains("begin_with(\"BEGIN IMMEDIATE\")"));
}

#[test]
fn postgres_identity_role_governance_static_contract() {
    let postgres = include_str!("../src/postgres.rs");
    let tenant_lock = postgres
        .split_once("async fn lock_identity_tenant(")
        .unwrap()
        .1
        .split_once("async fn lock_role(")
        .unwrap()
        .0;
    assert!(tenant_lock.contains("FOR UPDATE"));
    assert!(tenant_lock.contains("fetch_optional(&mut *self.tx)"));

    let role_lock = postgres
        .split_once("async fn lock_role(")
        .unwrap()
        .1
        .split_once("async fn role_code_exists(")
        .unwrap()
        .0;
    assert!(role_lock.contains("FOR UPDATE"));
    assert!(role_lock.contains("fetch_optional(&mut *self.tx)"));
    assert!(postgres.contains("s.authz_version = tu.authz_version"));

    let sqlite = include_str!("../src/sqlite.rs");
    let identity_begin = sqlite
        .split_once("impl IdentityStore for SqliteDatabase")
        .unwrap()
        .1
        .split_once("async fn list_managed_users(")
        .unwrap()
        .0;
    assert!(identity_begin.contains("begin_with(\"BEGIN IMMEDIATE\")"));
}

#[test]
fn postgres_attachment_repository_static_contract() {
    let postgres = include_str!("../src/postgres.rs");
    let get = postgres
        .split_once("async fn get_attachment(")
        .unwrap()
        .1
        .split_once("async fn list_attachments(")
        .unwrap()
        .0;
    assert!(get.contains("tenant_id = $1 AND organization_id = $2 AND id = $3"));
    let source = postgres
        .split_once("async fn attachment_source_exists(")
        .unwrap()
        .1
        .split_once("async fn insert_attachment(")
        .unwrap()
        .0;
    for table in [
        "product_skus",
        "business_partners",
        "sales_quotes",
        "sales_orders",
        "goods_receipts",
        "sales_deliveries",
        "quality_inspections",
    ] {
        assert!(
            source.contains(table),
            "来源 {table} 必须使用真实业务表校验"
        );
    }
    assert!(!postgres.contains("async fn delete_attachment("));
    assert!(!postgres.contains("async fn update_attachment("));
    let migration = include_str!("../migrations/postgres/0017_attachments.sql");
    assert!(migration.contains("FOREIGN KEY (tenant_id, organization_id)"));
    assert!(migration.contains("BEFORE UPDATE OR DELETE ON attachments"));
    assert!(migration.contains("object_key          TEXT NOT NULL UNIQUE"));
}

/// 需要一个可用的 PostgreSQL。没有设置环境变量时跳过：
///
/// ```bash
/// export CABLEPILOT_TEST_DATABASE_URL=postgres://postgres:postgres@127.0.0.1/cablepilot_test
/// cargo test -p cablepilot-storage --test postgres
/// ```
#[tokio::test]
async fn storage_lifecycles_postgres() {
    let Ok(url) = std::env::var("CABLEPILOT_TEST_DATABASE_URL") else {
        eprintln!("跳过：未设置 CABLEPILOT_TEST_DATABASE_URL");
        return;
    };
    let db = Arc::new(PostgresDatabase::connect(&url).await.unwrap());
    common::partner_lifecycle(db.clone()).await;
    common::partner_edit_contract(db.clone()).await;
    common::sku_lifecycle_contract(db.clone()).await;
    common::reel_lifecycle(db.clone()).await;
    common::inventory_adjustment_lifecycle(db.clone()).await;
    common::reel_transfer_freeze_storage_contract(db.clone()).await;
    common::reel_transfer_freeze_concurrency_contract(db.clone()).await;
    common::quality_lifecycle_and_storage_contract(db.clone()).await;
    common::quality_concurrency_contract(db.clone()).await;
    common::transfer_lifecycle_and_receipt_contract(db.clone()).await;
    common::transfer_quantity_idempotency_and_difference_contract(db.clone()).await;
    common::transfer_freeze_reservation_and_isolation_contract(db.clone()).await;
    common::transfer_concurrent_receipt_contract(db.clone()).await;
    common::purchase_lifecycle(db.clone()).await;
    common::purchase_receipt_atomic_rollback(db.clone()).await;
    common::purchase_receipt_over_receipt(db.clone()).await;
    common::purchase_receipt_multi_reel_same_line(db.clone()).await;
    common::purchase_receipt_concurrent_posting(db.clone()).await;
    common::purchase_return_non_reel_contract(db.clone()).await;
    common::purchase_return_reel_cost_and_reservation_contract(db.clone()).await;
    common::purchase_return_stock_constraints_contract(db.clone()).await;
    common::purchase_return_rollback_and_concurrency_contract(db.clone()).await;
    common::fulfillment_lifecycle_contract(db.clone()).await;
    common::fulfillment_review_guard_contract(db.clone()).await;
    common::fulfillment_actor_and_version_guard_contract(db.clone()).await;
    common::fulfillment_concurrent_start_contract(db.clone()).await;
    common::finance_lifecycle(db.clone()).await;
    common::finance_idempotency_and_concurrency(db.clone()).await;
    common::finance_cross_document_allocation_and_reversal_contract(db.clone()).await;
    common::finance_cross_document_concurrency_contract(db.clone()).await;
    common::finance_aging_contract(db.clone()).await;
    common::finance_void_timing_aging_contract(db.clone()).await;
    common::finance_partner_allocation_boundary_contract(db.clone()).await;
    common::finance_reversal_concurrency_and_lock_order_contract(db.clone()).await;
    common::quote_lifecycle(db.clone()).await;
    common::credit_limit_check(db.clone()).await;
    common::sales_lifecycle(db.clone()).await;
    common::sales_delivery_validation(db.clone()).await;
    common::sales_delivery_approval_and_warehouse(db.clone()).await;
    common::sales_quantity_delivery_consistency(db.clone()).await;
    common::sales_delivery_concurrency_and_rounding(db.clone()).await;
    common::sales_return_lifecycle_contract(db.clone()).await;
    common::sales_return_non_reel_contract(db.clone()).await;
    common::sales_return_rounding_conservation_contract(db.clone()).await;
    common::sales_return_concurrency_contract(db.clone()).await;
    common::sales_return_full_rollback_contract(db).await;
}

#[tokio::test]
async fn reel_asset_storage_contract_postgres() {
    let Ok(url) = std::env::var("CABLEPILOT_TEST_DATABASE_URL") else {
        eprintln!("跳过：未设置 CABLEPILOT_TEST_DATABASE_URL");
        return;
    };
    let db = Arc::new(PostgresDatabase::connect(&url).await.unwrap());
    common::reel_asset_storage_contract(db).await;
}

#[tokio::test]
async fn reel_event_location_scope_contract_postgres() {
    let Ok(url) = std::env::var("CABLEPILOT_TEST_DATABASE_URL") else {
        eprintln!("跳过：未设置 CABLEPILOT_TEST_DATABASE_URL");
        return;
    };
    let db = Arc::new(PostgresDatabase::connect(&url).await.unwrap());
    common::reel_event_location_scope_contract(db).await;
}

#[tokio::test]
async fn warehouse_zone_storage_contract_postgres() {
    let Ok(url) = std::env::var("CABLEPILOT_TEST_DATABASE_URL") else {
        eprintln!("跳过：未设置 CABLEPILOT_TEST_DATABASE_URL");
        return;
    };
    let db = Arc::new(PostgresDatabase::connect(&url).await.unwrap());
    common::warehouse_zone_storage_contract(db).await;
}

#[tokio::test]
async fn print_jobs_read_isolation_and_filters_contract_postgres() {
    let Ok(url) = std::env::var("CABLEPILOT_TEST_DATABASE_URL") else {
        eprintln!("跳过：未设置 CABLEPILOT_TEST_DATABASE_URL");
        return;
    };
    let db = Arc::new(PostgresDatabase::connect(&url).await.unwrap());
    common::print_jobs_read_isolation_and_filters_contract(db).await;
}

#[tokio::test]
async fn print_jobs_cas_snapshot_and_rollback_contract_postgres() {
    let Ok(url) = std::env::var("CABLEPILOT_TEST_DATABASE_URL") else {
        eprintln!("跳过：未设置 CABLEPILOT_TEST_DATABASE_URL");
        return;
    };
    let db = Arc::new(PostgresDatabase::connect(&url).await.unwrap());
    common::print_jobs_cas_snapshot_and_rollback_contract(db).await;
}

#[tokio::test]
async fn attachment_lifecycle_contract_postgres() {
    let Ok(url) = std::env::var("CABLEPILOT_TEST_DATABASE_URL") else {
        eprintln!("跳过：未设置 CABLEPILOT_TEST_DATABASE_URL");
        return;
    };
    let db = Arc::new(PostgresDatabase::connect(&url).await.unwrap());
    common::attachment_lifecycle_contract(db).await;
}

#[tokio::test]
async fn import_lifecycle_contract_postgres() {
    let Ok(url) = std::env::var("CABLEPILOT_TEST_DATABASE_URL") else {
        eprintln!("跳过：未设置 CABLEPILOT_TEST_DATABASE_URL，未执行 PostgreSQL 导入契约验证");
        return;
    };
    let db = Arc::new(PostgresDatabase::connect(&url).await.unwrap());
    common::import_lifecycle_contract(db).await;
}

#[tokio::test]
async fn identity_role_governance_contract_postgres() {
    let Ok(url) = std::env::var("CABLEPILOT_TEST_DATABASE_URL") else {
        eprintln!("跳过：未设置 CABLEPILOT_TEST_DATABASE_URL，未执行 PostgreSQL 身份角色契约验证");
        return;
    };
    let db = Arc::new(PostgresDatabase::connect(&url).await.unwrap());
    common::identity_role_governance_contract(db).await;
}

#[tokio::test]
async fn stock_reservation_storage_contract_postgres() {
    let Ok(url) = std::env::var("CABLEPILOT_TEST_DATABASE_URL") else {
        eprintln!("跳过：未设置 CABLEPILOT_TEST_DATABASE_URL");
        return;
    };
    let db = Arc::new(PostgresDatabase::connect(&url).await.unwrap());
    common::stock_reservation_storage_contract(db).await;
}
