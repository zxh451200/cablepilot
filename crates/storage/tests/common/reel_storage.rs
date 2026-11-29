//! 盘号移库与冻结/解冻的双库共用契约。

use super::{d, Database};
use cablepilot_core::domain::ids::{new_id, OrganizationId, TenantId, WarehouseId};
use cablepilot_core::domain::inventory::{BalanceKey, InventoryBalance, MovementKind};
use cablepilot_core::domain::master::{Company, Warehouse};
use cablepilot_core::domain::quantity::Meters;
use cablepilot_core::domain::reel::{CableReel, QualityStatus, ReelStatus};
use cablepilot_core::services::inventory::{
    CutReelCommand, FreezeReelCommand, IssueWholeReelCommand, ReceiveReelCommand,
    ReleaseReservationCommand, ReserveReelCommand, TransferReelCommand, UnfreezeReelCommand,
};
use cablepilot_core::services::{InventoryService, SetupService};
use cablepilot_core::AppError;
use std::sync::Arc;
use uuid::Uuid;

struct Context {
    db: Arc<dyn Database>,
    inventory: InventoryService,
    tenant_id: TenantId,
    organization_id: OrganizationId,
    source_warehouse_id: WarehouseId,
    destination_warehouse_id: WarehouseId,
    sku_id: Uuid,
}

async fn context(db: Arc<dyn Database>, name: &str) -> Context {
    let setup = SetupService::new(db.clone());
    let company = setup.create_company(name).await.unwrap();
    let source = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
    let destination = Warehouse {
        id: new_id(),
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        code: format!("WH-{}", Uuid::now_v7()),
        name: "目的仓".into(),
    };
    let mut tx = db.begin().await.unwrap();
    tx.insert_warehouse(&destination).await.unwrap();
    tx.commit().await.unwrap();
    let sku = setup
        .create_sku(
            company.tenant_id,
            &format!("REEL-{}", Uuid::now_v7()),
            "移库冻结测试电缆",
            true,
        )
        .await
        .unwrap();
    Context {
        db: db.clone(),
        inventory: InventoryService::new(db),
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        source_warehouse_id: source.id,
        destination_warehouse_id: destination.id,
        sku_id: sku.id,
    }
}

async fn receive(ctx: &Context, code: &str) -> CableReel {
    ctx.inventory
        .receive_reel(ReceiveReelCommand {
            tenant_id: ctx.tenant_id,
            organization_id: ctx.organization_id,
            warehouse_id: ctx.source_warehouse_id,
            location_id: None,
            sku_id: ctx.sku_id,
            reel_code: code.into(),
            lot_code: None,
            length_m: d("100"),
            cost_value: d("1000"),
            quality_status: QualityStatus::Released,
            receipt_id: new_id(),
            line_no: 1,
            idempotency_key: format!("receive-{code}"),
            actor_user_id: None,
        })
        .await
        .unwrap()
        .reel
}

fn balance_key(ctx: &Context, reel: &CableReel) -> BalanceKey {
    BalanceKey {
        tenant_id: ctx.tenant_id,
        organization_id: ctx.organization_id,
        warehouse_id: reel.warehouse_id,
        location_id: reel.location_id,
        sku_id: reel.sku_id,
        reel_id: Some(reel.id),
        lot_code: reel.lot_code.clone(),
        quality_status: reel.quality_status.as_code().into(),
    }
}

async fn balance(ctx: &Context, reel: &CableReel) -> InventoryBalance {
    ctx.db
        .get_balance(&balance_key(ctx, reel))
        .await
        .unwrap()
        .unwrap()
}

fn transfer(ctx: &Context, reel: &CableReel, to: WarehouseId) -> TransferReelCommand {
    TransferReelCommand {
        tenant_id: ctx.tenant_id,
        organization_id: ctx.organization_id,
        reel_id: reel.id,
        from_warehouse_id: reel.warehouse_id,
        to_warehouse_id: to,
        reason: "仓库整理".into(),
        transfer_id: new_id(),
        expected_version: reel.version,
        idempotency_key: format!("transfer-{}", Uuid::now_v7()),
        actor_user_id: None,
    }
}

fn freeze(ctx: &Context, reel: &CableReel) -> FreezeReelCommand {
    FreezeReelCommand {
        tenant_id: ctx.tenant_id,
        organization_id: ctx.organization_id,
        reel_id: reel.id,
        reason: "质量复核".into(),
        operation_id: new_id(),
        expected_version: reel.version,
        idempotency_key: format!("freeze-{}", Uuid::now_v7()),
        actor_user_id: None,
    }
}

fn unfreeze(ctx: &Context, reel: &CableReel) -> UnfreezeReelCommand {
    UnfreezeReelCommand {
        tenant_id: ctx.tenant_id,
        organization_id: ctx.organization_id,
        reel_id: reel.id,
        reason: "复核完成".into(),
        operation_id: new_id(),
        expected_version: reel.version,
        idempotency_key: format!("unfreeze-{}", Uuid::now_v7()),
        actor_user_id: None,
    }
}

async fn assert_consistent(ctx: &Context, reel: &CableReel) {
    let reconciliation = ctx
        .inventory
        .reconcile_reel(ctx.tenant_id, ctx.organization_id, reel.id)
        .await
        .unwrap();
    assert!(reconciliation.consistent, "{reconciliation:?}");
}

pub async fn reel_transfer_freeze_storage_contract(db: Arc<dyn Database>) {
    let ctx = context(db, "移库冻结契约测试公司").await;
    let reel = receive(&ctx, "TRANSFER-FREEZE-1").await;

    // 同仓、跨租户、过期版本都必须在写入前拒绝。
    let mut same = transfer(&ctx, &reel, ctx.source_warehouse_id);
    assert!(matches!(
        ctx.inventory.transfer_reel(same.clone()).await,
        Err(AppError::Validation(_))
    ));
    same.idempotency_key = format!("same-{}", Uuid::now_v7());
    assert!(ctx.inventory.transfer_reel(same).await.is_err());

    let other_company = Company {
        tenant_id: new_id(),
        organization_id: new_id(),
        name: "其他租户".into(),
    };
    let other_warehouse = Warehouse {
        id: new_id(),
        tenant_id: other_company.tenant_id,
        organization_id: other_company.organization_id,
        code: format!("OTHER-{}", Uuid::now_v7()),
        name: "其他租户仓库".into(),
    };
    let mut tx = ctx.db.begin().await.unwrap();
    tx.insert_company(&other_company).await.unwrap();
    tx.insert_warehouse(&other_warehouse).await.unwrap();
    tx.commit().await.unwrap();
    let mut cross_tenant = transfer(&ctx, &reel, other_warehouse.id);
    assert!(matches!(
        ctx.inventory.transfer_reel(cross_tenant.clone()).await,
        Err(AppError::Validation(_))
    ));
    cross_tenant.tenant_id = other_company.tenant_id;
    assert!(matches!(
        ctx.inventory.transfer_reel(cross_tenant).await,
        Err(AppError::NotFound(_))
    ));
    let mut wrong_organization = transfer(&ctx, &reel, ctx.destination_warehouse_id);
    wrong_organization.organization_id = other_company.organization_id;
    assert!(matches!(
        ctx.inventory.transfer_reel(wrong_organization).await,
        Err(AppError::Validation(_))
    ));

    let mut stale = transfer(&ctx, &reel, ctx.destination_warehouse_id);
    stale.expected_version = reel.version + 1;
    assert!(matches!(
        ctx.inventory.transfer_reel(stale).await,
        Err(AppError::Conflict(_))
    ));
    assert_eq!(
        ctx.db
            .get_reel(ctx.tenant_id, reel.id)
            .await
            .unwrap()
            .unwrap(),
        reel
    );

    // 即时移库：来源清零、目的仓接管，长度/成本/冻结桶守恒。
    let command = transfer(&ctx, &reel, ctx.destination_warehouse_id);
    let moved = ctx.inventory.transfer_reel(command.clone()).await.unwrap();
    assert_eq!(moved.reel.warehouse_id, ctx.destination_warehouse_id);
    assert_eq!(moved.transferred_m, d("100"));
    assert_eq!(moved.transferred_cost_value.value(), d("1000"));
    let old_key = balance_key(&ctx, &reel);
    let old_balance = ctx.db.get_balance(&old_key).await.unwrap().unwrap();
    assert_eq!(old_balance.on_hand, d("0"));
    assert_eq!(old_balance.reserved, d("0"));
    assert_eq!(old_balance.blocked, d("0"));
    let destination_balance = balance(&ctx, &moved.reel).await;
    assert_eq!(destination_balance.on_hand, d("100"));
    assert_eq!(destination_balance.available(), d("100"));

    let replay = ctx.inventory.transfer_reel(command.clone()).await.unwrap();
    assert_eq!(replay, moved);
    let mut conflict = command.clone();
    conflict.reason = "异载荷".into();
    assert!(matches!(
        ctx.inventory.transfer_reel(conflict).await,
        Err(AppError::Conflict(_))
    ));
    let ledger = ctx
        .db
        .list_ledger_for_reel(ctx.tenant_id, reel.id)
        .await
        .unwrap();
    let transfer_entries: Vec<_> = ledger
        .iter()
        .filter(|entry| {
            matches!(
                entry.kind,
                MovementKind::TransferOut | MovementKind::TransferIn
            )
        })
        .collect();
    assert_eq!(transfer_entries.len(), 2);
    assert_eq!(
        transfer_entries
            .iter()
            .map(|entry| entry.quantity_delta)
            .sum::<rust_decimal::Decimal>(),
        d("0")
    );
    assert_eq!(
        transfer_entries
            .iter()
            .map(|entry| entry.cost_delta.value())
            .sum::<rust_decimal::Decimal>(),
        d("0")
    );
    assert_eq!(
        transfer_entries[0].correlation_id,
        transfer_entries[1].correlation_id
    );
    let history = ctx
        .inventory
        .reel_history(ctx.tenant_id, reel.id)
        .await
        .unwrap();
    let transfer_event = history
        .iter()
        .find(|event| event.event_type == "transferred")
        .unwrap();
    assert_eq!(
        transfer_event.from_warehouse_id,
        Some(ctx.source_warehouse_id)
    );
    assert_eq!(
        transfer_event.to_warehouse_id,
        Some(ctx.destination_warehouse_id)
    );
    assert_eq!(transfer_event.reason.as_deref(), Some("仓库整理"));
    assert_consistent(&ctx, &moved.reel).await;

    // 冻结：零数量流水，blocked 增加 100；冻结盘不能预留或出库。
    let mut cross_tenant_freeze = freeze(&ctx, &moved.reel);
    cross_tenant_freeze.tenant_id = other_company.tenant_id;
    assert!(matches!(
        ctx.inventory.freeze_reel(cross_tenant_freeze).await,
        Err(AppError::NotFound(_))
    ));
    let mut wrong_organization_freeze = freeze(&ctx, &moved.reel);
    wrong_organization_freeze.organization_id = other_company.organization_id;
    assert!(matches!(
        ctx.inventory.freeze_reel(wrong_organization_freeze).await,
        Err(AppError::Validation(_))
    ));
    let mut stale_freeze = freeze(&ctx, &moved.reel);
    stale_freeze.expected_version += 1;
    assert!(matches!(
        ctx.inventory.freeze_reel(stale_freeze).await,
        Err(AppError::Conflict(_))
    ));
    let mut blank = freeze(&ctx, &moved.reel);
    blank.reason = "  ".into();
    assert!(matches!(
        ctx.inventory.freeze_reel(blank).await,
        Err(AppError::Validation(_))
    ));
    let freeze_command = freeze(&ctx, &moved.reel);
    let frozen = ctx
        .inventory
        .freeze_reel(freeze_command.clone())
        .await
        .unwrap();
    assert_eq!(frozen.reel.status, ReelStatus::Frozen);
    assert_eq!(frozen.blocked_length_m, d("100"));
    let frozen_balance = balance(&ctx, &frozen.reel).await;
    assert_eq!(frozen_balance.on_hand, d("100"));
    assert_eq!(frozen_balance.reserved, d("0"));
    assert_eq!(frozen_balance.blocked, d("100"));
    assert_eq!(frozen_balance.available(), d("0"));
    assert_eq!(
        ctx.inventory
            .freeze_reel(freeze_command.clone())
            .await
            .unwrap(),
        frozen
    );
    let mut freeze_conflict = freeze_command;
    freeze_conflict.reason = "不同原因".into();
    assert!(matches!(
        ctx.inventory.freeze_reel(freeze_conflict).await,
        Err(AppError::Conflict(_))
    ));
    assert!(ctx
        .inventory
        .freeze_reel(freeze(&ctx, &frozen.reel))
        .await
        .is_err());

    assert!(ctx
        .inventory
        .reserve_reel(ReserveReelCommand {
            tenant_id: ctx.tenant_id,
            organization_id: ctx.organization_id,
            reel_id: reel.id,
            length_m: d("1"),
            order_id: new_id(),
            idempotency_key: format!("reserve-frozen-{}", Uuid::now_v7()),
            actor_user_id: None,
        })
        .await
        .is_err());
    assert!(ctx
        .inventory
        .cut_reel(CutReelCommand {
            tenant_id: ctx.tenant_id,
            organization_id: ctx.organization_id,
            reel_id: reel.id,
            planned_length_m: d("1"),
            actual_length_m: d("1"),
            loss_length_m: d("0"),
            tolerance_m: d("0"),
            issue_id: new_id(),
            idempotency_key: format!("cut-frozen-{}", Uuid::now_v7()),
            actor_user_id: None,
        })
        .await
        .is_err());
    assert!(ctx
        .inventory
        .issue_whole_reel(IssueWholeReelCommand {
            tenant_id: ctx.tenant_id,
            organization_id: ctx.organization_id,
            reel_id: reel.id,
            issue_id: new_id(),
            idempotency_key: format!("whole-frozen-{}", Uuid::now_v7()),
            actor_user_id: None,
        })
        .await
        .is_err());
    assert_consistent(&ctx, &frozen.reel).await;

    let mut wrong_organization_unfreeze = unfreeze(&ctx, &frozen.reel);
    wrong_organization_unfreeze.organization_id = other_company.organization_id;
    assert!(matches!(
        ctx.inventory
            .unfreeze_reel(wrong_organization_unfreeze)
            .await,
        Err(AppError::Validation(_))
    ));
    let mut stale_unfreeze = unfreeze(&ctx, &frozen.reel);
    stale_unfreeze.expected_version += 1;
    assert!(matches!(
        ctx.inventory.unfreeze_reel(stale_unfreeze).await,
        Err(AppError::Conflict(_))
    ));
    let mut blank_unfreeze = unfreeze(&ctx, &frozen.reel);
    blank_unfreeze.reason = String::new();
    assert!(matches!(
        ctx.inventory.unfreeze_reel(blank_unfreeze).await,
        Err(AppError::Validation(_))
    ));
    let unfreeze_command = unfreeze(&ctx, &frozen.reel);
    let unfrozen = ctx
        .inventory
        .unfreeze_reel(unfreeze_command.clone())
        .await
        .unwrap();
    assert_eq!(unfrozen.reel.status, ReelStatus::Available);
    assert_eq!(balance(&ctx, &unfrozen.reel).await.blocked, d("0"));
    assert_eq!(balance(&ctx, &unfrozen.reel).await.available(), d("100"));
    assert_eq!(
        ctx.inventory
            .unfreeze_reel(unfreeze_command.clone())
            .await
            .unwrap(),
        unfrozen
    );
    let mut unfreeze_conflict = unfreeze_command;
    unfreeze_conflict.reason = "不同解冻原因".into();
    assert!(matches!(
        ctx.inventory.unfreeze_reel(unfreeze_conflict).await,
        Err(AppError::Conflict(_))
    ));
    let mut wrong_status = unfreeze(&ctx, &unfrozen.reel);
    wrong_status.expected_version = unfrozen.reel.version;
    assert!(ctx.inventory.unfreeze_reel(wrong_status).await.is_err());
    assert_consistent(&ctx, &unfrozen.reel).await;

    // 已预留 30：冻结量只能是 70，不能把预留再扣一次；解冻恢复 Reserved。
    let reserved = ctx
        .inventory
        .reserve_reel(ReserveReelCommand {
            tenant_id: ctx.tenant_id,
            organization_id: ctx.organization_id,
            reel_id: reel.id,
            length_m: d("30"),
            order_id: new_id(),
            idempotency_key: format!("reserve-30-{}", Uuid::now_v7()),
            actor_user_id: None,
        })
        .await
        .unwrap();
    assert_eq!(reserved.reserved_length_m, d("30"));
    let frozen_reserved = ctx
        .inventory
        .freeze_reel(freeze(&ctx, &reserved.reel))
        .await
        .unwrap();
    let reserved_balance = balance(&ctx, &frozen_reserved.reel).await;
    assert_eq!(reserved_balance.reserved, d("30"));
    assert_eq!(reserved_balance.blocked, d("70"));
    assert_eq!(reserved_balance.available(), d("0"));
    assert_consistent(&ctx, &frozen_reserved.reel).await;
    let unfrozen_reserved = ctx
        .inventory
        .unfreeze_reel(unfreeze(&ctx, &frozen_reserved.reel))
        .await
        .unwrap();
    assert_eq!(unfrozen_reserved.reel.status, ReelStatus::Reserved);
    assert_eq!(
        unfrozen_reserved.reel.available_length(),
        Meters::new(d("70"), "available").unwrap()
    );

    // 有预留的盘不能移库，避免订单预留仍指向旧仓。
    let mut reserved_transfer = transfer(&ctx, &unfrozen_reserved.reel, ctx.source_warehouse_id);
    assert!(ctx
        .inventory
        .transfer_reel(reserved_transfer.clone())
        .await
        .is_err());
    reserved_transfer.idempotency_key = format!("reserved-transfer-{}", Uuid::now_v7());
    assert!(ctx
        .inventory
        .transfer_reel(reserved_transfer)
        .await
        .is_err());
    ctx.inventory
        .release_reel_reservation(ReleaseReservationCommand {
            tenant_id: ctx.tenant_id,
            organization_id: ctx.organization_id,
            reel_id: reel.id,
            length_m: d("30"),
            order_id: new_id(),
            idempotency_key: format!("release-30-{}", Uuid::now_v7()),
            actor_user_id: None,
        })
        .await
        .unwrap();

    // 冻结盘允许实物移库，冻结桶随仓库搬迁，解冻后恢复可用。
    // 释放预留后版本已变化，重新读取当前盘。
    let current = ctx
        .db
        .get_reel(ctx.tenant_id, reel.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.reserved_length.value(), d("0"));
    let frozen_again = ctx
        .inventory
        .freeze_reel(freeze(&ctx, &current))
        .await
        .unwrap();
    let moved_frozen = ctx
        .inventory
        .transfer_reel(transfer(&ctx, &frozen_again.reel, ctx.source_warehouse_id))
        .await
        .unwrap();
    assert_eq!(moved_frozen.reel.status, ReelStatus::Frozen);
    assert_eq!(balance(&ctx, &moved_frozen.reel).await.blocked, d("100"));
    assert_eq!(balance(&ctx, &moved_frozen.reel).await.available(), d("0"));
    assert_consistent(&ctx, &moved_frozen.reel).await;
    ctx.inventory
        .unfreeze_reel(unfreeze(&ctx, &moved_frozen.reel))
        .await
        .unwrap();
    assert_consistent(
        &ctx,
        &ctx.db
            .get_reel(ctx.tenant_id, reel.id)
            .await
            .unwrap()
            .unwrap(),
    )
    .await;
}

pub async fn reel_transfer_freeze_concurrency_contract(db: Arc<dyn Database>) {
    let ctx = context(db, "移库冻结并发测试公司").await;

    // 同键并发只执行一次移库。
    let reel = receive(&ctx, "CONCURRENT-REPLAY").await;
    let command = transfer(&ctx, &reel, ctx.destination_warehouse_id);
    let (first, second) = tokio::join!(
        ctx.inventory.transfer_reel(command.clone()),
        ctx.inventory.transfer_reel(command.clone())
    );
    let first = first.unwrap();
    let second = second.unwrap();
    assert_eq!(first, second);
    assert_consistent(&ctx, &first.reel).await;

    // 同键异载荷并发只能成功一个。
    let reel = receive(&ctx, "CONCURRENT-CONFLICT").await;
    let command = transfer(&ctx, &reel, ctx.destination_warehouse_id);
    let mut changed = command.clone();
    changed.reason = "并发异载荷".into();
    let (first, second) = tokio::join!(
        ctx.inventory.transfer_reel(command.clone()),
        ctx.inventory.transfer_reel(changed)
    );
    assert_eq!(usize::from(first.is_ok()) + usize::from(second.is_ok()), 1);
    assert!(first.is_err() ^ second.is_err());
    let current = ctx
        .db
        .get_reel(ctx.tenant_id, reel.id)
        .await
        .unwrap()
        .unwrap();
    assert_consistent(&ctx, &current).await;

    // 冻结与预留竞争同一版本：只能一个成功；冻结获胜时预留必须失败。
    let reel = receive(&ctx, "CONCURRENT-FREEZE-RESERVE").await;
    let (frozen, reserved) = tokio::join!(
        ctx.inventory.freeze_reel(freeze(&ctx, &reel)),
        ctx.inventory.reserve_reel(ReserveReelCommand {
            tenant_id: ctx.tenant_id,
            organization_id: ctx.organization_id,
            reel_id: reel.id,
            length_m: d("30"),
            order_id: new_id(),
            idempotency_key: format!("race-reserve-{}", Uuid::now_v7()),
            actor_user_id: None,
        })
    );
    assert_eq!(
        usize::from(frozen.is_ok()) + usize::from(reserved.is_ok()),
        1
    );
    let current = ctx
        .db
        .get_reel(ctx.tenant_id, reel.id)
        .await
        .unwrap()
        .unwrap();
    if frozen.is_ok() {
        assert_eq!(current.status, ReelStatus::Frozen);
        assert_eq!(balance(&ctx, &current).await.blocked, d("100"));
    } else {
        assert_eq!(current.reserved_length.value(), d("30"));
    }
    assert_consistent(&ctx, &current).await;

    // 移库与冻结竞争同一版本：只能一个成功，且任一结果都可对账。
    let reel = receive(&ctx, "CONCURRENT-TRANSFER-FREEZE").await;
    let (moved, frozen) = tokio::join!(
        ctx.inventory
            .transfer_reel(transfer(&ctx, &reel, ctx.destination_warehouse_id)),
        ctx.inventory.freeze_reel(freeze(&ctx, &reel))
    );
    assert_eq!(usize::from(moved.is_ok()) + usize::from(frozen.is_ok()), 1);
    let current = ctx
        .db
        .get_reel(ctx.tenant_id, reel.id)
        .await
        .unwrap()
        .unwrap();
    if moved.is_ok() {
        assert_eq!(current.warehouse_id, ctx.destination_warehouse_id);
        assert_eq!(current.status, ReelStatus::Available);
    } else {
        assert_eq!(current.warehouse_id, ctx.source_warehouse_id);
        assert_eq!(current.status, ReelStatus::Frozen);
    }
    assert_consistent(&ctx, &current).await;
}
