//! 导入与后台任务 HTTP 闭环：认证、幂等、扫描校验、提交和任务控制。

use axum::serve;
use cablepilot_core::ai::AiToolRegistry;
use cablepilot_core::domain::identity::{permission, AuthContext, AuthorizationPolicy, NewUser};
use cablepilot_core::domain::ids::new_id;
use cablepilot_core::export::ExportService;
use cablepilot_core::repository::Database;
use cablepilot_core::services::{
    AttachmentService, FinanceService, FulfillmentService, IdentityService, InventoryService,
    PartnerService, PurchaseService, QualityService, SalesService, SetupService, ShipmentService,
};
use cablepilot_server::routes::router_with_database;
use cablepilot_server::state::AppState;
use cablepilot_storage::{FileSystemAttachmentStore, SqliteDatabase};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

const TOKEN: &str = "import-http-bootstrap-token";

#[derive(Debug)]
struct Response {
    status: u16,
    body: Value,
}

struct Server {
    addr: std::net::SocketAddr,
    db: Arc<SqliteDatabase>,
    tenant_id: Uuid,
    _workdir: tempfile::TempDir,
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

fn base64(content: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut result = String::with_capacity(content.len().div_ceil(3) * 4);
    for chunk in content.chunks(3) {
        let value = ((chunk[0] as u32) << 16)
            | ((chunk.get(1).copied().unwrap_or(0) as u32) << 8)
            | chunk.get(2).copied().unwrap_or(0) as u32;
        result.push(TABLE[((value >> 18) & 63) as usize] as char);
        result.push(TABLE[((value >> 12) & 63) as usize] as char);
        result.push(if chunk.len() > 1 {
            TABLE[((value >> 6) & 63) as usize] as char
        } else {
            '='
        });
        result.push(if chunk.len() > 2 {
            TABLE[(value & 63) as usize] as char
        } else {
            '='
        });
    }
    result
}

async fn wait_for_status(server: &Server, job_id: Uuid, expected: &str) -> Value {
    for _ in 0..100 {
        let response = request(
            server,
            "GET",
            &format!("/api/v1/imports/{job_id}"),
            Some(TOKEN),
            None,
            None,
        )
        .await;
        assert_eq!(response.status, 200, "{response:?}");
        if response.body["status"].as_str() == Some(expected) {
            return response.body;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("导入作业未进入 {expected} 状态");
}

async fn spawn_server() -> Server {
    let workdir = tempfile::tempdir().unwrap();
    let db_path = workdir.path().join("import.sqlite3");
    let db = Arc::new(SqliteDatabase::open(&db_path).await.unwrap());
    let setup = SetupService::new(db.clone());
    let company = setup.create_company("导入 HTTP 测试公司").await.unwrap();
    let identity = IdentityService::new(db.clone());
    let attachments = Arc::new(
        FileSystemAttachmentStore::new(workdir.path().join("attachments"))
            .await
            .unwrap(),
    );
    let inventory = InventoryService::new(db.clone());
    let bootstrap_context = AuthContext {
        tenant_id: company.tenant_id,
        user_id: new_id(),
        display_name: "导入 HTTP 管理员".into(),
        permissions: permission::ALL
            .iter()
            .map(|value| value.to_string())
            .collect(),
        authorization: AuthorizationPolicy::unrestricted(),
        team_ids: Vec::new(),
    };
    let state = AppState {
        company: company.clone(),
        setup,
        inventory: inventory.clone(),
        partners: PartnerService::new(db.clone()),
        purchase: PurchaseService::new(db.clone(), inventory.clone()),
        sales: SalesService::new(db.clone(), inventory.clone()),
        finance: FinanceService::new(db.clone()),
        quality: QualityService::new(db.clone()),
        fulfillment: FulfillmentService::new(db.clone(), inventory.clone()),
        shipments: ShipmentService::new(db.clone()),
        attachments: AttachmentService::new(db.clone(), attachments),
        upload_slots: Arc::new(tokio::sync::Semaphore::new(2)),
        ai_tools: AiToolRegistry::new(db.clone()),
        export: ExportService::new(db.clone()),
        export_dir: workdir.path().to_string_lossy().into_owned(),
        identity,
        bootstrap_token: Some(Arc::new(TOKEN.into())),
        bootstrap_context,
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_db = db.clone();
    tokio::spawn(async move {
        serve(listener, router_with_database(state, server_db))
            .await
            .unwrap();
    });
    Server {
        addr,
        db,
        tenant_id: company.tenant_id,
        _workdir: workdir,
    }
}

#[tokio::test]
async fn import_http_upload_scan_validate_and_commit() {
    let server = spawn_server().await;
    let csv = "商品编码,商品名称,盘号管理\nHTTP-IMPORT-1,HTTP 导入商品,是\nHTTP-IMPORT-BAD,错误商品,maybe\n";
    let upload = json!({
        "target_type": "sku",
        "file_name": "skus.csv",
        "declared_mime": "text/csv",
        "content_base64": base64(csv.as_bytes())
    });
    let unauthorized = request(
        &server,
        "POST",
        "/api/v1/imports",
        None,
        Some("import-http-upload"),
        Some(upload.clone()),
    )
    .await;
    assert_eq!(unauthorized.status, 401);
    let missing_key = request(
        &server,
        "POST",
        "/api/v1/imports",
        Some(TOKEN),
        None,
        Some(upload.clone()),
    )
    .await;
    assert_eq!(missing_key.status, 400);
    let malformed = json!({
        "target_type": "sku",
        "file_name": "skus.csv",
        "declared_mime": "text/csv",
        "content_base64": "***not-base64***"
    });
    let malformed = request(
        &server,
        "POST",
        "/api/v1/imports",
        Some(TOKEN),
        Some("import-http-malformed"),
        Some(malformed),
    )
    .await;
    assert_eq!(malformed.status, 422);

    let first = request(
        &server,
        "POST",
        "/api/v1/imports",
        Some(TOKEN),
        Some("import-http-upload"),
        Some(upload.clone()),
    )
    .await;
    assert_eq!(first.status, 200, "{first:?}");
    let job_id = Uuid::parse_str(first.body["id"].as_str().unwrap()).unwrap();
    let replay = request(
        &server,
        "POST",
        "/api/v1/imports",
        Some(TOKEN),
        Some("import-http-upload"),
        Some(upload),
    )
    .await;
    assert_eq!(replay.status, 200);
    assert_eq!(replay.body["id"], first.body["id"]);
    let scanned = wait_for_status(&server, job_id, "preview_ready").await;
    assert_eq!(scanned["total_rows"], 2);
    let rows = request(
        &server,
        "GET",
        &format!("/api/v1/imports/{job_id}/rows?limit=10&offset=0"),
        Some(TOKEN),
        None,
        None,
    )
    .await;
    assert_eq!(rows.status, 200);
    assert_eq!(rows.body.as_array().unwrap().len(), 2);
    let mapped = request(
        &server,
        "POST",
        &format!("/api/v1/imports/{job_id}/mapping"),
        Some(TOKEN),
        Some("import-http-map"),
        Some(json!({
            "mapping": {
                "template_version": 1,
                "columns": {
                    "code": "商品编码",
                    "name": "商品名称",
                    "reel_tracked": "盘号管理"
                }
            }
        })),
    )
    .await;
    assert_eq!(mapped.status, 200, "{mapped:?}");
    let validated = request(
        &server,
        "POST",
        &format!("/api/v1/imports/{job_id}/validate"),
        Some(TOKEN),
        Some("import-http-validate"),
        None,
    )
    .await;
    assert_eq!(validated.status, 200, "{validated:?}");
    assert_eq!(validated.body["status"], "ready_to_commit");
    assert_eq!(validated.body["valid_rows"], 1);
    assert_eq!(validated.body["invalid_rows"], 1);
    let commit = request(
        &server,
        "POST",
        &format!("/api/v1/imports/{job_id}/commit"),
        Some(TOKEN),
        Some("import-http-commit"),
        None,
    )
    .await;
    assert_eq!(commit.status, 200, "{commit:?}");
    let completed = wait_for_status(&server, job_id, "completed").await;
    assert_eq!(completed["committed_rows"], 1);
    assert_eq!(completed["rejected_rows"], 0);
    assert!(server
        .db
        .list_skus(server.tenant_id)
        .await
        .unwrap()
        .iter()
        .any(|sku| sku.code == "HTTP-IMPORT-1"));
    let listed = request(
        &server,
        "GET",
        "/api/v1/imports?status=completed&limit=10",
        Some(TOKEN),
        None,
        None,
    )
    .await;
    assert_eq!(listed.status, 200);
    assert_eq!(listed.body.as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn background_job_http_enqueue_replay_list_and_cancel() {
    let server = spawn_server().await;
    let created = request(
        &server,
        "POST",
        "/api/v1/export/jobs",
        Some(TOKEN),
        Some("background-http-create"),
        Some(json!({"dataset": "skus"})),
    )
    .await;
    assert_eq!(created.status, 202, "{created:?}");
    assert_eq!(created.body["status"], "queued");
    let job_id = created.body["id"].as_str().unwrap();
    let replay = request(
        &server,
        "POST",
        "/api/v1/export/jobs",
        Some(TOKEN),
        Some("background-http-create"),
        Some(json!({"dataset": "skus"})),
    )
    .await;
    assert_eq!(replay.status, 202, "{replay:?}");
    assert_eq!(replay.body["id"], created.body["id"]);
    let fetched = request(
        &server,
        "GET",
        &format!("/api/v1/jobs/{job_id}"),
        Some(TOKEN),
        None,
        None,
    )
    .await;
    assert_eq!(fetched.status, 200, "{fetched:?}");
    assert_eq!(fetched.body["kind"], "export.csv");
    let listed = request(
        &server,
        "GET",
        "/api/v1/jobs?limit=10",
        Some(TOKEN),
        None,
        None,
    )
    .await;
    assert_eq!(listed.status, 200, "{listed:?}");
    assert_eq!(listed.body.as_array().unwrap().len(), 1);
    let cancelled = request(
        &server,
        "POST",
        &format!("/api/v1/jobs/{job_id}/cancel"),
        Some(TOKEN),
        None,
        None,
    )
    .await;
    assert_eq!(cancelled.status, 200, "{cancelled:?}");
    assert_eq!(cancelled.body["status"], "cancelled");
    let retried = request(
        &server,
        "POST",
        &format!("/api/v1/jobs/{job_id}/retry"),
        Some(TOKEN),
        None,
        None,
    )
    .await;
    assert_eq!(retried.status, 409, "{retried:?}");
}

async fn login(server: &Server, login_name: &str) -> String {
    let response = request(
        server,
        "POST",
        "/api/v1/auth/login",
        None,
        None,
        Some(json!({
            "login_name": login_name,
            "password": "opening-test-password"
        })),
    )
    .await;
    assert_eq!(response.status, 200, "{response:?}");
    response.body["token"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn opening_stock_http_requires_independent_approval_and_posts_once() {
    let server = spawn_server().await;
    let identity = IdentityService::new(server.db.clone());
    identity.seed_default_roles(server.tenant_id).await.unwrap();
    for login_name in ["opening-creator", "opening-approver"] {
        identity
            .create_user(
                server.tenant_id,
                NewUser {
                    login_name: login_name.into(),
                    display_name: login_name.into(),
                    password: Some("opening-test-password".into()),
                },
                &["admin"],
            )
            .await
            .unwrap();
    }
    let creator_token = login(&server, "opening-creator").await;
    let approver_token = login(&server, "opening-approver").await;
    let setup = SetupService::new(server.db.clone());
    let sku = setup
        .create_sku(server.tenant_id, "HTTP-OPENING", "HTTP 期初商品", false)
        .await
        .unwrap();
    let warehouse = setup.warehouses(server.tenant_id).await.unwrap().remove(0);
    let csv = format!(
        "sku_code,warehouse_code,quantity,cost_value\n{}, {},12,123.45\n",
        sku.code, warehouse.code,
    );
    let upload = json!({
        "file_name": "opening.csv",
        "declared_mime": "text/csv",
        "content_base64": base64(csv.as_bytes()),
        "reason": "HTTP 上线期初建账"
    });
    let created = request(
        &server,
        "POST",
        "/api/v1/opening-stock",
        Some(&creator_token),
        Some("opening-http-create"),
        Some(upload.clone()),
    )
    .await;
    assert_eq!(created.status, 200, "{created:?}");
    assert_eq!(created.body["batch"]["status"], "draft");
    assert_eq!(created.body["batch"]["valid_rows"], 1);
    assert_eq!(created.body["lines"][0]["cost_value"], "123.45");
    let batch_id = created.body["batch"]["id"].as_str().unwrap();
    let version = created.body["batch"]["version"].as_i64().unwrap();
    let replay = request(
        &server,
        "POST",
        "/api/v1/opening-stock",
        Some(&creator_token),
        Some("opening-http-create"),
        Some(upload),
    )
    .await;
    assert_eq!(replay.body["batch"]["id"], created.body["batch"]["id"]);

    let approve_path = format!("/api/v1/opening-stock/{batch_id}/approve");
    let self_approval = request(
        &server,
        "POST",
        &approve_path,
        Some(&creator_token),
        None,
        Some(json!({ "expected_version": version })),
    )
    .await;
    assert_eq!(self_approval.status, 403);
    let approved = request(
        &server,
        "POST",
        &approve_path,
        Some(&approver_token),
        None,
        Some(json!({ "expected_version": version })),
    )
    .await;
    assert_eq!(approved.status, 200, "{approved:?}");
    assert_eq!(approved.body["batch"]["status"], "approved");
    let approved_version = approved.body["batch"]["version"].as_i64().unwrap();
    let post_path = format!("/api/v1/opening-stock/{batch_id}/post");
    let wrong_poster = request(
        &server,
        "POST",
        &post_path,
        Some(&creator_token),
        None,
        Some(json!({ "expected_version": approved_version })),
    )
    .await;
    assert_eq!(wrong_poster.status, 403);
    let posted = request(
        &server,
        "POST",
        &post_path,
        Some(&approver_token),
        None,
        Some(json!({ "expected_version": approved_version })),
    )
    .await;
    assert_eq!(posted.status, 200, "{posted:?}");
    assert_eq!(posted.body["total_quantity"], "12");
    assert_eq!(posted.body["total_cost"], "123.45");
    let replay = request(
        &server,
        "POST",
        &post_path,
        Some(&approver_token),
        None,
        Some(json!({ "expected_version": approved_version })),
    )
    .await;
    assert_eq!(replay.status, 200);
    assert_eq!(replay.body["total_quantity"], "12");
    let listed = request(
        &server,
        "GET",
        "/api/v1/opening-stock",
        Some(&approver_token),
        None,
        None,
    )
    .await;
    assert_eq!(listed.status, 200);
    assert_eq!(listed.body.as_array().unwrap().len(), 1);
    assert_eq!(listed.body[0]["status"], "posted");
}

#[tokio::test]
async fn ai_http_indexes_authorized_knowledge_and_runs_evaluations() {
    let server = spawn_server().await;
    let setup = SetupService::new(server.db.clone());
    let sku = setup
        .create_sku(server.tenant_id, "AI-SKU", "AI 知识商品", false)
        .await
        .unwrap();
    let upload = request(
        &server,
        "POST",
        "/api/v1/attachments",
        Some(TOKEN),
        Some("ai-knowledge-upload"),
        Some(json!({
            "source_type": "product_sku",
            "source_id": sku.id,
            "original_name": "spec.txt",
            "declared_mime": "text/plain",
            "visibility": "organization",
            "content_base64": base64("第二章\n\n电缆额定电压 10kV，长度 100 米。".as_bytes())
        })),
    )
    .await;
    assert_eq!(upload.status, 200, "{upload:?}");
    let attachment_id = upload.body["id"].as_str().unwrap();
    let indexed = request(
        &server,
        "POST",
        "/api/v1/ai/knowledge",
        Some(TOKEN),
        None,
        Some(json!({
            "attachment_id": attachment_id,
            "title": "产品规格",
            "version": "1.0"
        })),
    )
    .await;
    assert_eq!(indexed.status, 200, "{indexed:?}");
    let search = request(
        &server,
        "GET",
        "/api/v1/ai/knowledge/search?query=10kV&limit=5",
        Some(TOKEN),
        None,
        None,
    )
    .await;
    assert_eq!(search.status, 200, "{search:?}");
    assert_eq!(search.body.as_array().unwrap().len(), 1);
    assert_eq!(search.body[0]["title"], "产品规格");
    assert_eq!(search.body[0]["version"], "1.0");
    assert!(search.body[0]["page_or_paragraph"]
        .as_str()
        .unwrap()
        .starts_with("chars "));
    let grounded = request(
        &server,
        "POST",
        "/api/v1/ai/grounded-chat",
        Some(TOKEN),
        None,
        Some(json!({ "query": "额定电压是多少？", "limit": 5 })),
    )
    .await;
    assert_eq!(grounded.status, 200, "{grounded:?}");
    assert_eq!(grounded.body["sources"].as_array().unwrap().len(), 1);
    let evaluation = request(
        &server,
        "POST",
        "/api/v1/ai/evaluations",
        Some(TOKEN),
        None,
        Some(json!({})),
    )
    .await;
    assert_eq!(evaluation.status, 200, "{evaluation:?}");
    assert_eq!(evaluation.body["failed"], 0);
    assert_eq!(evaluation.body["cases"].as_array().unwrap().len(), 14);
}
