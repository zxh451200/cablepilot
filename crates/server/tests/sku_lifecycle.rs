//! 商品详情、资料编辑与逻辑启停的真实 HTTP 回归测试。

use cablepilot_core::ai::AiToolRegistry;
use cablepilot_core::domain::identity::{permission, AuthContext, AuthorizationPolicy, NewUser};
use cablepilot_core::export::ExportService;
use cablepilot_core::services::{
    AttachmentService, FinanceService, FulfillmentService, IdentityService, InventoryService,
    PartnerService, PurchaseService, QualityService, SalesService, SetupService,
};
use cablepilot_server::routes::router;
use cablepilot_server::state::AppState;
use cablepilot_storage::{FileSystemAttachmentStore, SqliteDatabase};
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const PASSWORD: &str = "sku-test-password";

struct TestServer {
    addr: SocketAddr,
    manager_token: String,
    viewer_token: String,
    _attachment_dir: tempfile::TempDir,
}

#[derive(Debug)]
struct Response {
    status: u16,
    body: Value,
}

async fn spawn_server() -> TestServer {
    let db = Arc::new(SqliteDatabase::open_in_memory().await.unwrap());
    let setup = SetupService::new(db.clone());
    let company = setup.create_company("商品生命周期测试公司").await.unwrap();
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
    for (login_name, role) in [("manager", "manager"), ("viewer", "warehouse")] {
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
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router(state)).await.unwrap();
    });
    let server = TestServer {
        addr,
        manager_token: String::new(),
        viewer_token: String::new(),
        _attachment_dir: attachment_dir,
    };
    TestServer {
        manager_token: login(&server, "manager").await,
        viewer_token: login(&server, "viewer").await,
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
    key: Option<&str>,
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

async fn create_sku(server: &TestServer) -> Value {
    let response = request(
        server,
        "POST",
        "/api/v1/skus",
        Some(&server.manager_token),
        Some(json!({
            "code": "YJV-HTTP-43",
            "name": "铜芯电缆",
            "reel_tracked": true
        })),
    )
    .await;
    assert_eq!(response.status, 200, "{response:?}");
    response.body
}

#[tokio::test]
async fn sku_reads_and_writes_enforce_permissions_and_edit_contract() {
    let server = spawn_server().await;
    let sku = create_sku(&server).await;
    let path = format!("/api/v1/skus/{}", sku["id"].as_str().unwrap());

    assert_eq!(request(&server, "GET", &path, None, None).await.status, 401);
    let viewer_read = request(&server, "GET", &path, Some(&server.viewer_token), None).await;
    assert_eq!(viewer_read.status, 200, "{viewer_read:?}");
    assert_eq!(viewer_read.body, sku);

    let edit = json!({
        "name": "铜芯电缆（修订）",
        "specification": "0.6/1kV",
        "expected_version": 1,
        "reason": "修正商品资料"
    });
    assert_eq!(
        request_with_key(
            &server,
            "PATCH",
            &path,
            Some(&server.viewer_token),
            Some(edit.clone()),
            Some("viewer-cannot-edit"),
        )
        .await
        .status,
        403
    );
    assert_eq!(
        request(
            &server,
            "PATCH",
            &path,
            Some(&server.manager_token),
            Some(edit.clone()),
        )
        .await
        .status,
        400
    );
    let forbidden_field = request_with_key(
        &server,
        "PATCH",
        &path,
        Some(&server.manager_token),
        Some(json!({
            "name": "不能改编码",
            "code": "OTHER",
            "expected_version": 1,
            "reason": "越权字段"
        })),
        Some("forbidden-field"),
    )
    .await;
    assert!(
        (400..500).contains(&forbidden_field.status),
        "{forbidden_field:?}"
    );

    let updated = request_with_key(
        &server,
        "PATCH",
        &path,
        Some(&server.manager_token),
        Some(edit.clone()),
        Some("sku-edit-43"),
    )
    .await;
    assert_eq!(updated.status, 200, "{updated:?}");
    assert_eq!(updated.body["name"], "铜芯电缆（修订）");
    assert_eq!(updated.body["specification"], "0.6/1kV");
    assert_eq!(updated.body["version"], 2);
    assert_eq!(updated.body["code"], sku["code"]);
    assert_eq!(updated.body["base_unit_code"], "m");
    assert_eq!(updated.body["reel_tracked"], true);

    let replay = request_with_key(
        &server,
        "PATCH",
        &path,
        Some(&server.manager_token),
        Some(edit),
        Some("sku-edit-43"),
    )
    .await;
    assert_eq!(replay.status, 200, "{replay:?}");
    assert_eq!(replay.body, updated.body);

    let changed_replay = request_with_key(
        &server,
        "PATCH",
        &path,
        Some(&server.manager_token),
        Some(json!({
            "name": "同名键不同内容",
            "specification": "0.6/1kV",
            "expected_version": 1,
            "reason": "修正商品资料"
        })),
        Some("sku-edit-43"),
    )
    .await;
    assert_eq!(changed_replay.status, 409, "{changed_replay:?}");
    let stale = request_with_key(
        &server,
        "PATCH",
        &path,
        Some(&server.manager_token),
        Some(json!({
            "name": "旧版本",
            "specification": null,
            "expected_version": 1,
            "reason": "版本冲突"
        })),
        Some("sku-edit-stale"),
    )
    .await;
    assert_eq!(stale.status, 409, "{stale:?}");
}

#[tokio::test]
async fn sku_status_is_versioned_idempotent_and_readable_when_inactive() {
    let server = spawn_server().await;
    let sku = create_sku(&server).await;
    let path = format!("/api/v1/skus/{}", sku["id"].as_str().unwrap());
    let status_path = format!("{path}/status");
    let deactivate = json!({
        "status": "inactive",
        "expected_version": 1,
        "reason": "暂停新业务"
    });

    assert_eq!(
        request(
            &server,
            "POST",
            &status_path,
            Some(&server.viewer_token),
            Some(deactivate.clone()),
        )
        .await
        .status,
        403
    );
    assert_eq!(
        request(
            &server,
            "POST",
            &status_path,
            Some(&server.manager_token),
            Some(deactivate.clone()),
        )
        .await
        .status,
        400
    );
    let inactive = request_with_key(
        &server,
        "POST",
        &status_path,
        Some(&server.manager_token),
        Some(deactivate.clone()),
        Some("sku-status-43"),
    )
    .await;
    assert_eq!(inactive.status, 200, "{inactive:?}");
    assert_eq!(inactive.body["status"], "inactive");
    assert_eq!(inactive.body["version"], 2);

    let viewer_read = request(&server, "GET", &path, Some(&server.viewer_token), None).await;
    assert_eq!(viewer_read.status, 200, "{viewer_read:?}");
    assert_eq!(viewer_read.body, inactive.body);

    let replay = request_with_key(
        &server,
        "POST",
        &status_path,
        Some(&server.manager_token),
        Some(deactivate),
        Some("sku-status-43"),
    )
    .await;
    assert_eq!(replay.status, 200, "{replay:?}");
    assert_eq!(replay.body, inactive.body);

    let changed_replay = request_with_key(
        &server,
        "POST",
        &status_path,
        Some(&server.manager_token),
        Some(json!({
            "status": "inactive",
            "expected_version": 1,
            "reason": "不同原因"
        })),
        Some("sku-status-43"),
    )
    .await;
    assert_eq!(changed_replay.status, 409, "{changed_replay:?}");
    let stale = request_with_key(
        &server,
        "POST",
        &status_path,
        Some(&server.manager_token),
        Some(json!({
            "status": "active",
            "expected_version": 1,
            "reason": "旧版本启停"
        })),
        Some("sku-status-stale"),
    )
    .await;
    assert_eq!(stale.status, 409, "{stale:?}");

    let active = request_with_key(
        &server,
        "POST",
        &status_path,
        Some(&server.manager_token),
        Some(json!({
            "status": "active",
            "expected_version": 2,
            "reason": "恢复商品"
        })),
        Some("sku-status-reactivate"),
    )
    .await;
    assert_eq!(active.status, 200, "{active:?}");
    assert_eq!(active.body["status"], "active");
    assert_eq!(active.body["version"], 3);
    assert_eq!(
        request(
            &server,
            "GET",
            &format!("/api/v1/skus/{}", uuid::Uuid::new_v4()),
            Some(&server.viewer_token),
            None,
        )
        .await
        .status,
        404
    );
}
