//! 数据范围、敏感字段与拒绝优先的真实 HTTP 回归测试。

use cablepilot_core::ai::AiToolRegistry;
use cablepilot_core::domain::identity::{
    permission, AuthContext, AuthorizationPolicy, NewRole, NewUser,
};
use cablepilot_core::domain::ids::new_id;
use cablepilot_core::domain::reel::QualityStatus;
use cablepilot_core::export::ExportService;
use cablepilot_core::services::inventory::ReceiveReelCommand;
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
use sqlx::Row;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use uuid::Uuid;

const PASSWORD: &str = "authorization-test-password";
const REEL_A: &str = "R-AUTH-A";
const REEL_B: &str = "R-AUTH-B";
const REEL_OTHER_ORG: &str = "R-AUTH-OTHER-ORG";
const SKU_A: &str = "AUTH-SKU-A";
const SKU_B: &str = "AUTH-SKU-B";
const TAX_IDENTIFIER: &str = "91310000AUTH-SECRET";
const PARTNER_PHONE: &str = "13900000001";
const PARTNER_EMAIL: &str = "auth-secret@example.test";
const CREDIT_LIMIT: &str = "987654.32";
const CONTACT_PHONE: &str = "13900000002";
const CONTACT_EMAIL: &str = "contact-secret@example.test";

struct TestServer {
    addr: SocketAddr,
    pool: SqlitePool,
    inventory: InventoryService,
    tenant_id: Uuid,
    organization_id: Uuid,
    manager_id: Uuid,
    restricted_id: Uuid,
    scoped_role_id: Uuid,
    warehouse_a: Uuid,
    cross_tenant_warehouse: Uuid,
    other_organization_warehouse: Uuid,
    reel_a: Uuid,
    reel_b: Uuid,
    other_organization_reel: Uuid,
    sku_a: Uuid,
    sku_b: Uuid,
    partner_id: Uuid,
    manager_token: String,
    restricted_token: String,
    export_dir: String,
    _workdir: tempfile::TempDir,
}

#[derive(Debug)]
struct Response {
    status: u16,
    body: Value,
}

async fn spawn_server() -> TestServer {
    let workdir = tempfile::tempdir().unwrap();
    let db_path = workdir.path().join("authorization.sqlite3");
    let export_dir = workdir.path().join("exports");
    let db = Arc::new(SqliteDatabase::open(&db_path).await.unwrap());
    // 独立 raw pool 只用于插入测试授权和查询导出审计；与仓储共享磁盘 SQLite。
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
        .create_company("数据授权 HTTP 测试公司")
        .await
        .unwrap();
    let warehouse_a = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
    let warehouse_b = new_id();
    sqlx::query(
        "INSERT INTO warehouses (id, tenant_id, organization_id, code, name) VALUES (?, ?, ?, 'WH02', '未授权仓库')",
    )
    .bind(warehouse_b)
    .bind(company.tenant_id)
    .bind(company.organization_id)
    .execute(&pool)
    .await
    .unwrap();

    let foreign_tenant = new_id();
    let foreign_organization = new_id();
    let cross_tenant_warehouse = new_id();
    sqlx::query("INSERT INTO tenants (id, name, created_at) VALUES (?, ?, ?)")
        .bind(foreign_tenant)
        .bind("其他租户")
        .bind(time::OffsetDateTime::now_utc())
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO organizations (id, tenant_id, name) VALUES (?, ?, ?)")
        .bind(foreign_organization)
        .bind(foreign_tenant)
        .bind("其他租户组织")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO warehouses (id, tenant_id, organization_id, code, name) VALUES (?, ?, ?, ?, ?)",
    )
    .bind(cross_tenant_warehouse)
    .bind(foreign_tenant)
    .bind(foreign_organization)
    .bind("WH-CROSS-TENANT")
    .bind("跨租户仓库")
    .execute(&pool)
    .await
    .unwrap();

    let other_organization = new_id();
    let other_organization_warehouse = new_id();
    sqlx::query("INSERT INTO organizations (id, tenant_id, name) VALUES (?, ?, ?)")
        .bind(other_organization)
        .bind(company.tenant_id)
        .bind("同租户其他组织")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO warehouses (id, tenant_id, organization_id, code, name) VALUES (?, ?, ?, ?, ?)",
    )
    .bind(other_organization_warehouse)
    .bind(company.tenant_id)
    .bind(other_organization)
    .bind("WH-OTHER-ORG")
    .bind("同租户其他组织仓库")
    .execute(&pool)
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
    let manager = identity
        .create_user_with_actor(
            company.tenant_id,
            NewUser {
                login_name: "manager".into(),
                display_name: "经理".into(),
                password: Some(PASSWORD.into()),
            },
            &["manager", "admin"],
            Some(admin.id),
        )
        .await
        .unwrap();
    let role = identity
        .create_role(
            company.tenant_id,
            admin.id,
            NewRole {
                role_code: "scoped_reader".into(),
                role_name: "受限读取角色".into(),
                permissions: [
                    permission::INVENTORY_VIEW,
                    permission::INVENTORY_RECEIVE,
                    permission::INVENTORY_ISSUE,
                    permission::INVENTORY_ADJUST,
                    permission::SKU_MANAGE,
                    permission::AI_INVOKE,
                    permission::REPORT_VIEW,
                    permission::PARTNER_MANAGE,
                ]
                .into_iter()
                .map(str::to_string)
                .collect(),
            },
            "authorization-create-scoped-role",
        )
        .await
        .unwrap();
    let restricted = identity
        .create_user_with_actor(
            company.tenant_id,
            NewUser {
                login_name: "restricted".into(),
                display_name: "受限用户".into(),
                password: Some(PASSWORD.into()),
            },
            &[&role.role_code],
            Some(admin.id),
        )
        .await
        .unwrap();

    for (resource, scope_type, scope_key) in [
        ("reel", "warehouse", warehouse_a.id.to_string()),
        (
            "partner",
            "organization",
            company.organization_id.to_string(),
        ),
        ("sku", "organization", company.organization_id.to_string()),
    ] {
        sqlx::query(
            "INSERT INTO authorization_scopes \
             (tenant_id, subject_type, subject_id, resource_code, scope_type, scope_key, effect) \
             VALUES (?, 'role', ?, ?, ?, ?, 'allow')",
        )
        .bind(company.tenant_id)
        .bind(role.id)
        .bind(resource)
        .bind(scope_type)
        .bind(scope_key)
        .execute(&pool)
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO authorization_fields (tenant_id, subject_type, subject_id, field_code, effect) \
         VALUES (?, 'role', ?, '*', 'allow')",
    )
    .bind(company.tenant_id)
    .bind(role.id)
    .execute(&pool)
    .await
    .unwrap();
    for field in [
        "inventory.cost",
        "partner.tax_identifier",
        "partner.phone",
        "partner.email",
        "partner.credit_limit",
    ] {
        sqlx::query(
            "INSERT INTO authorization_fields (tenant_id, subject_type, subject_id, field_code, effect) \
             VALUES (?, 'role', ?, ?, 'deny')",
        )
        .bind(company.tenant_id)
        .bind(role.id)
        .bind(field)
        .execute(&pool)
        .await
        .unwrap();
    }
    // 用户拒绝覆盖角色的仓库 A allow；删除此规则后才验证正例与仓库 B 的默认拒绝。
    sqlx::query(
        "INSERT INTO authorization_scopes \
         (tenant_id, subject_type, subject_id, resource_code, scope_type, scope_key, effect) \
         VALUES (?, 'user', ?, 'reel', 'warehouse', ?, 'deny')",
    )
    .bind(company.tenant_id)
    .bind(restricted.id)
    .bind(warehouse_a.id.to_string())
    .execute(&pool)
    .await
    .unwrap();

    let attachment_objects = Arc::new(
        FileSystemAttachmentStore::new(&workdir.path().join("attachments"))
            .await
            .unwrap(),
    );
    let inventory = InventoryService::new(db.clone());
    let state = AppState {
        company: company.clone(),
        setup,
        inventory: inventory.clone(),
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
        export_dir: export_dir.to_string_lossy().into_owned(),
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
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router(state)).await.unwrap() });

    let mut server = TestServer {
        addr,
        pool,
        inventory,
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        manager_id: manager.id,
        restricted_id: restricted.id,
        scoped_role_id: role.id,
        warehouse_a: warehouse_a.id,
        cross_tenant_warehouse,
        other_organization_warehouse,
        reel_a: Uuid::nil(),
        reel_b: Uuid::nil(),
        other_organization_reel: Uuid::nil(),
        sku_a: Uuid::nil(),
        sku_b: Uuid::nil(),
        partner_id: Uuid::nil(),
        manager_token: String::new(),
        restricted_token: String::new(),
        export_dir: export_dir.to_string_lossy().into_owned(),
        _workdir: workdir,
    };
    server.manager_token = login(&server, "manager").await;

    let sku_a = server
        .request(
            "POST",
            "/api/v1/skus",
            Some(&server.manager_token),
            json!({ "code": SKU_A, "name": "授权仓库电缆", "reel_tracked": true }),
        )
        .await;
    assert_eq!(sku_a.status, 200, "{sku_a:?}");
    server.sku_a = json_id(&sku_a.body);
    let sku_b = server
        .request(
            "POST",
            "/api/v1/skus",
            Some(&server.manager_token),
            json!({ "code": SKU_B, "name": "未授权仓库电缆", "reel_tracked": true }),
        )
        .await;
    assert_eq!(sku_b.status, 200, "{sku_b:?}");
    server.sku_b = json_id(&sku_b.body);

    server.reel_a = receive_reel(
        &server,
        server.warehouse_a,
        server.sku_a,
        REEL_A,
        100,
        "12345.67",
    )
    .await;
    server.reel_b = receive_reel(&server, warehouse_b, server.sku_b, REEL_B, 900, "87654.32").await;
    server.other_organization_reel = server
        .inventory
        .receive_reel(ReceiveReelCommand {
            tenant_id: server.tenant_id,
            organization_id: other_organization,
            warehouse_id: other_organization_warehouse,
            location_id: None,
            sku_id: server.sku_b,
            reel_code: REEL_OTHER_ORG.into(),
            lot_code: None,
            length_m: Decimal::from(450),
            cost_value: "45678.90".parse::<Decimal>().unwrap(),
            quality_status: QualityStatus::Released,
            receipt_id: new_id(),
            line_no: 1,
            idempotency_key: "authorization-receive-other-organization".into(),
            actor_user_id: Some(server.manager_id),
        })
        .await
        .unwrap()
        .reel
        .id;
    // 用户级 Explicit Deny 必须覆盖角色的组织级 Allow。
    sqlx::query(
        "INSERT INTO authorization_scopes \
         (tenant_id, subject_type, subject_id, resource_code, scope_type, scope_key, effect) \
         VALUES (?, 'user', ?, 'sku', 'explicit', ?, 'deny')",
    )
    .bind(server.tenant_id)
    .bind(server.restricted_id)
    .bind(server.sku_a.to_string())
    .execute(&server.pool)
    .await
    .unwrap();

    let partner = server
        .request(
            "POST",
            "/api/v1/partners",
            Some(&server.manager_token),
            json!({
                "partner_code": "AUTH-PARTNER",
                "partner_type": "customer",
                "legal_name": "授权测试客户",
                "display_name": "授权测试客户",
                "tax_identifier": TAX_IDENTIFIER,
                "phone": PARTNER_PHONE,
                "email": PARTNER_EMAIL,
                "payment_term_days": 30,
                "credit_limit": CREDIT_LIMIT
            }),
        )
        .await;
    assert_eq!(partner.status, 200, "{partner:?}");
    server.partner_id = json_id(&partner.body);
    let contact = server
        .request(
            "POST",
            &format!("/api/v1/partners/{}/contacts", server.partner_id),
            Some(&server.manager_token),
            json!({
                "name": "授权测试联系人",
                "phone": CONTACT_PHONE,
                "email": CONTACT_EMAIL,
                "role_title": "采购",
                "is_primary": true
            }),
        )
        .await;
    assert_eq!(contact.status, 200, "{contact:?}");
    server.restricted_token = login(&server, "restricted").await;
    server
}

async fn receive_reel(
    server: &TestServer,
    warehouse_id: Uuid,
    sku_id: Uuid,
    code: &str,
    length: i64,
    cost: &str,
) -> Uuid {
    server
        .inventory
        .clone()
        .receive_reel(ReceiveReelCommand {
            tenant_id: server.tenant_id,
            organization_id: server.organization_id,
            warehouse_id,
            location_id: None,
            sku_id,
            reel_code: code.into(),
            lot_code: None,
            length_m: Decimal::from(length),
            cost_value: cost.parse::<Decimal>().unwrap(),
            quality_status: QualityStatus::Released,
            receipt_id: new_id(),
            line_no: 1,
            idempotency_key: format!("authorization-receive-{code}"),
            actor_user_id: Some(server.manager_id),
        })
        .await
        .unwrap()
        .reel
        .id
}

async fn login(server: &TestServer, login_name: &str) -> String {
    let response = server
        .request(
            "POST",
            "/api/v1/auth/login",
            None,
            json!({ "login_name": login_name, "password": PASSWORD }),
        )
        .await;
    assert_eq!(response.status, 200, "{response:?}");
    response.body["token"].as_str().unwrap().to_string()
}

impl TestServer {
    async fn request(
        &self,
        method: &str,
        path: &str,
        token: Option<&str>,
        body: Value,
    ) -> Response {
        request(self, method, path, token, Some(body)).await
    }
}

async fn request_with_idempotency(
    server: &TestServer,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Value,
    key: &str,
) -> Response {
    request_inner(server, method, path, token, Some(body), Some(key)).await
}

async fn request(
    server: &TestServer,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> Response {
    request_inner(server, method, path, token, body, None).await
}

async fn request_inner(
    server: &TestServer,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<Value>,
    idempotency_key: Option<&str>,
) -> Response {
    let body = body.map(|value| value.to_string()).unwrap_or_default();
    let mut stream = tokio::net::TcpStream::connect(server.addr).await.unwrap();
    let mut headers = format!("Host: {}\r\nConnection: close\r\n", server.addr);
    if let Some(token) = token {
        headers.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    if let Some(key) = idempotency_key {
        headers.push_str(&format!("Idempotency-Key: {key}\r\n"));
    }
    if !body.is_empty() {
        headers.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            body.len()
        ));
    }
    stream
        .write_all(format!("{method} {path} HTTP/1.1\r\n{headers}\r\n{body}").as_bytes())
        .await
        .unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let header_end = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .unwrap();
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

fn json_id(value: &Value) -> Uuid {
    value["id"].as_str().unwrap().parse().unwrap()
}

async fn allow_authorized_reel(server: &TestServer) {
    let removed = sqlx::query(
        "DELETE FROM authorization_scopes WHERE tenant_id = ? AND subject_type = 'user' \
         AND subject_id = ? AND resource_code = 'reel' AND scope_type = 'warehouse' AND scope_key = ?",
    )
    .bind(server.tenant_id)
    .bind(server.restricted_id)
    .bind(server.warehouse_a.to_string())
    .execute(&server.pool)
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(removed, 1);
}

fn assert_fields_absent(value: &Value, fields: &[&str]) {
    let object = value.as_object().expect("JSON object");
    for field in fields {
        assert!(
            !object.contains_key(*field),
            "拒绝字段仍泄露: {field}: {value}"
        );
    }
}

fn assert_sales_unit_price_absent(value: &Value) {
    match value {
        Value::Object(object) => {
            for field in ["unit_price", "original_unit_price"] {
                assert!(
                    !object.contains_key(field),
                    "销售单价字段仍泄露: {field}: {value}"
                );
            }
            for child in object.values() {
                assert_sales_unit_price_absent(child);
            }
        }
        Value::Array(items) => {
            for item in items {
                assert_sales_unit_price_absent(item);
            }
        }
        _ => {}
    }
}

fn assert_inventory_cost_absent(value: &Value) {
    match value {
        Value::Object(object) => {
            for field in [
                "unit_cost",
                "unit_cost_value",
                "cost_value",
                "cost_out",
                "remaining_cost_value",
                "shipped_cost_value",
                "received_cost_value",
                "difference_cost_value",
                "transferred_cost_value",
                "original_unit_cost",
                "cost_delta",
                "cost_amount",
                "returned_cost",
                "recorded_remaining_cost",
                "rebuilt_from_ledger_cost",
            ] {
                assert!(
                    !object.contains_key(field),
                    "库存成本字段仍泄露: {field}: {value}"
                );
            }
            for child in object.values() {
                assert_inventory_cost_absent(child);
            }
        }
        Value::Array(items) => {
            for child in items {
                assert_inventory_cost_absent(child);
            }
        }
        _ => {}
    }
}

#[tokio::test]
async fn authorization_management_is_atomic_idempotent_and_invalidates_sessions() {
    let server = spawn_server().await;
    allow_authorized_reel(&server).await;
    let role_path = format!("/api/v1/roles/{}/authorization", server.scoped_role_id);
    let user_path = format!("/api/v1/users/{}/authorization", server.restricted_id);

    let catalog = request(
        &server,
        "GET",
        "/api/v1/authorization/catalog",
        Some(&server.manager_token),
        None,
    )
    .await;
    assert_eq!(catalog.status, 200, "{catalog:?}");
    assert!(catalog.body["resources"]
        .as_array()
        .unwrap()
        .contains(&json!("reel")));
    assert!(catalog.body["resources"]
        .as_array()
        .unwrap()
        .contains(&json!("fulfillment_plan")));
    assert!(catalog.body["fields"]
        .as_array()
        .unwrap()
        .contains(&json!("inventory.cost")));
    assert_eq!(
        request(
            &server,
            "GET",
            "/api/v1/authorization/catalog",
            Some(&server.restricted_token),
            None,
        )
        .await
        .status,
        403
    );

    let before = request(
        &server,
        "GET",
        &role_path,
        Some(&server.manager_token),
        None,
    )
    .await;
    assert_eq!(before.status, 200, "{before:?}");
    let version = before.body["version"].as_i64().unwrap();
    let body = json!({
        "expected_version": version,
        "reason": "收紧仓库范围并隐藏成本",
        "policy": {
            "data_scopes": [
                { "resource": "reel", "scope_type": "warehouse", "scope_key": server.warehouse_a.to_string(), "effect": "allow" },
                { "resource": "partner", "scope_type": "organization", "scope_key": server.organization_id.to_string(), "effect": "allow" }
            ],
            "field_permissions": [
                { "field": "*", "effect": "allow" },
                { "field": "inventory.cost", "effect": "deny" }
            ]
        }
    });
    let saved = request_with_idempotency(
        &server,
        "PUT",
        &role_path,
        Some(&server.manager_token),
        body.clone(),
        "authorization-role-replace",
    )
    .await;
    assert_eq!(saved.status, 200, "{saved:?}");
    assert_eq!(saved.body["version"], version + 1);
    assert_eq!(saved.body["policy"], body["policy"]);

    let replay = request_with_idempotency(
        &server,
        "PUT",
        &role_path,
        Some(&server.manager_token),
        body.clone(),
        "authorization-role-replace",
    )
    .await;
    assert_eq!(replay.status, 200, "{replay:?}");
    assert_eq!(replay.body, saved.body);

    let mut changed = body.clone();
    changed["reason"] = json!("不同请求");
    assert_eq!(
        request_with_idempotency(
            &server,
            "PUT",
            &role_path,
            Some(&server.manager_token),
            changed,
            "authorization-role-replace",
        )
        .await
        .status,
        409
    );
    assert_eq!(
        request_with_idempotency(
            &server,
            "PUT",
            &role_path,
            Some(&server.manager_token),
            body.clone(),
            "authorization-role-stale-version",
        )
        .await
        .status,
        409
    );

    assert_eq!(
        request(
            &server,
            "GET",
            "/api/v1/reels",
            Some(&server.restricted_token),
            None,
        )
        .await
        .status,
        401,
        "角色授权变化必须立即使旧会话失效"
    );
    let new_token = login(&server, "restricted").await;
    let reels = request(&server, "GET", "/api/v1/reels", Some(&new_token), None).await;
    assert_eq!(reels.status, 200, "{reels:?}");
    assert_eq!(reels.body.as_array().unwrap().len(), 1);
    assert_eq!(reels.body[0]["id"], server.reel_a.to_string());
    assert_fields_absent(&reels.body[0], &["remaining_cost_value"]);

    let user_before = request(
        &server,
        "GET",
        &user_path,
        Some(&server.manager_token),
        None,
    )
    .await;
    assert_eq!(user_before.status, 200, "{user_before:?}");
    let user_version = user_before.body["version"].as_i64().unwrap();
    let user_body = json!({
        "expected_version": user_version,
        "reason": "个人额外拒绝仓库 A",
        "policy": {
            "data_scopes": [
                { "resource": "reel", "scope_type": "warehouse", "scope_key": server.warehouse_a.to_string(), "effect": "deny" }
            ],
            "field_permissions": []
        }
    });
    let user_saved = request_with_idempotency(
        &server,
        "PUT",
        &user_path,
        Some(&server.manager_token),
        user_body,
        "authorization-user-replace",
    )
    .await;
    assert_eq!(user_saved.status, 200, "{user_saved:?}");
    assert_eq!(user_saved.body["version"], user_version + 1);
    assert_eq!(
        request(&server, "GET", "/api/v1/reels", Some(&new_token), None,)
            .await
            .status,
        401
    );

    let audits = sqlx::query(
        "SELECT COUNT(*) FROM audit_events WHERE tenant_id = ? AND action = 'authorization.updated' \
         AND actor_user_id = ? AND target_id IN (?, ?)",
    )
    .bind(server.tenant_id)
    .bind(server.manager_id)
    .bind(server.scoped_role_id)
    .bind(server.restricted_id)
    .fetch_one(&server.pool)
    .await
    .unwrap();
    assert_eq!(audits.get::<i64, _>(0), 2);
}

#[tokio::test]
async fn reel_reads_enforce_default_deny_and_user_deny_precedence() {
    let server = spawn_server().await;
    assert_eq!(
        request(&server, "GET", "/api/v1/reels", None, None)
            .await
            .status,
        401
    );

    let manager = request(
        &server,
        "GET",
        "/api/v1/reels",
        Some(&server.manager_token),
        None,
    )
    .await;
    assert_eq!(manager.status, 200, "{manager:?}");
    assert_eq!(manager.body.as_array().unwrap().len(), 2);
    assert!(manager.body.as_array().unwrap().iter().any(|reel| {
        reel["id"] == server.reel_a.to_string() && reel.get("remaining_cost_value").is_some()
    }));

    let denied = request(
        &server,
        "GET",
        "/api/v1/reels",
        Some(&server.restricted_token),
        None,
    )
    .await;
    assert_eq!(denied.status, 200, "{denied:?}");
    assert_eq!(denied.body, json!([]), "用户 deny 应覆盖角色 allow");
    for reel_id in [server.reel_a, server.reel_b] {
        let events = request(
            &server,
            "GET",
            &format!("/api/v1/reels/{reel_id}/events"),
            Some(&server.restricted_token),
            None,
        )
        .await;
        assert_eq!(events.status, 403, "{events:?}");
    }

    allow_authorized_reel(&server).await;
    let allowed = request(
        &server,
        "GET",
        "/api/v1/reels",
        Some(&server.restricted_token),
        None,
    )
    .await;
    assert_eq!(allowed.status, 200, "{allowed:?}");
    let reels = allowed.body.as_array().unwrap();
    assert_eq!(reels.len(), 1, "仓库 B 无规则时必须默认拒绝");
    assert_eq!(reels[0]["id"], server.reel_a.to_string());
    assert_eq!(reels[0]["reel_code"], REEL_A);
    assert_fields_absent(&reels[0], &["remaining_cost_value"]);
    assert!(!allowed.body.to_string().contains("12345.67"));

    let events_a = request(
        &server,
        "GET",
        &format!("/api/v1/reels/{}/events", server.reel_a),
        Some(&server.restricted_token),
        None,
    )
    .await;
    assert_eq!(events_a.status, 200, "{events_a:?}");
    assert!(!events_a.body.as_array().unwrap().is_empty());
    assert!(events_a
        .body
        .as_array()
        .unwrap()
        .iter()
        .all(|event| event["reel_id"] == server.reel_a.to_string()));
    let events_b = request(
        &server,
        "GET",
        &format!("/api/v1/reels/{}/events", server.reel_b),
        Some(&server.restricted_token),
        None,
    )
    .await;
    assert_eq!(events_b.status, 403, "{events_b:?}");
}

#[tokio::test]
async fn partner_and_contact_reads_redact_denied_sensitive_fields() {
    let server = spawn_server().await;
    let manager = request(
        &server,
        "GET",
        "/api/v1/partners",
        Some(&server.manager_token),
        None,
    )
    .await;
    assert_eq!(manager.status, 200, "{manager:?}");
    assert_eq!(manager.body[0]["tax_identifier"], TAX_IDENTIFIER);
    assert_eq!(manager.body[0]["phone"], PARTNER_PHONE);
    assert_eq!(manager.body[0]["email"], PARTNER_EMAIL);
    assert_eq!(manager.body[0]["credit_limit"], CREDIT_LIMIT);

    let partners = request(
        &server,
        "GET",
        "/api/v1/partners",
        Some(&server.restricted_token),
        None,
    )
    .await;
    assert_eq!(partners.status, 200, "{partners:?}");
    assert_eq!(partners.body.as_array().unwrap().len(), 1);
    assert_eq!(partners.body[0]["id"], server.partner_id.to_string());
    assert_fields_absent(
        &partners.body[0],
        &["tax_identifier", "phone", "email", "credit_limit"],
    );
    for secret in [TAX_IDENTIFIER, PARTNER_PHONE, PARTNER_EMAIL, CREDIT_LIMIT] {
        assert!(
            !partners.body.to_string().contains(secret),
            "伙伴列表泄露 {secret}"
        );
    }

    let contacts_path = format!("/api/v1/partners/{}/contacts", server.partner_id);
    let manager_contacts = request(
        &server,
        "GET",
        &contacts_path,
        Some(&server.manager_token),
        None,
    )
    .await;
    assert_eq!(manager_contacts.status, 200, "{manager_contacts:?}");
    assert_eq!(manager_contacts.body[0]["phone"], CONTACT_PHONE);
    assert_eq!(manager_contacts.body[0]["email"], CONTACT_EMAIL);
    let contacts = request(
        &server,
        "GET",
        &contacts_path,
        Some(&server.restricted_token),
        None,
    )
    .await;
    assert_eq!(contacts.status, 200, "{contacts:?}");
    assert_eq!(contacts.body.as_array().unwrap().len(), 1);
    assert_fields_absent(&contacts.body[0], &["phone", "email"]);
    for secret in [CONTACT_PHONE, CONTACT_EMAIL] {
        assert!(
            !contacts.body.to_string().contains(secret),
            "联系人列表泄露 {secret}"
        );
    }
}

#[tokio::test]
async fn sales_reads_and_mutations_redact_unit_price() {
    let server = spawn_server().await;
    let quote_body = json!({
        "customer_id": server.partner_id,
        "warehouse_id": server.warehouse_a,
        "valid_until": null,
        "note": "单价权限回归",
        "lines": [{ "sku_id": server.sku_a, "quoted_qty": "2.000000", "unit_price": "12.500000" }]
    });
    let order_body = json!({
        "customer_id": server.partner_id,
        "warehouse_id": server.warehouse_a,
        "note": "单价权限回归",
        "lines": [{ "sku_id": server.sku_a, "ordered_qty": "2.000000", "unit_price": "12.500000" }]
    });

    let allowed_quote = server
        .request(
            "POST",
            "/api/v1/quotes",
            Some(&server.manager_token),
            quote_body.clone(),
        )
        .await;
    assert_eq!(allowed_quote.status, 200, "{allowed_quote:?}");
    assert_eq!(allowed_quote.body[1][0]["unit_price"], "12.5");
    let allowed_order = server
        .request(
            "POST",
            "/api/v1/sales/orders",
            Some(&server.manager_token),
            order_body.clone(),
        )
        .await;
    assert_eq!(allowed_order.status, 200, "{allowed_order:?}");
    assert_eq!(allowed_order.body[1][0]["unit_price"], "12.5");

    let user_path = format!("/api/v1/users/{}/authorization", server.manager_id);
    let before = request(
        &server,
        "GET",
        &user_path,
        Some(&server.manager_token),
        None,
    )
    .await;
    assert_eq!(before.status, 200, "{before:?}");
    let version = before.body["version"].as_i64().unwrap();
    let saved = request_with_idempotency(
        &server,
        "PUT",
        &user_path,
        Some(&server.manager_token),
        json!({
            "expected_version": version,
            "reason": "禁止查看销售单价但保留财务金额",
            "policy": {
                "data_scopes": [],
                "field_permissions": [
                    { "field": "*", "effect": "allow" },
                    { "field": "sales.unit_price", "effect": "deny" }
                ]
            }
        }),
        "authorization-sales-unit-price-deny",
    )
    .await;
    assert_eq!(saved.status, 200, "{saved:?}");
    let denied_token = login(&server, "manager").await;

    let denied_quote = server
        .request("POST", "/api/v1/quotes", Some(&denied_token), quote_body)
        .await;
    assert_eq!(denied_quote.status, 200, "{denied_quote:?}");
    assert_sales_unit_price_absent(&denied_quote.body);
    let denied_order = server
        .request(
            "POST",
            "/api/v1/sales/orders",
            Some(&denied_token),
            order_body,
        )
        .await;
    assert_eq!(denied_order.status, 200, "{denied_order:?}");
    assert_sales_unit_price_absent(&denied_order.body);

    for path in ["/api/v1/quotes", "/api/v1/sales/orders"] {
        let response = request(&server, "GET", path, Some(&denied_token), None).await;
        assert_eq!(response.status, 200, "{response:?}");
        assert!(!response.body.as_array().unwrap().is_empty());
        assert_sales_unit_price_absent(&response.body);
    }
}

#[tokio::test]
async fn ai_inventory_tools_only_return_authorized_reels_without_cost() {
    let server = spawn_server().await;
    allow_authorized_reel(&server).await;

    let summary = server
        .request(
            "POST",
            "/api/v1/ai/tools/invoke",
            Some(&server.restricted_token),
            json!({ "tool": "inventory_summary", "params": {} }),
        )
        .await;
    assert_eq!(summary.status, 200, "{summary:?}");
    assert_eq!(summary.body["summary"], "共 1 盘在授权范围");
    let rows = summary.body["data"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["sku_id"], server.sku_a.to_string());
    assert_eq!(rows[0]["reels"], 1);
    assert_eq!(rows[0]["total_length_m"], "100");
    assert_fields_absent(&rows[0], &["total_cost"]);
    assert!(!summary.body.to_string().contains(&server.sku_b.to_string()));
    assert!(!summary.body.to_string().contains("12345.67"));

    let lookup = server
        .request(
            "POST",
            "/api/v1/ai/tools/invoke",
            Some(&server.restricted_token),
            json!({ "tool": "reel_lookup", "params": { "reel_code_prefix": "R-AUTH-" } }),
        )
        .await;
    assert_eq!(lookup.status, 200, "{lookup:?}");
    let matches = lookup.body["data"].as_array().unwrap();
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0]["reel_code"], REEL_A);
    assert_eq!(matches[0]["remaining_m"], "100");
    assert!(!lookup.body.to_string().contains(REEL_B));

    let denied_lookup = server
        .request(
            "POST",
            "/api/v1/ai/tools/invoke",
            Some(&server.restricted_token),
            json!({ "tool": "reel_lookup", "params": { "reel_code_prefix": REEL_B } }),
        )
        .await;
    assert_eq!(denied_lookup.status, 200, "{denied_lookup:?}");
    assert_eq!(denied_lookup.body["data"], json!([]));
}

#[tokio::test]
async fn reel_export_filters_scope_hides_cost_and_records_audit() {
    let server = spawn_server().await;
    allow_authorized_reel(&server).await;
    let exported = request(
        &server,
        "GET",
        "/api/v1/export/reels",
        Some(&server.restricted_token),
        None,
    )
    .await;
    assert_eq!(exported.status, 200, "{exported:?}");
    assert_eq!(exported.body["rows"], 1);
    let path = exported.body["path"].as_str().unwrap();
    assert!(path.starts_with(&server.export_dir));
    let csv = std::fs::read_to_string(path).unwrap();
    let mut lines = csv.trim_start_matches('\u{feff}').lines();
    let header = lines.next().unwrap();
    assert!(!header.contains(REEL_A), "CSV 表头不应包含盘号");
    assert!(header.contains("盘号"));
    assert!(!header.contains("剩余成本"), "成本列必须按字段授权隐藏");
    let rows = lines.collect::<Vec<_>>();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].contains(REEL_A));
    assert!(rows[0].contains(&server.sku_a.to_string()));
    assert!(!csv.contains(REEL_B));
    assert!(!csv.contains(&server.sku_b.to_string()));
    assert!(!csv.contains("12345.67"));

    let details: Vec<String> = sqlx::query_scalar(
        "SELECT detail_json FROM audit_events WHERE tenant_id = ? AND actor_user_id = ? \
         AND action = 'export.created' AND target_type = 'export'",
    )
    .bind(server.tenant_id)
    .bind(server.restricted_id)
    .fetch_all(&server.pool)
    .await
    .unwrap();
    assert!(details.iter().any(|detail| {
        let detail: Value = serde_json::from_str(detail).unwrap();
        detail["dataset"] == "reels" && detail["rows"] == 1
    }));
}

#[tokio::test]
async fn inventory_routes_resolve_actual_organization_before_access() {
    let server = spawn_server().await;

    let warehouses = request(
        &server,
        "GET",
        "/api/v1/warehouses",
        Some(&server.manager_token),
        None,
    )
    .await;
    assert_eq!(warehouses.status, 200, "{warehouses:?}");
    assert_eq!(warehouses.body.as_array().unwrap().len(), 2);
    assert!(!warehouses
        .body
        .to_string()
        .contains(&server.cross_tenant_warehouse.to_string()));
    assert!(!warehouses
        .body
        .to_string()
        .contains(&server.other_organization_warehouse.to_string()));

    let reels = request(
        &server,
        "GET",
        "/api/v1/reels",
        Some(&server.manager_token),
        None,
    )
    .await;
    assert_eq!(reels.status, 200, "{reels:?}");
    assert_eq!(reels.body.as_array().unwrap().len(), 2);
    assert!(!reels.body.to_string().contains(REEL_OTHER_ORG));

    for (index, warehouse_id) in [
        server.cross_tenant_warehouse,
        server.other_organization_warehouse,
    ]
    .into_iter()
    .enumerate()
    {
        let rejected = request_with_idempotency(
            &server,
            "POST",
            "/api/v1/reels/receive",
            Some(&server.manager_token),
            json!({
                "warehouse_id": warehouse_id,
                "sku_id": server.sku_a,
                "reel_code": format!("R-REJECTED-{index}"),
                "length_m": "100",
                "cost_value": "12345.67",
                "quality_status": "released",
                "receipt_id": new_id()
            }),
            &format!("receive-outside-organization-{index}"),
        )
        .await;
        assert_eq!(rejected.status, 404, "{rejected:?}");
    }

    let reel_id = server.other_organization_reel;
    for (method, path, body) in [
        (
            "POST",
            format!("/api/v1/reels/{reel_id}/cut"),
            json!({
                "planned_length_m": "10",
                "actual_length_m": "10",
                "loss_length_m": "0",
                "tolerance_m": "0",
                "issue_id": new_id()
            }),
        ),
        (
            "POST",
            format!("/api/v1/reels/{reel_id}/issue-whole"),
            json!({ "issue_id": new_id() }),
        ),
        (
            "POST",
            format!("/api/v1/reels/{reel_id}/transfer"),
            json!({
                "from_warehouse_id": server.other_organization_warehouse,
                "to_warehouse_id": server.warehouse_a,
                "transfer_id": new_id(),
                "expected_version": 1,
                "reason": "跨组织移库必须拒绝"
            }),
        ),
        (
            "POST",
            format!("/api/v1/reels/{reel_id}/freeze"),
            json!({
                "operation_id": new_id(),
                "expected_version": 1,
                "reason": "跨组织冻结必须拒绝"
            }),
        ),
        (
            "POST",
            format!("/api/v1/reels/{reel_id}/unfreeze"),
            json!({
                "operation_id": new_id(),
                "expected_version": 1,
                "reason": "跨组织解冻必须拒绝"
            }),
        ),
    ] {
        let rejected = request_with_idempotency(
            &server,
            method,
            &path,
            Some(&server.manager_token),
            body,
            &format!("cross-org-{path}"),
        )
        .await;
        assert_eq!(rejected.status, 404, "{rejected:?}");
    }
    for suffix in ["events", "reconcile"] {
        let rejected = request(
            &server,
            "GET",
            &format!("/api/v1/reels/{reel_id}/{suffix}"),
            Some(&server.manager_token),
            None,
        )
        .await;
        assert_eq!(rejected.status, 404, "{rejected:?}");
    }

    let plan = server
        .request(
            "POST",
            "/api/v1/cut-plans/propose",
            Some(&server.manager_token),
            json!({
                "demands": [{ "order_line_id": new_id(), "length_m": "400", "quantity": 2 }],
                "loss_per_cut_m": "0",
                "min_sellable_remnant_m": "0",
                "heuristic": "best_fit"
            }),
        )
        .await;
    assert_eq!(plan.status, 200, "{plan:?}");
    let allocations = plan.body["allocations"].as_array().unwrap();
    assert_eq!(allocations.len(), 2);
    assert!(allocations
        .iter()
        .all(|item| item["reel_id"] == server.reel_b.to_string()));
    assert!(!plan.body.to_string().contains(REEL_OTHER_ORG));

    let rejected_plan = server
        .request(
            "POST",
            "/api/v1/cut-plans/propose",
            Some(&server.manager_token),
            json!({
                "demands": [{ "order_line_id": new_id(), "length_m": "10", "quantity": 1 }],
                "reel_ids": [reel_id],
                "loss_per_cut_m": "0",
                "min_sellable_remnant_m": "0",
                "heuristic": "best_fit"
            }),
        )
        .await;
    assert_eq!(rejected_plan.status, 404, "{rejected_plan:?}");
}

#[tokio::test]
async fn sku_explicit_deny_filters_reads_and_blocks_status_writes() {
    let server = spawn_server().await;

    let listed = request(
        &server,
        "GET",
        "/api/v1/skus",
        Some(&server.restricted_token),
        None,
    )
    .await;
    assert_eq!(listed.status, 200, "{listed:?}");
    assert_eq!(listed.body.as_array().unwrap().len(), 1);
    assert_eq!(listed.body[0]["id"], server.sku_b.to_string());

    let denied_path = format!("/api/v1/skus/{}", server.sku_a);
    let denied_read = request(
        &server,
        "GET",
        &denied_path,
        Some(&server.restricted_token),
        None,
    )
    .await;
    assert_eq!(denied_read.status, 403, "{denied_read:?}");
    let denied_status = request_with_idempotency(
        &server,
        "POST",
        &format!("{denied_path}/status"),
        Some(&server.restricted_token),
        json!({
            "status": "inactive",
            "expected_version": 1,
            "reason": "Explicit Deny 不得绕过"
        }),
        "sku-explicit-deny-status",
    )
    .await;
    assert_eq!(denied_status.status, 403, "{denied_status:?}");
    let denied_update = request_with_idempotency(
        &server,
        "PATCH",
        &denied_path,
        Some(&server.restricted_token),
        json!({
            "name": "不得修改",
            "expected_version": 1,
            "reason": "Explicit Deny 不得绕过"
        }),
        "sku-explicit-deny-update",
    )
    .await;
    assert_eq!(denied_update.status, 403, "{denied_update:?}");

    let unchanged = request(
        &server,
        "GET",
        &denied_path,
        Some(&server.manager_token),
        None,
    )
    .await;
    assert_eq!(unchanged.status, 200, "{unchanged:?}");
    assert_eq!(unchanged.body["status"], "active");
    assert_eq!(unchanged.body["version"], 1);

    let allowed_path = format!("/api/v1/skus/{}", server.sku_b);
    let allowed_read = request(
        &server,
        "GET",
        &allowed_path,
        Some(&server.restricted_token),
        None,
    )
    .await;
    assert_eq!(allowed_read.status, 200, "{allowed_read:?}");
    let changed = request_with_idempotency(
        &server,
        "POST",
        &format!("{allowed_path}/status"),
        Some(&server.restricted_token),
        json!({
            "status": "inactive",
            "expected_version": 1,
            "reason": "组织范围内允许启停"
        }),
        "sku-explicit-allow-status",
    )
    .await;
    assert_eq!(changed.status, 200, "{changed:?}");
    assert_eq!(changed.body["status"], "inactive");
}

#[tokio::test]
async fn reel_explicit_deny_filters_candidates_and_blocks_known_id_paths() {
    let server = spawn_server().await;
    allow_authorized_reel(&server).await;
    sqlx::query(
        "INSERT INTO authorization_scopes \
         (tenant_id, subject_type, subject_id, resource_code, scope_type, scope_key, effect) \
         VALUES (?, 'user', ?, 'reel', 'explicit', ?, 'deny')",
    )
    .bind(server.tenant_id)
    .bind(server.restricted_id)
    .bind(server.reel_a.to_string())
    .execute(&server.pool)
    .await
    .unwrap();

    let listed = request(
        &server,
        "GET",
        "/api/v1/reels",
        Some(&server.restricted_token),
        None,
    )
    .await;
    assert_eq!(listed.status, 200, "{listed:?}");
    assert_eq!(listed.body, json!([]));

    let reel_id = server.reel_a;
    for (method, path, body) in [
        (
            "POST",
            format!("/api/v1/reels/{reel_id}/cut"),
            json!({
                "planned_length_m": "10",
                "actual_length_m": "10",
                "loss_length_m": "0",
                "tolerance_m": "0",
                "issue_id": new_id()
            }),
        ),
        (
            "POST",
            format!("/api/v1/reels/{reel_id}/issue-whole"),
            json!({ "issue_id": new_id() }),
        ),
        (
            "POST",
            format!("/api/v1/reels/{reel_id}/transfer"),
            json!({
                "from_warehouse_id": server.warehouse_a,
                "to_warehouse_id": server.warehouse_a,
                "transfer_id": new_id(),
                "expected_version": 1,
                "reason": "对象拒绝必须先于业务校验"
            }),
        ),
        (
            "POST",
            format!("/api/v1/reels/{reel_id}/freeze"),
            json!({
                "operation_id": new_id(),
                "expected_version": 1,
                "reason": "对象拒绝"
            }),
        ),
        (
            "POST",
            format!("/api/v1/reels/{reel_id}/unfreeze"),
            json!({
                "operation_id": new_id(),
                "expected_version": 1,
                "reason": "对象拒绝"
            }),
        ),
    ] {
        let rejected = request_with_idempotency(
            &server,
            method,
            &path,
            Some(&server.restricted_token),
            body,
            &format!("reel-explicit-deny-{path}"),
        )
        .await;
        assert_eq!(rejected.status, 403, "{rejected:?}");
    }
    for suffix in ["events", "reconcile"] {
        let rejected = request(
            &server,
            "GET",
            &format!("/api/v1/reels/{reel_id}/{suffix}"),
            Some(&server.restricted_token),
            None,
        )
        .await;
        assert_eq!(rejected.status, 403, "{rejected:?}");
    }

    let rejected_plan = server
        .request(
            "POST",
            "/api/v1/cut-plans/propose",
            Some(&server.restricted_token),
            json!({
                "demands": [{ "order_line_id": new_id(), "length_m": "10", "quantity": 1 }],
                "reel_ids": [reel_id],
                "loss_per_cut_m": "0",
                "min_sellable_remnant_m": "0",
                "heuristic": "best_fit"
            }),
        )
        .await;
    assert_eq!(rejected_plan.status, 403, "{rejected_plan:?}");
    let empty_plan = server
        .request(
            "POST",
            "/api/v1/cut-plans/propose",
            Some(&server.restricted_token),
            json!({
                "demands": [{ "order_line_id": new_id(), "length_m": "10", "quantity": 1 }],
                "loss_per_cut_m": "0",
                "min_sellable_remnant_m": "0",
                "heuristic": "best_fit"
            }),
        )
        .await;
    assert_eq!(empty_plan.status, 200, "{empty_plan:?}");
    assert_eq!(empty_plan.body["allocations"], json!([]));
    assert!(!empty_plan.body.to_string().contains(REEL_A));
}

#[tokio::test]
async fn reel_write_responses_redact_inventory_cost_recursively() {
    let server = spawn_server().await;
    allow_authorized_reel(&server).await;
    let destination = new_id();
    sqlx::query(
        "INSERT INTO warehouses (id, tenant_id, organization_id, code, name) VALUES (?, ?, ?, ?, ?)",
    )
    .bind(destination)
    .bind(server.tenant_id)
    .bind(server.organization_id)
    .bind("WH-COST-REDACT")
    .bind("成本脱敏目的仓")
    .execute(&server.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO authorization_scopes \
         (tenant_id, subject_type, subject_id, resource_code, scope_type, scope_key, effect) \
         VALUES (?, 'role', ?, 'reel', 'warehouse', ?, 'allow')",
    )
    .bind(server.tenant_id)
    .bind(server.scoped_role_id)
    .bind(destination.to_string())
    .execute(&server.pool)
    .await
    .unwrap();

    let receive_body = json!({
        "warehouse_id": server.warehouse_a,
        "sku_id": server.sku_b,
        "reel_code": "R-COST-REDACT",
        "length_m": "100",
        "cost_value": "12345.67",
        "quality_status": "released",
        "receipt_id": new_id()
    });
    let received = request_with_idempotency(
        &server,
        "POST",
        "/api/v1/reels/receive",
        Some(&server.restricted_token),
        receive_body.clone(),
        "cost-redact-receive",
    )
    .await;
    assert_eq!(received.status, 200, "{received:?}");
    assert_inventory_cost_absent(&received.body);
    let reel_id = json_id(&received.body["reel"]);
    let replay = request_with_idempotency(
        &server,
        "POST",
        "/api/v1/reels/receive",
        Some(&server.restricted_token),
        receive_body,
        "cost-redact-receive",
    )
    .await;
    assert_eq!(replay.status, 200, "{replay:?}");
    assert_inventory_cost_absent(&replay.body);

    let cut = request_with_idempotency(
        &server,
        "POST",
        &format!("/api/v1/reels/{reel_id}/cut"),
        Some(&server.restricted_token),
        json!({
            "planned_length_m": "10",
            "actual_length_m": "10",
            "loss_length_m": "0",
            "tolerance_m": "0",
            "issue_id": new_id()
        }),
        "cost-redact-cut",
    )
    .await;
    assert_eq!(cut.status, 200, "{cut:?}");
    assert_inventory_cost_absent(&cut.body);

    let transfer_body = json!({
        "from_warehouse_id": server.warehouse_a,
        "to_warehouse_id": destination,
        "transfer_id": new_id(),
        "expected_version": 2,
        "reason": "验证移库响应成本脱敏"
    });
    let transferred = request_with_idempotency(
        &server,
        "POST",
        &format!("/api/v1/reels/{reel_id}/transfer"),
        Some(&server.restricted_token),
        transfer_body.clone(),
        "cost-redact-transfer",
    )
    .await;
    assert_eq!(transferred.status, 200, "{transferred:?}");
    assert_inventory_cost_absent(&transferred.body);
    let transfer_replay = request_with_idempotency(
        &server,
        "POST",
        &format!("/api/v1/reels/{reel_id}/transfer"),
        Some(&server.restricted_token),
        transfer_body,
        "cost-redact-transfer",
    )
    .await;
    assert_eq!(transfer_replay.status, 200, "{transfer_replay:?}");
    assert_eq!(transfer_replay.body, transferred.body);
    assert_inventory_cost_absent(&transfer_replay.body);

    let frozen = request_with_idempotency(
        &server,
        "POST",
        &format!("/api/v1/reels/{reel_id}/freeze"),
        Some(&server.restricted_token),
        json!({
            "operation_id": new_id(),
            "expected_version": 3,
            "reason": "验证冻结响应成本脱敏"
        }),
        "cost-redact-freeze",
    )
    .await;
    assert_eq!(frozen.status, 200, "{frozen:?}");
    assert_inventory_cost_absent(&frozen.body);

    let unfrozen = request_with_idempotency(
        &server,
        "POST",
        &format!("/api/v1/reels/{reel_id}/unfreeze"),
        Some(&server.restricted_token),
        json!({
            "operation_id": new_id(),
            "expected_version": 4,
            "reason": "验证解冻响应成本脱敏"
        }),
        "cost-redact-unfreeze",
    )
    .await;
    assert_eq!(unfrozen.status, 200, "{unfrozen:?}");
    assert_inventory_cost_absent(&unfrozen.body);

    let issued = request_with_idempotency(
        &server,
        "POST",
        &format!("/api/v1/reels/{reel_id}/issue-whole"),
        Some(&server.restricted_token),
        json!({ "issue_id": new_id() }),
        "cost-redact-issue",
    )
    .await;
    assert_eq!(issued.status, 200, "{issued:?}");
    assert_inventory_cost_absent(&issued.body);

    let reconciliation = request(
        &server,
        "GET",
        &format!("/api/v1/reels/{reel_id}/reconcile"),
        Some(&server.restricted_token),
        None,
    )
    .await;
    assert_eq!(reconciliation.status, 200, "{reconciliation:?}");
    assert_inventory_cost_absent(&reconciliation.body);

    let manager_reels = request(
        &server,
        "GET",
        "/api/v1/reels",
        Some(&server.manager_token),
        None,
    )
    .await;
    assert_eq!(manager_reels.status, 200, "{manager_reels:?}");
    let stored = manager_reels
        .body
        .as_array()
        .unwrap()
        .iter()
        .find(|reel| reel["id"] == reel_id.to_string())
        .unwrap();
    assert!(stored.get("remaining_cost_value").is_some());
}

async fn insert_http_receivable(
    server: &TestServer,
    document_no: &str,
    amount_e6: i64,
    due_date: &str,
) -> Uuid {
    let id = new_id();
    sqlx::query(
        "INSERT INTO finance_documents \
         (id, tenant_id, organization_id, document_no, direction, partner_id, \
          source_document_type, source_document_id, amount_e6, settled_amount_e6, \
          status, due_date, version, created_at) \
         VALUES (?, ?, ?, ?, 'receivable', ?, 'sales_delivery', ?, ?, 0, 'open', ?, 1, ?)",
    )
    .bind(id)
    .bind(server.tenant_id)
    .bind(server.organization_id)
    .bind(document_no)
    .bind(server.partner_id)
    .bind(new_id())
    .bind(amount_e6)
    .bind(due_date)
    .bind(time::OffsetDateTime::now_utc())
    .execute(&server.pool)
    .await
    .unwrap();
    id
}

#[tokio::test]
async fn finance_http_allocates_across_documents_replays_and_reports_historical_aging() {
    let server = spawn_server().await;
    let as_of = time::OffsetDateTime::now_utc().date();
    let first_due = (as_of - time::Duration::days(61)).to_string();
    let second_due = (as_of - time::Duration::days(30)).to_string();
    let first = insert_http_receivable(&server, "AR-HTTP-001", 100_000_000, &first_due).await;
    let second = insert_http_receivable(&server, "AR-HTTP-002", 200_000_000, &second_due).await;
    let as_of = as_of.to_string();
    let body = json!({
        "allocations": [
            { "finance_document_id": first, "amount": "30" },
            { "finance_document_id": second, "amount": "70" }
        ],
        "method": "bank",
        "note": "跨单 HTTP 收款"
    });

    let missing_key = server
        .request(
            "POST",
            "/api/v1/finance/payments",
            Some(&server.manager_token),
            body.clone(),
        )
        .await;
    assert_eq!(missing_key.status, 400, "{missing_key:?}");

    let posted = request_with_idempotency(
        &server,
        "POST",
        "/api/v1/finance/payments",
        Some(&server.manager_token),
        body.clone(),
        "finance-http-cross-document",
    )
    .await;
    assert_eq!(posted.status, 200, "{posted:?}");
    assert_eq!(posted.body["payment"]["amount"], "100");
    assert!(posted.body["payment"]["finance_document_id"].is_null());
    for (id, settled) in [(first, "30"), (second, "70")] {
        let document = posted.body["documents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|document| document["id"] == id.to_string())
            .unwrap();
        assert_eq!(document["settled_amount"], settled);
    }

    let replay = request_with_idempotency(
        &server,
        "POST",
        "/api/v1/finance/payments",
        Some(&server.manager_token),
        body,
        "finance-http-cross-document",
    )
    .await;
    assert_eq!(replay.status, 200, "{replay:?}");
    assert_eq!(replay.body, posted.body);

    let mismatch = request_with_idempotency(
        &server,
        "POST",
        "/api/v1/finance/payments",
        Some(&server.manager_token),
        json!({
            "allocations": [{ "finance_document_id": first, "amount": "31" }],
            "method": "bank"
        }),
        "finance-http-cross-document",
    )
    .await;
    assert_eq!(mismatch.status, 409, "{mismatch:?}");

    let aging = request(
        &server,
        "GET",
        &format!("/api/v1/finance/aging?as_of={as_of}&direction=receivable"),
        Some(&server.manager_token),
        None,
    )
    .await;
    assert_eq!(aging.status, 200, "{aging:?}");
    assert_eq!(aging.body["as_of"], as_of);
    for (id, outstanding, bucket, days) in [(first, "70", "61_90", 61), (second, "130", "1_30", 30)]
    {
        let item = aging.body["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["document"]["id"] == id.to_string())
            .unwrap();
        assert_eq!(item["outstanding"], outstanding);
        assert_eq!(item["bucket"], bucket);
        assert_eq!(item["days_overdue"], days);
    }
    assert_eq!(aging.body["receivable_total"], "200");
    assert_eq!(aging.body["overdue_total"], "200");

    let payment_id = json_id(&posted.body["payment"]);
    let reversed = request_with_idempotency(
        &server,
        "POST",
        &format!("/api/v1/finance/payments/{payment_id}/reverse"),
        Some(&server.manager_token),
        json!({ "reason": "整笔退款回归" }),
        "finance-http-cross-document-reverse",
    )
    .await;
    assert_eq!(reversed.status, 200, "{reversed:?}");
    assert_eq!(reversed.body["payment"]["method"], "reversal");
    assert_eq!(
        reversed.body["payment"]["reversal_of_id"],
        payment_id.to_string()
    );
    assert!(reversed.body["allocations"]
        .as_array()
        .unwrap()
        .iter()
        .all(|allocation| allocation["amount"].as_str().unwrap().starts_with('-')));
    assert!(reversed.body["documents"]
        .as_array()
        .unwrap()
        .iter()
        .all(|document| document["settled_amount"] == "0" && document["status"] == "open"));

    let restored_aging = request(
        &server,
        "GET",
        &format!("/api/v1/finance/aging?as_of={as_of}&direction=receivable"),
        Some(&server.manager_token),
        None,
    )
    .await;
    assert_eq!(restored_aging.status, 200, "{restored_aging:?}");
    assert_eq!(restored_aging.body["receivable_total"], "300");
}
