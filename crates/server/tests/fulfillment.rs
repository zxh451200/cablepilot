//! 履约 HTTP 契约：真实 Axum router + SQLite，验证权限、扫码复核与库存/销售原子过账。

use cablepilot_core::ai::AiToolRegistry;
use cablepilot_core::domain::fulfillment::{FulfillmentPlanStatus, PickingTaskStatus};
use cablepilot_core::domain::identity::{permission, AuthContext, AuthorizationPolicy, NewUser};
use cablepilot_core::domain::partner::PartnerType;
use cablepilot_core::domain::purchase::NewPurchaseOrderLine;
use cablepilot_core::domain::quantity::Meters;
use cablepilot_core::domain::reel::QualityStatus;
use cablepilot_core::domain::reservation::ReservationStatus;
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
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions};
use std::net::SocketAddr;
use std::str::FromStr;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

const PASSWORD: &str = "fulfillment-http-password";

/// 与 fulfillment 服务 storage_key("correct-actual", key) 一致的存储键格式。
/// 服务侧把幂等键哈希后落库，测试必须按同一格式查询才能验证幂等声明。
fn correct_actual_storage_key(key: &str) -> String {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(format!("correct-actual\0{key}").as_bytes());
    format!("fulfillment-correct-actual-{}", hex::encode(digest))
}

struct Server {
    addr: SocketAddr,
    db: Arc<SqliteDatabase>,
    pool: SqlitePool,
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
    let attachments = tempfile::tempdir().unwrap();
    let db_path = attachments.path().join("fulfillment.sqlite3");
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
            team_ids: Vec::new(),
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
        pool,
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

#[tokio::test]
async fn fulfillment_http_review_recovery_and_cancel_are_idempotent_and_atomic() {
    let server = spawn_server().await;
    let admin = token(&server, "fulfillment-admin").await;
    let picker = token(&server, "fulfillment-picker").await;
    let reviewer = token(&server, "fulfillment-reviewer").await;
    let reel_before = server
        .db
        .get_reel(server.tenant, server.reel)
        .await
        .unwrap()
        .unwrap();
    let finance_before = server
        .db
        .list_finance_documents(server.tenant)
        .await
        .unwrap();
    let deliveries_before = server
        .db
        .list_sales_deliveries(server.tenant, Some(server.order))
        .await
        .unwrap();
    let ledger_before = server
        .db
        .list_ledger_for_document(server.tenant, server.order)
        .await
        .unwrap();

    let created = request(
        &server,
        "POST",
        "/api/v1/fulfillment/plans",
        Some(&admin),
        Some("recovery-create"),
        Some(json!({
            "sales_order_id": server.order,
            "customer_id": server.customer,
            "warehouse_id": server.warehouse,
            "document_no": "FP-HTTP-RECOVERY",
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
    let allocated = request(
        &server,
        "POST",
        &format!("/api/v1/fulfillment/plans/{plan_id}/allocate"),
        Some(&admin),
        Some("recovery-allocate"),
        Some(json!({
            "expected_plan_version": created.body["plan"]["version"],
            "assignments": [{
                "plan_line_id": created.body["lines"][0]["id"],
                "assigned_to": server.picker
            }]
        })),
    )
    .await;
    assert_eq!(allocated.status, 200, "{allocated:?}");
    let task_id = allocated.body["tasks"][0]["id"].as_str().unwrap();
    let pending_version = allocated.body["tasks"][0]["version"].as_i64().unwrap();

    // 任务动作必须整响应重放；同键异体与旧版本均不能产生第二次状态迁移。
    let start_body = json!({"expected_task_version": pending_version});
    let start_path = format!("/api/v1/fulfillment/tasks/{task_id}/start");
    let started = request(
        &server,
        "POST",
        &start_path,
        Some(&picker),
        Some("recovery-start"),
        Some(start_body.clone()),
    )
    .await;
    assert_eq!(started.status, 200, "{started:?}");
    let start_replay = request(
        &server,
        "POST",
        &start_path,
        Some(&picker),
        Some("recovery-start"),
        Some(start_body),
    )
    .await;
    assert_eq!(start_replay.status, 200, "{start_replay:?}");
    assert_eq!(start_replay.body, started.body);
    let start_conflict = request(
        &server,
        "POST",
        &start_path,
        Some(&picker),
        Some("recovery-start"),
        Some(json!({"expected_task_version": pending_version + 1})),
    )
    .await;
    assert_eq!(start_conflict.status, 409, "{start_conflict:?}");
    let stale_start = request(
        &server,
        "POST",
        &start_path,
        Some(&picker),
        Some("recovery-stale-start"),
        Some(json!({"expected_task_version": pending_version})),
    )
    .await;
    assert_eq!(stale_start.status, 409, "{stale_start:?}");
    let mut task_version = started.body["tasks"][0]["version"].as_i64().unwrap();

    let logistics = request(
        &server,
        "POST",
        &format!("/api/v1/fulfillment/tasks/{task_id}/logistics"),
        Some(&picker),
        Some("recovery-logistics"),
        Some(json!({
            "expected_task_version": task_version,
            "carrier": "复核退回承运商",
            "tracking_no": "RECOVERY-001"
        })),
    )
    .await;
    assert_eq!(logistics.status, 200, "{logistics:?}");
    task_version = logistics.body["tasks"][0]["version"].as_i64().unwrap();
    let scan = |scan_key: &str, quantity: Decimal| {
        json!({
            "scan_key": scan_key,
            "content": {
                "sku_id": server.sku,
                "warehouse_id": server.warehouse,
                "reel_id": server.reel,
                "location_code": null,
                "observed_qty": quantity
            },
            "scanned_at": "2026-11-26T22:00:00Z"
        })
    };
    let scanned = request(
        &server,
        "POST",
        &format!("/api/v1/fulfillment/tasks/{task_id}/scans"),
        Some(&picker),
        None,
        Some(scan("recovery-scan", d("60"))),
    )
    .await;
    assert_eq!(scanned.status, 200, "{scanned:?}");
    let picked = request(
        &server,
        "POST",
        &format!("/api/v1/fulfillment/tasks/{task_id}/complete-pick"),
        Some(&picker),
        Some("recovery-pick"),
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
        Some("recovery-submit"),
        Some(json!({"expected_task_version": task_version})),
    )
    .await;
    assert_eq!(submitted.status, 200, "{submitted:?}");
    let review_version = submitted.body["tasks"][0]["version"].as_i64().unwrap();

    let reject_body = json!({
        "expected_task_version": review_version,
        "reason": "实测数量需要修正"
    });
    let reject_path = format!("/api/v1/fulfillment/tasks/{task_id}/reject-review");
    let rejected = request(
        &server,
        "POST",
        &reject_path,
        Some(&reviewer),
        Some("recovery-reject"),
        Some(reject_body.clone()),
    )
    .await;
    assert_eq!(rejected.status, 200, "{rejected:?}");
    assert_eq!(rejected.body["tasks"][0]["status"], "picked");
    let reject_replay = request(
        &server,
        "POST",
        &reject_path,
        Some(&reviewer),
        Some("recovery-reject"),
        Some(reject_body),
    )
    .await;
    assert_eq!(reject_replay.body, rejected.body);
    let reject_conflict = request(
        &server,
        "POST",
        &reject_path,
        Some(&reviewer),
        Some("recovery-reject"),
        Some(json!({
            "expected_task_version": review_version,
            "reason": "同键不得改写驳回原因"
        })),
    )
    .await;
    assert_eq!(reject_conflict.status, 409, "{reject_conflict:?}");
    let rejected_version = rejected.body["tasks"][0]["version"].as_i64().unwrap();
    let corrected_scan = request(
        &server,
        "POST",
        &format!("/api/v1/fulfillment/tasks/{task_id}/scans"),
        Some(&picker),
        None,
        Some(scan("recovery-corrected-scan", d("60.2"))),
    )
    .await;
    assert_eq!(corrected_scan.status, 200, "{corrected_scan:?}");

    let task_uuid = Uuid::parse_str(task_id).unwrap();
    let task_before: (String, i64, Option<i64>, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT status, version, actual_qty_e6, picked_at, review_rejection_reason \
         FROM picking_tasks WHERE id = ?",
    )
    .bind(task_uuid)
    .fetch_one(&server.pool)
    .await
    .unwrap();
    let snapshots_before: Vec<(i64, String, i64, i64, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT revision, status, task_version, actual_qty_e6, invalidated_at, invalidation_reason \
         FROM fulfillment_review_snapshots WHERE task_id = ? ORDER BY revision",
    )
    .bind(task_uuid)
    .fetch_all(&server.pool)
    .await
    .unwrap();
    let audits_before: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM audit_events WHERE action = 'fulfillment.actual_corrected'",
    )
    .fetch_one(&server.pool)
    .await
    .unwrap();
    let claims_before: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM idempotency_keys WHERE tenant_id = ? AND key = ?")
            .bind(server.tenant)
            .bind(correct_actual_storage_key("recovery-correct-rollback"))
            .fetch_one(&server.pool)
            .await
            .unwrap();
    let before_failure = request(
        &server,
        "GET",
        &format!("/api/v1/fulfillment/plans/{plan_id}"),
        Some(&admin),
        None,
        None,
    )
    .await;

    sqlx::query(
        "CREATE TRIGGER force_fulfillment_correct_audit_failure BEFORE INSERT ON audit_events \
         WHEN NEW.action = 'fulfillment.actual_corrected' \
         BEGIN SELECT RAISE(ABORT, 'forced fulfillment correction audit failure'); END",
    )
    .execute(&server.pool)
    .await
    .unwrap();
    let correct_body = json!({
        "expected_task_version": rejected_version,
        "actual_qty": d("60.2")
    });
    let failed_correct = request(
        &server,
        "POST",
        &format!("/api/v1/fulfillment/tasks/{task_id}/correct-actual"),
        Some(&picker),
        Some("recovery-correct-rollback"),
        Some(correct_body.clone()),
    )
    .await;
    sqlx::query("DROP TRIGGER force_fulfillment_correct_audit_failure")
        .execute(&server.pool)
        .await
        .unwrap();
    assert_eq!(failed_correct.status, 500, "{failed_correct:?}");

    let task_after: (String, i64, Option<i64>, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT status, version, actual_qty_e6, picked_at, review_rejection_reason \
         FROM picking_tasks WHERE id = ?",
    )
    .bind(task_uuid)
    .fetch_one(&server.pool)
    .await
    .unwrap();
    assert_eq!(task_after, task_before, "失败修正必须回滚任务更新");
    let snapshots_after: Vec<(i64, String, i64, i64, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT revision, status, task_version, actual_qty_e6, invalidated_at, invalidation_reason \
         FROM fulfillment_review_snapshots WHERE task_id = ? ORDER BY revision",
    )
    .bind(task_uuid)
    .fetch_all(&server.pool)
    .await
    .unwrap();
    assert_eq!(
        snapshots_after, snapshots_before,
        "失败修正必须回滚快照更新"
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM audit_events WHERE action = 'fulfillment.actual_corrected'",
        )
        .fetch_one(&server.pool)
        .await
        .unwrap(),
        audits_before,
        "失败修正不得保留审计"
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM idempotency_keys WHERE tenant_id = ? AND key = ?",
        )
        .bind(server.tenant)
        .bind(correct_actual_storage_key("recovery-correct-rollback"))
        .fetch_one(&server.pool)
        .await
        .unwrap(),
        claims_before,
        "失败修正不得保留幂等声明"
    );
    let unchanged = request(
        &server,
        "GET",
        &format!("/api/v1/fulfillment/plans/{plan_id}"),
        Some(&admin),
        None,
        None,
    )
    .await;
    assert_eq!(unchanged.body, before_failure.body, "失败修正必须完整回滚");

    let corrected = request(
        &server,
        "POST",
        &format!("/api/v1/fulfillment/tasks/{task_id}/correct-actual"),
        Some(&picker),
        Some("recovery-correct-rollback"),
        Some(correct_body),
    )
    .await;
    assert_eq!(corrected.status, 200, "{corrected:?}");
    assert_eq!(corrected.body["tasks"][0]["version"], rejected_version + 1);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM audit_events WHERE action = 'fulfillment.actual_corrected'",
        )
        .fetch_one(&server.pool)
        .await
        .unwrap(),
        audits_before + 1
    );
    let replay_claim: Option<String> = sqlx::query_scalar(
        "SELECT response_json FROM idempotency_keys WHERE tenant_id = ? AND key = ?",
    )
    .bind(server.tenant)
    .bind(correct_actual_storage_key("recovery-correct-rollback"))
    .fetch_one(&server.pool)
    .await
    .unwrap();
    assert!(replay_claim.is_some(), "重试必须保存幂等响应");
    let resubmitted = request(
        &server,
        "POST",
        &format!("/api/v1/fulfillment/tasks/{task_id}/submit-review"),
        Some(&picker),
        Some("recovery-resubmit"),
        Some(json!({
            "expected_task_version": corrected.body["tasks"][0]["version"]
        })),
    )
    .await;
    assert_eq!(resubmitted.status, 200, "{resubmitted:?}");
    assert_eq!(
        resubmitted.body["review_snapshots"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        resubmitted.body["review_snapshots"][0]["status"],
        "rejected"
    );
    assert_eq!(resubmitted.body["review_snapshots"][1]["status"], "pending");

    let cancel_body = json!({
        "expected_plan_version": resubmitted.body["plan"]["version"],
        "reason": "客户取消，释放全部预留"
    });
    let cancel_path = format!("/api/v1/fulfillment/plans/{plan_id}/cancel");
    let cancelled = request(
        &server,
        "POST",
        &cancel_path,
        Some(&admin),
        Some("recovery-cancel"),
        Some(cancel_body.clone()),
    )
    .await;
    assert_eq!(cancelled.status, 200, "{cancelled:?}");
    assert_eq!(cancelled.body["plan"]["status"], "cancelled");
    let cancel_replay = request(
        &server,
        "POST",
        &cancel_path,
        Some(&admin),
        Some("recovery-cancel"),
        Some(cancel_body),
    )
    .await;
    assert_eq!(cancel_replay.body, cancelled.body);
    let cancel_conflict = request(
        &server,
        "POST",
        &cancel_path,
        Some(&admin),
        Some("recovery-cancel"),
        Some(json!({
            "expected_plan_version": resubmitted.body["plan"]["version"],
            "reason": "同键不得改写取消原因"
        })),
    )
    .await;
    assert_eq!(cancel_conflict.status, 409, "{cancel_conflict:?}");
    assert!(cancelled.body["review_snapshots"]
        .as_array()
        .unwrap()
        .iter()
        .all(|snapshot| {
            snapshot["status"] == "rejected" || snapshot["status"] == "invalidated"
        }));

    let reservations = server
        .db
        .list_stock_reservations(server.tenant, Some(server.order))
        .await
        .unwrap();
    assert_eq!(reservations.len(), 1);
    assert_eq!(reservations[0].status, ReservationStatus::Released);
    assert_eq!(reservations[0].remaining(), Decimal::ZERO);
    assert_eq!(reservations[0].released_qty, d("60"));
    let reel_after = server
        .db
        .get_reel(server.tenant, server.reel)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        reel_after.remaining_length, reel_before.remaining_length,
        "取消不得移动盘号长度"
    );
    assert_eq!(
        reel_after.remaining_cost_value, reel_before.remaining_cost_value,
        "取消不得移动盘号成本"
    );
    assert_eq!(reel_after.reserved_length, Meters::ZERO);
    assert_eq!(
        server
            .db
            .list_finance_documents(server.tenant)
            .await
            .unwrap(),
        finance_before,
        "复核/取消不得形成应收"
    );
    assert_eq!(
        server
            .db
            .list_sales_deliveries(server.tenant, Some(server.order))
            .await
            .unwrap(),
        deliveries_before,
        "复核/取消不得形成销售交付"
    );
    assert_eq!(
        server
            .db
            .list_ledger_for_document(server.tenant, server.order)
            .await
            .unwrap(),
        ledger_before,
        "复核/取消不得形成库存流水"
    );
}
