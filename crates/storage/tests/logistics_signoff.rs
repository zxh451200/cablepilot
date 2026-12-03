use cablepilot_core::domain::ids::{new_id, DocumentId, TenantId};
use cablepilot_core::domain::master::Company;
use cablepilot_core::domain::partner::PartnerType;
use cablepilot_core::domain::sales::SalesDeliveryLine;
use cablepilot_core::domain::shipment::{
    DeliveryException, DeliveryExceptionStatus, DeliveryExceptionType, DeliverySignoff,
    EvidenceLink, Shipment, ShipmentStatus, SignoffLine, SignoffStatus, TrackingEvent,
};
use cablepilot_core::repository::Database;
use cablepilot_core::services::{PartnerService, SetupService};
use cablepilot_storage::SqliteDatabase;
use rust_decimal::Decimal;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::SqlitePool;
use std::str::FromStr;
use std::sync::Arc;

fn d(value: &str) -> Decimal {
    Decimal::from_str(value).unwrap()
}

struct Fixture {
    // 必须持有临时目录：SQLite WAL 模式在后续 begin()/查询时会重新打开
    // -wal/-shm 文件；若目录在 fixture() 返回时被删除，会偶发
    // "unable to open database file"（code 14）。
    _dir: tempfile::TempDir,
    db: Arc<SqliteDatabase>,
    pool: SqlitePool,
    company: Company,
    source_line: SalesDeliveryLine,
    attachment_id: DocumentId,
    actor: uuid::Uuid,
}

async fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("logistics.db");
    let db = Arc::new(SqliteDatabase::open(&path).await.unwrap());
    let setup = SetupService::new(db.clone());
    let company = setup.create_company("物流签收测试公司").await.unwrap();
    let warehouse = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
    let sku = setup
        .create_sku(company.tenant_id, "LOG-SKU", "物流测试商品", false)
        .await
        .unwrap();
    let customer = PartnerService::new(db.clone())
        .create_partner(
            company.tenant_id,
            "LOG-CUSTOMER",
            PartnerType::Customer,
            "物流测试客户",
            "物流客户",
            None,
            None,
            None,
            0,
            d("0"),
        )
        .await
        .unwrap();
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(&path)
                .foreign_keys(true),
        )
        .await
        .unwrap();
    let order_id = new_id();
    let order_line_id = new_id();
    let delivery_id = new_id();
    let source_line_id = new_id();
    let attachment_id = new_id();
    let actor = new_id();
    let now = "2026-11-25T08:00:00Z";
    sqlx::query(
        "INSERT INTO sales_orders (id, tenant_id, organization_id, document_no, customer_id, warehouse_id, document_date, status, version, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, 'delivered', 1, ?, ?)",
    )
    .bind(order_id)
    .bind(company.tenant_id)
    .bind(company.organization_id)
    .bind("SO-LOG")
    .bind(customer.id)
    .bind(warehouse.id)
    .bind("2026-11-25")
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO sales_order_lines (id, tenant_id, sales_order_id, line_no, sku_id, sku_code_snapshot, name_snapshot, base_unit_code, ordered_qty_e6, unit_price_e6, delivered_qty_e6) VALUES (?, ?, ?, 1, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(order_line_id)
    .bind(company.tenant_id)
    .bind(order_id)
    .bind(sku.id)
    .bind(&sku.code)
    .bind(&sku.name)
    .bind(&sku.base_unit_code)
    .bind(10_000_000_i64)
    .bind(18_000_000_i64)
    .bind(10_000_000_i64)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO sales_deliveries (id, tenant_id, organization_id, sales_order_id, document_no, customer_id, warehouse_id, delivered_at, idempotency_key) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(delivery_id)
    .bind(company.tenant_id)
    .bind(company.organization_id)
    .bind(order_id)
    .bind("SD-LOG")
    .bind(customer.id)
    .bind(warehouse.id)
    .bind(now)
    .bind("log-delivery")
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO sales_delivery_lines (id, tenant_id, delivery_id, sales_order_id, sales_order_line_id, line_no, sku_id, warehouse_id, reel_id, lot_code, delivered_qty_e6, loss_qty_e6, unit_cost_e6, cost_amount_e6, unit_price_e6, sales_amount_e6, quality_status, source_ledger_line_no, returned_qty_e6, returned_cost_e6, returned_credit_e6) VALUES (?, ?, ?, ?, ?, 1, ?, ?, NULL, 'LOT-LOG', ?, 0, 0, 0, 18000000, 180000000, 'released', 1, 0, 0, 0)",
    )
    .bind(source_line_id)
    .bind(company.tenant_id)
    .bind(delivery_id)
    .bind(order_id)
    .bind(order_line_id)
    .bind(sku.id)
    .bind(warehouse.id)
    .bind(10_000_000_i64)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO attachments (id, tenant_id, organization_id, source_type, source_id, original_name, object_key, sha256, size_bytes, mime_type, acl_visibility, acl_read_permission, created_by, created_at) VALUES (?, ?, ?, 'sales_delivery', ?, 'proof.pdf', ?, ?, 10, 'application/pdf', 'organization', 'sales.order.manage', ?, ?)",
    )
    .bind(attachment_id)
    .bind(company.tenant_id)
    .bind(company.organization_id)
    .bind(delivery_id)
    .bind(format!("objects/{}", "a".repeat(32)))
    .bind("a".repeat(64))
    .bind(actor)
    .bind(now)
    .execute(&pool)
    .await
    .unwrap();
    let source_line = db
        .list_sales_deliveries(company.tenant_id, None)
        .await
        .unwrap()
        .remove(0)
        .1
        .remove(0);
    Fixture {
        _dir: dir,
        db,
        pool,
        company,
        source_line,
        attachment_id,
        actor,
    }
}

async fn create_shipment(
    f: &Fixture,
) -> (
    Shipment,
    Vec<cablepilot_core::domain::shipment::ShipmentLine>,
) {
    let delivery =
        f.db.list_sales_deliveries(f.company.tenant_id, None)
            .await
            .unwrap()
            .remove(0)
            .0;
    let (shipment, lines) = Shipment::from_delivery(
        &delivery,
        std::slice::from_ref(&f.source_line),
        &["m".into()],
        "SH-LOG".into(),
        Some("测试承运商".into()),
        Some("TRACK-1".into()),
        f.actor,
        "2026-11-25T08:00:00Z".into(),
    )
    .unwrap();
    let mut tx = f.db.begin().await.unwrap();
    tx.insert_shipment(&shipment, &lines).await.unwrap();
    tx.commit().await.unwrap();
    (shipment, lines)
}

fn signoff(
    f: &Fixture,
    shipment: &Shipment,
    line: &cablepilot_core::domain::shipment::ShipmentLine,
) -> (DeliverySignoff, Vec<SignoffLine>) {
    let signoff = DeliverySignoff {
        id: new_id(),
        tenant_id: f.company.tenant_id,
        organization_id: f.company.organization_id,
        shipment_id: shipment.id,
        receiver_name: "仓库签收人".into(),
        signed_at: None,
        note: Some("部分签收".into()),
        status: SignoffStatus::Draft,
        version: 1,
    };
    let lines = vec![SignoffLine {
        id: new_id(),
        signoff_id: signoff.id,
        shipment_line_id: line.id,
        signed_qty: d("6"),
        refused_qty: d("2"),
        unresolved_qty: d("2"),
        version: 1,
    }];
    (signoff, lines)
}

#[tokio::test]
async fn logistics_repository_lifecycle_has_no_sales_side_effects() {
    let f = fixture().await;
    let finance_before =
        f.db.list_finance_documents(f.company.tenant_id)
            .await
            .unwrap();
    let ledger_before =
        f.db.list_ledger_for_document(f.company.tenant_id, f.source_line.delivery_id)
            .await
            .unwrap();
    let (mut shipment, shipment_lines) = create_shipment(&f).await;
    let mut tx = f.db.begin().await.unwrap();
    let mut first = TrackingEvent {
        id: new_id(),
        tenant_id: f.company.tenant_id,
        organization_id: f.company.organization_id,
        shipment_id: shipment.id,
        sequence: 0,
        event_type: "manual".into(),
        status: ShipmentStatus::Draft,
        description: Some("已创建".into()),
        location: Some("仓库".into()),
        occurred_at: "2026-11-25T08:00:00Z".into(),
        recorded_by: f.actor,
        recorded_at: "2026-11-25T08:00:00Z".into(),
    };
    tx.append_tracking_event(&mut first).await.unwrap();
    let mut second = TrackingEvent {
        sequence: 0,
        event_type: "manual".into(),
        ..first.clone()
    };
    second.id = new_id();
    tx.append_tracking_event(&mut second).await.unwrap();
    assert_eq!((first.sequence, second.sequence), (1, 2));
    let (mut signoff, mut signoff_lines) = signoff(&f, &shipment, &shipment_lines[0]);
    tx.insert_delivery_signoff(&signoff, &signoff_lines)
        .await
        .unwrap();
    signoff
        .confirm(
            "2026-11-25T09:00:00Z".into(),
            &shipment_lines,
            &signoff_lines,
        )
        .unwrap();
    signoff_lines[0].version += 1;
    tx.update_delivery_signoff(&signoff, &signoff_lines, 1)
        .await
        .unwrap();
    assert!(tx
        .update_delivery_signoff(&signoff, &signoff_lines, 2)
        .await
        .is_err());
    let mut exception = DeliveryException {
        id: new_id(),
        tenant_id: f.company.tenant_id,
        organization_id: f.company.organization_id,
        shipment_id: shipment.id,
        signoff_line_id: Some(signoff_lines[0].id),
        exception_type: DeliveryExceptionType::Refusal,
        description: "客户拒收两米".into(),
        status: DeliveryExceptionStatus::Open,
        resolution_note: None,
        version: 1,
        created_by: f.actor,
        created_at: "2026-11-25T09:00:00Z".into(),
        resolved_by: None,
        resolved_at: None,
    };
    tx.insert_delivery_exception(&exception).await.unwrap();
    exception
        .resolve(
            "已登记待处理".into(),
            f.actor,
            "2026-11-25T10:00:00Z".into(),
        )
        .unwrap();
    tx.resolve_delivery_exception(&exception, 1).await.unwrap();
    let link = EvidenceLink {
        id: new_id(),
        tenant_id: f.company.tenant_id,
        organization_id: f.company.organization_id,
        shipment_id: shipment.id,
        signoff_id: Some(signoff.id),
        exception_id: None,
        attachment_id: f.attachment_id,
        created_by: f.actor,
        created_at: "2026-11-25T09:00:00Z".into(),
    };
    tx.insert_evidence_link(&link).await.unwrap();
    shipment
        .transition_to(ShipmentStatus::InTransit, "2026-11-25T08:30:00Z".into())
        .unwrap();
    tx.update_shipment(&shipment, 1).await.unwrap();
    shipment
        .transition_to(ShipmentStatus::Signed, "2026-11-25T09:00:00Z".into())
        .unwrap();
    tx.update_shipment(&shipment, 2).await.unwrap();
    shipment
        .transition_to(ShipmentStatus::Closed, "2026-11-25T10:00:00Z".into())
        .unwrap();
    tx.update_shipment(&shipment, 3).await.unwrap();
    tx.commit().await.unwrap();

    let state =
        f.db.get_shipment(f.company.tenant_id, f.company.organization_id, shipment.id)
            .await
            .unwrap()
            .unwrap();
    assert_eq!(state.shipment.status, ShipmentStatus::Closed);
    assert_eq!(state.tracking_events.len(), 2);
    assert_eq!(state.signoff.unwrap().0.status, SignoffStatus::Confirmed);
    assert_eq!(
        state.exceptions[0].status,
        DeliveryExceptionStatus::Resolved
    );
    assert_eq!(state.evidence_links, vec![link]);
    assert!(
        f.db.list_shipments(f.company.tenant_id, f.company.organization_id)
            .await
            .unwrap()
            .len()
            == 1
    );
    assert!(f
        .db
        .get_shipment(f.company.tenant_id, new_id(), shipment.id)
        .await
        .unwrap()
        .is_none());
    let source_after =
        f.db.list_sales_deliveries(f.company.tenant_id, None)
            .await
            .unwrap()
            .remove(0)
            .1
            .remove(0);
    assert_eq!(source_after, f.source_line);
    assert_eq!(
        f.db.list_finance_documents(f.company.tenant_id)
            .await
            .unwrap(),
        finance_before
    );
    assert_eq!(
        f.db.list_ledger_for_document(f.company.tenant_id, f.source_line.delivery_id)
            .await
            .unwrap(),
        ledger_before
    );
}

#[tokio::test]
async fn sqlite_rejects_unique_quantity_and_append_only_violations() {
    let f = fixture().await;
    let (mut shipment, shipment_lines) = create_shipment(&f).await;
    let duplicate = sqlx::query(
        "INSERT INTO shipments (id, tenant_id, organization_id, sales_delivery_id, warehouse_id, document_no, status, version, created_by, created_at, updated_at) VALUES (?, ?, ?, ?, ?, 'SH-DUP', 'draft', 1, ?, ?, ?)",
    )
    .bind(new_id())
    .bind(f.company.tenant_id)
    .bind(f.company.organization_id)
    .bind(shipment.sales_delivery_id)
    .bind(shipment.warehouse_id)
    .bind(f.actor)
    .bind("2026-11-25T08:00:00Z")
    .bind("2026-11-25T08:00:00Z")
    .execute(&f.pool)
    .await;
    assert!(duplicate.is_err(), "一个销售交付最多一个物流单");

    let (signoff, signoff_lines) = signoff(&f, &shipment, &shipment_lines[0]);
    let link = EvidenceLink {
        id: new_id(),
        tenant_id: f.company.tenant_id,
        organization_id: f.company.organization_id,
        shipment_id: shipment.id,
        signoff_id: Some(signoff.id),
        exception_id: None,
        attachment_id: f.attachment_id,
        created_by: f.actor,
        created_at: "2026-11-25T09:00:00Z".into(),
    };
    let mut tx = f.db.begin().await.unwrap();
    tx.insert_delivery_signoff(&signoff, &signoff_lines)
        .await
        .unwrap();
    tx.insert_evidence_link(&link).await.unwrap();
    tx.commit().await.unwrap();
    assert!(
        sqlx::query("UPDATE evidence_links SET attachment_id = attachment_id WHERE id = ?")
            .bind(link.id)
            .execute(&f.pool)
            .await
            .is_err()
    );
    assert!(sqlx::query("DELETE FROM evidence_links WHERE id = ?")
        .bind(link.id)
        .execute(&f.pool)
        .await
        .is_err());
    let bad_quantity = sqlx::query(
        "INSERT INTO signoff_lines (id, tenant_id, organization_id, signoff_id, shipment_line_id, signed_qty_e6, refused_qty_e6, unresolved_qty_e6, version) VALUES (?, ?, ?, ?, ?, 5, 2, 2, 1)",
    )
    .bind(new_id())
    .bind(f.company.tenant_id)
    .bind(f.company.organization_id)
    .bind(signoff.id)
    .bind(shipment_lines[0].id)
    .execute(&f.pool)
    .await;
    assert!(bad_quantity.is_err(), "数量必须精确等于 shipped_qty");

    sqlx::query("DELETE FROM signoff_lines WHERE signoff_id = ?")
        .bind(signoff.id)
        .execute(&f.pool)
        .await
        .unwrap();
    assert!(sqlx::query(
        "UPDATE delivery_signoffs SET status = 'confirmed', signed_at = '2026-11-25T09:00:00Z', version = 2 WHERE id = ?"
    )
    .bind(signoff.id)
    .execute(&f.pool)
    .await
    .is_err(), "确认必须覆盖全部物流行");

    let mut tx = f.db.begin().await.unwrap();
    let mut event = TrackingEvent {
        id: new_id(),
        tenant_id: f.company.tenant_id,
        organization_id: f.company.organization_id,
        shipment_id: shipment.id,
        sequence: 0,
        event_type: "manual".into(),
        status: ShipmentStatus::Draft,
        description: None,
        location: None,
        occurred_at: "now".into(),
        recorded_by: f.actor,
        recorded_at: "now".into(),
    };
    tx.append_tracking_event(&mut event).await.unwrap();
    tx.commit().await.unwrap();
    assert!(
        sqlx::query("UPDATE tracking_events SET description = 'tampered' WHERE id = ?")
            .bind(event.id)
            .execute(&f.pool)
            .await
            .is_err()
    );
    assert!(sqlx::query("DELETE FROM tracking_events WHERE id = ?")
        .bind(event.id)
        .execute(&f.pool)
        .await
        .is_err());
    assert!(
        sqlx::query("UPDATE shipment_lines SET shipped_qty_e6 = 1 WHERE id = ?")
            .bind(shipment_lines[0].id)
            .execute(&f.pool)
            .await
            .is_err()
    );

    shipment
        .transition_to(ShipmentStatus::InTransit, "t1".into())
        .unwrap();
    let mut tx = f.db.begin().await.unwrap();
    tx.update_shipment(&shipment, 1).await.unwrap();
    tx.commit().await.unwrap();
    assert!(
        sqlx::query("UPDATE shipments SET status = 'closed' WHERE id = ?")
            .bind(shipment.id)
            .execute(&f.pool)
            .await
            .is_err(),
        "非法状态迁移必须失败"
    );
}

#[tokio::test]
async fn confirmed_signoff_is_immutable_in_domain_and_sqlite() {
    let f = fixture().await;
    let (shipment, shipment_lines) = create_shipment(&f).await;
    let (mut signoff, mut lines) = signoff(&f, &shipment, &shipment_lines[0]);
    let mut tx = f.db.begin().await.unwrap();
    tx.insert_delivery_signoff(&signoff, &lines).await.unwrap();
    signoff
        .confirm("2026-11-25T09:00:00Z".into(), &shipment_lines, &lines)
        .unwrap();
    lines[0].version += 1;
    tx.update_delivery_signoff(&signoff, &lines, 1)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert!(
        sqlx::query("UPDATE delivery_signoffs SET note = 'changed' WHERE id = ?")
            .bind(signoff.id)
            .execute(&f.pool)
            .await
            .is_err()
    );
    assert!(sqlx::query(
        "UPDATE signoff_lines SET signed_qty_e6 = 7, refused_qty_e6 = 1 WHERE id = ?"
    )
    .bind(lines[0].id)
    .execute(&f.pool)
    .await
    .is_err());
    let mut changed = signoff.clone();
    changed.note = Some("changed".into());
    changed.version += 1;
    assert!(changed
        .confirm("later".into(), &shipment_lines, &lines)
        .is_err());
}

#[tokio::test]
async fn domain_rejects_negative_and_incomplete_signoff_quantities() {
    let f = fixture().await;
    let (shipment, lines) = create_shipment(&f).await;
    let (mut signoff, mut signed) = signoff(&f, &shipment, &lines[0]);
    signed[0].signed_qty = d("-1");
    assert!(signoff.confirm("now".into(), &lines, &signed).is_err());
    signed[0].signed_qty = d("6");
    signed[0].unresolved_qty = d("3");
    assert!(signoff.confirm("now".into(), &lines, &signed).is_err());
    signed[0].unresolved_qty = d("2");
    assert!(signoff.confirm("now".into(), &lines, &[]).is_err());
    let _: TenantId = f.company.tenant_id;
}
