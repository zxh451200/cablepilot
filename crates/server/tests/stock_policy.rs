//! #57 安全库存的真实 Axum + TCP + SQLite 回归测试。

use cablepilot_core::ai::AiToolRegistry;
use cablepilot_core::domain::identity::{
    permission, AuthContext, AuthorizationPolicy, NewRole, NewUser,
};
use cablepilot_core::domain::ids::{new_id, SkuId, WarehouseId};
use cablepilot_core::domain::inventory::{
    BalanceKey, InventoryBalance, TransferOrder, TransferOrderLine, TransferOrderStatus,
};
use cablepilot_core::domain::location::{
    WarehouseLocation, WarehouseLocationId, WarehouseRack, WarehouseZone, WarehouseZoneType,
};
use cablepilot_core::domain::master::{Company, Sku};
use cablepilot_core::domain::partner::PartnerType;
use cablepilot_core::domain::purchase::{PurchaseOrder, PurchaseOrderLine, PurchaseOrderStatus};
use cablepilot_core::domain::quantity::{Meters, Money};
use cablepilot_core::domain::reel::QualityStatus;
use cablepilot_core::domain::stock_policy::StockAlertStatus;
use cablepilot_core::export::ExportService;
use cablepilot_core::repository::Database;
use cablepilot_core::services::{
    AttachmentService, FinanceService, FulfillmentService, IdentityService, InventoryService,
    PartnerService, PurchaseService, QualityService, SalesService, SetupService,
};
use cablepilot_server::routes::router_with_database;
use cablepilot_server::state::AppState;
use cablepilot_storage::{FileSystemAttachmentStore, SqliteDatabase};
use rust_decimal::Decimal;
use serde_json::{json, Value};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions};
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use uuid::Uuid;

const PASSWORD: &str = "stock-policy-test-password";
const T0: &str = "2026-01-01T00:00:00Z";
const T1: &str = "2026-01-01T00:00:01Z";
const T2: &str = "2026-01-01T00:00:02Z";
const T3: &str = "2026-01-01T00:00:03Z";
const T4: &str = "2026-01-01T00:00:04Z";
const T5: &str = "2026-01-01T00:00:05Z";
const T6: &str = "2026-01-01T00:00:06Z";
const T7: &str = "2026-01-01T00:00:07Z";

#[derive(Debug)]
struct Response {
    status: u16,
    body: Value,
}

struct TestServer {
    addr: SocketAddr,
    db: Arc<SqliteDatabase>,
    pool: SqlitePool,
    setup: SetupService,
    inventory: InventoryService,
    purchase: PurchaseService,
    company: Company,
    warehouse_a: WarehouseId,
    warehouse_b: WarehouseId,
    location_a: WarehouseLocationId,
    location_b: WarehouseLocationId,
    sku: Sku,
    other_sku: Sku,
    supplier_id: Uuid,
    scoped_user_id: Uuid,
    manager_token: String,
    viewer_token: String,
    scoped_token: String,
    _workdir: tempfile::TempDir,
}

async fn spawn_server() -> TestServer {
    let workdir = tempfile::tempdir().unwrap();
    let db_path = workdir.path().join("stock-policy.sqlite3");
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
    let company = setup
        .create_company("安全库存 HTTP 测试公司")
        .await
        .unwrap();
    let warehouse_a = setup
        .warehouses(company.tenant_id)
        .await
        .unwrap()
        .remove(0)
        .id;
    let warehouse_b = new_id();
    sqlx::query(
        "INSERT INTO warehouses (id, tenant_id, organization_id, code, name) VALUES (?, ?, ?, 'WH02', '第二仓库')",
    )
    .bind(warehouse_b)
    .bind(company.tenant_id)
    .bind(company.organization_id)
    .execute(&pool)
    .await
    .unwrap();

    let zone = WarehouseZone::new(
        company.tenant_id,
        company.organization_id,
        warehouse_a,
        "ZONE-01",
        "安全库存测试区域",
        WarehouseZoneType::Normal,
        time::OffsetDateTime::now_utc(),
    )
    .unwrap();
    let rack = WarehouseRack::new_in_zone(
        company.tenant_id,
        company.organization_id,
        warehouse_a,
        &zone,
        "RACK-01",
        "安全库存测试货架",
    )
    .unwrap();
    let location_a = WarehouseLocation::new(
        company.tenant_id,
        company.organization_id,
        warehouse_a,
        &rack,
        "LOC-A",
    )
    .unwrap();
    let location_b = WarehouseLocation::new(
        company.tenant_id,
        company.organization_id,
        warehouse_a,
        &rack,
        "LOC-B",
    )
    .unwrap();
    let mut tx = db.begin().await.unwrap();
    tx.insert_warehouse_zone(&zone).await.unwrap();
    tx.insert_warehouse_rack(&rack).await.unwrap();
    tx.insert_warehouse_location(&location_a).await.unwrap();
    tx.insert_warehouse_location(&location_b).await.unwrap();
    tx.commit().await.unwrap();

    let sku = setup
        .create_sku_with_stock_levels(
            company.tenant_id,
            "STOCK-SKU-A",
            "安全库存商品",
            false,
            Decimal::from(2),
            Decimal::from(20),
            new_id(),
            "初始化安全库存",
            "seed-stock-sku-a",
        )
        .await
        .unwrap();
    let other_sku = setup
        .create_sku_with_stock_levels(
            company.tenant_id,
            "STOCK-SKU-B",
            "仓库范围外商品",
            false,
            Decimal::from(1),
            Decimal::from(5),
            new_id(),
            "初始化第二商品",
            "seed-stock-sku-b",
        )
        .await
        .unwrap();
    let partners = PartnerService::new(db.clone());
    let supplier = partners
        .create_partner(
            company.tenant_id,
            "STOCK-SUPPLIER",
            PartnerType::Supplier,
            "安全库存测试供应商",
            "安全库存测试供应商",
            None,
            None,
            None,
            7,
            Decimal::from(1000),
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
    let viewer_role = identity
        .create_role(
            company.tenant_id,
            admin.id,
            NewRole {
                role_code: "stock_viewer".into(),
                role_name: "安全库存只读角色".into(),
                permissions: vec![permission::INVENTORY_VIEW.to_string()],
            },
            "create-stock-viewer-role",
        )
        .await
        .unwrap();
    for (resource, scope_type, scope_key) in [
        ("warehouse", "warehouse", warehouse_a.to_string()),
        ("sku", "organization", company.organization_id.to_string()),
        ("reel", "warehouse", warehouse_a.to_string()),
    ] {
        sqlx::query(
            "INSERT INTO authorization_scopes \
             (tenant_id, subject_type, subject_id, resource_code, scope_type, scope_key, effect) \
             VALUES (?, 'role', ?, ?, ?, ?, 'allow')",
        )
        .bind(company.tenant_id)
        .bind(viewer_role.id)
        .bind(resource)
        .bind(scope_type)
        .bind(scope_key)
        .execute(&pool)
        .await
        .unwrap();
    }
    for (login, role) in [
        ("manager", "manager"),
        ("viewer", viewer_role.role_code.as_str()),
    ] {
        identity
            .create_user_with_actor(
                company.tenant_id,
                NewUser {
                    login_name: login.into(),
                    display_name: login.into(),
                    password: Some(PASSWORD.into()),
                },
                &[role],
                Some(admin.id),
            )
            .await
            .unwrap();
    }
    let scoped_role = identity
        .create_role(
            company.tenant_id,
            admin.id,
            NewRole {
                role_code: "stock_scoped".into(),
                role_name: "安全库存受限角色".into(),
                permissions: [
                    permission::INVENTORY_VIEW,
                    permission::INVENTORY_ADJUST,
                    permission::PURCHASE_MANAGE,
                    permission::SKU_MANAGE,
                ]
                .into_iter()
                .map(str::to_string)
                .collect(),
            },
            "create-stock-scoped-role",
        )
        .await
        .unwrap();
    let scoped_user = identity
        .create_user_with_actor(
            company.tenant_id,
            NewUser {
                login_name: "scoped".into(),
                display_name: "受限用户".into(),
                password: Some(PASSWORD.into()),
            },
            &[&scoped_role.role_code],
            Some(admin.id),
        )
        .await
        .unwrap();
    for (resource, scope_type, scope_key) in [
        ("warehouse", "warehouse", warehouse_a.to_string()),
        ("sku", "organization", company.organization_id.to_string()),
        ("reel", "warehouse", warehouse_a.to_string()),
        (
            "partner",
            "organization",
            company.organization_id.to_string(),
        ),
    ] {
        sqlx::query(
            "INSERT INTO authorization_scopes \
             (tenant_id, subject_type, subject_id, resource_code, scope_type, scope_key, effect) \
             VALUES (?, 'role', ?, ?, ?, ?, 'allow')",
        )
        .bind(company.tenant_id)
        .bind(scoped_role.id)
        .bind(resource)
        .bind(scope_type)
        .bind(scope_key)
        .execute(&pool)
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO authorization_scopes \
         (tenant_id, subject_type, subject_id, resource_code, scope_type, scope_key, effect) \
         VALUES (?, 'user', ?, 'sku', 'explicit', ?, 'deny')",
    )
    .bind(company.tenant_id)
    .bind(scoped_user.id)
    .bind(other_sku.id.to_string())
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO authorization_fields (tenant_id, subject_type, subject_id, field_code, effect) \
         VALUES (?, 'role', ?, '*', 'allow')",
    )
    .bind(company.tenant_id)
    .bind(scoped_role.id)
    .execute(&pool)
    .await
    .unwrap();
    for field in ["inventory.cost", "purchase_price"] {
        sqlx::query(
            "INSERT INTO authorization_fields (tenant_id, subject_type, subject_id, field_code, effect) \
             VALUES (?, 'role', ?, ?, 'deny')",
        )
        .bind(company.tenant_id)
        .bind(scoped_role.id)
        .bind(field)
        .execute(&pool)
        .await
        .unwrap();
    }

    let attachment_dir = workdir.path().join("attachments");
    let attachment_objects = Arc::new(
        FileSystemAttachmentStore::new(&attachment_dir)
            .await
            .unwrap(),
    );
    let inventory = InventoryService::new(db.clone());
    let purchase = PurchaseService::new(db.clone(), inventory.clone());
    let state = AppState {
        company: company.clone(),
        setup: setup.clone(),
        inventory: inventory.clone(),
        fulfillment: FulfillmentService::new(db.clone(), inventory.clone()),
        shipments: cablepilot_core::services::ShipmentService::new(db.clone()),
        partners: partners.clone(),
        purchase: purchase.clone(),
        sales: SalesService::new(db.clone(), inventory.clone()),
        finance: FinanceService::new(db.clone()),
        quality: QualityService::new(db.clone()),
        attachments: AttachmentService::new(db.clone(), attachment_objects),
        upload_slots: Arc::new(tokio::sync::Semaphore::new(2)),
        ai_tools: AiToolRegistry::new(db.clone()),
        export: ExportService::new(db.clone()),
        export_dir: workdir.path().to_string_lossy().into_owned(),
        identity: identity.clone(),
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
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router_db = db.clone();
    tokio::spawn(async move {
        axum::serve(listener, router_with_database(state, router_db))
            .await
            .unwrap();
    });
    let mut server = TestServer {
        addr,
        db,
        pool,
        setup,
        inventory,
        purchase,
        company,
        warehouse_a,
        warehouse_b,
        location_a: location_a.id,
        location_b: location_b.id,
        sku,
        other_sku,
        supplier_id: supplier.id,
        scoped_user_id: scoped_user.id,
        manager_token: String::new(),
        viewer_token: String::new(),
        scoped_token: String::new(),
        _workdir: workdir,
    };
    server.manager_token = login(&server, "manager").await;
    server.viewer_token = login(&server, "viewer").await;
    server.scoped_token = login(&server, "scoped").await;
    server
}

async fn login(server: &TestServer, login_name: &str) -> String {
    let response = request(
        server,
        "POST",
        "/api/v1/auth/login",
        None,
        None,
        json!({ "login_name": login_name, "password": PASSWORD }),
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
    key: Option<&str>,
    body: Value,
) -> Response {
    let body = body.to_string();
    let mut stream = tokio::net::TcpStream::connect(server.addr).await.unwrap();
    let mut headers = format!("Host: {}\r\nConnection: close\r\n", server.addr);
    if let Some(token) = token {
        headers.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    if let Some(key) = key {
        headers.push_str(&format!("Idempotency-Key: {key}\r\n"));
    }
    headers.push_str(&format!(
        "Content-Type: application/json\r\nContent-Length: {}\r\n",
        body.len()
    ));
    stream
        .write_all(format!("{method} {path} HTTP/1.1\r\n{headers}\r\n{body}").as_bytes())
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
        serde_json::from_slice(&raw[header_end + 4..]).unwrap_or_else(|_| {
            Value::String(String::from_utf8_lossy(&raw[header_end + 4..]).into_owned())
        })
    };
    Response { status, body }
}

fn policy_path(_server: &TestServer, warehouse_id: WarehouseId, sku_id: SkuId) -> String {
    format!("/api/v1/stock-policies/{warehouse_id}/{sku_id}")
}

fn refresh_path(_server: &TestServer, warehouse_id: WarehouseId, sku_id: SkuId) -> String {
    format!("/api/v1/stock-planning/{warehouse_id}/{sku_id}/refresh")
}

fn policy_body(expected_version: Option<i64>, target_stock: i64) -> Value {
    let mut body = json!({
        "target_stock": target_stock.to_string(),
        "min_order_qty": "7",
        "order_multiple": "5",
        "lead_time_days": 3,
        "enabled": true,
        "reason": "安全库存回归测试"
    });
    if let Some(version) = expected_version {
        body["expected_version"] = json!(version);
    }
    body
}

fn decimal(value: &Value) -> Decimal {
    value.as_str().unwrap().parse().unwrap()
}

fn balance(
    server: &TestServer,
    location_id: Option<WarehouseLocationId>,
    quality_status: &str,
    on_hand: i64,
    reserved: i64,
    blocked: i64,
) -> InventoryBalance {
    InventoryBalance {
        key: BalanceKey {
            tenant_id: server.company.tenant_id,
            organization_id: server.company.organization_id,
            warehouse_id: server.warehouse_a,
            location_id,
            sku_id: server.sku.id,
            reel_id: None,
            lot_code: None,
            quality_status: quality_status.into(),
        },
        on_hand: Decimal::from(on_hand),
        reserved: Decimal::from(reserved),
        blocked: Decimal::from(blocked),
        version: 1,
    }
}

async fn save_balances(server: &TestServer, location_a_on_hand: i64) {
    let mut transit = balance(server, None, "released", 999, 0, 0);
    transit.key = BalanceKey::in_transit(
        server.company.tenant_id,
        server.company.organization_id,
        server.sku.id,
        None,
        None,
        "released".into(),
    );
    let mut other_sku = balance(server, None, "released", 999, 0, 0);
    other_sku.key.sku_id = server.other_sku.id;
    let mut tx = server.db.begin().await.unwrap();
    tx.save_balance(&balance(
        server,
        Some(server.location_a),
        "released",
        location_a_on_hand,
        2,
        3,
    ))
    .await
    .unwrap();
    tx.save_balance(&balance(
        server,
        Some(server.location_b),
        "pending",
        10,
        1,
        4,
    ))
    .await
    .unwrap();
    tx.save_balance(&transit).await.unwrap();
    tx.save_balance(&other_sku).await.unwrap();
    tx.commit().await.unwrap();
}

async fn insert_purchase(
    server: &TestServer,
    status: PurchaseOrderStatus,
    expected_length: i64,
    received_reels: u32,
    reel_count: u32,
) {
    let order = PurchaseOrder {
        id: new_id(),
        tenant_id: server.company.tenant_id,
        organization_id: server.company.organization_id,
        document_no: format!("PO-STOCK-{}", new_id()),
        supplier_id: server.supplier_id,
        warehouse_id: server.warehouse_a,
        document_date: "2026-01-01".into(),
        status,
        note: None,
        version: 1,
    };
    let line = PurchaseOrderLine {
        id: new_id(),
        tenant_id: server.company.tenant_id,
        purchase_order_id: order.id,
        line_no: 1,
        sku_id: server.sku.id,
        sku_code_snapshot: server.sku.code.clone(),
        name_snapshot: server.sku.name.clone(),
        base_unit_code: server.sku.base_unit_code.clone(),
        reel_count,
        expected_length: Meters::positive(Decimal::from(expected_length), "expected_length")
            .unwrap(),
        unit_cost: Money::new(Decimal::from(2), "unit_cost").unwrap(),
        received_reels,
    };
    let mut tx = server.db.begin().await.unwrap();
    tx.insert_purchase_order(&order, std::slice::from_ref(&line))
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

async fn insert_transfer(
    server: &TestServer,
    status: TransferOrderStatus,
    shipped: i64,
    received: i64,
) {
    let now = "2026-01-01T00:00:00Z".to_string();
    let order = TransferOrder {
        id: new_id(),
        tenant_id: server.company.tenant_id,
        organization_id: server.company.organization_id,
        document_no: format!("TO-STOCK-{}", new_id()),
        from_warehouse_id: server.warehouse_b,
        to_warehouse_id: server.warehouse_a,
        status,
        note: None,
        version: 1,
        created_at: now.clone(),
        updated_at: now.clone(),
        shipped_at: Some(now.clone()),
        received_at: None,
        closed_at: None,
        cancelled_at: None,
        difference_reason: None,
        difference_approved_by: None,
    };
    let cost = Money::new(Decimal::from(2), "unit_cost_value").unwrap();
    let line = TransferOrderLine {
        id: new_id(),
        tenant_id: server.company.tenant_id,
        transfer_order_id: order.id,
        line_no: 1,
        sku_id: server.sku.id,
        sku_code_snapshot: server.sku.code.clone(),
        base_unit_code: server.sku.base_unit_code.clone(),
        reel_id: None,
        lot_code: None,
        quality_status: QualityStatus::Released,
        planned_qty: Decimal::from(100),
        unit_cost_value: cost,
        shipped_qty: Decimal::from(shipped),
        received_qty: Decimal::from(received),
        shipped_cost_value: Money::new(Decimal::from(shipped * 2), "shipped_cost_value").unwrap(),
        received_cost_value: Money::new(Decimal::from(received * 2), "received_cost_value")
            .unwrap(),
        difference_qty: Decimal::ZERO,
        difference_cost_value: Money::ZERO,
        blocked_qty: Decimal::ZERO,
        version: 1,
    };
    let mut tx = server.db.begin().await.unwrap();
    tx.insert_transfer_order(&order, std::slice::from_ref(&line))
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

async fn seed_planning(server: &TestServer) {
    save_balances(server, 20).await;
    insert_purchase(server, PurchaseOrderStatus::Confirmed, 2, 0, 1).await;
    insert_purchase(server, PurchaseOrderStatus::PartiallyReceived, 4, 1, 2).await;
    for status in [
        PurchaseOrderStatus::Draft,
        PurchaseOrderStatus::Completed,
        PurchaseOrderStatus::Closed,
        PurchaseOrderStatus::Cancelled,
    ] {
        insert_purchase(server, status, 100, 0, 1).await;
    }
    insert_transfer(server, TransferOrderStatus::InTransit, 4, 0).await;
    insert_transfer(server, TransferOrderStatus::Approved, 0, 0).await;
    insert_transfer(server, TransferOrderStatus::Received, 4, 4).await;
}

async fn refresh(server: &TestServer, token: &str, key: &str, as_of: &str) -> Response {
    request(
        server,
        "POST",
        &refresh_path(server, server.warehouse_a, server.sku.id),
        Some(token),
        Some(key),
        json!({ "as_of": as_of }),
    )
    .await
}

async fn count_rows(server: &TestServer, sql: &str) -> i64 {
    sqlx::query_scalar(sql)
        .fetch_one(&server.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn stock_planning_http_calculates_episodes_cas_and_draft_without_orders() {
    let server = spawn_server().await;
    seed_planning(&server).await;
    let path = policy_path(&server, server.warehouse_a, server.sku.id);

    let created = request(
        &server,
        "PUT",
        &path,
        Some(&server.manager_token),
        Some("policy-create"),
        policy_body(None, 35),
    )
    .await;
    assert_eq!(created.status, 200, "{created:?}");
    assert_eq!(created.body["version"], 1);
    let replay = request(
        &server,
        "PUT",
        &path,
        Some(&server.manager_token),
        Some("policy-create"),
        policy_body(None, 35),
    )
    .await;
    assert_eq!(replay.body, created.body);
    let changed_replay = request(
        &server,
        "PUT",
        &path,
        Some(&server.manager_token),
        Some("policy-create"),
        policy_body(None, 36),
    )
    .await;
    assert_eq!(changed_replay.status, 409, "{changed_replay:?}");

    let first = refresh(&server, &server.manager_token, "refresh-1", T0).await;
    assert_eq!(first.status, 200, "{first:?}");
    let snapshot = &first.body["snapshot"];
    assert_eq!(decimal(&snapshot["on_hand"]), Decimal::from(30));
    assert_eq!(decimal(&snapshot["reserved"]), Decimal::from(3));
    assert_eq!(decimal(&snapshot["blocked"]), Decimal::from(7));
    assert_eq!(decimal(&snapshot["quality_blocked"]), Decimal::from(4));
    assert_eq!(
        decimal(&first.body["assessment"]["available"]),
        Decimal::from(20)
    );
    assert_eq!(decimal(&snapshot["in_transit_transfer"]), Decimal::from(4));
    assert_eq!(decimal(&snapshot["purchase_open"]), Decimal::from(6));
    assert_eq!(
        decimal(&first.body["assessment"]["incoming"]),
        Decimal::from(10)
    );
    assert_eq!(
        decimal(&first.body["assessment"]["suggested_qty"]),
        Decimal::from(10)
    );
    assert_eq!(first.body["assessment"]["safety_stock_reached"], true);
    assert_eq!(first.body["alert"]["episode_no"], 1);
    assert_eq!(first.body["alert"]["status"], "open");
    let episode_one = first.body["alert"]["id"].as_str().unwrap().to_string();
    let suggestion_id = first.body["suggestion"]["id"].as_str().unwrap().to_string();

    let continued = refresh(&server, &server.manager_token, "refresh-2", T1).await;
    assert_eq!(continued.status, 200, "{continued:?}");
    assert_eq!(continued.body["alert"]["id"], episode_one);
    assert_eq!(continued.body["alert"]["episode_no"], 1);
    assert_eq!(continued.body["suggestion"]["id"], suggestion_id);
    assert_eq!(continued.body["suggestion"]["version"], 2);

    let ack_body = json!({
        "expected_episode_no": 1,
        "expected_policy_version": 1,
        "acknowledged_at": T2
    });
    let ack_path = format!(
        "/api/v1/stock-alerts/{}/{}/acknowledge",
        server.warehouse_a, server.sku.id
    );
    let acknowledged = request(
        &server,
        "POST",
        &ack_path,
        Some(&server.manager_token),
        Some("ack-1"),
        ack_body.clone(),
    )
    .await;
    assert_eq!(acknowledged.status, 200, "{acknowledged:?}");
    assert_eq!(acknowledged.body["status"], "acknowledged");
    let ack_replay = request(
        &server,
        "POST",
        &ack_path,
        Some(&server.manager_token),
        Some("ack-1"),
        ack_body.clone(),
    )
    .await;
    assert_eq!(ack_replay.body, acknowledged.body);
    for (key, episode, version) in [("ack-wrong-episode", 2, 1), ("ack-wrong-version", 1, 2)] {
        let rejected = request(
            &server,
            "POST",
            &ack_path,
            Some(&server.manager_token),
            Some(key),
            json!({
                "expected_episode_no": episode,
                "expected_policy_version": version,
                "acknowledged_at": T2
            }),
        )
        .await;
        assert_eq!(rejected.status, 409, "{rejected:?}");
    }
    let retained = refresh(&server, &server.manager_token, "refresh-3", T3).await;
    assert_eq!(retained.body["alert"]["id"], episode_one);
    assert_eq!(retained.body["alert"]["status"], "acknowledged");
    assert!(retained.body["alert"]["acknowledged_at"].is_string());

    // available = 21，严格高于 safety_stock = 20 才恢复；等号在上一步仍持续。
    save_balances(&server, 21).await;
    let resolved = refresh(&server, &server.manager_token, "refresh-4", T4).await;
    assert_eq!(resolved.status, 200, "{resolved:?}");
    assert_eq!(resolved.body["alert"]["status"], "resolved");
    assert_eq!(
        decimal(&resolved.body["assessment"]["available"]),
        Decimal::from(21)
    );
    assert_eq!(resolved.body["alert"]["resolved_at"], T4);

    save_balances(&server, 20).await;
    let reopened = refresh(&server, &server.manager_token, "refresh-5", T5).await;
    assert_eq!(reopened.status, 200, "{reopened:?}");
    assert_eq!(reopened.body["alert"]["episode_no"], 2);
    assert_eq!(reopened.body["alert"]["status"], "open");
    let episode_two = reopened.body["alert"]["id"].as_str().unwrap().to_string();
    assert_ne!(episode_one, episode_two);

    let updated_policy = request(
        &server,
        "PUT",
        &path,
        Some(&server.manager_token),
        Some("policy-version-2"),
        policy_body(Some(1), 40),
    )
    .await;
    assert_eq!(updated_policy.status, 200, "{updated_policy:?}");
    assert_eq!(updated_policy.body["version"], 2);
    let stale_policy = request(
        &server,
        "PUT",
        &path,
        Some(&server.manager_token),
        Some("policy-stale"),
        policy_body(Some(1), 41),
    )
    .await;
    assert_eq!(stale_policy.status, 409, "{stale_policy:?}");
    let refreshed_policy = refresh(&server, &server.manager_token, "refresh-6", T6).await;
    assert_eq!(refreshed_policy.body["alert"]["policy_version"], 2);
    let stale_ack = request(
        &server,
        "POST",
        &ack_path,
        Some(&server.manager_token),
        Some("ack-stale-policy"),
        json!({
            "expected_episode_no": 2,
            "expected_policy_version": 1,
            "acknowledged_at": T7
        }),
    )
    .await;
    assert_eq!(stale_ack.status, 409, "{stale_ack:?}");
    let ack_two = request(
        &server,
        "POST",
        &ack_path,
        Some(&server.manager_token),
        Some("ack-2"),
        json!({
            "expected_episode_no": 2,
            "expected_policy_version": 2,
            "acknowledged_at": T7
        }),
    )
    .await;
    assert_eq!(ack_two.status, 200, "{ack_two:?}");

    let orders_before = server
        .purchase
        .list_orders(server.company.tenant_id)
        .await
        .unwrap()
        .len();
    let convert_path = format!("/api/v1/purchase-suggestions/{suggestion_id}/convert");
    let convert_body = json!({
        "warehouse_id": server.warehouse_a,
        "sku_id": server.sku.id,
        "supplier_id": server.supplier_id,
        "note": "只生成采购申请草稿",
        "converted_at": T7
    });
    let draft = request(
        &server,
        "POST",
        &convert_path,
        Some(&server.manager_token),
        Some("convert-1"),
        convert_body.clone(),
    )
    .await;
    assert_eq!(draft.status, 200, "{draft:?}");
    assert_eq!(draft.body["status"], "draft");
    assert_eq!(draft.body["source_suggestion_id"], suggestion_id);
    assert!(draft.body.get("purchase_order_id").is_none());
    let convert_replay = request(
        &server,
        "POST",
        &convert_path,
        Some(&server.manager_token),
        Some("convert-1"),
        convert_body,
    )
    .await;
    assert_eq!(convert_replay.body, draft.body);
    let orders_after = server
        .purchase
        .list_orders(server.company.tenant_id)
        .await
        .unwrap()
        .len();
    assert_eq!(orders_after, orders_before, "转换建议不得创建采购订单");
    let draft_get = request(
        &server,
        "GET",
        &format!(
            "/api/v1/purchase-request-drafts/{}",
            draft.body["id"].as_str().unwrap()
        ),
        Some(&server.viewer_token),
        None,
        Value::Null,
    )
    .await;
    assert_eq!(draft_get.status, 200, "{draft_get:?}");
    assert_eq!(draft_get.body, draft.body);

    let open_alerts = request(
        &server,
        "GET",
        "/api/v1/stock-alerts?status=open",
        Some(&server.manager_token),
        None,
        Value::Null,
    )
    .await;
    assert_eq!(open_alerts.status, 200, "{open_alerts:?}");
    assert!(open_alerts.body.as_array().unwrap().is_empty());
    let all_alerts = request(
        &server,
        "GET",
        "/api/v1/stock-alerts",
        Some(&server.manager_token),
        None,
        Value::Null,
    )
    .await;
    let mut episodes: Vec<i64> = all_alerts
        .body
        .as_array()
        .unwrap()
        .iter()
        .map(|alert| alert["episode_no"].as_i64().unwrap())
        .collect();
    episodes.sort_unstable();
    assert_eq!(episodes, vec![1, 2]);
    assert!(all_alerts
        .body
        .to_string()
        .contains(StockAlertStatus::Resolved.as_code()));
}

#[tokio::test]
async fn purchase_suggestion_http_conversion_enforces_scope_and_rolls_back_failed_claims() {
    let server = spawn_server().await;
    seed_planning(&server).await;

    // 三个建议分别覆盖正常维度、跨仓库范围和 Explicit Deny SKU。
    for (warehouse, sku, suffix, target_stock) in [
        (server.warehouse_a, server.sku.id, "allowed", 35),
        (
            server.warehouse_b,
            server.other_sku.id,
            "cross-warehouse",
            35,
        ),
        (server.warehouse_a, server.other_sku.id, "denied-sku", 2000),
    ] {
        let policy = request(
            &server,
            "PUT",
            &policy_path(&server, warehouse, sku),
            Some(&server.manager_token),
            Some(&format!("convert-policy-{suffix}")),
            policy_body(None, target_stock),
        )
        .await;
        assert_eq!(policy.status, 200, "{suffix}: {policy:?}");
        let refreshed = request(
            &server,
            "POST",
            &refresh_path(&server, warehouse, sku),
            Some(&server.manager_token),
            Some(&format!("convert-refresh-{suffix}")),
            json!({ "as_of": T0 }),
        )
        .await;
        assert_eq!(refreshed.status, 200, "{suffix}: {refreshed:?}");
        assert!(refreshed.body["suggestion"]["id"].is_string());
    }
    let suggestions = request(
        &server,
        "GET",
        "/api/v1/purchase-suggestions",
        Some(&server.manager_token),
        None,
        Value::Null,
    )
    .await;
    assert_eq!(suggestions.status, 200, "{suggestions:?}");
    let rows = suggestions.body.as_array().unwrap();
    assert_eq!(rows.len(), 3);
    let suggestion_id = |warehouse: WarehouseId, sku: SkuId| {
        rows.iter()
            .find(|row| {
                row["warehouse_id"].as_str() == Some(&warehouse.to_string())
                    && row["sku_id"].as_str() == Some(&sku.to_string())
            })
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let allowed = suggestion_id(server.warehouse_a, server.sku.id);
    let cross_warehouse = suggestion_id(server.warehouse_b, server.other_sku.id);
    let denied_sku = suggestion_id(server.warehouse_a, server.other_sku.id);
    let convert_body = |warehouse: WarehouseId, sku: SkuId, supplier: Uuid| {
        json!({
            "warehouse_id": warehouse,
            "sku_id": sku,
            "supplier_id": supplier,
            "note": "采购申请草稿转换回归",
            "converted_at": T7
        })
    };
    let convert_path =
        |suggestion: &str| format!("/api/v1/purchase-suggestions/{suggestion}/convert");
    let balance_key = BalanceKey {
        tenant_id: server.company.tenant_id,
        organization_id: server.company.organization_id,
        warehouse_id: server.warehouse_a,
        location_id: Some(server.location_a),
        sku_id: server.sku.id,
        reel_id: None,
        lot_code: None,
        quality_status: "released".into(),
    };
    let balance_before = server.db.get_balance(&balance_key).await.unwrap().unwrap();
    let orders_before = server
        .purchase
        .list_orders(server.company.tenant_id)
        .await
        .unwrap();
    let finance_before = server
        .db
        .list_finance_documents(server.company.tenant_id)
        .await
        .unwrap();
    let drafts_before = count_rows(&server, "SELECT COUNT(*) FROM purchase_request_drafts").await;
    let keys_before = count_rows(&server, "SELECT COUNT(*) FROM idempotency_keys").await;
    let conversion_audits_before = count_rows(
        &server,
        "SELECT COUNT(*) FROM audit_events WHERE action = 'purchase_suggestion.converted_to_draft'",
    )
    .await;

    for (token, suggestion, warehouse, sku, key, expected) in [
        (
            &server.viewer_token,
            &allowed,
            server.warehouse_a,
            server.sku.id,
            "convert-viewer-denied",
            403,
        ),
        (
            &server.scoped_token,
            &cross_warehouse,
            server.warehouse_b,
            server.other_sku.id,
            "convert-cross-warehouse-denied",
            403,
        ),
        (
            &server.scoped_token,
            &denied_sku,
            server.warehouse_a,
            server.other_sku.id,
            "convert-sku-denied",
            403,
        ),
        (
            &server.manager_token,
            &allowed,
            server.warehouse_a,
            server.other_sku.id,
            "convert-dimension-mismatch",
            404,
        ),
    ] {
        let rejected = request(
            &server,
            "POST",
            &convert_path(suggestion),
            Some(token),
            Some(key),
            convert_body(warehouse, sku, server.supplier_id),
        )
        .await;
        assert_eq!(rejected.status, expected, "{key}: {rejected:?}");
    }

    sqlx::query(
        "CREATE TRIGGER force_purchase_conversion_audit_failure BEFORE INSERT ON audit_events \
         WHEN NEW.action = 'purchase_suggestion.converted_to_draft' \
         BEGIN SELECT RAISE(ABORT, 'forced purchase conversion audit failure'); END",
    )
    .execute(&server.pool)
    .await
    .unwrap();
    let failed_conversion = request(
        &server,
        "POST",
        &convert_path(&allowed),
        Some(&server.manager_token),
        Some("convert-atomic-retry"),
        convert_body(server.warehouse_a, server.sku.id, server.supplier_id),
    )
    .await;
    sqlx::query("DROP TRIGGER force_purchase_conversion_audit_failure")
        .execute(&server.pool)
        .await
        .unwrap();
    assert_eq!(failed_conversion.status, 500, "{failed_conversion:?}");

    // 失败调用连幂等声明、审计和草稿都必须回滚，建议仍可正常转换。
    let unchanged = request(
        &server,
        "GET",
        "/api/v1/purchase-suggestions",
        Some(&server.manager_token),
        None,
        Value::Null,
    )
    .await;
    assert_eq!(unchanged.body, suggestions.body);
    assert_eq!(
        count_rows(&server, "SELECT COUNT(*) FROM purchase_request_drafts").await,
        drafts_before
    );
    assert_eq!(
        count_rows(&server, "SELECT COUNT(*) FROM idempotency_keys").await,
        keys_before,
        "失败转换不得保留幂等声明"
    );
    assert_eq!(
        count_rows(
            &server,
            "SELECT COUNT(*) FROM idempotency_keys WHERE key = 'convert-atomic-retry'",
        )
        .await,
        0,
        "失败转换必须回滚本次幂等 claim"
    );
    assert_eq!(
        count_rows(
            &server,
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'trigger' AND name = 'force_purchase_conversion_audit_failure'",
        )
        .await,
        0,
        "故障注入触发器不得遗留"
    );
    assert_eq!(
        count_rows(
            &server,
            "SELECT COUNT(*) FROM audit_events WHERE action = 'purchase_suggestion.converted_to_draft'",
        )
        .await,
        conversion_audits_before
    );
    assert_eq!(
        server.db.get_balance(&balance_key).await.unwrap().unwrap(),
        balance_before,
        "建议转换不得改变库存余额"
    );
    assert_eq!(
        server
            .purchase
            .list_orders(server.company.tenant_id)
            .await
            .unwrap(),
        orders_before
    );
    assert_eq!(
        server
            .db
            .list_finance_documents(server.company.tenant_id)
            .await
            .unwrap(),
        finance_before
    );

    // 同一键在失败后改为合法请求必须可重试，不能错误返回幂等冲突。
    let converted = request(
        &server,
        "POST",
        &convert_path(&allowed),
        Some(&server.manager_token),
        Some("convert-atomic-retry"),
        convert_body(server.warehouse_a, server.sku.id, server.supplier_id),
    )
    .await;
    assert_eq!(converted.status, 200, "{converted:?}");
    assert_eq!(converted.body["source_suggestion_id"], allowed);
    assert_eq!(converted.body["status"], "draft");
    assert_eq!(
        count_rows(&server, "SELECT COUNT(*) FROM purchase_request_drafts").await,
        drafts_before + 1
    );
    assert_eq!(
        count_rows(&server, "SELECT COUNT(*) FROM idempotency_keys").await,
        keys_before + 1
    );
    assert_eq!(
        count_rows(
            &server,
            "SELECT COUNT(*) FROM audit_events WHERE action = 'purchase_suggestion.converted_to_draft'",
        )
        .await,
        conversion_audits_before + 1
    );
    let after = request(
        &server,
        "GET",
        "/api/v1/purchase-suggestions",
        Some(&server.manager_token),
        None,
        Value::Null,
    )
    .await;
    let converted_row = after
        .body
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"].as_str() == Some(&allowed))
        .unwrap();
    assert_eq!(converted_row["status"], "converted");
    assert_eq!(converted_row["draft_id"], converted.body["id"]);
}

#[tokio::test]
async fn stock_policy_http_enforces_rbac_scope_and_strict_idempotency() {
    let server = spawn_server().await;
    let path = policy_path(&server, server.warehouse_a, server.sku.id);
    let body = policy_body(None, 35);

    assert_eq!(
        request(&server, "PUT", &path, None, Some("no-token"), body.clone())
            .await
            .status,
        401
    );
    assert_eq!(
        request(
            &server,
            "PUT",
            &path,
            Some(&server.viewer_token),
            Some("viewer-write"),
            body.clone(),
        )
        .await
        .status,
        403
    );
    for (key, label) in [
        (None, "missing"),
        (Some("   "), "blank"),
        (Some(&"x".repeat(201)), "overlong"),
    ] {
        let rejected = request(
            &server,
            "PUT",
            &path,
            Some(&server.manager_token),
            key,
            body.clone(),
        )
        .await;
        assert_eq!(rejected.status, 400, "{label}: {rejected:?}");
    }
    let created = request(
        &server,
        "PUT",
        &path,
        Some(&server.manager_token),
        Some("policy-security"),
        body.clone(),
    )
    .await;
    assert_eq!(created.status, 200, "{created:?}");

    assert_eq!(
        refresh(&server, &server.viewer_token, "viewer-refresh", T0)
            .await
            .status,
        403
    );
    assert_eq!(
        request(
            &server,
            "POST",
            &format!(
                "/api/v1/stock-alerts/{}/{}/acknowledge",
                server.warehouse_a, server.sku.id
            ),
            Some(&server.viewer_token),
            Some("viewer-ack"),
            json!({
                "expected_episode_no": 1,
                "expected_policy_version": 1,
                "acknowledged_at": T1
            }),
        )
        .await
        .status,
        403
    );

    // 受限角色只能看到仓库 A；仓库 B 与同仓被 Explicit Deny 的 SKU 均不得出现。
    let other_path = policy_path(&server, server.warehouse_a, server.other_sku.id);
    assert_eq!(
        request(
            &server,
            "PUT",
            &other_path,
            Some(&server.manager_token),
            Some("policy-other-sku"),
            policy_body(None, 12),
        )
        .await
        .status,
        200
    );
    let warehouse_b_path = policy_path(&server, server.warehouse_b, server.other_sku.id);
    assert_eq!(
        request(
            &server,
            "PUT",
            &warehouse_b_path,
            Some(&server.manager_token),
            Some("policy-warehouse-b"),
            policy_body(None, 12),
        )
        .await
        .status,
        200
    );
    let listed = request(
        &server,
        "GET",
        "/api/v1/stock-policies",
        Some(&server.scoped_token),
        None,
        Value::Null,
    )
    .await;
    assert_eq!(listed.status, 200, "{listed:?}");
    let rows = listed.body.as_array().unwrap();
    assert_eq!(rows.len(), 1, "{listed:?}");
    assert_eq!(rows[0]["warehouse_id"], server.warehouse_a.to_string());
    assert_eq!(rows[0]["sku_id"], server.sku.id.to_string());
    assert_eq!(
        request(
            &server,
            "PUT",
            &warehouse_b_path,
            Some(&server.scoped_token),
            Some("scoped-warehouse-b"),
            policy_body(Some(1), 13),
        )
        .await
        .status,
        403
    );
    assert_eq!(
        request(
            &server,
            "PUT",
            &other_path,
            Some(&server.scoped_token),
            Some("scoped-other-sku"),
            policy_body(Some(1), 13),
        )
        .await
        .status,
        403
    );
    let cross_tenant = request(
        &server,
        "PUT",
        &policy_path(&server, new_id(), server.sku.id),
        Some(&server.manager_token),
        Some("cross-warehouse"),
        body.clone(),
    )
    .await;
    assert_eq!(cross_tenant.status, 404, "{cross_tenant:?}");
    let tenant_override = request(
        &server,
        "PUT",
        &path,
        Some(&server.manager_token),
        Some("tenant-override"),
        json!({
            "tenant_id": new_id(),
            "organization_id": new_id(),
            "target_stock": "35",
            "min_order_qty": "7",
            "order_multiple": "5",
            "lead_time_days": 3,
            "enabled": true,
            "reason": "不得由请求注入租户"
        }),
    )
    .await;
    assert!(tenant_override.status == 400 || tenant_override.status == 422);

    // 盘号商品的聚合证据还必须通过既有 reel 对象范围。
    let reel_sku = server
        .setup
        .create_sku(server.company.tenant_id, "STOCK-REEL-SKU", "盘号商品", true)
        .await
        .unwrap();
    let reel_policy_path = policy_path(&server, server.warehouse_a, reel_sku.id);
    let reel_policy = request(
        &server,
        "PUT",
        &reel_policy_path,
        Some(&server.scoped_token),
        Some("scoped-reel-policy"),
        policy_body(None, 12),
    )
    .await;
    assert_eq!(reel_policy.status, 200, "{reel_policy:?}");
    let reel_a = server
        .inventory
        .receive_reel(cablepilot_core::services::inventory::ReceiveReelCommand {
            tenant_id: server.company.tenant_id,
            organization_id: server.company.organization_id,
            warehouse_id: server.warehouse_a,
            location_id: None,
            sku_id: reel_sku.id,
            reel_code: "STOCK-REEL-A".into(),
            lot_code: None,
            length_m: Decimal::from(10),
            cost_value: Decimal::from(100),
            quality_status: QualityStatus::Released,
            receipt_id: new_id(),
            line_no: 1,
            idempotency_key: "stock-reel-a".into(),
            actor_user_id: None,
        })
        .await
        .unwrap()
        .reel
        .id;
    sqlx::query(
        "INSERT INTO authorization_scopes \
         (tenant_id, subject_type, subject_id, resource_code, scope_type, scope_key, effect) \
         VALUES (?, 'user', ?, 'reel', 'explicit', ?, 'deny')",
    )
    .bind(server.company.tenant_id)
    .bind(server.scoped_user_id)
    .bind(reel_a.to_string())
    .execute(&server.pool)
    .await
    .unwrap();
    let hidden_reel_policy = request(
        &server,
        "GET",
        "/api/v1/stock-policies",
        Some(&server.scoped_token),
        None,
        Value::Null,
    )
    .await;
    assert_eq!(hidden_reel_policy.status, 200, "{hidden_reel_policy:?}");
    let visible_policies = hidden_reel_policy.body.as_array().unwrap();
    assert_eq!(visible_policies.len(), 1, "{hidden_reel_policy:?}");
    assert_eq!(visible_policies[0]["sku_id"], server.sku.id.to_string());
    assert!(!hidden_reel_policy
        .body
        .to_string()
        .contains(&reel_sku.id.to_string()));
    let reel_refresh_path = refresh_path(&server, server.warehouse_a, reel_sku.id);
    let denied_reel_refresh = request(
        &server,
        "POST",
        &reel_refresh_path,
        Some(&server.scoped_token),
        Some("scoped-reel-refresh-denied"),
        json!({ "as_of": T0 }),
    )
    .await;
    assert_eq!(denied_reel_refresh.status, 403, "{denied_reel_refresh:?}");
    let allowed_reel_refresh = request(
        &server,
        "POST",
        &reel_refresh_path,
        Some(&server.manager_token),
        Some("manager-reel-refresh"),
        json!({ "as_of": T0 }),
    )
    .await;
    assert_eq!(allowed_reel_refresh.status, 200, "{allowed_reel_refresh:?}");
}

#[tokio::test]
async fn sku_threshold_http_uses_independent_cas_route_and_normal_patch_preserves_it() {
    let server = spawn_server().await;
    let path = format!("/api/v1/skus/{}", server.sku.id);
    let levels_path = format!("{path}/stock-levels");
    let body = json!({
        "min_stock": "4",
        "safety_stock": "12",
        "expected_version": 1,
        "reason": "独立维护商品阈值"
    });
    assert_eq!(
        request(
            &server,
            "PATCH",
            &levels_path,
            Some(&server.viewer_token),
            Some("viewer-levels"),
            body.clone(),
        )
        .await
        .status,
        403
    );
    assert_eq!(
        request(
            &server,
            "PATCH",
            &levels_path,
            Some(&server.manager_token),
            None,
            body.clone(),
        )
        .await
        .status,
        400
    );
    let updated = request(
        &server,
        "PATCH",
        &levels_path,
        Some(&server.manager_token),
        Some("sku-levels"),
        body.clone(),
    )
    .await;
    assert_eq!(updated.status, 200, "{updated:?}");
    assert_eq!(updated.body["min_stock"], "4");
    assert_eq!(updated.body["safety_stock"], "12");
    assert_eq!(updated.body["version"], 2);
    let replay = request(
        &server,
        "PATCH",
        &levels_path,
        Some(&server.manager_token),
        Some("sku-levels"),
        body,
    )
    .await;
    assert_eq!(replay.body, updated.body);
    let stale = request(
        &server,
        "PATCH",
        &levels_path,
        Some(&server.manager_token),
        Some("sku-levels-stale"),
        json!({
            "min_stock": "5",
            "safety_stock": "13",
            "expected_version": 1,
            "reason": "过期版本"
        }),
    )
    .await;
    assert_eq!(stale.status, 409, "{stale:?}");

    let normal_patch = request(
        &server,
        "PATCH",
        &path,
        Some(&server.manager_token),
        Some("sku-normal-patch"),
        json!({
            "name": "改名但保留阈值",
            "specification": "pcs",
            "expected_version": 2,
            "reason": "普通资料维护"
        }),
    )
    .await;
    assert_eq!(normal_patch.status, 200, "{normal_patch:?}");
    assert_eq!(normal_patch.body["min_stock"], "4");
    assert_eq!(normal_patch.body["safety_stock"], "12");
    let forbidden_threshold_patch = request(
        &server,
        "PATCH",
        &path,
        Some(&server.manager_token),
        Some("sku-normal-patch-forbidden"),
        json!({
            "name": "不得顺带覆盖阈值",
            "safety_stock": "99",
            "expected_version": 3,
            "reason": "越权字段"
        }),
    )
    .await;
    assert!(forbidden_threshold_patch.status == 400 || forbidden_threshold_patch.status == 422);
    let current = request(
        &server,
        "GET",
        &path,
        Some(&server.manager_token),
        None,
        Value::Null,
    )
    .await;
    assert_eq!(current.body["safety_stock"], "12");
    assert_eq!(current.body["version"], 3);
}
