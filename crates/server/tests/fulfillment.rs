//! 履约 HTTP 契约：真实 Axum router + SQLite，验证权限、扫码复核与库存/销售原子过账。

use cablepilot_core::ai::AiToolRegistry;
use cablepilot_core::domain::fulfillment::{FulfillmentPlanStatus, PickingTaskStatus};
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
use std::net::SocketAddr;
use std::str::FromStr;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

const PASSWORD: &str = "fulfillment-http-password";

struct Server {
    addr: SocketAddr,
    db: Arc<SqliteDatabase>,
    tenant: Uuid,
    organization: Uuid,
    warehouse: Uuid,
    sku: Uuid,
    customer: Uuid,
    order: Uuid,
    order_line: Uuid,
    reservation: Uuid,
    reel: Uuid,
    picker: Uuid,
    _attachments: tempfile::TempDir,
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

async fn token(server: &Server, login: &str) -> String {
    let response = request(
        server,
        "POST",
        "/api/v1/auth/login",
        None,
        None,
        Some(json!({ "login_name": login, "password": PASSWORD })),
    )
    .await;
    assert_eq!(response.status, 200, "{response:?}");
    response.body["token"].as_str().unwrap().to_string()
}

async fn spawn_server() -> Server {
    let db = Arc::new(SqliteDatabase::open_in_memory().await.unwrap());
    let setup = SetupService::new(db.clone());
    let inventory = InventoryService::new(db.clone());
    let purchase = PurchaseService::new(db.clone(), inventory.clone());
    let sales = SalesService::new(db.clone(), inventory.clone());
    let partners = PartnerService::new(db.clone());
    let identity = IdentityService::new(db.clone());
    let company = setup.create_company("履约 HTTP 测试公司").await.unwrap();
    let warehouse = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
    let sku = setup
        .create_sku(company.tenant_id, "FUL-HTTP-SKU", "履约 HTTP 电缆", true)
        .await
        .unwrap();
    let customer = partners
        .create_partner(
            company.tenant_id,
            "FUL-HTTP-CUST",
            PartnerType::Customer,
            "履约客户",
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
            "FUL-HTTP-SUPP",
            PartnerType::Supplier,
            "履约供应商",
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
                login_name: "fulfillment-admin".into(),
                display_name: "管理员".into(),
                password: Some(PASSWORD.into()),
            },
            &["admin"],
        )
        .await
        .unwrap();
    let picker = identity
        .create_user_with_actor(
            company.tenant_id,
            NewUser {
                login_name: "fulfillment-picker".into(),
                display_name: "拣货员".into(),
                password: Some(PASSWORD.into()),
            },
            &["warehouse"],
            Some(admin.id),
        )
        .await
        .unwrap();
    identity
        .create_user_with_actor(
            company.tenant_id,
            NewUser {
                login_name: "fulfillment-reviewer".into(),
                display_name: "复核员".into(),
                password: Some(PASSWORD.into()),
            },
            &["manager"],
            Some(admin.id),
        )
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
                reel_code: "FUL-HTTP-REEL".into(),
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
        .post_receipt(company.tenant_id, receipt.id, "fulfillment-http-receive")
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
                ordered_qty: d("70"),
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
    let reservation = sales
        .reserve_order_line_with_actor(
            company.tenant_id,
            order.id,
            lines[0].id,
            Some(reel.id),
            d("60"),
            "fifo".into(),
            "fulfillment-http-reserve",
            Some(picker.id),
        )
        .await
        .unwrap();

    let attachments = tempfile::tempdir().unwrap();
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
        attachments: AttachmentService::new(
            db.clone(),
            Arc::new(
                FileSystemAttachmentStore::new(attachments.path())
                    .await
                    .unwrap(),
            ),
        ),
        upload_slots: Arc::new(tokio::sync::Semaphore::new(2)),
        ai_tools: AiToolRegistry::new(db.clone()),
        export: ExportService::new(db.clone()),
        export_dir: std::env::temp_dir().to_string_lossy().into_owned(),
        identity,
        bootstrap_token: None,
        bootstrap_context: AuthContext {
            tenant_id: company.tenant_id,
            user_id: admin.id,
            display_name: "管理员".into(),
            permissions: permission::ALL.iter().map(|p| p.to_string()).collect(),
            authorization: AuthorizationPolicy::unrestricted(),
        },
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router(state)).await.unwrap();
    });
    Server {
        addr,
        db,
        tenant: company.tenant_id,
        organization: company.organization_id,
        warehouse: warehouse.id,
        sku: sku.id,
        customer: customer.id,
        order: order.id,
        order_line: lines[0].id,
        reservation: reservation.id,
        reel: reel.id,
        picker: picker.id,
        _attachments: attachments,
    }
}

#[tokio::test]
async fn fulfillment_http_lifecycle_enforces_permissions_and_posts_once() {
    let server = spawn_server().await;
    let admin = token(&server, "fulfillment-admin").await;
    let picker = token(&server, "fulfillment-picker").await;
    let reviewer = token(&server, "fulfillment-reviewer").await;

    let created = request(
        &server,
        "POST",
        "/api/v1/fulfillment/plans",
        Some(&admin),
        Some("http-create"),
        Some(json!({
            "sales_order_id": server.order,
            "customer_id": server.customer,
            "warehouse_id": server.warehouse,
            "document_no": "FP-HTTP-001",
            "allocation_rule": "fifo",
            "algorithm_version": "v1",
            "lines": [{
                "line_no": 1,
                "sales_order_line_id": server.order_line,
                "reservation_id": server.reservation,
                "sku_id": server.sku,
                "reel_id": server.reel,
                "lot_code": null,
                "location_code": null,
                "planned_qty": d("60"),
                "tolerance": d("0.5"),
                "assigned_to": server.picker
            }]
        })),
    )
    .await;
    assert_eq!(created.status, 200, "{created:?}");
    let plan_id = created.body["plan"]["id"].as_str().unwrap();
    let plan_version = created.body["plan"]["version"].as_i64().unwrap();
    let line_id = created.body["lines"][0]["id"].as_str().unwrap();
    assert_eq!(created.body["plan"]["status"], "draft");

    let allocated = request(
        &server,
        "POST",
        &format!("/api/v1/fulfillment/plans/{plan_id}/allocate"),
        Some(&admin),
        Some("http-allocate"),
        Some(json!({
            "expected_plan_version": plan_version,
            "assignments": [{"plan_line_id": line_id, "assigned_to": server.picker}]
        })),
    )
    .await;
    assert_eq!(allocated.status, 200, "{allocated:?}");
    let task_id = allocated.body["tasks"][0]["id"].as_str().unwrap();
    let mut task_version = allocated.body["tasks"][0]["version"].as_i64().unwrap();

    let forbidden = request(
        &server,
        "POST",
        &format!("/api/v1/fulfillment/tasks/{task_id}/start"),
        Some(&admin),
        Some("http-start-forbidden"),
        Some(json!({"expected_task_version": task_version})),
    )
    .await;
    assert_eq!(forbidden.status, 403, "{forbidden:?}");

    let started = request(
        &server,
        "POST",
        &format!("/api/v1/fulfillment/tasks/{task_id}/start"),
        Some(&picker),
        Some("http-start"),
        Some(json!({"expected_task_version": task_version})),
    )
    .await;
    assert_eq!(started.status, 200, "{started:?}");
    task_version = started.body["tasks"][0]["version"].as_i64().unwrap();

    let logistics = request(
        &server,
        "POST",
        &format!("/api/v1/fulfillment/tasks/{task_id}/logistics"),
        Some(&picker),
        Some("http-logistics"),
        Some(json!({
            "expected_task_version": task_version,
            "carrier": "顺丰速运",
            "tracking_no": "SF123456789"
        })),
    )
    .await;
    assert_eq!(logistics.status, 200, "{logistics:?}");
    task_version = logistics.body["tasks"][0]["version"].as_i64().unwrap();

    let scan = json!({
        "scan_key": "http-scan-1",
        "content": {
            "sku_id": server.sku,
            "warehouse_id": server.warehouse,
            "reel_id": server.reel,
            "location_code": null,
            "observed_qty": d("60")
        },
        "scanned_at": "2026-11-26T21:00:00Z"
    });
    let scanned = request(
        &server,
        "POST",
        &format!("/api/v1/fulfillment/tasks/{task_id}/scans"),
        Some(&picker),
        None,
        Some(scan.clone()),
    )
    .await;
    assert_eq!(scanned.status, 200, "{scanned:?}");
    assert_eq!(scanned.body["result"], "matched");
    assert_eq!(scanned.body["scanned_by"], server.picker.to_string());
    let replay = request(
        &server,
        "POST",
        &format!("/api/v1/fulfillment/tasks/{task_id}/scans"),
        Some(&picker),
        None,
        Some(scan),
    )
    .await;
    assert_eq!(replay.body["id"], scanned.body["id"]);

    let picked = request(
        &server,
        "POST",
        &format!("/api/v1/fulfillment/tasks/{task_id}/complete-pick"),
        Some(&picker),
        Some("http-pick"),
        Some(json!({"expected_task_version": task_version, "actual_qty": d("60")})),
    )
    .await;
    assert_eq!(picked.status, 200, "{picked:?}");
    task_version = picked.body["tasks"][0]["version"].as_i64().unwrap();
    let submitted = request(
        &server,
        "POST",
        &format!("/api/v1/fulfillment/tasks/{task_id}/submit-review"),
        Some(&picker),
        Some("http-submit"),
        Some(json!({"expected_task_version": task_version})),
    )
    .await;
    assert_eq!(submitted.status, 200, "{submitted:?}");
    assert_eq!(submitted.body["review_snapshots"][0]["carrier"], "顺丰速运");
    assert_eq!(
        submitted.body["review_snapshots"][0]["tracking_no"],
        "SF123456789"
    );
    task_version = submitted.body["tasks"][0]["version"].as_i64().unwrap();

    let self_review = request(
        &server,
        "POST",
        &format!("/api/v1/fulfillment/tasks/{task_id}/approve-review"),
        Some(&picker),
        Some("http-self-review"),
        Some(json!({"expected_task_version": task_version})),
    )
    .await;
    assert!(
        self_review.status == 403 || self_review.status == 400,
        "{self_review:?}"
    );

    let approved = request(
        &server,
        "POST",
        &format!("/api/v1/fulfillment/tasks/{task_id}/approve-review"),
        Some(&reviewer),
        Some("http-approve"),
        Some(json!({"expected_task_version": task_version})),
    )
    .await;
    assert_eq!(approved.status, 200, "{approved:?}");
    task_version = approved.body["tasks"][0]["version"].as_i64().unwrap();
    let posted = request(
        &server,
        "POST",
        &format!("/api/v1/fulfillment/tasks/{task_id}/post"),
        Some(&admin),
        Some("http-post"),
        Some(json!({"expected_task_version": task_version})),
    )
    .await;
    assert_eq!(posted.status, 200, "{posted:?}");
    assert_eq!(posted.body["state"]["plan"]["status"], "completed");
    assert_eq!(posted.body["state"]["tasks"][0]["status"], "posted");
    assert_eq!(posted.body["sales_delivery_line"]["delivered_qty"], "60");

    let list = request(
        &server,
        "GET",
        "/api/v1/fulfillment/plans",
        Some(&picker),
        None,
        None,
    )
    .await;
    assert_eq!(list.status, 200, "{list:?}");
    assert_eq!(list.body[0]["plan"]["status"], "completed");

    let reel = server
        .db
        .get_reel(server.tenant, server.reel)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reel.remaining_length.value(), d("40"));
    assert_eq!(reel.remaining_cost_value.value(), d("400"));
    let state = server
        .db
        .get_fulfillment_plan(
            server.tenant,
            server.organization,
            Uuid::parse_str(plan_id).unwrap(),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state.plan.status, FulfillmentPlanStatus::Completed);
    assert_eq!(state.tasks[0].status, PickingTaskStatus::Posted);
    assert_eq!(state.delivery_lines.len(), 1);
}
