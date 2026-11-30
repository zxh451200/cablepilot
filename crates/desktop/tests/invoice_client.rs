//! 开票 Business 客户端测试：真实 Axum router + BusinessBackend HTTP。
//! 覆盖来源单→申请→审批→交接→外部票→开具事件，以及 unknown 必须先对账。

use cablepilot_core::ai::AiToolRegistry;
use cablepilot_core::domain::identity::{permission, AuthContext, AuthorizationPolicy};
use cablepilot_core::domain::ids::new_id;
use cablepilot_core::domain::invoice::{
    ExternalInvoiceEventDisposition, ExternalInvoiceEventKind, InvoiceHandoffOutcome,
    InvoiceRequestKind, InvoiceRequestSourceType,
};
use cablepilot_core::domain::partner::PartnerType;
use cablepilot_core::domain::quantity::Money;
use cablepilot_core::domain::sales::SalesOrder;
use cablepilot_core::export::ExportService;
use cablepilot_core::services::invoice::InvoiceHandoffReconciliationOutcome;
use cablepilot_core::services::{
    AttachmentService, FinanceService, FulfillmentService, IdentityService, InventoryService,
    PartnerService, PurchaseService, QualityService, SalesService, SetupService,
};
use cablepilot_core::AppError;
use cablepilot_desktop::backend::{
    BusinessBackend, CompleteInvoiceHandoffInput, CreateExternalInvoiceInput,
    CreateInvoiceRequestInput, CreateInvoiceRequestSourceInput, CreatePartnerInput,
    CreateSalesOrderInput, CreateSalesOrderLineInput, InvoiceHandoffActionInput,
    InvoiceRequestActionInput, InvoiceRequestReasonInput, QueueInvoiceHandoffInput,
    ReconcileInvoiceHandoffInput, RecordExternalInvoiceEventInput, ServerConfig, WorkspaceBackend,
};
use rust_decimal::Decimal;
use std::str::FromStr;
use std::sync::Arc;

const TOKEN: &str = "invoice-test-token-0123456789abcdef0123456789abcdef";

fn d(text: &str) -> Decimal {
    Decimal::from_str(text).unwrap()
}

async fn spawn_server() -> ServerConfig {
    let db = Arc::new(
        cablepilot_storage::SqliteDatabase::open_in_memory()
            .await
            .unwrap(),
    );
    let setup = SetupService::new(db.clone());
    let company = setup.create_company("开票 HTTP 测试公司").await.unwrap();
    let identity = IdentityService::new(db.clone());
    identity
        .seed_default_roles(company.tenant_id)
        .await
        .unwrap();
    let admin = identity
        .create_user(
            company.tenant_id,
            cablepilot_core::domain::identity::NewUser {
                login_name: "invoice-bootstrap-admin".into(),
                display_name: "开票测试管理员".into(),
                password: None,
            },
            &["admin"],
        )
        .await
        .unwrap();
    let state = cablepilot_server::state::AppState {
        company: company.clone(),
        setup,
        inventory: InventoryService::new(db.clone()),
        partners: PartnerService::new(db.clone()),
        purchase: PurchaseService::new(db.clone(), InventoryService::new(db.clone())),
        sales: SalesService::new(db.clone(), InventoryService::new(db.clone())),
        finance: FinanceService::new(db.clone()),
        quality: QualityService::new(db.clone()),
        fulfillment: FulfillmentService::new(db.clone(), InventoryService::new(db.clone())),
        shipments: cablepilot_core::services::ShipmentService::new(db.clone()),
        attachments: AttachmentService::new(
            db.clone(),
            Arc::new(
                cablepilot_storage::FileSystemAttachmentStore::new(
                    std::env::temp_dir()
                        .join(format!("cablepilot-invoice-test-{}", std::process::id())),
                )
                .await
                .unwrap(),
            ),
        ),
        upload_slots: Arc::new(tokio::sync::Semaphore::new(2)),
        ai_tools: AiToolRegistry::new(db.clone()),
        export: ExportService::new(db.clone()),
        export_dir: "./exports-invoice-test".into(),
        identity: identity.clone(),
        bootstrap_token: Some(Arc::new(TOKEN.to_string())),
        bootstrap_context: AuthContext {
            tenant_id: company.tenant_id,
            user_id: admin.id,
            display_name: "开票测试管理员".into(),
            permissions: permission::ALL
                .iter()
                .map(|item| item.to_string())
                .collect(),
            authorization: AuthorizationPolicy::unrestricted(),
            team_ids: Vec::new(),
        },
    };
    let database: Arc<dyn cablepilot_core::repository::Database> = db.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let router = cablepilot_server::routes::router(state).layer(axum::Extension(database));
        if let Err(error) = axum::serve(listener, router).await {
            eprintln!("CablePilot invoice test server stopped: {error}");
        }
    });
    ServerConfig {
        server_url: format!("http://{address}"),
        api_token: TOKEN.into(),
    }
}

async fn seed_confirmed_order(backend: &BusinessBackend, suffix: &str) -> (SalesOrder, Money) {
    let sku = backend
        .create_sku(&format!("SKU-INVOICE-{suffix}"), "开票测试电缆", true)
        .await
        .unwrap();
    let customer = backend
        .create_partner(CreatePartnerInput {
            partner_code: format!("CUST-INVOICE-{suffix}"),
            partner_type: PartnerType::Customer,
            legal_name: "开票测试客户".into(),
            display_name: "开票测试客户".into(),
            phone: None,
            email: None,
            payment_term_days: 0,
            credit_limit: Decimal::ZERO,
        })
        .await
        .unwrap();
    let (order, _) = backend
        .create_sales_order(CreateSalesOrderInput {
            customer_id: customer.id,
            team_id: None,
            lines: vec![CreateSalesOrderLineInput {
                sku_id: sku.id,
                ordered_qty: d("20"),
                unit_price: d("10"),
            }],
            note: Some("真实开票来源".into()),
        })
        .await
        .unwrap();
    let order = backend
        .confirm_sales_order(order.id, order.version)
        .await
        .unwrap();
    (order, Money::rounded(d("200")))
}

fn create_request(order_id: uuid::Uuid, amount: Money) -> CreateInvoiceRequestInput {
    CreateInvoiceRequestInput {
        document_no: format!("INV-HTTP-{}", &new_id().simple().to_string()[..8]),
        kind: InvoiceRequestKind::Normal,
        sources: vec![CreateInvoiceRequestSourceInput {
            source_type: InvoiceRequestSourceType::SalesOrder,
            source_document_id: order_id,
            amount,
            currency: "CNY".into(),
        }],
        amount,
        currency: "CNY".into(),
        original_invoice_id: None,
        idempotency_key: new_id().to_string(),
    }
}

#[tokio::test]
async fn business_invoice_request_handoff_external_and_event_http_loop() {
    let backend = BusinessBackend::new(spawn_server().await);
    let (order, amount) = seed_confirmed_order(&backend, "LOOP").await;
    let created = backend
        .create_invoice_request(create_request(order.id, amount))
        .await
        .unwrap();
    assert_eq!(created.request.version, 1);

    let stale = backend
        .submit_invoice_request(InvoiceRequestActionInput {
            request_id: created.request.id,
            expected_version: 0,
            idempotency_key: new_id().to_string(),
        })
        .await
        .unwrap_err();
    assert!(matches!(stale, AppError::Conflict(_)));

    let submitted = backend
        .submit_invoice_request(InvoiceRequestActionInput {
            request_id: created.request.id,
            expected_version: created.request.version,
            idempotency_key: new_id().to_string(),
        })
        .await
        .unwrap();
    let approved = backend
        .approve_invoice_request(InvoiceRequestActionInput {
            request_id: created.request.id,
            expected_version: submitted.request.version,
            idempotency_key: new_id().to_string(),
        })
        .await
        .unwrap();
    let queued = backend
        .queue_invoice_handoff(QueueInvoiceHandoffInput {
            request_id: created.request.id,
            expected_version: approved.request.version,
            provider: "invoice-test-provider".into(),
            amount,
            idempotency_key: new_id().to_string(),
        })
        .await
        .unwrap();
    let sending = backend
        .start_invoice_handoff(InvoiceHandoffActionInput {
            handoff_id: queued.handoff.id,
            expected_version: queued.handoff.version,
            idempotency_key: new_id().to_string(),
        })
        .await
        .unwrap();
    let attempt_id = sending.handoff.current_attempt_id.unwrap();
    let external_id = new_id();
    let accepted = backend
        .complete_invoice_handoff(CompleteInvoiceHandoffInput {
            handoff_id: queued.handoff.id,
            expected_version: sending.handoff.version,
            attempt_id,
            outcome: InvoiceHandoffOutcome::Accepted,
            provider_reference: Some("PROVIDER-ACCEPT-1".into()),
            external_invoice_id: Some(external_id),
            failure_code: None,
            idempotency_key: new_id().to_string(),
        })
        .await
        .unwrap();
    assert_eq!(accepted.handoff.status.as_code(), "accepted");

    let external = backend
        .create_external_invoice(CreateExternalInvoiceInput {
            handoff_id: queued.handoff.id,
            expected_version: accepted.handoff.version,
            external_invoice_id: external_id,
            invoice_no: "FP-HTTP-001".into(),
            idempotency_key: new_id().to_string(),
        })
        .await
        .unwrap();
    assert_eq!(external.status.as_code(), "pending");

    let event_input = RecordExternalInvoiceEventInput {
        external_invoice_id: external.id,
        event_id: "invoice-http-event-1".into(),
        sequence: 1,
        kind: ExternalInvoiceEventKind::Issued,
        amount,
        currency: "CNY".into(),
        occurred_at: time::OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap(),
        idempotency_key: new_id().to_string(),
    };
    let applied = backend
        .record_external_invoice_event(event_input.clone())
        .await
        .unwrap();
    assert_eq!(
        applied.disposition,
        ExternalInvoiceEventDisposition::Applied
    );
    assert_eq!(applied.request.request.status.as_code(), "issued");

    let duplicate = backend
        .record_external_invoice_event(event_input)
        .await
        .unwrap();
    assert_eq!(
        duplicate.disposition,
        ExternalInvoiceEventDisposition::Duplicate
    );

    let out_of_order = backend
        .record_external_invoice_event(RecordExternalInvoiceEventInput {
            external_invoice_id: external.id,
            event_id: "invoice-http-event-3".into(),
            sequence: 3,
            kind: ExternalInvoiceEventKind::Voided,
            amount: Money::ZERO,
            currency: "CNY".into(),
            occurred_at: time::OffsetDateTime::now_utc()
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap(),
            idempotency_key: new_id().to_string(),
        })
        .await;
    assert!(out_of_order.is_err());

    let detail = backend
        .get_invoice_request(created.request.id)
        .await
        .unwrap();
    assert_eq!(detail.request.request.status.as_code(), "issued");
    assert_eq!(detail.handoffs.len(), 1);
    assert_eq!(detail.external_invoices.len(), 1);
    assert_eq!(detail.external_invoices[0].status.as_code(), "issued");
    assert!(backend
        .list_invoice_requests()
        .await
        .unwrap()
        .iter()
        .any(|state| state.request.id == created.request.id));
    assert!(backend
        .list_invoice_handoffs(created.request.id)
        .await
        .unwrap()
        .iter()
        .any(|state| state.handoff.id == queued.handoff.id));
    assert!(backend
        .get_invoice_handoff(queued.handoff.id)
        .await
        .unwrap()
        .handoff
        .attempts
        .iter()
        .any(|attempt| attempt.id == attempt_id));
    assert!(backend
        .list_external_invoices(Some(created.request.id))
        .await
        .unwrap()
        .iter()
        .any(|invoice| invoice.id == external.id));
    assert_eq!(
        backend
            .get_external_invoice(external.id)
            .await
            .unwrap()
            .invoice_no,
        "FP-HTTP-001"
    );
    let events = backend
        .list_external_invoice_events(external.id)
        .await
        .unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].sequence, 1);
}

#[tokio::test]
async fn business_unknown_handoff_requires_reconciliation_before_cancel() {
    let backend = BusinessBackend::new(spawn_server().await);
    let (order, amount) = seed_confirmed_order(&backend, "UNKNOWN").await;
    let created = backend
        .create_invoice_request(create_request(order.id, amount))
        .await
        .unwrap();
    let submitted = backend
        .submit_invoice_request(InvoiceRequestActionInput {
            request_id: created.request.id,
            expected_version: created.request.version,
            idempotency_key: new_id().to_string(),
        })
        .await
        .unwrap();
    let approved = backend
        .approve_invoice_request(InvoiceRequestActionInput {
            request_id: created.request.id,
            expected_version: submitted.request.version,
            idempotency_key: new_id().to_string(),
        })
        .await
        .unwrap();
    let queued = backend
        .queue_invoice_handoff(QueueInvoiceHandoffInput {
            request_id: created.request.id,
            expected_version: approved.request.version,
            provider: "invoice-unknown-provider".into(),
            amount,
            idempotency_key: new_id().to_string(),
        })
        .await
        .unwrap();
    let sending = backend
        .start_invoice_handoff(InvoiceHandoffActionInput {
            handoff_id: queued.handoff.id,
            expected_version: queued.handoff.version,
            idempotency_key: new_id().to_string(),
        })
        .await
        .unwrap();
    let unknown = backend
        .complete_invoice_handoff(CompleteInvoiceHandoffInput {
            handoff_id: queued.handoff.id,
            expected_version: sending.handoff.version,
            attempt_id: sending.handoff.current_attempt_id.unwrap(),
            outcome: InvoiceHandoffOutcome::Unknown,
            provider_reference: None,
            external_invoice_id: None,
            failure_code: Some("PROVIDER_TIMEOUT".into()),
            idempotency_key: new_id().to_string(),
        })
        .await
        .unwrap();
    assert_eq!(unknown.handoff.status.as_code(), "unknown");

    let detail = backend
        .get_invoice_request(created.request.id)
        .await
        .unwrap();
    let frozen_cancel = backend
        .cancel_invoice_request(InvoiceRequestReasonInput {
            request_id: created.request.id,
            expected_version: detail.request.request.version,
            reason: "客户取消".into(),
            idempotency_key: new_id().to_string(),
        })
        .await;
    assert!(frozen_cancel.is_err());

    let reconciliation = backend
        .reconcile_invoice_handoff(ReconcileInvoiceHandoffInput {
            handoff_id: queued.handoff.id,
            expected_version: unknown.handoff.version,
            outcome: InvoiceHandoffReconciliationOutcome::NotCreated,
            evidence: "provider portal query and support ticket confirm no invoice".into(),
            idempotency_key: new_id().to_string(),
        })
        .await
        .unwrap();
    assert_eq!(
        reconciliation.outcome,
        InvoiceHandoffReconciliationOutcome::NotCreated
    );
    assert_eq!(reconciliation.handoff.handoff.status.as_code(), "unknown");

    let cancelled = backend
        .cancel_invoice_request(InvoiceRequestReasonInput {
            request_id: created.request.id,
            expected_version: detail.request.request.version,
            reason: "供应商确认未建票，客户取消".into(),
            idempotency_key: new_id().to_string(),
        })
        .await
        .unwrap();
    assert_eq!(cancelled.request.status.as_code(), "cancelled");
}
