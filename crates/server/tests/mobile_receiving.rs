//! 手机配对、厂家条码、会话撤销与扫码入库的真实 HTTP 回归测试。

use cablepilot_core::ai::AiToolRegistry;
use cablepilot_core::domain::identity::{
    permission, AuthContext, AuthorizationPolicy, DataScopeRule, NewRole, NewUser, ScopeType,
};
use cablepilot_core::export::ExportService;
use cablepilot_core::services::{
    AttachmentService, FinanceService, FulfillmentService, IdentityService, InventoryService,
    PartnerService, PurchaseService, QualityService, SalesService, SetupService,
};
use cablepilot_server::routes::router;
use cablepilot_server::state::AppState;
use cablepilot_storage::{FileSystemAttachmentStore, SqliteDatabase};
use serde_json::{json, Value};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions};
use sqlx::Row;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const PASSWORD: &str = "mobile-test-password";
const BARCODE_A: &str = "6901234567890";
const BARCODE_B: &str = "CP-MANUFACTURER-B";

struct TestServer {
    addr: SocketAddr,
    pool: SqlitePool,
    warehouse_id: String,
    receiver_id: String,
    receive_only_id: String,
    admin_token: String,
    receiver_token: String,
    sales_token: String,
    _attachment_dir: tempfile::TempDir,
    _workdir: tempfile::TempDir,
}

#[derive(Debug)]
struct Response {
    status: u16,
    headers: HashMap<String, String>,
    body: Value,
}

async fn spawn_server() -> TestServer {
    let workdir = tempfile::tempdir().unwrap();
    let db_path = workdir.path().join("mobile.sqlite3");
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
    let company = setup.create_company("手机入库测试公司").await.unwrap();
    let warehouse_id = setup
        .warehouses(company.tenant_id)
        .await
        .unwrap()
        .remove(0)
        .id;
    let identity = IdentityService::new(db.clone());
    identity
        .seed_default_roles(company.tenant_id)
        .await
        .unwrap();
    let admin = identity
        .create_user(
            company.tenant_id,
            NewUser {
                login_name: "mobile-admin".into(),
                display_name: "手机测试管理员".into(),
                password: Some(PASSWORD.into()),
            },
            &["admin"],
        )
        .await
        .unwrap();
    for (login_name, role) in [("mobile-receiver", "warehouse"), ("mobile-sales", "sales")] {
        identity
            .create_user_with_actor(
                company.tenant_id,
                NewUser {
                    login_name: login_name.into(),
                    display_name: login_name.into(),
                    password: Some(PASSWORD.into()),
                },
                &[role],
                Some(admin.id),
            )
            .await
            .unwrap();
    }
    let receive_only = identity
        .create_role(
            company.tenant_id,
            admin.id,
            NewRole {
                role_code: "mobile_receive_only".into(),
                role_name: "仅手机入库".into(),
                permissions: vec![permission::INVENTORY_RECEIVE.into()],
            },
            "mobile-receive-only-role",
        )
        .await
        .unwrap();
    let receive_only_user = identity
        .create_user_with_actor(
            company.tenant_id,
            NewUser {
                login_name: "mobile-receive-only".into(),
                display_name: "仅入库账号".into(),
                password: Some(PASSWORD.into()),
            },
            &[receive_only.role_code.as_str()],
            Some(admin.id),
        )
        .await
        .unwrap();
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
        partners: PartnerService::new(db.clone()),
        purchase: PurchaseService::new(db.clone(), InventoryService::new(db.clone())),
        sales: SalesService::new(db.clone(), InventoryService::new(db.clone())),
        finance: FinanceService::new(db.clone()),
        quality: QualityService::new(db.clone()),
        attachments: AttachmentService::new(db.clone(), attachment_objects),
        upload_slots: Arc::new(tokio::sync::Semaphore::new(2)),
        ai_tools: AiToolRegistry::new(db.clone()),
        export: ExportService::new(db),
        export_dir: std::env::temp_dir().to_string_lossy().into_owned(),
        identity,
        bootstrap_token: None,
        bootstrap_context: AuthContext {
            tenant_id: company.tenant_id,
            user_id: admin.id,
            display_name: "引导管理员".into(),
            permissions: permission::ALL.iter().map(|p| p.to_string()).collect(),
            authorization: AuthorizationPolicy::unrestricted(),
            team_ids: Vec::new(),
        },
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router(state)).await.unwrap() });

    let server = TestServer {
        addr,
        pool,
        warehouse_id: warehouse_id.to_string(),
        receiver_id: String::new(),
        receive_only_id: receive_only_user.id.to_string(),
        admin_token: String::new(),
        receiver_token: String::new(),
        sales_token: String::new(),
        _attachment_dir: attachment_dir,
        _workdir: workdir,
    };
    let admin_token = login(&server, "mobile-admin").await;
    let receiver_token = login(&server, "mobile-receiver").await;
    let me = request(
        &server,
        "GET",
        "/api/v1/auth/me",
        Some(&receiver_token),
        None,
    )
    .await;
    assert_eq!(me.status, 200, "{me:?}");
    let receiver_id = me.body["user_id"].as_str().unwrap().to_string();
    TestServer {
        receiver_id,
        admin_token,
        receiver_token,
        sales_token: login(&server, "mobile-sales").await,
        ..server
    }
}

async fn login(server: &TestServer, login_name: &str) -> String {
    let response = request(
        server,
        "POST",
        "/api/v1/auth/login",
        None,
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
    body: Option<Value>,
) -> Response {
    request_with_key(server, method, path, token, body, None).await
}

async fn request_with_key(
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
        .write_all(format!("{method} {path} HTTP/1.0\r\n{headers}\r\n{body}").as_bytes())
        .await
        .unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let header_end = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .unwrap();
    let header_text = std::str::from_utf8(&raw[..header_end]).unwrap();
    let mut lines = header_text.lines();
    let status = lines
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.to_ascii_lowercase(), value.trim().to_string()))
        .collect();
    let body = if raw[header_end + 4..].is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&raw[header_end + 4..]).unwrap_or_else(|_| {
            Value::String(String::from_utf8_lossy(&raw[header_end + 4..]).into_owned())
        })
    };
    Response {
        status,
        headers,
        body,
    }
}

async fn set_receiver_sku_scope(
    server: &TestServer,
    sku_id: &str,
    expected_version: i64,
    key: &str,
) -> Response {
    request_with_key(
        server,
        "PUT",
        &format!("/api/v1/users/{}/authorization", server.receive_only_id),
        Some(&server.admin_token),
        Some(json!({
            "policy": { "data_scopes": [
                DataScopeRule::allow("sku", ScopeType::Explicit, Some(sku_id.to_string())),
                DataScopeRule::allow("warehouse", ScopeType::Tenant, None),
                DataScopeRule::allow("reel", ScopeType::Tenant, None)
            ] },
            "expected_version": expected_version,
            "reason": "验证手机入库商品范围"
        })),
        Some(key),
    )
    .await
}

async fn receive_test_reel(
    server: &TestServer,
    token: &str,
    sku_id: &str,
    reel_code: &str,
    key: &str,
) -> Response {
    request_with_key(
        server,
        "POST",
        "/api/v1/reels/receive",
        Some(token),
        Some(json!({
            "warehouse_id": server.warehouse_id,
            "sku_id": sku_id,
            "reel_code": reel_code,
            "length_m": "10",
            "cost_value": "100",
            "quality_status": "pending",
            "receipt_id": uuid::Uuid::new_v4().to_string()
        })),
        Some(key),
    )
    .await
}

async fn create_pairing(server: &TestServer, token: &str) -> Value {
    let response = request(server, "POST", "/api/v1/mobile/pairings", Some(token), None).await;
    assert_eq!(response.status, 200, "{response:?}");
    assert_eq!(
        response.headers.get("cache-control").map(String::as_str),
        Some("no-store")
    );
    response.body
}

async fn redeem(server: &TestServer, code: &str, device_name: &str) -> Response {
    request(
        server,
        "POST",
        "/api/v1/mobile/pairings/redeem",
        None,
        Some(json!({ "code": code, "device_name": device_name })),
    )
    .await
}

#[tokio::test]
async fn pairing_is_single_use_and_mobile_sessions_are_revocable() {
    let server = spawn_server().await;
    assert_eq!(
        request(&server, "POST", "/api/v1/mobile/pairings", None, None)
            .await
            .status,
        401
    );
    assert_eq!(
        request(
            &server,
            "POST",
            "/api/v1/mobile/pairings",
            Some(&server.sales_token),
            None
        )
        .await
        .status,
        403
    );

    let first = create_pairing(&server, &server.receiver_token).await;
    let first_code = first["code"].as_str().unwrap();
    assert_eq!(first_code.len(), 10);
    assert!(first["mobile_path"].as_str().unwrap().contains(first_code));
    let second = create_pairing(&server, &server.receiver_token).await;
    let second_code = second["code"].as_str().unwrap();
    assert_ne!(first_code, second_code);
    assert_eq!(redeem(&server, first_code, "旧手机").await.status, 422);
    assert_eq!(redeem(&server, "SHORT", "手机").await.status, 422);
    assert_eq!(redeem(&server, second_code, "").await.status, 422);

    let issued = redeem(&server, &second_code.to_lowercase(), "  仓库手机  ").await;
    assert_eq!(issued.status, 200, "{issued:?}");
    assert_eq!(
        issued.headers.get("cache-control").map(String::as_str),
        Some("no-store")
    );
    let mobile_token = issued.body["token"].as_str().unwrap();
    let mobile_session_id = issued.body["session_id"].as_str().unwrap();
    assert!(issued.body["permissions"]
        .as_array()
        .unwrap()
        .contains(&json!(permission::INVENTORY_RECEIVE)));
    assert_eq!(redeem(&server, second_code, "另一台手机").await.status, 422);

    let stored_plaintext =
        sqlx::query("SELECT COUNT(*) AS count FROM mobile_pairings WHERE code_hash IN (?, ?)")
            .bind(second_code)
            .bind(mobile_token)
            .fetch_one(&server.pool)
            .await
            .unwrap()
            .get::<i64, _>("count");
    assert_eq!(stored_plaintext, 0);

    let devices = request(
        &server,
        "GET",
        "/api/v1/mobile/devices",
        Some(mobile_token),
        None,
    )
    .await;
    assert_eq!(devices.status, 200, "{devices:?}");
    let devices = devices.body.as_array().unwrap();
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0]["id"], mobile_session_id);
    assert_eq!(devices[0]["device_name"], "仓库手机");
    assert_eq!(devices[0]["session_kind"], "mobile");
    assert!(devices[0].get("token").is_none());
    assert!(devices[0].get("token_hash").is_none());

    let sessions = request(
        &server,
        "GET",
        &format!("/api/v1/users/{}/sessions", server.receiver_id),
        Some(&server.admin_token),
        None,
    )
    .await;
    let desktop_session_id = sessions
        .body
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["session_kind"] == "desktop")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        request(
            &server,
            "DELETE",
            &format!("/api/v1/mobile/devices/{desktop_session_id}"),
            Some(mobile_token),
            None
        )
        .await
        .status,
        404
    );
    assert_eq!(
        request(
            &server,
            "GET",
            "/api/v1/auth/me",
            Some(&server.receiver_token),
            None
        )
        .await
        .status,
        200
    );
    assert_eq!(
        request(
            &server,
            "DELETE",
            &format!("/api/v1/mobile/devices/{mobile_session_id}"),
            Some(&server.sales_token),
            None
        )
        .await
        .status,
        404
    );
    assert_eq!(
        request(&server, "GET", "/api/v1/auth/me", Some(mobile_token), None)
            .await
            .status,
        200
    );
    assert_eq!(
        request(
            &server,
            "DELETE",
            &format!("/api/v1/mobile/devices/{mobile_session_id}"),
            Some(mobile_token),
            None
        )
        .await
        .status,
        200
    );
    assert_eq!(
        request(&server, "GET", "/api/v1/auth/me", Some(mobile_token), None)
            .await
            .status,
        401
    );
    assert_eq!(
        request(
            &server,
            "DELETE",
            &format!("/api/v1/mobile/devices/{mobile_session_id}"),
            Some(mobile_token),
            None
        )
        .await
        .status,
        401
    );

    let pairing = create_pairing(&server, &server.receiver_token).await;
    let issued = redeem(&server, pairing["code"].as_str().unwrap(), "角色变更手机").await;
    assert_eq!(issued.status, 200, "{issued:?}");
    let mobile_token = issued.body["token"].as_str().unwrap();
    assert_eq!(
        request(
            &server,
            "PUT",
            &format!("/api/v1/users/{}/roles", server.receiver_id),
            Some(&server.admin_token),
            Some(json!({ "role_codes": ["sales"], "expected_version": 1 }))
        )
        .await
        .status,
        200
    );
    assert_eq!(
        request(&server, "GET", "/api/v1/auth/me", Some(mobile_token), None)
            .await
            .status,
        401
    );
    assert_eq!(
        request(
            &server,
            "GET",
            "/api/v1/auth/me",
            Some(&server.receiver_token),
            None
        )
        .await
        .status,
        401
    );
}

#[tokio::test]
async fn expired_pairing_code_cannot_be_redeemed() {
    let server = spawn_server().await;
    let pairing = create_pairing(&server, &server.receiver_token).await;
    sqlx::query("UPDATE mobile_pairings SET expires_at = ?")
        .bind(time::OffsetDateTime::now_utc() - time::Duration::seconds(1))
        .execute(&server.pool)
        .await
        .unwrap();
    let response = redeem(&server, pairing["code"].as_str().unwrap(), "过期手机").await;
    assert_eq!(response.status, 422, "{response:?}");
}

#[tokio::test]
async fn concurrent_pairing_redemption_creates_one_session() {
    let server = spawn_server().await;
    let pairing = create_pairing(&server, &server.receiver_token).await;
    let code = pairing["code"].as_str().unwrap().to_string();
    let (first, second) = tokio::join!(
        redeem(&server, &code, "并发手机一"),
        redeem(&server, &code, "并发手机二")
    );
    let mut statuses = [first.status, second.status];
    statuses.sort_unstable();
    assert_eq!(statuses, [200, 422], "{first:?}\n{second:?}");
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM user_sessions WHERE session_kind = 'mobile'")
            .fetch_one(&server.pool)
            .await
            .unwrap();
    assert_eq!(count, 1);
}

#[tokio::test]
async fn barcodes_resolve_and_mobile_receiving_is_idempotent() {
    let server = spawn_server().await;
    let sku = request(
        &server,
        "POST",
        "/api/v1/skus",
        Some(&server.admin_token),
        Some(json!({ "code": "YJV-MOBILE-001", "name": "手机入库电缆", "reel_tracked": true })),
    )
    .await;
    assert_eq!(sku.status, 200, "{sku:?}");
    let sku_id = sku.body["id"].as_str().unwrap();
    let barcodes_path = format!("/api/v1/skus/{sku_id}/barcodes");
    assert_eq!(
        request(
            &server,
            "GET",
            &barcodes_path,
            Some(&server.receiver_token),
            None
        )
        .await
        .status,
        403
    );
    let saved = request(
        &server,
        "PUT",
        &barcodes_path,
        Some(&server.admin_token),
        Some(json!({ "barcodes": [format!(" {BARCODE_A} "), BARCODE_B, BARCODE_A] })),
    )
    .await;
    assert_eq!(saved.status, 200, "{saved:?}");
    assert_eq!(saved.body, json!([BARCODE_A, BARCODE_B]));

    let other_sku = request(
        &server,
        "POST",
        "/api/v1/skus",
        Some(&server.admin_token),
        Some(json!({ "code": "OTHER-SKU-CODE", "name": "条码冲突商品", "reel_tracked": true })),
    )
    .await;
    assert_eq!(other_sku.status, 200, "{other_sku:?}");
    let other_barcodes_path = format!(
        "/api/v1/skus/{}/barcodes",
        other_sku.body["id"].as_str().unwrap()
    );
    let cross_sku_collision = request(
        &server,
        "PUT",
        &other_barcodes_path,
        Some(&server.admin_token),
        Some(json!({ "barcodes": [BARCODE_A] })),
    )
    .await;
    assert_eq!(cross_sku_collision.status, 422, "{cross_sku_collision:?}");

    let collision = request(
        &server,
        "PUT",
        &barcodes_path,
        Some(&server.admin_token),
        Some(json!({ "barcodes": ["OTHER-SKU-CODE"] })),
    )
    .await;
    assert_eq!(collision.status, 422, "{collision:?}");
    let too_many = request(
        &server,
        "PUT",
        &barcodes_path,
        Some(&server.admin_token),
        Some(json!({ "barcodes": (1..=21).map(|index| format!("CODE-{index}")).collect::<Vec<_>>() })),
    ).await;
    assert_eq!(too_many.status, 422, "{too_many:?}");

    let pairing = create_pairing(&server, &server.receiver_token).await;
    let issued = redeem(&server, pairing["code"].as_str().unwrap(), "扫码手机").await;
    assert_eq!(issued.status, 200, "{issued:?}");
    let mobile_token = issued.body["token"].as_str().unwrap();
    assert_eq!(
        request(
            &server,
            "GET",
            &format!("/api/v1/mobile/resolve?barcode={BARCODE_A}"),
            Some(&server.sales_token),
            None
        )
        .await
        .status,
        403
    );
    for (barcode, matched_by) in [
        (BARCODE_A, "product_barcode"),
        (BARCODE_B, "product_barcode"),
        ("YJV-MOBILE-001", "internal_code"),
    ] {
        let response = request(
            &server,
            "GET",
            &format!("/api/v1/mobile/resolve?barcode={barcode}"),
            Some(mobile_token),
            None,
        )
        .await;
        assert_eq!(response.status, 200, "{response:?}");
        assert_eq!(response.body["sku"]["id"], sku_id);
        assert_eq!(response.body["matched_by"], matched_by);
    }
    let unknown = request(
        &server,
        "GET",
        "/api/v1/mobile/resolve?barcode=NOT-REGISTERED",
        Some(mobile_token),
        None,
    )
    .await;
    assert_eq!(unknown.status, 200, "{unknown:?}");
    assert_eq!(unknown.body, Value::Null);

    let receive_body = json!({
        "warehouse_id": server.warehouse_id,
        "sku_id": sku_id,
        "reel_code": "MOBILE-REEL-001",
        "lot_code": "LOT-MOBILE",
        "length_m": "12.5",
        "cost_value": "125.00",
        "quality_status": "pending",
        "receipt_id": uuid::Uuid::new_v4().to_string()
    });
    let receipt_id = receive_body["receipt_id"].clone();
    assert_eq!(
        request_with_key(
            &server,
            "POST",
            "/api/v1/reels/receive",
            Some(mobile_token),
            Some(receive_body.clone()),
            None
        )
        .await
        .status,
        400
    );
    let received = request_with_key(
        &server,
        "POST",
        "/api/v1/reels/receive",
        Some(mobile_token),
        Some(receive_body.clone()),
        Some("mobile-receive-001"),
    )
    .await;
    assert_eq!(received.status, 200, "{received:?}");
    assert_eq!(received.body["reel"]["reel_code"], "MOBILE-REEL-001");
    let replay = request_with_key(
        &server,
        "POST",
        "/api/v1/reels/receive",
        Some(mobile_token),
        Some(receive_body),
        Some("mobile-receive-001"),
    )
    .await;
    assert_eq!(replay.status, 200, "{replay:?}");
    assert_eq!(replay.body, received.body);
    let mismatch = request_with_key(
        &server,
        "POST",
        "/api/v1/reels/receive",
        Some(mobile_token),
        Some(json!({
            "warehouse_id": server.warehouse_id,
            "sku_id": sku_id,
            "reel_code": "MOBILE-REEL-001",
            "lot_code": "LOT-MOBILE",
            "length_m": "99",
            "cost_value": "125.00",
            "quality_status": "pending",
            "receipt_id": receipt_id
        })),
        Some("mobile-receive-001"),
    )
    .await;
    assert_eq!(mismatch.status, 409, "{mismatch:?}");
    let reels = request(
        &server,
        "GET",
        &format!("/api/v1/reels?warehouse_id={}", server.warehouse_id),
        Some(mobile_token),
        None,
    )
    .await;
    assert_eq!(reels.status, 200, "{reels:?}");
    assert_eq!(
        reels
            .body
            .as_array()
            .unwrap()
            .iter()
            .filter(|reel| reel["reel_code"] == "MOBILE-REEL-001")
            .count(),
        1
    );
}

#[tokio::test]
async fn receiving_enforces_sku_scope_active_status_and_receive_only_warehouse_access() {
    let server = spawn_server().await;
    let sku_a = request(
        &server,
        "POST",
        "/api/v1/skus",
        Some(&server.admin_token),
        Some(json!({ "code": "SCOPED-A", "name": "授权商品", "reel_tracked": true })),
    )
    .await;
    let sku_b = request(
        &server,
        "POST",
        "/api/v1/skus",
        Some(&server.admin_token),
        Some(json!({ "code": "SCOPED-B", "name": "未授权商品", "reel_tracked": true })),
    )
    .await;
    assert_eq!(sku_a.status, 200, "{sku_a:?}");
    assert_eq!(sku_b.status, 200, "{sku_b:?}");
    let sku_a_id = sku_a.body["id"].as_str().unwrap();
    let sku_b_id = sku_b.body["id"].as_str().unwrap();
    let authz_path = format!("/api/v1/users/{}/authorization", server.receive_only_id);
    let authz = request(&server, "GET", &authz_path, Some(&server.admin_token), None).await;
    assert_eq!(authz.status, 200, "{authz:?}");
    let expected_version = authz.body["version"].as_i64().unwrap();
    let scoped_a = set_receiver_sku_scope(&server, sku_a_id, expected_version, "scope-a").await;
    assert_eq!(scoped_a.status, 200, "{scoped_a:?}");
    let expected_version = scoped_a.body["version"].as_i64().unwrap();
    let token = login(&server, "mobile-receive-only").await;
    assert_eq!(
        request(&server, "GET", "/api/v1/warehouses", Some(&token), None)
            .await
            .status,
        200
    );
    assert_eq!(
        receive_test_reel(&server, &token, sku_b_id, "DENIED-REEL", "denied-reel")
            .await
            .status,
        403
    );
    assert_eq!(
        set_receiver_sku_scope(&server, sku_b_id, expected_version, "scope-b")
            .await
            .status,
        200
    );
    let token = login(&server, "mobile-receive-only").await;
    let allowed =
        receive_test_reel(&server, &token, sku_b_id, "ALLOWED-REEL", "allowed-reel").await;
    assert_eq!(allowed.status, 200, "{allowed:?}");

    let inactive = request_with_key(
        &server,
        "POST",
        &format!("/api/v1/skus/{sku_b_id}/status"),
        Some(&server.admin_token),
        Some(json!({ "status": "inactive", "expected_version": 1, "reason": "验证停用商品不能入库" })),
        Some("inactive-sku-b"),
    )
    .await;
    assert_eq!(inactive.status, 200, "{inactive:?}");
    let rejected =
        receive_test_reel(&server, &token, sku_b_id, "INACTIVE-REEL", "inactive-reel").await;
    assert_eq!(rejected.status, 422, "{rejected:?}");
}

#[tokio::test]
async fn mobile_static_assets_have_correct_types_and_do_not_fall_through_to_api() {
    let server = spawn_server().await;
    let page = request(&server, "GET", "/mobile", None, None).await;
    assert_eq!(page.status, 200);
    assert_eq!(
        page.headers.get("content-type").map(String::as_str),
        Some("text/html; charset=utf-8")
    );
    assert!(page.body.as_str().unwrap().contains("手机入库"));
    let script = request(&server, "GET", "/mobile/app.js", None, None).await;
    assert_eq!(script.status, 200);
    assert_eq!(
        script.headers.get("content-type").map(String::as_str),
        Some("application/javascript")
    );
    assert_eq!(
        request(&server, "GET", "/mobile/missing", None, None)
            .await
            .status,
        404
    );
}
