//! 真实 Axum router + SQLite 的身份生命周期接口测试。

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

const BOOTSTRAP_TOKEN: &str = "bootstrap-token-0123456789abcdef0123456789abcdef";
const PASSWORD: &str = "correct-password";

struct TestServer {
    addr: SocketAddr,
    admin_id: uuid::Uuid,
    sales_id: uuid::Uuid,
    admin_token: String,
    sales_token: String,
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
    let company = setup.create_company("身份路由测试公司").await.unwrap();
    let identity = IdentityService::new(db.clone());
    identity
        .seed_default_roles(company.tenant_id)
        .await
        .unwrap();
    let admin = identity
        .create_user_with_actor(
            company.tenant_id,
            NewUser {
                login_name: "admin".into(),
                display_name: "管理员".into(),
                password: Some(PASSWORD.into()),
            },
            &["admin"],
            None,
        )
        .await
        .unwrap();
    let sales = identity
        .create_user_with_actor(
            company.tenant_id,
            NewUser {
                login_name: "sales-user".into(),
                display_name: "销售员".into(),
                password: Some(PASSWORD.into()),
            },
            &["sales"],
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
        bootstrap_token: Some(Arc::new(BOOTSTRAP_TOKEN.into())),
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
    tokio::spawn(async move {
        axum::serve(listener, router(state)).await.unwrap();
    });

    let server = TestServer {
        addr,
        admin_id: admin.id,
        sales_id: sales.id,
        admin_token: String::new(),
        sales_token: String::new(),
        _attachment_dir: attachment_dir,
    };
    let admin_token = login(&server, "admin").await;
    let sales_token = login(&server, "sales-user").await;
    TestServer {
        admin_token,
        sales_token,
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

#[tokio::test]
async fn status_and_role_changes_invalidate_sessions_with_optimistic_locking() {
    let server = spawn_server().await;
    let sales_path = format!("/api/v1/users/{}", server.sales_id);

    assert_eq!(
        request(&server, "GET", "/api/v1/auth/me", None, None)
            .await
            .status,
        401
    );
    assert_eq!(
        request(
            &server,
            "GET",
            "/api/v1/users",
            Some(&server.sales_token),
            None
        )
        .await
        .status,
        403
    );
    let users = request(
        &server,
        "GET",
        "/api/v1/users",
        Some(&server.admin_token),
        None,
    )
    .await;
    assert_eq!(users.status, 200);
    assert!(users
        .body
        .as_array()
        .unwrap()
        .iter()
        .all(|user| { user.get("password_hash").is_none() && user["version"].is_number() }));

    let me = request(
        &server,
        "GET",
        "/api/v1/auth/me",
        Some(&server.sales_token),
        None,
    )
    .await;
    assert_eq!(me.status, 200);
    assert!(me.body["permissions"]
        .as_array()
        .unwrap()
        .contains(&json!(permission::SALES_MANAGE)));

    let disabled = request(
        &server,
        "PATCH",
        &format!("{sales_path}/status"),
        Some(&server.admin_token),
        Some(json!({ "status": "disabled", "expected_version": 1 })),
    )
    .await;
    assert_eq!(disabled.status, 200, "{disabled:?}");
    assert_eq!(disabled.body["status"], "disabled");
    assert_eq!(disabled.body["version"], 2);
    assert_eq!(
        request(
            &server,
            "GET",
            "/api/v1/auth/me",
            Some(&server.sales_token),
            None
        )
        .await
        .status,
        401
    );
    assert_eq!(
        request(
            &server,
            "POST",
            "/api/v1/auth/login",
            None,
            Some(json!({ "login_name": "sales-user", "password": PASSWORD }))
        )
        .await
        .status,
        422
    );
    assert_eq!(
        request(
            &server,
            "PATCH",
            &format!("{sales_path}/status"),
            Some(&server.admin_token),
            Some(json!({ "status": "active", "expected_version": 1 }))
        )
        .await
        .status,
        409
    );

    let enabled = request(
        &server,
        "PATCH",
        &format!("{sales_path}/status"),
        Some(&server.admin_token),
        Some(json!({ "status": "active", "expected_version": 2 })),
    )
    .await;
    assert_eq!(enabled.status, 200);
    assert_eq!(enabled.body["version"], 3);
    assert_eq!(
        request(
            &server,
            "GET",
            "/api/v1/auth/me",
            Some(&server.sales_token),
            None
        )
        .await
        .status,
        401
    );
    let new_sales_token = login(&server, "sales-user").await;

    let changed = request(
        &server,
        "PUT",
        &format!("{sales_path}/roles"),
        Some(&server.admin_token),
        Some(json!({ "role_codes": ["warehouse"], "expected_version": 3 })),
    )
    .await;
    assert_eq!(changed.status, 200, "{changed:?}");
    assert_eq!(changed.body["role_codes"], json!(["warehouse"]));
    assert_eq!(changed.body["version"], 4);
    assert_eq!(
        request(
            &server,
            "GET",
            "/api/v1/auth/me",
            Some(&new_sales_token),
            None
        )
        .await
        .status,
        401
    );
    let warehouse_token = login(&server, "sales-user").await;
    let me = request(
        &server,
        "GET",
        "/api/v1/auth/me",
        Some(&warehouse_token),
        None,
    )
    .await;
    assert_eq!(me.status, 200);
    assert!(me.body["permissions"]
        .as_array()
        .unwrap()
        .contains(&json!(permission::INVENTORY_RECEIVE)));
    assert!(!me.body["permissions"]
        .as_array()
        .unwrap()
        .contains(&json!(permission::SALES_MANAGE)));

    let audit = request(
        &server,
        "GET",
        &format!("{sales_path}/audit"),
        Some(&server.admin_token),
        None,
    )
    .await;
    assert_eq!(audit.status, 200);
    assert_eq!(audit.body.as_array().unwrap().len(), 4);
    assert_eq!(audit.body[3]["action"], "user.roles_changed");
    assert_eq!(audit.body[3]["detail"]["revoked_sessions"], 1);
}

#[tokio::test]
async fn specified_session_logout_and_bootstrap_token_have_distinct_semantics() {
    let server = spawn_server().await;
    let sessions_path = format!("/api/v1/users/{}/sessions", server.sales_id);
    let initial_sessions = request(
        &server,
        "GET",
        &sessions_path,
        Some(&server.admin_token),
        None,
    )
    .await;
    assert_eq!(initial_sessions.status, 200);
    let initial_sessions = initial_sessions.body.as_array().unwrap();
    assert_eq!(initial_sessions.len(), 1);
    let session_id = initial_sessions[0]["id"].as_str().unwrap();

    let second_token = login(&server, "sales-user").await;
    let sessions = request(
        &server,
        "GET",
        &sessions_path,
        Some(&server.admin_token),
        None,
    )
    .await;
    assert_eq!(sessions.status, 200);
    let sessions = sessions.body.as_array().unwrap();
    assert_eq!(sessions.len(), 2);
    assert!(sessions
        .iter()
        .all(|session| { session.get("token").is_none() && session.get("token_hash").is_none() }));

    let revoked = request(
        &server,
        "DELETE",
        &format!("{sessions_path}/{session_id}"),
        Some(&server.admin_token),
        None,
    )
    .await;
    assert_eq!(revoked.status, 200, "{revoked:?}");
    assert_eq!(
        request(
            &server,
            "DELETE",
            &format!("{sessions_path}/{session_id}"),
            Some(&server.admin_token),
            None
        )
        .await
        .status,
        404
    );

    let surviving_token = &second_token;
    let revoked_token = &server.sales_token;
    assert_eq!(
        request(&server, "GET", "/api/v1/auth/me", Some(revoked_token), None)
            .await
            .status,
        401
    );
    assert_eq!(
        request(
            &server,
            "GET",
            "/api/v1/auth/me",
            Some(surviving_token),
            None
        )
        .await
        .status,
        200
    );

    assert_eq!(
        request(
            &server,
            "POST",
            "/api/v1/auth/logout",
            Some(surviving_token),
            None
        )
        .await
        .status,
        200
    );
    assert_eq!(
        request(
            &server,
            "GET",
            "/api/v1/auth/me",
            Some(surviving_token),
            None
        )
        .await
        .status,
        401
    );

    // bootstrap 是无状态部署令牌：可访问管理接口，但不是 user_sessions 中的会话。
    assert_eq!(
        request(
            &server,
            "GET",
            "/api/v1/auth/me",
            Some(BOOTSTRAP_TOKEN),
            None
        )
        .await
        .status,
        200
    );
    assert_eq!(
        request(
            &server,
            "POST",
            "/api/v1/auth/logout",
            Some(BOOTSTRAP_TOKEN),
            None
        )
        .await
        .status,
        400
    );
    assert_eq!(
        request(&server, "GET", "/api/v1/users", Some(BOOTSTRAP_TOKEN), None)
            .await
            .status,
        200
    );
}

#[tokio::test]
async fn create_user_is_audited_and_admin_cannot_disable_self() {
    let server = spawn_server().await;
    let created = request(
        &server,
        "POST",
        "/api/v1/users",
        Some(&server.admin_token),
        Some(json!({
            "login_name": "new-finance",
            "display_name": "新财务",
            "password": PASSWORD,
            "role_codes": ["finance"]
        })),
    )
    .await;
    assert_eq!(created.status, 200, "{created:?}");
    assert_eq!(created.body["role_codes"], json!(["finance"]));
    assert_eq!(created.body["version"], 1);
    assert!(created.body.get("password_hash").is_none());
    let user_id = created.body["id"].as_str().unwrap();

    let audit = request(
        &server,
        "GET",
        &format!("/api/v1/users/{user_id}/audit"),
        Some(&server.admin_token),
        None,
    )
    .await;
    assert_eq!(audit.status, 200);
    assert_eq!(audit.body[0]["action"], "user.created");
    assert_eq!(audit.body[0]["actor_user_id"], json!(server.admin_id));

    assert_eq!(
        request(
            &server,
            "PATCH",
            &format!("/api/v1/users/{}/status", server.admin_id),
            Some(&server.admin_token),
            Some(json!({ "status": "disabled", "expected_version": 1 }))
        )
        .await
        .status,
        422
    );
    assert_eq!(
        request(
            &server,
            "GET",
            "/api/v1/auth/me",
            Some(&server.admin_token),
            None
        )
        .await
        .status,
        200
    );
}

#[tokio::test]
async fn custom_role_endpoints_enforce_registry_cas_assignment_and_session_revocation() {
    let server = spawn_server().await;
    assert_eq!(
        request(
            &server,
            "GET",
            "/api/v1/roles",
            Some(&server.sales_token),
            None
        )
        .await
        .status,
        403
    );
    let missing_key = request_with_key(
        &server,
        "POST",
        "/api/v1/roles",
        Some(&server.admin_token),
        Some(json!({
            "role_code": "http_role",
            "role_name": "HTTP 角色",
            "permissions": [permission::SALES_MANAGE]
        })),
        None,
    )
    .await;
    assert_eq!(missing_key.status, 400);
    assert_eq!(missing_key.body["status"], 400);
    assert!(missing_key.body["type"]
        .as_str()
        .unwrap()
        .contains("/problems/"));

    let invalid = request_with_key(
        &server,
        "POST",
        "/api/v1/roles",
        Some(&server.admin_token),
        Some(json!({
            "role_code": "http_invalid",
            "role_name": "非法权限角色",
            "permissions": ["unknown.permission"]
        })),
        Some("invalid-role"),
    )
    .await;
    assert_eq!(invalid.status, 422);
    assert_eq!(invalid.body["code"], "VALIDATION_FAILED");

    let create_body = json!({
        "role_code": "http_role",
        "role_name": "HTTP 角色",
        "permissions": [permission::SALES_MANAGE]
    });
    let created = request_with_key(
        &server,
        "POST",
        "/api/v1/roles",
        Some(&server.admin_token),
        Some(create_body.clone()),
        Some("http-role-create"),
    )
    .await;
    assert_eq!(created.status, 200, "{created:?}");
    assert_eq!(created.body["version"], 1);
    let role_id = created.body["id"].as_str().unwrap().to_string();
    let role_path = format!("/api/v1/roles/{role_id}");
    let replay = request_with_key(
        &server,
        "POST",
        "/api/v1/roles",
        Some(&server.admin_token),
        Some(create_body),
        Some("http-role-create"),
    )
    .await;
    assert_eq!(replay.body, created.body);
    let mut mismatched = created.body.clone();
    mismatched["role_name"] = json!("不同请求");
    let mismatch = request_with_key(
        &server,
        "POST",
        "/api/v1/roles",
        Some(&server.admin_token),
        Some(mismatched),
        Some("http-role-create"),
    )
    .await;
    assert_eq!(mismatch.status, 409);
    assert_eq!(mismatch.body["status"], 409);
    assert!(mismatch.body["title"].is_string());
    assert!(mismatch.body["detail"].is_string());

    let roles = request(
        &server,
        "GET",
        "/api/v1/roles",
        Some(&server.admin_token),
        None,
    )
    .await;
    assert_eq!(roles.status, 200);
    let builtin = roles
        .body
        .as_array()
        .unwrap()
        .iter()
        .find(|role| role["role_code"] == "admin")
        .unwrap();
    let builtin_update = request_with_key(
        &server,
        "PUT",
        &format!("/api/v1/roles/{}", builtin["id"].as_str().unwrap()),
        Some(&server.admin_token),
        Some(json!({
            "role_name": "禁止修改",
            "permissions": [],
            "expected_version": builtin["version"]
        })),
        Some("http-builtin-update"),
    )
    .await;
    assert_eq!(builtin_update.status, 422);

    let stale = request_with_key(
        &server,
        "PUT",
        &role_path,
        Some(&server.admin_token),
        Some(json!({
            "role_name": "过期修改",
            "permissions": [permission::SALES_MANAGE],
            "expected_version": 0
        })),
        Some("http-role-stale"),
    )
    .await;
    assert_eq!(stale.status, 409);
    assert_eq!(stale.body["status"], 409);

    let assigned = request(
        &server,
        "PUT",
        &format!("/api/v1/users/{}/roles", server.sales_id),
        Some(&server.admin_token),
        Some(json!({ "role_codes": ["http_role"], "expected_version": 1 })),
    )
    .await;
    assert_eq!(assigned.status, 200, "{assigned:?}");
    assert_eq!(
        request(
            &server,
            "GET",
            "/api/v1/auth/me",
            Some(&server.sales_token),
            None
        )
        .await
        .status,
        401
    );
    let sales_token = login(&server, "sales-user").await;
    let update_body = json!({
        "role_name": "HTTP 角色（已改）",
        "permissions": [permission::INVENTORY_VIEW],
        "expected_version": 1
    });
    let updated = request_with_key(
        &server,
        "PUT",
        &role_path,
        Some(&server.admin_token),
        Some(update_body.clone()),
        Some("http-role-update"),
    )
    .await;
    assert_eq!(updated.status, 200, "{updated:?}");
    assert_eq!(updated.body["version"], 2);
    assert_eq!(
        request(&server, "GET", "/api/v1/auth/me", Some(&sales_token), None)
            .await
            .status,
        401
    );
    let update_replay = request_with_key(
        &server,
        "PUT",
        &role_path,
        Some(&server.admin_token),
        Some(update_body),
        Some("http-role-update"),
    )
    .await;
    assert_eq!(update_replay.body, updated.body);

    let audit = request(
        &server,
        "GET",
        &format!("{role_path}/audit"),
        Some(&server.admin_token),
        None,
    )
    .await;
    assert_eq!(audit.status, 200);
    assert_eq!(audit.body.as_array().unwrap().len(), 2);
    assert_eq!(audit.body[1]["action"], "role.updated");
    assert_eq!(audit.body[1]["detail"]["revoked_sessions"], 1);

    let assigned_delete = request_with_key(
        &server,
        "DELETE",
        &role_path,
        Some(&server.admin_token),
        Some(json!({ "expected_version": 2 })),
        Some("http-role-delete-assigned"),
    )
    .await;
    assert_eq!(assigned_delete.status, 409);
    assert_eq!(assigned_delete.body["status"], 409);
    assert_eq!(
        request(
            &server,
            "PUT",
            &format!("/api/v1/users/{}/roles", server.sales_id),
            Some(&server.admin_token),
            Some(json!({ "role_codes": ["warehouse"], "expected_version": 2 })),
        )
        .await
        .status,
        200
    );
    let deleted = request_with_key(
        &server,
        "DELETE",
        &role_path,
        Some(&server.admin_token),
        Some(json!({ "expected_version": 2 })),
        Some("http-role-delete"),
    )
    .await;
    assert_eq!(deleted.status, 200, "{deleted:?}");
    assert_eq!(deleted.body["version"], 3);
    assert!(deleted.body["deleted_at"].is_string());
    assert_eq!(
        request(&server, "GET", &role_path, Some(&server.admin_token), None)
            .await
            .status,
        404
    );
}

#[tokio::test]
async fn http_role_change_cannot_remove_the_last_active_administrator() {
    let server = spawn_server().await;
    let created = request_with_key(
        &server,
        "POST",
        "/api/v1/roles",
        Some(BOOTSTRAP_TOKEN),
        Some(json!({
            "role_code": "http_custom_admin",
            "role_name": "HTTP 自定义管理员",
            "permissions": [permission::ADMIN_MANAGE]
        })),
        Some("http-custom-admin-create"),
    )
    .await;
    assert_eq!(created.status, 200, "{created:?}");
    let role_id = created.body["id"].as_str().unwrap();
    let user = request(
        &server,
        "POST",
        "/api/v1/users",
        Some(&server.admin_token),
        Some(json!({
            "login_name": "second-http-admin",
            "display_name": "第二管理员",
            "password": PASSWORD,
            "role_codes": ["http_custom_admin"]
        })),
    )
    .await;
    assert_eq!(user.status, 200, "{user:?}");
    let second_admin_token = login(&server, "second-http-admin").await;

    let disabled = request(
        &server,
        "PATCH",
        &format!("/api/v1/users/{}/status", server.admin_id),
        Some(&second_admin_token),
        Some(json!({ "status": "disabled", "expected_version": 1 })),
    )
    .await;
    assert_eq!(disabled.status, 200, "{disabled:?}");
    assert_eq!(
        request(
            &server,
            "GET",
            "/api/v1/auth/me",
            Some(&server.admin_token),
            None
        )
        .await
        .status,
        401
    );
    let remove_admin = request_with_key(
        &server,
        "PUT",
        &format!("/api/v1/roles/{role_id}"),
        Some(&second_admin_token),
        Some(json!({
            "role_name": "移除管理员权限",
            "permissions": [permission::REPORT_VIEW],
            "expected_version": 1
        })),
        Some("http-remove-last-admin"),
    )
    .await;
    assert_eq!(remove_admin.status, 422, "{remove_admin:?}");
    assert_eq!(
        request(
            &server,
            "GET",
            "/api/v1/auth/me",
            Some(&second_admin_token),
            None
        )
        .await
        .status,
        200
    );
    let assigned_delete = request_with_key(
        &server,
        "DELETE",
        &format!("/api/v1/roles/{role_id}"),
        Some(&second_admin_token),
        Some(json!({ "expected_version": 1 })),
        Some("http-delete-last-admin-role"),
    )
    .await;
    assert_eq!(assigned_delete.status, 409);
}
