//! #56 SQLite 货架、库位与同仓移库存储契约。

use super::{d, Database};
use cablepilot_core::domain::ids::{new_id, OrganizationId};
use cablepilot_core::domain::inventory::{BalanceKey, MovementKind};
use cablepilot_core::domain::location::{
    ReelLocationMove, ReelLocationMoveStatus, WarehouseLocation, WarehouseLocationId, WarehouseRack,
};
use cablepilot_core::domain::master::Warehouse;
use cablepilot_core::domain::quantity::Money;
use cablepilot_core::domain::reel::{CableReel, QualityStatus};
use cablepilot_core::services::inventory::ReceiveReelCommand;
use cablepilot_core::services::location::{
    CreateReelLocationMoveCommand, CreateWarehouseLocationCommand, CreateWarehouseRackCommand,
    PostReelLocationMoveCommand,
};
use cablepilot_core::services::{InventoryService, SetupService};
use cablepilot_core::AppError;
use rust_decimal::Decimal;
use std::sync::Arc;
use time::OffsetDateTime;
use uuid::Uuid;

struct Context {
    db: Arc<dyn Database>,
    inventory: InventoryService,
    tenant_id: Uuid,
    organization_id: OrganizationId,
    warehouse_id: Uuid,
    other_warehouse_id: Uuid,
    sku_id: Uuid,
    rack_id: Uuid,
    source_id: WarehouseLocationId,
    destination_id: WarehouseLocationId,
    foreign_id: WarehouseLocationId,
}

async fn create_location(
    inventory: &InventoryService,
    tenant_id: Uuid,
    organization_id: OrganizationId,
    warehouse_id: Uuid,
    rack_id: Uuid,
    parent_id: Option<WarehouseLocationId>,
    code: &str,
) -> WarehouseLocation {
    inventory
        .create_warehouse_location(CreateWarehouseLocationCommand {
            tenant_id,
            organization_id,
            warehouse_id,
            rack_id,
            parent_id,
            code: code.into(),
            name: code.into(),
            location_type: "storage".into(),
            picking_sequence: 100,
            is_active: true,
            idempotency_key: format!("location-{code}-{}", Uuid::now_v7()),
            actor_user_id: None,
        })
        .await
        .unwrap()
}

async fn context(db: Arc<dyn Database>) -> Context {
    let setup = SetupService::new(db.clone());
    let inventory = InventoryService::new(db.clone());
    let company = setup.create_company("库位移库契约").await.unwrap();
    let warehouse = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
    let other_warehouse = Warehouse {
        id: new_id(),
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        code: format!("WH-LOC-{}", Uuid::now_v7()),
        name: "库位跨仓测试仓".into(),
    };
    let mut tx = db.begin().await.unwrap();
    tx.insert_warehouse(&other_warehouse).await.unwrap();
    tx.commit().await.unwrap();
    let sku = setup
        .create_sku(company.tenant_id, "LOCATION-SKU", "库位测试电缆", true)
        .await
        .unwrap();
    let rack = inventory
        .create_warehouse_rack(CreateWarehouseRackCommand {
            tenant_id: company.tenant_id,
            organization_id: company.organization_id,
            warehouse_id: warehouse.id,
            code: "RACK-A".into(),
            name: "A 货架".into(),
            idempotency_key: "rack-a".into(),
            actor_user_id: None,
        })
        .await
        .unwrap();
    let parent = create_location(
        &inventory,
        company.tenant_id,
        company.organization_id,
        warehouse.id,
        rack.id,
        None,
        "A-00",
    )
    .await;
    let source = create_location(
        &inventory,
        company.tenant_id,
        company.organization_id,
        warehouse.id,
        rack.id,
        Some(parent.id),
        "A-01",
    )
    .await;
    let destination = create_location(
        &inventory,
        company.tenant_id,
        company.organization_id,
        warehouse.id,
        rack.id,
        Some(parent.id),
        "A-02",
    )
    .await;
    let foreign_rack = inventory
        .create_warehouse_rack(CreateWarehouseRackCommand {
            tenant_id: company.tenant_id,
            organization_id: company.organization_id,
            warehouse_id: other_warehouse.id,
            code: "RACK-B".into(),
            name: "B 货架".into(),
            idempotency_key: "rack-b".into(),
            actor_user_id: None,
        })
        .await
        .unwrap();
    let foreign = create_location(
        &inventory,
        company.tenant_id,
        company.organization_id,
        other_warehouse.id,
        foreign_rack.id,
        None,
        "B-01",
    )
    .await;
    Context {
        db,
        inventory,
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        warehouse_id: warehouse.id,
        other_warehouse_id: other_warehouse.id,
        sku_id: sku.id,
        rack_id: rack.id,
        source_id: source.id,
        destination_id: destination.id,
        foreign_id: foreign.id,
    }
}

async fn receive(ctx: &Context, code: &str) -> CableReel {
    ctx.inventory
        .receive_reel(ReceiveReelCommand {
            tenant_id: ctx.tenant_id,
            organization_id: ctx.organization_id,
            warehouse_id: ctx.warehouse_id,
            location_id: Some(ctx.source_id),
            sku_id: ctx.sku_id,
            reel_code: code.into(),
            lot_code: Some("LOT-LOCATION".into()),
            length_m: d("100"),
            cost_value: d("1234.56"),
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

fn reel_key(ctx: &Context, reel: &CableReel, location_id: Option<Uuid>) -> BalanceKey {
    BalanceKey {
        tenant_id: ctx.tenant_id,
        organization_id: ctx.organization_id,
        warehouse_id: ctx.warehouse_id,
        location_id,
        sku_id: reel.sku_id,
        reel_id: Some(reel.id),
        lot_code: reel.lot_code.clone(),
        quality_status: reel.quality_status.as_code().into(),
    }
}

fn create_move(
    ctx: &Context,
    reel: &CableReel,
    from: WarehouseLocationId,
    to: WarehouseLocationId,
    document_no: &str,
) -> CreateReelLocationMoveCommand {
    CreateReelLocationMoveCommand {
        tenant_id: ctx.tenant_id,
        organization_id: ctx.organization_id,
        warehouse_id: ctx.warehouse_id,
        document_no: document_no.into(),
        reel_id: reel.id,
        from_location_id: from,
        to_location_id: to,
        reason: "同仓整理".into(),
        created_by: new_id(),
        idempotency_key: format!("create-{document_no}"),
    }
}

fn post_move(
    ctx: &Context,
    movement: &ReelLocationMove,
    reel: &CableReel,
    key: &str,
) -> PostReelLocationMoveCommand {
    PostReelLocationMoveCommand {
        tenant_id: ctx.tenant_id,
        organization_id: ctx.organization_id,
        warehouse_id: ctx.warehouse_id,
        move_id: movement.id,
        expected_document_version: movement.version,
        expected_reel_version: reel.version,
        posted_by: new_id(),
        idempotency_key: key.into(),
    }
}

/// 货架/库位隔离、带库位入库、移库守恒、CAS 与失败回滚。
pub async fn sqlite_location_storage_contract(db: Arc<dyn Database>, db_path: &std::path::Path) {
    let ctx = context(db).await;

    assert_eq!(
        ctx.db
            .list_warehouse_racks(ctx.tenant_id, ctx.organization_id, ctx.warehouse_id)
            .await
            .unwrap()
            .len(),
        1
    );
    let locations = ctx
        .db
        .list_warehouse_locations(ctx.tenant_id, ctx.organization_id, ctx.warehouse_id)
        .await
        .unwrap();
    assert_eq!(locations.len(), 3);
    assert!(locations
        .iter()
        .any(|location| location.parent_id.is_some()));
    assert!(ctx
        .db
        .list_warehouse_racks(ctx.tenant_id, new_id(), ctx.warehouse_id)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        ctx.db
            .list_warehouse_locations(ctx.tenant_id, ctx.organization_id, ctx.other_warehouse_id)
            .await
            .unwrap()
            .len(),
        1
    );

    // 货架、父级和移库端点都必须处于同一租户/组织/仓库。
    let bad_rack =
        WarehouseRack::new(ctx.tenant_id, new_id(), ctx.warehouse_id, "RACK-OTHER-ORG").unwrap();
    let stored_rack = ctx
        .db
        .list_warehouse_racks(ctx.tenant_id, ctx.organization_id, ctx.warehouse_id)
        .await
        .unwrap()
        .remove(0);
    let mut tx = ctx.db.begin().await.unwrap();
    assert!(tx.insert_warehouse_rack(&bad_rack).await.is_err());
    let mut bad_location = WarehouseLocation::new(
        ctx.tenant_id,
        ctx.organization_id,
        ctx.warehouse_id,
        &stored_rack,
        "BAD-PARENT",
    )
    .unwrap();
    bad_location.parent_id = Some(ctx.foreign_id);
    assert!(tx.insert_warehouse_location(&bad_location).await.is_err());
    tx.commit().await.unwrap();

    let reel = receive(&ctx, "LOCATION-MOVE-OK").await;
    assert_eq!(reel.location_id, Some(ctx.source_id));
    let source_key = reel_key(&ctx, &reel, Some(ctx.source_id));
    let mut source = ctx.db.get_balance(&source_key).await.unwrap().unwrap();
    assert_eq!(source.on_hand, d("100"));
    assert!(source_key
        .dimension_key()
        .ends_with(&format!("|p={}", ctx.source_id)));
    // 直接构造冻结桶，验证移库完整搬迁 blocked，而不改变盘号数量。
    source.blocked = d("2");
    let mut tx = ctx.db.begin().await.unwrap();
    tx.save_balance(&source).await.unwrap();
    tx.commit().await.unwrap();

    let movement = ctx
        .inventory
        .create_reel_location_move(create_move(
            &ctx,
            &reel,
            ctx.source_id,
            ctx.destination_id,
            "MV-LOCATION-001",
        ))
        .await
        .unwrap();
    assert_eq!(
        ctx.db
            .get_reel_location_move(ctx.tenant_id, ctx.organization_id, movement.id)
            .await
            .unwrap()
            .unwrap(),
        movement
    );
    assert_eq!(
        ctx.db
            .list_reel_location_moves(ctx.tenant_id, ctx.organization_id)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(ctx
        .db
        .get_reel_location_move(ctx.tenant_id, new_id(), movement.id)
        .await
        .unwrap()
        .is_none());

    // 存储层版本 CAS：错误版本不能过账，且不能改动草稿。
    let mut wrong = movement.clone();
    wrong.status = ReelLocationMoveStatus::Posted;
    wrong.version += 1;
    wrong.posted_by = Some(new_id());
    wrong.posted_at = Some(OffsetDateTime::now_utc());
    wrong.updated_at = wrong.posted_at.unwrap();
    let mut tx = ctx.db.begin().await.unwrap();
    assert!(matches!(
        tx.update_reel_location_move(&wrong, movement.version - 1)
            .await,
        Err(AppError::Conflict(_))
    ));
    tx.commit().await.unwrap();

    let posted = ctx
        .inventory
        .post_reel_location_move(post_move(&ctx, &movement, &reel, "post-location-001"))
        .await
        .unwrap();
    assert_eq!(posted.reel.location_id, Some(ctx.destination_id));
    assert_eq!(posted.reel.version, reel.version + 1);
    assert_eq!(posted.movement.status, ReelLocationMoveStatus::Posted);
    assert_eq!(posted.movement.version, movement.version + 1);
    let source_after = ctx.db.get_balance(&source_key).await.unwrap().unwrap();
    let destination_key = reel_key(&ctx, &reel, Some(ctx.destination_id));
    let destination_after = ctx.db.get_balance(&destination_key).await.unwrap().unwrap();
    assert_eq!(source_after.on_hand, Decimal::ZERO);
    assert_eq!(source_after.reserved, Decimal::ZERO);
    assert_eq!(source_after.blocked, Decimal::ZERO);
    assert_eq!(destination_after.on_hand, d("100"));
    assert_eq!(destination_after.reserved, Decimal::ZERO);
    assert_eq!(destination_after.blocked, d("2"));

    let entries: Vec<_> = ctx
        .db
        .list_ledger_for_reel(ctx.tenant_id, reel.id)
        .await
        .unwrap()
        .into_iter()
        .filter(|entry| entry.source.doc_id == movement.id)
        .collect();
    assert_eq!(entries.len(), 2);
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry.quantity_delta)
            .sum::<Decimal>(),
        Decimal::ZERO
    );
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry.cost_delta.value())
            .sum::<Decimal>(),
        Decimal::ZERO
    );
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry.blocked_delta)
            .sum::<Decimal>(),
        Decimal::ZERO
    );
    assert!(entries.iter().any(|entry| {
        entry.kind == MovementKind::TransferOut && entry.key.location_id == Some(ctx.source_id)
    }));
    assert!(entries.iter().any(|entry| {
        entry.kind == MovementKind::TransferIn
            && entry.key.location_id == Some(ctx.destination_id)
            && entry.cost_delta == Money::new(d("1234.56"), "cost").unwrap()
    }));
    let event = ctx
        .db
        .list_reel_events(ctx.tenant_id, reel.id)
        .await
        .unwrap()
        .into_iter()
        .find(|event| event.source_document_id == movement.id)
        .unwrap();
    assert_eq!(event.from_location_id, Some(ctx.source_id));
    assert_eq!(event.to_location_id, Some(ctx.destination_id));

    let posted_reel = ctx
        .db
        .get_reel(ctx.tenant_id, reel.id)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        ctx.inventory
            .post_reel_location_move(post_move(
                &ctx,
                &posted.movement,
                &posted_reel,
                "post-location-duplicate"
            ))
            .await,
        Err(AppError::Conflict(_))
    ));

    // 跨仓与来源不符均在写入移库单前拒绝。
    assert!(ctx
        .inventory
        .create_reel_location_move(create_move(
            &ctx,
            &reel,
            ctx.source_id,
            ctx.foreign_id,
            "MV-CROSS-WAREHOUSE"
        ))
        .await
        .is_err());
    let second = receive(&ctx, "LOCATION-MOVE-ROLLBACK").await;
    let mismatch = ReelLocationMove::draft(
        ctx.tenant_id,
        ctx.organization_id,
        ctx.warehouse_id,
        "MV-WRONG-SOURCE",
        second.id,
        locations
            .iter()
            .find(|location| location.id == ctx.destination_id)
            .unwrap(),
        locations
            .iter()
            .find(|location| location.id == ctx.source_id)
            .unwrap(),
        "来源不符",
        new_id(),
        OffsetDateTime::now_utc(),
    )
    .unwrap();
    let mut tx = ctx.db.begin().await.unwrap();
    assert!(tx.insert_reel_location_move(&mismatch).await.is_err());
    tx.commit().await.unwrap();

    let rollback_move = ctx
        .inventory
        .create_reel_location_move(create_move(
            &ctx,
            &second,
            ctx.source_id,
            ctx.destination_id,
            "MV-ROLLBACK-001",
        ))
        .await
        .unwrap();
    // 强制事件写入失败：此时盘号、余额和两条流水已经写入，必须全部回滚。
    let raw = sqlx::SqlitePool::connect(&format!("sqlite://{}", db_path.display()))
        .await
        .unwrap();
    sqlx::query(
        "CREATE TRIGGER force_location_event_failure BEFORE INSERT ON reel_events \
         WHEN NEW.source_document_type = 'reel_location_move' \
         BEGIN SELECT RAISE(ABORT, 'forced relocation rollback'); END",
    )
    .execute(&raw)
    .await
    .unwrap();
    let second_source_key = reel_key(&ctx, &second, Some(ctx.source_id));
    let before = ctx
        .db
        .get_balance(&second_source_key)
        .await
        .unwrap()
        .unwrap();
    assert!(ctx
        .inventory
        .post_reel_location_move(post_move(
            &ctx,
            &rollback_move,
            &second,
            "post-location-rollback"
        ))
        .await
        .is_err());
    assert_eq!(
        ctx.db
            .get_reel(ctx.tenant_id, second.id)
            .await
            .unwrap()
            .unwrap(),
        second
    );
    assert_eq!(
        ctx.db
            .get_balance(&second_source_key)
            .await
            .unwrap()
            .unwrap(),
        before
    );
    assert!(ctx
        .db
        .get_balance(&reel_key(&ctx, &second, Some(ctx.destination_id)))
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        ctx.db
            .get_reel_location_move(ctx.tenant_id, ctx.organization_id, rollback_move.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        ReelLocationMoveStatus::Draft
    );
    assert_eq!(
        ctx.db
            .list_ledger_for_reel(ctx.tenant_id, second.id)
            .await
            .unwrap()
            .len(),
        1,
        "失败过账只能保留原有入库流水"
    );
}
