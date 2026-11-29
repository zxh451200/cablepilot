//! 销售场景：建单 → 确认（含信用额度检查）→ 零切/整盘交付 → 应收形成 → 状态推进。

use super::{d, AppError, Database};
use cablepilot_core::domain::ids::{new_id, DocumentId, ReelId, TenantId};
use cablepilot_core::domain::inventory::{BalanceKey, InventoryBalance};
use cablepilot_core::domain::master::Warehouse;
use cablepilot_core::domain::partner::PartnerType;
use cablepilot_core::domain::purchase::NewPurchaseOrderLine;
use cablepilot_core::domain::reel::QualityStatus;
use cablepilot_core::domain::sales::{
    ApprovalStatus, DeliveryMode, NewSalesOrderLine, SalesOrder, SalesOrderStatus,
};
use cablepilot_core::services::{
    InventoryService, PartnerService, PurchaseService, SalesService, SetupService,
};
use std::sync::Arc;

pub async fn sales_lifecycle(db: Arc<dyn Database>) {
    let setup = SetupService::new(db.clone());
    let inventory = InventoryService::new(db.clone());
    let purchase = PurchaseService::new(db.clone(), inventory.clone());
    let sales = SalesService::new(db.clone(), inventory.clone());
    let partners = PartnerService::new(db.clone());
    let company = setup.create_company("销售测试公司").await.unwrap();
    let warehouse = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
    let sku = setup
        .create_sku(company.tenant_id, "YJV-SO", "YJV 3×120+1×70 0.6/1kV", true)
        .await
        .unwrap();
    let customer = partners
        .create_partner(
            company.tenant_id,
            "CUST-SO",
            PartnerType::Customer,
            "某建筑公司",
            "某建筑",
            None,
            None,
            None,
            7,
            d("0"),
        )
        .await
        .unwrap();

    // 1. 先入库两盘（300m + 300m），销售订单 450 米。
    let (order_po, po_lines) = purchase
        .create_order(
            company.tenant_id,
            company.organization_id,
            {
                let supplier = partners
                    .create_partner(
                        company.tenant_id,
                        "SUPP-SO",
                        PartnerType::Supplier,
                        "某电缆厂",
                        "某厂",
                        None,
                        None,
                        None,
                        0,
                        d("0"),
                    )
                    .await
                    .unwrap();
                supplier.id
            },
            warehouse.id,
            vec![NewPurchaseOrderLine {
                sku_id: sku.id,
                reel_count: 2,
                expected_length: d("300"),
                unit_cost: d("3600"),
            }],
            None,
        )
        .await
        .unwrap();
    purchase
        .confirm_order(company.tenant_id, order_po.id, order_po.version)
        .await
        .unwrap();
    let (receipt, _) = purchase
        .create_receipt(
            company.tenant_id,
            company.organization_id,
            Some(order_po.id),
            warehouse.id,
            vec![
                super::receipt_line_helper(po_lines[0].id, sku.id, "R-SO-001", "300", "3600"),
                super::receipt_line_helper(po_lines[0].id, sku.id, "R-SO-002", "300", "3600"),
            ],
            None,
        )
        .await
        .unwrap();
    purchase
        .post_receipt(company.tenant_id, receipt.id, "so-post-1")
        .await
        .unwrap();
    let reels = inventory.list_reels(company.tenant_id).await.unwrap();
    assert_eq!(reels.len(), 2);

    // 2. 建销售订单：150 米（零切）+ 300 米（整盘）。
    let (order, lines) = sales
        .create_order(
            company.tenant_id,
            company.organization_id,
            customer.id,
            warehouse.id,
            vec![NewSalesOrderLine {
                sku_id: sku.id,
                ordered_qty: d("150"),
                unit_price: d("18"),
            }],
            None,
        )
        .await
        .unwrap();
    assert!(order.document_no.starts_with("SO-"));
    assert_eq!(order.approval_status, ApprovalStatus::NotRequired);

    // 3. 草稿不能交付；确认后交付。
    let draft = sales
        .deliver_line(
            company.tenant_id,
            order.id,
            lines[0].id,
            DeliveryMode::Cut {
                reel_id: reels[0].id,
                planned: d("150"),
                actual: d("150"),
                loss: d("0.3"),
                tolerance: d("0.5"),
            },
            "so-d-0",
        )
        .await;
    assert!(draft.is_err(), "草稿订单不能交付");
    sales
        .confirm_order(company.tenant_id, order.id, order.version)
        .await
        .unwrap();

    let (delivered, amount) = sales
        .deliver_line(
            company.tenant_id,
            order.id,
            lines[0].id,
            DeliveryMode::Cut {
                reel_id: reels[0].id,
                planned: d("150"),
                actual: d("150"),
                loss: d("0.3"),
                tolerance: d("0.5"),
            },
            "so-d-1",
        )
        .await
        .unwrap();
    assert_eq!(delivered, d("150"));
    assert_eq!(amount, d("2700")); // 150 × 18
    let (order_after, lines_after) = sales
        .list_orders(company.tenant_id)
        .await
        .unwrap()
        .into_iter()
        .find(|(o, _)| o.id == order.id)
        .unwrap();
    assert_eq!(
        order_after.status,
        SalesOrderStatus::Delivered,
        "一次性交付全部即 Delivered"
    );
    assert_eq!(order_after.approval_status, ApprovalStatus::NotRequired);
    assert_eq!(lines_after[0].delivered_qty.value(), d("150"));

    // 4. 重复交付：行已交付完毕。
    let again = sales
        .deliver_line(
            company.tenant_id,
            order.id,
            lines[0].id,
            DeliveryMode::Cut {
                reel_id: reels[1].id,
                planned: d("10"),
                actual: d("10"),
                loss: d("0"),
                tolerance: d("0.5"),
            },
            "so-d-2",
        )
        .await;
    assert!(again.is_err(), "已交付完毕的行不能再次交付");

    // 5. 应收形成：一笔 2700。
    let documents = db.list_finance_documents(company.tenant_id).await.unwrap();
    let receivables: Vec<_> = documents
        .iter()
        .filter(|d| d.direction.as_code() == "receivable")
        .collect();
    assert_eq!(receivables.len(), 1);
    assert_eq!(receivables[0].amount.value(), d("2700"));
    assert!(receivables[0].due_date.is_some(), "按客户账期推算到期日");
}

async fn assert_delivery_not_posted(
    db: &Arc<dyn Database>,
    tenant_id: TenantId,
    organization_id: cablepilot_core::domain::ids::OrganizationId,
    warehouse_id: cablepilot_core::domain::ids::WarehouseId,
    order_id: DocumentId,
    line_id: DocumentId,
    reels: &[(ReelId, rust_decimal::Decimal)],
) {
    for &(reel_id, expected_length) in reels {
        let reel = db.get_reel(tenant_id, reel_id).await.unwrap().unwrap();
        assert_eq!(reel.remaining_length.value(), expected_length);
        assert_eq!(reel.version, 1, "非法交付不得更新盘号");
        assert_eq!(
            db.list_ledger_for_reel(tenant_id, reel_id)
                .await
                .unwrap()
                .len(),
            1,
            "非法交付不得写库存流水"
        );
        let key = BalanceKey {
            tenant_id,
            organization_id,
            warehouse_id,
            location_id: reel.location_id,
            sku_id: reel.sku_id,
            reel_id: Some(reel_id),
            lot_code: reel.lot_code.clone(),
            quality_status: QualityStatus::Released.as_code().into(),
        };
        assert_eq!(
            db.get_balance(&key).await.unwrap().unwrap().on_hand,
            expected_length
        );
    }
    let (order, lines) = db
        .list_sales_orders(tenant_id)
        .await
        .unwrap()
        .into_iter()
        .find(|(order, _)| order.id == order_id)
        .unwrap();
    assert_eq!(order.status, SalesOrderStatus::Confirmed);
    assert_eq!(
        lines
            .iter()
            .find(|line| line.id == line_id)
            .unwrap()
            .delivered_qty
            .value(),
        d("0")
    );
    assert!(
        db.list_finance_documents(tenant_id)
            .await
            .unwrap()
            .iter()
            .all(|document| document.direction.as_code() != "receivable"),
        "非法交付不得形成应收"
    );
}

pub async fn sales_delivery_validation(db: Arc<dyn Database>) {
    let setup = SetupService::new(db.clone());
    let inventory = InventoryService::new(db.clone());
    let sales = SalesService::new(db.clone(), inventory.clone());
    let partners = PartnerService::new(db.clone());
    let company = setup.create_company("销售交付校验公司").await.unwrap();
    let warehouse = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
    let sku = setup
        .create_sku(company.tenant_id, "SO-SKU-A", "订单商品", true)
        .await
        .unwrap();
    let other_sku = setup
        .create_sku(company.tenant_id, "SO-SKU-B", "其他商品", true)
        .await
        .unwrap();
    let customer = partners
        .create_partner(
            company.tenant_id,
            "CUST-SO-VALIDATION",
            PartnerType::Customer,
            "校验客户",
            "校验客户",
            None,
            None,
            None,
            0,
            d("0"),
        )
        .await
        .unwrap();

    // 同 SKU 的 120m 盘用于超量校验，100m 盘用于合法整盘交付；另备一盘其他 SKU。
    let mut received = Vec::new();
    for (sku_id, code, length) in [
        (sku.id, "SO-VALIDATION-LONG", "120"),
        (sku.id, "SO-VALIDATION-EXACT", "100"),
        (other_sku.id, "SO-VALIDATION-OTHER", "100"),
    ] {
        received.push(
            inventory
                .receive_reel(cablepilot_core::services::inventory::ReceiveReelCommand {
                    tenant_id: company.tenant_id,
                    organization_id: company.organization_id,
                    warehouse_id: warehouse.id,
                    location_id: None,
                    sku_id,
                    reel_code: code.into(),
                    lot_code: None,
                    length_m: d(length),
                    cost_value: d(length) * d("10"),
                    quality_status: QualityStatus::Released,
                    receipt_id: uuid::Uuid::now_v7(),
                    line_no: 1,
                    idempotency_key: format!("receive-{code}"),
                    actor_user_id: None,
                })
                .await
                .unwrap()
                .reel,
        );
    }
    let [long_reel, exact_reel, other_reel] = received.as_slice() else {
        unreachable!()
    };
    let unchanged = [
        (long_reel.id, d("120")),
        (exact_reel.id, d("100")),
        (other_reel.id, d("100")),
    ];

    let (order, lines) = sales
        .create_order(
            company.tenant_id,
            company.organization_id,
            customer.id,
            warehouse.id,
            vec![NewSalesOrderLine {
                sku_id: sku.id,
                ordered_qty: d("100"),
                unit_price: d("18"),
            }],
            None,
        )
        .await
        .unwrap();
    sales
        .confirm_order(company.tenant_id, order.id, order.version)
        .await
        .unwrap();

    let over_cut = sales
        .deliver_line(
            company.tenant_id,
            order.id,
            lines[0].id,
            DeliveryMode::Cut {
                reel_id: long_reel.id,
                planned: d("100"),
                actual: d("101"),
                loss: d("0"),
                tolerance: d("1"),
            },
            "so-validation-over-cut",
        )
        .await
        .unwrap_err();
    assert!(
        matches!(over_cut, AppError::Validation(ref message) if message.contains("剩余可出库数量")),
        "{over_cut:?}"
    );
    assert_delivery_not_posted(
        &db,
        company.tenant_id,
        company.organization_id,
        warehouse.id,
        order.id,
        lines[0].id,
        &unchanged,
    )
    .await;

    for (mode, key) in [
        (
            DeliveryMode::Cut {
                reel_id: other_reel.id,
                planned: d("10"),
                actual: d("10"),
                loss: d("0"),
                tolerance: d("0.5"),
            },
            "so-validation-wrong-sku-cut",
        ),
        (
            DeliveryMode::WholeReel {
                reel_id: other_reel.id,
            },
            "so-validation-wrong-sku-whole",
        ),
    ] {
        let error = sales
            .deliver_line(company.tenant_id, order.id, lines[0].id, mode, key)
            .await
            .unwrap_err();
        assert!(
            matches!(error, AppError::Validation(ref message) if message.contains("SKU") && message.contains("不一致")),
            "{error:?}"
        );
        assert_delivery_not_posted(
            &db,
            company.tenant_id,
            company.organization_id,
            warehouse.id,
            order.id,
            lines[0].id,
            &unchanged,
        )
        .await;
    }

    let over_whole = sales
        .deliver_line(
            company.tenant_id,
            order.id,
            lines[0].id,
            DeliveryMode::WholeReel {
                reel_id: long_reel.id,
            },
            "so-validation-over-whole",
        )
        .await
        .unwrap_err();
    assert!(
        matches!(over_whole, AppError::Validation(ref message) if message.contains("剩余可出库数量")),
        "{over_whole:?}"
    );
    assert_delivery_not_posted(
        &db,
        company.tenant_id,
        company.organization_id,
        warehouse.id,
        order.id,
        lines[0].id,
        &unchanged,
    )
    .await;

    // 合法整盘交付成功；同一幂等键重放不重复扣库存或形成应收。
    let legal = sales
        .deliver_line(
            company.tenant_id,
            order.id,
            lines[0].id,
            DeliveryMode::WholeReel {
                reel_id: exact_reel.id,
            },
            "so-validation-legal-whole",
        )
        .await
        .unwrap();
    assert_eq!(legal, (d("100"), d("1800")));
    let replay = sales
        .deliver_line(
            company.tenant_id,
            order.id,
            lines[0].id,
            DeliveryMode::WholeReel {
                reel_id: exact_reel.id,
            },
            "so-validation-legal-whole",
        )
        .await
        .unwrap();
    assert_eq!(replay, legal);
    let changed = sales
        .deliver_line(
            company.tenant_id,
            order.id,
            lines[0].id,
            DeliveryMode::WholeReel {
                reel_id: long_reel.id,
            },
            "so-validation-legal-whole",
        )
        .await;
    assert!(matches!(changed, Err(AppError::Conflict(_))), "{changed:?}");

    let (stored_order, stored_lines) = sales
        .list_orders(company.tenant_id)
        .await
        .unwrap()
        .into_iter()
        .find(|(stored, _)| stored.id == order.id)
        .unwrap();
    assert_eq!(stored_order.status, SalesOrderStatus::Delivered);
    assert_eq!(stored_lines[0].delivered_qty.value(), d("100"));
    let reel = db
        .get_reel(company.tenant_id, exact_reel.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reel.remaining_length.value(), d("0"));
    assert_eq!(reel.version, 2);
    assert_eq!(
        db.list_ledger_for_reel(company.tenant_id, exact_reel.id)
            .await
            .unwrap()
            .len(),
        2
    );
    let receivables: Vec<_> = db
        .list_finance_documents(company.tenant_id)
        .await
        .unwrap()
        .into_iter()
        .filter(|document| document.direction.as_code() == "receivable")
        .collect();
    assert_eq!(receivables.len(), 1);
    assert_eq!(receivables[0].amount.value(), d("1800"));

    // 已部分交付后，第二次交付必须按“订单量 - 累计已交付量”校验。
    let (partial_order, partial_lines) = sales
        .create_order(
            company.tenant_id,
            company.organization_id,
            customer.id,
            warehouse.id,
            vec![NewSalesOrderLine {
                sku_id: sku.id,
                ordered_qty: d("100"),
                unit_price: d("18"),
            }],
            None,
        )
        .await
        .unwrap();
    sales
        .confirm_order(company.tenant_id, partial_order.id, partial_order.version)
        .await
        .unwrap();
    let first = sales
        .deliver_line(
            company.tenant_id,
            partial_order.id,
            partial_lines[0].id,
            DeliveryMode::Cut {
                reel_id: long_reel.id,
                planned: d("60"),
                actual: d("60"),
                loss: d("0"),
                tolerance: d("0"),
            },
            "so-validation-partial-first",
        )
        .await
        .unwrap();
    assert_eq!(first, (d("60"), d("1080")));
    let over_remaining = sales
        .deliver_line(
            company.tenant_id,
            partial_order.id,
            partial_lines[0].id,
            DeliveryMode::Cut {
                reel_id: long_reel.id,
                planned: d("41"),
                actual: d("41"),
                loss: d("0"),
                tolerance: d("0"),
            },
            "so-validation-partial-over",
        )
        .await
        .unwrap_err();
    assert!(
        matches!(over_remaining, AppError::Validation(ref message) if message.contains("剩余可出库数量 40")),
        "{over_remaining:?}"
    );
    let reel = db
        .get_reel(company.tenant_id, long_reel.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reel.remaining_length.value(), d("60"));
    assert_eq!(reel.version, 2);
    assert_eq!(
        db.list_ledger_for_reel(company.tenant_id, long_reel.id)
            .await
            .unwrap()
            .len(),
        2
    );
    let (stored_partial, stored_partial_lines) = sales
        .list_orders(company.tenant_id)
        .await
        .unwrap()
        .into_iter()
        .find(|(stored, _)| stored.id == partial_order.id)
        .unwrap();
    assert_eq!(stored_partial.status, SalesOrderStatus::PartiallyDelivered);
    assert_eq!(stored_partial_lines[0].delivered_qty.value(), d("60"));
    assert_eq!(
        db.list_finance_documents(company.tenant_id)
            .await
            .unwrap()
            .iter()
            .filter(|document| document.direction.as_code() == "receivable")
            .count(),
        2
    );

    let second = sales
        .deliver_line(
            company.tenant_id,
            partial_order.id,
            partial_lines[0].id,
            DeliveryMode::Cut {
                reel_id: long_reel.id,
                planned: d("40"),
                actual: d("40"),
                loss: d("0"),
                tolerance: d("0"),
            },
            "so-validation-partial-second",
        )
        .await
        .unwrap();
    assert_eq!(second, (d("40"), d("720")));
    let (completed, completed_lines) = sales
        .list_orders(company.tenant_id)
        .await
        .unwrap()
        .into_iter()
        .find(|(stored, _)| stored.id == partial_order.id)
        .unwrap();
    assert_eq!(completed.status, SalesOrderStatus::Delivered);
    assert_eq!(completed_lines[0].delivered_qty.value(), d("100"));
    let reel = db
        .get_reel(company.tenant_id, long_reel.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reel.remaining_length.value(), d("20"));
    assert_eq!(reel.version, 3);
    assert_eq!(
        db.list_ledger_for_reel(company.tenant_id, long_reel.id)
            .await
            .unwrap()
            .len(),
        3
    );
    assert_eq!(
        db.list_finance_documents(company.tenant_id)
            .await
            .unwrap()
            .iter()
            .filter(|document| document.direction.as_code() == "receivable")
            .count(),
        3
    );
}

#[allow(clippy::too_many_arguments)]
async fn receive_test_reel(
    inventory: &InventoryService,
    tenant_id: TenantId,
    organization_id: cablepilot_core::domain::ids::OrganizationId,
    warehouse_id: cablepilot_core::domain::ids::WarehouseId,
    sku_id: cablepilot_core::domain::ids::SkuId,
    code: &str,
    length: &str,
    key: &str,
) -> cablepilot_core::domain::reel::CableReel {
    inventory
        .receive_reel(cablepilot_core::services::inventory::ReceiveReelCommand {
            tenant_id,
            organization_id,
            warehouse_id,
            location_id: None,
            sku_id,
            reel_code: code.into(),
            lot_code: None,
            length_m: d(length),
            cost_value: d(length) * d("10"),
            quality_status: QualityStatus::Released,
            receipt_id: new_id(),
            line_no: 1,
            idempotency_key: key.into(),
            actor_user_id: None,
        })
        .await
        .unwrap()
        .reel
}

pub async fn sales_delivery_approval_and_warehouse(db: Arc<dyn Database>) {
    let setup = SetupService::new(db.clone());
    let inventory = InventoryService::new(db.clone());
    let sales = SalesService::new(db.clone(), inventory.clone());
    let partners = PartnerService::new(db.clone());
    let company = setup.create_company("审批与仓库校验公司").await.unwrap();
    let warehouse = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
    let other_warehouse = Warehouse {
        id: new_id(),
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        code: "WH02".into(),
        name: "第二仓库".into(),
    };
    let mut tx = db.begin().await.unwrap();
    tx.insert_warehouse(&other_warehouse).await.unwrap();
    tx.commit().await.unwrap();
    let sku = setup
        .create_sku(company.tenant_id, "SO-GUARD-SKU", "校验商品", true)
        .await
        .unwrap();
    let customer = partners
        .create_partner(
            company.tenant_id,
            "CUST-GUARD",
            PartnerType::Customer,
            "校验客户",
            "校验客户",
            None,
            None,
            None,
            0,
            d("0"),
        )
        .await
        .unwrap();
    let reel = receive_test_reel(
        &inventory,
        company.tenant_id,
        company.organization_id,
        other_warehouse.id,
        sku.id,
        "SO-GUARD-REEL",
        "10",
        "receive-so-guard",
    )
    .await;

    // 仓库必须属于订单账套/组织；非法仓库建单直接失败。
    assert!(sales
        .create_order(
            company.tenant_id,
            company.organization_id,
            customer.id,
            new_id(),
            vec![NewSalesOrderLine {
                sku_id: sku.id,
                ordered_qty: d("10"),
                unit_price: d("1"),
            }],
            None,
        )
        .await
        .is_err());

    let (order, lines) = sales
        .create_order(
            company.tenant_id,
            company.organization_id,
            customer.id,
            warehouse.id,
            vec![NewSalesOrderLine {
                sku_id: sku.id,
                ordered_qty: d("10"),
                unit_price: d("1"),
            }],
            None,
        )
        .await
        .unwrap();
    sales
        .confirm_order(company.tenant_id, order.id, order.version)
        .await
        .unwrap();

    // 即使 SKU 和数量正确，也不能从订单指定仓库以外扣库存。
    for (mode, key) in [
        (
            DeliveryMode::Cut {
                reel_id: reel.id,
                planned: d("5"),
                actual: d("5"),
                loss: d("0"),
                tolerance: d("0"),
            },
            "so-guard-wrong-warehouse-cut",
        ),
        (
            DeliveryMode::WholeReel { reel_id: reel.id },
            "so-guard-wrong-warehouse-whole",
        ),
    ] {
        let error = sales
            .deliver_line(company.tenant_id, order.id, lines[0].id, mode, key)
            .await
            .unwrap_err();
        assert!(
            matches!(error, AppError::Validation(ref message) if message.contains("仓库") && message.contains("不一致")),
            "{error:?}"
        );
    }
    let unchanged = db
        .get_reel(company.tenant_id, reel.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(unchanged.remaining_length.value(), d("10"));
    assert_eq!(unchanged.version, 1);
    assert_eq!(
        db.list_ledger_for_reel(company.tenant_id, reel.id)
            .await
            .unwrap()
            .len(),
        1
    );

    // 模拟历史脏数据：状态已确认但审批仍待处理/已拒绝，交付必须拒绝且库存与数量不变。
    let mut guarded_order_ids = vec![order.id];
    for approval in [ApprovalStatus::Pending, ApprovalStatus::Rejected] {
        let (dirty_order, dirty_lines) = sales
            .create_order(
                company.tenant_id,
                company.organization_id,
                customer.id,
                other_warehouse.id,
                vec![NewSalesOrderLine {
                    sku_id: sku.id,
                    ordered_qty: d("10"),
                    unit_price: d("1"),
                }],
                None,
            )
            .await
            .unwrap();
        let version = dirty_order.version;
        guarded_order_ids.push(dirty_order.id);
        let mut tx = db.begin().await.unwrap();
        tx.update_sales_order_status(
            &SalesOrder {
                status: SalesOrderStatus::Confirmed,
                approval_status: approval,
                ..dirty_order
            },
            version,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        let error = sales
            .deliver_line(
                company.tenant_id,
                dirty_order.id,
                dirty_lines[0].id,
                DeliveryMode::WholeReel { reel_id: reel.id },
                &format!("so-guard-approval-{}", approval.as_code()),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(error, AppError::Domain(_)),
            "审批未通过必须阻止交付：{error:?}"
        );
        let (stored, stored_lines) = sales
            .list_orders(company.tenant_id)
            .await
            .unwrap()
            .into_iter()
            .find(|(stored, _)| stored.id == dirty_order.id)
            .unwrap();
        assert_eq!(stored.status, SalesOrderStatus::Confirmed);
        assert_eq!(stored_lines[0].delivered_qty.value(), d("0"));
    }
    assert!(db
        .list_finance_documents(company.tenant_id)
        .await
        .unwrap()
        .iter()
        .filter(|document| guarded_order_ids.contains(&document.source_document_id))
        .all(|document| document.direction.as_code() != "receivable"));
}

pub async fn sales_quantity_delivery_consistency(db: Arc<dyn Database>) {
    let setup = SetupService::new(db.clone());
    let inventory = InventoryService::new(db.clone());
    let sales = SalesService::new(db.clone(), inventory.clone());
    let partners = PartnerService::new(db.clone());
    let company = setup.create_company("数量出库校验公司").await.unwrap();
    let warehouse = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
    let sku = setup
        .create_sku(company.tenant_id, "SO-QTY-SKU", "非盘号商品", false)
        .await
        .unwrap();
    let customer = partners
        .create_partner(
            company.tenant_id,
            "CUST-QTY",
            PartnerType::Customer,
            "数量客户",
            "数量客户",
            None,
            None,
            None,
            0,
            d("0"),
        )
        .await
        .unwrap();
    let key = BalanceKey {
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        warehouse_id: warehouse.id,
        location_id: None,
        sku_id: sku.id,
        reel_id: None,
        lot_code: None,
        quality_status: QualityStatus::Released.as_code().into(),
    };
    let mut balance = InventoryBalance::empty(key.clone());
    balance.apply(d("6")).unwrap();
    let mut tx = db.begin().await.unwrap();
    tx.save_balance(&balance).await.unwrap();
    tx.commit().await.unwrap();

    let (order, lines) = sales
        .create_order(
            company.tenant_id,
            company.organization_id,
            customer.id,
            warehouse.id,
            vec![NewSalesOrderLine {
                sku_id: sku.id,
                ordered_qty: d("4"),
                unit_price: d("2.5"),
            }],
            None,
        )
        .await
        .unwrap();
    sales
        .confirm_order(company.tenant_id, order.id, order.version)
        .await
        .unwrap();
    assert_eq!(
        sales
            .deliver_line(
                company.tenant_id,
                order.id,
                lines[0].id,
                DeliveryMode::Quantity,
                "so-qty-legal",
            )
            .await
            .unwrap(),
        (d("4"), d("10"))
    );

    // 仓储层也必须拒绝超过订购量的累计交付，不能只依赖服务层的内存计算。
    let mut tx = db.begin().await.unwrap();
    let error = tx
        .update_sales_order_line_delivered(company.tenant_id, lines[0].id, d("5"))
        .await
        .unwrap_err();
    assert!(matches!(error, AppError::Conflict(_)), "{error:?}");
    drop(tx);

    // 库存不足的整行数量交付必须失败，不能生成负库存或部分过账。
    let (short_order, short_lines) = sales
        .create_order(
            company.tenant_id,
            company.organization_id,
            customer.id,
            warehouse.id,
            vec![NewSalesOrderLine {
                sku_id: sku.id,
                ordered_qty: d("7"),
                unit_price: d("2.5"),
            }],
            None,
        )
        .await
        .unwrap();
    sales
        .confirm_order(company.tenant_id, short_order.id, short_order.version)
        .await
        .unwrap();
    assert!(sales
        .deliver_line(
            company.tenant_id,
            short_order.id,
            short_lines[0].id,
            DeliveryMode::Quantity,
            "so-qty-insufficient",
        )
        .await
        .is_err());
    let stored_balance = db.get_balance(&key).await.unwrap().unwrap();
    assert_eq!(stored_balance.on_hand, d("2"));
    assert_eq!(stored_balance.available(), d("2"));
    let (_, stored_lines) = sales
        .list_orders(company.tenant_id)
        .await
        .unwrap()
        .into_iter()
        .find(|(stored, _)| stored.id == short_order.id)
        .unwrap();
    assert_eq!(stored_lines[0].delivered_qty.value(), d("0"));

    // 零单价交付合法，但财务单据金额必须大于 0，因此不应创建空应收。
    let (free_order, free_lines) = sales
        .create_order(
            company.tenant_id,
            company.organization_id,
            customer.id,
            warehouse.id,
            vec![NewSalesOrderLine {
                sku_id: sku.id,
                ordered_qty: d("1"),
                unit_price: d("0"),
            }],
            None,
        )
        .await
        .unwrap();
    sales
        .confirm_order(company.tenant_id, free_order.id, free_order.version)
        .await
        .unwrap();
    assert_eq!(
        sales
            .deliver_line(
                company.tenant_id,
                free_order.id,
                free_lines[0].id,
                DeliveryMode::Quantity,
                "so-qty-free",
            )
            .await
            .unwrap(),
        (d("1"), d("0"))
    );
    let receivables = db
        .list_finance_documents(company.tenant_id)
        .await
        .unwrap()
        .into_iter()
        .filter(|document| {
            document.direction.as_code() == "receivable" && document.source_document_id == order.id
        })
        .collect::<Vec<_>>();
    assert_eq!(receivables.len(), 1);
    assert_eq!(receivables[0].amount.value(), d("10"));
    assert!(db
        .list_finance_documents(company.tenant_id)
        .await
        .unwrap()
        .iter()
        .filter(|document| document.source_document_id == free_order.id)
        .all(|document| document.direction.as_code() != "receivable"));

    // 直接数量出库同样必须保存幂等响应，成功重放不能再次扣减库存。
    let command = cablepilot_core::services::inventory::IssueQuantityCommand {
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        warehouse_id: warehouse.id,
        sku_id: sku.id,
        quantity: d("1"),
        order_id: new_id(),
        idempotency_key: "so-qty-direct-replay".into(),
        actor_user_id: None,
    };
    let first = inventory.issue_quantity(command.clone()).await.unwrap();
    let replay = inventory.issue_quantity(command).await.unwrap();
    assert_eq!(first, replay);
    assert_eq!(db.get_balance(&key).await.unwrap().unwrap().on_hand, d("0"));
}

pub async fn sales_delivery_concurrency_and_rounding(db: Arc<dyn Database>) {
    let setup = SetupService::new(db.clone());
    let inventory = InventoryService::new(db.clone());
    let sales = SalesService::new(db.clone(), inventory.clone());
    let partners = PartnerService::new(db.clone());
    let company = setup.create_company("并发与金额校验公司").await.unwrap();
    let warehouse = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
    let sku = setup
        .create_sku(company.tenant_id, "SO-RACE-SKU", "并发商品", true)
        .await
        .unwrap();
    let customer = partners
        .create_partner(
            company.tenant_id,
            "CUST-RACE",
            PartnerType::Customer,
            "并发客户",
            "并发客户",
            None,
            None,
            None,
            0,
            d("0"),
        )
        .await
        .unwrap();
    let reel = receive_test_reel(
        &inventory,
        company.tenant_id,
        company.organization_id,
        warehouse.id,
        sku.id,
        "SO-RACE-REEL",
        "100",
        "receive-so-race",
    )
    .await;
    let (order, lines) = sales
        .create_order(
            company.tenant_id,
            company.organization_id,
            customer.id,
            warehouse.id,
            vec![NewSalesOrderLine {
                sku_id: sku.id,
                ordered_qty: d("10"),
                unit_price: d("2"),
            }],
            None,
        )
        .await
        .unwrap();
    sales
        .confirm_order(company.tenant_id, order.id, order.version)
        .await
        .unwrap();

    // 两个不同幂等键同时交付同一行：订单头锁/写事务必须保证最多成功一笔。
    let first_sales = sales.clone();
    let second_sales = sales.clone();
    let tenant_id = company.tenant_id;
    let order_id = order.id;
    let line_id = lines[0].id;
    let reel_id = reel.id;
    let (first, second) = tokio::join!(
        first_sales.deliver_line(
            tenant_id,
            order_id,
            line_id,
            DeliveryMode::Cut {
                reel_id,
                planned: d("6"),
                actual: d("6"),
                loss: d("0"),
                tolerance: d("0"),
            },
            "so-race-first",
        ),
        second_sales.deliver_line(
            tenant_id,
            order_id,
            line_id,
            DeliveryMode::Cut {
                reel_id,
                planned: d("6"),
                actual: d("6"),
                loss: d("0"),
                tolerance: d("0"),
            },
            "so-race-second",
        ),
    );
    assert_eq!(usize::from(first.is_ok()) + usize::from(second.is_ok()), 1);
    let stored_reel = db.get_reel(tenant_id, reel_id).await.unwrap().unwrap();
    assert_eq!(stored_reel.remaining_length.value(), d("94"));
    assert_eq!(stored_reel.version, 2);
    assert_eq!(
        db.list_ledger_for_reel(tenant_id, reel_id)
            .await
            .unwrap()
            .len(),
        2
    );
    let (stored_order, stored_lines) = sales
        .list_orders(tenant_id)
        .await
        .unwrap()
        .into_iter()
        .find(|(stored, _)| stored.id == order_id)
        .unwrap();
    assert_eq!(stored_order.status, SalesOrderStatus::PartiallyDelivered);
    assert_eq!(stored_lines[0].delivered_qty.value(), d("6"));

    // 分次交付按累计金额差额入账，保证 0.166667 + 0.166666 = 0.333333。
    let (rounding_order, rounding_lines) = sales
        .create_order(
            tenant_id,
            company.organization_id,
            customer.id,
            warehouse.id,
            vec![NewSalesOrderLine {
                sku_id: sku.id,
                ordered_qty: d("1"),
                unit_price: d("0.333333"),
            }],
            None,
        )
        .await
        .unwrap();
    sales
        .confirm_order(tenant_id, rounding_order.id, rounding_order.version)
        .await
        .unwrap();
    let first = sales
        .deliver_line(
            tenant_id,
            rounding_order.id,
            rounding_lines[0].id,
            DeliveryMode::Cut {
                reel_id,
                planned: d("0.5"),
                actual: d("0.5"),
                loss: d("0"),
                tolerance: d("0"),
            },
            "so-rounding-first",
        )
        .await
        .unwrap();
    let second = sales
        .deliver_line(
            tenant_id,
            rounding_order.id,
            rounding_lines[0].id,
            DeliveryMode::Cut {
                reel_id,
                planned: d("0.5"),
                actual: d("0.5"),
                loss: d("0"),
                tolerance: d("0"),
            },
            "so-rounding-second",
        )
        .await
        .unwrap();
    assert_eq!(first, (d("0.5"), d("0.166667")));
    assert_eq!(second, (d("0.5"), d("0.166666")));
    let receivables = db
        .list_finance_documents(tenant_id)
        .await
        .unwrap()
        .into_iter()
        .filter(|document| {
            document.direction.as_code() == "receivable"
                && [order_id, rounding_order.id].contains(&document.source_document_id)
        })
        .collect::<Vec<_>>();
    assert_eq!(receivables.len(), 3);
    let rounding_receivables = receivables
        .iter()
        .filter(|document| document.source_document_id == rounding_order.id)
        .collect::<Vec<_>>();
    assert_eq!(rounding_receivables.len(), 2);
    assert_ne!(
        rounding_receivables[0].document_no,
        rounding_receivables[1].document_no
    );
    assert_eq!(
        rounding_receivables
            .iter()
            .map(|document| document.amount.value())
            .sum::<rust_decimal::Decimal>(),
        d("0.333333")
    );
}

pub async fn credit_limit_check(db: Arc<dyn Database>) {
    let setup = SetupService::new(db.clone());
    let inventory = InventoryService::new(db.clone());
    let sales = SalesService::new(db.clone(), inventory.clone());
    let partners = PartnerService::new(db.clone());
    let company = setup.create_company("信用测试公司").await.unwrap();
    let warehouse = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
    let sku = setup
        .create_sku(company.tenant_id, "ACC-SO", "配件", false)
        .await
        .unwrap();
    let customer = partners
        .create_partner(
            company.tenant_id,
            "CUST-ACC",
            PartnerType::Customer,
            "某公司",
            "某公司",
            None,
            None,
            None,
            0,
            d("100"),
        )
        .await
        .unwrap();

    // 启用额度的客户先进入待审批，且列表读回后仍保持待审批。
    let (order, _lines) = sales
        .create_order(
            company.tenant_id,
            company.organization_id,
            customer.id,
            warehouse.id,
            vec![NewSalesOrderLine {
                sku_id: sku.id,
                ordered_qty: d("200"),
                unit_price: d("1"),
            }],
            None,
        )
        .await
        .unwrap();
    assert_eq!(order.approval_status, ApprovalStatus::Pending);
    let stored = sales.list_orders(company.tenant_id).await.unwrap();
    assert_eq!(stored[0].0, order);
    let pending = sales
        .confirm_order(company.tenant_id, order.id, order.version)
        .await;
    assert!(pending.is_err(), "待审批订单不能确认");

    // 旧版本审批返回 Conflict，数据库仍保持待审批。
    let stale = sales
        .approve_order(company.tenant_id, order.id, order.version - 1)
        .await;
    assert!(matches!(stale, Err(AppError::Conflict(_))), "{stale:?}");
    let stored = sales.list_orders(company.tenant_id).await.unwrap();
    assert_eq!(stored[0].0, order);

    // 审批通过后持久化 approved；未收应收 0 + 本单 200 > 额度 100 → 拒绝确认。
    let approved = sales
        .approve_order(company.tenant_id, order.id, order.version)
        .await
        .unwrap();
    assert_eq!(approved.approval_status, ApprovalStatus::Approved);
    let stored = sales.list_orders(company.tenant_id).await.unwrap();
    assert_eq!(stored[0].0, approved);
    let confirmed = sales
        .confirm_order(company.tenant_id, order.id, approved.version)
        .await;
    assert!(confirmed.is_err(), "超出信用额度必须拒绝");

    // 审批拒绝同样持久化，订单仍是草稿且不能确认。
    let (rejected_order, _) = sales
        .create_order(
            company.tenant_id,
            company.organization_id,
            customer.id,
            warehouse.id,
            vec![NewSalesOrderLine {
                sku_id: sku.id,
                ordered_qty: d("10"),
                unit_price: d("1"),
            }],
            None,
        )
        .await
        .unwrap();
    let rejected = sales
        .reject_order_approval(company.tenant_id, rejected_order.id, rejected_order.version)
        .await
        .unwrap();
    assert_eq!(rejected.approval_status, ApprovalStatus::Rejected);
    assert_eq!(rejected.status, SalesOrderStatus::Draft);
    let stored = sales.list_orders(company.tenant_id).await.unwrap();
    let (stored_rejected, _) = stored
        .iter()
        .find(|(o, _)| o.id == rejected_order.id)
        .unwrap();
    assert_eq!(*stored_rejected, rejected);
    assert!(sales
        .confirm_order(company.tenant_id, rejected_order.id, rejected.version)
        .await
        .is_err());

    // 直接验证存储事务契约：客户锁不推进版本，信用查询能读到自己刚写入的
    // 订单/应收，并且部分交付后只计入“未交付金额 + 未收应收”。
    use cablepilot_core::domain::purchase::{FinanceDirection, FinanceDocument, FinanceStatus};
    use cablepilot_core::domain::quantity::Money;

    let (mut transactional_order, transactional_lines) = sales
        .create_order(
            company.tenant_id,
            company.organization_id,
            customer.id,
            warehouse.id,
            vec![NewSalesOrderLine {
                sku_id: sku.id,
                ordered_qty: d("60"),
                unit_price: d("1"),
            }],
            None,
        )
        .await
        .unwrap();
    transactional_order = sales
        .approve_order(
            company.tenant_id,
            transactional_order.id,
            transactional_order.version,
        )
        .await
        .unwrap();
    let mut tx = db.begin().await.unwrap();
    let locked_customer = tx
        .lock_partner_for_update(company.tenant_id, customer.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(locked_customer.version, customer.version);
    let excluded = tx
        .sales_credit_exposure(company.tenant_id, customer.id, transactional_order.id)
        .await
        .unwrap();
    assert_eq!(excluded.open_receivable, d("0"));
    assert_eq!(excluded.open_order_total, d("0"));

    let expected_version = transactional_order.version;
    transactional_order.confirm().unwrap();
    tx.update_sales_order_status(&transactional_order, expected_version)
        .await
        .unwrap();
    let exposure = tx
        .sales_credit_exposure(company.tenant_id, customer.id, new_id())
        .await
        .unwrap();
    assert_eq!(exposure.open_receivable, d("0"));
    assert_eq!(exposure.open_order_total, d("60"));

    tx.update_sales_order_line_delivered(company.tenant_id, transactional_lines[0].id, d("20"))
        .await
        .unwrap();
    let exposure = tx
        .sales_credit_exposure(company.tenant_id, customer.id, new_id())
        .await
        .unwrap();
    assert_eq!(exposure.open_order_total, d("40"));

    let mut receivable = FinanceDocument {
        id: new_id(),
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        document_no: "AR-CREDIT-TRANSACTION-CONTRACT".into(),
        direction: FinanceDirection::Receivable,
        partner_id: Some(customer.id),
        source_document_type: "sales_order".into(),
        source_document_id: transactional_order.id,
        amount: Money::new(d("20"), "amount").unwrap(),
        settled_amount: Money::ZERO,
        status: FinanceStatus::Open,
        due_date: None,
        version: 1,
    };
    tx.insert_finance_document(&receivable).await.unwrap();
    let exposure = tx
        .sales_credit_exposure(company.tenant_id, customer.id, new_id())
        .await
        .unwrap();
    assert_eq!(exposure.open_receivable, d("20"));
    assert_eq!(exposure.open_order_total, d("40"));

    let expected_version = receivable.version;
    receivable.settled_amount = Money::new(d("5"), "settled_amount").unwrap();
    receivable.status = FinanceStatus::PartiallySettled;
    receivable.version += 1;
    tx.update_finance_document_settled(&receivable, expected_version)
        .await
        .unwrap();
    let exposure = tx
        .sales_credit_exposure(company.tenant_id, customer.id, new_id())
        .await
        .unwrap();
    assert_eq!(exposure.open_receivable, d("15"));

    let expected_version = receivable.version;
    receivable.settled_amount = Money::new(d("20"), "settled_amount").unwrap();
    receivable.status = FinanceStatus::Settled;
    receivable.version += 1;
    tx.update_finance_document_settled(&receivable, expected_version)
        .await
        .unwrap();
    let exposure = tx
        .sales_credit_exposure(company.tenant_id, customer.id, new_id())
        .await
        .unwrap();
    assert_eq!(exposure.open_receivable, d("0"));
    assert_eq!(exposure.open_order_total, d("40"));
    tx.commit().await.unwrap();
}
