//! 销售交付快照与销售退货双库契约：待检隔离、原成本/原价、幂等、并发和全回滚。

use super::{d, AppError, Database};
use cablepilot_core::domain::ids::{new_id, DocumentId, TenantId};
use cablepilot_core::domain::inventory::{BalanceKey, InventoryBalance};
use cablepilot_core::domain::master::Company;
use cablepilot_core::domain::partner::PartnerType;
use cablepilot_core::domain::reel::{QualityStatus, ReelStatus};
use cablepilot_core::domain::sales::{
    DeliveryMode, NewSalesOrderLine, NewSalesReturnLine, SalesReturnStatus,
};
use cablepilot_core::services::inventory::{CutReelCommand, ReceiveReelCommand};
use cablepilot_core::services::{InventoryService, PartnerService, SalesService, SetupService};
use std::sync::Arc;

struct DeliveryContext {
    db: Arc<dyn Database>,
    sales: SalesService,
    inventory: InventoryService,
    tenant_id: TenantId,
    organization_id: cablepilot_core::domain::ids::OrganizationId,
    customer_id: cablepilot_core::domain::ids::PartnerId,
    warehouse_id: cablepilot_core::domain::ids::WarehouseId,
    sku_id: cablepilot_core::domain::ids::SkuId,
    reel_id: Option<cablepilot_core::domain::ids::ReelId>,
    order_id: DocumentId,
    delivery_line_id: DocumentId,
}

async fn delivery_context(
    db: Arc<dyn Database>,
    code: &str,
    reel_tracked: bool,
    ordered_qty: &str,
    delivered_qty: &str,
    reel_cost: &str,
    price: &str,
) -> DeliveryContext {
    let setup = SetupService::new(db.clone());
    let inventory = InventoryService::new(db.clone());
    let sales = SalesService::new(db.clone(), inventory.clone());
    let partners = PartnerService::new(db.clone());
    let company = setup.create_company(code).await.unwrap();
    let warehouse = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
    let sku = setup
        .create_sku(
            company.tenant_id,
            &format!("SKU-{code}"),
            code,
            reel_tracked,
        )
        .await
        .unwrap();
    let customer = partners
        .create_partner(
            company.tenant_id,
            &format!("CUST-{code}"),
            PartnerType::Customer,
            code,
            code,
            None,
            None,
            None,
            0,
            d("0"),
        )
        .await
        .unwrap();
    let reel_id = if reel_tracked {
        let reel = inventory
            .receive_reel(ReceiveReelCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                warehouse_id: warehouse.id,
                location_id: None,
                sku_id: sku.id,
                reel_code: format!("REEL-{code}"),
                lot_code: Some(format!("LOT-{code}")),
                length_m: d("100"),
                cost_value: d(reel_cost),
                quality_status: QualityStatus::Released,
                receipt_id: new_id(),
                line_no: 1,
                idempotency_key: format!("receive-{code}"),
                actor_user_id: None,
            })
            .await
            .unwrap()
            .reel
            .id;
        Some(reel)
    } else {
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
        let mut tx = db.begin().await.unwrap();
        tx.save_balance(&InventoryBalance {
            key,
            on_hand: d("100"),
            reserved: d("0"),
            blocked: d("0"),
            version: 0,
        })
        .await
        .unwrap();
        tx.commit().await.unwrap();
        None
    };
    let (order, lines) = sales
        .create_order(
            company.tenant_id,
            company.organization_id,
            customer.id,
            warehouse.id,
            vec![NewSalesOrderLine {
                sku_id: sku.id,
                ordered_qty: d(ordered_qty),
                unit_price: d(price),
            }],
            None,
        )
        .await
        .unwrap();
    sales
        .confirm_order(company.tenant_id, order.id, order.version)
        .await
        .unwrap();
    let mode = match reel_id {
        Some(reel_id) => DeliveryMode::Cut {
            reel_id,
            planned: d(delivered_qty),
            actual: d(delivered_qty),
            loss: d("0"),
            tolerance: d("0"),
        },
        None => DeliveryMode::Quantity,
    };
    sales
        .deliver_line(
            company.tenant_id,
            order.id,
            lines[0].id,
            mode.clone(),
            &format!("deliver-{code}"),
        )
        .await
        .unwrap();
    let (_, delivery_lines) = sales
        .list_deliveries(company.tenant_id, Some(order.id))
        .await
        .unwrap()
        .remove(0);
    DeliveryContext {
        db,
        sales,
        inventory,
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        customer_id: customer.id,
        warehouse_id: warehouse.id,
        sku_id: sku.id,
        reel_id,
        order_id: order.id,
        delivery_line_id: delivery_lines[0].id,
    }
}

async fn create_return(
    ctx: &DeliveryContext,
    qty: &str,
) -> Result<
    (
        cablepilot_core::domain::sales::SalesReturn,
        Vec<cablepilot_core::domain::sales::SalesReturnLine>,
    ),
    AppError,
> {
    ctx.sales
        .create_return(
            ctx.tenant_id,
            ctx.organization_id,
            ctx.customer_id,
            ctx.warehouse_id,
            vec![NewSalesReturnLine {
                delivery_line_id: ctx.delivery_line_id,
                return_qty: d(qty),
                reason: "客户退回".into(),
            }],
            None,
        )
        .await
}

async fn approve_and_post(ctx: &DeliveryContext, return_id: DocumentId, version: i64, key: &str) {
    let approved = ctx
        .sales
        .approve_return(ctx.tenant_id, return_id, version)
        .await
        .unwrap();
    ctx.sales
        .post_return(ctx.tenant_id, return_id, approved.version, key)
        .await
        .unwrap();
}

pub async fn sales_return_lifecycle_contract(db: Arc<dyn Database>) {
    let ctx = delivery_context(db, "RETURN-LIFECYCLE", true, "10", "10", "10000", "2").await;

    // 真实交付快照：原订单行、盘号、数量、成本、成交价、质量和幂等键均落库。
    let deliveries = ctx
        .sales
        .list_deliveries(ctx.tenant_id, Some(ctx.order_id))
        .await
        .unwrap();
    assert_eq!(deliveries.len(), 1);
    let (delivery, lines) = &deliveries[0];
    assert_eq!(lines.len(), 1);
    let line = &lines[0];
    assert_eq!(line.sales_order_id, ctx.order_id);
    assert_eq!(line.reel_id, ctx.reel_id);
    assert_eq!(line.delivered_qty.value(), d("10"));
    assert_eq!(line.loss_qty.value(), d("0"));
    assert_eq!(line.unit_cost.value(), d("100"));
    assert_eq!(line.cost_amount.value(), d("1000"));
    assert_eq!(line.unit_price.value(), d("2"));
    assert_eq!(line.sales_amount.value(), d("20"));
    assert_eq!(line.quality_status, "released");
    assert_eq!(delivery.idempotency_key, "deliver-RETURN-LIFECYCLE");
    assert!(line.receivable_document_id.is_some());

    // 旧交付幂等重放保持原 API 响应，不产生第二条交付明细/应收/库存流水。
    let mode = DeliveryMode::Cut {
        reel_id: ctx.reel_id.unwrap(),
        planned: d("10"),
        actual: d("10"),
        loss: d("0"),
        tolerance: d("0"),
    };
    let replay = ctx
        .sales
        .deliver_line(
            ctx.tenant_id,
            ctx.order_id,
            line.sales_order_line_id,
            mode.clone(),
            "deliver-RETURN-LIFECYCLE",
        )
        .await
        .unwrap();
    assert_eq!(replay, (d("10"), d("20")));
    assert_eq!(
        ctx.sales
            .list_deliveries(ctx.tenant_id, Some(ctx.order_id))
            .await
            .unwrap()
            .len(),
        1
    );

    // 正数、六位精度、超退和同一退货单重复交付行都在写库前拒绝。
    for invalid in ["0", "-1", "0.0000001", "10.000001"] {
        assert!(create_return(&ctx, invalid).await.is_err(), "{invalid}");
    }
    let duplicate = ctx
        .sales
        .create_return(
            ctx.tenant_id,
            ctx.organization_id,
            ctx.customer_id,
            ctx.warehouse_id,
            vec![
                NewSalesReturnLine {
                    delivery_line_id: ctx.delivery_line_id,
                    return_qty: d("1"),
                    reason: "重复行".into(),
                },
                NewSalesReturnLine {
                    delivery_line_id: ctx.delivery_line_id,
                    return_qty: d("1"),
                    reason: "重复行".into(),
                },
            ],
            None,
        )
        .await;
    assert!(duplicate.is_err());

    let other = Company {
        tenant_id: new_id(),
        organization_id: new_id(),
        name: "另一退货租户".into(),
    };
    let mut tx = ctx.db.begin().await.unwrap();
    tx.insert_company(&other).await.unwrap();
    tx.commit().await.unwrap();
    let cross_tenant = ctx
        .sales
        .create_return(
            other.tenant_id,
            other.organization_id,
            ctx.customer_id,
            ctx.warehouse_id,
            vec![NewSalesReturnLine {
                delivery_line_id: ctx.delivery_line_id,
                return_qty: d("1"),
                reason: "跨租户".into(),
            }],
            None,
        )
        .await;
    assert!(cross_tenant.is_err());
    assert!(ctx
        .sales
        .list_returns(other.tenant_id)
        .await
        .unwrap()
        .is_empty());

    // 草稿不可过账；版本冲突不产生库存或状态变化。
    let (cancelled, _) = create_return(&ctx, "2").await.unwrap();
    assert!(ctx
        .sales
        .post_return(ctx.tenant_id, cancelled.id, cancelled.version, "draft-post")
        .await
        .is_err());
    assert!(matches!(
        ctx.sales
            .approve_return(ctx.tenant_id, cancelled.id, cancelled.version + 1)
            .await,
        Err(AppError::Conflict(_))
    ));
    let cancelled = ctx
        .sales
        .cancel_return(ctx.tenant_id, cancelled.id, cancelled.version, None)
        .await
        .unwrap();
    assert_eq!(cancelled.status, SalesReturnStatus::Cancelled);
    assert!(ctx
        .sales
        .post_return(
            ctx.tenant_id,
            cancelled.id,
            cancelled.version,
            "cancelled-post"
        )
        .await
        .is_err());

    let (rejected, _) = create_return(&ctx, "2").await.unwrap();
    let rejected = ctx
        .sales
        .reject_return(
            ctx.tenant_id,
            rejected.id,
            rejected.version,
            "质量不符".into(),
        )
        .await
        .unwrap();
    assert_eq!(rejected.status, SalesReturnStatus::Rejected);
    assert!(ctx
        .sales
        .post_return(
            ctx.tenant_id,
            rejected.id,
            rejected.version,
            "rejected-post"
        )
        .await
        .is_err());

    let (returned, _) = create_return(&ctx, "6").await.unwrap();
    assert!(matches!(
        ctx.sales
            .approve_return(ctx.tenant_id, returned.id, returned.version + 1)
            .await,
        Err(AppError::Conflict(_))
    ));
    let approved = ctx
        .sales
        .approve_return(ctx.tenant_id, returned.id, returned.version)
        .await
        .unwrap();
    assert_eq!(approved.status, SalesReturnStatus::Approved);
    assert!(matches!(
        ctx.sales
            .post_return(
                ctx.tenant_id,
                returned.id,
                approved.version - 1,
                "stale-post"
            )
            .await,
        Err(AppError::Conflict(_))
    ));
    let posted = ctx
        .sales
        .post_return(
            ctx.tenant_id,
            returned.id,
            approved.version,
            "return-post-1",
        )
        .await
        .unwrap();
    assert_eq!(posted.status, SalesReturnStatus::Posted);
    assert!(posted.posted_at.is_some());

    let (_, posted_lines) = ctx
        .sales
        .list_returns(ctx.tenant_id)
        .await
        .unwrap()
        .into_iter()
        .find(|(stored, _)| stored.id == returned.id)
        .unwrap();
    let posted_line = &posted_lines[0];
    let child_id = posted_line.returned_reel_id.unwrap();
    assert!(posted_line.ledger_entry_id.is_some());
    assert_eq!(posted_line.cost_amount.value(), d("600"));
    assert_eq!(posted_line.credit_amount.value(), d("12"));
    assert_eq!(posted_line.original_unit_price.value(), d("2"));

    // 原盘保持放行状态不变；明确子盘为待检/隔离，余额全部 blocked、可用为零。
    let original = ctx
        .db
        .get_reel(ctx.tenant_id, ctx.reel_id.unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(original.quality_status, QualityStatus::Released);
    assert_eq!(original.remaining_length.value(), d("90"));
    let child = ctx
        .db
        .get_reel(ctx.tenant_id, child_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(child.parent_reel_id, Some(original.id));
    assert_eq!(child.quality_status, QualityStatus::Pending);
    assert_eq!(child.status, ReelStatus::Quarantined);
    assert_eq!(child.remaining_length.value(), d("6"));
    let pending_key = BalanceKey {
        tenant_id: ctx.tenant_id,
        organization_id: ctx.organization_id,
        warehouse_id: ctx.warehouse_id,
        location_id: child.location_id,
        sku_id: ctx.sku_id,
        reel_id: Some(child_id),
        lot_code: child.lot_code.clone(),
        quality_status: "pending".into(),
    };
    let pending = ctx.db.get_balance(&pending_key).await.unwrap().unwrap();
    assert_eq!(pending.on_hand, d("6"));
    assert_eq!(pending.blocked, d("6"));
    assert_eq!(pending.available(), d("0"));
    assert!(ctx
        .inventory
        .cut_reel(CutReelCommand {
            tenant_id: ctx.tenant_id,
            organization_id: ctx.organization_id,
            reel_id: child_id,
            planned_length_m: d("1"),
            actual_length_m: d("1"),
            loss_length_m: d("0"),
            tolerance_m: d("0"),
            issue_id: new_id(),
            idempotency_key: "cut-pending-return".into(),
            actor_user_id: None,
        })
        .await
        .is_err());

    let ledger = ctx
        .db
        .list_ledger_for_reel(ctx.tenant_id, child_id)
        .await
        .unwrap();
    assert_eq!(ledger.len(), 1);
    assert_eq!(ledger[0].quantity_delta, d("6"));
    assert_eq!(ledger[0].cost_delta.value(), d("600"));
    assert_eq!(ledger[0].blocked_delta, d("6"));
    assert_eq!(
        ctx.inventory
            .reel_history(ctx.tenant_id, child_id)
            .await
            .unwrap()
            .len(),
        1
    );

    // 同键重放不重复入库/贷项；同键改请求冲突；换键重复过账被状态机拒绝。
    let replay = ctx
        .sales
        .post_return(
            ctx.tenant_id,
            returned.id,
            approved.version,
            "return-post-1",
        )
        .await
        .unwrap();
    assert_eq!(replay, posted);
    assert!(matches!(
        ctx.sales
            .post_return(
                ctx.tenant_id,
                returned.id,
                approved.version + 1,
                "return-post-1"
            )
            .await,
        Err(AppError::Conflict(_))
    ));
    assert!(ctx
        .sales
        .post_return(
            ctx.tenant_id,
            returned.id,
            posted.version,
            "return-post-duplicate"
        )
        .await
        .is_err());
    assert_eq!(
        ctx.db
            .list_ledger_for_reel(ctx.tenant_id, child_id)
            .await
            .unwrap()
            .len(),
        1
    );
    let credits = ctx
        .db
        .list_sales_return_credits(ctx.tenant_id)
        .await
        .unwrap();
    assert_eq!(credits.len(), 1);
    assert_eq!(credits[0].amount.value(), d("12"));
    assert_eq!(credits[0].original_unit_price.value(), d("2"));
    assert_eq!(
        credits[0].original_receivable_id,
        line.receivable_document_id.unwrap()
    );

    let mut tx = ctx.db.begin().await.unwrap();
    let exposure = tx
        .sales_credit_exposure(ctx.tenant_id, ctx.customer_id, new_id())
        .await
        .unwrap();
    assert_eq!(exposure.open_receivable, d("8"));
    drop(tx);

    // 分次退货按累计比例结转，最后累计恢复全部原成本/原成交额，并拒绝超退。
    let (second, _) = create_return(&ctx, "4").await.unwrap();
    approve_and_post(&ctx, second.id, second.version, "return-post-2").await;
    assert!(create_return(&ctx, "0.000001").await.is_err());
    let (_, delivery_after) = ctx
        .sales
        .list_deliveries(ctx.tenant_id, Some(ctx.order_id))
        .await
        .unwrap()
        .remove(0);
    assert_eq!(delivery_after[0].returned_qty.value(), d("10"));
    assert_eq!(delivery_after[0].returned_cost.value(), d("1000"));
    assert_eq!(delivery_after[0].returned_credit.value(), d("20"));
    let credits = ctx
        .db
        .list_sales_return_credits(ctx.tenant_id)
        .await
        .unwrap();
    assert_eq!(
        credits
            .iter()
            .map(|c| c.amount.value())
            .sum::<rust_decimal::Decimal>(),
        d("20")
    );
    let mut tx = ctx.db.begin().await.unwrap();
    let exposure = tx
        .sales_credit_exposure(ctx.tenant_id, ctx.customer_id, new_id())
        .await
        .unwrap();
    assert_eq!(exposure.open_receivable, d("0"));
}

pub async fn sales_return_concurrency_contract(db: Arc<dyn Database>) {
    let ctx = delivery_context(db, "RETURN-RACE", true, "10", "10", "10000", "2").await;
    let (first, _) = create_return(&ctx, "6").await.unwrap();
    let (second, _) = create_return(&ctx, "6").await.unwrap();
    let first = ctx
        .sales
        .approve_return(ctx.tenant_id, first.id, first.version)
        .await
        .unwrap();
    let second = ctx
        .sales
        .approve_return(ctx.tenant_id, second.id, second.version)
        .await
        .unwrap();
    let first_sales = ctx.sales.clone();
    let second_sales = ctx.sales.clone();
    let tenant_id = ctx.tenant_id;
    let (first_result, second_result) = tokio::join!(
        first_sales.post_return(tenant_id, first.id, first.version, "race-return-1"),
        second_sales.post_return(tenant_id, second.id, second.version, "race-return-2"),
    );
    assert_eq!(
        usize::from(first_result.is_ok()) + usize::from(second_result.is_ok()),
        1,
        "并发过账最多成功一笔：{first_result:?} / {second_result:?}"
    );
    let (_, lines) = ctx
        .sales
        .list_deliveries(tenant_id, Some(ctx.order_id))
        .await
        .unwrap()
        .remove(0);
    assert_eq!(lines[0].returned_qty.value(), d("6"));
    assert_eq!(lines[0].returned_cost.value(), d("600"));
    assert_eq!(lines[0].returned_credit.value(), d("12"));
    assert_eq!(
        ctx.db
            .list_sales_return_credits(tenant_id)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(ctx.inventory.list_reels(tenant_id).await.unwrap().len(), 2);
}

pub async fn sales_return_full_rollback_contract(db: Arc<dyn Database>) {
    let ctx = delivery_context(db, "RETURN-ROLLBACK", true, "30", "20", "10000", "2").await;
    let second_reel = ctx
        .inventory
        .receive_reel(ReceiveReelCommand {
            tenant_id: ctx.tenant_id,
            organization_id: ctx.organization_id,
            warehouse_id: ctx.warehouse_id,
            location_id: None,
            sku_id: ctx.sku_id,
            reel_code: "REEL-RETURN-ROLLBACK-2".into(),
            lot_code: None,
            length_m: d("100"),
            cost_value: d("1000"),
            quality_status: QualityStatus::Released,
            receipt_id: new_id(),
            line_no: 2,
            idempotency_key: "receive-return-rollback-2".into(),
            actor_user_id: None,
        })
        .await
        .unwrap()
        .reel
        .id;
    let first_delivery = ctx
        .sales
        .list_deliveries(ctx.tenant_id, Some(ctx.order_id))
        .await
        .unwrap();
    let first_line_id = first_delivery[0].1[0].id;
    ctx.sales
        .deliver_line(
            ctx.tenant_id,
            ctx.order_id,
            first_line_order_line(&ctx, first_line_id).await,
            DeliveryMode::Cut {
                reel_id: second_reel,
                planned: d("10"),
                actual: d("10"),
                loss: d("0"),
                tolerance: d("0"),
            },
            "deliver-return-rollback-2",
        )
        .await
        .unwrap();
    let deliveries = ctx
        .sales
        .list_deliveries(ctx.tenant_id, Some(ctx.order_id))
        .await
        .unwrap();
    assert_eq!(deliveries.len(), 2);
    let (returned, _) = ctx
        .sales
        .create_return(
            ctx.tenant_id,
            ctx.organization_id,
            ctx.customer_id,
            ctx.warehouse_id,
            vec![
                NewSalesReturnLine {
                    delivery_line_id: deliveries[0].1[0].id,
                    return_qty: d("5"),
                    reason: "第一行".into(),
                },
                NewSalesReturnLine {
                    delivery_line_id: deliveries[1].1[0].id,
                    return_qty: d("5"),
                    reason: "第二行".into(),
                },
            ],
            None,
        )
        .await
        .unwrap();
    let returned = ctx
        .sales
        .approve_return(ctx.tenant_id, returned.id, returned.version)
        .await
        .unwrap();

    // 第二行原盘在过账前被外部核销/报废，制造第二行失败；第一行此前已写子盘/流水/余额/贷项。
    let mut scrapped = ctx
        .db
        .get_reel(ctx.tenant_id, second_reel)
        .await
        .unwrap()
        .unwrap();
    scrapped.status = ReelStatus::Scrapped;
    let old_version = scrapped.version;
    let mut tx = ctx.db.begin().await.unwrap();
    tx.update_reel(&scrapped, old_version).await.unwrap();
    tx.commit().await.unwrap();

    assert!(ctx
        .sales
        .post_return(
            ctx.tenant_id,
            returned.id,
            returned.version,
            "rollback-return"
        )
        .await
        .is_err());
    assert_eq!(
        ctx.inventory.list_reels(ctx.tenant_id).await.unwrap().len(),
        2
    );
    assert!(ctx
        .db
        .list_sales_return_credits(ctx.tenant_id)
        .await
        .unwrap()
        .is_empty());
    let deliveries = ctx
        .sales
        .list_deliveries(ctx.tenant_id, Some(ctx.order_id))
        .await
        .unwrap();
    assert!(deliveries
        .iter()
        .all(|(_, lines)| lines[0].returned_qty.is_zero()));
    let (stored_return, stored_lines) = ctx
        .sales
        .list_returns(ctx.tenant_id)
        .await
        .unwrap()
        .remove(0);
    assert_eq!(stored_return.status, SalesReturnStatus::Approved);
    assert!(stored_lines
        .iter()
        .all(|line| line.ledger_entry_id.is_none()));
    for original_reel in [ctx.reel_id.unwrap(), second_reel] {
        assert_eq!(
            ctx.db
                .list_ledger_for_reel(ctx.tenant_id, original_reel)
                .await
                .unwrap()
                .len(),
            2,
            "失败退货不得追加原盘流水"
        );
    }
}

async fn first_line_order_line(ctx: &DeliveryContext, delivery_line_id: DocumentId) -> DocumentId {
    ctx.sales
        .list_deliveries(ctx.tenant_id, Some(ctx.order_id))
        .await
        .unwrap()
        .iter()
        .flat_map(|(_, lines)| lines)
        .find(|line| line.id == delivery_line_id)
        .unwrap()
        .sales_order_line_id
}

pub async fn sales_return_non_reel_contract(db: Arc<dyn Database>) {
    let ctx = delivery_context(db, "RETURN-NON-REEL", false, "10", "10", "0", "2").await;
    let (returned, _) = create_return(&ctx, "3").await.unwrap();
    approve_and_post(&ctx, returned.id, returned.version, "non-reel-return").await;
    let key = BalanceKey {
        tenant_id: ctx.tenant_id,
        organization_id: ctx.organization_id,
        warehouse_id: ctx.warehouse_id,
        location_id: None,
        sku_id: ctx.sku_id,
        reel_id: None,
        lot_code: None,
        quality_status: "pending".into(),
    };
    let pending = ctx.db.get_balance(&key).await.unwrap().unwrap();
    assert_eq!(pending.on_hand, d("3"));
    assert_eq!(pending.blocked, d("3"));
    assert_eq!(pending.available(), d("0"));
    let released_key = BalanceKey {
        quality_status: "released".into(),
        ..key
    };
    assert_eq!(
        ctx.db
            .get_balance(&released_key)
            .await
            .unwrap()
            .unwrap()
            .on_hand,
        d("90")
    );
    assert_eq!(
        ctx.db
            .list_sales_return_credits(ctx.tenant_id)
            .await
            .unwrap()[0]
            .amount
            .value(),
        d("6")
    );
}

pub async fn sales_return_rounding_conservation_contract(db: Arc<dyn Database>) {
    let ctx = delivery_context(
        db,
        "RETURN-ROUNDING",
        true,
        "3",
        "3",
        "33.333333",
        "0.000001",
    )
    .await;
    let (first, _) = create_return(&ctx, "1").await.unwrap();
    approve_and_post(&ctx, first.id, first.version, "rounding-return-1").await;
    let (second, _) = create_return(&ctx, "2").await.unwrap();
    approve_and_post(&ctx, second.id, second.version, "rounding-return-2").await;
    let credits = ctx
        .db
        .list_sales_return_credits(ctx.tenant_id)
        .await
        .unwrap();
    assert_eq!(credits.len(), 2);
    assert_eq!(
        credits
            .iter()
            .map(|credit| credit.amount.value())
            .sum::<rust_decimal::Decimal>(),
        d("0.000003")
    );
    let (_, lines) = ctx
        .sales
        .list_deliveries(ctx.tenant_id, Some(ctx.order_id))
        .await
        .unwrap()
        .remove(0);
    assert_eq!(lines[0].returned_cost.value(), d("1"));
    assert_eq!(lines[0].returned_credit.value(), d("0.000003"));
}
