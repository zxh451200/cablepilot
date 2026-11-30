//! 开票 HTTP 闭环：真实销售应收、交接/外部票事件、未知结果对账与权限。

use cablepilot_core::ai::AiToolRegistry;
use cablepilot_core::domain::identity::{permission, AuthContext, AuthorizationPolicy, NewUser};
use cablepilot_core::domain::ids::new_id;
use cablepilot_core::domain::partner::PartnerType;
use cablepilot_core::domain::purchase::NewPurchaseOrderLine;
use cablepilot_core::domain::reel::QualityStatus;
use cablepilot_core::domain::sales::NewSalesOrderLine;
use cablepilot_core::export::ExportService;
use cablepilot_core::repository::{Database as _, InvoiceDatabase};
use cablepilot_core::services::{
    AttachmentService, FinanceService, FulfillmentService, IdentityService, InventoryService,
    PartnerService, PurchaseService, QualityService, SalesService, SetupService,
};
use cablepilot_server::routes::router;
use cablepilot_server::state::AppState;
use cablepilot_storage::{FileSystemAttachmentStore, SqliteDatabase};
use rust_decimal::Decimal;
use serde_json::{json, Value};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::SqlitePool;
use std::net::SocketAddr;
use std::str::FromStr;
use std::sync::Arc;
use time::OffsetDateTime;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

const PASSWORD: &str = "invoice-http-password";

struct Server {
    addr: SocketAddr,
    pool: SqlitePool,
    db: Arc<SqliteDatabase>,
    tenant: Uuid,
    organization: Uuid,
    delivery: Uuid,
    admin: String,
    warehouse: String,
    no_amount: String,
    no_request_scope: String,
    _workdir: tempfile::TempDir,
}

#[derive(Debug)]
struct Response {
    status: u16,
    body: Value,
}

fn d(value: &str) -> Decimal {
    Decimal::from_str(value).unwrap()
}

async fn send_request(
    server: &Server,
    method: &str,
    path: &str,
    token: Option<&str>,
    key: Option<&str>,
    body: Option<Value>,
) -> Response {
    let body = body.map(|value| value.to_string()).unwrap_or_default();
    let mut stream = tokio::net::TcpStream::connect(server.addr).await.unwrap();
    let mut headers = format!("Host: {}\r\nConnection: close\r\n", server.addr);
    if let Some(token) = token {
        headers.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    if let Some(key) = key {
        headers.push_str(&format!("Idempotency-Key: {key}\r\n"));
    }
    if !body.is_empty() {
        headers.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            body.len()
        ));
    }
    stream
        .write_all(format!("{method} {path} HTTP/1.0\r\n{headers}\r\n{body}").as_bytes())
        .await
        .unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let end = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("HTTP headers");
    let status = std::str::from_utf8(&raw[..end])
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let body = if raw[end + 4..].is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&raw[end + 4..]).unwrap()
    };
    Response { status, body }
}

async fn login(server: &Server, name: &str) -> String {
    let response = send_request(
        server,
        "POST",
        "/api/v1/auth/login",
        None,
        None,
        Some(json!({ "login_name": name, "password": PASSWORD })),
    )
    .await;
    assert_eq!(response.status, 200, "{response:?}");
    response.body["token"].as_str().unwrap().to_string()
}

fn id(value: &Value) -> Uuid {
    Uuid::parse_str(value.as_str().unwrap()).unwrap()
}

fn version(value: &Value) -> i64 {
    value["request"]["version"].as_i64().unwrap()
}

async fn spawn_server() -> Server {
    let workdir = tempfile::tempdir().unwrap();
    let db_path = workdir.path().join("invoices.sqlite3");
    let db = Arc::new(SqliteDatabase::open(&db_path).await.unwrap());
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(&db_path)
                .foreign_keys(true),
        )
        .await
        .unwrap();
    let setup = SetupService::new(db.clone());
    let inventory = InventoryService::new(db.clone());
    let purchase = PurchaseService::new(db.clone(), inventory.clone());
    let sales = SalesService::new(db.clone(), inventory.clone());
    let partners = PartnerService::new(db.clone());
    let identity = IdentityService::new(db.clone());
    let company = setup.create_company("开票 HTTP 测试公司").await.unwrap();
    let warehouse = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
    let sku = setup
        .create_sku(company.tenant_id, "INV-HTTP-SKU", "开票 HTTP 电缆", true)
        .await
        .unwrap();
    let customer = partners
        .create_partner(
            company.tenant_id,
            "INV-HTTP-CUST",
            PartnerType::Customer,
            "开票 HTTP 客户",
            "客户",
            None,
            None,
            None,
            0,
            d("0"),
        )
        .await
        .unwrap();
    let supplier = partners
        .create_partner(
            company.tenant_id,
            "INV-HTTP-SUPP",
            PartnerType::Supplier,
            "开票 HTTP 供应商",
            "供应商",
            None,
            None,
            None,
            0,
            d("0"),
        )
        .await
        .unwrap();
    identity
        .seed_default_roles(company.tenant_id)
        .await
        .unwrap();
    let admin = identity
        .create_user(
            company.tenant_id,
            NewUser {
                login_name: "inv-admin".into(),
                display_name: "管理员".into(),
                password: Some(PASSWORD.into()),
            },
            &["admin"],
        )
        .await
        .unwrap();
    let _warehouse_user = identity
        .create_user(
            company.tenant_id,
            NewUser {
                login_name: "inv-warehouse".into(),
                display_name: "仓管".into(),
                password: Some(PASSWORD.into()),
            },
            &["warehouse"],
        )
        .await
        .unwrap();
    let no_amount_user = identity
        .create_user(
            company.tenant_id,
            NewUser {
                login_name: "inv-no-amount".into(),
                display_name: "无金额权限".into(),
                password: Some(PASSWORD.into()),
            },
            &["finance"],
        )
        .await
        .unwrap();
    let no_scope_user = identity
        .create_user(
            company.tenant_id,
            NewUser {
                login_name: "inv-no-scope".into(),
                display_name: "无开票范围".into(),
                password: Some(PASSWORD.into()),
            },
            &["finance"],
        )
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO authorization_fields (tenant_id, subject_type, subject_id, field_code, effect) VALUES (?, 'user', ?, 'finance.amount', 'deny')",
    )
    .bind(company.tenant_id)
    .bind(no_amount_user.id)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO authorization_scopes (tenant_id, subject_type, subject_id, resource_code, scope_type, scope_key, effect) VALUES (?, 'user', ?, 'invoice_request', 'tenant', '', 'deny')",
    )
    .bind(company.tenant_id)
    .bind(no_scope_user.id)
    .execute(&pool)
    .await
    .unwrap();

    let (po, po_lines) = purchase
        .create_order(
            company.tenant_id,
            company.organization_id,
            supplier.id,
            warehouse.id,
            vec![NewPurchaseOrderLine {
                sku_id: sku.id,
                reel_count: 1,
                expected_length: d("100"),
                unit_cost: d("1000"),
            }],
            None,
        )
        .await
        .unwrap();
    purchase
        .confirm_order(company.tenant_id, po.id, po.version)
        .await
        .unwrap();
    let (receipt, _) = purchase
        .create_receipt(
            company.tenant_id,
            company.organization_id,
            Some(po.id),
            warehouse.id,
            vec![cablepilot_core::domain::purchase::NewGoodsReceiptLine {
                purchase_order_line_id: Some(po_lines[0].id),
                sku_id: sku.id,
                reel_code: "INV-HTTP-REEL".into(),
                lot_code: None,
                received_length: d("100"),
                cost_value: d("1000"),
                quality_status: QualityStatus::Released,
            }],
            None,
        )
        .await
        .unwrap();
    purchase
        .post_receipt(company.tenant_id, receipt.id, "inv-http-receive")
        .await
        .unwrap();
    let reel = inventory
        .list_reels(company.tenant_id)
        .await
        .unwrap()
        .remove(0);
    let (order, lines) = sales
        .create_order(
            company.tenant_id,
            company.organization_id,
            customer.id,
            warehouse.id,
            vec![NewSalesOrderLine {
                sku_id: sku.id,
                ordered_qty: d("10"),
                unit_price: d("20"),
            }],
            None,
        )
        .await
        .unwrap();
    sales
        .confirm_order(company.tenant_id, order.id, order.version)
        .await
        .unwrap();
    sales
        .reserve_order_line(
            company.tenant_id,
            order.id,
            lines[0].id,
            Some(reel.id),
            d("10"),
            "fifo".into(),
            "inv-http-reserve",
        )
        .await
        .unwrap();
    let attachment_objects = Arc::new(
        FileSystemAttachmentStore::new(workdir.path().join("attachments"))
            .await
            .unwrap(),
    );
    let state = AppState {
        company: company.clone(),
        setup,
        inventory: InventoryService::new(db.clone()),
        fulfillment: FulfillmentService::new(db.clone(), InventoryService::new(db.clone())),
        shipments: cablepilot_core::services::ShipmentService::new(db.clone()),
        partners: PartnerService::new(db.clone()),
        purchase: PurchaseService::new(db.clone(), InventoryService::new(db.clone())),
        sales: SalesService::new(db.clone(), InventoryService::new(db.clone())),
        finance: FinanceService::new(db.clone()),
        quality: QualityService::new(db.clone()),
        attachments: AttachmentService::new(db.clone(), attachment_objects),
        upload_slots: Arc::new(tokio::sync::Semaphore::new(2)),
        ai_tools: AiToolRegistry::new(db.clone()),
        export: ExportService::new(db.clone()),
        export_dir: workdir.path().to_string_lossy().into_owned(),
        identity,
        bootstrap_token: None,
        bootstrap_context: AuthContext {
            tenant_id: company.tenant_id,
            user_id: admin.id,
            display_name: "管理员".into(),
            permissions: permission::ALL.iter().map(|p| p.to_string()).collect(),
            authorization: AuthorizationPolicy::unrestricted(),
            team_ids: Vec::new(),
        },
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router(state)).await.unwrap() });
    let mut server = Server {
        addr,
        pool,
        db,
        tenant: company.tenant_id,
        organization: company.organization_id,
        delivery: Uuid::nil(),
        admin: String::new(),
        warehouse: String::new(),
        no_amount: String::new(),
        no_request_scope: String::new(),
        _workdir: workdir,
    };
    server.admin = login(&server, "inv-admin").await;
    server.warehouse = login(&server, "inv-warehouse").await;
    server.no_amount = login(&server, "inv-no-amount").await;
    server.no_request_scope = login(&server, "inv-no-scope").await;
    let delivered = send_request(
        &server,
        "POST",
        &format!(
            "/api/v1/sales/orders/{}/lines/{}/deliver",
            order.id, lines[0].id
        ),
        Some(&server.admin),
        Some("inv-http-delivery"),
        Some(json!({
            "mode": "zero_cut",
            "reel_id": reel.id,
            "planned_length_m": "10",
            "actual_length_m": "10",
            "loss_length_m": "0",
            "tolerance_m": "0"
        })),
    )
    .await;
    assert_eq!(delivered.status, 200, "{delivered:?}");
    let deliveries = send_request(
        &server,
        "GET",
        &format!("/api/v1/sales/deliveries?sales_order_id={}", order.id),
        Some(&server.admin),
        None,
        None,
    )
    .await;
    assert_eq!(deliveries.status, 200, "{deliveries:?}");
    server.delivery = id(&deliveries.body[0][0]["id"]);
    server
}

async fn approved_request(server: &Server, prefix: &str, amount: &str) -> Value {
    let created = send_request(
        server,
        "POST",
        "/api/v1/invoices/requests",
        Some(&server.admin),
        Some(&format!("{prefix}-create")),
        Some(json!({
            "document_no": format!("INV-{prefix}"),
            "kind": "normal",
            "sources": [{
                "source_type": "sales_delivery",
                "source_document_id": server.delivery,
                "amount": amount,
                "currency": "CNY"
            }],
            "amount": amount,
            "currency": "CNY",
            "original_invoice_id": null
        })),
    )
    .await;
    assert_eq!(created.status, 200, "{created:?}");
    let request_id = created.body["request"]["id"].as_str().unwrap();
    let submitted = send_request(
        server,
        "POST",
        &format!("/api/v1/invoices/requests/{request_id}/submit"),
        Some(&server.admin),
        Some(&format!("{prefix}-submit")),
        Some(json!({ "expected_version": 1 })),
    )
    .await;
    assert_eq!(submitted.status, 200, "{submitted:?}");
    let approved = send_request(
        server,
        "POST",
        &format!("/api/v1/invoices/requests/{request_id}/approve"),
        Some(&server.admin),
        Some(&format!("{prefix}-approve")),
        Some(json!({ "expected_version": 2 })),
    )
    .await;
    assert_eq!(approved.status, 200, "{approved:?}");
    approved.body
}

async fn accepted_handoff(
    server: &Server,
    request: &Value,
    prefix: &str,
    amount: &str,
) -> (Value, Value, Uuid) {
    let request_id = request["request"]["id"].as_str().unwrap();
    let queued = send_request(
        server,
        "POST",
        &format!("/api/v1/invoices/requests/{request_id}/handoffs"),
        Some(&server.admin),
        Some(&format!("{prefix}-queue")),
        Some(json!({
            "expected_version": version(request),
            "provider": "provider-http",
            "amount": amount
        })),
    )
    .await;
    assert_eq!(queued.status, 200, "{queued:?}");
    let handoff_id = queued.body["handoff"]["id"].as_str().unwrap();
    let sending = send_request(
        server,
        "POST",
        &format!("/api/v1/invoices/handoffs/{handoff_id}/start"),
        Some(&server.admin),
        Some(&format!("{prefix}-start")),
        Some(json!({ "expected_version": 1 })),
    )
    .await;
    assert_eq!(sending.status, 200, "{sending:?}");
    let attempt_id = id(&sending.body["handoff"]["attempts"][0]["id"]);
    let external_id = new_id();
    let accepted = send_request(
        server,
        "POST",
        &format!("/api/v1/invoices/handoffs/{handoff_id}/complete"),
        Some(&server.admin),
        Some(&format!("{prefix}-complete")),
        Some(json!({
            "expected_version": 2,
            "attempt_id": attempt_id,
            "outcome": "accepted",
            "provider_reference": "PROVIDER-ACK-1",
            "external_invoice_id": external_id,
            "failure_code": null
        })),
    )
    .await;
    assert_eq!(accepted.status, 200, "{accepted:?}");
    (accepted.body, queued.body, external_id)
}

async fn pending_external_invoice(
    server: &Server,
    handoff: &Value,
    external_id: Uuid,
    prefix: &str,
) -> Value {
    let handoff_id = handoff["handoff"]["id"].as_str().unwrap();
    let created = send_request(
        server,
        "POST",
        "/api/v1/invoices/external-invoices",
        Some(&server.admin),
        Some(&format!("{prefix}-external")),
        Some(json!({
            "handoff_id": handoff_id,
            "expected_version": 3,
            "external_invoice_id": external_id,
            "invoice_no": format!("EXT-{prefix}")
        })),
    )
    .await;
    assert_eq!(created.status, 200, "{created:?}");
    created.body
}

fn occurred_at() -> String {
    OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap()
}

fn issued_event(event_id: &str, sequence: u64, amount: &str) -> Value {
    json!({
        "event_id": event_id,
        "sequence": sequence,
        "kind": "issued",
        "amount": amount,
        "currency": "CNY",
        "occurred_at": occurred_at()
    })
}

#[tokio::test]
async fn invoice_source_can_be_split_across_requests_without_overcommit() {
    let server = spawn_server().await;
    approved_request(&server, "split-80", "80").await;
    approved_request(&server, "split-120", "120").await;
    let occupied: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(s.amount_e6), 0) FROM invoice_request_sources s \
         JOIN invoice_requests r ON r.tenant_id = s.tenant_id AND r.organization_id = s.organization_id AND r.id = s.request_id \
         WHERE s.source_type = 'sales_delivery' AND s.source_document_id = ? \
         AND r.status NOT IN ('rejected', 'cancelled')",
    )
    .bind(server.delivery)
    .fetch_one(&server.pool)
    .await
    .unwrap();
    assert_eq!(occupied, 200_000_000);
}

#[tokio::test]
async fn invoice_http_lifecycle_is_async_and_never_mutates_receivables() {
    let server = spawn_server().await;
    let finance_before = server
        .db
        .list_finance_documents(server.tenant)
        .await
        .unwrap();
    let ledger_before = server
        .db
        .list_ledger_for_document(server.tenant, server.delivery)
        .await
        .unwrap();
    let request = approved_request(&server, "lifecycle", "200").await;
    let (handoff, _queued, external_id) =
        accepted_handoff(&server, &request, "lifecycle", "200").await;
    let request_id = request["request"]["id"].as_str().unwrap();
    let detail = send_request(
        &server,
        "GET",
        &format!("/api/v1/invoices/requests/{request_id}"),
        Some(&server.admin),
        None,
        None,
    )
    .await;
    assert_eq!(detail.status, 200, "{detail:?}");
    assert_eq!(
        detail.body["request"]["request"]["status"],
        "handoff_pending"
    );
    assert_eq!(detail.body["request"]["request"]["issued_amount"], "0");
    assert_eq!(
        detail.body["external_invoices"].as_array().unwrap().len(),
        0
    );
    let invoice = pending_external_invoice(&server, &handoff, external_id, "lifecycle").await;
    assert_eq!(invoice["status"], "pending");
    let events_path = format!("/api/v1/invoices/external-invoices/{external_id}/events");
    let issued = send_request(
        &server,
        "POST",
        &events_path,
        Some(&server.admin),
        Some("lifecycle-issued"),
        Some(issued_event("issued-1", 1, "200")),
    )
    .await;
    assert_eq!(issued.status, 200, "{issued:?}");
    assert_eq!(issued.body["disposition"], "applied");
    assert_eq!(issued.body["invoice"]["status"], "issued");
    assert_eq!(issued.body["request"]["request"]["status"], "issued");
    assert_eq!(issued.body["request"]["request"]["issued_amount"], "200");
    let audit = server
        .db
        .list_audit_events(server.tenant, "external_invoice", external_id)
        .await
        .unwrap();
    assert!(audit
        .iter()
        .any(|event| event.action == "invoice.external_event_applied"));
    let outbox = server
        .db
        .list_outbox_events(server.tenant, "invoice.handoff_queued")
        .await
        .unwrap();
    assert!(!outbox.is_empty());
    assert_eq!(
        server
            .db
            .list_finance_documents(server.tenant)
            .await
            .unwrap(),
        finance_before
    );
    assert_eq!(
        server
            .db
            .list_ledger_for_document(server.tenant, server.delivery)
            .await
            .unwrap(),
        ledger_before
    );
}

#[tokio::test]
async fn external_events_deduplicate_conflict_and_reject_out_of_order_without_writes() {
    let server = spawn_server().await;
    let request = approved_request(&server, "events", "200").await;
    let (handoff, _queued, external_id) =
        accepted_handoff(&server, &request, "events", "200").await;
    let invoice = pending_external_invoice(&server, &handoff, external_id, "events").await;
    assert_eq!(invoice["version"], 1);
    let path = format!("/api/v1/invoices/external-invoices/{external_id}/events");
    let out_of_order = send_request(
        &server,
        "POST",
        &path,
        Some(&server.admin),
        Some("events-out-of-order"),
        Some(issued_event("issued-late", 2, "200")),
    )
    .await;
    assert_eq!(out_of_order.status, 409, "{out_of_order:?}");
    assert_eq!(out_of_order.body["code"], "INVOICE_EVENT_OUT_OF_ORDER");
    assert!(server
        .db
        .list_external_invoice_events(server.tenant, server.organization, external_id)
        .await
        .unwrap()
        .is_empty());

    let issue_body = issued_event("issued-1", 1, "200");
    let issued = send_request(
        &server,
        "POST",
        &path,
        Some(&server.admin),
        Some("events-issued"),
        Some(issue_body.clone()),
    )
    .await;
    assert_eq!(issued.status, 200, "{issued:?}");
    let events_before = server
        .db
        .list_external_invoice_events(server.tenant, server.organization, external_id)
        .await
        .unwrap();
    let audit_before = server
        .db
        .list_audit_events(server.tenant, "external_invoice", external_id)
        .await
        .unwrap();
    let outbox_before = server
        .db
        .list_outbox_events(server.tenant, "invoice.external_event_applied")
        .await
        .unwrap();
    let duplicate = send_request(
        &server,
        "POST",
        &path,
        Some(&server.admin),
        Some("events-duplicate-new-key"),
        Some(issue_body),
    )
    .await;
    assert_eq!(duplicate.status, 200, "{duplicate:?}");
    assert_eq!(duplicate.body["disposition"], "duplicate");
    let conflict = send_request(
        &server,
        "POST",
        &path,
        Some(&server.admin),
        Some("events-conflict"),
        Some(issued_event("issued-1", 1, "199")),
    )
    .await;
    assert_eq!(conflict.status, 409, "{conflict:?}");
    assert_eq!(conflict.body["code"], "INVOICE_EVENT_CONFLICT");
    assert_eq!(
        server
            .db
            .list_external_invoice_events(server.tenant, server.organization, external_id)
            .await
            .unwrap(),
        events_before
    );
    assert_eq!(
        server
            .db
            .list_audit_events(server.tenant, "external_invoice", external_id)
            .await
            .unwrap(),
        audit_before
    );
    assert_eq!(
        server
            .db
            .list_outbox_events(server.tenant, "invoice.external_event_applied")
            .await
            .unwrap(),
        outbox_before
    );

    let partial_red = send_request(
        &server,
        "POST",
        &path,
        Some(&server.admin),
        Some("events-partial-red"),
        Some(json!({
            "event_id": "red-1",
            "sequence": 2,
            "kind": "red_invoiced",
            "amount": "80",
            "currency": "CNY",
            "occurred_at": occurred_at()
        })),
    )
    .await;
    assert_eq!(partial_red.status, 200, "{partial_red:?}");
    assert_eq!(partial_red.body["invoice"]["status"], "issued");
    assert_eq!(partial_red.body["invoice"]["red_invoiced_amount"], "80");
    assert_eq!(partial_red.body["request"]["request"]["status"], "issued");
    let full_red = send_request(
        &server,
        "POST",
        &path,
        Some(&server.admin),
        Some("events-full-red"),
        Some(json!({
            "event_id": "red-2",
            "sequence": 3,
            "kind": "red_invoiced",
            "amount": "120",
            "currency": "CNY",
            "occurred_at": occurred_at()
        })),
    )
    .await;
    assert_eq!(full_red.status, 200, "{full_red:?}");
    assert_eq!(full_red.body["invoice"]["status"], "red_invoiced");
    assert_eq!(full_red.body["request"]["request"]["status"], "issued");
}

#[tokio::test]
async fn unknown_handoff_freezes_cancel_and_retry_until_reconciliation() {
    let server = spawn_server().await;
    let request = approved_request(&server, "unknown-cancel", "100").await;
    let request_id = request["request"]["id"].as_str().unwrap();
    let queued = send_request(
        &server,
        "POST",
        &format!("/api/v1/invoices/requests/{request_id}/handoffs"),
        Some(&server.admin),
        Some("unknown-cancel-queue"),
        Some(json!({ "expected_version": 3, "provider": "provider-http", "amount": "100" })),
    )
    .await;
    assert_eq!(queued.status, 200, "{queued:?}");
    let handoff_id = queued.body["handoff"]["id"].as_str().unwrap();
    let sending = send_request(
        &server,
        "POST",
        &format!("/api/v1/invoices/handoffs/{handoff_id}/start"),
        Some(&server.admin),
        Some("unknown-cancel-start"),
        Some(json!({ "expected_version": 1 })),
    )
    .await;
    assert_eq!(sending.status, 200, "{sending:?}");
    let attempt_id = id(&sending.body["handoff"]["attempts"][0]["id"]);
    let unknown = send_request(
        &server,
        "POST",
        &format!("/api/v1/invoices/handoffs/{handoff_id}/complete"),
        Some(&server.admin),
        Some("unknown-cancel-complete"),
        Some(json!({
            "expected_version": 2,
            "attempt_id": attempt_id,
            "outcome": "unknown",
            "provider_reference": null,
            "external_invoice_id": null,
            "failure_code": "timeout"
        })),
    )
    .await;
    assert_eq!(unknown.status, 200, "{unknown:?}");
    let blocked_cancel = send_request(
        &server,
        "POST",
        &format!("/api/v1/invoices/requests/{request_id}/cancel"),
        Some(&server.admin),
        Some("unknown-cancel-blocked"),
        Some(json!({ "expected_version": 4, "reason": "cancel" })),
    )
    .await;
    assert_eq!(blocked_cancel.status, 409, "{blocked_cancel:?}");
    assert_eq!(blocked_cancel.body["code"], "INVOICE_HANDOFF_FROZEN");
    let blocked_retry = send_request(
        &server,
        "POST",
        &format!("/api/v1/invoices/requests/{request_id}/handoffs"),
        Some(&server.admin),
        Some("unknown-cancel-blocked-retry"),
        Some(json!({ "expected_version": 4, "provider": "provider-http", "amount": "100" })),
    )
    .await;
    assert_eq!(blocked_retry.status, 409, "{blocked_retry:?}");
    assert_eq!(blocked_retry.body["code"], "INVOICE_HANDOFF_FROZEN");
    let reconciled = send_request(
        &server,
        "POST",
        &format!("/api/v1/invoices/handoffs/{handoff_id}/reconcile"),
        Some(&server.admin),
        Some("unknown-cancel-reconcile"),
        Some(json!({
            "expected_version": 3,
            "outcome": "not_created",
            "evidence": "provider confirms no invoice exists"
        })),
    )
    .await;
    assert_eq!(reconciled.status, 200, "{reconciled:?}");
    let reloaded = send_request(
        &server,
        "GET",
        &format!("/api/v1/invoices/requests/{request_id}"),
        Some(&server.admin),
        None,
        None,
    )
    .await;
    assert_eq!(reloaded.status, 200, "{reloaded:?}");
    assert_eq!(reloaded.body["handoffs"][0]["reconciled"], true);
    let cancelled = send_request(
        &server,
        "POST",
        &format!("/api/v1/invoices/requests/{request_id}/cancel"),
        Some(&server.admin),
        Some("unknown-cancel-allowed"),
        Some(json!({ "expected_version": 4, "reason": "cancel" })),
    )
    .await;
    assert_eq!(cancelled.status, 200, "{cancelled:?}");
    assert_eq!(cancelled.body["request"]["status"], "cancelled");
    assert_eq!(cancelled.body["request"]["released_amount"], "100");

    let retry_request = approved_request(&server, "unknown-retry", "100").await;
    let retry_request_id = retry_request["request"]["id"].as_str().unwrap();
    let queued = send_request(
        &server,
        "POST",
        &format!("/api/v1/invoices/requests/{retry_request_id}/handoffs"),
        Some(&server.admin),
        Some("unknown-retry-queue"),
        Some(json!({ "expected_version": 3, "provider": "provider-http", "amount": "100" })),
    )
    .await;
    assert_eq!(queued.status, 200, "{queued:?}");
    let handoff_id = queued.body["handoff"]["id"].as_str().unwrap();
    let sending = send_request(
        &server,
        "POST",
        &format!("/api/v1/invoices/handoffs/{handoff_id}/start"),
        Some(&server.admin),
        Some("unknown-retry-start"),
        Some(json!({ "expected_version": 1 })),
    )
    .await;
    assert_eq!(sending.status, 200, "{sending:?}");
    let attempt_id = id(&sending.body["handoff"]["attempts"][0]["id"]);
    let unknown = send_request(
        &server,
        "POST",
        &format!("/api/v1/invoices/handoffs/{handoff_id}/complete"),
        Some(&server.admin),
        Some("unknown-retry-complete"),
        Some(json!({
            "expected_version": 2,
            "attempt_id": attempt_id,
            "outcome": "unknown",
            "provider_reference": null,
            "external_invoice_id": null,
            "failure_code": "timeout"
        })),
    )
    .await;
    assert_eq!(unknown.status, 200, "{unknown:?}");
    let reconciled = send_request(
        &server,
        "POST",
        &format!("/api/v1/invoices/handoffs/{handoff_id}/reconcile"),
        Some(&server.admin),
        Some("unknown-retry-reconcile"),
        Some(json!({
            "expected_version": 3,
            "outcome": "not_created",
            "evidence": "provider confirms no invoice exists"
        })),
    )
    .await;
    assert_eq!(reconciled.status, 200, "{reconciled:?}");
    let retry = send_request(
        &server,
        "POST",
        &format!("/api/v1/invoices/requests/{retry_request_id}/handoffs"),
        Some(&server.admin),
        Some("unknown-retry-allowed"),
        Some(json!({ "expected_version": 4, "provider": "provider-retry", "amount": "100" })),
    )
    .await;
    assert_eq!(retry.status, 200, "{retry:?}");
    assert_eq!(retry.body["handoff"]["status"], "queued");
    assert_ne!(
        id(&retry.body["handoff"]["id"]),
        id(&queued.body["handoff"]["id"])
    );
}

#[tokio::test]
async fn invoice_routes_enforce_rbac_data_scope_field_scope_and_idempotency_headers() {
    let server = spawn_server().await;
    let request = approved_request(&server, "authz", "100").await;
    let request_id = request["request"]["id"].as_str().unwrap();
    let denied_list = send_request(
        &server,
        "GET",
        "/api/v1/invoices/requests",
        Some(&server.warehouse),
        None,
        None,
    )
    .await;
    assert_eq!(denied_list.status, 403, "{denied_list:?}");
    let denied_scope_list = send_request(
        &server,
        "GET",
        "/api/v1/invoices/requests",
        Some(&server.no_request_scope),
        None,
        None,
    )
    .await;
    assert_eq!(denied_scope_list.status, 200, "{denied_scope_list:?}");
    assert_eq!(denied_scope_list.body.as_array().unwrap().len(), 0);
    let (handoff, _, external_id) =
        accepted_handoff(&server, &request, "authz-external", "100").await;
    pending_external_invoice(&server, &handoff, external_id, "authz-external").await;
    let denied_external_list = send_request(
        &server,
        "GET",
        "/api/v1/invoices/external-invoices",
        Some(&server.no_request_scope),
        None,
        None,
    )
    .await;
    assert_eq!(denied_external_list.status, 200, "{denied_external_list:?}");
    assert_eq!(denied_external_list.body.as_array().unwrap().len(), 0);
    let redacted = send_request(
        &server,
        "GET",
        &format!("/api/v1/invoices/requests/{request_id}"),
        Some(&server.no_amount),
        None,
        None,
    )
    .await;
    assert_eq!(redacted.status, 200, "{redacted:?}");
    assert!(redacted.body["request"]["request"].get("amount").is_none());
    assert!(redacted.body["request"]["request"]
        .get("issued_amount")
        .is_none());
    assert!(redacted.body["request"]["sources"][0]
        .get("amount")
        .is_none());
    let denied_write = send_request(
        &server,
        "POST",
        &format!("/api/v1/invoices/requests/{request_id}/handoffs"),
        Some(&server.no_amount),
        Some("authz-no-amount"),
        Some(json!({ "expected_version": 3, "provider": "provider-http", "amount": "100" })),
    )
    .await;
    assert_eq!(denied_write.status, 403, "{denied_write:?}");
    let missing_key = send_request(
        &server,
        "POST",
        &format!("/api/v1/invoices/requests/{request_id}/handoffs"),
        Some(&server.admin),
        None,
        Some(json!({ "expected_version": 3, "provider": "provider-http", "amount": "100" })),
    )
    .await;
    assert_eq!(missing_key.status, 400, "{missing_key:?}");
}
