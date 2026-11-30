//! 真实 Axum + SQLite + 文件对象存储的附件 HTTP 集成测试。

use cablepilot_core::ai::AiToolRegistry;
use cablepilot_core::domain::attachment::MAX_ATTACHMENT_BYTES;
use cablepilot_core::domain::identity::{
    permission, AuthContext, AuthorizationPolicy, DataScopeRule, NewUser, ScopeType,
};
use cablepilot_core::domain::ids::new_id;
use cablepilot_core::domain::master::Company;
use cablepilot_core::export::ExportService;
use cablepilot_core::services::identity::IdentityStore;
use cablepilot_core::services::{
    AttachmentService, FinanceService, FulfillmentService, IdentityService, InventoryService,
    PartnerService, PurchaseService, QualityService, SalesService, SetupService,
};
use cablepilot_server::routes::router;
use cablepilot_server::state::AppState;
use cablepilot_storage::{FileSystemAttachmentStore, SqliteDatabase};
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tower::util::ServiceExt;
use uuid::Uuid;

const BOOTSTRAP_TOKEN: &str = "attachment-bootstrap-token-0123456789abcdef";
const PNG: &[u8] = b"\x89PNG\r\n\x1a\nattachment-integration-test";

struct TestServer {
    addr: SocketAddr,
    foreign_tenant_addr: SocketAddr,
    tenant_id: Uuid,
    sku_id: Uuid,
    sales_order_id: Uuid,
    purchase_order_id: Uuid,
    admin_token: String,
    manager_id: Uuid,
    manager_token: String,
    sales_token: String,
    db: Arc<SqliteDatabase>,
    attachment_root: PathBuf,
    router: axum::Router,
    _dir: TempDir,
}

#[derive(Debug)]
struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Response {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|error| panic!("响应不是 JSON：{error}；body={:?}", self.body))
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

fn app_state(
    db: Arc<SqliteDatabase>,
    company: Company,
    admin_id: Uuid,
    objects: Arc<FileSystemAttachmentStore>,
    bootstrap_tenant_id: Uuid,
) -> AppState {
    AppState {
        company: company.clone(),
        setup: SetupService::new(db.clone()),
        inventory: InventoryService::new(db.clone()),
        fulfillment: FulfillmentService::new(db.clone(), InventoryService::new(db.clone())),
        shipments: cablepilot_core::services::ShipmentService::new(db.clone()),
        partners: PartnerService::new(db.clone()),
        purchase: PurchaseService::new(db.clone(), InventoryService::new(db.clone())),
        sales: SalesService::new(db.clone(), InventoryService::new(db.clone())),
        finance: FinanceService::new(db.clone()),
        quality: QualityService::new(db.clone()),
        attachments: AttachmentService::new(db.clone(), objects),
        upload_slots: Arc::new(tokio::sync::Semaphore::new(2)),
        ai_tools: AiToolRegistry::new(db.clone()),
        export: ExportService::new(db.clone()),
        export_dir: std::env::temp_dir().to_string_lossy().into_owned(),
        identity: IdentityService::new(db),
        bootstrap_token: Some(Arc::new(BOOTSTRAP_TOKEN.into())),
        bootstrap_context: AuthContext {
            tenant_id: bootstrap_tenant_id,
            user_id: admin_id,
            display_name: "附件测试管理员".into(),
            permissions: permission::ALL.iter().map(|p| p.to_string()).collect(),
            authorization: AuthorizationPolicy::unrestricted(),
            team_ids: Vec::new(),
        },
    }
}

async fn spawn(state: AppState) -> (SocketAddr, axum::Router) {
    let app_router = router(state);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = app_router.clone();
    tokio::spawn(async move {
        axum::serve(listener, server).await.unwrap();
    });
    (addr, app_router)
}

async fn spawn_server() -> TestServer {
    let dir = tempfile::tempdir().unwrap();
    let attachment_root = dir.path().join("attachments");
    let objects = Arc::new(
        FileSystemAttachmentStore::new(&attachment_root)
            .await
            .unwrap(),
    );
    let db = Arc::new(SqliteDatabase::open_in_memory().await.unwrap());
    let setup = SetupService::new(db.clone());
    let company = setup.create_company("附件 HTTP 测试公司").await.unwrap();
    let sku = setup
        .create_sku(
            company.tenant_id,
            "ATTACHMENT-HTTP-SKU",
            "附件测试商品",
            false,
        )
        .await
        .unwrap();
    let identity = IdentityService::new(db.clone());
    identity
        .seed_default_roles(company.tenant_id)
        .await
        .unwrap();
    let warehouse = SetupService::new(db.clone())
        .warehouses(company.tenant_id)
        .await
        .unwrap()
        .remove(0);
    let partner = PartnerService::new(db.clone())
        .create_partner(
            company.tenant_id,
            "ATTACHMENT-HTTP-PARTNER",
            cablepilot_core::domain::partner::PartnerType::Both,
            "附件订单伙伴",
            "附件订单伙伴",
            None,
            None,
            None,
            30,
            rust_decimal::Decimal::ZERO,
        )
        .await
        .unwrap();
    let (sales_order, _) = SalesService::new(db.clone(), InventoryService::new(db.clone()))
        .create_order(
            company.tenant_id,
            company.organization_id,
            partner.id,
            warehouse.id,
            vec![cablepilot_core::domain::sales::NewSalesOrderLine {
                sku_id: sku.id,
                ordered_qty: rust_decimal::Decimal::ONE,
                unit_price: rust_decimal::Decimal::ONE,
            }],
            None,
        )
        .await
        .unwrap();
    let (purchase_order, _) = PurchaseService::new(db.clone(), InventoryService::new(db.clone()))
        .create_order(
            company.tenant_id,
            company.organization_id,
            partner.id,
            warehouse.id,
            vec![cablepilot_core::domain::purchase::NewPurchaseOrderLine {
                sku_id: sku.id,
                reel_count: 1,
                expected_length: rust_decimal::Decimal::ONE,
                unit_cost: rust_decimal::Decimal::ONE,
            }],
            None,
        )
        .await
        .unwrap();

    let mut tokens = Vec::new();
    let mut admin_id = Uuid::nil();
    let mut manager_id = Uuid::nil();
    for (login, role) in [
        ("admin", "admin"),
        ("manager", "manager"),
        ("sales", "sales"),
    ] {
        let user = identity
            .create_user(
                company.tenant_id,
                NewUser {
                    login_name: login.into(),
                    display_name: login.into(),
                    password: None,
                },
                &[role],
            )
            .await
            .unwrap();
        let (token, _) = identity
            .issue_session(company.tenant_id, user.id, user.display_name)
            .await
            .unwrap();
        match role {
            "admin" => admin_id = user.id,
            "manager" => manager_id = user.id,
            _ => {}
        }
        tokens.push(token);
    }

    let (addr, app_router) = spawn(app_state(
        db.clone(),
        company.clone(),
        admin_id,
        objects.clone(),
        company.tenant_id,
    ))
    .await;
    // 同一真实数据库和路由，仅将企业配置与引导会话切到另一租户。
    let foreign_tenant_id = new_id();
    let mut foreign_company = company.clone();
    foreign_company.tenant_id = foreign_tenant_id;
    let (foreign_tenant_addr, _) = spawn(app_state(
        db.clone(),
        foreign_company,
        admin_id,
        objects,
        foreign_tenant_id,
    ))
    .await;

    TestServer {
        addr,
        foreign_tenant_addr,
        tenant_id: company.tenant_id,
        router: app_router,
        sku_id: sku.id,
        sales_order_id: sales_order.id,
        purchase_order_id: purchase_order.id,
        admin_token: tokens[0].clone(),
        manager_id,
        manager_token: tokens[1].clone(),
        sales_token: tokens[2].clone(),
        db,
        attachment_root,
        _dir: dir,
    }
}

#[allow(clippy::too_many_arguments)]
async fn request_to(
    addr: SocketAddr,
    method: &str,
    path: &str,
    token: Option<&str>,
    extra_headers: &[(&str, &str)],
    content_type: Option<&str>,
    body: Vec<u8>,
) -> Response {
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let mut headers = format!("Host: {addr}\r\nConnection: close\r\n");
    if let Some(token) = token {
        headers.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    for (name, value) in extra_headers {
        headers.push_str(&format!("{name}: {value}\r\n"));
    }
    if let Some(content_type) = content_type {
        headers.push_str(&format!("Content-Type: {content_type}\r\n"));
    }
    if !body.is_empty() {
        headers.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    stream
        .write_all(format!("{method} {path} HTTP/1.0\r\n{headers}\r\n").as_bytes())
        .await
        .unwrap();
    if let Err(error) = stream.write_all(&body).await {
        // Content-Length 超限时服务端可能提前拒绝，客户端写入被关闭属于预期。
        if !matches!(
            error.kind(),
            std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::ConnectionAborted
                | std::io::ErrorKind::UnexpectedEof
        ) {
            panic!("写入 HTTP 请求体失败：{error}");
        }
    }
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let header_end = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("HTTP 响应头");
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
    Response {
        status,
        headers,
        body: raw[header_end + 4..].to_vec(),
    }
}

async fn request(server: &TestServer, method: &str, path: &str, token: Option<&str>) -> Response {
    request_to(server.addr, method, path, token, &[], None, Vec::new()).await
}

fn base64_encode(content: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut output = String::with_capacity(content.len().div_ceil(3) * 4);
    for chunk in content.chunks(3) {
        let a = chunk[0];
        let b = chunk.get(1).copied().unwrap_or(0);
        let c = chunk.get(2).copied().unwrap_or(0);
        output.push(ALPHABET[(a >> 2) as usize] as char);
        output.push(ALPHABET[(((a & 0x03) << 4) | (b >> 4)) as usize] as char);
        if chunk.len() > 1 {
            output.push(ALPHABET[(((b & 0x0f) << 2) | (c >> 6)) as usize] as char);
        } else {
            output.push('=');
        }
        if chunk.len() > 2 {
            output.push(ALPHABET[(c & 0x3f) as usize] as char);
        } else {
            output.push('=');
        }
    }
    output
}

fn upload_body_for(
    source_type: &str,
    source_id: Uuid,
    visibility: &str,
    filename: &str,
    mime: &str,
    content: &[u8],
) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "source_type": source_type,
        "source_id": source_id,
        "original_name": filename,
        "declared_mime": mime,
        "visibility": visibility,
        "content_base64": base64_encode(content),
    }))
    .unwrap()
}

fn upload_body(
    source_id: Uuid,
    visibility: &str,
    filename: &str,
    mime: &str,
    content: &[u8],
) -> Vec<u8> {
    upload_body_for(
        "product_sku",
        source_id,
        visibility,
        filename,
        mime,
        content,
    )
}

#[allow(clippy::too_many_arguments)]
async fn upload_to_for(
    addr: SocketAddr,
    token: &str,
    key: Option<&str>,
    source_type: &str,
    source_id: Uuid,
    visibility: &str,
    filename: &str,
    mime: &str,
    content: &[u8],
) -> Response {
    let mut headers = Vec::new();
    if let Some(key) = key {
        headers.push(("Idempotency-Key", key));
    }
    request_to(
        addr,
        "POST",
        "/api/v1/attachments",
        Some(token),
        &headers,
        Some("application/json"),
        upload_body_for(source_type, source_id, visibility, filename, mime, content),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn upload_to(
    addr: SocketAddr,
    token: &str,
    key: Option<&str>,
    source_id: Uuid,
    visibility: &str,
    filename: &str,
    mime: &str,
    content: &[u8],
) -> Response {
    upload_to_for(
        addr,
        token,
        key,
        "product_sku",
        source_id,
        visibility,
        filename,
        mime,
        content,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn upload(
    server: &TestServer,
    token: &str,
    key: Option<&str>,
    visibility: &str,
    filename: &str,
    mime: &str,
    content: &[u8],
) -> Response {
    upload_to(
        server.addr,
        token,
        key,
        server.sku_id,
        visibility,
        filename,
        mime,
        content,
    )
    .await
}

fn attachment_id(response: &Response) -> Uuid {
    response.json()["id"].as_str().unwrap().parse().unwrap()
}

#[tokio::test]
async fn order_attachment_sources_enforce_permissions_and_isolate_lists() {
    let server = spawn_server().await;
    let sales_upload = upload_to_for(
        server.addr,
        &server.sales_token,
        Some("sales-order-attachment"),
        "sales_order",
        server.sales_order_id,
        "organization",
        "sales.txt",
        "text/plain",
        b"sales-order-attachment",
    )
    .await;
    assert_eq!(sales_upload.status, 200, "{sales_upload:?}");
    assert_eq!(sales_upload.json()["source_type"], "sales_order");
    assert_eq!(
        sales_upload.json()["source_id"],
        server.sales_order_id.to_string()
    );

    let sales_replay = upload_to_for(
        server.addr,
        &server.sales_token,
        Some("sales-order-attachment"),
        "sales_order",
        server.sales_order_id,
        "organization",
        "sales.txt",
        "text/plain",
        b"sales-order-attachment",
    )
    .await;
    assert_eq!(sales_replay.status, 200, "{sales_replay:?}");
    assert_eq!(attachment_id(&sales_replay), attachment_id(&sales_upload));

    let purchase_denied = upload_to_for(
        server.addr,
        &server.sales_token,
        Some("sales-cannot-upload-purchase-order"),
        "purchase_order",
        server.purchase_order_id,
        "organization",
        "purchase.txt",
        "text/plain",
        b"purchase-order-attachment",
    )
    .await;
    assert_eq!(purchase_denied.status, 403, "{purchase_denied:?}");

    let purchase_upload = upload_to_for(
        server.addr,
        &server.admin_token,
        Some("purchase-order-attachment"),
        "purchase_order",
        server.purchase_order_id,
        "organization",
        "purchase.txt",
        "text/plain",
        b"purchase-order-attachment",
    )
    .await;
    assert_eq!(purchase_upload.status, 200, "{purchase_upload:?}");
    assert_eq!(purchase_upload.json()["source_type"], "purchase_order");
    assert_eq!(
        purchase_upload.json()["source_id"],
        server.purchase_order_id.to_string()
    );
    let sales_id = attachment_id(&sales_upload);
    let purchase_id = attachment_id(&purchase_upload);

    for (source_type, source_id, expected_id, expected_body) in [
        (
            "sales_order",
            server.sales_order_id,
            sales_id,
            b"sales-order-attachment".as_slice(),
        ),
        (
            "purchase_order",
            server.purchase_order_id,
            purchase_id,
            b"purchase-order-attachment".as_slice(),
        ),
    ] {
        let list = request(
            &server,
            "GET",
            &format!("/api/v1/attachments?source_type={source_type}&source_id={source_id}"),
            Some(&server.admin_token),
        )
        .await;
        assert_eq!(list.status, 200, "{list:?}");
        let entries = list.json().as_array().unwrap().clone();
        assert_eq!(entries.len(), 1, "{entries:?}");
        assert_eq!(entries[0]["id"], expected_id.to_string());

        let download = request(
            &server,
            "GET",
            &format!("/api/v1/attachments/{expected_id}/download"),
            Some(&server.admin_token),
        )
        .await;
        assert_eq!(download.status, 200, "{download:?}");
        assert_eq!(download.body, expected_body);
    }

    let sku_list = request(
        &server,
        "GET",
        &format!(
            "/api/v1/attachments?source_type=product_sku&source_id={}",
            server.sku_id
        ),
        Some(&server.admin_token),
    )
    .await;
    assert_eq!(sku_list.status, 200);
    assert!(sku_list.json().as_array().unwrap().is_empty());
}

#[tokio::test]
async fn order_attachment_missing_and_foreign_tenant_sources_are_not_found() {
    let server = spawn_server().await;
    for (key, source_type) in [
        ("missing-sales-order", "sales_order"),
        ("missing-purchase-order", "purchase_order"),
    ] {
        let missing = upload_to_for(
            server.addr,
            &server.admin_token,
            Some(key),
            source_type,
            new_id(),
            "organization",
            "missing.txt",
            "text/plain",
            b"missing",
        )
        .await;
        assert_eq!(missing.status, 404, "{missing:?}");

        let foreign = upload_to_for(
            server.foreign_tenant_addr,
            BOOTSTRAP_TOKEN,
            Some(key),
            source_type,
            if source_type == "sales_order" {
                server.sales_order_id
            } else {
                server.purchase_order_id
            },
            "organization",
            "missing.txt",
            "text/plain",
            b"missing",
        )
        .await;
        assert_eq!(foreign.status, 404, "{foreign:?}");
    }
}

#[tokio::test]
async fn upload_download_list_metadata_hash_and_no_delete() {
    let server = spawn_server().await;
    let uploaded = upload(
        &server,
        &server.admin_token,
        Some("upload-roundtrip"),
        "organization",
        "报告 photo.png",
        "image/png",
        PNG,
    )
    .await;
    assert_eq!(uploaded.status, 200, "{uploaded:?}");
    let metadata = uploaded.json();
    let id = attachment_id(&uploaded);
    assert_eq!(metadata["original_name"], "报告 photo.png");
    assert_eq!(metadata["mime_type"], "image/png");
    assert_eq!(metadata["source_type"], "product_sku");
    assert_eq!(metadata["source_id"], server.sku_id.to_string());
    assert_eq!(metadata["acl"]["visibility"], "organization");

    let list = request(
        &server,
        "GET",
        &format!(
            "/api/v1/attachments?source_type=product_sku&source_id={}",
            server.sku_id
        ),
        Some(&server.admin_token),
    )
    .await;
    assert_eq!(list.status, 200, "{list:?}");
    assert_eq!(list.json().as_array().unwrap().len(), 1);
    assert_eq!(list.json()[0]["id"], id.to_string());

    let get = request(
        &server,
        "GET",
        &format!("/api/v1/attachments/{id}"),
        Some(&server.admin_token),
    )
    .await;
    assert_eq!(get.status, 200, "{get:?}");
    assert_eq!(get.json()["sha256"], metadata["sha256"]);

    let download = request(
        &server,
        "GET",
        &format!("/api/v1/attachments/{id}/download"),
        Some(&server.admin_token),
    )
    .await;
    assert_eq!(download.status, 200, "{download:?}");
    assert_eq!(download.body, PNG);
    assert_eq!(download.header("content-type"), Some("image/png"));
    let disposition = download.header("content-disposition").unwrap();
    assert!(disposition.starts_with("attachment; filename=\""));
    assert!(disposition.contains("filename*=UTF-8''"));
    assert!(!disposition.contains('\r'));
    assert!(!disposition.contains('\n'));
    assert!(download
        .header("cache-control")
        .unwrap()
        .contains("no-store"));
    assert_eq!(download.header("x-content-type-options"), Some("nosniff"));

    let verified = request(
        &server,
        "GET",
        &format!("/api/v1/attachments/{id}/verify-hash"),
        Some(&server.admin_token),
    )
    .await;
    assert_eq!(verified.status, 200, "{verified:?}");
    assert_eq!(verified.json()["matches"], true);
    assert_eq!(verified.json()["actual_sha256"], metadata["sha256"]);
    let wrong_expected = request(
        &server,
        "GET",
        &format!(
            "/api/v1/attachments/{id}/verify-hash?expected_sha256={}",
            "0".repeat(64)
        ),
        Some(&server.admin_token),
    )
    .await;
    assert_eq!(wrong_expected.status, 200, "{wrong_expected:?}");
    assert_eq!(wrong_expected.json()["matches"], false);

    let deleted = request(
        &server,
        "DELETE",
        &format!("/api/v1/attachments/{id}"),
        Some(&server.admin_token),
    )
    .await;
    assert_eq!(deleted.status, 405, "{deleted:?}");
    let still_available = request(
        &server,
        "GET",
        &format!("/api/v1/attachments/{id}/download"),
        Some(&server.admin_token),
    )
    .await;
    assert_eq!(still_available.status, 200);
    assert_eq!(still_available.body, PNG);
}

#[tokio::test]
async fn explicit_attachment_deny_filters_lists_and_blocks_known_id_reads() {
    let server = spawn_server().await;
    let uploaded = upload(
        &server,
        &server.admin_token,
        Some("attachment-deny-upload"),
        "organization",
        "受限.png",
        "image/png",
        PNG,
    )
    .await;
    assert_eq!(uploaded.status, 200, "{uploaded:?}");
    let id = attachment_id(&uploaded);

    let mut policy = AuthorizationPolicy::unrestricted();
    policy.data_scopes.push(DataScopeRule::deny(
        "attachment",
        ScopeType::Explicit,
        Some(id.to_string()),
    ));
    let mut tx = server.db.begin_identity().await.unwrap();
    tx.replace_authorization(server.tenant_id, "user", server.manager_id, &policy)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let (token, _) = IdentityService::new(server.db.clone())
        .issue_session(server.tenant_id, server.manager_id, "manager".into())
        .await
        .unwrap();

    let list = request(
        &server,
        "GET",
        &format!(
            "/api/v1/attachments?source_type=product_sku&source_id={}",
            server.sku_id
        ),
        Some(&token),
    )
    .await;
    assert_eq!(list.status, 200, "{list:?}");
    assert!(list.json().as_array().unwrap().is_empty());

    for path in [
        format!("/api/v1/attachments/{id}"),
        format!("/api/v1/attachments/{id}/download"),
        format!("/api/v1/attachments/{id}/verify-hash"),
    ] {
        let denied = request(&server, "GET", &path, Some(&token)).await;
        assert_eq!(denied.status, 403, "{path}: {denied:?}");
    }
}

#[tokio::test]
async fn missing_source_and_attachment_are_not_found() {
    let server = spawn_server().await;
    let missing_source = upload_to(
        server.addr,
        &server.admin_token,
        Some("missing-source"),
        new_id(),
        "tenant",
        "photo.png",
        "image/png",
        PNG,
    )
    .await;
    assert_eq!(missing_source.status, 404, "{missing_source:?}");
    let missing_attachment = request(
        &server,
        "GET",
        &format!("/api/v1/attachments/{}", new_id()),
        Some(&server.admin_token),
    )
    .await;
    assert_eq!(missing_attachment.status, 404, "{missing_attachment:?}");
}

#[tokio::test]
async fn permissions_private_acl_and_cross_tenant_are_enforced() {
    let server = spawn_server().await;
    let private = upload(
        &server,
        &server.admin_token,
        Some("private-acl"),
        "private",
        "private.png",
        "image/png",
        PNG,
    )
    .await;
    assert_eq!(private.status, 200, "{private:?}");
    let id = attachment_id(&private);

    for path in [
        format!("/api/v1/attachments/{id}"),
        format!("/api/v1/attachments/{id}/download"),
    ] {
        let denied = request(&server, "GET", &path, Some(&server.manager_token)).await;
        assert_eq!(denied.status, 403, "{denied:?}");
    }
    let filtered = request(
        &server,
        "GET",
        &format!(
            "/api/v1/attachments?source_type=product_sku&source_id={}",
            server.sku_id
        ),
        Some(&server.manager_token),
    )
    .await;
    assert_eq!(filtered.status, 200);
    assert!(filtered.json().as_array().unwrap().is_empty());

    let no_permission = upload(
        &server,
        &server.sales_token,
        Some("sales-cannot-upload-sku"),
        "tenant",
        "photo.png",
        "image/png",
        PNG,
    )
    .await;
    assert_eq!(no_permission.status, 403, "{no_permission:?}");
    let no_read = request(
        &server,
        "GET",
        &format!("/api/v1/attachments/{id}"),
        Some(&server.sales_token),
    )
    .await;
    assert_eq!(no_read.status, 403, "{no_read:?}");

    let tenant_wide = upload(
        &server,
        &server.admin_token,
        Some("tenant-acl"),
        "tenant",
        "tenant.png",
        "image/png",
        PNG,
    )
    .await;
    assert_eq!(tenant_wide.status, 200);
    let tenant_id = attachment_id(&tenant_wide);
    let allowed = request(
        &server,
        "GET",
        &format!("/api/v1/attachments/{tenant_id}"),
        Some(&server.manager_token),
    )
    .await;
    assert_eq!(allowed.status, 200, "{allowed:?}");

    let foreign_company = request_to(
        server.foreign_tenant_addr,
        "GET",
        "/api/v1/company",
        Some(BOOTSTRAP_TOKEN),
        &[],
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(foreign_company.status, 200, "{foreign_company:?}");
    let mismatched_session = request_to(
        server.foreign_tenant_addr,
        "GET",
        "/api/v1/company",
        Some(&server.admin_token),
        &[],
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(mismatched_session.status, 403, "{mismatched_session:?}");
    let foreign_get = request_to(
        server.foreign_tenant_addr,
        "GET",
        &format!("/api/v1/attachments/{tenant_id}"),
        Some(BOOTSTRAP_TOKEN),
        &[],
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(foreign_get.status, 404, "{foreign_get:?}");
    let foreign_upload = upload_to(
        server.foreign_tenant_addr,
        BOOTSTRAP_TOKEN,
        Some("cross-tenant-upload"),
        server.sku_id,
        "tenant",
        "photo.png",
        "image/png",
        PNG,
    )
    .await;
    assert_eq!(foreign_upload.status, 404, "{foreign_upload:?}");
}

#[tokio::test]
async fn invalid_mime_magic_path_and_missing_idempotency_are_rejected() {
    let server = spawn_server().await;
    let missing_key = upload(
        &server,
        &server.admin_token,
        None,
        "tenant",
        "photo.png",
        "image/png",
        PNG,
    )
    .await;
    assert_eq!(missing_key.status, 400, "{missing_key:?}");

    for (index, content_type) in [None, Some("text/plain")].into_iter().enumerate() {
        let key = format!("content-type-{index}");
        let response = request_to(
            server.addr,
            "POST",
            "/api/v1/attachments",
            Some(&server.admin_token),
            &[("Idempotency-Key", &key)],
            content_type,
            upload_body(server.sku_id, "tenant", "photo.png", "image/png", PNG),
        )
        .await;
        assert_eq!(response.status, 400, "{response:?}");
    }
    let with_charset = request_to(
        server.addr,
        "POST",
        "/api/v1/attachments",
        Some(&server.admin_token),
        &[("Idempotency-Key", "json-with-charset")],
        Some("application/json; charset=utf-8"),
        upload_body(server.sku_id, "tenant", "photo.png", "image/png", PNG),
    )
    .await;
    assert_eq!(with_charset.status, 200, "{with_charset:?}");

    let noncanonical = request_to(
        server.addr,
        "POST",
        "/api/v1/attachments",
        Some(&server.admin_token),
        &[("Idempotency-Key", "noncanonical-base64")],
        Some("application/json"),
        serde_json::to_vec(&json!({
            "source_type": "product_sku",
            "source_id": server.sku_id,
            "original_name": "photo.png",
            "declared_mime": "image/png",
            "visibility": "tenant",
            "content_base64": "YR==",
        }))
        .unwrap(),
    )
    .await;
    assert_eq!(noncanonical.status, 422, "{noncanonical:?}");
    assert!(noncanonical.json()["detail"]
        .as_str()
        .unwrap()
        .contains("base64"));

    let tenant_injection = request_to(
        server.addr,
        "POST",
        "/api/v1/attachments",
        Some(&server.admin_token),
        &[("Idempotency-Key", "tenant-injection")],
        Some("application/json"),
        serde_json::to_vec(&json!({
            "source_type": "product_sku",
            "source_id": server.sku_id,
            "original_name": "photo.png",
            "declared_mime": "image/png",
            "visibility": "tenant",
            "content_base64": base64_encode(PNG),
            "tenant_id": new_id(),
        }))
        .unwrap(),
    )
    .await;
    assert_eq!(tenant_injection.status, 422, "{tenant_injection:?}");

    for (index, (filename, mime, content, detail)) in [
        ("photo.png", "image/jpeg", PNG, "错误 MIME"),
        (
            "photo.png",
            "image/png",
            b"not a png".as_slice(),
            "错误魔数",
        ),
        ("../photo.png", "image/png", PNG, "路径穿越"),
        ("..\\photo.png", "image/png", PNG, "反斜杠路径"),
        ("C:\\photo.png", "image/png", PNG, "绝对路径"),
    ]
    .into_iter()
    .enumerate()
    {
        let response = upload(
            &server,
            &server.admin_token,
            Some(&format!("invalid-attachment-{index}-{}", new_id())),
            "tenant",
            filename,
            mime,
            content,
        )
        .await;
        assert_eq!(response.status, 422, "{detail}: {response:?}");
    }
}

#[tokio::test]
async fn file_and_total_request_size_limits_are_enforced_before_storage() {
    let server = spawn_server().await;
    let oversized_file = vec![b'x'; (MAX_ATTACHMENT_BYTES + 1) as usize];
    let file_request = axum::http::Request::builder()
        .method("POST")
        .uri("/api/v1/attachments")
        .header("Authorization", format!("Bearer {}", server.admin_token))
        .header("Idempotency-Key", "oversized-file")
        .header("Content-Type", "application/json")
        .body(axum::body::Body::from(upload_body(
            server.sku_id,
            "tenant",
            "large.txt",
            "text/plain",
            &oversized_file,
        )))
        .unwrap();
    let file_response = server.router.clone().oneshot(file_request).await.unwrap();
    assert_eq!(file_response.status(), 422, "{file_response:?}");

    let known_length = (MAX_ATTACHMENT_BYTES.div_ceil(3) * 4) + 8 * 1024 + 1;
    let oversized_request = axum::http::Request::builder()
        .method("POST")
        .uri("/api/v1/attachments")
        .header("Authorization", format!("Bearer {}", server.admin_token))
        .header("Idempotency-Key", "oversized-request")
        .header("Content-Type", "application/json")
        .header("Content-Length", known_length)
        .body(axum::body::Body::empty())
        .unwrap();
    let request_response = server
        .router
        .clone()
        .oneshot(oversized_request)
        .await
        .unwrap();
    assert_eq!(request_response.status(), 413, "{request_response:?}");
    let list = request(
        &server,
        "GET",
        &format!(
            "/api/v1/attachments?source_type=product_sku&source_id={}",
            server.sku_id
        ),
        Some(&server.admin_token),
    )
    .await;
    assert_eq!(list.status, 200);
    assert!(list.json().as_array().unwrap().is_empty());
}

#[tokio::test]
async fn idempotency_replay_returns_original_and_mismatch_conflicts() {
    let server = spawn_server().await;
    let first = upload(
        &server,
        &server.admin_token,
        Some("attachment-replay"),
        "tenant",
        "photo.png",
        "image/png",
        PNG,
    )
    .await;
    assert_eq!(first.status, 200, "{first:?}");
    let id = attachment_id(&first);
    let replay = upload(
        &server,
        &server.admin_token,
        Some("attachment-replay"),
        "tenant",
        "photo.png",
        "image/png",
        PNG,
    )
    .await;
    assert_eq!(replay.status, 200, "{replay:?}");
    assert_eq!(attachment_id(&replay), id);

    let changed = b"\x89PNG\r\n\x1a\ndifferent-content";
    let mismatch = upload(
        &server,
        &server.admin_token,
        Some("attachment-replay"),
        "tenant",
        "photo.png",
        "image/png",
        changed,
    )
    .await;
    assert_eq!(mismatch.status, 409, "{mismatch:?}");
}

#[tokio::test]
async fn corrupted_object_is_never_downloaded_or_returned_by_replay() {
    let server = spawn_server().await;
    let uploaded = upload(
        &server,
        &server.admin_token,
        Some("corrupt-object"),
        "tenant",
        "photo.png",
        "image/png",
        PNG,
    )
    .await;
    assert_eq!(uploaded.status, 200, "{uploaded:?}");
    let metadata = uploaded.json();
    let id = attachment_id(&uploaded);
    let object_key = metadata["object_key"].as_str().unwrap();
    let object_id = object_key.rsplit('/').next().unwrap();
    let object_path = server.attachment_root.join("objects").join(object_id);
    tokio::fs::write(&object_path, b"corrupted-object")
        .await
        .unwrap();

    let download = request(
        &server,
        "GET",
        &format!("/api/v1/attachments/{id}/download"),
        Some(&server.admin_token),
    )
    .await;
    assert_eq!(download.status, 422, "{download:?}");
    assert_eq!(
        download.header("content-type"),
        Some("application/problem+json")
    );
    assert_ne!(download.body, b"corrupted-object".to_vec());

    let replay = upload(
        &server,
        &server.admin_token,
        Some("corrupt-object"),
        "tenant",
        "photo.png",
        "image/png",
        PNG,
    )
    .await;
    assert_eq!(replay.status, 422, "{replay:?}");

    let verification = request(
        &server,
        "GET",
        &format!("/api/v1/attachments/{id}/verify-hash"),
        Some(&server.admin_token),
    )
    .await;
    assert_eq!(verification.status, 200, "{verification:?}");
    assert_eq!(verification.json()["matches"], false);
    assert_ne!(verification.json()["actual_sha256"], metadata["sha256"]);
}
