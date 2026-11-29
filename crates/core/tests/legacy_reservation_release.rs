//! 历史无主预留：真实 SQLite 服务测试，覆盖归属、并发、超释放、幂等与盘号账本一致性。

use cablepilot_core::domain::ids::{new_id, DocumentId, SkuId};
use cablepilot_core::domain::inventory::{BalanceKey, InventoryBalance};
use cablepilot_core::domain::partner::PartnerType;
use cablepilot_core::domain::reel::{CableReel, QualityStatus};
use cablepilot_core::domain::reservation::{ReservationStatus, StockReservation};
use cablepilot_core::domain::sales::{NewSalesOrderLine, SalesOrder, SalesOrderLine};
use cablepilot_core::repository::Database;
use cablepilot_core::services::inventory::{
    ReceiveReelCommand, ReleaseLegacyReservationCommand, ReserveReelCommand,
};
use cablepilot_core::services::{InventoryService, PartnerService, SalesService, SetupService};
use cablepilot_storage::SqliteDatabase;
use rust_decimal::Decimal;
use std::str::FromStr;
use std::sync::Arc;

struct Fixture {
    db: Arc<SqliteDatabase>,
    inventory: InventoryService,
    sales: SalesService,
    tenant_id: uuid::Uuid,
    organization_id: uuid::Uuid,
    warehouse_id: uuid::Uuid,
    customer_id: uuid::Uuid,
    sku_id: SkuId,
    other_sku_id: SkuId,
}

fn d(value: &str) -> Decimal {
    Decimal::from_str(value).unwrap()
}

async fn fixture_with_db(db: Arc<SqliteDatabase>) -> Fixture {
    let setup = SetupService::new(db.clone());
    let inventory = InventoryService::new(db.clone());
    let sales = SalesService::new(db.clone(), inventory.clone());
    let partners = PartnerService::new(db.clone());
    let company = setup.create_company("历史无主预留测试公司").await.unwrap();
    let warehouse = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
    let sku = setup
        .create_sku(company.tenant_id, "LEGACY-RES-SKU", "历史预留电缆", true)
        .await
        .unwrap();
    let other_sku = setup
        .create_sku(
            company.tenant_id,
            "LEGACY-RES-OTHER-SKU",
            "历史预留其他电缆",
            true,
        )
        .await
        .unwrap();
    let customer = partners
        .create_partner(
            company.tenant_id,
            "LEGACY-CUSTOMER",
            PartnerType::Customer,
            "历史预留测试客户",
            "历史预留测试客户",
            None,
            None,
            None,
            0,
            Decimal::ZERO,
        )
        .await
        .unwrap();
    Fixture {
        db,
        inventory,
        sales,
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        warehouse_id: warehouse.id,
        customer_id: customer.id,
        sku_id: sku.id,
        other_sku_id: other_sku.id,
    }
}

async fn fixture() -> Fixture {
    fixture_with_db(Arc::new(SqliteDatabase::open_in_memory().await.unwrap())).await
}

async fn receive_reel(f: &Fixture, code: &str) -> CableReel {
    f.inventory
        .receive_reel(ReceiveReelCommand {
            tenant_id: f.tenant_id,
            organization_id: f.organization_id,
            warehouse_id: f.warehouse_id,
            location_id: None,
            sku_id: f.sku_id,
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

async fn seed_legacy(f: &Fixture, reel: &CableReel, remaining: &str) -> StockReservation {
    // 当前 schema 要求来源外键存在。用两个真实订单交叉引用，既满足外键，
    // 又保证订单头和订单行不属于同一订单，精确模拟历史无主占位来源。
    let (placeholder_order, _) = confirmed_order(f).await;
    let (_, other_order_line) = confirmed_order(f).await;
    f.inventory
        .reserve_reel(ReserveReelCommand {
            tenant_id: f.tenant_id,
            organization_id: f.organization_id,
            reel_id: reel.id,
            length_m: d(remaining),
            order_id: placeholder_order.id,
            idempotency_key: format!("legacy-seed-{}", new_id()),
            actor_user_id: None,
        })
        .await
        .unwrap();
    let reservation = StockReservation {
        id: new_id(),
        tenant_id: f.tenant_id,
        organization_id: f.organization_id,
        source_document_id: placeholder_order.id,
        source_line_id: other_order_line.id,
        sku_id: f.sku_id,
        warehouse_id: f.warehouse_id,
        reel_id: Some(reel.id),
        reserved_qty: d(remaining),
        fulfilled_qty: Decimal::ZERO,
        released_qty: Decimal::ZERO,
        status: ReservationStatus::Active,
        version: 1,
        allocation_rule: "legacy_reel_reservation".into(),
        algorithm_version: "legacy-v1".into(),
        expires_at: None,
        created_at: time::OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap(),
        released_at: None,
    };
    let mut tx = f.db.begin().await.unwrap();
    tx.insert_stock_reservation(&reservation).await.unwrap();
    tx.commit().await.unwrap();
    reservation
}

fn release_command(
    f: &Fixture,
    reel_id: uuid::Uuid,
    reservation_id: DocumentId,
    quantity: &str,
    reason: &str,
    key: &str,
    actor: uuid::Uuid,
) -> ReleaseLegacyReservationCommand {
    ReleaseLegacyReservationCommand {
        tenant_id: f.tenant_id,
        organization_id: f.organization_id,
        reel_id,
        reservation_id,
        quantity: d(quantity),
        reason: reason.into(),
        idempotency_key: key.into(),
        actor_user_id: actor,
    }
}

async fn stored_reservation(f: &Fixture, id: DocumentId) -> StockReservation {
    f.db.list_stock_reservations(f.tenant_id, None)
        .await
        .unwrap()
        .into_iter()
        .find(|reservation| reservation.id == id)
        .unwrap()
}

async fn reel_balance(f: &Fixture, reel: &CableReel) -> InventoryBalance {
    f.db.get_balance(&BalanceKey {
        tenant_id: f.tenant_id,
        organization_id: f.organization_id,
        warehouse_id: reel.warehouse_id,
        location_id: None,
        sku_id: reel.sku_id,
        reel_id: Some(reel.id),
        lot_code: reel.lot_code.clone(),
        quality_status: QualityStatus::Released.as_code().into(),
    })
    .await
    .unwrap()
    .unwrap()
}

async fn confirmed_order(f: &Fixture) -> (SalesOrder, SalesOrderLine) {
    let (order, lines) = f
        .sales
        .create_order(
            f.tenant_id,
            f.organization_id,
            f.customer_id,
            f.warehouse_id,
            vec![NewSalesOrderLine {
                sku_id: f.sku_id,
                ordered_qty: d("20"),
                unit_price: d("10"),
            }],
            None,
        )
        .await
        .unwrap();
    f.sales
        .confirm_order(f.tenant_id, order.id, order.version)
        .await
        .unwrap();
    (order, lines.into_iter().next().unwrap())
}

#[tokio::test]
async fn legacy_release_updates_reservation_reel_balance_event_and_replays_exactly() {
    let f = fixture().await;
    let reel = receive_reel(&f, "LEGACY-ACCOUNTING").await;
    let reservation = seed_legacy(&f, &reel, "10").await;
    let actor = new_id();

    let partial = release_command(
        &f,
        reel.id,
        reservation.id,
        "4",
        "  清理历史占位预留  ",
        "legacy-partial",
        actor,
    );
    let released = f
        .inventory
        .release_legacy_reservation(partial.clone())
        .await
        .unwrap();
    assert_eq!(released.reason, "清理历史占位预留");
    assert_eq!(released.released_length_m, d("4"));
    assert_eq!(released.reservation.released_qty, d("4"));
    assert_eq!(released.reservation.remaining(), d("6"));
    assert_eq!(released.reservation.status, ReservationStatus::Active);
    assert_eq!(released.reel.reserved_length.value(), d("6"));
    assert_eq!(reel_balance(&f, &reel).await.reserved, d("6"));
    assert_eq!(
        stored_reservation(&f, reservation.id).await,
        released.reservation
    );

    let events = f
        .inventory
        .reel_history(f.tenant_id, reel.id)
        .await
        .unwrap();
    let event = events
        .iter()
        .find(|event| event.event_type == "legacy_reservation_released")
        .unwrap();
    assert_eq!(event.source_document_type, "stock_reservation");
    assert_eq!(event.source_document_id, reservation.id);
    assert_eq!(event.reservation_id, Some(reservation.id));
    assert_eq!(event.reservation_delta_m, d("-4"));
    assert_eq!(event.actor_user_id, Some(actor));

    let replay = f
        .inventory
        .release_legacy_reservation(partial)
        .await
        .unwrap();
    assert_eq!(replay, released);
    assert_eq!(
        f.inventory
            .reel_history(f.tenant_id, reel.id)
            .await
            .unwrap()
            .len(),
        events.len()
    );

    let final_command = release_command(
        &f,
        reel.id,
        reservation.id,
        "6",
        "剩余历史预留全部清理",
        "legacy-final",
        actor,
    );
    let completed = f
        .inventory
        .release_legacy_reservation(final_command.clone())
        .await
        .unwrap();
    assert_eq!(completed.reservation.status, ReservationStatus::Released);
    assert!(completed.reservation.released_at.is_some());
    assert_eq!(completed.reel.reserved_length.value(), Decimal::ZERO);
    assert_eq!(reel_balance(&f, &reel).await.reserved, Decimal::ZERO);
    assert!(f
        .inventory
        .list_legacy_reservations(f.tenant_id, reel.id)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        f.inventory
            .release_legacy_reservation(final_command)
            .await
            .unwrap(),
        completed
    );
}

#[tokio::test]
async fn legacy_release_rejects_invalid_requests_and_real_order_ownership() {
    let f = fixture().await;
    let reel = receive_reel(&f, "LEGACY-GUARDS").await;
    let other_reel = receive_reel(&f, "LEGACY-OTHER-REEL").await;
    let reservation = seed_legacy(&f, &reel, "10").await;
    let actor = new_id();

    for command in [
        release_command(
            &f,
            reel.id,
            reservation.id,
            "11",
            "超释放",
            "legacy-over",
            actor,
        ),
        release_command(
            &f,
            other_reel.id,
            reservation.id,
            "1",
            "盘号不匹配",
            "legacy-wrong-reel",
            actor,
        ),
        release_command(
            &f,
            reel.id,
            reservation.id,
            "1",
            "   ",
            "legacy-no-reason",
            actor,
        ),
        release_command(
            &f,
            reel.id,
            reservation.id,
            "0",
            "零释放",
            "legacy-zero",
            actor,
        ),
    ] {
        assert!(f
            .inventory
            .release_legacy_reservation(command)
            .await
            .is_err());
        assert_eq!(stored_reservation(&f, reservation.id).await, reservation);
        assert_eq!(
            f.db.get_reel(f.tenant_id, reel.id)
                .await
                .unwrap()
                .unwrap()
                .reserved_length
                .value(),
            d("10")
        );
    }

    // 普通销售订单入口拿到占位 order_id 时找不到订单，绝不能释放无主预留。
    assert!(f
        .sales
        .release_order_reservation(
            f.tenant_id,
            reservation.source_document_id,
            reservation.id,
            d("1"),
            "伪订单释放".into(),
            "fake-order-release",
        )
        .await
        .is_err());
    assert_eq!(stored_reservation(&f, reservation.id).await, reservation);

    // 即使有真实订单头和行，只要维度不匹配也不算有效归属，仍只能由管理员处理。
    let (order, line) = confirmed_order(&f).await;
    let mismatched = StockReservation {
        id: new_id(),
        source_document_id: order.id,
        source_line_id: line.id,
        sku_id: f.other_sku_id,
        ..reservation.clone()
    };
    let mut tx = f.db.begin().await.unwrap();
    tx.insert_stock_reservation(&mismatched).await.unwrap();
    tx.commit().await.unwrap();
    assert!(f
        .inventory
        .release_legacy_reservation(release_command(
            &f,
            reel.id,
            mismatched.id,
            "1",
            "维度不一致仍属无主但库存不匹配",
            "legacy-mismatched-owner",
            actor,
        ))
        .await
        .is_err());

    // 订单头、订单行和库存维度全部匹配时，管理员入口也必须拒绝。
    let owned = StockReservation {
        id: new_id(),
        source_document_id: order.id,
        source_line_id: line.id,
        sku_id: f.sku_id,
        reserved_qty: d("1"),
        ..reservation.clone()
    };
    let mut tx = f.db.begin().await.unwrap();
    tx.insert_stock_reservation(&owned).await.unwrap();
    tx.commit().await.unwrap();
    let listed = f
        .inventory
        .list_legacy_reservations(f.tenant_id, reel.id)
        .await
        .unwrap();
    assert!(!listed.iter().any(|value| value.id == owned.id));
    assert!(f
        .inventory
        .release_legacy_reservation(release_command(
            &f,
            reel.id,
            owned.id,
            "1",
            "有主预留不能走历史入口",
            "legacy-owned-rejected",
            actor,
        ))
        .await
        .is_err());
    assert_eq!(stored_reservation(&f, owned.id).await, owned);
}

#[tokio::test]
async fn concurrent_legacy_releases_cannot_over_release_and_changed_replay_conflicts() {
    let path = std::env::temp_dir().join(format!("cablepilot-legacy-{}.sqlite", new_id()));
    let db = Arc::new(SqliteDatabase::open(&path).await.unwrap());
    let f = fixture_with_db(db.clone()).await;
    let reel = receive_reel(&f, "LEGACY-CONCURRENT").await;
    let reservation = seed_legacy(&f, &reel, "10").await;
    let actor = new_id();
    let first = release_command(
        &f,
        reel.id,
        reservation.id,
        "6",
        "并发清理",
        "legacy-race-a",
        actor,
    );
    let second = release_command(
        &f,
        reel.id,
        reservation.id,
        "6",
        "并发清理",
        "legacy-race-b",
        actor,
    );
    let first_inventory = f.inventory.clone();
    let second_inventory = f.inventory.clone();
    let (first_result, second_result) = tokio::join!(
        first_inventory.release_legacy_reservation(first.clone()),
        second_inventory.release_legacy_reservation(second.clone())
    );
    assert_eq!(
        usize::from(first_result.is_ok()) + usize::from(second_result.is_ok()),
        1
    );
    let (winner, winning_command) = if first_result.is_ok() {
        (first_result.unwrap(), first)
    } else {
        (second_result.unwrap(), second)
    };
    let stored = stored_reservation(&f, reservation.id).await;
    assert_eq!(stored.released_qty, d("6"));
    assert_eq!(stored.remaining(), d("4"));
    assert_eq!(
        f.db.get_reel(f.tenant_id, reel.id)
            .await
            .unwrap()
            .unwrap()
            .reserved_length
            .value(),
        d("4")
    );
    assert_eq!(reel_balance(&f, &reel).await.reserved, d("4"));

    let event_count = f
        .inventory
        .reel_history(f.tenant_id, reel.id)
        .await
        .unwrap()
        .len();
    assert_eq!(
        f.inventory
            .release_legacy_reservation(winning_command.clone())
            .await
            .unwrap(),
        winner
    );
    assert_eq!(
        f.inventory
            .reel_history(f.tenant_id, reel.id)
            .await
            .unwrap()
            .len(),
        event_count
    );

    let mut changed = winning_command;
    changed.quantity = d("5");
    assert!(matches!(
        f.inventory.release_legacy_reservation(changed).await,
        Err(cablepilot_core::AppError::Conflict(_))
    ));
    assert!(f
        .inventory
        .release_legacy_reservation(release_command(
            &f,
            reel.id,
            reservation.id,
            "5",
            "超过并发后的剩余量",
            "legacy-race-over",
            actor,
        ))
        .await
        .is_err());
    assert_eq!(stored_reservation(&f, reservation.id).await, stored);

    drop(f);
    drop(db);
    let _ = std::fs::remove_file(path);
}
