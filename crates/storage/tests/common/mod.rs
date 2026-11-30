//! 两种数据库共用的业务场景测试。SQLite 和 PostgreSQL 必须得到完全相同的结果。

mod attachment;
mod finance;
mod fulfillment;
mod identity;
mod import;
#[allow(dead_code)]
mod location;
mod print;
mod purchase;
mod purchase_return;
mod quality;
mod quote;
mod reel_asset;
mod reel_storage;
mod reservation;
mod sales;
mod sales_return;
mod sku;
mod transfer;
pub use attachment::attachment_lifecycle_contract;
pub use finance::{
    finance_aging_contract, finance_cross_document_allocation_and_reversal_contract,
    finance_cross_document_concurrency_contract, finance_idempotency_and_concurrency,
    finance_lifecycle, finance_partner_allocation_boundary_contract,
    finance_reversal_concurrency_and_lock_order_contract, finance_void_timing_aging_contract,
};
pub use fulfillment::{
    fulfillment_actor_and_version_guard_contract, fulfillment_concurrent_start_contract,
    fulfillment_lifecycle_contract, fulfillment_review_guard_contract,
};
pub use identity::identity_role_governance_contract;
pub use import::import_lifecycle_contract;
#[allow(unused_imports)]
pub use location::{
    reel_event_location_scope_contract, sqlite_location_storage_contract,
    warehouse_zone_storage_contract,
};
pub use print::{
    print_jobs_cas_snapshot_and_rollback_contract, print_jobs_read_isolation_and_filters_contract,
};
pub use purchase::{
    purchase_lifecycle, purchase_receipt_atomic_rollback, purchase_receipt_concurrent_posting,
    purchase_receipt_multi_reel_same_line, purchase_receipt_over_receipt,
};
pub use purchase_return::{
    purchase_return_non_reel_contract, purchase_return_reel_cost_and_reservation_contract,
    purchase_return_rollback_and_concurrency_contract, purchase_return_stock_constraints_contract,
};
pub use quality::{quality_concurrency_contract, quality_lifecycle_and_storage_contract};
pub use quote::quote_lifecycle;
pub use reel_asset::reel_asset_storage_contract;
pub use reel_storage::{
    reel_transfer_freeze_concurrency_contract, reel_transfer_freeze_storage_contract,
};
pub use reservation::stock_reservation_storage_contract;
pub use sales::{
    credit_limit_check, sales_delivery_approval_and_warehouse,
    sales_delivery_concurrency_and_rounding, sales_delivery_validation, sales_lifecycle,
    sales_quantity_delivery_consistency,
};
pub use sales_return::{
    sales_return_concurrency_contract, sales_return_full_rollback_contract,
    sales_return_lifecycle_contract, sales_return_non_reel_contract,
    sales_return_rounding_conservation_contract,
};
pub use sku::sku_lifecycle_contract;
pub use transfer::{
    transfer_concurrent_receipt_contract, transfer_freeze_reservation_and_isolation_contract,
    transfer_lifecycle_and_receipt_contract, transfer_quantity_idempotency_and_difference_contract,
};

/// 收货行的便捷构造（采购 / 销售场景共用）。
pub(crate) fn receipt_line_helper(
    po_line_id: uuid::Uuid,
    sku_id: uuid::Uuid,
    reel_code: &str,
    length: &str,
    cost: &str,
) -> cablepilot_core::domain::purchase::NewGoodsReceiptLine {
    cablepilot_core::domain::purchase::NewGoodsReceiptLine {
        purchase_order_line_id: Some(po_line_id),
        sku_id,
        reel_code: reel_code.into(),
        lot_code: None,
        received_length: d(length),
        cost_value: d(cost),
        quality_status: cablepilot_core::domain::reel::QualityStatus::Released,
    }
}

use cablepilot_core::domain::reel::{QualityStatus, ReelStatus};
use cablepilot_core::repository::Database;
use cablepilot_core::services::inventory::{
    AdjustReelCommand, CutReelCommand, IssueWholeReelCommand, ReceiveReelCommand,
    ReleaseReservationCommand, ReserveReelCommand,
};
use cablepilot_core::services::{InventoryService, SetupService};
use cablepilot_core::AppError;
use rust_decimal::Decimal;
use std::str::FromStr;

use std::sync::Arc;
use uuid::Uuid;

pub(crate) fn d(s: &str) -> Decimal {
    Decimal::from_str(s).unwrap()
}

/// 业务伙伴场景：创建、重码冲突、冻结/解冻（乐观锁）、联系人增删。
pub async fn partner_lifecycle(db: Arc<dyn Database>) {
    use cablepilot_core::domain::partner::PartnerType;
    use cablepilot_core::services::PartnerService;

    let setup = SetupService::new(db.clone());
    let partners = PartnerService::new(db.clone());
    let company = setup.create_company("伙伴测试公司").await.unwrap();

    // 1. 新建客户。
    let customer = partners
        .create_partner(
            company.tenant_id,
            "CUST-001",
            PartnerType::Customer,
            "某建筑工程有限公司",
            "某建筑",
            None,
            Some("13800000000".into()),
            None,
            30,
            Decimal::from_str("500000").unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(customer.display_name, "某建筑");
    assert_eq!(
        customer.credit_limit.value(),
        Decimal::from_str("500000").unwrap()
    );

    // 2. 编码重复：Conflict。
    let dup = partners
        .create_partner(
            company.tenant_id,
            "CUST-001",
            PartnerType::Customer,
            "重复公司",
            "重复",
            None,
            None,
            None,
            0,
            Decimal::ZERO,
        )
        .await;
    assert!(matches!(dup, Err(AppError::Conflict(_))), "{dup:?}");

    // 3. 按类型筛选：供应商列表里没有这个客户。
    let suppliers = partners
        .list_partners(company.tenant_id, Some(PartnerType::Supplier))
        .await
        .unwrap();
    assert!(suppliers.is_empty());
    let customers = partners
        .list_partners(company.tenant_id, Some(PartnerType::Customer))
        .await
        .unwrap();
    assert_eq!(customers.len(), 1);

    // 4. 冻结（版本检查）→ 冻结后再用旧版本提交 → Conflict。
    let blocked = partners
        .set_partner_status(company.tenant_id, customer.id, true, customer.version)
        .await
        .unwrap();
    assert_eq!(blocked.status.as_code(), "blocked");
    let stale = partners
        .set_partner_status(company.tenant_id, customer.id, false, customer.version)
        .await;
    assert!(matches!(stale, Err(AppError::Conflict(_))), "{stale:?}");

    // 5. 联系人增删。
    let contact = partners
        .add_contact(
            company.tenant_id,
            customer.id,
            "王工",
            Some("13900000000".into()),
            None,
            Some("采购经理".into()),
            true,
        )
        .await
        .unwrap();
    assert!(contact.is_primary);
    assert!(
        partners
            .add_contact(company.tenant_id, customer.id, "", None, None, None, false)
            .await
            .is_err(),
        "空姓名必须拒绝"
    );
    partners
        .remove_contact_for_partner(company.tenant_id, customer.id, contact.id)
        .await
        .unwrap();
    assert!(partners
        .list_contacts(company.tenant_id, customer.id)
        .await
        .unwrap()
        .is_empty());
}

/// 伙伴资料编辑与归属校验：两种数据库必须遵守同一契约。
pub async fn partner_edit_contract(db: Arc<dyn Database>) {
    use cablepilot_core::domain::master::Company;
    use cablepilot_core::domain::partner::{PartnerStatus, PartnerType, UpdatePartnerCommand};
    use cablepilot_core::domain::quote::NewQuoteLine;
    use cablepilot_core::services::{PartnerService, QuoteService, SalesService};

    let setup = SetupService::new(db.clone());
    let partners = PartnerService::new(db.clone());
    let company = setup.create_company("伙伴编辑测试公司").await.unwrap();
    let customer = partners
        .create_partner(
            company.tenant_id,
            "CUST-EDIT",
            PartnerType::Customer,
            "编辑前工商全称",
            "编辑前简称",
            Some("TAX-KEEP".into()),
            Some("13800000000".into()),
            Some("before@example.com".into()),
            30,
            d("500000"),
        )
        .await
        .unwrap();

    let actor = Uuid::now_v7();
    let command = UpdatePartnerCommand {
        tenant_id: company.tenant_id,
        partner_id: customer.id,
        legal_name: "编辑后工商全称".into(),
        display_name: "编辑后简称".into(),
        phone: Some("13900000000".into()),
        email: Some("after@example.com".into()),
        payment_term_days: 45,
        credit_limit: d("750000.25"),
        expected_version: customer.version,
        actor_user_id: Some(actor),
        reason: "更正客户资料".into(),
    };
    let updated = partners.update_partner(command.clone()).await.unwrap();
    assert_eq!(updated.version, customer.version + 1);
    assert_eq!(updated.legal_name, command.legal_name);
    assert_eq!(updated.display_name, command.display_name);
    assert_eq!(updated.phone, command.phone);
    assert_eq!(updated.email, command.email);
    assert_eq!(updated.payment_term_days, 45);
    assert_eq!(updated.credit_limit.value(), d("750000.25"));
    assert_eq!(updated.id, customer.id);
    assert_eq!(updated.tenant_id, customer.tenant_id);
    assert_eq!(updated.partner_type, customer.partner_type);
    assert_eq!(updated.partner_code, customer.partner_code);
    assert_eq!(updated.status, PartnerStatus::Active);
    assert_eq!(updated.tax_identifier, customer.tax_identifier);
    assert_eq!(
        partners
            .get_partner(company.tenant_id, customer.id)
            .await
            .unwrap(),
        updated
    );

    // 同一编辑命令重放必须命中旧版本冲突，且不得重复写审计。
    let replay = partners.update_partner(command.clone()).await;
    assert!(matches!(replay, Err(AppError::Conflict(_))), "{replay:?}");
    let audits = db
        .list_partner_audit_events(company.tenant_id, customer.id)
        .await
        .unwrap();
    let edit_audits: Vec<_> = audits
        .iter()
        .filter(|event| event.action == "partner.updated")
        .collect();
    assert_eq!(edit_audits.len(), 1);
    let audit = edit_audits[0];
    assert_eq!(audit.actor_user_id, Some(actor));
    assert_eq!(audit.detail["actor_user_id"], actor.to_string());
    assert_eq!(audit.target_type, "business_partner");
    assert_eq!(audit.target_id, customer.id);
    assert_eq!(audit.detail["reason"], "更正客户资料");
    assert_eq!(audit.detail["before"]["legal_name"], customer.legal_name);
    assert_eq!(audit.detail["after"]["legal_name"], updated.legal_name);
    assert_eq!(audit.detail["before"]["version"], customer.version);
    assert_eq!(audit.detail["after"]["version"], updated.version);

    // 已存在的另一租户也不能通过 ID 读取或修改当前租户伙伴。
    let other_company = Company {
        tenant_id: Uuid::now_v7(),
        organization_id: Uuid::now_v7(),
        name: "另一租户".into(),
    };
    let mut tx = db.begin().await.unwrap();
    tx.insert_company(&other_company).await.unwrap();
    tx.commit().await.unwrap();
    assert!(matches!(
        partners
            .get_partner(other_company.tenant_id, customer.id)
            .await,
        Err(AppError::NotFound(_))
    ));
    let mut cross_tenant = command.clone();
    cross_tenant.tenant_id = other_company.tenant_id;
    cross_tenant.expected_version = updated.version;
    assert!(matches!(
        partners.update_partner(cross_tenant).await,
        Err(AppError::NotFound(_))
    ));
    assert_eq!(
        partners
            .get_partner(company.tenant_id, customer.id)
            .await
            .unwrap(),
        updated
    );

    // 联系人删除必须同时匹配 tenant + partner + contact。
    let other_partner = partners
        .create_partner(
            company.tenant_id,
            "CUST-OTHER",
            PartnerType::Customer,
            "另一客户",
            "另一客户",
            None,
            None,
            None,
            0,
            Decimal::ZERO,
        )
        .await
        .unwrap();
    let contact = partners
        .add_contact(
            company.tenant_id,
            customer.id,
            "归属测试联系人",
            None,
            None,
            None,
            false,
        )
        .await
        .unwrap();
    assert!(matches!(
        partners
            .remove_contact_for_partner(company.tenant_id, other_partner.id, contact.id)
            .await,
        Err(AppError::NotFound(_))
    ));
    assert!(matches!(
        partners
            .remove_contact_for_partner(other_company.tenant_id, customer.id, contact.id)
            .await,
        Err(AppError::NotFound(_))
    ));
    assert_eq!(
        partners
            .list_contacts(company.tenant_id, customer.id)
            .await
            .unwrap()
            .len(),
        1
    );
    partners
        .remove_contact_for_partner(company.tenant_id, customer.id, contact.id)
        .await
        .unwrap();
    assert!(matches!(
        partners
            .remove_contact_for_partner(company.tenant_id, customer.id, contact.id)
            .await,
        Err(AppError::NotFound(_))
    ));

    // 冻结客户不得创建报价；解冻后恢复。
    let warehouse = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
    let sku = setup
        .create_sku(
            company.tenant_id,
            "SKU-PARTNER-FREEZE",
            "冻结报价商品",
            false,
        )
        .await
        .unwrap();
    let blocked = partners
        .set_partner_status_with_actor(
            company.tenant_id,
            customer.id,
            true,
            updated.version,
            Some(actor),
            Some("风险冻结".into()),
        )
        .await
        .unwrap();
    assert_eq!(blocked.status, PartnerStatus::Blocked);
    let inventory = InventoryService::new(db.clone());
    let sales = SalesService::new(db.clone(), inventory);
    let quotes = QuoteService::new(db.clone(), sales);
    let quote_lines = vec![NewQuoteLine {
        sku_id: sku.id,
        quoted_qty: d("1"),
        unit_price: d("10"),
    }];
    let blocked_quote = quotes
        .create_quote(
            company.tenant_id,
            company.organization_id,
            customer.id,
            warehouse.id,
            quote_lines.clone(),
            None,
            None,
        )
        .await;
    assert!(
        matches!(blocked_quote, Err(AppError::Validation(_))),
        "{blocked_quote:?}"
    );
    assert!(quotes
        .list_quotes(company.tenant_id)
        .await
        .unwrap()
        .is_empty());
    partners
        .set_partner_status(company.tenant_id, customer.id, false, blocked.version)
        .await
        .unwrap();
    quotes
        .create_quote(
            company.tenant_id,
            company.organization_id,
            customer.id,
            warehouse.id,
            quote_lines,
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        quotes.list_quotes(company.tenant_id).await.unwrap().len(),
        1
    );
}

pub async fn inventory_adjustment_lifecycle(db: Arc<dyn Database>) {
    let setup = SetupService::new(db.clone());
    let inventory = InventoryService::new(db.clone());
    let company = setup.create_company("盘点测试公司").await.unwrap();
    let warehouse = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
    let sku = setup
        .create_sku(company.tenant_id, "ADJ-001", "盘点测试电缆", true)
        .await
        .unwrap();
    let receive = ReceiveReelCommand {
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        warehouse_id: warehouse.id,
        location_id: None,
        sku_id: sku.id,
        reel_code: "ADJ-REEL-001".into(),
        lot_code: None,
        length_m: d("100"),
        cost_value: d("1000"),
        quality_status: QualityStatus::Released,
        receipt_id: Uuid::now_v7(),
        line_no: 1,
        idempotency_key: Uuid::now_v7().to_string(),
        actor_user_id: None,
    };
    let reel_id = inventory.receive_reel(receive).await.unwrap().reel.id;
    let command = AdjustReelCommand {
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        reel_id,
        counted_length_m: d("95.5"),
        reason: "年终盘点".into(),
        adjustment_id: Uuid::now_v7(),
        idempotency_key: Uuid::now_v7().to_string(),
        actor_user_id: None,
    };
    let adjusted = inventory.adjust_reel(command.clone()).await.unwrap();
    assert_eq!(adjusted.delta, d("-4.5"));
    assert_eq!(adjusted.reel.remaining_cost_value.value(), d("955"));
    let replay = inventory.adjust_reel(command.clone()).await.unwrap();
    assert_eq!(replay.delta, adjusted.delta);
    assert_eq!(replay.reel.id, adjusted.reel.id);

    let mut invalid = command.clone();
    invalid.idempotency_key = Uuid::now_v7().to_string();
    invalid.reason = "  ".into();
    assert!(matches!(
        inventory.adjust_reel(invalid).await,
        Err(AppError::Validation(_))
    ));
    let mut invalid = command.clone();
    invalid.idempotency_key = Uuid::now_v7().to_string();
    invalid.counted_length_m = d("-1");
    assert!(inventory.adjust_reel(invalid).await.is_err());
    let mut invalid = command.clone();
    invalid.idempotency_key = Uuid::now_v7().to_string();
    invalid.counted_length_m = d("101");
    assert!(inventory.adjust_reel(invalid).await.is_err());
    let stored = db
        .get_reel(company.tenant_id, reel_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.remaining_length.value(), d("95.5"));
    assert_eq!(stored.remaining_cost_value.value(), d("955"));
    assert!(
        inventory
            .reconcile_reel(company.tenant_id, company.organization_id, reel_id)
            .await
            .unwrap()
            .consistent
    );

    let pending_receive = ReceiveReelCommand {
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        warehouse_id: warehouse.id,
        location_id: None,
        sku_id: sku.id,
        reel_code: "ADJ-REEL-002".into(),
        lot_code: None,
        length_m: d("20"),
        cost_value: d("200"),
        quality_status: QualityStatus::Pending,
        receipt_id: Uuid::now_v7(),
        line_no: 1,
        idempotency_key: Uuid::now_v7().to_string(),
        actor_user_id: None,
    };
    let pending_id = inventory
        .receive_reel(pending_receive)
        .await
        .unwrap()
        .reel
        .id;
    let empty = inventory
        .adjust_reel(AdjustReelCommand {
            tenant_id: company.tenant_id,
            organization_id: company.organization_id,
            reel_id: pending_id,
            counted_length_m: Decimal::ZERO,
            reason: "盘点确认空盘".into(),
            adjustment_id: Uuid::now_v7(),
            idempotency_key: Uuid::now_v7().to_string(),
            actor_user_id: None,
        })
        .await
        .unwrap();
    assert_eq!(empty.reel.status, ReelStatus::Empty);
    let found = inventory
        .adjust_reel(AdjustReelCommand {
            tenant_id: company.tenant_id,
            organization_id: company.organization_id,
            reel_id: pending_id,
            counted_length_m: d("5"),
            reason: "发现未登记余料".into(),
            adjustment_id: Uuid::now_v7(),
            idempotency_key: Uuid::now_v7().to_string(),
            actor_user_id: None,
        })
        .await
        .unwrap();
    assert_eq!(found.reel.status, ReelStatus::Quarantined);
    assert_eq!(found.reel.quality_status, QualityStatus::Pending);
    assert!(
        inventory
            .reconcile_reel(company.tenant_id, company.organization_id, pending_id)
            .await
            .unwrap()
            .consistent
    );
}

pub async fn reel_lifecycle(db: Arc<dyn Database>) {
    let setup = SetupService::new(db.clone());
    let inventory = InventoryService::new(db.clone());

    let company = setup.create_company("测试电缆有限公司").await.unwrap();
    let warehouse = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
    let sku = setup
        .create_sku(
            company.tenant_id,
            &format!("YJV-{}", Uuid::now_v7()),
            "YJV 3×120+1×70 0.6/1kV",
            true,
        )
        .await
        .unwrap();

    // 1. 入库一盘 300 m，成本 3000。
    let receive = ReceiveReelCommand {
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        warehouse_id: warehouse.id,
        location_id: None,
        sku_id: sku.id,
        reel_code: format!("R-{}", Uuid::now_v7()),
        lot_code: Some("LOT-2026-11".into()),
        length_m: d("300"),
        cost_value: d("3000"),
        quality_status: QualityStatus::Released,
        receipt_id: Uuid::now_v7(),
        line_no: 1,
        idempotency_key: Uuid::now_v7().to_string(),
        actor_user_id: None,
    };
    let received = inventory.receive_reel(receive.clone()).await.unwrap();
    let reel_id = received.reel.id;

    // 同一幂等键重复提交：返回同一结果，不会再入库一次。
    let replay = inventory.receive_reel(receive.clone()).await.unwrap();
    assert_eq!(replay.reel.id, reel_id);
    assert_eq!(
        inventory.list_reels(company.tenant_id).await.unwrap().len(),
        1
    );

    // 同一幂等键但内容不同：拒绝。
    let mut changed = receive.clone();
    changed.length_m = d("301");
    assert!(matches!(
        inventory.receive_reel(changed).await,
        Err(AppError::Conflict(_))
    ));

    // 2. 零切 120.2 m，损耗 0.3 m → 剩 179.5 m，转出成本 1205。
    let cut = CutReelCommand {
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        reel_id,
        planned_length_m: d("120"),
        actual_length_m: d("120.2"),
        loss_length_m: d("0.3"),
        tolerance_m: d("0.5"),
        issue_id: Uuid::now_v7(),
        idempotency_key: Uuid::now_v7().to_string(),
        actor_user_id: None,
    };
    let after_cut = inventory.cut_reel(cut.clone()).await.unwrap();
    assert_eq!(after_cut.reel.remaining_length.value(), d("179.5"));
    assert_eq!(after_cut.cost_out, d("1205"));

    // 3. 超长零切：失败，且事务整体回滚，盘号长度不变。
    let mut too_long = cut.clone();
    too_long.planned_length_m = d("180");
    too_long.actual_length_m = d("180");
    too_long.idempotency_key = Uuid::now_v7().to_string();
    assert!(matches!(
        inventory.cut_reel(too_long).await,
        Err(AppError::Domain(_))
    ));
    let reel = db
        .get_reel(company.tenant_id, reel_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reel.remaining_length.value(), d("179.5"));

    // 3.5 预留 100 米：可用长度缩到 79.5；预留的长度不能被切。
    let reserve = ReserveReelCommand {
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        reel_id,
        length_m: d("100"),
        order_id: Uuid::now_v7(),
        idempotency_key: Uuid::now_v7().to_string(),
        actor_user_id: None,
    };
    let reserved = inventory.reserve_reel(reserve.clone()).await.unwrap();
    assert_eq!(reserved.reserved_length_m, d("100"));
    assert_eq!(reserved.reel.reserved_length.value(), d("100"));
    assert_eq!(reserved.reel.available_length().value(), d("79.5"));

    // 同一幂等键重放：结果一致，不重复预留。
    let replay = inventory.reserve_reel(reserve.clone()).await.unwrap();
    assert_eq!(replay.reserved_length_m, d("100"));

    // 超出可用长度的预留：拒绝。
    let mut too_much = reserve.clone();
    too_much.length_m = d("80");
    too_much.idempotency_key = Uuid::now_v7().to_string();
    assert!(inventory.reserve_reel(too_much).await.is_err());

    // 预留的长度不能被切：切 90 米（可用只剩 79.5）必须失败，盘号不变。
    let mut cut_reserved = cut.clone();
    cut_reserved.planned_length_m = d("90");
    cut_reserved.actual_length_m = d("90");
    cut_reserved.loss_length_m = Decimal::ZERO;
    cut_reserved.idempotency_key = Uuid::now_v7().to_string();
    assert!(inventory.cut_reel(cut_reserved).await.is_err());
    let reel = db
        .get_reel(company.tenant_id, reel_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reel.remaining_length.value(), d("179.5"));

    // 预留不影响在库余额：对账依然一致（事件里预留的长度变化是 0）。
    let check = inventory
        .reconcile_reel(company.tenant_id, company.organization_id, reel_id)
        .await
        .unwrap();
    assert!(check.consistent, "{check:?}");

    // 取消预留 40 米：可用回到 119.5，剩下的 60 米仍被预留。
    let release = ReleaseReservationCommand {
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        reel_id,
        length_m: d("40"),
        order_id: Uuid::now_v7(),
        idempotency_key: Uuid::now_v7().to_string(),
        actor_user_id: None,
    };
    let released = inventory
        .release_reel_reservation(release.clone())
        .await
        .unwrap();
    assert_eq!(released.reel.reserved_length.value(), d("60"));
    assert_eq!(released.reel.available_length().value(), d("119.5"));

    // 取消超过已预留的长度：拒绝。
    let mut over_release = release.clone();
    over_release.length_m = d("70");
    over_release.idempotency_key = Uuid::now_v7().to_string();
    assert!(inventory
        .release_reel_reservation(over_release)
        .await
        .is_err());

    // 释放剩余 60 米，盘号回到完全可用（整盘出库不允许有预留）。
    let mut release_rest = release.clone();
    release_rest.length_m = d("60");
    release_rest.idempotency_key = Uuid::now_v7().to_string();
    let released_rest = inventory
        .release_reel_reservation(release_rest)
        .await
        .unwrap();
    assert!(released_rest.reel.reserved_length.value().is_zero());
    assert_eq!(released_rest.reel.available_length().value(), d("179.5"));

    // 4. 对账：盘号记录 = 事件重算 = 流水汇总 = 余额。
    let check = inventory
        .reconcile_reel(company.tenant_id, company.organization_id, reel_id)
        .await
        .unwrap();
    assert!(check.consistent, "{check:?}");

    // 5. 整盘出库剩余部分：盘号变为空盘，成本结清。
    let whole = IssueWholeReelCommand {
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        reel_id,
        issue_id: Uuid::now_v7(),
        idempotency_key: Uuid::now_v7().to_string(),
        actor_user_id: None,
    };
    let emptied = inventory.issue_whole_reel(whole).await.unwrap();
    assert_eq!(emptied.reel.status, ReelStatus::Empty);
    assert!(emptied.reel.remaining_cost_value.value().is_zero());
    assert_eq!(emptied.cost_out, d("1795"));

    let check = inventory
        .reconcile_reel(company.tenant_id, company.organization_id, reel_id)
        .await
        .unwrap();
    assert!(check.consistent, "{check:?}");
    // 入库、零切、预留、取消预留 ×2、整盘出库 = 6 个事件。
    assert_eq!(
        inventory
            .reel_history(company.tenant_id, reel_id)
            .await
            .unwrap()
            .len(),
        6
    );
}
