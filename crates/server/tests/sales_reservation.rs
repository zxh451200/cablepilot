//! 真实 Axum router + SQLite 的销售订单预留生命周期接口测试。
//! 使用临时文件 SQLite，并通过独立连接核对审计操作人，不依赖外部数据库环境变量。

use cablepilot_core::ai::AiToolRegistry;
use cablepilot_core::domain::identity::{permission, AuthContext, AuthorizationPolicy, NewUser};
use cablepilot_core::domain::ids::new_id;
use cablepilot_core::domain::inventory::{BalanceKey, InventoryBalance};
use cablepilot_core::domain::partner::PartnerType;
use cablepilot_core::domain::quote::NewQuoteLine;
use cablepilot_core::domain::reel::QualityStatus;
use cablepilot_core::domain::sales::{NewSalesOrderLine, NewSalesReturnLine};
use cablepilot_core::export::ExportService;
use cablepilot_core::repository::Database;
use cablepilot_core::services::inventory::ReceiveReelCommand;
use cablepilot_core::services::{
    AttachmentService, FinanceService, FulfillmentService, IdentityService, InventoryService,
    PartnerService, PurchaseService, QualityService, SalesService, SetupService,
};
use cablepilot_server::routes::router;
use cablepilot_server::state::AppState;
use cablepilot_storage::{FileSystemAttachmentStore, SqliteDatabase};
use serde_json::{json, Value};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::SqlitePool;
use std::net::SocketAddr;
use std::sync::Arc;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use uuid::Uuid;

const PASSWORD: &str = "correct-password";

struct TestServer {
    addr: SocketAddr,
    db: Arc<SqliteDatabase>,
    audit_pool: SqlitePool,
    tenant_id: Uuid,
    organization_id: Uuid,
    sales_id: Uuid,
    sales_token: String,
    admin_id: Uuid,
    admin_token: String,
    manager_id: Uuid,
    manager_token: String,
    warehouse_token: String,
    sku_id: Uuid,
    quantity_sku_id: Uuid,
    customer_id: Uuid,
    warehouse_id: Uuid,
    reel_id: Uuid,
    _db_dir: TempDir,
    _attachment_dir: TempDir,
}

#[derive(Debug)]
struct Response {
    status: u16,
    body: Value,
}

struct Order {
    id: Uuid,
    line_id: Uuid,
    version: i64,
}

async fn spawn_server() -> TestServer {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::ERROR)
        .try_init();
    let db_dir = tempfile::tempdir().unwrap();
    let db_path = db_dir.path().join("sales-reservation.sqlite");
    let db = Arc::new(SqliteDatabase::open(&db_path).await.unwrap());
    let audit_pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(&db_path)
                .create_if_missing(false),
        )
        .await
        .unwrap();
    let setup = SetupService::new(db.clone());
    let company = setup.create_company("销售预留路由测试公司").await.unwrap();
    let warehouse = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
    let sku = setup
        .create_sku(company.tenant_id, "SO-RESERVE-SKU", "预留测试电缆", true)
        .await
        .unwrap();
    let quantity_sku = setup
        .create_sku(company.tenant_id, "SO-QUANTITY-SKU", "非盘号配件", false)
        .await
        .unwrap();
    let mut quantity_balance = InventoryBalance::empty(BalanceKey {
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        warehouse_id: warehouse.id,
        location_id: None,
        sku_id: quantity_sku.id,
        reel_id: None,
        lot_code: None,
        quality_status: QualityStatus::Released.as_code().into(),
    });
    quantity_balance
        .apply(rust_decimal::Decimal::from(10))
        .unwrap();
    let mut tx = db.begin().await.unwrap();
    tx.save_balance(&quantity_balance).await.unwrap();
    tx.commit().await.unwrap();
    let partners = PartnerService::new(db.clone());
    let customer = partners
        .create_partner(
            company.tenant_id,
            "CUST-RESERVE",
            PartnerType::Customer,
            "预留测试客户",
            "预留客户",
            None,
            None,
            None,
            7,
            rust_decimal::Decimal::ZERO,
        )
        .await
        .unwrap();

    let identity = IdentityService::new(db.clone());
    identity
        .seed_default_roles(company.tenant_id)
        .await
        .unwrap();
    let admin = identity
        .create_user(
            company.tenant_id,
            NewUser {
                login_name: "admin".into(),
                display_name: "管理员".into(),
                password: Some(PASSWORD.into()),
            },
            &["admin"],
        )
        .await
        .unwrap();
    let sales = identity
        .create_user(
            company.tenant_id,
            NewUser {
                login_name: "sales".into(),
                display_name: "销售员".into(),
                password: Some(PASSWORD.into()),
            },
            &["sales"],
        )
        .await
        .unwrap();
    let manager = identity
        .create_user(
            company.tenant_id,
            NewUser {
                login_name: "manager".into(),
                display_name: "销售经理".into(),
                password: Some(PASSWORD.into()),
            },
            &["manager"],
        )
        .await
        .unwrap();
    identity
        .create_user(
            company.tenant_id,
            NewUser {
                login_name: "warehouse".into(),
                display_name: "仓管员".into(),
                password: Some(PASSWORD.into()),
            },
            &["warehouse"],
        )
        .await
        .unwrap();

    // 保留既有交付金额契约，同时给销售角色显式开放退货/交付范围；
    // 敏感字段仍由独立回归覆盖默认拒绝与 Explicit Deny。
    sqlx::query(
        "INSERT INTO authorization_fields \
         (tenant_id, subject_type, subject_id, field_code, effect) \
         VALUES (?, 'user', ?, 'finance.amount', 'allow')",
    )
    .bind(company.tenant_id)
    .bind(sales.id)
    .execute(&audit_pool)
    .await
    .unwrap();
    for resource in ["sales_return", "sales_delivery"] {
        sqlx::query(
            "INSERT INTO authorization_scopes \
             (tenant_id, subject_type, subject_id, resource_code, scope_type, scope_key, effect) \
             VALUES (?, 'user', ?, ?, 'tenant', '', 'allow')",
        )
        .bind(company.tenant_id)
        .bind(sales.id)
        .bind(resource)
        .execute(&audit_pool)
        .await
        .unwrap();
    }

    let inventory = InventoryService::new(db.clone());
    let reel = inventory
        .receive_reel(ReceiveReelCommand {
            tenant_id: company.tenant_id,
            organization_id: company.organization_id,
            warehouse_id: warehouse.id,
            location_id: None,
            sku_id: sku.id,
            reel_code: "R-SO-RESERVE-001".into(),
            lot_code: Some("LOT-RESERVE".into()),
            length_m: rust_decimal::Decimal::from(100),
            cost_value: rust_decimal::Decimal::from(1000),
            quality_status: QualityStatus::Released,
            receipt_id: new_id(),
            line_no: 1,
            idempotency_key: "receive-so-reserve-fixture".into(),
            actor_user_id: Some(admin.id),
        })
        .await
        .unwrap()
        .reel;

    let attachment_dir = tempfile::tempdir().unwrap();
    let attachment_objects = Arc::new(
        FileSystemAttachmentStore::new(attachment_dir.path())
            .await
            .unwrap(),
    );
    let state = AppState {
        company: company.clone(),
        setup,
        inventory: InventoryService::new(db.clone()),
        fulfillment: FulfillmentService::new(db.clone(), InventoryService::new(db.clone())),
        shipments: cablepilot_core::services::ShipmentService::new(db.clone()),
        partners,
        purchase: PurchaseService::new(db.clone(), InventoryService::new(db.clone())),
        sales: SalesService::new(db.clone(), InventoryService::new(db.clone())),
        finance: FinanceService::new(db.clone()),
        quality: QualityService::new(db.clone()),
        attachments: AttachmentService::new(db.clone(), attachment_objects),
        upload_slots: Arc::new(tokio::sync::Semaphore::new(2)),
        ai_tools: AiToolRegistry::new(db.clone()),
        export: ExportService::new(db.clone()),
        export_dir: std::env::temp_dir().to_string_lossy().into_owned(),
        identity: identity.clone(),
        bootstrap_token: None,
        bootstrap_context: AuthContext {
            tenant_id: company.tenant_id,
            user_id: admin.id,
            display_name: "测试管理员".into(),
            permissions: permission::ALL.iter().map(|p| p.to_string()).collect(),
            authorization: AuthorizationPolicy::unrestricted(),
            team_ids: Vec::new(),
        },
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router(state)).await.unwrap();
    });

    let server = TestServer {
        addr,
        db,
        audit_pool,
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        sales_id: sales.id,
        sales_token: String::new(),
        admin_id: admin.id,
        admin_token: String::new(),
        manager_id: manager.id,
        manager_token: String::new(),
        warehouse_token: String::new(),
        sku_id: sku.id,
        quantity_sku_id: quantity_sku.id,
        customer_id: customer.id,
        warehouse_id: warehouse.id,
        reel_id: reel.id,
        _db_dir: db_dir,
        _attachment_dir: attachment_dir,
    };
    TestServer {
        sales_token: login(&server, "sales").await,
        admin_token: login(&server, "admin").await,
        manager_token: login(&server, "manager").await,
        warehouse_token: login(&server, "warehouse").await,
        ..server
    }
}

async fn login(server: &TestServer, login_name: &str) -> String {
    let response = request(
        server,
        "POST",
        "/api/v1/auth/login",
        None,
        &[],
        Some(json!({ "login_name": login_name, "password": PASSWORD })),
    )
    .await;
    assert_eq!(response.status, 200, "{response:?}");
    response.body["token"].as_str().unwrap().to_string()
}

async fn request(
    server: &TestServer,
    method: &str,
    path: &str,
    token: Option<&str>,
    extra_headers: &[(&str, &str)],
    body: Option<Value>,
) -> Response {
    let body = body.map(|value| value.to_string()).unwrap_or_default();
    let mut stream = tokio::net::TcpStream::connect(server.addr).await.unwrap();
    let mut headers = format!("Host: {}\r\nConnection: close\r\n", server.addr);
    if let Some(token) = token {
        headers.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    for (name, value) in extra_headers {
        headers.push_str(&format!("{name}: {value}\r\n"));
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
    let header_end = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("HTTP headers");
    let header_text = std::str::from_utf8(&raw[..header_end]).unwrap();
    let status = header_text
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let body = if raw[header_end + 4..].is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&raw[header_end + 4..]).unwrap()
    };
    Response { status, body }
}

async fn create_order_for_sku(server: &TestServer, sku_id: Uuid, ordered_qty: &str) -> Order {
    create_order_as(server, &server.sales_token, sku_id, ordered_qty).await
}

async fn create_order_as(
    server: &TestServer,
    token: &str,
    sku_id: Uuid,
    ordered_qty: &str,
) -> Order {
    let response = request(
        server,
        "POST",
        "/api/v1/sales/orders",
        Some(token),
        &[],
        Some(json!({
            "customer_id": server.customer_id,
            "warehouse_id": server.warehouse_id,
            "lines": [{
                "sku_id": sku_id,
                "ordered_qty": ordered_qty,
                "unit_price": "12.5"
            }]
        })),
    )
    .await;
    assert_eq!(response.status, 200, "{response:?}");
    Order {
        id: Uuid::parse_str(response.body[0]["id"].as_str().unwrap()).unwrap(),
        line_id: Uuid::parse_str(response.body[1][0]["id"].as_str().unwrap()).unwrap(),
        version: response.body[0]["version"].as_i64().unwrap(),
    }
}

async fn create_order(server: &TestServer, ordered_qty: &str) -> Order {
    create_order_for_sku(server, server.sku_id, ordered_qty).await
}

async fn confirm_order(server: &TestServer, order: &Order) {
    confirm_order_as(server, &server.sales_token, order).await
}

async fn confirm_order_as(server: &TestServer, token: &str, order: &Order) {
    let response = request(
        server,
        "POST",
        &format!("/api/v1/sales/orders/{}/confirm", order.id),
        Some(token),
        &[],
        Some(json!({ "expected_version": order.version })),
    )
    .await;
    assert_eq!(response.status, 200, "{response:?}");
    assert_eq!(response.body["status"], "confirmed");
}

async fn current_order(server: &TestServer, order_id: Uuid) -> Value {
    let response = request(
        server,
        "GET",
        "/api/v1/sales/orders",
        Some(&server.sales_token),
        &[],
        None,
    )
    .await;
    assert_eq!(response.status, 200, "{response:?}");
    response
        .body
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry[0]["id"] == json!(order_id))
        .unwrap()
        .clone()
}

async fn current_order_version(server: &TestServer, order_id: Uuid) -> i64 {
    current_order(server, order_id).await[0]["version"]
        .as_i64()
        .unwrap()
}

async fn reserve(server: &TestServer, order: &Order, quantity: &str, key: &str) -> Response {
    request(
        server,
        "POST",
        &format!("/api/v1/sales/orders/{}/reservations", order.id),
        Some(&server.sales_token),
        &[("Idempotency-Key", key)],
        Some(json!({
            "line_id": order.line_id,
            "reel_id": server.reel_id,
            "quantity": quantity,
            "allocation_rule": "specified_reel"
        })),
    )
    .await
}

async fn list_reservations(server: &TestServer, order: &Order) -> Response {
    request(
        server,
        "GET",
        &format!("/api/v1/sales/orders/{}/reservations", order.id),
        Some(&server.sales_token),
        &[],
        None,
    )
    .await
}

fn decimal_text(value: &Value) -> String {
    value
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| value.to_string())
}

async fn reel_reserved(server: &TestServer) -> String {
    server
        .db
        .get_reel(
            // 盘号查询必须带租户；测试服务器只包含一个账套。
            server.db.find_company().await.unwrap().unwrap().tenant_id,
            server.reel_id,
        )
        .await
        .unwrap()
        .unwrap()
        .reserved_length
        .value()
        .to_string()
}

async fn quantity_balance(server: &TestServer) -> InventoryBalance {
    server
        .db
        .get_balance(&BalanceKey {
            tenant_id: server.tenant_id,
            organization_id: server.organization_id,
            warehouse_id: server.warehouse_id,
            location_id: None,
            sku_id: server.quantity_sku_id,
            reel_id: None,
            lot_code: None,
            quality_status: QualityStatus::Released.as_code().into(),
        })
        .await
        .unwrap()
        .unwrap()
}

async fn reserve_quantity(
    server: &TestServer,
    order: &Order,
    quantity: &str,
    key: &str,
) -> Response {
    request(
        server,
        "POST",
        &format!("/api/v1/sales/orders/{}/reservations", order.id),
        Some(&server.sales_token),
        &[("Idempotency-Key", key)],
        Some(json!({
            "line_id": order.line_id,
            "reel_id": null,
            "quantity": quantity,
            "allocation_rule": "manual"
        })),
    )
    .await
}

async fn deliver_quantity(
    server: &TestServer,
    order: &Order,
    quantity: Option<&str>,
    key: &str,
) -> Response {
    deliver_quantity_as(server, &server.sales_token, order, quantity, key).await
}

async fn deliver_quantity_as(
    server: &TestServer,
    token: &str,
    order: &Order,
    quantity: Option<&str>,
    key: &str,
) -> Response {
    let mut body = json!({ "mode": "quantity" });
    if let Some(quantity) = quantity {
        body["quantity"] = json!(quantity);
    }
    request(
        server,
        "POST",
        &format!(
            "/api/v1/sales/orders/{}/lines/{}/deliver",
            order.id, order.line_id
        ),
        Some(token),
        &[("Idempotency-Key", key)],
        Some(body),
    )
    .await
}

async fn create_return_from_delivery(
    server: &TestServer,
    token: &str,
    delivery_line_id: Uuid,
) -> Response {
    request(
        server,
        "POST",
        "/api/v1/sales/returns",
        Some(token),
        &[],
        Some(json!({
            "customer_id": server.customer_id,
            "warehouse_id": server.warehouse_id,
            "lines": [{
                "delivery_line_id": delivery_line_id,
                "return_qty": "1",
                "reason": "授权回归"
            }]
        })),
    )
    .await
}

async fn assert_audit_actor(server: &TestServer, action: &str, target_id: Uuid) {
    let actors: Vec<Option<Uuid>> = sqlx::query_scalar(
        "SELECT actor_user_id FROM audit_events \
         WHERE tenant_id = ? AND action = ? AND target_id = ? \
         ORDER BY occurred_at, id",
    )
    .bind(server.tenant_id)
    .bind(action)
    .bind(target_id)
    .fetch_all(&server.audit_pool)
    .await
    .unwrap();
    assert!(!actors.is_empty(), "缺少审计事件：{action}");
    for actor in actors {
        assert_eq!(actor, Some(server.sales_id), "审计操作人缺失：{action}");
    }
}

async fn assert_reel_event_actor(server: &TestServer, event_type: &str, order_id: Uuid) {
    let actors: Vec<Option<Uuid>> = sqlx::query_scalar(
        "SELECT actor_user_id FROM reel_events \
         WHERE tenant_id = ? AND reel_id = ? AND event_type = ? AND source_document_id = ? \
         ORDER BY occurred_at, id",
    )
    .bind(server.tenant_id)
    .bind(server.reel_id)
    .bind(event_type)
    .bind(order_id)
    .fetch_all(&server.audit_pool)
    .await
    .unwrap();
    assert!(
        !actors.is_empty(),
        "缺少订单 {order_id} 的盘号事件：{event_type}"
    );
    for actor in actors {
        assert_eq!(
            actor,
            Some(server.sales_id),
            "盘号事件操作人缺失：{event_type}"
        );
    }
}

struct SalesFixture {
    quote_id: Uuid,
    order: Order,
    delivery_id: Uuid,
    delivery_line_id: Uuid,
    return_id: Uuid,
    reservation_id: Uuid,
}

async fn add_scope_rule(
    server: &TestServer,
    user_id: Uuid,
    resource: &str,
    scope_type: &str,
    scope_key: Uuid,
    effect: &str,
) {
    sqlx::query(
        "INSERT INTO authorization_scopes \
         (tenant_id, subject_type, subject_id, resource_code, scope_type, scope_key, effect) \
         VALUES (?, 'user', ?, ?, ?, ?, ?)",
    )
    .bind(server.tenant_id)
    .bind(user_id)
    .bind(resource)
    .bind(scope_type)
    .bind(scope_key.to_string())
    .bind(effect)
    .execute(&server.audit_pool)
    .await
    .unwrap();
}

async fn add_field_rule(server: &TestServer, user_id: Uuid, field: &str, effect: &str) {
    sqlx::query(
        "INSERT INTO authorization_fields \
         (tenant_id, subject_type, subject_id, field_code, effect) \
         VALUES (?, 'user', ?, ?, ?)",
    )
    .bind(server.tenant_id)
    .bind(user_id)
    .bind(field)
    .bind(effect)
    .execute(&server.audit_pool)
    .await
    .unwrap();
}

async fn create_sales_fixture(server: &TestServer, token: &str, key: &str) -> SalesFixture {
    let quote = request(
        server,
        "POST",
        "/api/v1/quotes",
        Some(token),
        &[],
        Some(json!({
            "customer_id": server.customer_id,
            "warehouse_id": server.warehouse_id,
            "lines": [{
                "sku_id": server.quantity_sku_id,
                "quoted_qty": "2",
                "unit_price": "12.5"
            }]
        })),
    )
    .await;
    assert_eq!(quote.status, 200, "{quote:?}");
    let quote_id = Uuid::parse_str(quote.body[0]["id"].as_str().unwrap()).unwrap();

    let order = create_order_as(server, token, server.quantity_sku_id, "3").await;
    confirm_order_as(server, token, &order).await;
    let reservation = request(
        server,
        "POST",
        &format!("/api/v1/sales/orders/{}/reservations", order.id),
        Some(token),
        &[("Idempotency-Key", &format!("{key}-reservation"))],
        Some(json!({
            "line_id": order.line_id,
            "reel_id": null,
            "quantity": "1",
            "allocation_rule": "manual"
        })),
    )
    .await;
    assert_eq!(reservation.status, 200, "{reservation:?}");
    let reservation_id = Uuid::parse_str(reservation.body["id"].as_str().unwrap()).unwrap();
    let delivered = deliver_quantity_as(server, token, &order, Some("2"), key).await;
    assert_eq!(delivered.status, 200, "{delivered:?}");
    let deliveries = request(
        server,
        "GET",
        &format!("/api/v1/sales/deliveries?sales_order_id={}", order.id),
        Some(token),
        &[],
        None,
    )
    .await;
    assert_eq!(deliveries.status, 200, "{deliveries:?}");
    assert_eq!(deliveries.body.as_array().unwrap().len(), 1);
    let delivery_id = Uuid::parse_str(deliveries.body[0][0]["id"].as_str().unwrap()).unwrap();
    let delivery_line_id =
        Uuid::parse_str(deliveries.body[0][1][0]["id"].as_str().unwrap()).unwrap();
    let returned = create_return_from_delivery(server, token, delivery_line_id).await;
    assert_eq!(returned.status, 200, "{returned:?}");
    let return_id = Uuid::parse_str(returned.body[0]["id"].as_str().unwrap()).unwrap();
    SalesFixture {
        quote_id,
        order,
        delivery_id,
        delivery_line_id,
        return_id,
        reservation_id,
    }
}

async fn create_foreign_sales_fixture(server: &TestServer) -> SalesFixture {
    let organization_id = new_id();
    let warehouse_id = new_id();
    sqlx::query("INSERT INTO organizations (id, tenant_id, name) VALUES (?, ?, ?)")
        .bind(organization_id)
        .bind(server.tenant_id)
        .bind("同租户其他组织")
        .execute(&server.audit_pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO warehouses (id, tenant_id, organization_id, code, name) \
         VALUES (?, ?, ?, 'WH-FOREIGN', '其他组织仓库')",
    )
    .bind(warehouse_id)
    .bind(server.tenant_id)
    .bind(organization_id)
    .execute(&server.audit_pool)
    .await
    .unwrap();
    let mut balance = InventoryBalance::empty(BalanceKey {
        tenant_id: server.tenant_id,
        organization_id,
        warehouse_id,
        location_id: None,
        sku_id: server.quantity_sku_id,
        reel_id: None,
        lot_code: None,
        quality_status: QualityStatus::Released.as_code().into(),
    });
    balance.apply(rust_decimal::Decimal::from(10)).unwrap();
    let mut tx = server.db.begin().await.unwrap();
    tx.save_balance(&balance).await.unwrap();
    tx.commit().await.unwrap();

    let sales = SalesService::new(server.db.clone(), InventoryService::new(server.db.clone()));
    let (quote, _) = sales
        .quote_service()
        .create_quote(
            server.tenant_id,
            organization_id,
            server.customer_id,
            warehouse_id,
            vec![NewQuoteLine {
                sku_id: server.quantity_sku_id,
                quoted_qty: rust_decimal::Decimal::from(1),
                unit_price: rust_decimal::Decimal::from(20),
            }],
            None,
            None,
        )
        .await
        .unwrap();
    let (order, lines) = sales
        .create_order(
            server.tenant_id,
            organization_id,
            server.customer_id,
            warehouse_id,
            vec![NewSalesOrderLine {
                sku_id: server.quantity_sku_id,
                ordered_qty: rust_decimal::Decimal::from(3),
                unit_price: rust_decimal::Decimal::from(20),
            }],
            None,
        )
        .await
        .unwrap();
    sales
        .confirm_order(server.tenant_id, order.id, order.version)
        .await
        .unwrap();
    let reservation = sales
        .reserve_order_line_with_actor(
            server.tenant_id,
            order.id,
            lines[0].id,
            None,
            rust_decimal::Decimal::from(1),
            "manual".into(),
            "foreign-reservation-fixture",
            Some(server.admin_id),
        )
        .await
        .unwrap();
    sales
        .deliver_line_with_actor(
            server.tenant_id,
            order.id,
            lines[0].id,
            cablepilot_core::domain::sales::DeliveryMode::QuantityRequested {
                requested: rust_decimal::Decimal::from(1),
            },
            "foreign-delivery-fixture",
            Some(server.admin_id),
        )
        .await
        .unwrap();
    let (delivery, delivery_lines) = sales
        .list_deliveries(server.tenant_id, Some(order.id))
        .await
        .unwrap()
        .remove(0);
    let (returned, _) = sales
        .create_return(
            server.tenant_id,
            organization_id,
            server.customer_id,
            warehouse_id,
            vec![NewSalesReturnLine {
                delivery_line_id: delivery_lines[0].id,
                return_qty: rust_decimal::Decimal::from(1),
                reason: "跨组织授权夹具".into(),
            }],
            None,
        )
        .await
        .unwrap();
    SalesFixture {
        quote_id: quote.id,
        order: Order {
            id: order.id,
            line_id: lines[0].id,
            version: order.version,
        },
        delivery_id: delivery.id,
        delivery_line_id: delivery_lines[0].id,
        return_id: returned.id,
        reservation_id: reservation.id,
    }
}

fn known_id_requests(fixture: &SalesFixture) -> Vec<(&'static str, String, Option<Value>, bool)> {
    let action = json!({ "expected_version": 1 });
    let closure = json!({ "expected_version": fixture.order.version });
    let mut requests = Vec::new();
    for action_name in [
        "submit",
        "approve",
        "reject-approval",
        "send",
        "accept",
        "reject",
    ] {
        requests.push((
            "POST",
            format!("/api/v1/quotes/{}/{action_name}", fixture.quote_id),
            Some(action.clone()),
            false,
        ));
    }
    requests.push((
        "POST",
        format!("/api/v1/quotes/{}/convert-to-order", fixture.quote_id),
        None,
        true,
    ));
    for action_name in ["approve", "reject-approval", "confirm", "cancel", "close"] {
        requests.push((
            "POST",
            format!("/api/v1/sales/orders/{}/{action_name}", fixture.order.id),
            Some(closure.clone()),
            false,
        ));
    }
    requests.push((
        "GET",
        format!("/api/v1/sales/orders/{}/reservations", fixture.order.id),
        None,
        false,
    ));
    requests.push((
        "POST",
        format!("/api/v1/sales/orders/{}/reservations", fixture.order.id),
        Some(json!({
            "line_id": fixture.order.line_id,
            "reel_id": null,
            "quantity": "1",
            "allocation_rule": "manual"
        })),
        true,
    ));
    requests.push((
        "POST",
        format!(
            "/api/v1/sales/orders/{}/reservations/{}/release",
            fixture.order.id, fixture.reservation_id
        ),
        Some(json!({ "quantity": "1", "reason": "授权回归" })),
        true,
    ));
    requests.push((
        "POST",
        format!(
            "/api/v1/sales/orders/{}/lines/{}/deliver",
            fixture.order.id, fixture.order.line_id
        ),
        Some(json!({ "mode": "quantity", "quantity": "1" })),
        true,
    ));
    requests.push((
        "GET",
        format!("/api/v1/sales/returns/{}", fixture.return_id),
        None,
        false,
    ));
    for action_name in ["approve", "reject", "post", "cancel"] {
        let body = if action_name == "reject" {
            json!({ "expected_version": 1, "reason": "授权回归" })
        } else {
            action.clone()
        };
        requests.push((
            "POST",
            format!("/api/v1/sales/returns/{}/{action_name}", fixture.return_id),
            Some(body),
            action_name == "post",
        ));
    }
    requests
}

fn assert_no_sensitive_fields(value: &Value) {
    const FIELDS: &[&str] = &[
        "unit_cost",
        "original_unit_cost",
        "cost_amount",
        "returned_cost",
        "amount",
        "unit_price",
        "original_unit_price",
        "sales_amount",
        "returned_credit",
        "credit_amount",
    ];
    match value {
        Value::Object(object) => {
            for field in FIELDS {
                assert!(!object.contains_key(*field), "敏感字段泄露：{field}");
            }
            for child in object.values() {
                assert_no_sensitive_fields(child);
            }
        }
        Value::Array(items) => {
            for item in items {
                assert_no_sensitive_fields(item);
            }
        }
        _ => {}
    }
}

#[tokio::test]
async fn sales_reservation_lifecycle_guards_and_release_idempotency() {
    let server = spawn_server().await;
    let order = create_order(&server, "20").await;
    let other_order = create_order(&server, "20").await;
    confirm_order(&server, &order).await;
    confirm_order(&server, &other_order).await;
    let reservations_path = format!("/api/v1/sales/orders/{}/reservations", order.id);
    let reserve_body = json!({
        "line_id": order.line_id,
        "reel_id": server.reel_id,
        "quantity": "10",
        "allocation_rule": "specified_reel"
    });

    assert_eq!(
        request(
            &server,
            "POST",
            &reservations_path,
            None,
            &[("Idempotency-Key", "reserve-no-token")],
            Some(reserve_body.clone()),
        )
        .await
        .status,
        401
    );
    assert_eq!(
        request(
            &server,
            "POST",
            &reservations_path,
            Some(&server.warehouse_token),
            &[("Idempotency-Key", "reserve-no-permission")],
            Some(reserve_body.clone()),
        )
        .await
        .status,
        403
    );
    assert_eq!(
        request(
            &server,
            "POST",
            &reservations_path,
            Some(&server.sales_token),
            &[],
            Some(reserve_body.clone()),
        )
        .await
        .status,
        400
    );

    let reserved = reserve(&server, &order, "10", "reserve-order-line").await;
    assert_eq!(reserved.status, 200, "{reserved:?}");
    assert_eq!(reserved.body["status"], "active");
    assert_eq!(decimal_text(&reserved.body["reserved_qty"]), "10");
    assert_eq!(decimal_text(&reserved.body["fulfilled_qty"]), "0");
    assert_eq!(decimal_text(&reserved.body["released_qty"]), "0");
    assert_eq!(reserved.body["source_document_id"], json!(order.id));
    assert_eq!(reserved.body["source_line_id"], json!(order.line_id));
    assert_eq!(reserved.body["sku_id"], json!(server.sku_id));
    assert_eq!(reserved.body["warehouse_id"], json!(server.warehouse_id));
    assert_eq!(reserved.body["allocation_rule"], "specified_reel");
    assert_eq!(reserved.body["reel_id"], json!(server.reel_id));
    let reservation_id = Uuid::parse_str(reserved.body["id"].as_str().unwrap()).unwrap();
    assert_eq!(reel_reserved(&server).await, "10");
    assert_audit_actor(&server, "sales_order.reserved", reservation_id).await;
    assert_reel_event_actor(&server, "stock_reserved", order.id).await;
    assert_eq!(
        request(&server, "GET", &reservations_path, None, &[], None)
            .await
            .status,
        401
    );
    assert_eq!(
        request(
            &server,
            "GET",
            &reservations_path,
            Some(&server.warehouse_token),
            &[],
            None,
        )
        .await
        .status,
        403
    );
    assert_eq!(
        request(
            &server,
            "POST",
            &format!(
                "/api/v1/sales/orders/{}/reservations/{}/release",
                order.id, reservation_id
            ),
            Some(&server.warehouse_token),
            &[("Idempotency-Key", "release-no-permission")],
            Some(json!({ "quantity": "1", "reason": "无权限释放" })),
        )
        .await
        .status,
        403
    );

    let listed = list_reservations(&server, &order).await;
    assert_eq!(listed.status, 200, "{listed:?}");
    assert_eq!(listed.body.as_array().unwrap().len(), 1);
    assert_eq!(listed.body[0], reserved.body);

    let delivered = request(
        &server,
        "POST",
        &format!(
            "/api/v1/sales/orders/{}/lines/{}/deliver",
            order.id, order.line_id
        ),
        Some(&server.sales_token),
        &[("Idempotency-Key", "deliver-partial")],
        Some(json!({
            "mode": "zero_cut",
            "reel_id": server.reel_id,
            "planned_length_m": "4",
            "actual_length_m": "4",
            "loss_length_m": "0",
            "tolerance_m": "0"
        })),
    )
    .await;
    assert_eq!(delivered.status, 200, "{delivered:?}");
    assert_eq!(decimal_text(&delivered.body["delivered_qty"]), "4");
    assert_audit_actor(&server, "sales_order.delivered", order.id).await;
    assert_reel_event_actor(&server, "stock_reservation_fulfilled", order.id).await;

    let after_delivery = list_reservations(&server, &order).await;
    assert_eq!(after_delivery.status, 200, "{after_delivery:?}");
    assert_eq!(decimal_text(&after_delivery.body[0]["reserved_qty"]), "10");
    assert_eq!(decimal_text(&after_delivery.body[0]["fulfilled_qty"]), "4");
    assert_eq!(decimal_text(&after_delivery.body[0]["released_qty"]), "0");
    assert_eq!(after_delivery.body[0]["status"], "active");
    assert_eq!(reel_reserved(&server).await, "6");

    let release_path = format!(
        "/api/v1/sales/orders/{}/reservations/{}/release",
        other_order.id, reservation_id
    );
    let cross_order = request(
        &server,
        "POST",
        &release_path,
        Some(&server.sales_token),
        &[("Idempotency-Key", "cross-order-release")],
        Some(json!({ "quantity": "6", "reason": "跨订单释放必须失败" })),
    )
    .await;
    assert!(
        matches!(cross_order.status, 404 | 409 | 422),
        "{cross_order:?}"
    );
    assert_eq!(reel_reserved(&server).await, "6");

    let release_path = format!(
        "/api/v1/sales/orders/{}/reservations/{}/release",
        order.id, reservation_id
    );
    let release_body = json!({ "quantity": "6", "reason": "客户要求减少剩余数量" });
    assert_eq!(
        request(
            &server,
            "POST",
            &release_path,
            Some(&server.sales_token),
            &[],
            Some(release_body.clone()),
        )
        .await
        .status,
        400
    );
    let released = request(
        &server,
        "POST",
        &release_path,
        Some(&server.sales_token),
        &[("Idempotency-Key", "release-remaining")],
        Some(release_body.clone()),
    )
    .await;
    assert_eq!(released.status, 200, "{released:?}");
    assert_eq!(released.body["status"], "released");
    assert_eq!(decimal_text(&released.body["released_qty"]), "6");
    assert_eq!(released.body["id"], json!(reservation_id));
    assert_eq!(reel_reserved(&server).await, "0");
    assert_audit_actor(&server, "sales_order.reservation_released", reservation_id).await;
    assert_reel_event_actor(&server, "stock_reservation_released", order.id).await;

    let replay = request(
        &server,
        "POST",
        &release_path,
        Some(&server.sales_token),
        &[("Idempotency-Key", "release-remaining")],
        Some(release_body),
    )
    .await;
    assert_eq!(replay.status, 200, "{replay:?}");
    assert_eq!(replay.body, released.body);
    assert_eq!(reel_reserved(&server).await, "0");

    let final_list = list_reservations(&server, &order).await;
    assert_eq!(final_list.status, 200, "{final_list:?}");
    assert_eq!(final_list.body[0]["status"], "released");
    assert_eq!(decimal_text(&final_list.body[0]["fulfilled_qty"]), "4");
    assert_eq!(decimal_text(&final_list.body[0]["released_qty"]), "6");

    let expected_version = current_order_version(&server, order.id).await;
    let closed = request(
        &server,
        "POST",
        &format!("/api/v1/sales/orders/{}/close", order.id),
        Some(&server.sales_token),
        &[],
        Some(json!({ "expected_version": expected_version, "reason": "剩余数量经客户确认取消" })),
    )
    .await;
    assert_eq!(closed.status, 200, "{closed:?}");
    assert_eq!(closed.body["status"], "closed");
    assert_eq!(closed.body["version"], expected_version + 1);
    assert_audit_actor(&server, "sales_order.closed", order.id).await;
}

#[tokio::test]
async fn cancel_and_close_without_reason_remain_backward_compatible_and_release_stock() {
    let server = spawn_server().await;

    let cancelled = create_order(&server, "8").await;
    confirm_order(&server, &cancelled).await;
    let reservation = reserve(&server, &cancelled, "8", "reserve-before-cancel").await;
    assert_eq!(reservation.status, 200, "{reservation:?}");
    assert_eq!(reel_reserved(&server).await, "8");
    let expected_version = current_order_version(&server, cancelled.id).await;
    let response = request(
        &server,
        "POST",
        &format!("/api/v1/sales/orders/{}/cancel", cancelled.id),
        Some(&server.sales_token),
        &[],
        Some(json!({ "expected_version": expected_version })),
    )
    .await;
    assert_eq!(response.status, 200, "{response:?}");
    assert_eq!(response.body["status"], "cancelled");
    assert_eq!(response.body["version"], expected_version + 1);
    assert_eq!(reel_reserved(&server).await, "0");
    assert_audit_actor(&server, "sales_order.cancelled", cancelled.id).await;
    assert_reel_event_actor(&server, "stock_reservation_released", cancelled.id).await;
    let listed = list_reservations(&server, &cancelled).await;
    assert_eq!(listed.status, 200, "{listed:?}");
    assert_eq!(listed.body[0]["status"], "released");

    let closed = create_order(&server, "5").await;
    confirm_order(&server, &closed).await;
    let reservation = reserve(&server, &closed, "5", "reserve-before-close").await;
    assert_eq!(reservation.status, 200, "{reservation:?}");
    let expected_version = current_order_version(&server, closed.id).await;
    let response = request(
        &server,
        "POST",
        &format!("/api/v1/sales/orders/{}/close", closed.id),
        Some(&server.sales_token),
        &[],
        Some(json!({ "expected_version": expected_version })),
    )
    .await;
    assert_eq!(response.status, 200, "{response:?}");
    assert_eq!(response.body["status"], "closed");
    assert_eq!(response.body["version"], expected_version + 1);
    assert_eq!(reel_reserved(&server).await, "0");
    assert_audit_actor(&server, "sales_order.closed", closed.id).await;
    assert_reel_event_actor(&server, "stock_reservation_released", closed.id).await;
    let listed = list_reservations(&server, &closed).await;
    assert_eq!(listed.status, 200, "{listed:?}");
    assert_eq!(listed.body[0]["status"], "released");
}

#[tokio::test]
async fn quantity_delivery_http_contract_supports_requested_batches_and_legacy_remainder() {
    let server = spawn_server().await;
    let order = create_order_for_sku(&server, server.quantity_sku_id, "8").await;
    confirm_order(&server, &order).await;

    let initial_balance = quantity_balance(&server).await;
    assert_eq!(initial_balance.on_hand.to_string(), "10");
    assert_eq!(initial_balance.reserved.to_string(), "0");

    let reserved = reserve_quantity(&server, &order, "6", "quantity-http-reserve").await;
    assert_eq!(reserved.status, 200, "{reserved:?}");
    assert!(reserved.body["reel_id"].is_null());
    assert_eq!(decimal_text(&reserved.body["reserved_qty"]), "6");
    let reservation_id = Uuid::parse_str(reserved.body["id"].as_str().unwrap()).unwrap();
    assert_audit_actor(&server, "sales_order.reserved", reservation_id).await;
    let reserved_balance = quantity_balance(&server).await;
    assert_eq!(reserved_balance.on_hand.to_string(), "10");
    assert_eq!(reserved_balance.reserved.to_string(), "6");
    assert_eq!(reserved_balance.available().to_string(), "4");

    let delivered = deliver_quantity(&server, &order, Some("3"), "quantity-http-batch").await;
    assert_eq!(delivered.status, 200, "{delivered:?}");
    assert_eq!(decimal_text(&delivered.body["delivered_qty"]), "3");
    assert_eq!(decimal_text(&delivered.body["amount"]), "37.5");
    assert_audit_actor(&server, "sales_order.delivered", order.id).await;
    assert_audit_actor(&server, "inventory.quantity_issued", server.quantity_sku_id).await;

    let partially_delivered = current_order(&server, order.id).await;
    assert_eq!(partially_delivered[0]["status"], "partially_delivered");
    assert_eq!(
        decimal_text(&partially_delivered[1][0]["delivered_qty"]),
        "3"
    );
    let version_after_delivery = partially_delivered[0]["version"].as_i64().unwrap();
    let after_delivery = list_reservations(&server, &order).await;
    assert_eq!(after_delivery.status, 200, "{after_delivery:?}");
    assert_eq!(decimal_text(&after_delivery.body[0]["fulfilled_qty"]), "3");
    assert_eq!(decimal_text(&after_delivery.body[0]["reserved_qty"]), "6");
    assert_eq!(decimal_text(&after_delivery.body[0]["released_qty"]), "0");
    assert_eq!(after_delivery.body[0]["status"], "active");
    let partially_delivered_balance = quantity_balance(&server).await;
    assert_eq!(partially_delivered_balance.on_hand.to_string(), "7");
    assert_eq!(partially_delivered_balance.reserved.to_string(), "3");
    assert_eq!(partially_delivered_balance.available().to_string(), "4");

    let replay = deliver_quantity(&server, &order, Some("3"), "quantity-http-batch").await;
    assert_eq!(replay.status, 200, "{replay:?}");
    assert_eq!(replay.body, delivered.body);
    assert_eq!(
        current_order_version(&server, order.id).await,
        version_after_delivery
    );
    assert_eq!(quantity_balance(&server).await.on_hand.to_string(), "7");
    assert_eq!(quantity_balance(&server).await.reserved.to_string(), "3");

    // 省略 quantity 必须仍走旧 Quantity 语义：交付订单行全部剩余 5。
    let remainder = deliver_quantity(&server, &order, None, "quantity-http-remainder").await;
    assert_eq!(remainder.status, 200, "{remainder:?}");
    assert_eq!(decimal_text(&remainder.body["delivered_qty"]), "5");
    assert_eq!(decimal_text(&remainder.body["amount"]), "62.5");
    let completed = current_order(&server, order.id).await;
    assert_eq!(completed[0]["status"], "delivered");
    assert_eq!(decimal_text(&completed[1][0]["delivered_qty"]), "8");
    let completed_reservations = list_reservations(&server, &order).await;
    assert_eq!(
        completed_reservations.status, 200,
        "{completed_reservations:?}"
    );
    assert_eq!(
        decimal_text(&completed_reservations.body[0]["fulfilled_qty"]),
        "6"
    );
    assert_eq!(completed_reservations.body[0]["status"], "fulfilled");
    let completed_balance = quantity_balance(&server).await;
    assert_eq!(completed_balance.on_hand.to_string(), "2");
    assert_eq!(completed_balance.reserved.to_string(), "0");
    assert_eq!(completed_balance.available().to_string(), "2");
    assert_audit_actor(&server, "sales_order.delivered", order.id).await;
    assert_audit_actor(&server, "inventory.quantity_issued", server.quantity_sku_id).await;
}

#[tokio::test]
async fn quantity_delivery_http_rejects_invalid_batches_without_side_effects() {
    let server = spawn_server().await;
    let order = create_order_for_sku(&server, server.quantity_sku_id, "8").await;
    confirm_order(&server, &order).await;

    let reserved = reserve_quantity(&server, &order, "6", "quantity-invalid-reserve").await;
    assert_eq!(reserved.status, 200, "{reserved:?}");
    let delivered = deliver_quantity(&server, &order, Some("2"), "quantity-invalid-baseline").await;
    assert_eq!(delivered.status, 200, "{delivered:?}");
    assert_eq!(decimal_text(&delivered.body["delivered_qty"]), "2");

    // 已交付 2 后，订单行和预留均只剩 6；所有非法请求都不得改变下列快照。
    let baseline_order = current_order(&server, order.id).await;
    let baseline_reservations = list_reservations(&server, &order).await;
    assert_eq!(
        baseline_reservations.status, 200,
        "{baseline_reservations:?}"
    );
    assert_eq!(
        decimal_text(&baseline_reservations.body[0]["fulfilled_qty"]),
        "2"
    );
    let baseline_balance = quantity_balance(&server).await;
    assert_eq!(baseline_balance.on_hand.to_string(), "8");
    assert_eq!(baseline_balance.reserved.to_string(), "4");

    // 先逐个核对无副作用，再统一断言状态，以便一次运行覆盖整个边界矩阵。
    let mut invalid_responses = Vec::new();
    for (index, quantity) in ["0", "-1", "7", "1.0000001"].into_iter().enumerate() {
        let response = deliver_quantity(
            &server,
            &order,
            Some(quantity),
            &format!("quantity-invalid-{index}"),
        )
        .await;
        assert_eq!(
            current_order(&server, order.id).await,
            baseline_order,
            "非法分批数量 {quantity} 改变了订单"
        );
        let reservations = list_reservations(&server, &order).await;
        assert_eq!(reservations.status, 200, "{reservations:?}");
        assert_eq!(
            reservations.body, baseline_reservations.body,
            "非法分批数量 {quantity} 改变了预留"
        );
        assert_eq!(
            quantity_balance(&server).await,
            baseline_balance,
            "非法分批数量 {quantity} 改变了库存"
        );
        invalid_responses.push((quantity, response));
    }

    let statuses: Vec<u16> = invalid_responses
        .iter()
        .map(|(_, response)| response.status)
        .collect();
    assert_eq!(statuses, vec![422; 4], "{invalid_responses:?}");
}

#[tokio::test]
async fn sales_known_ids_reject_same_tenant_other_organization_objects() {
    let server = spawn_server().await;
    let foreign = create_foreign_sales_fixture(&server).await;

    for (index, (method, path, body, needs_key)) in
        known_id_requests(&foreign).into_iter().enumerate()
    {
        let key = format!("foreign-scope-{index}");
        let headers = if needs_key {
            vec![("Idempotency-Key", key.as_str())]
        } else {
            Vec::new()
        };
        let response = request(
            &server,
            method,
            &path,
            Some(&server.admin_token),
            &headers,
            body,
        )
        .await;
        assert_eq!(response.status, 404, "{method} {path}: {response:?}");
    }

    let source_response =
        create_return_from_delivery(&server, &server.admin_token, foreign.delivery_line_id).await;
    assert_eq!(source_response.status, 404, "{source_response:?}");
    let filtered_deliveries = request(
        &server,
        "GET",
        &format!(
            "/api/v1/sales/deliveries?sales_order_id={}",
            foreign.order.id
        ),
        Some(&server.admin_token),
        &[],
        None,
    )
    .await;
    assert_eq!(filtered_deliveries.status, 404, "{filtered_deliveries:?}");

    for path in [
        "/api/v1/quotes".to_string(),
        "/api/v1/sales/orders".to_string(),
        "/api/v1/sales/returns".to_string(),
        "/api/v1/sales/deliveries".to_string(),
    ] {
        let response = request(&server, "GET", &path, Some(&server.admin_token), &[], None).await;
        assert_eq!(response.status, 200, "{path}: {response:?}");
        let serialized = response.body.to_string();
        for id in [
            foreign.quote_id,
            foreign.order.id,
            foreign.delivery_id,
            foreign.return_id,
        ] {
            assert!(
                !serialized.contains(&id.to_string()),
                "{path} 泄露跨组织对象"
            );
        }
    }
}

#[tokio::test]
async fn sales_explicit_deny_blocks_known_ids_sources_reels_and_lists() {
    let server = spawn_server().await;
    add_field_rule(&server, server.manager_id, "inventory.cost", "deny").await;
    add_field_rule(&server, server.manager_id, "finance.amount", "deny").await;
    add_field_rule(&server, server.manager_id, "purchase_price", "allow").await;
    let denied = create_sales_fixture(&server, &server.manager_token, "denied-fixture").await;
    let control = create_sales_fixture(&server, &server.manager_token, "control-fixture").await;

    add_scope_rule(
        &server,
        server.manager_id,
        "sales_quote",
        "explicit",
        denied.quote_id,
        "deny",
    )
    .await;
    add_scope_rule(
        &server,
        server.manager_id,
        "sales_order",
        "explicit",
        denied.order.id,
        "deny",
    )
    .await;
    add_scope_rule(
        &server,
        server.manager_id,
        "sales_delivery",
        "explicit",
        denied.delivery_id,
        "deny",
    )
    .await;
    add_scope_rule(
        &server,
        server.manager_id,
        "sales_return",
        "explicit",
        denied.return_id,
        "deny",
    )
    .await;

    for (index, (method, path, body, needs_key)) in
        known_id_requests(&denied).into_iter().enumerate()
    {
        let key = format!("denied-scope-{index}");
        let headers = if needs_key {
            vec![("Idempotency-Key", key.as_str())]
        } else {
            Vec::new()
        };
        let response = request(
            &server,
            method,
            &path,
            Some(&server.manager_token),
            &headers,
            body,
        )
        .await;
        assert_eq!(response.status, 403, "{method} {path}: {response:?}");
    }

    let source_response =
        create_return_from_delivery(&server, &server.manager_token, denied.delivery_line_id).await;
    assert_eq!(source_response.status, 403, "{source_response:?}");
    // 去掉交付 Deny 后仍必须因其关联订单被拒绝而失败。
    sqlx::query(
        "DELETE FROM authorization_scopes \
         WHERE tenant_id = ? AND subject_type = 'user' AND subject_id = ? \
         AND resource_code = 'sales_delivery' AND scope_type = 'explicit' AND scope_key = ?",
    )
    .bind(server.tenant_id)
    .bind(server.manager_id)
    .bind(denied.delivery_id.to_string())
    .execute(&server.audit_pool)
    .await
    .unwrap();
    let order_denied_source =
        create_return_from_delivery(&server, &server.manager_token, denied.delivery_line_id).await;
    assert_eq!(order_denied_source.status, 403, "{order_denied_source:?}");
    add_scope_rule(
        &server,
        server.manager_id,
        "sales_delivery",
        "explicit",
        denied.delivery_id,
        "deny",
    )
    .await;

    for (path, denied_id, control_id) in [
        ("/api/v1/quotes", denied.quote_id, control.quote_id),
        ("/api/v1/sales/orders", denied.order.id, control.order.id),
        ("/api/v1/sales/returns", denied.return_id, control.return_id),
        (
            "/api/v1/sales/deliveries",
            denied.delivery_id,
            control.delivery_id,
        ),
    ] {
        let response = request(&server, "GET", path, Some(&server.manager_token), &[], None).await;
        assert_eq!(response.status, 200, "{path}: {response:?}");
        let serialized = response.body.to_string();
        assert!(
            !serialized.contains(&denied_id.to_string()),
            "{path} 未过滤 Deny 对象"
        );
        assert!(
            serialized.contains(&control_id.to_string()),
            "{path} 误过滤允许对象"
        );
    }

    let reel_order = create_order_as(&server, &server.manager_token, server.sku_id, "5").await;
    confirm_order_as(&server, &server.manager_token, &reel_order).await;
    add_scope_rule(
        &server,
        server.manager_id,
        "reel",
        "explicit",
        server.reel_id,
        "deny",
    )
    .await;
    let deliver_reel = request(
        &server,
        "POST",
        &format!(
            "/api/v1/sales/orders/{}/lines/{}/deliver",
            reel_order.id, reel_order.line_id
        ),
        Some(&server.manager_token),
        &[("Idempotency-Key", "denied-reel-delivery")],
        Some(json!({
            "mode": "zero_cut",
            "reel_id": server.reel_id,
            "planned_length_m": "1",
            "actual_length_m": "1",
            "loss_length_m": "0",
            "tolerance_m": "0"
        })),
    )
    .await;
    assert_eq!(deliver_reel.status, 403, "{deliver_reel:?}");
    let reserve_reel = request(
        &server,
        "POST",
        &format!("/api/v1/sales/orders/{}/reservations", reel_order.id),
        Some(&server.manager_token),
        &[("Idempotency-Key", "denied-reel-reservation")],
        Some(json!({
            "line_id": reel_order.line_id,
            "reel_id": server.reel_id,
            "quantity": "1",
            "allocation_rule": "specified_reel"
        })),
    )
    .await;
    assert_eq!(reserve_reel.status, 403, "{reserve_reel:?}");
    assert_eq!(reel_reserved(&server).await, "0");
}

#[tokio::test]
async fn sales_return_delivery_and_deliver_line_redact_cost_and_amount() {
    let server = spawn_server().await;
    add_field_rule(&server, server.manager_id, "inventory.cost", "deny").await;
    add_field_rule(&server, server.manager_id, "finance.amount", "deny").await;
    add_field_rule(&server, server.manager_id, "sales.unit_price", "deny").await;
    add_field_rule(&server, server.manager_id, "purchase_price", "allow").await;
    let fixture = create_sales_fixture(&server, &server.manager_token, "redaction-fixture").await;

    let delivered = deliver_quantity_as(
        &server,
        &server.manager_token,
        &fixture.order,
        Some("1"),
        "redaction-delivery",
    )
    .await;
    assert_eq!(delivered.status, 200, "{delivered:?}");
    assert_eq!(decimal_text(&delivered.body["delivered_qty"]), "1");
    assert!(delivered.body.get("amount").is_none(), "{delivered:?}");
    assert_no_sensitive_fields(&delivered.body);

    let created_return =
        create_return_from_delivery(&server, &server.manager_token, fixture.delivery_line_id).await;
    assert_eq!(created_return.status, 200, "{created_return:?}");
    assert_no_sensitive_fields(&created_return.body);
    let new_return_id = Uuid::parse_str(created_return.body[0]["id"].as_str().unwrap()).unwrap();

    for path in [
        format!("/api/v1/sales/returns/{}", fixture.return_id),
        format!("/api/v1/sales/returns/{new_return_id}"),
        "/api/v1/sales/returns".to_string(),
        format!(
            "/api/v1/sales/deliveries?sales_order_id={}",
            fixture.order.id
        ),
        "/api/v1/sales/deliveries".to_string(),
    ] {
        let response = request(
            &server,
            "GET",
            &path,
            Some(&server.manager_token),
            &[],
            None,
        )
        .await;
        assert_eq!(response.status, 200, "{path}: {response:?}");
        assert_no_sensitive_fields(&response.body);
    }

    // 管理员保留字段权限，证明脱敏确实移除了数据库中的敏感值，而非夹具缺失。
    let admin_return = request(
        &server,
        "GET",
        &format!("/api/v1/sales/returns/{}", fixture.return_id),
        Some(&server.admin_token),
        &[],
        None,
    )
    .await;
    assert_eq!(admin_return.status, 200, "{admin_return:?}");
    for field in [
        "original_unit_cost",
        "cost_amount",
        "original_unit_price",
        "credit_amount",
    ] {
        assert!(
            admin_return.body[1][0].get(field).is_some(),
            "管理员缺少 {field}"
        );
    }
    let admin_deliveries = request(
        &server,
        "GET",
        &format!(
            "/api/v1/sales/deliveries?sales_order_id={}",
            fixture.order.id
        ),
        Some(&server.admin_token),
        &[],
        None,
    )
    .await;
    assert_eq!(admin_deliveries.status, 200, "{admin_deliveries:?}");
    for field in [
        "unit_cost",
        "cost_amount",
        "unit_price",
        "sales_amount",
        "returned_credit",
    ] {
        assert!(
            admin_deliveries.body[0][1][0].get(field).is_some(),
            "管理员交付缺少 {field}"
        );
    }
}

#[tokio::test]
async fn sales_delivery_rejects_order_line_from_another_order_without_side_effects() {
    let server = spawn_server().await;
    let order = create_order_for_sku(&server, server.quantity_sku_id, "5").await;
    let other_order = create_order_for_sku(&server, server.quantity_sku_id, "5").await;
    confirm_order(&server, &order).await;
    confirm_order(&server, &other_order).await;
    let baseline_order = current_order(&server, order.id).await;
    let baseline_other_order = current_order(&server, other_order.id).await;
    let baseline_balance = quantity_balance(&server).await;

    let response = request(
        &server,
        "POST",
        &format!(
            "/api/v1/sales/orders/{}/lines/{}/deliver",
            order.id, other_order.line_id
        ),
        Some(&server.sales_token),
        &[("Idempotency-Key", "cross-order-line-delivery")],
        Some(json!({ "mode": "quantity", "quantity": "1" })),
    )
    .await;
    assert_eq!(response.status, 404, "{response:?}");
    assert_eq!(current_order(&server, order.id).await, baseline_order);
    assert_eq!(
        current_order(&server, other_order.id).await,
        baseline_other_order
    );
    assert_eq!(quantity_balance(&server).await, baseline_balance);
}
