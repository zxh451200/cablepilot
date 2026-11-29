//! 采购退货双库契约：状态/版本、来源归属、原成本、库存约束、AP 守恒、幂等与并发。

use super::{d, AppError, Database};
use cablepilot_core::domain::ids::{new_id, DocumentId, ReelId};
use cablepilot_core::domain::inventory::{BalanceKey, InventoryBalance};
use cablepilot_core::domain::master::{Company, Warehouse};
use cablepilot_core::domain::purchase::{
    FinanceDirection, GoodsReceipt, GoodsReceiptLine, GoodsReceiptStatus, NewGoodsReceiptLine,
    NewPurchaseReturnLine, PurchaseReturn, PurchaseReturnLine, PurchaseReturnStatus,
};
use cablepilot_core::domain::quantity::Meters;
use cablepilot_core::domain::reel::QualityStatus;
use cablepilot_core::services::inventory::{ReleaseReservationCommand, ReserveReelCommand};
use cablepilot_core::services::{InventoryService, PurchaseService, SetupService};
use std::sync::Arc;

struct Context {
    db: Arc<dyn Database>,
    inventory: InventoryService,
    purchase: PurchaseService,
    tenant_id: cablepilot_core::domain::ids::TenantId,
    organization_id: cablepilot_core::domain::ids::OrganizationId,
    warehouse_id: cablepilot_core::domain::ids::WarehouseId,
    sku_id: cablepilot_core::domain::ids::SkuId,
}

async fn context(db: Arc<dyn Database>, name: &str, reel_tracked: bool) -> Context {
    let setup = SetupService::new(db.clone());
    let company = setup.create_company(name).await.unwrap();
    let warehouse = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
    context_with_company(db, company, warehouse, reel_tracked).await
}

async fn isolated_context(db: Arc<dyn Database>, name: &str, reel_tracked: bool) -> Context {
    let company = Company {
        tenant_id: new_id(),
        organization_id: new_id(),
        name: name.into(),
    };
    let warehouse = Warehouse {
        id: new_id(),
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        code: format!("WH-{}", new_id()),
        name: "隔离退货仓".into(),
    };
    let mut tx = db.begin().await.unwrap();
    tx.insert_company(&company).await.unwrap();
    tx.insert_warehouse(&warehouse).await.unwrap();
    tx.commit().await.unwrap();
    context_with_company(db, company, warehouse, reel_tracked).await
}

async fn context_with_company(
    db: Arc<dyn Database>,
    company: Company,
    warehouse: Warehouse,
    reel_tracked: bool,
) -> Context {
    let setup = SetupService::new(db.clone());
    let sku = setup
        .create_sku(
            company.tenant_id,
            &format!("PR-{}", new_id()),
            "退货测试商品",
            reel_tracked,
        )
        .await
        .unwrap();
    Context {
        db: db.clone(),
        inventory: InventoryService::new(db.clone()),
        purchase: PurchaseService::new(db.clone(), InventoryService::new(db.clone())),
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        warehouse_id: warehouse.id,
        sku_id: sku.id,
    }
}

fn input(receipt_line_id: DocumentId, reel_id: Option<ReelId>, qty: &str) -> NewPurchaseReturnLine {
    NewPurchaseReturnLine {
        receipt_line_id,
        reel_id,
        return_qty: d(qty),
        reason: "质量退货".into(),
    }
}

async fn seed_non_reel(
    ctx: &Context,
    qty: &str,
    cost: &str,
    quality: QualityStatus,
    reserved: &str,
    blocked: &str,
) -> (GoodsReceiptLine, BalanceKey) {
    let mut receipt = GoodsReceipt::new(
        ctx.tenant_id,
        ctx.organization_id,
        format!("GR-{}", new_id()),
        None,
        None,
        ctx.warehouse_id,
        None,
    );
    receipt.status = GoodsReceiptStatus::Posted;
    let line = GoodsReceiptLine {
        id: new_id(),
        tenant_id: ctx.tenant_id,
        goods_receipt_id: receipt.id,
        line_no: 1,
        purchase_order_line_id: None,
        sku_id: ctx.sku_id,
        reel_code: String::new(),
        lot_code: Some(format!("LOT-PR-{}", new_id())),
        received_length: Meters::positive(d(qty), "received_length").unwrap(),
        cost_value: cablepilot_core::domain::quantity::Money::new(d(cost), "cost").unwrap(),
        quality_status: quality,
    };
    let key = BalanceKey {
        tenant_id: ctx.tenant_id,
        organization_id: ctx.organization_id,
        warehouse_id: ctx.warehouse_id,
        location_id: None,
        sku_id: ctx.sku_id,
        reel_id: None,
        lot_code: line.lot_code.clone(),
        quality_status: quality.as_code().into(),
    };
    let balance = InventoryBalance {
        key: key.clone(),
        on_hand: d(qty),
        reserved: d(reserved),
        blocked: d(blocked),
        version: 0,
    };
    let mut tx = ctx.db.begin().await.unwrap();
    tx.insert_goods_receipt(&receipt, std::slice::from_ref(&line))
        .await
        .unwrap();
    tx.save_balance(&balance).await.unwrap();
    tx.commit().await.unwrap();
    (line, key)
}

async fn seed_reel(
    ctx: &Context,
    qty: &str,
    cost: &str,
    quality: QualityStatus,
) -> (GoodsReceiptLine, ReelId) {
    let (receipt, mut lines) = ctx
        .purchase
        .create_receipt(
            ctx.tenant_id,
            ctx.organization_id,
            None,
            ctx.warehouse_id,
            vec![NewGoodsReceiptLine {
                purchase_order_line_id: None,
                sku_id: ctx.sku_id,
                reel_code: format!("R-{}", new_id()),
                lot_code: Some("LOT-PR".into()),
                received_length: d(qty),
                cost_value: d(cost),
                quality_status: quality,
            }],
            None,
        )
        .await
        .unwrap();
    let postings = ctx
        .purchase
        .post_receipt(ctx.tenant_id, receipt.id, &format!("receipt-{}", new_id()))
        .await
        .unwrap();
    (lines.remove(0), postings.0[0].reel.id)
}

async fn create(
    ctx: &Context,
    lines: Vec<NewPurchaseReturnLine>,
) -> (PurchaseReturn, Vec<PurchaseReturnLine>) {
    ctx.purchase
        .create_return(
            ctx.tenant_id,
            ctx.organization_id,
            ctx.warehouse_id,
            lines,
            Some("测试退货".into()),
        )
        .await
        .unwrap()
}

async fn approve(ctx: &Context, id: DocumentId, version: i64) -> PurchaseReturn {
    ctx.purchase
        .submit_return_for_approval(ctx.tenant_id, id, version, None)
        .await
        .unwrap();
    ctx.purchase
        .approve_return(ctx.tenant_id, id, version, None)
        .await
        .unwrap()
}

async fn post(
    ctx: &Context,
    document: &PurchaseReturn,
    key: &str,
) -> cablepilot_core::services::purchase::PurchaseReturnPostResult {
    ctx.purchase
        .post_return(ctx.tenant_id, document.id, document.version, key, None)
        .await
        .unwrap()
}

/// 非盘号：精度、版本/状态机、跨租户、原成本、AP、幂等重放及改请求冲突。
pub async fn purchase_return_non_reel_contract(db: Arc<dyn Database>) {
    let ctx = context(db, "非盘号退货契约", false).await;
    let (source, key) = seed_non_reel(&ctx, "10", "1", QualityStatus::Released, "0", "0").await;

    for invalid in ["0", "-1", "1.0000001"] {
        assert!(ctx
            .purchase
            .create_return(
                ctx.tenant_id,
                ctx.organization_id,
                ctx.warehouse_id,
                vec![input(source.id, None, invalid)],
                None
            )
            .await
            .is_err());
    }
    assert!(ctx
        .purchase
        .create_return(
            ctx.tenant_id,
            ctx.organization_id,
            ctx.warehouse_id,
            vec![input(source.id, None, "11")],
            None
        )
        .await
        .is_err());

    let (mut document, lines) = create(&ctx, vec![input(source.id, None, "4")]).await;
    assert_eq!(document.status, PurchaseReturnStatus::Draft);
    assert_eq!(lines[0].unit_cost.value(), d("0.1"));
    assert_eq!(lines[0].cost_value.value(), d("0.4"));
    assert_eq!(
        ctx.purchase
            .get_return(ctx.tenant_id, document.id)
            .await
            .unwrap(),
        (document.clone(), lines.clone())
    );
    assert_eq!(
        ctx.purchase
            .list_returns(ctx.tenant_id)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(matches!(
        ctx.purchase
            .update_return(
                ctx.tenant_id,
                document.id,
                vec![input(source.id, None, "3")],
                None,
                999
            )
            .await,
        Err(AppError::Conflict(_))
    ));
    let (updated, updated_lines) = ctx
        .purchase
        .update_return(
            ctx.tenant_id,
            document.id,
            vec![input(source.id, None, "3")],
            None,
            document.version,
        )
        .await
        .unwrap();
    document = updated;
    assert_eq!(document.version, 2);
    assert_eq!(updated_lines[0].return_qty.value(), d("3"));

    let other = isolated_context(db_for_ctx(&ctx), "跨租户退货契约", false).await;
    assert_ne!(other.tenant_id, ctx.tenant_id);
    assert!(matches!(
        other
            .purchase
            .create_return(
                other.tenant_id,
                other.organization_id,
                other.warehouse_id,
                vec![input(source.id, None, "1")],
                None
            )
            .await,
        Err(AppError::NotFound(_))
    ));
    assert!(matches!(
        ctx.purchase.get_return(other.tenant_id, document.id).await,
        Err(AppError::NotFound(_))
    ));

    assert!(ctx
        .purchase
        .post_return(
            ctx.tenant_id,
            document.id,
            document.version,
            "draft-post",
            None
        )
        .await
        .is_err());
    document = approve(&ctx, document.id, document.version).await;
    assert_eq!(document.version, 3);
    assert!(ctx
        .purchase
        .cancel_return(ctx.tenant_id, document.id, document.version, None)
        .await
        .is_err());
    assert!(ctx
        .purchase
        .update_return(
            ctx.tenant_id,
            document.id,
            vec![input(source.id, None, "2")],
            None,
            document.version
        )
        .await
        .is_err());
    let result = post(&ctx, &document, "non-reel-post").await;
    assert_eq!(result.total_amount, d("0.3"));
    assert_eq!(result.credit_note.amount.value(), d("-0.3"));
    assert_eq!(result.credit_note.direction, FinanceDirection::Payable);
    assert_eq!(result.document.status, PurchaseReturnStatus::Posted);
    assert_eq!(result.document.version, 4);
    assert_eq!(
        ctx.db.get_balance(&key).await.unwrap().unwrap().on_hand,
        d("7")
    );
    assert_eq!(post(&ctx, &document, "non-reel-post").await, result);
    assert!(matches!(
        ctx.purchase
            .post_return(
                ctx.tenant_id,
                document.id,
                document.version - 1,
                "non-reel-post",
                None
            )
            .await,
        Err(AppError::Conflict(_))
    ));
    assert!(matches!(
        ctx.purchase
            .post_return(
                ctx.tenant_id,
                document.id,
                document.version,
                "non-reel-other-key",
                None
            )
            .await,
        Err(AppError::Conflict(_))
    ));
    assert!(ctx
        .purchase
        .cancel_return(ctx.tenant_id, document.id, result.document.version, None)
        .await
        .is_err());
    let documents = ctx.db.list_finance_documents(ctx.tenant_id).await.unwrap();
    assert_eq!(documents.len(), 1);
    assert_eq!(documents[0].amount.value(), d("-0.3"));

    // 已退 3 后最多再退 7；超退在创建时拒绝，余额与 AP 不重复。
    assert!(ctx
        .purchase
        .create_return(
            ctx.tenant_id,
            ctx.organization_id,
            ctx.warehouse_id,
            vec![input(source.id, None, "8")],
            None
        )
        .await
        .is_err());

    let (cancelled, _) = create(&ctx, vec![input(source.id, None, "1")]).await;
    let cancelled = ctx
        .purchase
        .cancel_return(ctx.tenant_id, cancelled.id, cancelled.version, None)
        .await
        .unwrap();
    assert_eq!(cancelled.status, PurchaseReturnStatus::Cancelled);
    assert!(ctx
        .purchase
        .cancel_return(ctx.tenant_id, cancelled.id, cancelled.version, None)
        .await
        .is_err());
}

// Arc<dyn Database> 不能克隆底层所有权，测试里的第二服务直接复用同一 Arc。
fn db_for_ctx(ctx: &Context) -> Arc<dyn Database> {
    ctx.db.clone()
}

/// 盘号：按原收成本累计比例分摊，尾差归最后一笔；预留盘不能退，释放后可退。
pub async fn purchase_return_reel_cost_and_reservation_contract(db: Arc<dyn Database>) {
    let ctx = context(db, "盘号退货成本契约", true).await;
    let (source, reel_id) = seed_reel(&ctx, "3", "10", QualityStatus::Released).await;
    let expected_costs = ["3.333333", "3.333334", "3.333333"];
    let mut document = create(&ctx, vec![input(source.id, Some(reel_id), "1")])
        .await
        .0;
    for (index, expected_cost) in expected_costs.iter().enumerate() {
        if index > 0 {
            document = create(&ctx, vec![input(source.id, Some(reel_id), "1")])
                .await
                .0;
        }
        document = approve(&ctx, document.id, document.version).await;
        let result = post(&ctx, &document, &format!("reel-return-{index}")).await;
        assert_eq!(
            result.total_amount,
            d(expected_cost),
            "第 {index} 笔采购退货成本"
        );
        assert_eq!(result.lines[0].cost_value.value(), d(expected_cost));
        assert!(result.postings[0].reel.is_some());
    }
    let reel = ctx
        .db
        .get_reel(ctx.tenant_id, reel_id)
        .await
        .unwrap()
        .unwrap();
    assert!(reel.remaining_length.value().is_zero());
    assert!(reel.remaining_cost_value.value().is_zero());
    assert_eq!(reel.version, 4);
    assert_eq!(
        ctx.inventory
            .reel_history(ctx.tenant_id, reel_id)
            .await
            .unwrap()
            .len(),
        4
    );
    let ap = ctx.db.list_finance_documents(ctx.tenant_id).await.unwrap();
    assert_eq!(ap.len(), 4);
    // 原收货应付 +10，三笔退货恰好冲减 -10，AP 净额为零。
    assert_eq!(
        ap.iter()
            .map(|d| d.amount.value())
            .sum::<rust_decimal::Decimal>(),
        d("0")
    );

    let (source2, reel2) = seed_reel(&ctx, "5", "50", QualityStatus::Released).await;
    let document = approve(
        &ctx,
        create(&ctx, vec![input(source2.id, Some(reel2), "1")])
            .await
            .0
            .id,
        1,
    )
    .await;
    ctx.inventory
        .reserve_reel(ReserveReelCommand {
            tenant_id: ctx.tenant_id,
            organization_id: ctx.organization_id,
            reel_id: reel2,
            length_m: d("1"),
            order_id: new_id(),
            idempotency_key: "return-reserve".into(),
            actor_user_id: None,
        })
        .await
        .unwrap();
    assert!(ctx
        .purchase
        .post_return(
            ctx.tenant_id,
            document.id,
            document.version,
            "reserved-post",
            None
        )
        .await
        .is_err());
    assert_eq!(
        ctx.db
            .get_reel(ctx.tenant_id, reel2)
            .await
            .unwrap()
            .unwrap()
            .remaining_length
            .value(),
        d("5")
    );
    ctx.inventory
        .release_reel_reservation(ReleaseReservationCommand {
            tenant_id: ctx.tenant_id,
            organization_id: ctx.organization_id,
            reel_id: reel2,
            length_m: d("1"),
            order_id: new_id(),
            idempotency_key: "return-release".into(),
            actor_user_id: None,
        })
        .await
        .unwrap();
    let result = ctx
        .purchase
        .post_return(
            ctx.tenant_id,
            document.id,
            document.version,
            "reserved-post",
            None,
        )
        .await
        .unwrap();
    assert_eq!(result.total_amount, d("10"));
}

/// 非盘号待检/冻结/预留均不可退；质量与原收货不一致的来源也不能过账。
pub async fn purchase_return_stock_constraints_contract(db: Arc<dyn Database>) {
    for (name, quality, reserved, blocked) in [
        ("待检退货", QualityStatus::Pending, "0", "0"),
        ("冻结退货", QualityStatus::Released, "0", "1"),
        ("预留退货", QualityStatus::Released, "1", "0"),
    ] {
        let ctx = context(db.clone(), name, false).await;
        let (source, key) = seed_non_reel(&ctx, "5", "50", quality, reserved, blocked).await;
        let (document, _) = create(&ctx, vec![input(source.id, None, "1")]).await;
        let approved = approve(&ctx, document.id, document.version).await;
        assert!(ctx
            .purchase
            .post_return(
                ctx.tenant_id,
                approved.id,
                approved.version,
                "blocked-return",
                None
            )
            .await
            .is_err());
        assert_eq!(
            ctx.db.get_balance(&key).await.unwrap().unwrap().on_hand,
            d("5")
        );
        assert!(ctx
            .db
            .list_finance_documents(ctx.tenant_id)
            .await
            .unwrap()
            .is_empty());
    }

    let ctx = context(db, "隔离退货", true).await;
    let (source, reel) = seed_reel(&ctx, "5", "50", QualityStatus::Quarantined).await;
    let (document, _) = create(&ctx, vec![input(source.id, Some(reel), "1")]).await;
    let approved = approve(&ctx, document.id, document.version).await;
    assert!(ctx
        .purchase
        .post_return(
            ctx.tenant_id,
            approved.id,
            approved.version,
            "quality-return",
            None
        )
        .await
        .is_err());
    assert_eq!(
        ctx.db
            .get_reel(ctx.tenant_id, reel)
            .await
            .unwrap()
            .unwrap()
            .remaining_length
            .value(),
        d("5")
    );
}

/// 多行过账中后续行失败必须回滚前行库存、累计退货、状态与应付；并发超退只能成功一笔。
pub async fn purchase_return_rollback_and_concurrency_contract(db: Arc<dyn Database>) {
    let ctx = context(db, "退货回滚契约", false).await;
    let (source_a, key_a) =
        seed_non_reel(&ctx, "10", "10", QualityStatus::Released, "0", "0").await;
    let (source_b, key_b) = seed_non_reel(&ctx, "2", "10", QualityStatus::Released, "1", "0").await;
    assert!(
        source_a.id < source_b.id,
        "有效来源行须先过账以验证事务回滚"
    );
    let (document, _) = create(
        &ctx,
        vec![input(source_a.id, None, "2"), input(source_b.id, None, "2")],
    )
    .await;
    let approved = approve(&ctx, document.id, document.version).await;
    assert!(ctx
        .purchase
        .post_return(
            ctx.tenant_id,
            approved.id,
            approved.version,
            "rollback-return",
            None
        )
        .await
        .is_err());
    assert_eq!(
        ctx.purchase
            .get_return(ctx.tenant_id, document.id)
            .await
            .unwrap()
            .0
            .status,
        PurchaseReturnStatus::Approved
    );
    assert_eq!(
        ctx.db.get_balance(&key_a).await.unwrap().unwrap().on_hand,
        d("10")
    );
    assert_eq!(
        ctx.db.get_balance(&key_b).await.unwrap().unwrap().on_hand,
        d("2")
    );
    assert!(ctx
        .db
        .list_finance_documents(ctx.tenant_id)
        .await
        .unwrap()
        .is_empty());

    // 同一租户并发超退只能成功一笔。
    let race_ctx = context(db_for_ctx(&ctx), "退货并发契约", false).await;
    let (race_source, race_key) =
        seed_non_reel(&race_ctx, "10", "10", QualityStatus::Released, "0", "0").await;
    let a = approve(
        &race_ctx,
        create(&race_ctx, vec![input(race_source.id, None, "6")])
            .await
            .0
            .id,
        1,
    )
    .await;
    let b = approve(
        &race_ctx,
        create(&race_ctx, vec![input(race_source.id, None, "6")])
            .await
            .0
            .id,
        1,
    )
    .await;
    let (ra, rb) = tokio::join!(
        race_ctx
            .purchase
            .post_return(race_ctx.tenant_id, a.id, a.version, "race-return-a", None),
        race_ctx
            .purchase
            .post_return(race_ctx.tenant_id, b.id, b.version, "race-return-b", None),
    );
    assert_eq!(usize::from(ra.is_ok()) + usize::from(rb.is_ok()), 1);
    assert!(matches!(
        if ra.is_err() { ra } else { rb },
        Err(AppError::Validation(_))
    ));
    assert_eq!(
        race_ctx
            .db
            .get_balance(&race_key)
            .await
            .unwrap()
            .unwrap()
            .on_hand,
        d("4")
    );
    let ap = race_ctx
        .db
        .list_finance_documents(race_ctx.tenant_id)
        .await
        .unwrap();
    assert_eq!(ap.len(), 1);
    assert_eq!(ap[0].amount.value(), d("-6"));
}
