//! Solo 模式历史无主预留：桌面后端直接调用 core 服务，并写入可审计的本机操作人。

use cablepilot_core::domain::ids::new_id;
use cablepilot_core::domain::partner::PartnerType;
use cablepilot_core::domain::reel::QualityStatus;
use cablepilot_core::domain::reservation::{ReservationStatus, StockReservation};
use cablepilot_core::repository::Database as _;
use cablepilot_core::services::inventory::ReserveReelCommand;
use cablepilot_core::services::InventoryService;
use cablepilot_desktop::backend::{
    CreatePartnerInput, CreateSalesOrderInput, CreateSalesOrderLineInput, ReceiveInput,
    ReleaseLegacyReservationInput, SoloBackend, WorkspaceBackend,
};
use rust_decimal::Decimal;
use std::str::FromStr;
use std::sync::Arc;

fn d(value: &str) -> Decimal {
    Decimal::from_str(value).unwrap()
}

#[tokio::test]
async fn solo_legacy_reservation_uses_core_service_and_records_local_actor() {
    let path = std::env::temp_dir().join(format!("cablepilot-solo-legacy-{}.sqlite", new_id()));
    let (backend, data) = SoloBackend::open(&path).await.unwrap();
    let sku = backend
        .create_sku("SKU-SOLO-LEGACY", "本机历史预留电缆", true)
        .await
        .unwrap();
    let customer = backend
        .create_partner(CreatePartnerInput {
            partner_code: "CUST-SOLO-LEGACY".into(),
            partner_type: PartnerType::Customer,
            legal_name: "本机历史预留客户".into(),
            display_name: "本机历史预留客户".into(),
            phone: None,
            email: None,
            payment_term_days: 0,
            credit_limit: Decimal::ZERO,
        })
        .await
        .unwrap();
    let reel = backend
        .receive_reel(ReceiveInput {
            sku_id: sku.id,
            reel_code: "R-SOLO-LEGACY".into(),
            lot_code: None,
            length_m: d("100"),
            cost_value: d("1000"),
            quality_status: QualityStatus::Released,
        })
        .await
        .unwrap()
        .reel;
    let create_order = || CreateSalesOrderInput {
        customer_id: customer.id,
        team_id: None,
        lines: vec![CreateSalesOrderLineInput {
            sku_id: sku.id,
            ordered_qty: d("20"),
            unit_price: d("10"),
        }],
        note: None,
    };
    let (placeholder_order, _) = backend.create_sales_order(create_order()).await.unwrap();
    let (_, other_order_lines) = backend.create_sales_order(create_order()).await.unwrap();

    let db = Arc::new(
        cablepilot_storage::SqliteDatabase::open(&path)
            .await
            .unwrap(),
    );
    InventoryService::new(db.clone())
        .reserve_reel(ReserveReelCommand {
            tenant_id: data.company.tenant_id,
            organization_id: data.company.organization_id,
            reel_id: reel.id,
            length_m: d("10"),
            order_id: placeholder_order.id,
            idempotency_key: format!("solo-legacy-seed-{}", new_id()),
            actor_user_id: None,
        })
        .await
        .unwrap();
    let reservation = StockReservation {
        id: new_id(),
        tenant_id: data.company.tenant_id,
        organization_id: data.company.organization_id,
        source_document_id: placeholder_order.id,
        source_line_id: other_order_lines[0].id,
        sku_id: sku.id,
        warehouse_id: reel.warehouse_id,
        reel_id: Some(reel.id),
        reserved_qty: d("10"),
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
    let mut tx = db.begin().await.unwrap();
    tx.insert_stock_reservation(&reservation).await.unwrap();
    tx.commit().await.unwrap();

    assert_eq!(
        backend
            .list_legacy_reservations(reel.id)
            .await
            .unwrap()
            .as_slice(),
        std::slice::from_ref(&reservation)
    );
    let partial_input = ReleaseLegacyReservationInput {
        reel_id: reel.id,
        reservation_id: reservation.id,
        quantity: d("4"),
        reason: "  清理本机历史占位预留  ".into(),
        idempotency_key: uuid::Uuid::new_v4().to_string(),
    };
    let partial = backend
        .release_legacy_reservation(partial_input.clone())
        .await
        .unwrap();
    let replayed = backend
        .release_legacy_reservation(partial_input)
        .await
        .unwrap();
    assert_eq!(replayed.released_length_m, d("4"));
    assert_eq!(replayed.reel.reserved_length.value(), d("6"));
    assert_eq!(partial.reason, "清理本机历史占位预留");
    assert_eq!(partial.released_length_m, d("4"));
    assert_eq!(partial.reel.reserved_length.value(), d("6"));
    assert!(backend
        .release_legacy_reservation(ReleaseLegacyReservationInput {
            reel_id: reel.id,
            reservation_id: reservation.id,
            quantity: d("7"),
            reason: "超过剩余量".into(),
            idempotency_key: uuid::Uuid::new_v4().to_string(),
        })
        .await
        .is_err());

    let events = backend.reel_history(reel.id).await.unwrap();
    let event = events
        .iter()
        .find(|event| event.event_type == "legacy_reservation_released")
        .unwrap();
    assert_eq!(event.reservation_id, Some(reservation.id));
    assert_eq!(event.reservation_delta_m, d("-4"));
    assert!(event
        .actor_user_id
        .is_some_and(|actor| actor != uuid::Uuid::nil()));

    let completed = backend
        .release_legacy_reservation(ReleaseLegacyReservationInput {
            reel_id: reel.id,
            reservation_id: reservation.id,
            quantity: d("6"),
            reason: "清空剩余历史预留".into(),
            idempotency_key: uuid::Uuid::new_v4().to_string(),
        })
        .await
        .unwrap();
    assert_eq!(completed.reservation.status, ReservationStatus::Released);
    assert_eq!(completed.reel.reserved_length.value(), Decimal::ZERO);
    assert!(backend
        .list_legacy_reservations(reel.id)
        .await
        .unwrap()
        .is_empty());

    drop(backend);
    drop(db);
    let _ = std::fs::remove_file(path);
}
