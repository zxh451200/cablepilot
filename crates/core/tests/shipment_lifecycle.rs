//! SQLite 物流服务回归：签收、异常、证据与状态机副作用隔离。

use cablepilot_core::domain::attachment::{
    Attachment, AttachmentObjectKey, AttachmentSourceType, AttachmentVisibility,
};
use cablepilot_core::domain::ids::{new_id, DocumentId, UserId};
use cablepilot_core::domain::inventory::{
    BalanceKey, LedgerEntry, MovementKind, SourceDocumentType, SourceRef,
};
use cablepilot_core::domain::master::Company;
use cablepilot_core::domain::partner::PartnerType;
use cablepilot_core::domain::purchase::{FinanceDirection, FinanceDocument, FinanceStatus};
use cablepilot_core::domain::quantity::{Meters, Money};
use cablepilot_core::domain::sales::{
    SalesDelivery, SalesDeliveryLine, SalesOrder, SalesOrderLine, SalesOrderStatus,
};
use cablepilot_core::domain::shipment::{
    DeliveryExceptionStatus, DeliveryExceptionType, ShipmentStatus, SignoffStatus,
};
use cablepilot_core::repository::{Database, ShipmentState};
use cablepilot_core::services::shipment::{
    ConfirmSignoffCommand, CreateShipmentCommand, CreateSignoffCommand, LinkEvidenceCommand,
    NewSignoffLine, OpenExceptionCommand, RecordTrackingEventCommand, ResolveExceptionCommand,
    ShipmentService,
};
use cablepilot_core::AppError;
use cablepilot_storage::SqliteDatabase;
use rust_decimal::Decimal;
use std::str::FromStr;
use std::sync::Arc;
use time::OffsetDateTime;

fn d(value: &str) -> Decimal {
    Decimal::from_str(value).unwrap()
}

struct Fixture {
    db: Arc<SqliteDatabase>,
    company: Company,
    delivery: SalesDelivery,
    evidence_attachment: DocumentId,
    wrong_source_attachment: DocumentId,
    actor: UserId,
}

#[derive(Debug, PartialEq, Eq)]
struct SideEffects {
    ledger: Vec<LedgerEntry>,
    finance: Vec<FinanceDocument>,
    deliveries: Vec<(SalesDelivery, Vec<SalesDeliveryLine>)>,
}

async fn fixture() -> Fixture {
    let path = std::env::temp_dir().join(format!(
        "cablepilot-shipment-service-{}.db",
        new_id().simple()
    ));
    let db = Arc::new(SqliteDatabase::open(&path).await.unwrap());
    let setup = cablepilot_core::services::SetupService::new(db.clone());
    let company = setup.create_company("物流服务测试公司").await.unwrap();
    let warehouse = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
    let sku = setup
        .create_sku(company.tenant_id, "SHIP-SKU", "物流服务商品", false)
        .await
        .unwrap();
    let customer = cablepilot_core::services::PartnerService::new(db.clone())
        .create_partner(
            company.tenant_id,
            "SHIP-CUSTOMER",
            PartnerType::Customer,
            "物流服务客户",
            "物流客户",
            None,
            None,
            None,
            0,
            d("0"),
        )
        .await
        .unwrap();
    let actor = new_id();
    let now = OffsetDateTime::now_utc();
    let now_text = now
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    let order = SalesOrder {
        id: new_id(),
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        document_no: "SO-SHIP-SERVICE".into(),
        customer_id: customer.id,
        warehouse_id: warehouse.id,
        owner_user_id: None,
        team_id: None,
        document_date: "2026-11-25".into(),
        status: SalesOrderStatus::Delivered,
        approval_status: cablepilot_core::domain::sales::ApprovalStatus::Approved,
        note: None,
        version: 1,
    };
    let order_lines = vec![
        SalesOrderLine {
            id: new_id(),
            tenant_id: company.tenant_id,
            sales_order_id: order.id,
            line_no: 1,
            sku_id: sku.id,
            sku_code_snapshot: sku.code.clone(),
            name_snapshot: sku.name.clone(),
            base_unit_code: sku.base_unit_code.clone(),
            ordered_qty: Meters::positive(d("10"), "ordered_qty").unwrap(),
            unit_price: Money::rounded(d("18")),
            delivered_qty: Meters::positive(d("10"), "delivered_qty").unwrap(),
        },
        SalesOrderLine {
            id: new_id(),
            tenant_id: company.tenant_id,
            sales_order_id: order.id,
            line_no: 2,
            sku_id: sku.id,
            sku_code_snapshot: sku.code.clone(),
            name_snapshot: sku.name.clone(),
            base_unit_code: sku.base_unit_code.clone(),
            ordered_qty: Meters::positive(d("5"), "ordered_qty").unwrap(),
            unit_price: Money::rounded(d("18")),
            delivered_qty: Meters::positive(d("5"), "delivered_qty").unwrap(),
        },
    ];
    let delivery = SalesDelivery {
        id: new_id(),
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        sales_order_id: order.id,
        document_no: "SD-SHIP-SERVICE".into(),
        customer_id: customer.id,
        warehouse_id: warehouse.id,
        delivered_at: now_text.clone(),
        idempotency_key: "posted-ship-service-delivery".into(),
        version: 1,
    };
    let source_lines = vec![
        SalesDeliveryLine {
            id: new_id(),
            tenant_id: company.tenant_id,
            delivery_id: delivery.id,
            sales_order_id: order.id,
            sales_order_line_id: order_lines[0].id,
            line_no: 1,
            sku_id: sku.id,
            warehouse_id: warehouse.id,
            reel_id: None,
            lot_code: Some("LOT-SHIP".into()),
            delivered_qty: Meters::positive(d("10"), "delivered_qty").unwrap(),
            loss_qty: Meters::ZERO,
            unit_cost: Money::ZERO,
            cost_amount: Money::ZERO,
            unit_price: Money::rounded(d("18")),
            sales_amount: Money::rounded(d("180")),
            quality_status: "released".into(),
            source_ledger_line_no: 1,
            receivable_document_id: None,
            returned_qty: Meters::ZERO,
            returned_cost: Money::ZERO,
            returned_credit: Money::ZERO,
        },
        SalesDeliveryLine {
            id: new_id(),
            tenant_id: company.tenant_id,
            delivery_id: delivery.id,
            sales_order_id: order.id,
            sales_order_line_id: order_lines[1].id,
            line_no: 2,
            sku_id: sku.id,
            warehouse_id: warehouse.id,
            reel_id: None,
            lot_code: Some("LOT-SHIP".into()),
            delivered_qty: Meters::positive(d("5"), "delivered_qty").unwrap(),
            loss_qty: Meters::ZERO,
            unit_cost: Money::ZERO,
            cost_amount: Money::ZERO,
            unit_price: Money::rounded(d("18")),
            sales_amount: Money::rounded(d("90")),
            quality_status: "released".into(),
            source_ledger_line_no: 2,
            receivable_document_id: None,
            returned_qty: Meters::ZERO,
            returned_cost: Money::ZERO,
            returned_credit: Money::ZERO,
        },
    ];
    let receivable = FinanceDocument {
        id: new_id(),
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        document_no: "AR-SHIP-SERVICE".into(),
        direction: FinanceDirection::Receivable,
        partner_id: Some(customer.id),
        source_document_type: "sales_delivery".into(),
        source_document_id: delivery.id,
        amount: Money::rounded(d("270")),
        settled_amount: Money::ZERO,
        status: FinanceStatus::Open,
        due_date: Some("2026-12-25".into()),
        version: 1,
    };
    let ledger = LedgerEntry {
        id: new_id(),
        key: BalanceKey {
            tenant_id: company.tenant_id,
            organization_id: company.organization_id,
            warehouse_id: warehouse.id,
            location_id: None,
            sku_id: sku.id,
            reel_id: None,
            lot_code: Some("LOT-SHIP".into()),
            quality_status: "released".into(),
        },
        source: SourceRef {
            doc_type: SourceDocumentType::SalesIssue,
            doc_id: delivery.id,
        },
        line_no: 1,
        kind: MovementKind::QuantityIssue,
        quantity_delta: d("-10"),
        base_unit_code: sku.base_unit_code.clone(),
        cost_delta: Money::ZERO,
        blocked_delta: Decimal::ZERO,
        correlation_id: new_id(),
        effective_at: now,
    };
    let evidence_attachment = Attachment::new(
        company.tenant_id,
        company.organization_id,
        AttachmentSourceType::SalesDelivery,
        delivery.id,
        cablepilot_core::domain::attachment::validate_attachment_file(
            "proof.txt",
            "text/plain",
            b"proof",
        )
        .unwrap(),
        AttachmentObjectKey::from_stored(&format!("objects/{}", "a".repeat(32))).unwrap(),
        AttachmentVisibility::Organization,
        actor,
        now,
    );
    let wrong_source_attachment = Attachment::new(
        company.tenant_id,
        company.organization_id,
        AttachmentSourceType::SalesOrder,
        order.id,
        cablepilot_core::domain::attachment::validate_attachment_file(
            "order.txt",
            "text/plain",
            b"order",
        )
        .unwrap(),
        AttachmentObjectKey::from_stored(&format!("objects/{}", "b".repeat(32))).unwrap(),
        AttachmentVisibility::Organization,
        actor,
        now,
    );
    let evidence_attachment_id = evidence_attachment.id;
    let wrong_source_attachment_id = wrong_source_attachment.id;
    let mut tx = db.begin().await.unwrap();
    tx.insert_sales_order(&order, &order_lines).await.unwrap();
    tx.insert_sales_delivery(&delivery, &source_lines)
        .await
        .unwrap();
    tx.insert_finance_document(&receivable).await.unwrap();
    tx.append_ledger(&ledger).await.unwrap();
    tx.insert_attachment(&evidence_attachment).await.unwrap();
    tx.insert_attachment(&wrong_source_attachment)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    Fixture {
        db,
        company,
        delivery,
        evidence_attachment: evidence_attachment_id,
        wrong_source_attachment: wrong_source_attachment_id,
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
        sales_delivery_id: f.delivery.id,
        document_no: "SH-SERVICE-1".into(),
        carrier: Some("测试承运商".into()),
        tracking_no: Some("TRACK-SERVICE-1".into()),
        actor_user_id: f.actor,
        idempotency_key: "create-shipment-1".into(),
    }
}

fn tracking_command(
    f: &Fixture,
    state: &ShipmentState,
    new_status: ShipmentStatus,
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
        new_status: Some(new_status),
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
        note: Some("部分签收".into()),
        lines: vec![
            NewSignoffLine {
                shipment_line_id: state.lines[0].id,
                signed_qty: d("6"),
                refused_qty: d("2"),
                unresolved_qty: d("2"),
            },
            NewSignoffLine {
                shipment_line_id: state.lines[1].id,
                signed_qty: d("5"),
                refused_qty: Decimal::ZERO,
                unresolved_qty: Decimal::ZERO,
            },
        ],
        actor_user_id: f.actor,
        idempotency_key: "create-signoff-1".into(),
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
        idempotency_key: "confirm-signoff-1".into(),
    }
}

fn exception_command(
    f: &Fixture,
    state: &ShipmentState,
    exception_type: DeliveryExceptionType,
    signoff_line_id: Option<DocumentId>,
    key: &str,
) -> OpenExceptionCommand {
    OpenExceptionCommand {
        tenant_id: f.company.tenant_id,
        organization_id: f.company.organization_id,
        shipment_id: state.shipment.id,
        signoff_line_id,
        exception_type,
        description: format!("{} 异常", exception_type.as_code()),
        actor_user_id: f.actor,
        idempotency_key: key.into(),
    }
}

fn evidence_command(
    f: &Fixture,
    state: &ShipmentState,
    exception_id: DocumentId,
    key: &str,
) -> LinkEvidenceCommand {
    LinkEvidenceCommand {
        tenant_id: f.company.tenant_id,
        organization_id: f.company.organization_id,
        shipment_id: state.shipment.id,
        attachment_id: f.evidence_attachment,
        signoff_id: None,
        exception_id: Some(exception_id),
        actor_user_id: f.actor,
        idempotency_key: key.into(),
    }
}

async fn side_effects(f: &Fixture) -> SideEffects {
    SideEffects {
        ledger: f
            .db
            .list_ledger_for_document(f.company.tenant_id, f.delivery.id)
            .await
            .unwrap(),
        finance: f
            .db
            .list_finance_documents(f.company.tenant_id)
            .await
            .unwrap(),
        deliveries: f
            .db
            .list_sales_deliveries(f.company.tenant_id, None)
            .await
            .unwrap(),
    }
}

async fn in_transit(f: &Fixture) -> ShipmentState {
    let created = service(f)
        .create_from_delivery(create_command(f))
        .await
        .unwrap();
    service(f)
        .record_tracking_event(tracking_command(
            f,
            &created,
            ShipmentStatus::InTransit,
            "to-transit",
        ))
        .await
        .unwrap();
    service(f)
        .get(
            f.company.tenant_id,
            f.company.organization_id,
            created.shipment.id,
        )
        .await
        .unwrap()
}

async fn signed(f: &Fixture) -> ShipmentState {
    let transit = in_transit(f).await;
    let service = service(f);
    service
        .create_signoff(signoff_command(f, &transit))
        .await
        .unwrap();
    service
        .confirm_signoff(confirm_command(f, &transit))
        .await
        .unwrap()
}

fn assert_conflict<T>(result: Result<T, AppError>) {
    assert!(matches!(result, Err(AppError::Conflict(_))));
}

#[tokio::test]
async fn partial_signoff_exceptions_evidence_and_close_have_no_sales_side_effects() {
    let f = fixture().await;
    let before = side_effects(&f).await;
    assert_eq!(before.ledger.len(), 1);
    assert_eq!(before.finance.len(), 1);
    let service = service(&f);
    let create = create_command(&f);
    let created = service.create_from_delivery(create.clone()).await.unwrap();
    assert_eq!(created.shipment.status, ShipmentStatus::Draft);
    assert_eq!(created.lines.len(), 2);
    assert!(created.lines.iter().all(|line| line.unit_code == "pcs"));
    assert_eq!(created.tracking_events.len(), 1);
    assert_eq!(created.tracking_events[0].sequence, 1);
    assert_eq!(service.create_from_delivery(create).await.unwrap(), created);
    let mut conflict = create_command(&f);
    conflict.document_no = "SH-OTHER".into();
    assert_conflict(service.create_from_delivery(conflict).await);
    let mut duplicate = create_command(&f);
    duplicate.idempotency_key = "different-key".into();
    assert_conflict(service.create_from_delivery(duplicate).await);
    let mut wrong_org = create_command(&f);
    wrong_org.organization_id = new_id();
    wrong_org.idempotency_key = "wrong-org".into();
    assert!(service.create_from_delivery(wrong_org).await.is_err());
    assert_eq!(
        service
            .list(f.company.tenant_id, f.company.organization_id)
            .await
            .unwrap(),
        vec![created.clone()]
    );

    let tracking = tracking_command(&f, &created, ShipmentStatus::InTransit, "to-transit");
    let event = service
        .record_tracking_event(tracking.clone())
        .await
        .unwrap();
    assert_eq!(event.status, ShipmentStatus::InTransit);
    assert_eq!(
        service.record_tracking_event(tracking).await.unwrap(),
        event
    );
    let mut tracking_conflict =
        tracking_command(&f, &created, ShipmentStatus::InTransit, "to-transit");
    tracking_conflict.description = Some("不同参数".into());
    assert_conflict(service.record_tracking_event(tracking_conflict).await);
    let transit = service
        .get(
            f.company.tenant_id,
            f.company.organization_id,
            created.shipment.id,
        )
        .await
        .unwrap();

    let signoff_cmd = signoff_command(&f, &transit);
    let signoff = service.create_signoff(signoff_cmd.clone()).await.unwrap();
    assert_eq!(signoff.0.status, SignoffStatus::Draft);
    assert_eq!(service.create_signoff(signoff_cmd).await.unwrap(), signoff);
    let mut signoff_conflict = signoff_command(&f, &transit);
    signoff_conflict.receiver_name = "另一个签收人".into();
    assert_conflict(service.create_signoff(signoff_conflict).await);
    let confirm_cmd = confirm_command(&f, &transit);
    let signed = service.confirm_signoff(confirm_cmd.clone()).await.unwrap();
    assert_eq!(signed.shipment.status, ShipmentStatus::Signed);
    assert_eq!(signed.signoff.as_ref().unwrap().0.version, 2);
    for (old, new) in signoff
        .1
        .iter()
        .zip(signed.signoff.as_ref().unwrap().1.iter())
    {
        assert_eq!(old.id, new.id);
        assert_eq!(new.version, 2);
    }
    assert_eq!(service.confirm_signoff(confirm_cmd).await.unwrap(), signed);
    let mut confirm_conflict = confirm_command(&f, &transit);
    confirm_conflict.signed_at = "2026-11-25T11:00:00Z".into();
    assert_conflict(service.confirm_signoff(confirm_conflict).await);

    let signoff_line_id = signed.signoff.as_ref().unwrap().1[0].id;
    let mut exceptions = Vec::new();
    for (kind, line_id, key) in [
        (
            DeliveryExceptionType::Refusal,
            Some(signoff_line_id),
            "refusal",
        ),
        (
            DeliveryExceptionType::Shortage,
            Some(signoff_line_id),
            "shortage",
        ),
        (DeliveryExceptionType::Damage, None, "damage"),
    ] {
        let cmd = exception_command(&f, &signed, kind, line_id, key);
        let exception = service.open_exception(cmd.clone()).await.unwrap();
        assert_eq!(exception.status, DeliveryExceptionStatus::Open);
        assert_eq!(service.open_exception(cmd).await.unwrap(), exception);
        let mut changed = exception_command(&f, &signed, kind, line_id, key);
        changed.description = "不同异常描述".into();
        assert_conflict(service.open_exception(changed).await);
        exceptions.push(exception);
    }
    let signoff_evidence = service
        .link_evidence(LinkEvidenceCommand {
            tenant_id: f.company.tenant_id,
            organization_id: f.company.organization_id,
            shipment_id: signed.shipment.id,
            attachment_id: f.evidence_attachment,
            signoff_id: Some(signed.signoff.as_ref().unwrap().0.id),
            exception_id: None,
            actor_user_id: f.actor,
            idempotency_key: "signoff-evidence".into(),
        })
        .await
        .unwrap();
    assert_eq!(
        signoff_evidence.signoff_id,
        Some(signed.signoff.as_ref().unwrap().0.id)
    );
    let mut evidence_links = vec![signoff_evidence];
    for exception in &exceptions {
        let evidence_key = format!("evidence-{}", exception.id);
        let cmd = evidence_command(&f, &signed, exception.id, &evidence_key);
        let link = service.link_evidence(cmd.clone()).await.unwrap();
        assert_eq!(service.link_evidence(cmd).await.unwrap(), link);
        let mut changed = evidence_command(&f, &signed, exception.id, &evidence_key);
        changed.attachment_id = f.wrong_source_attachment;
        assert!(service.link_evidence(changed).await.is_err());
        evidence_links.push(link);
    }
    for exception in &mut exceptions {
        let cmd = ResolveExceptionCommand {
            tenant_id: f.company.tenant_id,
            organization_id: f.company.organization_id,
            shipment_id: signed.shipment.id,
            exception_id: exception.id,
            expected_version: exception.version,
            resolution_note: "已登记处理".into(),
            actor_user_id: f.actor,
            idempotency_key: format!("resolve-{}", exception.id),
        };
        let resolved = service.resolve_exception(cmd.clone()).await.unwrap();
        assert_eq!(resolved.status, DeliveryExceptionStatus::Resolved);
        assert_eq!(service.resolve_exception(cmd).await.unwrap(), resolved);
        let mut changed = ResolveExceptionCommand {
            tenant_id: f.company.tenant_id,
            organization_id: f.company.organization_id,
            shipment_id: signed.shipment.id,
            exception_id: exception.id,
            expected_version: exception.version,
            resolution_note: "不同处理说明".into(),
            actor_user_id: f.actor,
            idempotency_key: format!("resolve-{}", exception.id),
        };
        changed.resolution_note = "不同处理说明".into();
        assert_conflict(service.resolve_exception(changed).await);
        *exception = resolved;
    }
    let close_cmd = tracking_command(&f, &signed, ShipmentStatus::Closed, "close");
    let close_event = service
        .record_tracking_event(close_cmd.clone())
        .await
        .unwrap();
    assert_eq!(close_event.status, ShipmentStatus::Closed);
    assert_eq!(
        service.record_tracking_event(close_cmd).await.unwrap(),
        close_event
    );
    let final_state = service
        .get(
            f.company.tenant_id,
            f.company.organization_id,
            signed.shipment.id,
        )
        .await
        .unwrap();
    assert_eq!(final_state.shipment.status, ShipmentStatus::Closed);
    assert!(final_state
        .exceptions
        .iter()
        .all(|exception| { exception.status == DeliveryExceptionStatus::Resolved }));
    assert_eq!(final_state.evidence_links.len(), evidence_links.len());
    let mut terminal = tracking_command(&f, &final_state, ShipmentStatus::InTransit, "illegal");
    terminal.expected_version = final_state.shipment.version;
    assert!(service.record_tracking_event(terminal).await.is_err());
    assert_eq!(
        service
            .get(
                f.company.tenant_id,
                f.company.organization_id,
                final_state.shipment.id
            )
            .await
            .unwrap(),
        final_state
    );
    assert!(service
        .get(f.company.tenant_id, new_id(), final_state.shipment.id)
        .await
        .is_err());
    assert_eq!(side_effects(&f).await, before);

    for action in [
        "shipment.created",
        "shipment.tracking_recorded",
        "shipment.signoff_created",
        "shipment.signoff_confirmed",
        "shipment.exception_opened",
        "shipment.exception_resolved",
        "shipment.evidence_linked",
    ] {
        assert!(!f
            .db
            .list_outbox_events(f.company.tenant_id, action)
            .await
            .unwrap()
            .is_empty());
    }
    assert_eq!(
        f.db.list_audit_events(f.company.tenant_id, "shipment", final_state.shipment.id)
            .await
            .unwrap()
            .len(),
        15
    );
}

#[tokio::test]
async fn close_rejects_missing_line_exceptions_and_missing_type_evidence() {
    let f = fixture().await;
    let before = side_effects(&f).await;
    let signed = signed(&f).await;
    let service = service(&f);
    let no_exceptions = tracking_command(&f, &signed, ShipmentStatus::Closed, "close-1");
    assert!(service.record_tracking_event(no_exceptions).await.is_err());
    assert_eq!(
        service
            .get(
                f.company.tenant_id,
                f.company.organization_id,
                signed.shipment.id
            )
            .await
            .unwrap(),
        signed
    );
    let signoff_line_id = signed.signoff.as_ref().unwrap().1[0].id;
    let mut exceptions = Vec::new();
    for (kind, line, key) in [
        (
            DeliveryExceptionType::Refusal,
            Some(signoff_line_id),
            "refusal",
        ),
        (
            DeliveryExceptionType::Shortage,
            Some(signoff_line_id),
            "shortage",
        ),
        (DeliveryExceptionType::Damage, None, "damage"),
    ] {
        let exception = service
            .open_exception(exception_command(&f, &signed, kind, line, key))
            .await
            .unwrap();
        service
            .resolve_exception(ResolveExceptionCommand {
                tenant_id: f.company.tenant_id,
                organization_id: f.company.organization_id,
                shipment_id: signed.shipment.id,
                exception_id: exception.id,
                expected_version: 1,
                resolution_note: "已解决".into(),
                actor_user_id: f.actor,
                idempotency_key: format!("resolve-{}", exception.id),
            })
            .await
            .unwrap();
        exceptions.push(exception);
    }
    let close = |key: &str| tracking_command(&f, &signed, ShipmentStatus::Closed, key);
    assert!(service
        .record_tracking_event(close("close-2"))
        .await
        .is_err());
    for (index, exception) in exceptions.iter().enumerate() {
        let mut wrong = evidence_command(&f, &signed, exception.id, "wrong-source");
        wrong.attachment_id = f.wrong_source_attachment;
        assert!(service.link_evidence(wrong).await.is_err());
        let mut both = evidence_command(&f, &signed, exception.id, "both-targets");
        both.signoff_id = Some(signed.signoff.as_ref().unwrap().0.id);
        assert!(service.link_evidence(both).await.is_err());
        service
            .link_evidence(evidence_command(
                &f,
                &signed,
                exception.id,
                &format!("evidence-{}", exception.id),
            ))
            .await
            .unwrap();
        if index + 1 < exceptions.len() {
            assert!(service
                .record_tracking_event(close("still-missing-evidence"))
                .await
                .is_err());
        }
    }
    service
        .record_tracking_event(close("close-valid"))
        .await
        .unwrap();
    let state = service
        .get(
            f.company.tenant_id,
            f.company.organization_id,
            signed.shipment.id,
        )
        .await
        .unwrap();
    assert_eq!(state.shipment.status, ShipmentStatus::Closed);
    assert_eq!(state.evidence_links.len(), 3);
    assert_eq!(side_effects(&f).await, before);
}

#[tokio::test]
async fn tracking_guards_require_confirmed_signoff_or_open_exception() {
    let f = fixture().await;
    let service = service(&f);
    let created = service
        .create_from_delivery(create_command(&f))
        .await
        .unwrap();
    assert!(service
        .create_signoff(signoff_command(&f, &created))
        .await
        .is_err());
    assert!(service
        .record_tracking_event(tracking_command(
            &f,
            &created,
            ShipmentStatus::Signed,
            "signed-without-signoff",
        ))
        .await
        .is_err());
    let exception = service
        .open_exception(exception_command(
            &f,
            &created,
            DeliveryExceptionType::Other,
            None,
            "draft-exception",
        ))
        .await
        .unwrap();
    assert_eq!(created.shipment.status, ShipmentStatus::Draft);
    service
        .record_tracking_event(tracking_command(
            &f,
            &created,
            ShipmentStatus::InTransit,
            "to-transit",
        ))
        .await
        .unwrap();
    let transit = service
        .get(
            f.company.tenant_id,
            f.company.organization_id,
            created.shipment.id,
        )
        .await
        .unwrap();
    service
        .record_tracking_event(tracking_command(
            &f,
            &transit,
            ShipmentStatus::Exception,
            "to-exception",
        ))
        .await
        .unwrap();
    service
        .resolve_exception(ResolveExceptionCommand {
            tenant_id: f.company.tenant_id,
            organization_id: f.company.organization_id,
            shipment_id: created.shipment.id,
            exception_id: exception.id,
            expected_version: 1,
            resolution_note: "已登记".into(),
            actor_user_id: f.actor,
            idempotency_key: "resolve".into(),
        })
        .await
        .unwrap();
    let state = service
        .get(
            f.company.tenant_id,
            f.company.organization_id,
            created.shipment.id,
        )
        .await
        .unwrap();
    assert_eq!(state.shipment.status, ShipmentStatus::Exception);
    assert!(service
        .record_tracking_event(tracking_command(
            &f,
            &state,
            ShipmentStatus::Closed,
            "close-without-signoff",
        ))
        .await
        .is_err());
}
