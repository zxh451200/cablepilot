//! 订单预留的共享存储契约测试。只使用 repository，不依赖业务预留服务。

use super::d;
use cablepilot_core::domain::ids::new_id;
use cablepilot_core::domain::inventory::{BalanceKey, InventoryBalance};
use cablepilot_core::domain::master::{Company, Warehouse};
use cablepilot_core::domain::partner::{BusinessPartner, PartnerStatus, PartnerType};
use cablepilot_core::domain::quantity::{Meters, Money};
use cablepilot_core::domain::reel::{CableReel, NewReel, QualityStatus};
use cablepilot_core::domain::reservation::{ReservationStatus, StockReservation};
use cablepilot_core::domain::sales::{
    ApprovalStatus, SalesOrder, SalesOrderLine, SalesOrderStatus,
};
use cablepilot_core::repository::{Database, ReelEvent};
use cablepilot_core::services::SetupService;
use cablepilot_core::AppError;
use rust_decimal::Decimal;
use std::sync::Arc;
use time::{format_description::well_known::Rfc3339, OffsetDateTime};
use uuid::Uuid;

struct Fixture {
    company: Company,
    warehouse_id: Uuid,
    sku_id: Uuid,
    order_id: Uuid,
    line_id: Uuid,
    reel_id: Option<Uuid>,
}

async fn fixture(
    db: Arc<dyn Database>,
    name: &str,
    reel_tracked: bool,
    isolated_tenant: bool,
) -> Fixture {
    let setup = SetupService::new(db.clone());
    let (company, warehouse) = if isolated_tenant {
        let company = Company {
            tenant_id: new_id(),
            organization_id: new_id(),
            name: name.into(),
        };
        let warehouse = Warehouse {
            id: new_id(),
            tenant_id: company.tenant_id,
            organization_id: company.organization_id,
            code: format!("WH-{}", Uuid::now_v7()),
            name: "预留测试仓库".into(),
        };
        let mut tx = db.begin().await.unwrap();
        tx.insert_company(&company).await.unwrap();
        tx.insert_warehouse(&warehouse).await.unwrap();
        tx.commit().await.unwrap();
        (company, warehouse)
    } else {
        let company = setup.create_company(name).await.unwrap();
        let warehouse = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
        (company, warehouse)
    };
    let sku = setup
        .create_sku(
            company.tenant_id,
            &format!("RES-{}", Uuid::now_v7()),
            "预留测试电缆",
            reel_tracked,
        )
        .await
        .unwrap();
    let customer = BusinessPartner {
        id: new_id(),
        tenant_id: company.tenant_id,
        partner_code: format!("CUST-{}", Uuid::now_v7()),
        partner_type: PartnerType::Customer,
        legal_name: name.into(),
        display_name: name.into(),
        tax_identifier: None,
        phone: None,
        email: None,
        payment_term_days: 0,
        credit_limit: Money::ZERO,
        status: PartnerStatus::Active,
        version: 1,
    };
    let order = SalesOrder {
        id: new_id(),
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        document_no: format!("SO-{}", Uuid::now_v7()),
        customer_id: customer.id,
        warehouse_id: warehouse.id,
        owner_user_id: None,
        team_id: None,
        document_date: "2026-11-25".into(),
        status: SalesOrderStatus::Confirmed,
        approval_status: ApprovalStatus::NotRequired,
        note: None,
        version: 1,
    };
    let line = SalesOrderLine {
        id: new_id(),
        tenant_id: company.tenant_id,
        sales_order_id: order.id,
        line_no: 1,
        sku_id: sku.id,
        sku_code_snapshot: sku.code.clone(),
        name_snapshot: sku.name.clone(),
        base_unit_code: sku.base_unit_code.clone(),
        ordered_qty: Meters::new(d("100"), "ordered_qty").unwrap(),
        unit_price: Money::new(d("12.5"), "unit_price").unwrap(),
        delivered_qty: Meters::ZERO,
    };
    let reel = if reel_tracked {
        Some(
            CableReel::receive(NewReel {
                tenant_id: company.tenant_id,
                sku_id: sku.id,
                warehouse_id: warehouse.id,
                location_id: None,
                reel_code: format!("RES-REEL-{}", Uuid::now_v7()),
                lot_code: Some("LOT-RES".into()),
                length: Meters::new(d("100"), "length").unwrap(),
                cost_value: Money::new(d("1000"), "cost_value").unwrap(),
                quality_status: QualityStatus::Released,
            })
            .unwrap(),
        )
    } else {
        None
    };
    let balance = InventoryBalance {
        key: BalanceKey {
            tenant_id: company.tenant_id,
            organization_id: company.organization_id,
            warehouse_id: warehouse.id,
            location_id: None,
            sku_id: sku.id,
            reel_id: reel.as_ref().map(|reel| reel.id),
            lot_code: reel.as_ref().and_then(|reel| reel.lot_code.clone()),
            quality_status: QualityStatus::Released.as_code().into(),
        },
        on_hand: d("100"),
        reserved: Decimal::ZERO,
        blocked: Decimal::ZERO,
        version: 1,
    };
    let mut tx = db.begin().await.unwrap();
    tx.insert_partner(&customer).await.unwrap();
    tx.insert_sales_order(&order, std::slice::from_ref(&line))
        .await
        .unwrap();
    if let Some(reel) = &reel {
        tx.insert_reel(reel).await.unwrap();
    }
    tx.save_balance(&balance).await.unwrap();
    tx.commit().await.unwrap();

    Fixture {
        company,
        warehouse_id: warehouse.id,
        sku_id: sku.id,
        order_id: order.id,
        line_id: line.id,
        reel_id: reel.map(|reel| reel.id),
    }
}

fn reservation(fixture: &Fixture, reserved_qty: &str) -> StockReservation {
    StockReservation {
        id: new_id(),
        tenant_id: fixture.company.tenant_id,
        organization_id: fixture.company.organization_id,
        source_document_id: fixture.order_id,
        source_line_id: fixture.line_id,
        sku_id: fixture.sku_id,
        warehouse_id: fixture.warehouse_id,
        reel_id: fixture.reel_id,
        reserved_qty: d(reserved_qty),
        fulfilled_qty: Decimal::ZERO,
        released_qty: Decimal::ZERO,
        status: ReservationStatus::Active,
        version: 1,
        allocation_rule: "fifo".into(),
        algorithm_version: "alloc-v1".into(),
        expires_at: Some("2026-12-01T08:00:00+08:00".into()),
        created_at: "2026-11-25T01:02:03.123456Z".into(),
        released_at: None,
    }
}

async fn insert(db: Arc<dyn Database>, value: &StockReservation) {
    let mut tx = db.begin().await.unwrap();
    tx.insert_stock_reservation(value).await.unwrap();
    tx.commit().await.unwrap();
}

pub async fn stock_reservation_storage_contract(db: Arc<dyn Database>) {
    let tracked = fixture(db.clone(), "盘号预留测试", true, false).await;
    let bulk = fixture(db.clone(), "非盘号预留测试", false, false).await;
    let other = fixture(db.clone(), "其他租户预留测试", true, true).await;
    let tracked_reservation = reservation(&tracked, "10.123456");
    let bulk_reservation = reservation(&bulk, "4.000001");
    let other_reservation = reservation(&other, "7.777777");
    insert(db.clone(), &tracked_reservation).await;
    insert(db.clone(), &bulk_reservation).await;
    insert(db.clone(), &other_reservation).await;

    // 完整映射与租户/订单过滤，包括事务内列表。
    let all = db
        .list_stock_reservations(tracked.company.tenant_id, None)
        .await
        .unwrap();
    assert_eq!(all.len(), 2);
    assert!(all.contains(&tracked_reservation));
    assert!(all.contains(&bulk_reservation));
    assert_eq!(tracked_reservation.remaining(), d("10.123456"));
    let by_order = db
        .list_stock_reservations(tracked.company.tenant_id, Some(tracked.order_id))
        .await
        .unwrap();
    assert_eq!(by_order, vec![tracked_reservation.clone()]);
    assert!(db
        .list_stock_reservations(tracked.company.tenant_id, Some(other.order_id))
        .await
        .unwrap()
        .is_empty());
    assert!(db
        .list_stock_reservations(new_id(), None)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        db.list_stock_reservations(other.company.tenant_id, None)
            .await
            .unwrap(),
        vec![other_reservation.clone()]
    );
    assert_eq!(
        db.list_stock_reservations(bulk.company.tenant_id, Some(bulk.order_id))
            .await
            .unwrap(),
        vec![bulk_reservation.clone()]
    );
    {
        let mut tx = db.begin().await.unwrap();
        assert_eq!(
            tx.list_stock_reservations_in_transaction(tracked.company.tenant_id, None)
                .await
                .unwrap(),
            all.clone()
        );
        assert_eq!(
            tx.list_stock_reservations_in_transaction(
                tracked.company.tenant_id,
                Some(tracked.order_id)
            )
            .await
            .unwrap(),
            vec![tracked_reservation.clone()]
        );
        assert!(tx
            .find_stock_reservation_for_update(other.company.tenant_id, tracked_reservation.id)
            .await
            .unwrap()
            .is_none());
        tx.commit().await.unwrap();
    }

    // 同一事务中的版本冲突必须不改变原值。
    {
        let mut tx = db.begin().await.unwrap();
        let current = tx
            .find_stock_reservation_for_update(tracked.company.tenant_id, tracked_reservation.id)
            .await
            .unwrap()
            .unwrap();
        let mut first = current.clone();
        first.consume(d("2.000001")).unwrap();
        tx.update_stock_reservation(&first, current.version)
            .await
            .unwrap();
        let mut stale = current;
        stale.consume(d("1")).unwrap();
        let conflict = tx
            .update_stock_reservation(&stale, tracked_reservation.version)
            .await;
        assert!(
            matches!(conflict, Err(AppError::Conflict(_))),
            "{conflict:?}"
        );
        // 不提交，整个事务回滚。
    }
    assert_eq!(
        db.list_stock_reservations(tracked.company.tenant_id, Some(tracked.order_id))
            .await
            .unwrap(),
        vec![tracked_reservation.clone()]
    );

    // 交付核销：先部分核销，再全部核销；每一步都校验版本和六位精度。
    let mut current = tracked_reservation.clone();
    {
        let mut tx = db.begin().await.unwrap();
        current = tx
            .find_stock_reservation_for_update(tracked.company.tenant_id, current.id)
            .await
            .unwrap()
            .unwrap();
        let expected = current.version;
        current.consume(d("1.000001")).unwrap();
        current.allocation_rule = "fifo+nearest_expiry".into();
        current.algorithm_version = "alloc-v2".into();
        tx.update_stock_reservation(&current, expected)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    assert_eq!(current.version, 2);
    assert_eq!(current.fulfilled_qty, d("1.000001"));
    assert_eq!(current.remaining(), d("9.123455"));
    assert_eq!(current.status, ReservationStatus::Active);
    {
        let mut tx = db.begin().await.unwrap();
        let expected = current.version;
        current.consume(current.remaining()).unwrap();
        tx.update_stock_reservation(&current, expected)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    assert_eq!(current.version, 3);
    assert_eq!(current.remaining(), Decimal::ZERO);
    assert_eq!(current.status, ReservationStatus::Fulfilled);
    assert_eq!(
        db.list_stock_reservations(tracked.company.tenant_id, Some(tracked.order_id))
            .await
            .unwrap(),
        vec![current.clone()]
    );
    {
        let mut tx = db.begin().await.unwrap();
        let mut terminal = tx
            .find_stock_reservation_for_update(tracked.company.tenant_id, current.id)
            .await
            .unwrap()
            .unwrap();
        assert!(terminal.release(Decimal::ONE).is_err());
        assert!(terminal.consume(Decimal::ONE).is_err());
        terminal.tenant_id = other.company.tenant_id;
        assert!(matches!(
            tx.update_stock_reservation(&terminal, current.version - 1)
                .await,
            Err(AppError::Conflict(_))
        ));
        tx.commit().await.unwrap();
    }

    // 非盘号余额预留支持部分释放和完全释放，并记录终态时间。
    let mut released = bulk_reservation.clone();
    {
        let mut tx = db.begin().await.unwrap();
        released = tx
            .find_stock_reservation_for_update(bulk.company.tenant_id, released.id)
            .await
            .unwrap()
            .unwrap();
        let expected = released.version;
        released.release(d("0.000001")).unwrap();
        tx.update_stock_reservation(&released, expected)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    assert_eq!(released.remaining(), d("4"));
    assert_eq!(released.status, ReservationStatus::Active);
    {
        let mut tx = db.begin().await.unwrap();
        let expected = released.version;
        released.release(released.remaining()).unwrap();
        tx.update_stock_reservation(&released, expected)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    assert_eq!(released.status, ReservationStatus::Released);
    assert_eq!(released.released_qty, d("4.000001"));
    assert_eq!(released.version, 3);
    assert!(released.released_at.is_some());
    assert_eq!(
        db.list_stock_reservations(bulk.company.tenant_id, Some(bulk.order_id))
            .await
            .unwrap(),
        vec![released]
    );

    // 领域/存储共同拒绝负数量、超量和无效终态。
    for invalid in [
        StockReservation {
            id: new_id(),
            reserved_qty: Decimal::NEGATIVE_ONE,
            ..tracked_reservation.clone()
        },
        StockReservation {
            id: new_id(),
            fulfilled_qty: d("11"),
            ..tracked_reservation.clone()
        },
        StockReservation {
            id: new_id(),
            status: ReservationStatus::Fulfilled,
            ..tracked_reservation.clone()
        },
        StockReservation {
            id: new_id(),
            status: ReservationStatus::Released,
            released_qty: Decimal::ONE,
            ..tracked_reservation.clone()
        },
        StockReservation {
            id: new_id(),
            reserved_qty: d("0.0000001"),
            ..tracked_reservation.clone()
        },
    ] {
        let mut tx = db.begin().await.unwrap();
        assert!(tx.insert_stock_reservation(&invalid).await.is_err());
        // 不提交，避免不同数据库对错误后的事务状态产生差异。
    }

    // ReelEvent 新字段往返：正负预留变化及历史事件的 NULL/0。
    let occurred_at = OffsetDateTime::parse("2026-11-25T02:03:04Z", &Rfc3339).unwrap();
    let events = vec![
        ReelEvent {
            id: new_id(),
            tenant_id: tracked.company.tenant_id,
            reel_id: tracked.reel_id.unwrap(),
            event_type: "reservation_created".into(),
            source_document_type: "sales_order".into(),
            source_document_id: tracked.order_id,
            length_delta_m: Decimal::ZERO,
            loss_length_m: Decimal::ZERO,
            reservation_id: Some(tracked_reservation.id),
            reservation_delta_m: d("10.123456"),
            blocked_delta_m: Decimal::ZERO,
            from_warehouse_id: None,
            to_warehouse_id: None,
            from_location_id: None,
            to_location_id: None,
            reason: None,
            actor_user_id: None,
            occurred_at,
        },
        ReelEvent {
            id: new_id(),
            tenant_id: tracked.company.tenant_id,
            reel_id: tracked.reel_id.unwrap(),
            event_type: "reservation_consumed".into(),
            source_document_type: "sales_issue".into(),
            source_document_id: tracked.order_id,
            length_delta_m: d("-1.000001"),
            loss_length_m: Decimal::ZERO,
            reservation_id: Some(tracked_reservation.id),
            reservation_delta_m: d("-1.000001"),
            blocked_delta_m: Decimal::ZERO,
            from_warehouse_id: None,
            to_warehouse_id: None,
            from_location_id: None,
            to_location_id: None,
            reason: None,
            actor_user_id: None,
            occurred_at: occurred_at + time::Duration::seconds(1),
        },
        ReelEvent {
            id: new_id(),
            tenant_id: tracked.company.tenant_id,
            reel_id: tracked.reel_id.unwrap(),
            event_type: "receive_reel".into(),
            source_document_type: "purchase_receipt".into(),
            source_document_id: new_id(),
            length_delta_m: d("100"),
            loss_length_m: Decimal::ZERO,
            reservation_id: None,
            reservation_delta_m: Decimal::ZERO,
            blocked_delta_m: Decimal::ZERO,
            from_warehouse_id: None,
            to_warehouse_id: None,
            from_location_id: None,
            to_location_id: None,
            reason: None,
            actor_user_id: None,
            occurred_at: occurred_at + time::Duration::seconds(2),
        },
    ];
    {
        let mut tx = db.begin().await.unwrap();
        for event in &events {
            tx.append_reel_event(event).await.unwrap();
        }
        tx.commit().await.unwrap();
    }
    assert_eq!(
        db.list_reel_events(tracked.company.tenant_id, tracked.reel_id.unwrap())
            .await
            .unwrap(),
        events
    );
    assert!(db
        .list_reel_events(other.company.tenant_id, tracked.reel_id.unwrap())
        .await
        .unwrap()
        .is_empty());
}
