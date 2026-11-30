//! 打印 HTTP 闭环：真实 Axum/TCP、已过账销售交付、权限、状态机与业务不变性。
//! 完整生命周期覆盖销售出库单；采购收货不在本文件的测试边界内。

use cablepilot_core::ai::AiToolRegistry;
use cablepilot_core::domain::identity::{
    permission, AuthContext, AuthorizationPolicy, NewRole, NewUser,
};
use cablepilot_core::domain::inventory::{BalanceKey, InventoryBalance};
use cablepilot_core::domain::partner::PartnerType;
use cablepilot_core::domain::reel::QualityStatus;
use cablepilot_core::domain::sales::{DeliveryMode, NewSalesOrderLine};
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
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

const PASSWORD: &str = "printing-http-password";
const OUTPUT_SHA256: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

struct Server {
    addr: SocketAddr,
    db: Arc<SqliteDatabase>,
    pool: SqlitePool,
    tenant_id: Uuid,
    sales_order_id: Uuid,
    delivery_id: Uuid,
    delivery_version: i64,
    other_organization_delivery_id: Uuid,
    other_organization_delivery_version: i64,
    balance_key: BalanceKey,
    manager_token: String,
    denied_token: String,
    _workdir: tempfile::TempDir,
}

#[derive(Debug)]
struct Response {
    status: u16,
    body: Value,
}

fn balance_key(
    tenant_id: Uuid,
    organization_id: Uuid,
    warehouse_id: Uuid,
    sku_id: Uuid,
) -> BalanceKey {
    BalanceKey {
        tenant_id,
        organization_id,
        warehouse_id,
        location_id: None,
        sku_id,
        reel_id: None,
        lot_code: None,
        quality_status: QualityStatus::Released.as_code().into(),
    }
}

async fn seed_balance(db: &Arc<SqliteDatabase>, key: BalanceKey, quantity: Decimal) {
    let mut balance = InventoryBalance::empty(key);
    balance.apply(quantity).unwrap();
    let mut tx = db.begin().await.unwrap();
    tx.save_balance(&balance).await.unwrap();
    tx.commit().await.unwrap();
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
    } else if method == "POST" {
        headers.push_str(&format!("Idempotency-Key: {}\r\n", Uuid::new_v4()));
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

fn version(value: &Value) -> i64 {
    value["version"].as_i64().unwrap()
}

fn prepare_body(source_type: &str, source_id: Uuid, source_version: i64) -> Value {
    json!({
        "source_type": source_type,
        "source_id": source_id,
        "source_version": source_version,
        "command": {
            "paper": { "name": "A4", "width_mm": 210, "height_mm": 297 },
            "orientation": "portrait",
            "margins": { "top_mm": 15, "right_mm": 15, "bottom_mm": 15, "left_mm": 15 },
            "copies": 1,
            "font_family": "Noto Sans SC",
            "font_sha256": "a".repeat(64),
            "logo_sha256": null
        },
        "terminal_id": "PRINT-HTTP-01"
    })
}

fn delivery_prepare_body(server: &Server) -> Value {
    prepare_body(
        "sales_delivery",
        server.delivery_id,
        server.delivery_version,
    )
}

fn begin_body(expected_version: i64) -> Value {
    json!({
        "expected_version": expected_version,
        "printer": {
            "printer_id": "Microsoft Print to PDF",
            "driver_name": "Microsoft Print To PDF Driver"
        }
    })
}

fn spooled_body(expected_version: i64) -> Value {
    json!({
        "expected_version": expected_version,
        "pages": 2,
        "output_sha256": OUTPUT_SHA256
    })
}

fn fail_body(expected_version: i64) -> Value {
    json!({
        "expected_version": expected_version,
        "error": {
            "code": "DEVICE_OFFLINE",
            "message": "打印机离线",
            "pages": null,
            "output_sha256": null
        }
    })
}

fn exported_body(expected_version: i64) -> Value {
    json!({
        "expected_version": expected_version,
        "output_sha256": OUTPUT_SHA256
    })
}

fn cancel_body(expected_version: i64) -> Value {
    json!({ "expected_version": expected_version })
}

async fn prepare(server: &Server) -> Response {
    request(
        server,
        "POST",
        "/api/v1/print/jobs",
        Some(&server.manager_token),
        None,
        Some(delivery_prepare_body(server)),
    )
    .await
}

async fn business_state(server: &Server) -> Value {
    json!({
        "sales_orders": server.db.list_sales_orders(server.tenant_id).await.unwrap(),
        "sales_deliveries": server.db.list_sales_deliveries(server.tenant_id, None).await.unwrap(),
        "finance_documents": server.db.list_finance_documents(server.tenant_id).await.unwrap(),
        "order_ledger": server
            .db
            .list_ledger_for_document(server.tenant_id, server.sales_order_id)
            .await
            .unwrap(),
        "delivery_ledger": server
            .db
            .list_ledger_for_document(server.tenant_id, server.delivery_id)
            .await
            .unwrap(),
        "balance": server.db.get_balance(&server.balance_key).await.unwrap()
    })
}

async fn spawn_server() -> Server {
    let workdir = tempfile::tempdir().unwrap();
    let db_path = workdir.path().join("printing.sqlite3");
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
    let company = setup.create_company("打印 HTTP 测试公司").await.unwrap();
    let warehouse = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
    let sku = setup
        .create_sku(company.tenant_id, "PRINT-HTTP-SKU", "打印 HTTP 配件", false)
        .await
        .unwrap();
    let customer = PartnerService::new(db.clone())
        .create_partner(
            company.tenant_id,
            "PRINT-HTTP-CUSTOMER",
            PartnerType::Customer,
            "打印 HTTP 测试客户",
            "打印客户",
            None,
            None,
            None,
            0,
            Decimal::ZERO,
        )
        .await
        .unwrap();
    let main_balance_key = balance_key(
        company.tenant_id,
        company.organization_id,
        warehouse.id,
        sku.id,
    );
    seed_balance(&db, main_balance_key.clone(), Decimal::from(100)).await;

    let other_organization_id = Uuid::new_v4();
    let other_warehouse_id = Uuid::new_v4();
    sqlx::query("INSERT INTO organizations (id, tenant_id, name) VALUES (?, ?, '同租户其他组织')")
        .bind(other_organization_id)
        .bind(company.tenant_id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO warehouses (id, tenant_id, organization_id, code, name) \
         VALUES (?, ?, ?, 'WH-PRINT-OTHER', '其他组织仓库')",
    )
    .bind(other_warehouse_id)
    .bind(company.tenant_id)
    .bind(other_organization_id)
    .execute(&pool)
    .await
    .unwrap();
    seed_balance(
        &db,
        balance_key(
            company.tenant_id,
            other_organization_id,
            other_warehouse_id,
            sku.id,
        ),
        Decimal::from(100),
    )
    .await;

    let sales = SalesService::new(db.clone(), InventoryService::new(db.clone()));
    let (sales_order, sales_order_lines) = sales
        .create_order(
            company.tenant_id,
            company.organization_id,
            customer.id,
            warehouse.id,
            vec![NewSalesOrderLine {
                sku_id: sku.id,
                ordered_qty: Decimal::from(10),
                unit_price: Decimal::from(20),
            }],
            None,
        )
        .await
        .unwrap();
    sales
        .confirm_order(company.tenant_id, sales_order.id, sales_order.version)
        .await
        .unwrap();
    let (other_order, other_order_lines) = sales
        .create_order(
            company.tenant_id,
            other_organization_id,
            customer.id,
            other_warehouse_id,
            vec![NewSalesOrderLine {
                sku_id: sku.id,
                ordered_qty: Decimal::from(5),
                unit_price: Decimal::from(20),
            }],
            None,
        )
        .await
        .unwrap();
    sales
        .confirm_order(company.tenant_id, other_order.id, other_order.version)
        .await
        .unwrap();
    sales
        .deliver_line(
            company.tenant_id,
            other_order.id,
            other_order_lines[0].id,
            DeliveryMode::Quantity,
            "print-http-other-organization-delivery",
        )
        .await
        .unwrap();
    let (other_delivery, _) = db
        .list_sales_deliveries(company.tenant_id, Some(other_order.id))
        .await
        .unwrap()
        .remove(0);

    let identity = IdentityService::new(db.clone());
    identity
        .seed_default_roles(company.tenant_id)
        .await
        .unwrap();
    let admin = identity
        .create_user(
            company.tenant_id,
            NewUser {
                login_name: "print-admin".into(),
                display_name: "打印测试管理员".into(),
                password: Some(PASSWORD.into()),
            },
            &["admin"],
        )
        .await
        .unwrap();
    identity
        .create_user(
            company.tenant_id,
            NewUser {
                login_name: "print-manager".into(),
                display_name: "打印经理".into(),
                password: Some(PASSWORD.into()),
            },
            &["manager"],
        )
        .await
        .unwrap();
    let denied_role = identity
        .create_role(
            company.tenant_id,
            admin.id,
            NewRole {
                role_code: "sales_without_print".into(),
                role_name: "无打印权限销售".into(),
                permissions: vec![permission::SALES_MANAGE.into()],
            },
            "print-http-create-denied-role",
        )
        .await
        .unwrap();
    identity
        .create_user(
            company.tenant_id,
            NewUser {
                login_name: "print-denied".into(),
                display_name: "无打印权限用户".into(),
                password: Some(PASSWORD.into()),
            },
            &[&denied_role.role_code],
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
            display_name: "打印测试管理员".into(),
            permissions: permission::ALL
                .iter()
                .map(|value| value.to_string())
                .collect(),
            authorization: AuthorizationPolicy::unrestricted(),
            team_ids: Vec::new(),
        },
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router(state)).await.unwrap() });

    let mut server = Server {
        addr,
        db,
        pool,
        tenant_id: company.tenant_id,
        sales_order_id: sales_order.id,
        delivery_id: Uuid::nil(),
        delivery_version: 0,
        other_organization_delivery_id: other_delivery.id,
        other_organization_delivery_version: other_delivery.version,
        balance_key: main_balance_key,
        manager_token: String::new(),
        denied_token: String::new(),
        _workdir: workdir,
    };
    let admin_token = login(&server, "print-admin").await;
    server.manager_token = login(&server, "print-manager").await;
    server.denied_token = login(&server, "print-denied").await;
    let delivered = request(
        &server,
        "POST",
        &format!(
            "/api/v1/sales/orders/{}/lines/{}/deliver",
            sales_order.id, sales_order_lines[0].id
        ),
        Some(&admin_token),
        Some("print-http-main-delivery"),
        Some(json!({ "mode": "quantity", "quantity": "10" })),
    )
    .await;
    assert_eq!(delivered.status, 200, "{delivered:?}");
    let (delivery, _) = server
        .db
        .list_sales_deliveries(server.tenant_id, Some(server.sales_order_id))
        .await
        .unwrap()
        .remove(0);
    server.delivery_id = delivery.id;
    server.delivery_version = delivery.version;
    let (posted_order, _) = server
        .db
        .list_sales_orders(server.tenant_id)
        .await
        .unwrap()
        .into_iter()
        .find(|(order, _)| order.id == server.sales_order_id)
        .unwrap();
    assert_eq!(posted_order.status.as_code(), "delivered");
    server
}

#[tokio::test]
async fn printing_http_requires_bearer_and_print_permission_on_every_action() {
    let server = spawn_server().await;
    let prepare_body = delivery_prepare_body(&server);
    for token in [None, Some("invalid-session-token")] {
        let response = request(
            &server,
            "POST",
            "/api/v1/print/jobs",
            token,
            None,
            Some(prepare_body.clone()),
        )
        .await;
        assert_eq!(response.status, 401, "{response:?}");
    }
    let no_bearer_list = request(&server, "GET", "/api/v1/print/jobs", None, None, None).await;
    assert_eq!(no_bearer_list.status, 401, "{no_bearer_list:?}");

    let denied_prepare = request(
        &server,
        "POST",
        "/api/v1/print/jobs",
        Some(&server.denied_token),
        None,
        Some(prepare_body),
    )
    .await;
    assert_eq!(denied_prepare.status, 403, "{denied_prepare:?}");
    let denied_list = request(
        &server,
        "GET",
        "/api/v1/print/jobs",
        Some(&server.denied_token),
        None,
        None,
    )
    .await;
    assert_eq!(denied_list.status, 403, "{denied_list:?}");

    let prepared = prepare(&server).await;
    assert_eq!(prepared.status, 200, "{prepared:?}");
    let job_id = id(&prepared.body["id"]);
    let denied_get = request(
        &server,
        "GET",
        &format!("/api/v1/print/jobs/{job_id}"),
        Some(&server.denied_token),
        None,
        None,
    )
    .await;
    assert_eq!(denied_get.status, 403, "{denied_get:?}");
    for (action, body) in [
        ("begin", begin_body(version(&prepared.body))),
        ("spooled", spooled_body(version(&prepared.body))),
        ("fail", fail_body(version(&prepared.body))),
        ("exported", exported_body(version(&prepared.body))),
        ("retry", begin_body(version(&prepared.body))),
        ("cancel", cancel_body(version(&prepared.body))),
    ] {
        let response = request(
            &server,
            "POST",
            &format!("/api/v1/print/jobs/{job_id}/{action}"),
            Some(&server.denied_token),
            None,
            Some(body),
        )
        .await;
        assert_eq!(response.status, 403, "{action}: {response:?}");
    }
    let unchanged = request(
        &server,
        "GET",
        &format!("/api/v1/print/jobs/{job_id}"),
        Some(&server.manager_token),
        None,
        None,
    )
    .await;
    assert_eq!(unchanged.status, 200, "{unchanged:?}");
    assert_eq!(unchanged.body, prepared.body);
}

#[tokio::test]
async fn printing_http_lifecycle_renders_spools_and_exports_a_posted_delivery() {
    let server = spawn_server().await;
    let business_before = business_state(&server).await;
    let prepared = prepare(&server).await;
    assert_eq!(prepared.status, 200, "{prepared:?}");
    assert_eq!(prepared.body["status"], "prepared");
    assert_eq!(prepared.body["version"], 1);
    assert_eq!(
        prepared.body["snapshot"]["document"]["source_type"],
        "sales_delivery"
    );
    assert_eq!(
        prepared.body["snapshot"]["redacted_dto"]["document"]["status"],
        "posted"
    );
    let job_id = id(&prepared.body["id"]);
    let job_path = format!("/api/v1/print/jobs/{job_id}");

    let fetched = request(
        &server,
        "GET",
        &job_path,
        Some(&server.manager_token),
        None,
        None,
    )
    .await;
    assert_eq!(fetched.status, 200, "{fetched:?}");
    assert_eq!(fetched.body, prepared.body);

    let early_spool = request(
        &server,
        "POST",
        &format!("{job_path}/spooled"),
        Some(&server.manager_token),
        None,
        Some(spooled_body(1)),
    )
    .await;
    assert_eq!(early_spool.status, 409, "{early_spool:?}");
    let early_fail = request(
        &server,
        "POST",
        &format!("{job_path}/fail"),
        Some(&server.manager_token),
        None,
        Some(fail_body(1)),
    )
    .await;
    assert_eq!(early_fail.status, 409, "{early_fail:?}");

    let rendering = request(
        &server,
        "POST",
        &format!("{job_path}/begin"),
        Some(&server.manager_token),
        None,
        Some(begin_body(1)),
    )
    .await;
    assert_eq!(rendering.status, 200, "{rendering:?}");
    assert_eq!(rendering.body["status"], "rendering");
    assert_eq!(rendering.body["version"], 2);
    assert_eq!(rendering.body["attempts"].as_array().unwrap().len(), 1);
    let stale_begin = request(
        &server,
        "POST",
        &format!("{job_path}/begin"),
        Some(&server.manager_token),
        None,
        Some(begin_body(1)),
    )
    .await;
    assert_eq!(stale_begin.status, 409, "{stale_begin:?}");
    let repeated_begin = request(
        &server,
        "POST",
        &format!("{job_path}/begin"),
        Some(&server.manager_token),
        None,
        Some(begin_body(2)),
    )
    .await;
    assert_eq!(repeated_begin.status, 409, "{repeated_begin:?}");

    let spooled = request(
        &server,
        "POST",
        &format!("{job_path}/spooled"),
        Some(&server.manager_token),
        None,
        Some(spooled_body(2)),
    )
    .await;
    assert_eq!(spooled.status, 200, "{spooled:?}");
    assert_eq!(spooled.body["status"], "spooled");
    assert_eq!(spooled.body["version"], 3);
    assert_eq!(spooled.body["attempts"][0]["status"], "spooled");
    assert_eq!(spooled.body["attempts"][0]["pages"], 2);
    assert_eq!(spooled.body["attempts"][0]["output_sha256"], OUTPUT_SHA256);

    let exported = request(
        &server,
        "POST",
        &format!("{job_path}/exported"),
        Some(&server.manager_token),
        Some("print-http-export"),
        Some(exported_body(3)),
    )
    .await;
    assert_eq!(exported.status, 200, "{exported:?}");
    assert_eq!(exported.body, spooled.body);
    let export_replay = request(
        &server,
        "POST",
        &format!("{job_path}/exported"),
        Some(&server.manager_token),
        Some("print-http-export"),
        Some(exported_body(3)),
    )
    .await;
    assert_eq!(export_replay.status, 200, "{export_replay:?}");
    assert_eq!(export_replay.body, exported.body);
    let export_mismatch = request(
        &server,
        "POST",
        &format!("{job_path}/exported"),
        Some(&server.manager_token),
        Some("print-http-export"),
        Some(json!({ "expected_version": 3, "output_sha256": "c".repeat(64) })),
    )
    .await;
    assert_eq!(export_mismatch.status, 409, "{export_mismatch:?}");
    let stale_export = request(
        &server,
        "POST",
        &format!("{job_path}/exported"),
        Some(&server.manager_token),
        None,
        Some(exported_body(4)),
    )
    .await;
    assert_eq!(stale_export.status, 409, "{stale_export:?}");
    for (action, body) in [
        ("begin", begin_body(3)),
        ("spooled", spooled_body(3)),
        ("retry", begin_body(3)),
        ("cancel", cancel_body(3)),
    ] {
        let response = request(
            &server,
            "POST",
            &format!("{job_path}/{action}"),
            Some(&server.manager_token),
            None,
            Some(body),
        )
        .await;
        assert_eq!(response.status, 409, "{action}: {response:?}");
    }

    let final_job = request(
        &server,
        "GET",
        &job_path,
        Some(&server.manager_token),
        None,
        None,
    )
    .await;
    assert_eq!(final_job.status, 200, "{final_job:?}");
    assert_eq!(final_job.body, spooled.body);
    let audits = server
        .db
        .list_audit_events(server.tenant_id, "print_job", job_id)
        .await
        .unwrap();
    assert_eq!(audits.len(), 4);
    assert!(audits.iter().any(|event| {
        event.action == "document.print.exported"
            && event.detail["output_sha256"].as_str() == Some(OUTPUT_SHA256)
    }));
    assert_eq!(business_state(&server).await, business_before);

    sqlx::query("UPDATE print_jobs SET version = version + 1 WHERE id = ?")
        .bind(job_id)
        .execute(&server.pool)
        .await
        .unwrap();
    let export_replay_after_change = request(
        &server,
        "POST",
        &format!("{job_path}/exported"),
        Some(&server.manager_token),
        Some("print-http-export"),
        Some(exported_body(3)),
    )
    .await;
    assert_eq!(
        export_replay_after_change.status, 200,
        "{export_replay_after_change:?}"
    );
    assert_eq!(export_replay_after_change.body, exported.body);
    let audits_after_replay = server
        .db
        .list_audit_events(server.tenant_id, "print_job", job_id)
        .await
        .unwrap();
    assert_eq!(audits_after_replay.len(), 4);
}

#[tokio::test]
async fn printing_http_failure_retry_and_cancel_do_not_change_posted_business() {
    let server = spawn_server().await;
    let business_before = business_state(&server).await;
    let prepared = prepare(&server).await;
    assert_eq!(prepared.status, 200, "{prepared:?}");
    let job_id = id(&prepared.body["id"]);
    let job_path = format!("/api/v1/print/jobs/{job_id}");
    let rendering = request(
        &server,
        "POST",
        &format!("{job_path}/begin"),
        Some(&server.manager_token),
        None,
        Some(begin_body(1)),
    )
    .await;
    assert_eq!(rendering.status, 200, "{rendering:?}");

    let failed = request(
        &server,
        "POST",
        &format!("{job_path}/fail"),
        Some(&server.manager_token),
        None,
        Some(fail_body(2)),
    )
    .await;
    assert_eq!(failed.status, 200, "{failed:?}");
    assert_eq!(failed.body["status"], "failed");
    assert_eq!(failed.body["version"], 3);
    assert_eq!(failed.body["attempts"][0]["status"], "failed");
    assert_eq!(
        failed.body["attempts"][0]["error"]["code"],
        "DEVICE_OFFLINE"
    );
    assert_eq!(business_state(&server).await, business_before);

    let retried = request(
        &server,
        "POST",
        &format!("{job_path}/retry"),
        Some(&server.manager_token),
        None,
        Some(begin_body(3)),
    )
    .await;
    assert_eq!(retried.status, 200, "{retried:?}");
    assert_eq!(retried.body["status"], "rendering");
    assert_eq!(retried.body["version"], 4);
    assert_eq!(retried.body["attempts"].as_array().unwrap().len(), 2);
    assert_eq!(retried.body["snapshot"], prepared.body["snapshot"]);
    assert_eq!(business_state(&server).await, business_before);

    let cancelled = request(
        &server,
        "POST",
        &format!("{job_path}/cancel"),
        Some(&server.manager_token),
        None,
        Some(cancel_body(4)),
    )
    .await;
    assert_eq!(cancelled.status, 200, "{cancelled:?}");
    assert_eq!(cancelled.body["status"], "cancelled");
    assert_eq!(cancelled.body["version"], 5);
    assert_eq!(cancelled.body["attempts"][0]["status"], "failed");
    assert_eq!(cancelled.body["attempts"][1]["status"], "cancelled");
    assert_eq!(business_state(&server).await, business_before);
    for (action, body) in [
        ("begin", begin_body(5)),
        ("spooled", spooled_body(5)),
        ("retry", begin_body(5)),
        ("cancel", cancel_body(5)),
    ] {
        let response = request(
            &server,
            "POST",
            &format!("{job_path}/{action}"),
            Some(&server.manager_token),
            None,
            Some(body),
        )
        .await;
        assert_eq!(response.status, 409, "{action}: {response:?}");
    }

    let second = prepare(&server).await;
    assert_eq!(second.status, 200, "{second:?}");
    let second_id = id(&second.body["id"]);
    let second_path = format!("/api/v1/print/jobs/{second_id}");
    let cancelled_prepared = request(
        &server,
        "POST",
        &format!("{second_path}/cancel"),
        Some(&server.manager_token),
        None,
        Some(cancel_body(1)),
    )
    .await;
    assert_eq!(cancelled_prepared.status, 200, "{cancelled_prepared:?}");
    assert_eq!(cancelled_prepared.body["status"], "cancelled");
    assert_eq!(cancelled_prepared.body["version"], 2);
    let begin_cancelled = request(
        &server,
        "POST",
        &format!("{second_path}/begin"),
        Some(&server.manager_token),
        None,
        Some(begin_body(2)),
    )
    .await;
    assert_eq!(begin_cancelled.status, 409, "{begin_cancelled:?}");
    assert_eq!(business_state(&server).await, business_before);
}

#[tokio::test]
async fn printing_http_rejects_wrong_unknown_cross_organization_and_unsupported_sources() {
    let server = spawn_server().await;
    for (source_type, source_id, source_version, expected_status) in [
        (
            "sales_delivery",
            server.sales_order_id,
            server.delivery_version,
            404,
        ),
        (
            "sales_order",
            server.delivery_id,
            server.delivery_version,
            404,
        ),
        ("sales_delivery", Uuid::new_v4(), 1, 404),
        (
            "sales_delivery",
            server.other_organization_delivery_id,
            server.other_organization_delivery_version,
            409,
        ),
        (
            "sales_delivery",
            server.delivery_id,
            server.delivery_version + 1,
            409,
        ),
        (
            "sales_quote",
            server.delivery_id,
            server.delivery_version,
            404,
        ),
    ] {
        let response = request(
            &server,
            "POST",
            "/api/v1/print/jobs",
            Some(&server.manager_token),
            None,
            Some(prepare_body(source_type, source_id, source_version)),
        )
        .await;
        assert_eq!(
            response.status, expected_status,
            "{source_type} {source_id}: {response:?}"
        );
    }
    let unknown_job = request(
        &server,
        "GET",
        &format!("/api/v1/print/jobs/{}", Uuid::new_v4()),
        Some(&server.manager_token),
        None,
        None,
    )
    .await;
    assert_eq!(unknown_job.status, 404, "{unknown_job:?}");
    let jobs = request(
        &server,
        "GET",
        "/api/v1/print/jobs",
        Some(&server.manager_token),
        None,
        None,
    )
    .await;
    assert_eq!(jobs.status, 200, "{jobs:?}");
    assert!(jobs.body.as_array().unwrap().is_empty());
}

#[tokio::test]
async fn printing_http_prepare_replay_with_same_idempotency_key_returns_same_job() {
    let server = spawn_server().await;
    let body = delivery_prepare_body(&server);
    let first = request(
        &server,
        "POST",
        "/api/v1/print/jobs",
        Some(&server.manager_token),
        Some("print-http-prepare-replay"),
        Some(body.clone()),
    )
    .await;
    assert_eq!(first.status, 200, "{first:?}");
    sqlx::query("UPDATE sales_deliveries SET version = version + 1 WHERE id = ?")
        .bind(server.delivery_id)
        .execute(&server.pool)
        .await
        .unwrap();
    let replay = request(
        &server,
        "POST",
        "/api/v1/print/jobs",
        Some(&server.manager_token),
        Some("print-http-prepare-replay"),
        Some(body.clone()),
    )
    .await;
    assert_eq!(replay.status, 200, "{replay:?}");
    assert_eq!(id(&replay.body["id"]), id(&first.body["id"]));
    assert_eq!(replay.body, first.body);

    let mut changed_body = body.clone();
    changed_body["terminal_id"] = json!("PRINT-HTTP-02");
    let mismatch = request(
        &server,
        "POST",
        "/api/v1/print/jobs",
        Some(&server.manager_token),
        Some("print-http-prepare-replay"),
        Some(changed_body),
    )
    .await;
    assert_eq!(mismatch.status, 409, "{mismatch:?}");

    let other_user = login(&server, "print-admin").await;
    let cross_user = request(
        &server,
        "POST",
        "/api/v1/print/jobs",
        Some(&other_user),
        Some("print-http-prepare-replay"),
        Some(body),
    )
    .await;
    assert_eq!(cross_user.status, 409, "{cross_user:?}");

    let jobs = request(
        &server,
        "GET",
        &format!(
            "/api/v1/print/jobs?source_type=sales_delivery&source_id={}",
            server.delivery_id
        ),
        Some(&server.manager_token),
        None,
        None,
    )
    .await;
    assert_eq!(jobs.status, 200, "{jobs:?}");
    assert_eq!(jobs.body.as_array().unwrap().len(), 1);
    let job_id = id(&first.body["id"]);
    let audits = server
        .db
        .list_audit_events(server.tenant_id, "print_job", job_id)
        .await
        .unwrap();
    assert_eq!(audits.len(), 1);
    assert_eq!(audits[0].action, "document.print.prepared");
}
