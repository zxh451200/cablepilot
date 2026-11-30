//! 物流 HTTP 闭环：真实销售交付、签收异常凭证、权限与幂等。

use cablepilot_core::ai::AiToolRegistry;
use cablepilot_core::domain::identity::{permission, AuthContext, AuthorizationPolicy, NewUser};
use cablepilot_core::domain::partner::PartnerType;
use cablepilot_core::domain::purchase::NewPurchaseOrderLine;
use cablepilot_core::domain::reel::QualityStatus;
use cablepilot_core::domain::sales::NewSalesOrderLine;
use cablepilot_core::export::ExportService;
use cablepilot_core::repository::Database as _;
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
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

const PASSWORD: &str = "shipment-http-password";

struct Server {
    addr: SocketAddr,
    pool: SqlitePool,
    db: Arc<SqliteDatabase>,
    tenant: Uuid,
    delivery: Uuid,
    admin: String,
    warehouse_token: String,
    denied_token: String,
    no_attachment_token: String,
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

async fn request(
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
    let response = request(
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

async fn spawn_server() -> Server {
    let workdir = tempfile::tempdir().unwrap();
    let db_path = workdir.path().join("shipments.sqlite3");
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
    let company = setup.create_company("物流 HTTP 测试公司").await.unwrap();
    let warehouse = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
    let sku = setup
        .create_sku(company.tenant_id, "SHIP-HTTP-SKU", "物流 HTTP 电缆", true)
        .await
        .unwrap();
    let customer = partners
        .create_partner(
            company.tenant_id,
            "SHIP-HTTP-CUST",
            PartnerType::Customer,
            "物流 HTTP 客户",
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
            "SHIP-HTTP-SUPP",
            PartnerType::Supplier,
            "物流 HTTP 供应商",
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
                login_name: "ship-admin".into(),
                display_name: "管理员".into(),
                password: Some(PASSWORD.into()),
            },
            &["admin"],
        )
        .await
        .unwrap();
    let warehouse_user = identity
        .create_user_with_actor(
            company.tenant_id,
            NewUser {
                login_name: "ship-warehouse".into(),
                display_name: "仓管".into(),
                password: Some(PASSWORD.into()),
            },
            &["warehouse"],
            Some(admin.id),
        )
        .await
        .unwrap();
    let denied_user = identity
        .create_user_with_actor(
            company.tenant_id,
            NewUser {
                login_name: "ship-denied".into(),
                display_name: "拒权仓管".into(),
                password: Some(PASSWORD.into()),
            },
            &["warehouse"],
            Some(admin.id),
        )
        .await
        .unwrap();
    let no_attachment_user = identity
        .create_user_with_actor(
            company.tenant_id,
            NewUser {
                login_name: "ship-no-attachment".into(),
                display_name: "无凭证仓管".into(),
                password: Some(PASSWORD.into()),
            },
            &["warehouse", "sales"],
            Some(admin.id),
        )
        .await
        .unwrap();
    for resource in [
        "shipment",
        "sales_delivery",
        "delivery_signoff",
        "delivery_exception",
        "attachment",
    ] {
        sqlx::query(
            "INSERT INTO authorization_scopes (tenant_id, subject_type, subject_id, resource_code, scope_type, scope_key, effect) VALUES (?, 'role', ?, ?, 'warehouse', ?, 'allow')",
        )
        .bind(company.tenant_id)
        .bind("warehouse")
        .bind(resource)
        .bind(warehouse.id.to_string())
        .execute(&pool)
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO authorization_scopes (tenant_id, subject_type, subject_id, resource_code, scope_type, scope_key, effect) VALUES (?, 'user', ?, 'shipment', 'warehouse', ?, 'deny')",
    )
    .bind(company.tenant_id)
    .bind(denied_user.id)
    .bind(warehouse.id.to_string())
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO authorization_scopes (tenant_id, subject_type, subject_id, resource_code, scope_type, scope_key, effect) VALUES (?, 'user', ?, 'attachment', 'warehouse', ?, 'deny')",
    )
    .bind(company.tenant_id)
    .bind(no_attachment_user.id)
    .bind(warehouse.id.to_string())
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
                reel_code: "SHIP-HTTP-REEL".into(),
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
        .post_receipt(company.tenant_id, receipt.id, "ship-http-receive")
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
        .reserve_order_line_with_actor(
            company.tenant_id,
            order.id,
            lines[0].id,
            Some(reel.id),
            d("10"),
            "fifo".into(),
            "ship-http-reserve",
            Some(warehouse_user.id),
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
        delivery: Uuid::nil(),
        admin: String::new(),
        warehouse_token: String::new(),
        denied_token: String::new(),
        no_attachment_token: String::new(),
        _workdir: workdir,
    };
    server.admin = login(&server, "ship-admin").await;
    server.warehouse_token = login(&server, "ship-warehouse").await;
    server.denied_token = login(&server, "ship-denied").await;
    server.no_attachment_token = login(&server, "ship-no-attachment").await;
    let delivered = request(
        &server,
        "POST",
        &format!(
            "/api/v1/sales/orders/{}/lines/{}/deliver",
            order.id, lines[0].id
        ),
        Some(&server.admin),
        Some("ship-http-delivery"),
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
    let deliveries = request(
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

#[tokio::test]
async fn shipment_http_lifecycle_enforces_scope_evidence_and_idempotency() {
    let server = spawn_server().await;
    let deliveries_before = server
        .db
        .list_sales_deliveries(server.tenant, None)
        .await
        .unwrap();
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
    let create_body = json!({
        "sales_delivery_id": server.delivery,
        "document_no": "SH-HTTP-001",
        "carrier": "测试承运商",
        "tracking_no": "TRACK-HTTP-1"
    });
    let created = request(
        &server,
        "POST",
        "/api/v1/shipments",
        Some(&server.warehouse_token),
        Some("shipment-create"),
        Some(create_body.clone()),
    )
    .await;
    assert_eq!(created.status, 200, "{created:?}");
    let shipment_id = id(&created.body["shipment"]["id"]);
    let replay = request(
        &server,
        "POST",
        "/api/v1/shipments",
        Some(&server.warehouse_token),
        Some("shipment-create"),
        Some(create_body),
    )
    .await;
    assert_eq!(replay.status, 200, "{replay:?}");
    assert_eq!(replay.body, created.body);
    let conflict = request(
        &server,
        "POST",
        "/api/v1/shipments",
        Some(&server.warehouse_token),
        Some("shipment-create"),
        Some(json!({
            "sales_delivery_id": server.delivery,
            "document_no": "SH-HTTP-CONFLICT",
            "carrier": null,
            "tracking_no": null
        })),
    )
    .await;
    assert_eq!(conflict.status, 409, "{conflict:?}");
    let denied_create = request(
        &server,
        "POST",
        "/api/v1/shipments",
        Some(&server.denied_token),
        Some("shipment-denied-create"),
        Some(json!({
            "sales_delivery_id": server.delivery,
            "document_no": "SH-HTTP-DENIED",
            "carrier": null,
            "tracking_no": null
        })),
    )
    .await;
    assert_eq!(denied_create.status, 403, "{denied_create:?}");
    let denied_get = request(
        &server,
        "GET",
        &format!("/api/v1/shipments/{shipment_id}"),
        Some(&server.denied_token),
        None,
        None,
    )
    .await;
    assert_eq!(denied_get.status, 403, "{denied_get:?}");
    let denied_list = request(
        &server,
        "GET",
        "/api/v1/shipments",
        Some(&server.denied_token),
        None,
        None,
    )
    .await;
    assert_eq!(denied_list.status, 200, "{denied_list:?}");
    assert_eq!(denied_list.body.as_array().unwrap().len(), 0);

    let tracking_path = format!("/api/v1/shipments/{shipment_id}/tracking-events");
    let early_close = request(
        &server,
        "POST",
        &tracking_path,
        Some(&server.warehouse_token),
        Some("shipment-early-close"),
        Some(json!({
            "expected_version": 1,
            "event_type": "close",
            "occurred_at": "2026-11-25T09:00:00Z",
            "new_status": "closed"
        })),
    )
    .await;
    assert_eq!(early_close.status, 422, "{early_close:?}");
    let transit = request(
        &server,
        "POST",
        &tracking_path,
        Some(&server.warehouse_token),
        Some("shipment-to-transit"),
        Some(json!({
            "expected_version": 1,
            "event_type": "dispatched",
            "description": "已发运",
            "occurred_at": "2026-11-25T08:30:00Z",
            "new_status": "in_transit"
        })),
    )
    .await;
    assert_eq!(transit.status, 200, "{transit:?}");
    let current = request(
        &server,
        "GET",
        &format!("/api/v1/shipments/{shipment_id}"),
        Some(&server.warehouse_token),
        None,
        None,
    )
    .await;
    assert_eq!(current.status, 200, "{current:?}");
    assert_eq!(current.body["shipment"]["version"], 2);
    let shipment_line_id = id(&current.body["lines"][0]["id"]);
    let signoff_path = format!("/api/v1/shipments/{shipment_id}/signoff");
    let invalid_signoff = request(
        &server,
        "POST",
        &signoff_path,
        Some(&server.warehouse_token),
        Some("shipment-invalid-signoff"),
        Some(json!({
            "receiver_name": "签收人",
            "lines": [{
                "shipment_line_id": shipment_line_id,
                "signed_qty": "5",
                "refused_qty": "2",
                "unresolved_qty": "2"
            }]
        })),
    )
    .await;
    assert_eq!(invalid_signoff.status, 422, "{invalid_signoff:?}");
    let signoff = request(
        &server,
        "POST",
        &signoff_path,
        Some(&server.warehouse_token),
        Some("shipment-signoff"),
        Some(json!({
            "receiver_name": "签收人",
            "note": "两米拒收",
            "lines": [{
                "shipment_line_id": shipment_line_id,
                "signed_qty": "6",
                "refused_qty": "2",
                "unresolved_qty": "2"
            }]
        })),
    )
    .await;
    assert_eq!(signoff.status, 200, "{signoff:?}");
    let signoff_line_id = id(&signoff.body["lines"][0]["id"]);
    let confirmed = request(
        &server,
        "POST",
        &format!("/api/v1/shipments/{shipment_id}/signoff/confirm"),
        Some(&server.warehouse_token),
        Some("shipment-confirm"),
        Some(json!({
            "expected_version": 2,
            "signed_at": "2026-11-25T10:00:00Z"
        })),
    )
    .await;
    assert_eq!(confirmed.status, 200, "{confirmed:?}");
    assert_eq!(confirmed.body["shipment"]["status"], "signed");
    let exception = request(
        &server,
        "POST",
        &format!("/api/v1/shipments/{shipment_id}/exceptions"),
        Some(&server.warehouse_token),
        Some("shipment-exception"),
        Some(json!({
            "signoff_line_id": signoff_line_id,
            "exception_type": "refusal",
            "description": "客户拒收两米"
        })),
    )
    .await;
    assert_eq!(exception.status, 200, "{exception:?}");
    let exception_id = id(&exception.body["id"]);
    let resolved = request(
        &server,
        "POST",
        &format!("/api/v1/shipments/{shipment_id}/exceptions/{exception_id}/resolve"),
        Some(&server.warehouse_token),
        Some("shipment-resolve"),
        Some(json!({
            "expected_version": 1,
            "resolution_note": "已登记拒收处理"
        })),
    )
    .await;
    assert_eq!(resolved.status, 200, "{resolved:?}");

    let attachment = request(
        &server,
        "POST",
        "/api/v1/attachments",
        Some(&server.admin),
        Some("shipment-evidence-upload"),
        Some(json!({
            "source_type": "sales_delivery",
            "source_id": server.delivery,
            "original_name": "proof.txt",
            "declared_mime": "text/plain",
            "visibility": "organization",
            "content_base64": "cHJvb2Y="
        })),
    )
    .await;
    assert_eq!(attachment.status, 200, "{attachment:?}");
    let attachment_id = id(&attachment.body["id"]);
    let evidence_path = format!("/api/v1/shipments/{shipment_id}/evidence");
    let denied_evidence = request(
        &server,
        "POST",
        &evidence_path,
        Some(&server.no_attachment_token),
        Some("shipment-denied-evidence"),
        Some(json!({
            "attachment_id": attachment_id,
            "exception_id": exception_id
        })),
    )
    .await;
    assert_eq!(denied_evidence.status, 403, "{denied_evidence:?}");
    let close_body = json!({
        "expected_version": 3,
        "event_type": "closed",
        "occurred_at": "2026-11-25T11:00:00Z",
        "new_status": "closed"
    });
    let close_without_evidence = request(
        &server,
        "POST",
        &tracking_path,
        Some(&server.warehouse_token),
        Some("shipment-close"),
        Some(close_body.clone()),
    )
    .await;
    assert_eq!(
        close_without_evidence.status, 422,
        "{close_without_evidence:?}"
    );
    let evidence = request(
        &server,
        "POST",
        &evidence_path,
        Some(&server.warehouse_token),
        Some("shipment-evidence"),
        Some(json!({
            "attachment_id": attachment_id,
            "signoff_id": null,
            "exception_id": exception_id
        })),
    )
    .await;
    assert_eq!(evidence.status, 200, "{evidence:?}");
    let closed = request(
        &server,
        "POST",
        &tracking_path,
        Some(&server.warehouse_token),
        Some("shipment-close"),
        Some(close_body),
    )
    .await;
    assert_eq!(closed.status, 200, "{closed:?}");
    let final_state = request(
        &server,
        "GET",
        &format!("/api/v1/shipments/{shipment_id}"),
        Some(&server.admin),
        None,
        None,
    )
    .await;
    assert_eq!(final_state.status, 200, "{final_state:?}");
    assert_eq!(final_state.body["shipment"]["status"], "closed");
    assert_eq!(final_state.body["signoff"][0]["status"], "confirmed");
    assert_eq!(final_state.body["exceptions"][0]["status"], "resolved");
    assert_eq!(
        final_state.body["evidence_links"].as_array().unwrap().len(),
        1
    );
    assert_eq!(
        final_state.body["tracking_events"]
            .as_array()
            .unwrap()
            .len(),
        5
    );

    assert_eq!(
        server
            .db
            .list_sales_deliveries(server.tenant, None)
            .await
            .unwrap(),
        deliveries_before
    );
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
    let audit_count: (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM audit_events WHERE target_type = 'shipment' AND target_id = ?",
    )
    .bind(shipment_id)
    .fetch_one(&server.pool)
    .await
    .unwrap();
    assert!(audit_count.0 >= 8);
}
