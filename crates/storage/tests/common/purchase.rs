//! 采购场景：建单 → 确认 → 分批收货过账 → 订单状态推进 → 应付形成 → 原子性与幂等。

use super::{d, AppError, Database, Decimal};
use cablepilot_core::domain::partner::PartnerType;
use cablepilot_core::domain::purchase::{
    NewGoodsReceiptLine, NewPurchaseOrderLine, PurchaseOrderStatus,
};
use cablepilot_core::domain::reel::QualityStatus;
use cablepilot_core::services::{InventoryService, PartnerService, PurchaseService, SetupService};
use std::sync::Arc;

pub async fn purchase_lifecycle(db: Arc<dyn Database>) {
    let setup = SetupService::new(db.clone());
    let inventory = InventoryService::new(db.clone());
    let purchase = PurchaseService::new(db.clone(), inventory.clone());
    let company = setup.create_company("采购测试公司").await.unwrap();
    let warehouse = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
    let sku = setup
        .create_sku(company.tenant_id, "YJV-PO", "YJV 3×120+1×70 0.6/1kV", true)
        .await
        .unwrap();
    let partners = PartnerService::new(db.clone());
    let supplier = partners
        .create_partner(
            company.tenant_id,
            "SUPP-001",
            PartnerType::Supplier,
            "某电缆厂",
            "某电缆厂",
            None,
            None,
            None,
            15,
            d("0"),
        )
        .await
        .unwrap();

    // 1. 建单：2 盘 300 米 + 1 盘 200 米。
    let (order, lines) = purchase
        .create_order(
            company.tenant_id,
            company.organization_id,
            supplier.id,
            warehouse.id,
            vec![
                NewPurchaseOrderLine {
                    sku_id: sku.id,
                    reel_count: 2,
                    expected_length: d("300"),
                    unit_cost: d("3600"),
                },
                NewPurchaseOrderLine {
                    sku_id: sku.id,
                    reel_count: 1,
                    expected_length: d("200"),
                    unit_cost: d("2400"),
                },
            ],
            None,
        )
        .await
        .unwrap();
    assert_eq!(lines.len(), 2);
    assert!(order.document_no.starts_with("PO-"));

    // 2. 草稿不能直接收货；确认后可以。
    let draft_receipt = purchase
        .create_receipt(
            company.tenant_id,
            company.organization_id,
            Some(order.id),
            warehouse.id,
            vec![receipt_line(lines[0].id, sku.id, "R-PO-001", "300", "3600")],
            None,
        )
        .await;
    assert!(draft_receipt.is_err(), "草稿订单不能收货");
    purchase
        .confirm_order(company.tenant_id, order.id, order.version)
        .await
        .unwrap();

    // 3. 第一批收货 1 盘。
    let (receipt1, _) = purchase
        .create_receipt(
            company.tenant_id,
            company.organization_id,
            Some(order.id),
            warehouse.id,
            vec![receipt_line(lines[0].id, sku.id, "R-PO-001", "300", "3600")],
            None,
        )
        .await
        .unwrap();
    assert!(receipt1.document_no.starts_with("GR-"));
    let (postings, amount) = purchase
        .post_receipt(company.tenant_id, receipt1.id, "post-key-1")
        .await
        .unwrap();
    assert_eq!(postings.len(), 1);
    assert_eq!(amount, d("3600"));
    let reels = inventory.list_reels(company.tenant_id).await.unwrap();
    assert_eq!(reels.len(), 1);
    assert_eq!(reels[0].remaining_length.value(), d("300"));

    // 4. 订单状态 → partially_received。
    let orders = purchase.list_orders(company.tenant_id).await.unwrap();
    let (order_after, order_lines_after) = orders.iter().find(|(o, _)| o.id == order.id).unwrap();
    assert_eq!(order_after.status, PurchaseOrderStatus::PartiallyReceived);
    assert_eq!(order_lines_after[0].received_reels, 1);

    // 5. 同键重复过账：重放首次结果，不重复入库或形成应付。
    let (replayed_postings, replayed_amount) = purchase
        .post_receipt(company.tenant_id, receipt1.id, "post-key-1")
        .await
        .unwrap();
    assert_eq!(replayed_postings.len(), 1);
    assert_eq!(replayed_amount, d("3600"));
    let duplicate = purchase
        .post_receipt(company.tenant_id, receipt1.id, "post-key-1-different")
        .await;
    assert!(
        matches!(duplicate, Err(AppError::Conflict(_))),
        "{duplicate:?}"
    );

    // 6. 第二批收齐（line0 第二盘 + line1 一盘）→ completed。
    let (receipt2, _) = purchase
        .create_receipt(
            company.tenant_id,
            company.organization_id,
            Some(order.id),
            warehouse.id,
            vec![
                receipt_line(lines[0].id, sku.id, "R-PO-002", "300", "3600"),
                receipt_line(lines[1].id, sku.id, "R-PO-003", "200", "2400"),
            ],
            None,
        )
        .await
        .unwrap();
    purchase
        .post_receipt(company.tenant_id, receipt2.id, "post-key-2")
        .await
        .unwrap();
    let (order_final, _) = purchase
        .list_orders(company.tenant_id)
        .await
        .unwrap()
        .into_iter()
        .find(|(o, _)| o.id == order.id)
        .unwrap();
    assert_eq!(order_final.status, PurchaseOrderStatus::Completed);
    assert_eq!(
        inventory.list_reels(company.tenant_id).await.unwrap().len(),
        3
    );

    // 7. 应付形成：两张收货单 → 两笔应付，金额正确。
    let documents = db.list_finance_documents(company.tenant_id).await.unwrap();
    assert_eq!(documents.len(), 2);
    assert!(documents.iter().all(|d| d.direction.as_code() == "payable"));
    let total: Decimal = documents.iter().map(|d| d.amount.value()).sum();
    assert_eq!(total, d("9600"));

    // 8. 订单已完成后不能再收货。
    let over = purchase
        .create_receipt(
            company.tenant_id,
            company.organization_id,
            Some(order.id),
            warehouse.id,
            vec![receipt_line(lines[1].id, sku.id, "R-PO-004", "200", "2400")],
            None,
        )
        .await;
    assert!(over.is_err(), "订单已完成不能再收货");
}

struct PurchaseTestContext {
    db: Arc<dyn Database>,
    inventory: InventoryService,
    purchase: PurchaseService,
    tenant_id: cablepilot_core::domain::ids::TenantId,
    organization_id: cablepilot_core::domain::ids::OrganizationId,
    supplier_id: cablepilot_core::domain::ids::PartnerId,
    warehouse_id: cablepilot_core::domain::ids::WarehouseId,
    sku_id: cablepilot_core::domain::ids::SkuId,
}

async fn purchase_context(
    db: Arc<dyn Database>,
    name: &str,
    sku_code: &str,
    supplier_code: &str,
) -> PurchaseTestContext {
    let setup = SetupService::new(db.clone());
    let inventory = InventoryService::new(db.clone());
    let purchase = PurchaseService::new(db.clone(), inventory.clone());
    let company = setup.create_company(name).await.unwrap();
    let warehouse = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
    let sku = setup
        .create_sku(company.tenant_id, sku_code, "采购原子性测试商品", true)
        .await
        .unwrap();
    let supplier = PartnerService::new(db.clone())
        .create_partner(
            company.tenant_id,
            supplier_code,
            PartnerType::Supplier,
            "原子性测试供应商",
            "原子性测试供应商",
            None,
            None,
            None,
            15,
            d("0"),
        )
        .await
        .unwrap();
    PurchaseTestContext {
        db,
        inventory,
        purchase,
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        supplier_id: supplier.id,
        warehouse_id: warehouse.id,
        sku_id: sku.id,
    }
}

async fn confirmed_order(
    ctx: &PurchaseTestContext,
    reel_count: u32,
) -> (
    cablepilot_core::domain::purchase::PurchaseOrder,
    Vec<cablepilot_core::domain::purchase::PurchaseOrderLine>,
) {
    let (order, lines) = ctx
        .purchase
        .create_order(
            ctx.tenant_id,
            ctx.organization_id,
            ctx.supplier_id,
            ctx.warehouse_id,
            vec![NewPurchaseOrderLine {
                sku_id: ctx.sku_id,
                reel_count,
                expected_length: d("100"),
                unit_cost: d("10"),
            }],
            None,
        )
        .await
        .unwrap();
    ctx.purchase
        .confirm_order(ctx.tenant_id, order.id, order.version)
        .await
        .unwrap();
    (order, lines)
}

async fn receipt_for(
    ctx: &PurchaseTestContext,
    order_id: uuid::Uuid,
    lines: Vec<NewGoodsReceiptLine>,
) -> (
    cablepilot_core::domain::purchase::GoodsReceipt,
    Vec<cablepilot_core::domain::purchase::GoodsReceiptLine>,
) {
    ctx.purchase
        .create_receipt(
            ctx.tenant_id,
            ctx.organization_id,
            Some(order_id),
            ctx.warehouse_id,
            lines,
            None,
        )
        .await
        .unwrap()
}

async fn assert_order_received(
    ctx: &PurchaseTestContext,
    order_id: uuid::Uuid,
    received: u32,
    status: PurchaseOrderStatus,
) {
    let (order, lines) = ctx
        .purchase
        .list_orders(ctx.tenant_id)
        .await
        .unwrap()
        .into_iter()
        .find(|(order, _)| order.id == order_id)
        .unwrap();
    assert_eq!(order.status, status);
    assert_eq!(lines[0].received_reels, received);
}

/// 库存和订单核销已写入后，应付插入失败必须将整个收货过账回滚。
pub async fn purchase_receipt_atomic_rollback(db: Arc<dyn Database>) {
    let ctx = purchase_context(db, "采购回滚测试公司", "PO-ROLLBACK", "SUPP-ROLLBACK").await;
    let (order, lines) = confirmed_order(&ctx, 2).await;
    let (receipt, _) = receipt_for(
        &ctx,
        order.id,
        vec![
            receipt_line(lines[0].id, ctx.sku_id, "PO-ROLLBACK-1", "100", "0"),
            receipt_line(lines[0].id, ctx.sku_id, "PO-ROLLBACK-2", "100", "0"),
        ],
    )
    .await;

    // 金额 0 违反应付金额约束；此前两盘库存、盘号事件和订单核销都必须回滚。
    let result = ctx
        .purchase
        .post_receipt(ctx.tenant_id, receipt.id, "po-rollback-key")
        .await;
    assert!(result.is_err(), "应付写入应失败并触发回滚");
    let receipts = ctx.purchase.list_receipts(ctx.tenant_id).await.unwrap();
    assert_eq!(
        receipts
            .iter()
            .find(|(stored, _)| stored.id == receipt.id)
            .unwrap()
            .0
            .status,
        cablepilot_core::domain::purchase::GoodsReceiptStatus::Draft
    );
    assert_order_received(&ctx, order.id, 0, PurchaseOrderStatus::Confirmed).await;
    assert!(ctx
        .inventory
        .list_reels(ctx.tenant_id)
        .await
        .unwrap()
        .is_empty());
    assert!(ctx
        .db
        .list_finance_documents(ctx.tenant_id)
        .await
        .unwrap()
        .is_empty());
}

/// 同一订单行多盘必须汇总后校验，不能逐盘都看到旧的剩余数量。
pub async fn purchase_receipt_over_receipt(db: Arc<dyn Database>) {
    let ctx = purchase_context(db, "采购超收测试公司", "PO-OVER", "SUPP-OVER").await;
    let (order, lines) = confirmed_order(&ctx, 1).await;

    let (too_many, _) = receipt_for(
        &ctx,
        order.id,
        vec![
            receipt_line(lines[0].id, ctx.sku_id, "PO-OVER-1", "60", "10"),
            receipt_line(lines[0].id, ctx.sku_id, "PO-OVER-2", "50", "10"),
        ],
    )
    .await;
    let result = ctx
        .purchase
        .post_receipt(ctx.tenant_id, too_many.id, "po-over-count")
        .await;
    assert!(matches!(result, Err(AppError::Validation(_))), "{result:?}");

    let (too_long, _) = receipt_for(
        &ctx,
        order.id,
        vec![receipt_line(
            lines[0].id,
            ctx.sku_id,
            "PO-OVER-3",
            "101",
            "10",
        )],
    )
    .await;
    let result = ctx
        .purchase
        .post_receipt(ctx.tenant_id, too_long.id, "po-over-length")
        .await;
    assert!(matches!(result, Err(AppError::Validation(_))), "{result:?}");

    assert_order_received(&ctx, order.id, 0, PurchaseOrderStatus::Confirmed).await;
    assert!(ctx
        .inventory
        .list_reels(ctx.tenant_id)
        .await
        .unwrap()
        .is_empty());
    assert!(ctx
        .db
        .list_finance_documents(ctx.tenant_id)
        .await
        .unwrap()
        .is_empty());
    let receipts = ctx.purchase.list_receipts(ctx.tenant_id).await.unwrap();
    assert!(receipts.iter().all(|(receipt, _)| receipt.status
        == cablepilot_core::domain::purchase::GoodsReceiptStatus::Draft));
}

/// 合法的一单两盘只核销一次累计值，库存逐盘写入，应付只生成一笔。
pub async fn purchase_receipt_multi_reel_same_line(db: Arc<dyn Database>) {
    let ctx = purchase_context(db, "采购多盘测试公司", "PO-MULTI", "SUPP-MULTI").await;
    let (order, lines) = confirmed_order(&ctx, 2).await;
    let (receipt, _) = receipt_for(
        &ctx,
        order.id,
        vec![
            receipt_line(lines[0].id, ctx.sku_id, "PO-MULTI-1", "100", "12.5"),
            receipt_line(lines[0].id, ctx.sku_id, "PO-MULTI-2", "95", "12.5"),
        ],
    )
    .await;

    // 错误版本不能落章，失败事务回滚后正式过账仍可成功。
    {
        let mut tx = ctx.db.begin().await.unwrap();
        let stale = tx
            .mark_goods_receipt_posted(ctx.tenant_id, receipt.id, 999)
            .await;
        assert!(matches!(stale, Err(AppError::Conflict(_))), "{stale:?}");
    }

    let (postings, amount) = ctx
        .purchase
        .post_receipt(ctx.tenant_id, receipt.id, "po-multi-key")
        .await
        .unwrap();
    assert_eq!(postings.len(), 2);
    assert_eq!(amount, d("25"));
    assert_order_received(&ctx, order.id, 2, PurchaseOrderStatus::Completed).await;
    assert_eq!(
        ctx.inventory.list_reels(ctx.tenant_id).await.unwrap().len(),
        2
    );
    let documents = ctx.db.list_finance_documents(ctx.tenant_id).await.unwrap();
    assert_eq!(documents.len(), 1);
    assert_eq!(documents[0].amount.value(), d("25"));
}

/// 同键并发重放不重复入账；不同收货单争用同一订单剩余量时只能成功一笔。
pub async fn purchase_receipt_concurrent_posting(db: Arc<dyn Database>) {
    let ctx = purchase_context(db, "采购并发测试公司", "PO-RACE", "SUPP-RACE").await;
    let (order, lines) = confirmed_order(&ctx, 2).await;

    let (replay_receipt, _) = receipt_for(
        &ctx,
        order.id,
        vec![receipt_line(
            lines[0].id,
            ctx.sku_id,
            "PO-RACE-1",
            "100",
            "10",
        )],
    )
    .await;
    let (first, second) = tokio::join!(
        ctx.purchase
            .post_receipt(ctx.tenant_id, replay_receipt.id, "po-race-replay"),
        ctx.purchase
            .post_receipt(ctx.tenant_id, replay_receipt.id, "po-race-replay"),
    );
    let first = first.unwrap();
    let second = second.unwrap();
    assert_eq!(first, second, "同键并发必须重放完全相同的结果");
    assert_order_received(&ctx, order.id, 1, PurchaseOrderStatus::PartiallyReceived).await;

    // 两张草稿都在过账前创建，模拟两个请求同时读到“还可收 1 盘”。
    let (race_a, _) = receipt_for(
        &ctx,
        order.id,
        vec![receipt_line(
            lines[0].id,
            ctx.sku_id,
            "PO-RACE-2",
            "100",
            "10",
        )],
    )
    .await;
    let (race_b, _) = receipt_for(
        &ctx,
        order.id,
        vec![receipt_line(
            lines[0].id,
            ctx.sku_id,
            "PO-RACE-3",
            "100",
            "10",
        )],
    )
    .await;
    let (first, second) = tokio::join!(
        ctx.purchase
            .post_receipt(ctx.tenant_id, race_a.id, "po-race-a"),
        ctx.purchase
            .post_receipt(ctx.tenant_id, race_b.id, "po-race-b"),
    );
    assert_eq!(
        usize::from(first.is_ok()) + usize::from(second.is_ok()),
        1,
        "同一订单剩余一盘只能允许一张收货单过账"
    );
    let loser = if first.is_err() { first } else { second };
    assert!(matches!(loser, Err(AppError::Validation(_))), "{loser:?}");
    assert_order_received(&ctx, order.id, 2, PurchaseOrderStatus::Completed).await;
    assert_eq!(
        ctx.inventory.list_reels(ctx.tenant_id).await.unwrap().len(),
        2
    );
    let documents = ctx.db.list_finance_documents(ctx.tenant_id).await.unwrap();
    assert_eq!(documents.len(), 2, "并发过账不得重复形成应付");
    assert_eq!(
        documents
            .iter()
            .map(|document| document.amount.value())
            .sum::<Decimal>(),
        d("20")
    );

    // 同一收货单换幂等键并发，仍只能有一笔库存和应付。
    let (duplicate, duplicate_lines) = ctx
        .purchase
        .create_receipt(
            ctx.tenant_id,
            ctx.organization_id,
            None,
            ctx.warehouse_id,
            vec![NewGoodsReceiptLine {
                purchase_order_line_id: None,
                sku_id: ctx.sku_id,
                reel_code: "PO-RACE-DIRECT".into(),
                lot_code: None,
                received_length: d("100"),
                cost_value: d("10"),
                quality_status: QualityStatus::Released,
            }],
            None,
        )
        .await
        .unwrap();
    assert_eq!(duplicate_lines.len(), 1);
    let (first, second) = tokio::join!(
        ctx.purchase
            .post_receipt(ctx.tenant_id, duplicate.id, "po-race-direct-a"),
        ctx.purchase
            .post_receipt(ctx.tenant_id, duplicate.id, "po-race-direct-b"),
    );
    assert_eq!(usize::from(first.is_ok()) + usize::from(second.is_ok()), 1);
    let loser = if first.is_err() { first } else { second };
    assert!(matches!(loser, Err(AppError::Conflict(_))), "{loser:?}");
    assert_eq!(
        ctx.inventory.list_reels(ctx.tenant_id).await.unwrap().len(),
        3
    );
    assert_eq!(
        ctx.db
            .list_finance_documents(ctx.tenant_id)
            .await
            .unwrap()
            .len(),
        3
    );
}

fn receipt_line(
    po_line_id: uuid::Uuid,
    sku_id: uuid::Uuid,
    reel_code: &str,
    length: &str,
    cost: &str,
) -> NewGoodsReceiptLine {
    NewGoodsReceiptLine {
        purchase_order_line_id: Some(po_line_id),
        sku_id,
        reel_code: reel_code.into(),
        lot_code: None,
        received_length: d(length),
        cost_value: d(cost),
        quality_status: QualityStatus::Released,
    }
}
