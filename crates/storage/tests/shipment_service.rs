use cablepilot_core::domain::ids::{new_id, DocumentId};
use cablepilot_core::domain::master::Company;
use cablepilot_core::domain::partner::PartnerType;
use cablepilot_core::domain::shipment::{
    DeliveryExceptionStatus, DeliveryExceptionType, ShipmentStatus, SignoffStatus,
};
use cablepilot_core::repository::{Database, ShipmentState};
use cablepilot_core::services::shipment::{
    ConfirmSignoffCommand, CreateShipmentCommand, CreateSignoffCommand, LinkEvidenceCommand,
    NewSignoffLine, OpenExceptionCommand, RecordTrackingEventCommand, ResolveExceptionCommand,
    ShipmentService,
};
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
    db: Arc<SqliteDatabase>,
    pool: SqlitePool,
    company: Company,
    delivery_id: DocumentId,
    delivery_line_id: DocumentId,
    attachment_id: DocumentId,
    wrong_attachment_id: DocumentId,
    actor: uuid::Uuid,
}

async fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shipment-service.db");
    let db = Arc::new(SqliteDatabase::open(&path).await.unwrap());
    let setup = SetupService::new(db.clone());
    let company = setup.create_company("物流事务测试公司").await.unwrap();
    let warehouse = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
    let sku = setup
        .create_sku(company.tenant_id, "SHIP-SERVICE", "物流事务商品", false)
        .await
        .unwrap();
    let customer = PartnerService::new(db.clone())
        .create_partner(
            company.tenant_id,
            "SHIP-CUSTOMER",
            PartnerType::Customer,
            "物流事务客户",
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
    let delivery_line_id = new_id();
    let attachment_id = new_id();
    let wrong_attachment_id = new_id();
    let actor = new_id();
    let now = "2026-11-25T08:00:00Z";
    sqlx::query(
        "INSERT INTO sales_orders (id, tenant_id, organization_id, document_no, customer_id, warehouse_id, document_date, status, version, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, 'delivered', 1, ?, ?)",
    )
    .bind(order_id)
    .bind(company.tenant_id)
    .bind(company.organization_id)
    .bind("SO-SHIP-SERVICE")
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
    .bind("SD-SHIP-SERVICE")
    .bind(customer.id)
    .bind(warehouse.id)
    .bind(now)
    .bind("posted-shipment-service-delivery")
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO sales_delivery_lines (id, tenant_id, delivery_id, sales_order_id, sales_order_line_id, line_no, sku_id, warehouse_id, reel_id, lot_code, delivered_qty_e6, loss_qty_e6, unit_cost_e6, cost_amount_e6, unit_price_e6, sales_amount_e6, quality_status, source_ledger_line_no, returned_qty_e6, returned_cost_e6, returned_credit_e6) VALUES (?, ?, ?, ?, ?, 1, ?, ?, NULL, 'LOT-SHIP', ?, 0, 0, 0, 18000000, 180000000, 'released', 1, 0, 0, 0)",
    )
    .bind(delivery_line_id)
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
        "INSERT INTO finance_documents (id, tenant_id, organization_id, document_no, direction, partner_id, source_document_type, source_document_id, amount_e6, settled_amount_e6, status, due_date, version, created_at) VALUES (?, ?, ?, ?, 'receivable', ?, 'sales_delivery', ?, ?, 0, 'open', '2026-12-25', 1, ?)",
    )
    .bind(new_id())
    .bind(company.tenant_id)
    .bind(company.organization_id)
    .bind("AR-SHIP-SERVICE")
    .bind(customer.id)
    .bind(delivery_id)
    .bind(180_000_000_i64)
    .bind(now)
    .execute(&pool)
    .await
    .unwrap();
    for (id, source_type, source_id, name, hash) in [
        (
            attachment_id,
            "sales_delivery",
            delivery_id,
            "proof.pdf",
            "a".repeat(64),
        ),
        (
            wrong_attachment_id,
            "sales_order",
            order_id,
            "order.pdf",
            "b".repeat(64),
        ),
    ] {
        sqlx::query(
            "INSERT INTO attachments (id, tenant_id, organization_id, source_type, source_id, original_name, object_key, sha256, size_bytes, mime_type, acl_visibility, acl_read_permission, created_by, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, 10, 'application/pdf', 'organization', 'sales.order.manage', ?, ?)",
        )
        .bind(id)
        .bind(company.tenant_id)
        .bind(company.organization_id)
        .bind(source_type)
        .bind(source_id)
        .bind(name)
        .bind(format!("objects/{}", &hash[..32]))
        .bind(hash)
        .bind(actor)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
    }
    Fixture {
        db,
        pool,
        company,
        delivery_id,
        delivery_line_id,
        attachment_id,
        wrong_attachment_id,
        actor,
    }
}

fn service(f: &Fixture) -> ShipmentService {
    ShipmentService::new(f.db.clone())
}

fn create_command(f: &Fixture) -> CreateShipmentCommand {
    CreateShipmentCommand {
        tenant_id: f.company.tenant_id,
        organization_id: f.company.organization_id,
        sales_delivery_id: f.delivery_id,
        document_no: "SH-SERVICE-1".into(),
        carrier: Some("承运商".into()),
        tracking_no: Some("TRACK-1".into()),
        actor_user_id: f.actor,
        idempotency_key: "create-shipment".into(),
    }
}

fn tracking_command(
    f: &Fixture,
    state: &ShipmentState,
    status: ShipmentStatus,
    key: &str,
) -> RecordTrackingEventCommand {
    RecordTrackingEventCommand {
        tenant_id: f.company.tenant_id,
        organization_id: f.company.organization_id,
        shipment_id: state.shipment.id,
        expected_version: state.shipment.version,
        event_type: "manual".into(),
        description: Some("物流状态更新".into()),
        location: Some("仓库".into()),
        occurred_at: "2026-11-25T09:00:00Z".into(),
        new_status: Some(status),
        actor_user_id: f.actor,
        idempotency_key: key.into(),
    }
}

fn signoff_command(f: &Fixture, state: &ShipmentState) -> CreateSignoffCommand {
    CreateSignoffCommand {
        tenant_id: f.company.tenant_id,
        organization_id: f.company.organization_id,
        shipment_id: state.shipment.id,
        receiver_name: "仓库签收人".into(),
        note: Some("部分拒收".into()),
        lines: vec![NewSignoffLine {
            shipment_line_id: state.lines[0].id,
            signed_qty: d("6"),
            refused_qty: d("2"),
            unresolved_qty: d("2"),
        }],
        actor_user_id: f.actor,
        idempotency_key: "create-signoff".into(),
    }
}

fn confirm_command(f: &Fixture, state: &ShipmentState) -> ConfirmSignoffCommand {
    ConfirmSignoffCommand {
        tenant_id: f.company.tenant_id,
        organization_id: f.company.organization_id,
        shipment_id: state.shipment.id,
        expected_version: state.shipment.version,
        signed_at: "2026-11-25T10:00:00Z".into(),
        actor_user_id: f.actor,
        idempotency_key: "confirm-signoff".into(),
    }
}

#[tokio::test]
async fn exception_before_signoff_can_be_confirmed_evidenced_and_closed_atomically() {
    let f = fixture().await;
    let deliveries_before =
        f.db.list_sales_deliveries(f.company.tenant_id, None)
            .await
            .unwrap();
    let finance_before =
        f.db.list_finance_documents(f.company.tenant_id)
            .await
            .unwrap();
    assert_eq!(deliveries_before[0].1[0].id, f.delivery_line_id);
    assert_eq!(finance_before.len(), 1);
    let service = service(&f);

    let created = service
        .create_from_delivery(create_command(&f))
        .await
        .unwrap();
    assert_eq!(created.shipment.status, ShipmentStatus::Draft);
    assert_eq!(created.tracking_events.len(), 1);
    assert_eq!(
        service
            .create_from_delivery(create_command(&f))
            .await
            .unwrap(),
        created
    );
    let mut conflicting = create_command(&f);
    conflicting.document_no = "SH-SERVICE-OTHER".into();
    assert!(service.create_from_delivery(conflicting).await.is_err());
    let mut duplicate = create_command(&f);
    duplicate.idempotency_key = "create-shipment-again".into();
    assert!(service.create_from_delivery(duplicate).await.is_err());

    let transit_event = service
        .record_tracking_event(tracking_command(
            &f,
            &created,
            ShipmentStatus::InTransit,
            "to-transit",
        ))
        .await
        .unwrap();
    assert_eq!(transit_event.sequence, 2);
    let transit = service
        .get(
            f.company.tenant_id,
            f.company.organization_id,
            created.shipment.id,
        )
        .await
        .unwrap();
    let exception = service
        .open_exception(OpenExceptionCommand {
            tenant_id: f.company.tenant_id,
            organization_id: f.company.organization_id,
            shipment_id: transit.shipment.id,
            signoff_line_id: None,
            exception_type: DeliveryExceptionType::Refusal,
            description: "运输途中客户拒收".into(),
            actor_user_id: f.actor,
            idempotency_key: "open-exception".into(),
        })
        .await
        .unwrap();
    let exception_state = service
        .get(
            f.company.tenant_id,
            f.company.organization_id,
            transit.shipment.id,
        )
        .await
        .unwrap();
    assert_eq!(exception_state.shipment.status, ShipmentStatus::Exception);
    assert_eq!(exception_state.shipment.version, 3);
    assert_eq!(exception_state.tracking_events.len(), 3);

    let invalid_signoff = signoff_command(&f, &exception_state);
    let mut invalid_lines = invalid_signoff.lines.clone();
    invalid_lines[0].signed_qty = d("5");
    let mut invalid_command = invalid_signoff.clone();
    invalid_command.lines = invalid_lines;
    invalid_command.idempotency_key = "invalid-signoff".into();
    assert!(service.create_signoff(invalid_command).await.is_err());
    let (signoff, signoff_lines) = service
        .create_signoff(signoff_command(&f, &exception_state))
        .await
        .unwrap();
    let signoff_line_id = signoff_lines[0].id;
    service
        .open_exception(OpenExceptionCommand {
            tenant_id: f.company.tenant_id,
            organization_id: f.company.organization_id,
            shipment_id: transit.shipment.id,
            signoff_line_id: Some(signoff_line_id),
            exception_type: DeliveryExceptionType::Refusal,
            description: "两米拒收".into(),
            actor_user_id: f.actor,
            idempotency_key: "line-exception".into(),
        })
        .await
        .unwrap();
    let confirmed = service
        .confirm_signoff(confirm_command(&f, &exception_state))
        .await
        .unwrap();
    assert_eq!(confirmed.shipment.status, ShipmentStatus::Exception);
    assert_eq!(confirmed.shipment.version, 3);
    assert_eq!(
        confirmed.signoff.as_ref().unwrap().0.status,
        SignoffStatus::Confirmed
    );
    assert_eq!(confirmed.tracking_events.len(), 5);
    assert_eq!(signoff.id, confirmed.signoff.as_ref().unwrap().0.id);

    let mut stale = confirm_command(&f, &exception_state);
    stale.idempotency_key = "stale-confirm".into();
    stale.expected_version = 2;
    assert!(service.confirm_signoff(stale).await.is_err());
    for item in &confirmed.exceptions {
        service
            .resolve_exception(ResolveExceptionCommand {
                tenant_id: f.company.tenant_id,
                organization_id: f.company.organization_id,
                shipment_id: confirmed.shipment.id,
                exception_id: item.id,
                expected_version: item.version,
                resolution_note: "已协商处理".into(),
                actor_user_id: f.actor,
                idempotency_key: format!("resolve-{}", item.id),
            })
            .await
            .unwrap();
    }

    let close_command = tracking_command(
        &f,
        &confirmed,
        ShipmentStatus::Closed,
        "close-without-evidence",
    );
    assert!(service
        .record_tracking_event(close_command.clone())
        .await
        .is_err());
    service
        .link_evidence(LinkEvidenceCommand {
            tenant_id: f.company.tenant_id,
            organization_id: f.company.organization_id,
            shipment_id: confirmed.shipment.id,
            attachment_id: f.wrong_attachment_id,
            signoff_id: None,
            exception_id: Some(exception.id),
            actor_user_id: f.actor,
            idempotency_key: "wrong-evidence".into(),
        })
        .await
        .unwrap_err();
    for item in &confirmed.exceptions {
        service
            .link_evidence(LinkEvidenceCommand {
                tenant_id: f.company.tenant_id,
                organization_id: f.company.organization_id,
                shipment_id: confirmed.shipment.id,
                attachment_id: f.attachment_id,
                signoff_id: None,
                exception_id: Some(item.id),
                actor_user_id: f.actor,
                idempotency_key: format!("evidence-{}", item.id),
            })
            .await
            .unwrap();
    }
    service.record_tracking_event(close_command).await.unwrap();
    let closed = service
        .get(
            f.company.tenant_id,
            f.company.organization_id,
            created.shipment.id,
        )
        .await
        .unwrap();
    assert_eq!(closed.shipment.status, ShipmentStatus::Closed);
    assert_eq!(closed.shipment.version, 4);
    assert_eq!(closed.evidence_links.len(), 2);
    assert!(closed
        .exceptions
        .iter()
        .all(|item| item.status == DeliveryExceptionStatus::Resolved));
    assert!(service
        .record_tracking_event(tracking_command(
            &f,
            &closed,
            ShipmentStatus::Closed,
            "closed-event",
        ))
        .await
        .is_err());
    assert!(service
        .link_evidence(LinkEvidenceCommand {
            tenant_id: f.company.tenant_id,
            organization_id: f.company.organization_id,
            shipment_id: closed.shipment.id,
            attachment_id: f.attachment_id,
            signoff_id: Some(signoff.id),
            exception_id: None,
            actor_user_id: f.actor,
            idempotency_key: "closed-evidence".into(),
        })
        .await
        .is_err());

    assert_eq!(
        f.db.list_sales_deliveries(f.company.tenant_id, None)
            .await
            .unwrap(),
        deliveries_before
    );
    assert_eq!(
        f.db.list_finance_documents(f.company.tenant_id)
            .await
            .unwrap(),
        finance_before
    );
    assert!(f
        .db
        .list_ledger_for_document(f.company.tenant_id, f.delivery_id)
        .await
        .unwrap()
        .is_empty());
    let audit_rows: (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM audit_events WHERE action LIKE 'shipment.%'")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    let outbox_rows: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM outbox_events")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    let audit_actions: Vec<String> = sqlx::query_scalar(
        "SELECT action FROM audit_events WHERE action LIKE 'shipment.%' ORDER BY rowid",
    )
    .fetch_all(&f.pool)
    .await
    .unwrap();
    let outbox_events: Vec<String> =
        sqlx::query_scalar("SELECT event_type FROM outbox_events ORDER BY rowid")
            .fetch_all(&f.pool)
            .await
            .unwrap();
    assert!(audit_rows.0 >= 10);
    assert_eq!(
        audit_rows.0, outbox_rows.0,
        "audit={audit_actions:?}, outbox={outbox_events:?}"
    );
}
