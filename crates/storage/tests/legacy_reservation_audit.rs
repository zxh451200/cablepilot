//! 历史无主预留释放的审计/outbox 同事务落库验证（真实 SQLite）。

use cablepilot_core::domain::ids::new_id;
use cablepilot_core::domain::inventory::BalanceKey;
use cablepilot_core::domain::partner::PartnerType;
use cablepilot_core::domain::quantity::Meters;
use cablepilot_core::domain::reel::{CableReel, NewReel, QualityStatus};
use cablepilot_core::domain::reservation::{ReservationStatus, StockReservation};
use cablepilot_core::domain::sales::NewSalesOrderLine;
use cablepilot_core::repository::Database as _;
use cablepilot_core::services::inventory::ReleaseLegacyReservationCommand;
use cablepilot_core::services::{InventoryService, PartnerService, SalesService, SetupService};
use cablepilot_storage::SqliteDatabase;
use rust_decimal::Decimal;
use std::str::FromStr;
use std::sync::Arc;

fn d(value: &str) -> Decimal {
    Decimal::from_str(value).unwrap()
}

#[tokio::test]
async fn legacy_release_writes_actor_source_reel_quantity_reason_audit_and_outbox() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy-audit.sqlite");
    let db = Arc::new(SqliteDatabase::open(&path).await.unwrap());
    let setup = SetupService::new(db.clone());
    let company = setup.create_company("历史预留审计测试").await.unwrap();
    let warehouse = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
    let sku = setup
        .create_sku(company.tenant_id, "LEGACY-AUDIT-SKU", "历史审计电缆", true)
        .await
        .unwrap();
    let customer = PartnerService::new(db.clone())
        .create_partner(
            company.tenant_id,
            "LEGACY-AUDIT-CUSTOMER",
            PartnerType::Customer,
            "历史审计客户",
            "历史审计客户",
            None,
            None,
            None,
            0,
            Decimal::ZERO,
        )
        .await
        .unwrap();
    let sales = SalesService::new(db.clone(), InventoryService::new(db.clone()));
    let create_order = || {
        vec![NewSalesOrderLine {
            sku_id: sku.id,
            ordered_qty: d("20"),
            unit_price: d("10"),
        }]
    };
    let (placeholder_order, _) = sales
        .create_order(
            company.tenant_id,
            company.organization_id,
            customer.id,
            warehouse.id,
            create_order(),
            None,
        )
        .await
        .unwrap();
    let (_, other_order_lines) = sales
        .create_order(
            company.tenant_id,
            company.organization_id,
            customer.id,
            warehouse.id,
            create_order(),
            None,
        )
        .await
        .unwrap();

    let mut reel = CableReel::receive(NewReel {
        tenant_id: company.tenant_id,
        sku_id: sku.id,
        warehouse_id: warehouse.id,
        location_id: None,
        reel_code: "R-LEGACY-AUDIT".into(),
        lot_code: None,
        length: Meters::new(d("100"), "length").unwrap(),
        cost_value: cablepilot_core::domain::quantity::Money::new(d("1000"), "cost_value").unwrap(),
        quality_status: QualityStatus::Released,
    })
    .unwrap();
    reel.reserve(Meters::new(d("10"), "reserved_qty").unwrap())
        .unwrap();
    let reservation = StockReservation {
        id: new_id(),
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        source_document_id: placeholder_order.id,
        source_line_id: other_order_lines[0].id,
        sku_id: sku.id,
        warehouse_id: warehouse.id,
        reel_id: Some(reel.id),
        reserved_qty: d("10"),
        fulfilled_qty: Decimal::ZERO,
        released_qty: Decimal::ZERO,
        status: ReservationStatus::Active,
        version: 1,
        allocation_rule: "legacy_reel_reservation".into(),
        algorithm_version: "legacy-v1".into(),
        expires_at: None,
        created_at: "2026-11-25T00:00:00Z".into(),
        released_at: None,
    };
    let balance = cablepilot_core::domain::inventory::InventoryBalance {
        key: BalanceKey {
            tenant_id: company.tenant_id,
            organization_id: company.organization_id,
            warehouse_id: warehouse.id,
            location_id: None,
            sku_id: sku.id,
            reel_id: Some(reel.id),
            lot_code: None,
            quality_status: QualityStatus::Released.as_code().into(),
        },
        on_hand: d("100"),
        reserved: d("10"),
        blocked: Decimal::ZERO,
        version: 1,
    };
    let mut tx = db.begin().await.unwrap();
    tx.insert_reel(&reel).await.unwrap();
    tx.save_balance(&balance).await.unwrap();
    tx.insert_stock_reservation(&reservation).await.unwrap();
    tx.commit().await.unwrap();

    let actor = new_id();
    InventoryService::new(db.clone())
        .release_legacy_reservation(ReleaseLegacyReservationCommand {
            tenant_id: company.tenant_id,
            organization_id: company.organization_id,
            reel_id: reel.id,
            reservation_id: reservation.id,
            quantity: d("4"),
            reason: "  审计清理历史预留  ".into(),
            idempotency_key: "legacy-audit-release".into(),
            actor_user_id: actor,
        })
        .await
        .unwrap();

    let pool =
        sqlx::SqlitePool::connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&path))
            .await
            .unwrap();
    let audit: (Option<uuid::Uuid>, String, String, uuid::Uuid, String) = sqlx::query_as(
        "SELECT actor_user_id, action, target_type, target_id, detail_json FROM audit_events \
         WHERE action = 'inventory.legacy_reservation_released'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(audit.0, Some(actor));
    assert_eq!(audit.1, "inventory.legacy_reservation_released");
    assert_eq!(audit.2, "stock_reservation");
    assert_eq!(audit.3, reservation.id);
    let detail: serde_json::Value = serde_json::from_str(&audit.4).unwrap();
    assert_eq!(detail["legacy"], true);
    assert_eq!(detail["actor_user_id"], serde_json::json!(actor));
    assert_eq!(
        detail["source_reservation_id"],
        serde_json::json!(reservation.id)
    );
    assert_eq!(detail["reel_id"], serde_json::json!(reel.id));
    assert_eq!(detail["released_length_m"], "4");
    assert_eq!(detail["remaining_length_m"], "6");
    assert_eq!(detail["reason"], "审计清理历史预留");

    let outbox: (String, String) = sqlx::query_as(
        "SELECT event_type, payload_json FROM outbox_events \
         WHERE event_type = 'inventory.legacy_reservation_released'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(outbox.0, "inventory.legacy_reservation_released");
    let payload: serde_json::Value = serde_json::from_str(&outbox.1).unwrap();
    assert_eq!(payload, detail);
    pool.close().await;
}
