//! 真实 SQLite 销售预留生命周期：竞争、越权、核销、释放、取消/关闭和非盘号库存。

use cablepilot_core::domain::ids::{new_id, DocumentId, SkuId};
use cablepilot_core::domain::inventory::{BalanceKey, InventoryBalance};
use cablepilot_core::domain::partner::PartnerType;
use cablepilot_core::domain::purchase::FinanceDirection;
use cablepilot_core::domain::quantity::Meters;
use cablepilot_core::domain::reel::{CableReel, QualityStatus};
use cablepilot_core::domain::reservation::ReservationStatus;
use cablepilot_core::domain::sales::{
    DeliveryMode, NewSalesOrderLine, SalesOrder, SalesOrderLine, SalesOrderStatus,
};
use cablepilot_core::repository::Database;
use cablepilot_core::services::inventory::ReceiveReelCommand;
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
    credit_customer_id: uuid::Uuid,
    reel_sku_id: SkuId,
    quantity_sku_id: SkuId,
}

fn d(value: &str) -> Decimal {
    Decimal::from_str(value).unwrap()
}

async fn fixture() -> Fixture {
    let db = Arc::new(SqliteDatabase::open_in_memory().await.unwrap());
    fixture_with_db(db).await
}

async fn fixture_with_db(db: Arc<SqliteDatabase>) -> Fixture {
    let setup = SetupService::new(db.clone());
    let inventory = InventoryService::new(db.clone());
    let sales = SalesService::new(db.clone(), inventory.clone());
    let partners = PartnerService::new(db.clone());
    let company = setup
        .create_company("销售预留生命周期测试公司")
        .await
        .unwrap();
    let warehouse = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
    let reel_sku = setup
        .create_sku(company.tenant_id, "RES-REEL-SKU", "盘号电缆", true)
        .await
        .unwrap();
    let quantity_sku = setup
        .create_sku(company.tenant_id, "RES-QTY-SKU", "非盘号配件", false)
        .await
        .unwrap();
    let customer = partners
        .create_partner(
            company.tenant_id,
            "RES-CUSTOMER",
            PartnerType::Customer,
            "预留测试客户",
            "预留测试客户",
            None,
            None,
            None,
            0,
            d("0"),
        )
        .await
        .unwrap();
    let credit_customer = partners
        .create_partner(
            company.tenant_id,
            "RES-CREDIT-CUSTOMER",
            PartnerType::Customer,
            "信用测试客户",
            "信用测试客户",
            None,
            None,
            None,
            0,
            d("100"),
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
        credit_customer_id: credit_customer.id,
        reel_sku_id: reel_sku.id,
        quantity_sku_id: quantity_sku.id,
    }
}

async fn receive_reel(f: &Fixture, code: &str, length: &str) -> CableReel {
    f.inventory
        .receive_reel(ReceiveReelCommand {
            tenant_id: f.tenant_id,
            organization_id: f.organization_id,
            warehouse_id: f.warehouse_id,
            location_id: None,
            sku_id: f.reel_sku_id,
            reel_code: code.into(),
            lot_code: None,
            length_m: d(length),
            cost_value: d(length) * d("10"),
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

async fn draft_order(
    f: &Fixture,
    customer_id: uuid::Uuid,
    sku_id: SkuId,
    quantity: &str,
    unit_price: &str,
) -> (SalesOrder, SalesOrderLine) {
    let (order, lines) = f
        .sales
        .create_order(
            f.tenant_id,
            f.organization_id,
            customer_id,
            f.warehouse_id,
            vec![NewSalesOrderLine {
                sku_id,
                ordered_qty: d(quantity),
                unit_price: d(unit_price),
            }],
            None,
        )
        .await
        .unwrap();
    (order, lines.into_iter().next().unwrap())
}

async fn approved_order(
    f: &Fixture,
    customer_id: uuid::Uuid,
    quantity: &str,
) -> (SalesOrder, SalesOrderLine) {
    let (order, line) = draft_order(f, customer_id, f.quantity_sku_id, quantity, "1").await;
    let approved = f
        .sales
        .approve_order(f.tenant_id, order.id, order.version)
        .await
        .unwrap();
    (approved, line)
}

async fn confirmed_order(
    f: &Fixture,
    sku_id: SkuId,
    quantity: &str,
) -> (SalesOrder, SalesOrderLine) {
    let (order, line) = draft_order(f, f.customer_id, sku_id, quantity, "2").await;
    let confirmed = f
        .sales
        .confirm_order(f.tenant_id, order.id, order.version)
        .await
        .unwrap();
    (confirmed, line)
}

async fn stored_order(f: &Fixture, order_id: DocumentId) -> (SalesOrder, Vec<SalesOrderLine>) {
    f.sales
        .list_orders(f.tenant_id)
        .await
        .unwrap()
        .into_iter()
        .find(|(order, _)| order.id == order_id)
        .unwrap()
}

async fn order_receivables(
    f: &Fixture,
    order_id: DocumentId,
) -> Vec<cablepilot_core::domain::purchase::FinanceDocument> {
    f.db.list_finance_documents(f.tenant_id)
        .await
        .unwrap()
        .into_iter()
        .filter(|document| {
            document.direction == FinanceDirection::Receivable
                && document.source_document_id == order_id
        })
        .collect()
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

async fn seed_quantity_balance(f: &Fixture, on_hand: &str) -> BalanceKey {
    let key = BalanceKey {
        tenant_id: f.tenant_id,
        organization_id: f.organization_id,
        warehouse_id: f.warehouse_id,
        location_id: None,
        sku_id: f.quantity_sku_id,
        reel_id: None,
        lot_code: None,
        quality_status: QualityStatus::Released.as_code().into(),
    };
    let mut balance = InventoryBalance::empty(key.clone());
    balance.apply(d(on_hand)).unwrap();
    let mut tx = f.db.begin().await.unwrap();
    tx.save_balance(&balance).await.unwrap();
    tx.commit().await.unwrap();
    key
}

#[tokio::test]
async fn competing_orders_cannot_over_reserve_and_whole_reel_keeps_other_order_stock() {
    let f = fixture().await;
    let reel = receive_reel(&f, "RES-COMPETE", "100").await;
    let receipt_event = f
        .inventory
        .reel_history(f.tenant_id, reel.id)
        .await
        .unwrap()
        .remove(0);
    assert_eq!(receipt_event.event_type, "received");
    assert!(receipt_event.reservation_id.is_none());
    assert_eq!(receipt_event.reservation_delta_m, Decimal::ZERO);
    let (first_order, first_line) = confirmed_order(&f, f.reel_sku_id, "70").await;
    let (second_order, second_line) = confirmed_order(&f, f.reel_sku_id, "70").await;

    let first_sales = f.sales.clone();
    let second_sales = f.sales.clone();
    let (first, second) = tokio::join!(
        first_sales.reserve_order_line(
            f.tenant_id,
            first_order.id,
            first_line.id,
            Some(reel.id),
            d("70"),
            " manual fifo ".into(),
            "compete-first",
        ),
        second_sales.reserve_order_line(
            f.tenant_id,
            second_order.id,
            second_line.id,
            Some(reel.id),
            d("70"),
            "manual fifo".into(),
            "compete-second",
        ),
    );
    assert_eq!(usize::from(first.is_ok()) + usize::from(second.is_ok()), 1);
    let stored_reel = f.db.get_reel(f.tenant_id, reel.id).await.unwrap().unwrap();
    assert_eq!(stored_reel.reserved_length.value(), d("70"));
    assert_eq!(stored_reel.remaining_length.value(), d("100"));
    assert_eq!(reel_balance(&f, &stored_reel).await.reserved, d("70"));

    let winner = first.or(second).unwrap();
    assert_eq!(winner.allocation_rule, "manual fifo");
    assert_eq!(winner.algorithm_version, "manual-v1");
    let first_won = winner.source_document_id == first_order.id;
    let losing_order = if first_won { second_order } else { first_order };
    let losing_line = if first_won { second_line } else { first_line };
    assert!(f
        .sales
        .reserve_order_line(
            f.tenant_id,
            losing_order.id,
            losing_line.id,
            Some(reel.id),
            d("31"),
            "manual fifo".into(),
            "compete-over",
        )
        .await
        .is_err());
    assert_eq!(
        f.db.get_reel(f.tenant_id, reel.id)
            .await
            .unwrap()
            .unwrap()
            .reserved_length
            .value(),
        d("70")
    );

    // 另造一盘 100m：两单各预留 60/40。后单整盘出库必须先核销自己的 40m，
    // 但前单的 60m 仍阻止整盘出库，且失败时自己的核销也必须回滚。
    let whole_reel = receive_reel(&f, "RES-WHOLE", "100").await;
    let (whole_first, whole_first_line) = confirmed_order(&f, f.reel_sku_id, "60").await;
    let (whole_second, whole_second_line) = confirmed_order(&f, f.reel_sku_id, "40").await;
    f.sales
        .reserve_order_line(
            f.tenant_id,
            whole_first.id,
            whole_first_line.id,
            Some(whole_reel.id),
            d("60"),
            "manual".into(),
            "whole-first-reserve",
        )
        .await
        .unwrap();
    let own = f
        .sales
        .reserve_order_line(
            f.tenant_id,
            whole_second.id,
            whole_second_line.id,
            Some(whole_reel.id),
            d("40"),
            "manual".into(),
            "whole-second-reserve",
        )
        .await
        .unwrap();
    assert!(f
        .sales
        .deliver_line(
            f.tenant_id,
            whole_second.id,
            whole_second_line.id,
            DeliveryMode::WholeReel {
                reel_id: whole_reel.id
            },
            "whole-blocked",
        )
        .await
        .is_err());
    let unchanged = f
        .sales
        .list_order_reservations(f.tenant_id, whole_second.id)
        .await
        .unwrap();
    assert_eq!(unchanged.len(), 1);
    assert_eq!(unchanged[0].id, own.id);
    assert_eq!(unchanged[0].fulfilled_qty, Decimal::ZERO);
    assert_eq!(unchanged[0].status, ReservationStatus::Active);
    let stored_whole =
        f.db.get_reel(f.tenant_id, whole_reel.id)
            .await
            .unwrap()
            .unwrap();
    assert_eq!(stored_whole.reserved_length.value(), d("100"));
    assert_eq!(stored_whole.remaining_length.value(), d("100"));
}

#[tokio::test]
async fn cross_order_release_is_rejected_and_partial_consume_release_is_exact() {
    let f = fixture().await;
    let reel = receive_reel(&f, "RES-PARTIAL", "100").await;
    let (owner, owner_line) = confirmed_order(&f, f.reel_sku_id, "100").await;
    let (other, _other_line) = confirmed_order(&f, f.reel_sku_id, "10").await;
    let reservation = f
        .sales
        .reserve_order_line(
            f.tenant_id,
            owner.id,
            owner_line.id,
            Some(reel.id),
            d("80"),
            " manual ".into(),
            "partial-reserve",
        )
        .await
        .unwrap();

    let unauthorized = f
        .sales
        .release_order_reservation(
            f.tenant_id,
            other.id,
            reservation.id,
            d("10"),
            "not my reservation".into(),
            "partial-unauthorized",
        )
        .await;
    assert!(unauthorized.is_err());
    assert_eq!(
        f.sales
            .list_order_reservations(f.tenant_id, owner.id)
            .await
            .unwrap()[0]
            .released_qty,
        Decimal::ZERO
    );
    assert_eq!(
        f.db.get_reel(f.tenant_id, reel.id)
            .await
            .unwrap()
            .unwrap()
            .reserved_length
            .value(),
        d("80")
    );

    // 与交付共用原始幂等键也不能冲突：预留使用独立命名空间。
    let delivered = f
        .sales
        .deliver_line(
            f.tenant_id,
            owner.id,
            owner_line.id,
            DeliveryMode::Cut {
                reel_id: reel.id,
                planned: d("40"),
                actual: d("40"),
                loss: d("0"),
                tolerance: d("0"),
            },
            "partial-reserve",
        )
        .await
        .unwrap();
    assert_eq!(delivered, (d("40"), d("80")));
    let after_delivery = f
        .sales
        .list_order_reservations(f.tenant_id, owner.id)
        .await
        .unwrap()[0]
        .clone();
    assert_eq!(after_delivery.fulfilled_qty, d("40"));
    assert_eq!(after_delivery.remaining(), d("40"));
    assert_eq!(after_delivery.status, ReservationStatus::Active);
    assert_eq!(after_delivery.version, 2);
    let stored_reel = f.db.get_reel(f.tenant_id, reel.id).await.unwrap().unwrap();
    assert_eq!(stored_reel.remaining_length.value(), d("60"));
    assert_eq!(stored_reel.reserved_length.value(), d("40"));
    assert_eq!(reel_balance(&f, &stored_reel).await.reserved, d("40"));
    assert_eq!(
        stored_order(&f, owner.id).await.0.status,
        SalesOrderStatus::PartiallyDelivered
    );

    let released = f
        .sales
        .release_order_reservation(
            f.tenant_id,
            owner.id,
            reservation.id,
            d("10"),
            " reduce allocation ".into(),
            "partial-release",
        )
        .await
        .unwrap();
    assert_eq!(released.released_qty, d("10"));
    assert_eq!(released.remaining(), d("30"));
    assert_eq!(released.status, ReservationStatus::Active);
    let replay = f
        .sales
        .release_order_reservation(
            f.tenant_id,
            owner.id,
            reservation.id,
            d("10"),
            "reduce allocation".into(),
            "partial-release",
        )
        .await
        .unwrap();
    assert_eq!(replay, released);
    let changed = f
        .sales
        .release_order_reservation(
            f.tenant_id,
            owner.id,
            reservation.id,
            d("11"),
            "reduce allocation".into(),
            "partial-release",
        )
        .await;
    assert!(changed.is_err());
    let stored_reel = f.db.get_reel(f.tenant_id, reel.id).await.unwrap().unwrap();
    assert_eq!(stored_reel.reserved_length.value(), d("30"));
    assert_eq!(reel_balance(&f, &stored_reel).await.reserved, d("30"));
    let event_delta: Decimal = f
        .inventory
        .reel_history(f.tenant_id, reel.id)
        .await
        .unwrap()
        .iter()
        .map(|event| event.reservation_delta_m)
        .sum();
    assert_eq!(event_delta, d("30"));
}

#[tokio::test]
async fn cancel_after_partial_delivery_releases_remaining_and_keeps_delivery() {
    let f = fixture().await;
    let reel = receive_reel(&f, "RES-CANCEL", "100").await;
    let (order, line) = confirmed_order(&f, f.reel_sku_id, "100").await;
    let reservation = f
        .sales
        .reserve_order_line(
            f.tenant_id,
            order.id,
            line.id,
            Some(reel.id),
            d("100"),
            "manual".into(),
            "cancel-reserve",
        )
        .await
        .unwrap();
    f.sales
        .deliver_line(
            f.tenant_id,
            order.id,
            line.id,
            DeliveryMode::Cut {
                reel_id: reel.id,
                planned: d("30"),
                actual: d("30"),
                loss: d("0"),
                tolerance: d("0"),
            },
            "cancel-deliver",
        )
        .await
        .unwrap();
    let before_close = stored_order(&f, order.id).await.0;
    assert!(f
        .sales
        .close_order_with_reason(f.tenant_id, order.id, before_close.version, None)
        .await
        .is_err());
    assert_eq!(
        f.db.get_reel(f.tenant_id, reel.id)
            .await
            .unwrap()
            .unwrap()
            .reserved_length
            .value(),
        d("70")
    );

    let cancelled = f
        .sales
        .cancel_order_with_reason(
            f.tenant_id,
            order.id,
            before_close.version,
            Some(" customer changed plan ".into()),
        )
        .await
        .unwrap();
    assert_eq!(cancelled.status, SalesOrderStatus::Cancelled);
    let (_, stored_lines) = stored_order(&f, order.id).await;
    assert_eq!(
        stored_lines[0].delivered_qty,
        Meters::new(d("30"), "delivered").unwrap()
    );
    let stored_reservation = f
        .sales
        .list_order_reservations(f.tenant_id, order.id)
        .await
        .unwrap()[0]
        .clone();
    assert_eq!(stored_reservation.id, reservation.id);
    assert_eq!(stored_reservation.fulfilled_qty, d("30"));
    assert_eq!(stored_reservation.released_qty, d("70"));
    assert_eq!(stored_reservation.status, ReservationStatus::Released);
    let stored_reel = f.db.get_reel(f.tenant_id, reel.id).await.unwrap().unwrap();
    assert_eq!(stored_reel.remaining_length.value(), d("70"));
    assert_eq!(stored_reel.reserved_length.value(), Decimal::ZERO);
    assert_eq!(reel_balance(&f, &stored_reel).await.reserved, Decimal::ZERO);
    let receivables: Vec<_> =
        f.db.list_finance_documents(f.tenant_id)
            .await
            .unwrap()
            .into_iter()
            .filter(|document| {
                document.direction == FinanceDirection::Receivable
                    && document.source_document_id == order.id
            })
            .collect();
    assert_eq!(receivables.len(), 1);
    assert_eq!(receivables[0].amount.value(), d("60"));
}

#[tokio::test]
async fn reservation_replay_and_changed_request_are_idempotent() {
    let f = fixture().await;
    let reel = receive_reel(&f, "RES-IDEMPOTENT", "100").await;
    let (order, line) = confirmed_order(&f, f.reel_sku_id, "50").await;
    let first = f
        .sales
        .reserve_order_line(
            f.tenant_id,
            order.id,
            line.id,
            Some(reel.id),
            d("50"),
            "manual".into(),
            "idempotent-reserve",
        )
        .await
        .unwrap();
    let order_version = stored_order(&f, order.id).await.0.version;
    let replay = f
        .sales
        .reserve_order_line(
            f.tenant_id,
            order.id,
            line.id,
            Some(reel.id),
            d("50"),
            "manual".into(),
            "idempotent-reserve",
        )
        .await
        .unwrap();
    assert_eq!(replay, first);
    assert_eq!(stored_order(&f, order.id).await.0.version, order_version);
    assert_eq!(
        f.sales
            .list_order_reservations(f.tenant_id, order.id)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(f
        .sales
        .reserve_order_line(
            f.tenant_id,
            order.id,
            line.id,
            Some(reel.id),
            d("40"),
            "manual".into(),
            "idempotent-reserve",
        )
        .await
        .is_err());
    let stored_reel = f.db.get_reel(f.tenant_id, reel.id).await.unwrap().unwrap();
    assert_eq!(stored_reel.reserved_length.value(), d("50"));
    assert_eq!(
        stored_order(&f, order.id).await.0.status,
        SalesOrderStatus::Allocated
    );

    let allocated = stored_order(&f, order.id).await.0;
    let closed = f
        .sales
        .close_order_with_reason(
            f.tenant_id,
            order.id,
            allocated.version,
            Some("allocation no longer needed".into()),
        )
        .await
        .unwrap();
    assert_eq!(closed.status, SalesOrderStatus::Closed);
    let stored_reservation = f
        .sales
        .list_order_reservations(f.tenant_id, order.id)
        .await
        .unwrap()[0]
        .clone();
    assert_eq!(stored_reservation.released_qty, d("50"));
    assert_eq!(stored_reservation.status, ReservationStatus::Released);
    assert_eq!(
        f.db.get_reel(f.tenant_id, reel.id)
            .await
            .unwrap()
            .unwrap()
            .reserved_length
            .value(),
        Decimal::ZERO
    );
}

#[tokio::test]
async fn non_reel_balance_reserve_release_and_delivery_are_consistent() {
    let f = fixture().await;
    let key = seed_quantity_balance(&f, "10").await;
    let (order, line) = confirmed_order(&f, f.quantity_sku_id, "8").await;
    let reservation = f
        .sales
        .reserve_order_line(
            f.tenant_id,
            order.id,
            line.id,
            None,
            d("6"),
            "manual".into(),
            "quantity-reserve",
        )
        .await
        .unwrap();
    let balance = f.db.get_balance(&key).await.unwrap().unwrap();
    assert_eq!(balance.on_hand, d("10"));
    assert_eq!(balance.reserved, d("6"));
    assert_eq!(balance.available(), d("4"));

    f.sales
        .release_order_reservation(
            f.tenant_id,
            order.id,
            reservation.id,
            d("2"),
            "reduce".into(),
            "quantity-release",
        )
        .await
        .unwrap();
    let balance = f.db.get_balance(&key).await.unwrap().unwrap();
    assert_eq!(balance.reserved, d("4"));
    assert_eq!(balance.available(), d("6"));

    assert_eq!(
        f.sales
            .deliver_line(
                f.tenant_id,
                order.id,
                line.id,
                DeliveryMode::Quantity,
                "quantity-deliver",
            )
            .await
            .unwrap(),
        (d("8"), d("16"))
    );
    let balance = f.db.get_balance(&key).await.unwrap().unwrap();
    assert_eq!(balance.on_hand, d("2"));
    assert_eq!(balance.reserved, Decimal::ZERO);
    assert_eq!(balance.available(), d("2"));
    let stored = f
        .sales
        .list_order_reservations(f.tenant_id, order.id)
        .await
        .unwrap()[0]
        .clone();
    assert_eq!(stored.fulfilled_qty, d("4"));
    assert_eq!(stored.released_qty, d("2"));
    assert_eq!(stored.remaining(), Decimal::ZERO);
    assert_eq!(stored.status, ReservationStatus::Fulfilled);
    assert_eq!(
        stored_order(&f, order.id).await.0.status,
        SalesOrderStatus::Delivered
    );
}

#[tokio::test]
async fn requested_quantity_delivery_is_partial_idempotent_and_uses_one_actual_quantity() {
    let f = fixture().await;
    let key = seed_quantity_balance(&f, "10").await;
    let (order, line) = confirmed_order(&f, f.quantity_sku_id, "8").await;
    let actor = new_id();
    let reservation = f
        .sales
        .reserve_order_line_with_actor(
            f.tenant_id,
            order.id,
            line.id,
            None,
            d("6"),
            "manual".into(),
            "requested-reserve",
            Some(actor),
        )
        .await
        .unwrap();
    f.sales
        .release_order_reservation_with_actor(
            f.tenant_id,
            order.id,
            reservation.id,
            d("2"),
            "reduce".into(),
            "requested-release",
            Some(actor),
        )
        .await
        .unwrap();

    let mode = DeliveryMode::QuantityRequested { requested: d("3") };
    assert_eq!(
        f.sales
            .deliver_line_with_actor(
                f.tenant_id,
                order.id,
                line.id,
                mode.clone(),
                "requested-deliver-1",
                Some(actor),
            )
            .await
            .unwrap(),
        (d("3"), d("6"))
    );
    let balance = f.db.get_balance(&key).await.unwrap().unwrap();
    assert_eq!(balance.on_hand, d("7"));
    assert_eq!(balance.reserved, d("1"));
    assert_eq!(balance.available(), d("6"));
    let (stored, stored_lines) = stored_order(&f, order.id).await;
    assert_eq!(stored_lines[0].delivered_qty.value(), d("3"));
    assert_eq!(stored.status, SalesOrderStatus::PartiallyDelivered);
    let stored_reservation = f
        .sales
        .list_order_reservations(f.tenant_id, order.id)
        .await
        .unwrap()[0]
        .clone();
    assert_eq!(stored_reservation.fulfilled_qty, d("3"));
    assert_eq!(stored_reservation.released_qty, d("2"));
    assert_eq!(stored_reservation.remaining(), d("1"));
    assert_eq!(stored_reservation.status, ReservationStatus::Active);
    assert_eq!(
        order_receivables(&f, order.id).await[0].amount.value(),
        d("6")
    );

    let version_before_replay = stored.version;
    assert_eq!(
        f.sales
            .deliver_line_with_actor(
                f.tenant_id,
                order.id,
                line.id,
                mode.clone(),
                "requested-deliver-1",
                Some(actor),
            )
            .await
            .unwrap(),
        (d("3"), d("6"))
    );
    assert_eq!(
        stored_order(&f, order.id).await.0.version,
        version_before_replay
    );
    assert_eq!(order_receivables(&f, order.id).await.len(), 1);
    assert_eq!(
        f.db.get_balance(&key).await.unwrap().unwrap().on_hand,
        d("7")
    );
    assert!(f
        .sales
        .deliver_line(
            f.tenant_id,
            order.id,
            line.id,
            DeliveryMode::QuantityRequested { requested: d("4") },
            "requested-deliver-1",
        )
        .await
        .is_err());

    assert_eq!(
        f.sales
            .deliver_line(
                f.tenant_id,
                order.id,
                line.id,
                DeliveryMode::QuantityRequested { requested: d("2") },
                "requested-deliver-2",
            )
            .await
            .unwrap(),
        (d("2"), d("4"))
    );
    let balance = f.db.get_balance(&key).await.unwrap().unwrap();
    assert_eq!(balance.on_hand, d("5"));
    assert_eq!(balance.reserved, Decimal::ZERO);
    let stored_reservation = f
        .sales
        .list_order_reservations(f.tenant_id, order.id)
        .await
        .unwrap()[0]
        .clone();
    assert_eq!(stored_reservation.fulfilled_qty, d("4"));
    assert_eq!(stored_reservation.released_qty, d("2"));
    assert_eq!(stored_reservation.status, ReservationStatus::Fulfilled);

    // 旧 Quantity 变体仍保持“交付全部剩余”的兼容语义。
    assert_eq!(
        f.sales
            .deliver_line(
                f.tenant_id,
                order.id,
                line.id,
                DeliveryMode::Quantity,
                "requested-deliver-remainder",
            )
            .await
            .unwrap(),
        (d("3"), d("6"))
    );
    assert_eq!(
        f.db.get_balance(&key).await.unwrap().unwrap().on_hand,
        d("2")
    );
    assert_eq!(
        stored_order(&f, order.id).await.1[0].delivered_qty.value(),
        d("8")
    );
    assert_eq!(
        stored_order(&f, order.id).await.0.status,
        SalesOrderStatus::Delivered
    );
    let receivables = order_receivables(&f, order.id).await;
    assert_eq!(receivables.len(), 3);
    assert_eq!(
        receivables
            .iter()
            .map(|document| document.amount.value())
            .sum::<Decimal>(),
        d("16")
    );
}

#[tokio::test]
async fn requested_quantity_validation_and_stock_failure_roll_back_every_side_effect() {
    let f = fixture().await;
    let key = seed_quantity_balance(&f, "6").await;
    let (order, line) = confirmed_order(&f, f.quantity_sku_id, "8").await;
    let baseline = stored_order(&f, order.id).await.0;

    for (index, requested) in [d("0"), d("-1"), d("9"), d("1.0000001")]
        .into_iter()
        .enumerate()
    {
        assert!(f
            .sales
            .deliver_line(
                f.tenant_id,
                order.id,
                line.id,
                DeliveryMode::QuantityRequested { requested },
                &format!("invalid-requested-{index}"),
            )
            .await
            .is_err());
        assert_eq!(stored_order(&f, order.id).await.0, baseline);
        assert_eq!(
            stored_order(&f, order.id).await.1[0].delivered_qty,
            Meters::ZERO
        );
        assert_eq!(
            f.db.get_balance(&key).await.unwrap().unwrap().on_hand,
            d("6")
        );
        assert!(order_receivables(&f, order.id).await.is_empty());
    }

    let reservation = f
        .sales
        .reserve_order_line(
            f.tenant_id,
            order.id,
            line.id,
            None,
            d("5"),
            "manual".into(),
            "rollback-reserve",
        )
        .await
        .unwrap();
    let allocated = stored_order(&f, order.id).await.0;
    assert!(f
        .sales
        .deliver_line(
            f.tenant_id,
            order.id,
            line.id,
            DeliveryMode::QuantityRequested { requested: d("7") },
            "requested-over-stock",
        )
        .await
        .is_err());
    let unchanged_reservation = f
        .sales
        .list_order_reservations(f.tenant_id, order.id)
        .await
        .unwrap()[0]
        .clone();
    assert_eq!(unchanged_reservation, reservation);
    assert_eq!(stored_order(&f, order.id).await.0, allocated);
    let balance = f.db.get_balance(&key).await.unwrap().unwrap();
    assert_eq!(balance.on_hand, d("6"));
    assert_eq!(balance.reserved, d("5"));
    assert!(order_receivables(&f, order.id).await.is_empty());

    assert_eq!(
        f.sales
            .deliver_line(
                f.tenant_id,
                order.id,
                line.id,
                DeliveryMode::QuantityRequested {
                    requested: d("2.500001")
                },
                "requested-six-places",
            )
            .await
            .unwrap(),
        (d("2.500001"), d("5.000002"))
    );
    let balance = f.db.get_balance(&key).await.unwrap().unwrap();
    assert_eq!(balance.on_hand, d("3.499999"));
    assert_eq!(balance.reserved, d("2.499999"));
    let partially_delivered = stored_order(&f, order.id).await.0;
    assert!(f
        .sales
        .deliver_line(
            f.tenant_id,
            order.id,
            line.id,
            DeliveryMode::QuantityRequested { requested: d("6") },
            "requested-over-remaining",
        )
        .await
        .is_err());
    assert_eq!(stored_order(&f, order.id).await.0, partially_delivered);
    assert_eq!(order_receivables(&f, order.id).await.len(), 1);

    let (unreserved_order, unreserved_line) = confirmed_order(&f, f.quantity_sku_id, "20").await;
    let before_stock_failure = f.db.get_balance(&key).await.unwrap().unwrap();
    assert!(f
        .sales
        .deliver_line(
            f.tenant_id,
            unreserved_order.id,
            unreserved_line.id,
            DeliveryMode::QuantityRequested { requested: d("8") },
            "requested-unreserved-over-stock",
        )
        .await
        .is_err());
    assert_eq!(
        f.db.get_balance(&key).await.unwrap().unwrap(),
        before_stock_failure
    );
    assert_eq!(
        stored_order(&f, unreserved_order.id).await.1[0].delivered_qty,
        Meters::ZERO
    );
    assert!(order_receivables(&f, unreserved_order.id).await.is_empty());
}

#[tokio::test]
async fn credit_confirmation_counts_open_orders_and_receivables_without_double_counting() {
    let f = fixture().await;
    seed_quantity_balance(&f, "80").await;
    let (existing, existing_line) = approved_order(&f, f.credit_customer_id, "60").await;
    f.sales
        .confirm_order(f.tenant_id, existing.id, existing.version)
        .await
        .unwrap();

    let (over_limit, _) = approved_order(&f, f.credit_customer_id, "50").await;
    let error = f
        .sales
        .confirm_order(f.tenant_id, over_limit.id, over_limit.version)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("超出信用额度"));
    assert_eq!(
        stored_order(&f, over_limit.id).await.0.status,
        SalesOrderStatus::Draft
    );

    f.sales
        .deliver_line(
            f.tenant_id,
            existing.id,
            existing_line.id,
            DeliveryMode::QuantityRequested { requested: d("20") },
            "credit-partial-delivery",
        )
        .await
        .unwrap();
    assert_eq!(
        order_receivables(&f, existing.id).await[0].amount.value(),
        d("20")
    );
    assert_eq!(
        stored_order(&f, existing.id).await.1[0]
            .delivered_qty
            .value(),
        d("20")
    );

    // 已交付 20 后：应收 20 + 原单未交付 40，不能重复计入整单 60。
    let (over_limit_after_delivery, _) = approved_order(&f, f.credit_customer_id, "45").await;
    assert!(f
        .sales
        .confirm_order(
            f.tenant_id,
            over_limit_after_delivery.id,
            over_limit_after_delivery.version,
        )
        .await
        .is_err());
    assert_eq!(
        stored_order(&f, over_limit_after_delivery.id)
            .await
            .0
            .status,
        SalesOrderStatus::Draft
    );

    let (at_limit, _) = approved_order(&f, f.credit_customer_id, "40").await;
    let confirmed = f
        .sales
        .confirm_order(f.tenant_id, at_limit.id, at_limit.version)
        .await
        .unwrap();
    assert_eq!(confirmed.status, SalesOrderStatus::Confirmed);
}

#[tokio::test]
async fn concurrent_credit_confirmations_cannot_both_pass_the_same_limit() {
    let path = std::env::temp_dir().join(format!("cablepilot-credit-{}.sqlite", new_id()));
    let db = Arc::new(SqliteDatabase::open(&path).await.unwrap());
    let f = fixture_with_db(db.clone()).await;
    let (first, _) = approved_order(&f, f.credit_customer_id, "60").await;
    let (second, _) = approved_order(&f, f.credit_customer_id, "60").await;
    let first_sales = f.sales.clone();
    let second_sales = f.sales.clone();
    let (first_result, second_result) = tokio::join!(
        first_sales.confirm_order(f.tenant_id, first.id, first.version),
        second_sales.confirm_order(f.tenant_id, second.id, second.version),
    );
    assert_eq!(
        usize::from(first_result.is_ok()) + usize::from(second_result.is_ok()),
        1
    );
    let loser = if first_result.is_ok() { second } else { first };
    assert_eq!(
        stored_order(&f, loser.id).await.0.status,
        SalesOrderStatus::Draft
    );
    assert_eq!(
        f.sales
            .list_orders(f.tenant_id)
            .await
            .unwrap()
            .iter()
            .filter(|(order, _)| {
                order.customer_id == f.credit_customer_id
                    && order.status == SalesOrderStatus::Confirmed
            })
            .count(),
        1
    );

    drop(f);
    drop(db);
    let _ = std::fs::remove_file(path);
}
