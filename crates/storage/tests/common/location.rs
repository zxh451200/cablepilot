//! #56 货架、库位、同仓移库与盘号事件范围存储契约。

use super::{d, Database};
use cablepilot_core::domain::ids::{new_id, OrganizationId};
use cablepilot_core::domain::inventory::{BalanceKey, MovementKind};
use cablepilot_core::domain::location::{
    ReelLocationMove, ReelLocationMoveStatus, WarehouseLocation, WarehouseLocationId,
    WarehouseRack, WarehouseZoneType,
};
use cablepilot_core::domain::master::{Company, Warehouse};
use cablepilot_core::domain::quantity::Money;
use cablepilot_core::domain::reel::{CableReel, QualityStatus};
use cablepilot_core::domain::DomainError;
use cablepilot_core::repository::ReelEvent;
use cablepilot_core::services::inventory::ReceiveReelCommand;
use cablepilot_core::services::location::{
    CreateReelLocationMoveCommand, CreateWarehouseLocationCommand, CreateWarehouseRackCommand,
    CreateWarehouseZoneCommand, PostReelLocationMoveCommand, SetWarehouseZoneStatusCommand,
    UpdateWarehouseZoneCommand,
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
    zone_id: Uuid,
    foreign_zone_id: Uuid,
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

async fn create_zone(
    inventory: &InventoryService,
    tenant_id: Uuid,
    organization_id: OrganizationId,
    warehouse_id: Uuid,
    code: &str,
) -> cablepilot_core::domain::location::WarehouseZone {
    inventory
        .create_warehouse_zone(CreateWarehouseZoneCommand {
            tenant_id,
            organization_id,
            warehouse_id,
            code: code.into(),
            name: format!("{code} 区域"),
            zone_type: WarehouseZoneType::Normal,
            idempotency_key: format!("zone-{code}-{}", Uuid::now_v7()),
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
    let zone = create_zone(
        &inventory,
        company.tenant_id,
        company.organization_id,
        warehouse.id,
        "ZONE-A",
    )
    .await;
    let rack = inventory
        .create_warehouse_rack(CreateWarehouseRackCommand {
            tenant_id: company.tenant_id,
            organization_id: company.organization_id,
            warehouse_id: warehouse.id,
            zone_id: zone.id,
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
    let foreign_zone = create_zone(
        &inventory,
        company.tenant_id,
        company.organization_id,
        other_warehouse.id,
        "ZONE-B",
    )
    .await;
    let foreign_rack = inventory
        .create_warehouse_rack(CreateWarehouseRackCommand {
            tenant_id: company.tenant_id,
            organization_id: company.organization_id,
            warehouse_id: other_warehouse.id,
            zone_id: foreign_zone.id,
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
        zone_id: zone.id,
        foreign_zone_id: foreign_zone.id,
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

fn location_scope_event(
    ctx: &Context,
    reel: &CableReel,
    from_location_id: Option<WarehouseLocationId>,
    to_location_id: Option<WarehouseLocationId>,
) -> ReelEvent {
    ReelEvent {
        id: new_id(),
        tenant_id: ctx.tenant_id,
        reel_id: reel.id,
        event_type: "location_scope_probe".into(),
        source_document_type: "location_scope_test".into(),
        source_document_id: new_id(),
        length_delta_m: Decimal::ZERO,
        loss_length_m: Decimal::ZERO,
        reservation_id: None,
        reservation_delta_m: Decimal::ZERO,
        blocked_delta_m: Decimal::ZERO,
        from_warehouse_id: None,
        to_warehouse_id: None,
        from_location_id,
        to_location_id,
        reason: Some("库位范围回归".into()),
        actor_user_id: None,
        occurred_at: OffsetDateTime::UNIX_EPOCH,
    }
}

async fn foreign_tenant_location(ctx: &Context) -> WarehouseLocation {
    let company = Company {
        tenant_id: new_id(),
        organization_id: new_id(),
        name: "库位跨租户测试公司".into(),
    };
    let warehouse = Warehouse {
        id: new_id(),
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        code: format!("WH-LOC-FOREIGN-{}", Uuid::now_v7()),
        name: "库位跨租户测试仓".into(),
    };
    let mut tx = ctx.db.begin().await.unwrap();
    tx.insert_company(&company).await.unwrap();
    tx.insert_warehouse(&warehouse).await.unwrap();
    tx.commit().await.unwrap();
    let zone = create_zone(
        &ctx.inventory,
        company.tenant_id,
        company.organization_id,
        warehouse.id,
        "ZONE-FOREIGN",
    )
    .await;
    let rack = ctx
        .inventory
        .create_warehouse_rack(CreateWarehouseRackCommand {
            tenant_id: company.tenant_id,
            organization_id: company.organization_id,
            warehouse_id: warehouse.id,
            zone_id: zone.id,
            code: "RACK-FOREIGN".into(),
            name: "跨租户货架".into(),
            idempotency_key: format!("rack-foreign-{}", Uuid::now_v7()),
            actor_user_id: None,
        })
        .await
        .unwrap();
    create_location(
        &ctx.inventory,
        company.tenant_id,
        company.organization_id,
        warehouse.id,
        rack.id,
        None,
        "FOREIGN-01",
    )
    .await
}

async fn reel_event_location_scope_regression(ctx: &Context, reel: &CableReel) {
    let foreign_tenant = foreign_tenant_location(ctx).await;
    let before = ctx
        .db
        .list_reel_events(ctx.tenant_id, reel.id)
        .await
        .unwrap();
    let mut invalid_events = vec![
        location_scope_event(ctx, reel, Some(ctx.foreign_id), None),
        location_scope_event(ctx, reel, None, Some(ctx.foreign_id)),
        location_scope_event(ctx, reel, Some(ctx.foreign_id), Some(ctx.destination_id)),
        location_scope_event(ctx, reel, Some(ctx.source_id), Some(ctx.foreign_id)),
        location_scope_event(ctx, reel, Some(foreign_tenant.id), None),
        location_scope_event(ctx, reel, None, Some(foreign_tenant.id)),
    ];
    let mut wrong_reel_tenant = location_scope_event(ctx, reel, Some(ctx.source_id), None);
    wrong_reel_tenant.tenant_id = foreign_tenant.tenant_id;
    invalid_events.push(wrong_reel_tenant);

    // 合法事件先写入、非法事件随后失败，整个事务必须回滚。
    let atomic_valid = location_scope_event(ctx, reel, Some(ctx.source_id), None);
    let mut tx = ctx.db.begin().await.unwrap();
    tx.append_reel_event(&atomic_valid).await.unwrap();
    assert!(tx.append_reel_event(&invalid_events[0]).await.is_err());
    drop(tx);
    assert_eq!(
        ctx.db
            .list_reel_events(ctx.tenant_id, reel.id)
            .await
            .unwrap(),
        before,
        "非法库位事件必须回滚同一事务中的合法事件"
    );

    // 每个非空侧都要独立校验，不能因另一侧为 NULL 或合法而放行。
    for event in &invalid_events {
        let mut tx = ctx.db.begin().await.unwrap();
        assert!(
            tx.append_reel_event(event).await.is_err(),
            "非法库位事件不应写入: {event:?}"
        );
        // 不提交，避免不同数据库对错误后的事务状态产生差异。
    }

    let valid_events = vec![
        location_scope_event(ctx, reel, None, None),
        location_scope_event(ctx, reel, Some(ctx.source_id), None),
        location_scope_event(ctx, reel, None, Some(ctx.destination_id)),
        location_scope_event(ctx, reel, Some(ctx.source_id), Some(ctx.destination_id)),
    ];
    let mut tx = ctx.db.begin().await.unwrap();
    for event in &valid_events {
        tx.append_reel_event(event).await.unwrap();
    }
    tx.commit().await.unwrap();

    let after = ctx
        .db
        .list_reel_events(ctx.tenant_id, reel.id)
        .await
        .unwrap();
    assert_eq!(after.len(), before.len() + valid_events.len());
    for event in &valid_events {
        assert_eq!(
            after.iter().find(|stored| stored.id == event.id),
            Some(event),
            "合法单边、双边和无库位事件必须完整往返"
        );
    }
    for event in &invalid_events {
        assert!(after.iter().all(|stored| stored.id != event.id));
    }
}

/// 两种数据库共用的 reel_events 单边库位与范围校验回归。
pub async fn reel_event_location_scope_contract(db: Arc<dyn Database>) {
    let ctx = context(db).await;
    let reel = receive(&ctx, "LOCATION-EVENT-SCOPE").await;
    reel_event_location_scope_regression(&ctx, &reel).await;
}

/// 区域编码、树查询、幂等/CAS、停用守卫和货架/库位区域一致性契约。
pub async fn warehouse_zone_storage_contract(db: Arc<dyn Database>) {
    let ctx = context(db).await;

    let zones = ctx
        .db
        .list_warehouse_zones(ctx.tenant_id, ctx.organization_id, ctx.warehouse_id)
        .await
        .unwrap();
    assert_eq!(zones.len(), 1);
    assert_eq!(zones[0].id, ctx.zone_id);
    assert!(ctx
        .db
        .list_warehouse_zones(ctx.tenant_id, new_id(), ctx.warehouse_id)
        .await
        .unwrap()
        .is_empty());
    assert!(ctx
        .db
        .list_warehouse_zones(ctx.tenant_id, ctx.organization_id, ctx.other_warehouse_id)
        .await
        .unwrap()
        .iter()
        .all(|zone| zone.id == ctx.foreign_zone_id));

    let duplicate = ctx
        .inventory
        .create_warehouse_zone(CreateWarehouseZoneCommand {
            tenant_id: ctx.tenant_id,
            organization_id: ctx.organization_id,
            warehouse_id: ctx.warehouse_id,
            code: "ZONE-A".into(),
            name: "重复区域".into(),
            zone_type: WarehouseZoneType::Returns,
            idempotency_key: "zone-duplicate".into(),
            actor_user_id: None,
        })
        .await;
    assert!(
        matches!(
            duplicate,
            Err(AppError::Conflict(_)) | Err(AppError::Domain(DomainError::BalanceInvariant(_)))
        ),
        "{duplicate:?}"
    );

    let create = CreateWarehouseZoneCommand {
        tenant_id: ctx.tenant_id,
        organization_id: ctx.organization_id,
        warehouse_id: ctx.warehouse_id,
        code: "ZONE-STAGING".into(),
        name: "暂存区".into(),
        zone_type: WarehouseZoneType::Staging,
        idempotency_key: "zone-staging-create".into(),
        actor_user_id: None,
    };
    let staging = ctx
        .inventory
        .create_warehouse_zone(create.clone())
        .await
        .unwrap();
    assert_eq!(
        ctx.inventory.create_warehouse_zone(create).await.unwrap(),
        staging
    );

    let updated = ctx
        .inventory
        .update_warehouse_zone(UpdateWarehouseZoneCommand {
            tenant_id: ctx.tenant_id,
            organization_id: ctx.organization_id,
            warehouse_id: ctx.warehouse_id,
            zone_id: staging.id,
            name: "收货暂存区".into(),
            zone_type: WarehouseZoneType::Staging,
            expected_version: staging.version,
            idempotency_key: "zone-staging-update".into(),
            actor_user_id: None,
        })
        .await
        .unwrap();
    assert_eq!(updated.version, staging.version + 1);
    assert_eq!(updated.name, "收货暂存区");
    let stale = ctx
        .inventory
        .update_warehouse_zone(UpdateWarehouseZoneCommand {
            tenant_id: ctx.tenant_id,
            organization_id: ctx.organization_id,
            warehouse_id: ctx.warehouse_id,
            zone_id: staging.id,
            name: "过期更新".into(),
            zone_type: WarehouseZoneType::Normal,
            expected_version: staging.version,
            idempotency_key: "zone-staging-stale".into(),
            actor_user_id: None,
        })
        .await;
    assert!(
        matches!(
            stale,
            Err(AppError::Conflict(_)) | Err(AppError::Domain(DomainError::BalanceInvariant(_)))
        ),
        "{stale:?}"
    );

    let disabled = ctx
        .inventory
        .set_warehouse_zone_status(SetWarehouseZoneStatusCommand {
            tenant_id: ctx.tenant_id,
            organization_id: ctx.organization_id,
            warehouse_id: ctx.warehouse_id,
            zone_id: staging.id,
            is_active: false,
            expected_version: updated.version,
            idempotency_key: "zone-staging-disable".into(),
            actor_user_id: None,
        })
        .await
        .unwrap();
    assert!(!disabled.is_active);
    assert_eq!(disabled.version, updated.version + 1);
    let reactivated = ctx
        .inventory
        .set_warehouse_zone_status(SetWarehouseZoneStatusCommand {
            tenant_id: ctx.tenant_id,
            organization_id: ctx.organization_id,
            warehouse_id: ctx.warehouse_id,
            zone_id: staging.id,
            is_active: true,
            expected_version: disabled.version,
            idempotency_key: "zone-staging-enable".into(),
            actor_user_id: None,
        })
        .await
        .unwrap();
    assert!(reactivated.is_active);

    let trees = ctx
        .inventory
        .list_warehouse_zone_trees(ctx.tenant_id, ctx.organization_id, ctx.warehouse_id)
        .await
        .unwrap();
    assert_eq!(trees.len(), 2);
    let main_tree = trees
        .iter()
        .find(|tree| tree.zone.id == ctx.zone_id)
        .unwrap();
    assert_eq!(main_tree.racks.len(), 1);
    assert_eq!(main_tree.racks[0].locations.len(), 3);
    assert!(trees
        .iter()
        .find(|tree| tree.zone.id == staging.id)
        .unwrap()
        .racks
        .is_empty());

    let cross_warehouse = ctx
        .inventory
        .create_warehouse_rack(CreateWarehouseRackCommand {
            tenant_id: ctx.tenant_id,
            organization_id: ctx.organization_id,
            warehouse_id: ctx.other_warehouse_id,
            zone_id: ctx.zone_id,
            code: "CROSS-ZONE".into(),
            name: "跨仓货架".into(),
            idempotency_key: "rack-cross-zone".into(),
            actor_user_id: None,
        })
        .await;
    assert!(cross_warehouse.is_err());

    let stored_rack = ctx
        .db
        .list_warehouse_racks(ctx.tenant_id, ctx.organization_id, ctx.warehouse_id)
        .await
        .unwrap()
        .remove(0);
    let mut mismatched = WarehouseLocation::new(
        ctx.tenant_id,
        ctx.organization_id,
        ctx.warehouse_id,
        &stored_rack,
        "ZONE-MISMATCH",
    )
    .unwrap();
    mismatched.zone_id = Some(staging.id);
    let mut tx = ctx.db.begin().await.unwrap();
    assert!(tx.insert_warehouse_location(&mismatched).await.is_err());
    tx.commit().await.unwrap();

    let reel = receive(&ctx, "ZONE-ASSIGNED").await;
    let disable_assigned = ctx
        .inventory
        .set_warehouse_zone_status(SetWarehouseZoneStatusCommand {
            tenant_id: ctx.tenant_id,
            organization_id: ctx.organization_id,
            warehouse_id: ctx.warehouse_id,
            zone_id: ctx.zone_id,
            is_active: false,
            expected_version: zones[0].version,
            idempotency_key: "zone-assigned-disable".into(),
            actor_user_id: None,
        })
        .await;
    assert!(
        matches!(disable_assigned, Err(AppError::Conflict(_))),
        "{disable_assigned:?}"
    );
    assert_eq!(reel.location_id, Some(ctx.source_id));

    let audit = ctx
        .db
        .list_audit_events(ctx.tenant_id, "warehouse_zone", staging.id)
        .await
        .unwrap();
    assert!(audit
        .iter()
        .any(|event| event.action == "warehouse.zone_created"));
    assert!(audit
        .iter()
        .any(|event| event.action == "warehouse.zone_updated"));
    assert!(audit
        .iter()
        .any(|event| event.action == "warehouse.zone_status_changed"));

    // 旧数据构造与读取仍允许 NULL；新写入路径则强制区域。
    let legacy_rack = WarehouseRack::new(
        ctx.tenant_id,
        ctx.organization_id,
        ctx.warehouse_id,
        "LEGACY-ZONE",
    )
    .unwrap();
    let legacy_location = WarehouseLocation::new(
        ctx.tenant_id,
        ctx.organization_id,
        ctx.warehouse_id,
        &legacy_rack,
        "LEGACY-ZONE-01",
    )
    .unwrap();
    assert_eq!(legacy_rack.zone_id, None);
    assert_eq!(legacy_location.zone_id, None);
    legacy_location.validate_rack(&legacy_rack).unwrap();
    legacy_location.ensure_zone_active(None).unwrap();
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
        Err(AppError::Conflict(_)) | Err(AppError::Domain(DomainError::BalanceInvariant(_)))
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

    reel_event_location_scope_regression(&ctx, &reel).await;
}
