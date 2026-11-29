//! 仓库调拨单与独立在途库存的双库共用契约。

use cablepilot_core::domain::ids::{new_id, DocumentId, OrganizationId, TenantId, WarehouseId};
use cablepilot_core::domain::inventory::{BalanceKey, InventoryBalance, MovementKind};
use cablepilot_core::domain::inventory::{
    NewTransferOrderLine, SourceDocumentType, TransferOrderStatus,
};
use cablepilot_core::domain::master::{Company, Warehouse};
use cablepilot_core::domain::quantity::Money;
use cablepilot_core::domain::reel::{CableReel, QualityStatus, ReelStatus};
use cablepilot_core::repository::Database;
use cablepilot_core::services::inventory::{
    CloseTransferDifferenceCommand, CreateTransferOrderCommand, FreezeReelCommand,
    IssueWholeReelCommand, ReceiveReelCommand, ReceiveTransferLineCommand,
    ReleaseReservationCommand, ReserveReelCommand, TransferOrderCommand,
};
use cablepilot_core::services::{InventoryService, SetupService};
use cablepilot_core::AppError;
use rust_decimal::Decimal;
use std::str::FromStr;
use std::sync::Arc;
use uuid::Uuid;

fn d(value: &str) -> Decimal {
    Decimal::from_str(value).unwrap()
}

struct Context {
    db: Arc<dyn Database>,
    inventory: InventoryService,
    tenant_id: TenantId,
    organization_id: OrganizationId,
    source_warehouse_id: WarehouseId,
    destination_warehouse_id: WarehouseId,
    sku_id: Uuid,
}

async fn context(db: Arc<dyn Database>, name: &str, reel_tracked: bool) -> Context {
    let setup = SetupService::new(db.clone());
    let company = setup.create_company(name).await.unwrap();
    let source = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
    let destination = Warehouse {
        id: new_id(),
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        code: format!("WH-{}", Uuid::now_v7()),
        name: "调拨目的仓".into(),
    };
    let mut tx = db.begin().await.unwrap();
    tx.insert_warehouse(&destination).await.unwrap();
    tx.commit().await.unwrap();
    context_with_company(db, company, source, destination, reel_tracked).await
}

async fn isolated_context(db: Arc<dyn Database>, name: &str, reel_tracked: bool) -> Context {
    let company = Company {
        tenant_id: Uuid::now_v7(),
        organization_id: Uuid::now_v7(),
        name: name.into(),
    };
    let source = Warehouse {
        id: new_id(),
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        code: format!("WH-{}-SRC", Uuid::now_v7()),
        name: "隔离调拨来源仓".into(),
    };
    let destination = Warehouse {
        id: new_id(),
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        code: format!("WH-{}-DST", Uuid::now_v7()),
        name: "隔离调拨目的仓".into(),
    };
    let mut tx = db.begin().await.unwrap();
    tx.insert_company(&company).await.unwrap();
    tx.insert_warehouse(&source).await.unwrap();
    tx.insert_warehouse(&destination).await.unwrap();
    tx.commit().await.unwrap();
    context_with_company(db, company, source, destination, reel_tracked).await
}

async fn context_with_company(
    db: Arc<dyn Database>,
    company: Company,
    source: Warehouse,
    destination: Warehouse,
    reel_tracked: bool,
) -> Context {
    let setup = SetupService::new(db.clone());
    let sku = setup
        .create_sku(
            company.tenant_id,
            &format!("TR-{}", Uuid::now_v7()),
            "调拨契约商品",
            reel_tracked,
        )
        .await
        .unwrap();
    let inventory_db = db.clone();
    Context {
        db,
        inventory: InventoryService::new(inventory_db),
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        source_warehouse_id: source.id,
        destination_warehouse_id: destination.id,
        sku_id: sku.id,
    }
}

async fn receive_reel(ctx: &Context, quality: QualityStatus) -> CableReel {
    ctx.inventory
        .receive_reel(ReceiveReelCommand {
            tenant_id: ctx.tenant_id,
            organization_id: ctx.organization_id,
            warehouse_id: ctx.source_warehouse_id,
            location_id: None,
            sku_id: ctx.sku_id,
            reel_code: format!("TR-{}", Uuid::now_v7()),
            lot_code: Some("LOT-TR".into()),
            length_m: d("100"),
            cost_value: d("1000"),
            quality_status: quality,
            receipt_id: new_id(),
            line_no: 1,
            idempotency_key: format!("receive-{}", Uuid::now_v7()),
            actor_user_id: None,
        })
        .await
        .unwrap()
        .reel
}

fn reel_line(ctx: &Context, reel: &CableReel, line_no: i32) -> NewTransferOrderLine {
    NewTransferOrderLine {
        line_no,
        sku_id: ctx.sku_id,
        reel_id: Some(reel.id),
        lot_code: reel.lot_code.clone(),
        quality_status: reel.quality_status,
        quantity: reel.remaining_length.value(),
        unit_cost_value: Decimal::ZERO,
    }
}

async fn create(ctx: &Context, lines: Vec<NewTransferOrderLine>) -> DocumentId {
    ctx.inventory
        .create_transfer_order(CreateTransferOrderCommand {
            tenant_id: ctx.tenant_id,
            organization_id: ctx.organization_id,
            from_warehouse_id: ctx.source_warehouse_id,
            to_warehouse_id: ctx.destination_warehouse_id,
            note: Some("在途契约".into()),
            lines,
            idempotency_key: format!("create-{}", Uuid::now_v7()),
            actor_user_id: None,
        })
        .await
        .unwrap()
        .order
        .id
}

fn command(ctx: &Context, id: DocumentId, version: i64, key: &str) -> TransferOrderCommand {
    TransferOrderCommand {
        tenant_id: ctx.tenant_id,
        organization_id: ctx.organization_id,
        transfer_order_id: id,
        expected_version: version,
        idempotency_key: key.into(),
        actor_user_id: None,
    }
}

async fn approve(ctx: &Context, id: DocumentId) -> i64 {
    let draft = ctx
        .inventory
        .get_transfer_order(ctx.tenant_id, ctx.organization_id, id)
        .await
        .unwrap();
    ctx.inventory
        .submit_transfer_order(command(
            ctx,
            id,
            draft.order.version,
            &format!("submit-{id}"),
        ))
        .await
        .unwrap();
    let submitted = ctx
        .inventory
        .get_transfer_order(ctx.tenant_id, ctx.organization_id, id)
        .await
        .unwrap();
    ctx.inventory
        .approve_transfer_order(command(
            ctx,
            id,
            submitted.order.version,
            &format!("approve-{id}"),
        ))
        .await
        .unwrap()
        .order
        .version
}

fn reel_key(ctx: &Context, reel: &CableReel, warehouse_id: WarehouseId) -> BalanceKey {
    BalanceKey {
        tenant_id: ctx.tenant_id,
        organization_id: ctx.organization_id,
        warehouse_id,
        location_id: reel.location_id,
        sku_id: reel.sku_id,
        reel_id: Some(reel.id),
        lot_code: reel.lot_code.clone(),
        quality_status: reel.quality_status.as_code().into(),
    }
}

fn transit_key(ctx: &Context, reel: &CableReel) -> BalanceKey {
    BalanceKey::in_transit(
        ctx.tenant_id,
        ctx.organization_id,
        reel.sku_id,
        Some(reel.id),
        reel.lot_code.clone(),
        reel.quality_status.as_code().into(),
    )
}

async fn assert_transfer_conserved(ctx: &Context, id: DocumentId) {
    let entries: Vec<_> = ctx
        .db
        .list_ledger_for_document(ctx.tenant_id, id)
        .await
        .unwrap()
        .into_iter()
        .filter(|entry| entry.kind != MovementKind::TransferLoss)
        .collect();
    assert!(!entries.is_empty());
    assert!(entries
        .iter()
        .all(|entry| entry.source.doc_type == SourceDocumentType::TransferOrder));
    let quantity = entries
        .iter()
        .map(|entry| entry.quantity_delta)
        .sum::<Decimal>();
    let cost = entries
        .iter()
        .map(|entry| entry.cost_delta.value())
        .sum::<Decimal>();
    let blocked = entries
        .iter()
        .map(|entry| entry.blocked_delta)
        .sum::<Decimal>();
    assert_eq!(quantity, Decimal::ZERO, "调拨成对流水数量必须守恒");
    assert_eq!(cost, Decimal::ZERO, "调拨成对流水成本必须守恒");
    assert_eq!(blocked, Decimal::ZERO, "调拨成对流水冻结桶必须守恒");
}

/// 状态机、整盘不可拆收、多行独立收货、在途不可用与正常关闭。
pub async fn transfer_lifecycle_and_receipt_contract(db: Arc<dyn Database>) {
    let ctx = context(db, "整盘调拨契约", true).await;
    let first = receive_reel(&ctx, QualityStatus::Released).await;
    let second = receive_reel(&ctx, QualityStatus::Released).await;

    let cancelled = create(&ctx, vec![reel_line(&ctx, &first, 1)]).await;
    let draft = ctx
        .inventory
        .get_transfer_order(ctx.tenant_id, ctx.organization_id, cancelled)
        .await
        .unwrap();
    let cancelled_result = ctx
        .inventory
        .cancel_transfer_order(command(
            &ctx,
            cancelled,
            draft.order.version,
            &format!("cancel-{cancelled}"),
        ))
        .await
        .unwrap();
    assert_eq!(
        cancelled_result.order.status,
        TransferOrderStatus::Cancelled
    );
    assert!(ctx
        .inventory
        .approve_transfer_order(command(
            &ctx,
            cancelled,
            cancelled_result.order.version,
            "cancel-approve"
        ))
        .await
        .is_err());

    let id = create(
        &ctx,
        vec![reel_line(&ctx, &first, 1), reel_line(&ctx, &second, 2)],
    )
    .await;
    let approved_version = approve(&ctx, id).await;
    let shipped = ctx
        .inventory
        .ship_transfer_order(command(&ctx, id, approved_version, &format!("ship-{id}")))
        .await
        .unwrap();
    assert_eq!(shipped.order.status, TransferOrderStatus::Shipped);
    assert_eq!(shipped.remaining_in_transit, d("200"));
    for reel in [&first, &second] {
        assert_eq!(
            ctx.db
                .get_reel(ctx.tenant_id, reel.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            ReelStatus::InTransit
        );
        let source = ctx
            .db
            .get_balance(&reel_key(&ctx, reel, ctx.source_warehouse_id))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(source.on_hand, Decimal::ZERO);
        let transit = ctx
            .db
            .get_balance(&transit_key(&ctx, reel))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(transit.on_hand, d("100"));
    }
    assert!(
        ctx.inventory
            .issue_whole_reel(IssueWholeReelCommand {
                tenant_id: ctx.tenant_id,
                organization_id: ctx.organization_id,
                reel_id: first.id,
                issue_id: new_id(),
                idempotency_key: format!("issue-{}", Uuid::now_v7()),
                actor_user_id: None,
            })
            .await
            .is_err(),
        "在途盘号不能从来源仓再次出库"
    );
    assert_transfer_conserved(&ctx, id).await;

    let first_line = shipped
        .lines
        .iter()
        .find(|line| line.reel_id == Some(first.id))
        .unwrap();
    let second_line = shipped
        .lines
        .iter()
        .find(|line| line.reel_id == Some(second.id))
        .unwrap();
    assert!(
        ctx.inventory
            .receive_transfer_line(ReceiveTransferLineCommand {
                tenant_id: ctx.tenant_id,
                organization_id: ctx.organization_id,
                transfer_order_id: id,
                line_id: first_line.id,
                received_qty: d("50"),
                expected_version: shipped.order.version,
                idempotency_key: format!("split-{}", Uuid::now_v7()),
                actor_user_id: None,
            })
            .await
            .is_err(),
        "整盘行不能拆分收货"
    );

    let partial = ctx
        .inventory
        .receive_transfer_line(ReceiveTransferLineCommand {
            tenant_id: ctx.tenant_id,
            organization_id: ctx.organization_id,
            transfer_order_id: id,
            line_id: second_line.id,
            received_qty: d("100"),
            expected_version: shipped.order.version,
            idempotency_key: format!("receive-{id}-2"),
            actor_user_id: None,
        })
        .await
        .unwrap();
    assert_eq!(partial.order.status, TransferOrderStatus::PartiallyReceived);
    assert_eq!(partial.remaining_in_transit, d("100"));
    let destination_second = ctx
        .db
        .get_balance(&reel_key(&ctx, &second, ctx.destination_warehouse_id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(destination_second.on_hand, d("100"));

    let received = ctx
        .inventory
        .receive_transfer_line(ReceiveTransferLineCommand {
            tenant_id: ctx.tenant_id,
            organization_id: ctx.organization_id,
            transfer_order_id: id,
            line_id: first_line.id,
            received_qty: d("100"),
            expected_version: partial.order.version,
            idempotency_key: format!("receive-{id}-1"),
            actor_user_id: None,
        })
        .await
        .unwrap();
    assert_eq!(received.order.status, TransferOrderStatus::Received);
    assert_eq!(received.remaining_in_transit, Decimal::ZERO);
    for reel in [&first, &second] {
        let restored = ctx
            .db
            .get_reel(ctx.tenant_id, reel.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(restored.warehouse_id, ctx.destination_warehouse_id);
        assert_eq!(restored.status, ReelStatus::Available);
        let reconciliation = ctx
            .inventory
            .reconcile_reel(ctx.tenant_id, ctx.organization_id, reel.id)
            .await
            .unwrap();
        assert!(reconciliation.consistent);
    }
    assert_transfer_conserved(&ctx, id).await;
    let closed = ctx
        .inventory
        .close_transfer_order_with_difference(CloseTransferDifferenceCommand {
            tenant_id: ctx.tenant_id,
            organization_id: ctx.organization_id,
            transfer_order_id: id,
            reason: "全部收货，正常关闭".into(),
            approved_by: new_id(),
            expected_version: received.order.version,
            idempotency_key: format!("close-{id}"),
            actor_user_id: None,
        })
        .await
        .unwrap();
    assert_eq!(closed.order.status, TransferOrderStatus::Closed);
    assert!(!ctx
        .db
        .list_ledger_for_document(ctx.tenant_id, id)
        .await
        .unwrap()
        .iter()
        .any(|entry| entry.kind == MovementKind::TransferLoss));
    assert_eq!(
        ctx.db
            .list_audit_events(ctx.tenant_id, "transfer_order", id)
            .await
            .unwrap()
            .len(),
        7
    );
    assert!(ctx
        .db
        .list_outbox_events(
            ctx.tenant_id,
            "inventory.transfer_order_closed_with_difference"
        )
        .await
        .unwrap()
        .iter()
        .any(|event| event.payload["order"]["id"] == id.to_string()));
}

/// 非盘号部分收货、成本比例结转、超收拒绝、幂等重放/冲突与差异报损。
pub async fn transfer_quantity_idempotency_and_difference_contract(db: Arc<dyn Database>) {
    let ctx = context(db, "数量调拨契约", false).await;
    let key = BalanceKey {
        tenant_id: ctx.tenant_id,
        organization_id: ctx.organization_id,
        warehouse_id: ctx.source_warehouse_id,
        location_id: None,
        sku_id: ctx.sku_id,
        reel_id: None,
        lot_code: Some("LOT-Q".into()),
        quality_status: QualityStatus::Released.as_code().into(),
    };
    let mut tx = ctx.db.begin().await.unwrap();
    tx.save_balance(&InventoryBalance {
        key: key.clone(),
        on_hand: d("10"),
        reserved: Decimal::ZERO,
        blocked: Decimal::ZERO,
        version: 0,
    })
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let id = create(
        &ctx,
        vec![NewTransferOrderLine {
            line_no: 1,
            sku_id: ctx.sku_id,
            reel_id: None,
            lot_code: key.lot_code.clone(),
            quality_status: QualityStatus::Released,
            quantity: d("10"),
            unit_cost_value: d("2"),
        }],
    )
    .await;
    let version = approve(&ctx, id).await;
    let shipped = ctx
        .inventory
        .ship_transfer_order(command(&ctx, id, version, &format!("ship-{id}")))
        .await
        .unwrap();
    assert_eq!(
        ctx.db.get_balance(&key).await.unwrap().unwrap().on_hand,
        Decimal::ZERO
    );
    let transit = BalanceKey::in_transit(
        ctx.tenant_id,
        ctx.organization_id,
        ctx.sku_id,
        None,
        key.lot_code.clone(),
        key.quality_status.clone(),
    );
    assert_eq!(
        ctx.db.get_balance(&transit).await.unwrap().unwrap().on_hand,
        d("10")
    );
    let line_id = shipped.lines[0].id;
    let receive = ReceiveTransferLineCommand {
        tenant_id: ctx.tenant_id,
        organization_id: ctx.organization_id,
        transfer_order_id: id,
        line_id,
        received_qty: d("4"),
        expected_version: shipped.order.version,
        idempotency_key: format!("receive-{id}"),
        actor_user_id: None,
    };
    let received = ctx
        .inventory
        .receive_transfer_line(receive.clone())
        .await
        .unwrap();
    let replay = ctx
        .inventory
        .receive_transfer_line(receive.clone())
        .await
        .unwrap();
    assert_eq!(replay, received);
    let mut conflict = receive;
    conflict.received_qty = d("5");
    assert!(matches!(
        ctx.inventory.receive_transfer_line(conflict).await,
        Err(AppError::Conflict(_))
    ));
    assert!(ctx
        .inventory
        .receive_transfer_line(ReceiveTransferLineCommand {
            tenant_id: ctx.tenant_id,
            organization_id: ctx.organization_id,
            transfer_order_id: id,
            line_id,
            received_qty: d("7"),
            expected_version: received.order.version,
            idempotency_key: format!("over-{id}"),
            actor_user_id: None,
        })
        .await
        .is_err());
    assert_eq!(
        ctx.inventory
            .get_transfer_order(ctx.tenant_id, ctx.organization_id, id)
            .await
            .unwrap()
            .lines[0]
            .received_qty,
        d("4")
    );
    let destination = BalanceKey {
        warehouse_id: ctx.destination_warehouse_id,
        ..key
    };
    assert_eq!(
        ctx.db
            .get_balance(&destination)
            .await
            .unwrap()
            .unwrap()
            .on_hand,
        d("4")
    );
    assert_eq!(
        ctx.db.get_balance(&transit).await.unwrap().unwrap().on_hand,
        d("6")
    );
    assert_transfer_conserved(&ctx, id).await;
    let received = ctx
        .inventory
        .receive_transfer_line(ReceiveTransferLineCommand {
            tenant_id: ctx.tenant_id,
            organization_id: ctx.organization_id,
            transfer_order_id: id,
            line_id,
            received_qty: d("2"),
            expected_version: received.order.version,
            idempotency_key: format!("receive-second-{id}"),
            actor_user_id: None,
        })
        .await
        .unwrap();
    assert_eq!(received.remaining_in_transit, d("4"));
    assert_eq!(
        ctx.db
            .get_balance(&destination)
            .await
            .unwrap()
            .unwrap()
            .on_hand,
        d("6")
    );
    assert_eq!(
        ctx.db.get_balance(&transit).await.unwrap().unwrap().on_hand,
        d("4")
    );
    assert_transfer_conserved(&ctx, id).await;
    let closed = ctx
        .inventory
        .close_transfer_order_with_difference(CloseTransferDifferenceCommand {
            tenant_id: ctx.tenant_id,
            organization_id: ctx.organization_id,
            transfer_order_id: id,
            reason: "运输丢失剩余四米".into(),
            approved_by: new_id(),
            expected_version: received.order.version,
            idempotency_key: format!("close-{id}"),
            actor_user_id: None,
        })
        .await
        .unwrap();
    assert_eq!(closed.order.status, TransferOrderStatus::Closed);
    assert_eq!(closed.remaining_in_transit, Decimal::ZERO);
    assert_eq!(closed.lines[0].difference_qty, d("4"));
    assert_eq!(
        closed.lines[0].difference_cost_value,
        Money::new(d("8"), "difference").unwrap()
    );
    assert_eq!(
        ctx.db.get_balance(&transit).await.unwrap().unwrap().on_hand,
        Decimal::ZERO
    );
    let losses: Vec<_> = ctx
        .db
        .list_ledger_for_document(ctx.tenant_id, id)
        .await
        .unwrap()
        .into_iter()
        .filter(|entry| entry.kind == MovementKind::TransferLoss)
        .collect();
    assert_eq!(losses.len(), 1);
    assert_eq!(losses[0].quantity_delta, d("-4"));
    assert_eq!(losses[0].cost_delta.value(), d("-8"));
    assert_transfer_conserved(&ctx, id).await;
}

/// 冻结桶随整盘搬迁并恢复；预留盘号和非盘号预留/冻结桶必须拒绝发出。
pub async fn transfer_freeze_reservation_and_isolation_contract(db: Arc<dyn Database>) {
    let ctx = context(db.clone(), "调拨冻结预留契约", true).await;
    let frozen = receive_reel(&ctx, QualityStatus::Released).await;
    ctx.inventory
        .freeze_reel(FreezeReelCommand {
            tenant_id: ctx.tenant_id,
            organization_id: ctx.organization_id,
            reel_id: frozen.id,
            reason: "质量复核".into(),
            operation_id: new_id(),
            expected_version: frozen.version,
            idempotency_key: format!("freeze-{}", Uuid::now_v7()),
            actor_user_id: None,
        })
        .await
        .unwrap();
    let id = create(&ctx, vec![reel_line(&ctx, &frozen, 1)]).await;
    let version = approve(&ctx, id).await;
    let shipped = ctx
        .inventory
        .ship_transfer_order(command(&ctx, id, version, &format!("ship-{id}")))
        .await
        .unwrap();
    assert_eq!(shipped.lines[0].blocked_qty, d("100"));
    assert_eq!(
        ctx.db
            .get_balance(&transit_key(&ctx, &frozen))
            .await
            .unwrap()
            .unwrap()
            .blocked,
        d("100")
    );
    ctx.inventory
        .receive_transfer_line(ReceiveTransferLineCommand {
            tenant_id: ctx.tenant_id,
            organization_id: ctx.organization_id,
            transfer_order_id: id,
            line_id: shipped.lines[0].id,
            received_qty: d("100"),
            expected_version: shipped.order.version,
            idempotency_key: format!("receive-{id}"),
            actor_user_id: None,
        })
        .await
        .unwrap();
    let restored = ctx
        .db
        .get_reel(ctx.tenant_id, frozen.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(restored.status, ReelStatus::Frozen);
    assert_eq!(
        ctx.db
            .get_balance(&reel_key(&ctx, &frozen, ctx.destination_warehouse_id))
            .await
            .unwrap()
            .unwrap()
            .blocked,
        d("100")
    );
    assert_transfer_conserved(&ctx, id).await;

    let reserved = receive_reel(&ctx, QualityStatus::Released).await;
    let reservation_order = new_id();
    ctx.inventory
        .reserve_reel(ReserveReelCommand {
            tenant_id: ctx.tenant_id,
            organization_id: ctx.organization_id,
            reel_id: reserved.id,
            length_m: d("10"),
            order_id: reservation_order,
            idempotency_key: format!("reserve-{}", Uuid::now_v7()),
            actor_user_id: None,
        })
        .await
        .unwrap();
    let rejected = create(&ctx, vec![reel_line(&ctx, &reserved, 1)]).await;
    let version = approve(&ctx, rejected).await;
    let rejected_ship = command(&ctx, rejected, version, &format!("reject-{rejected}"));
    assert!(ctx
        .inventory
        .ship_transfer_order(rejected_ship.clone())
        .await
        .is_err());
    let unchanged = ctx
        .inventory
        .get_transfer_order(ctx.tenant_id, ctx.organization_id, rejected)
        .await
        .unwrap();
    assert_eq!(unchanged.order.status, TransferOrderStatus::Approved);
    assert_eq!(unchanged.lines[0].shipped_qty, Decimal::ZERO);
    assert!(ctx
        .db
        .list_ledger_for_document(ctx.tenant_id, rejected)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        ctx.db
            .list_audit_events(ctx.tenant_id, "transfer_order", rejected)
            .await
            .unwrap()
            .len(),
        3
    );
    assert_eq!(
        ctx.db
            .get_balance(&reel_key(&ctx, &reserved, ctx.source_warehouse_id))
            .await
            .unwrap()
            .unwrap()
            .on_hand,
        d("100")
    );
    ctx.inventory
        .release_reel_reservation(ReleaseReservationCommand {
            tenant_id: ctx.tenant_id,
            organization_id: ctx.organization_id,
            reel_id: reserved.id,
            length_m: d("10"),
            order_id: reservation_order,
            idempotency_key: format!("release-{}", Uuid::now_v7()),
            actor_user_id: None,
        })
        .await
        .unwrap();
    // 失败事务必须回滚幂等 claim；同一命令在解除预留后可以重新成功。
    assert!(ctx
        .inventory
        .ship_transfer_order(rejected_ship)
        .await
        .is_ok());

    for (label, reserved_qty, blocked_qty) in [("预留", "1", "0"), ("冻结", "0", "1")] {
        let bulk = context(db.clone(), &format!("非盘号{label}拒绝"), false).await;
        let bulk_key = BalanceKey {
            tenant_id: bulk.tenant_id,
            organization_id: bulk.organization_id,
            warehouse_id: bulk.source_warehouse_id,
            location_id: None,
            sku_id: bulk.sku_id,
            reel_id: None,
            lot_code: None,
            quality_status: QualityStatus::Released.as_code().into(),
        };
        let mut tx = bulk.db.begin().await.unwrap();
        tx.save_balance(&InventoryBalance {
            key: bulk_key.clone(),
            on_hand: d("10"),
            reserved: d(reserved_qty),
            blocked: d(blocked_qty),
            version: 0,
        })
        .await
        .unwrap();
        tx.commit().await.unwrap();
        let bulk_order = create(
            &bulk,
            vec![NewTransferOrderLine {
                line_no: 1,
                sku_id: bulk.sku_id,
                reel_id: None,
                lot_code: None,
                quality_status: QualityStatus::Released,
                quantity: d("10"),
                unit_cost_value: d("1"),
            }],
        )
        .await;
        let bulk_version = approve(&bulk, bulk_order).await;
        assert!(bulk
            .inventory
            .ship_transfer_order(command(
                &bulk,
                bulk_order,
                bulk_version,
                &format!("bulk-reject-{bulk_order}")
            ))
            .await
            .is_err());
        assert!(bulk
            .db
            .list_ledger_for_document(bulk.tenant_id, bulk_order)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            bulk.db
                .get_balance(&bulk_key)
                .await
                .unwrap()
                .unwrap()
                .on_hand,
            d("10")
        );
    }

    let other = isolated_context(db.clone(), "跨组织调拨隔离", true).await;
    assert_ne!(other.tenant_id, ctx.tenant_id);
    assert_ne!(other.organization_id, ctx.organization_id);
    assert!(ctx
        .inventory
        .get_transfer_order(other.tenant_id, other.organization_id, id)
        .await
        .is_err());
    assert!(ctx
        .inventory
        .list_transfer_orders(other.tenant_id, other.organization_id)
        .await
        .unwrap()
        .is_empty());
    assert!(ctx
        .inventory
        .create_transfer_order(CreateTransferOrderCommand {
            tenant_id: other.tenant_id,
            organization_id: ctx.organization_id,
            from_warehouse_id: other.source_warehouse_id,
            to_warehouse_id: other.destination_warehouse_id,
            note: None,
            lines: vec![reel_line(
                &other,
                &receive_reel(&other, QualityStatus::Released).await,
                1
            )],
            idempotency_key: format!("cross-{}", Uuid::now_v7()),
            actor_user_id: None,
        })
        .await
        .is_err());
}

/// 相同幂等键的并发收货只能成功一次，且余额和流水不重复。
pub async fn transfer_concurrent_receipt_contract(db: Arc<dyn Database>) {
    let ctx = context(db, "调拨并发收货契约", false).await;
    let key = BalanceKey {
        tenant_id: ctx.tenant_id,
        organization_id: ctx.organization_id,
        warehouse_id: ctx.source_warehouse_id,
        location_id: None,
        sku_id: ctx.sku_id,
        reel_id: None,
        lot_code: None,
        quality_status: QualityStatus::Released.as_code().into(),
    };
    let mut tx = ctx.db.begin().await.unwrap();
    tx.save_balance(&InventoryBalance {
        key: key.clone(),
        on_hand: d("5"),
        reserved: Decimal::ZERO,
        blocked: Decimal::ZERO,
        version: 0,
    })
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let id = create(
        &ctx,
        vec![NewTransferOrderLine {
            line_no: 1,
            sku_id: ctx.sku_id,
            reel_id: None,
            lot_code: None,
            quality_status: QualityStatus::Released,
            quantity: d("5"),
            unit_cost_value: d("1"),
        }],
    )
    .await;
    let version = approve(&ctx, id).await;
    let shipped = ctx
        .inventory
        .ship_transfer_order(command(&ctx, id, version, &format!("ship-{id}")))
        .await
        .unwrap();
    let cmd = ReceiveTransferLineCommand {
        tenant_id: ctx.tenant_id,
        organization_id: ctx.organization_id,
        transfer_order_id: id,
        line_id: shipped.lines[0].id,
        received_qty: d("5"),
        expected_version: shipped.order.version,
        idempotency_key: format!("race-{id}"),
        actor_user_id: None,
    };
    let left = {
        let inventory = ctx.inventory.clone();
        let cmd = cmd.clone();
        tokio::spawn(async move { inventory.receive_transfer_line(cmd).await })
    };
    let right = {
        let inventory = ctx.inventory.clone();
        tokio::spawn(async move { inventory.receive_transfer_line(cmd).await })
    };
    let results = [left.await.unwrap(), right.await.unwrap()];
    assert!(results.iter().all(|result| result.is_ok()), "{results:?}");
    let current = ctx
        .inventory
        .get_transfer_order(ctx.tenant_id, ctx.organization_id, id)
        .await
        .unwrap();
    assert_eq!(current.lines[0].received_qty, d("5"));
    assert_eq!(current.order.status, TransferOrderStatus::Received);
    let destination = BalanceKey {
        warehouse_id: ctx.destination_warehouse_id,
        ..key
    };
    assert_eq!(
        ctx.db
            .get_balance(&destination)
            .await
            .unwrap()
            .unwrap()
            .on_hand,
        d("5")
    );
    assert_eq!(
        ctx.db
            .list_ledger_for_document(ctx.tenant_id, id)
            .await
            .unwrap()
            .len(),
        4
    );
    assert_transfer_conserved(&ctx, id).await;
}
