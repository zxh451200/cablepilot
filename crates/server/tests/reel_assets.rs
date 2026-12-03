//! 盘具借还的真实 Axum + TCP + SQLite 闭环。

use cablepilot_core::ai::AiToolRegistry;
use cablepilot_core::domain::identity::{
    permission, AccessEffect, AuthContext, AuthorizationPolicy, DataScopeRule, FieldPermissionRule,
    NewUser, ScopeType,
};
use cablepilot_core::domain::ids::new_id;
use cablepilot_core::domain::partner::PartnerType;
use cablepilot_core::domain::quantity::Money;
use cablepilot_core::domain::reel_asset::{
    ReelAsset, ReelAssetDeposit, ReelAssetEvent, ReelAssetEventKind,
};
use cablepilot_core::export::ExportService;
use cablepilot_core::repository::{Database, ReelAssetTransaction, Transaction};
use cablepilot_core::services::reel_asset::{
    CreateReelAssetCommand, ReelAssetService, UpdateCompanySettingsCommand,
};
use cablepilot_core::services::{
    AttachmentService, FinanceService, FulfillmentService, IdentityService, InventoryService,
    PartnerService, PurchaseService, QualityService, SalesService, SetupService,
};
use cablepilot_server::routes::router_with_database;
use cablepilot_server::state::AppState;
use cablepilot_storage::{FileSystemAttachmentStore, SqliteDatabase};
use rust_decimal::Decimal;
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const PASSWORD: &str = "reel-asset-http-password";
const BOOTSTRAP_TOKEN: &str = "reel-asset-bootstrap-token-0123456789abcdef";

#[derive(Debug)]
struct Response {
    status: u16,
    body: Value,
}

struct Server {
    addr: SocketAddr,
    db: Arc<SqliteDatabase>,
    admin: String,
    admin_id: uuid::Uuid,
    partner_id: uuid::Uuid,
    tenant_id: uuid::Uuid,
    organization_id: uuid::Uuid,
    bootstrap_token: String,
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
        // Axum 的 Json 提取器拒绝（如未知字段）返回纯文本错误体，并非 JSON。
        serde_json::from_slice(&raw[end + 4..]).unwrap_or_else(|_| {
            Value::String(String::from_utf8_lossy(&raw[end + 4..]).into_owned())
        })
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

fn id(value: &Value) -> uuid::Uuid {
    uuid::Uuid::parse_str(value["asset"]["id"].as_str().unwrap()).unwrap()
}

async fn spawn_server() -> Server {
    spawn_server_with_auth(
        permission::ALL.to_vec(),
        AuthorizationPolicy::unrestricted(),
    )
    .await
}

async fn spawn_server_with_auth(
    permissions: Vec<&'static str>,
    authorization: AuthorizationPolicy,
) -> Server {
    let workdir = tempfile::tempdir().unwrap();
    let db_path = workdir.path().join("reel-assets.sqlite3");
    let db = Arc::new(SqliteDatabase::open(&db_path).await.unwrap());
    let setup = SetupService::new(db.clone());
    let partners = PartnerService::new(db.clone());
    let identity = IdentityService::new(db.clone());
    let company = setup.create_company("盘具 HTTP 测试公司").await.unwrap();
    let partner = partners
        .create_partner(
            company.tenant_id,
            "REEL-ASSET-CUST",
            PartnerType::Customer,
            "盘具测试客户",
            "盘具测试客户",
            None,
            None,
            None,
            0,
            Decimal::ZERO,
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
                login_name: "reel-admin".into(),
                display_name: "管理员".into(),
                password: Some(PASSWORD.into()),
            },
            &["admin"],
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
        partners,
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
        bootstrap_token: Some(Arc::new(BOOTSTRAP_TOKEN.into())),
        bootstrap_context: AuthContext {
            tenant_id: company.tenant_id,
            user_id: admin.id,
            display_name: "管理员".into(),
            permissions: permissions.into_iter().map(str::to_string).collect(),
            authorization,
            team_ids: Vec::new(),
        },
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let db_for_server = db.clone();
    tokio::spawn(async move {
        axum::serve(listener, router_with_database(state, db_for_server))
            .await
            .unwrap()
    });
    let mut server = Server {
        addr,
        db,
        admin: String::new(),
        admin_id: admin.id,
        partner_id: partner.id,
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        bootstrap_token: BOOTSTRAP_TOKEN.into(),
        _workdir: workdir,
    };
    server.admin = login(&server, "reel-admin").await;
    server
}

async fn enable_lending(server: &Server) {
    let response = request(
        server,
        "PUT",
        "/api/v1/reel-asset-settings",
        Some(&server.admin),
        Some("seed-enable-lending"),
        Some(json!({ "reel_asset_lending": true, "expected_version": 1 })),
    )
    .await;
    assert_eq!(response.status, 200, "{response:?}");
}

async fn create_asset(server: &Server, code: &str, deposit: i64) -> Value {
    let response = request(
        server,
        "POST",
        "/api/v1/reel-assets",
        Some(&server.admin),
        Some(&format!("seed-create-{code}")),
        Some(json!({ "asset_code": code, "deposit_amount": deposit.to_string() })),
    )
    .await;
    assert_eq!(response.status, 200, "{response:?}");
    response.body
}

#[tokio::test]
async fn reel_asset_http_lifecycle_conserves_deposit_and_replays() {
    let server = spawn_server().await;
    let settings = request(
        &server,
        "GET",
        "/api/v1/reel-asset-settings",
        Some(&server.admin),
        None,
        None,
    )
    .await;
    assert_eq!(settings.status, 200, "{settings:?}");
    assert_eq!(settings.body["reel_asset_lending"], false);

    let disabled = request(
        &server,
        "POST",
        "/api/v1/reel-assets",
        Some(&server.admin),
        Some("asset-disabled"),
        Some(json!({ "asset_code": "DRUM-001", "deposit_amount": "50" })),
    )
    .await;
    assert_eq!(disabled.status, 403, "{disabled:?}");

    let enabled_body = json!({ "reel_asset_lending": true, "expected_version": 1 });
    let enabled = request(
        &server,
        "PUT",
        "/api/v1/reel-asset-settings",
        Some(&server.admin),
        Some("asset-enable"),
        Some(enabled_body.clone()),
    )
    .await;
    assert_eq!(enabled.status, 200, "{enabled:?}");
    let enabled_replay = request(
        &server,
        "PUT",
        "/api/v1/reel-asset-settings",
        Some(&server.admin),
        Some("asset-enable"),
        Some(enabled_body),
    )
    .await;
    assert_eq!(enabled_replay.body, enabled.body);

    let create_body = json!({
        "asset_code": "DRUM-001",
        "specification": "木盘",
        "deposit_amount": "50"
    });
    let created = request(
        &server,
        "POST",
        "/api/v1/reel-assets",
        Some(&server.admin),
        Some("asset-create"),
        Some(create_body.clone()),
    )
    .await;
    assert_eq!(created.status, 200, "{created:?}");
    let replay = request(
        &server,
        "POST",
        "/api/v1/reel-assets",
        Some(&server.admin),
        Some("asset-create"),
        Some(create_body),
    )
    .await;
    assert_eq!(replay.body, created.body);
    let asset_id = id(&created.body);
    let transition_path = format!("/api/v1/reel-assets/{asset_id}/transitions");

    let lent = request(
        &server,
        "POST",
        &transition_path,
        Some(&server.admin),
        Some("asset-lend-1"),
        Some(json!({
            "action": "lend",
            "partner_id": server.partner_id,
            "expected_version": 1
        })),
    )
    .await;
    assert_eq!(lent.status, 200, "{lent:?}");
    assert_eq!(lent.body["asset"]["status"], "lent");
    assert_eq!(lent.body["deposit"]["balance"], "50");
    assert!(lent.body["events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|event| { event["kind"] == "deposit_received" && !event["loan_id"].is_null() }));

    let stale = request(
        &server,
        "POST",
        &transition_path,
        Some(&server.admin),
        Some("asset-stale"),
        Some(json!({ "action": "return", "expected_version": 1 })),
    )
    .await;
    assert_eq!(stale.status, 409, "{stale:?}");

    let returned = request(
        &server,
        "POST",
        &transition_path,
        Some(&server.admin),
        Some("asset-return-1"),
        Some(json!({ "action": "return", "expected_version": 2 })),
    )
    .await;
    assert_eq!(returned.status, 200, "{returned:?}");
    assert_eq!(returned.body["asset"]["status"], "available");
    assert_eq!(returned.body["deposit"]["balance"], "0");
    assert_eq!(returned.body["deposit"]["refunded_total"], "50");
    assert!(returned.body["events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|event| { event["kind"] == "returned" && !event["loan_id"].is_null() }));

    request(
        &server,
        "POST",
        &transition_path,
        Some(&server.admin),
        Some("asset-lend-2"),
        Some(json!({
            "action": "lend",
            "partner_id": server.partner_id,
            "expected_version": 3
        })),
    )
    .await;
    let lost = request(
        &server,
        "POST",
        &transition_path,
        Some(&server.admin),
        Some("asset-lose"),
        Some(json!({
            "action": "lose",
            "reason": "运输遗失",
            "expected_version": 4
        })),
    )
    .await;
    assert_eq!(lost.status, 200, "{lost:?}");
    assert_eq!(lost.body["asset"]["status"], "lost");
    assert_eq!(lost.body["deposit"]["forfeited_total"], "50");

    let listed = request(
        &server,
        "GET",
        "/api/v1/reel-assets",
        Some(&server.admin),
        None,
        None,
    )
    .await;
    assert_eq!(listed.status, 200, "{listed:?}");
    assert_eq!(listed.body.as_array().unwrap().len(), 1);
    assert_eq!(listed.body[0]["asset"]["id"], created.body["asset"]["id"]);

    let events = server
        .db
        .list_audit_events(
            uuid::Uuid::parse_str(created.body["asset"]["tenant_id"].as_str().unwrap()).unwrap(),
            "reel_asset",
            asset_id,
        )
        .await
        .unwrap();
    assert!(events.iter().any(|event| event.action == "reel_asset.lent"));
    assert!(events
        .iter()
        .any(|event| event.action == "reel_asset.returned"));
    assert!(events.iter().any(|event| event.action == "reel_asset.lost"));

    let second = request(
        &server,
        "POST",
        "/api/v1/reel-assets",
        Some(&server.admin),
        Some("asset-create-second"),
        Some(json!({ "asset_code": "DRUM-002", "deposit_amount": "10" })),
    )
    .await;
    assert_eq!(second.status, 200, "{second:?}");
    let second_id = id(&second.body);
    let second_path = format!("/api/v1/reel-assets/{second_id}/transitions");
    let second_loan = request(
        &server,
        "POST",
        &second_path,
        Some(&server.admin),
        Some("asset-lend-second"),
        Some(json!({
            "action": "lend",
            "partner_id": server.partner_id,
            "expected_version": 1
        })),
    )
    .await;
    assert_eq!(second_loan.status, 200, "{second_loan:?}");
    let disabled_again = request(
        &server,
        "PUT",
        "/api/v1/reel-asset-settings",
        Some(&server.admin),
        Some("asset-disable"),
        Some(json!({ "reel_asset_lending": false, "expected_version": 2 })),
    )
    .await;
    assert_eq!(disabled_again.status, 200, "{disabled_again:?}");
    let settled = request(
        &server,
        "POST",
        &second_path,
        Some(&server.admin),
        Some("asset-settle-after-disable"),
        Some(json!({ "action": "return", "expected_version": 2 })),
    )
    .await;
    assert_eq!(settled.status, 200, "{settled:?}");
    assert_eq!(settled.body["asset"]["status"], "available");
    assert_eq!(settled.body["deposit"]["balance"], "0");
}

#[tokio::test]
async fn reel_asset_http_requires_keys_and_maps_settings_conflicts() {
    let server = spawn_server().await;
    let unauthenticated = request(
        &server,
        "GET",
        "/api/v1/reel-asset-settings",
        None,
        None,
        None,
    )
    .await;
    assert_eq!(unauthenticated.status, 401);

    for key in [None, Some("   ")] {
        let missing = request(
            &server,
            "PUT",
            "/api/v1/reel-asset-settings",
            Some(&server.admin),
            key,
            Some(json!({ "reel_asset_lending": true, "expected_version": 1 })),
        )
        .await;
        assert_eq!(missing.status, 400, "{missing:?}");
    }

    let long_key = "k".repeat(201);
    let oversized_for_core = request(
        &server,
        "PUT",
        "/api/v1/reel-asset-settings",
        Some(&server.admin),
        Some(&long_key),
        Some(json!({ "reel_asset_lending": true, "expected_version": 1 })),
    )
    .await;
    assert_eq!(oversized_for_core.status, 400, "{oversized_for_core:?}");

    let malformed = request(
        &server,
        "PUT",
        "/api/v1/reel-asset-settings",
        Some(&server.admin),
        Some("unknown-field"),
        Some(json!({
            "reel_asset_lending": true,
            "expected_version": 1,
            "tenant_id": server.tenant_id
        })),
    )
    .await;
    assert_eq!(malformed.status, 422, "{malformed:?}");

    let stale = request(
        &server,
        "PUT",
        "/api/v1/reel-asset-settings",
        Some(&server.admin),
        Some("stale-settings"),
        Some(json!({ "reel_asset_lending": true, "expected_version": 0 })),
    )
    .await;
    assert_eq!(stale.status, 409, "{stale:?}");

    let body = json!({ "reel_asset_lending": true, "expected_version": 1 });
    let enabled = request(
        &server,
        "PUT",
        "/api/v1/reel-asset-settings",
        Some(&server.admin),
        Some("settings-replay"),
        Some(body.clone()),
    )
    .await;
    assert_eq!(enabled.status, 200, "{enabled:?}");
    let changed = request(
        &server,
        "PUT",
        "/api/v1/reel-asset-settings",
        Some(&server.admin),
        Some("settings-replay"),
        Some(json!({ "reel_asset_lending": false, "expected_version": 1 })),
    )
    .await;
    assert_eq!(changed.status, 409, "{changed:?}");
    let replay = request(
        &server,
        "PUT",
        "/api/v1/reel-asset-settings",
        Some(&server.admin),
        Some("settings-replay"),
        Some(body),
    )
    .await;
    assert_eq!(replay.body, enabled.body);
}

#[tokio::test]
async fn reel_asset_http_scrap_keeps_deposit_out_of_receivables() {
    let server = spawn_server().await;
    enable_lending(&server).await;
    let created = create_asset(&server, "DRUM-SCRAP-HTTP", 75).await;
    let asset_id = id(&created);
    let scrapped = request(
        &server,
        "POST",
        &format!("/api/v1/reel-assets/{asset_id}/transitions"),
        Some(&server.admin),
        Some("scrap-http"),
        Some(json!({
            "action": "scrap",
            "reason": "木框损坏",
            "expected_version": 1
        })),
    )
    .await;
    assert_eq!(scrapped.status, 200, "{scrapped:?}");
    assert_eq!(scrapped.body["asset"]["status"], "scrapped");
    assert_eq!(scrapped.body["deposit"]["received_total"], "0");
    assert_eq!(scrapped.body["deposit"]["forfeited_total"], "0");
    assert!(server
        .db
        .list_finance_documents_for_organization(server.tenant_id, server.organization_id)
        .await
        .unwrap()
        .is_empty());

    let invalid_reason = request(
        &server,
        "POST",
        &format!("/api/v1/reel-assets/{asset_id}/transitions"),
        Some(&server.admin),
        Some("scrap-http-without-reason"),
        Some(json!({ "action": "scrap", "reason": "  ", "expected_version": 2 })),
    )
    .await;
    assert_eq!(invalid_reason.status, 422, "{invalid_reason:?}");
}

#[tokio::test]
async fn reel_asset_http_redacts_deposit_fields_without_finance_amount_permission() {
    let authorization = AuthorizationPolicy {
        data_scopes: vec![DataScopeRule::allow("*", ScopeType::Tenant, None)],
        field_permissions: Vec::new(),
    };
    let server = spawn_server_with_auth(vec![permission::INVENTORY_VIEW], authorization).await;
    enable_lending(&server).await;
    create_asset(&server, "DRUM-REDACTED", 80).await;

    let listed = request(
        &server,
        "GET",
        "/api/v1/reel-assets",
        Some(&server.bootstrap_token),
        None,
        None,
    )
    .await;
    assert_eq!(listed.status, 200, "{listed:?}");
    assert_eq!(listed.body[0]["asset"]["status"], "available");
    assert_eq!(listed.body[0]["asset"]["version"], 1);
    assert_no_deposit_amounts(&listed.body);
}

fn assert_no_deposit_amounts(value: &Value) {
    match value {
        Value::Object(object) => {
            for field in [
                "deposit_amount",
                "balance",
                "received_total",
                "refunded_total",
                "forfeited_total",
                "amount",
            ] {
                assert!(object.get(field).is_none(), "敏感字段泄露：{field}");
            }
            for child in object.values() {
                assert_no_deposit_amounts(child);
            }
        }
        Value::Array(items) => items.iter().for_each(assert_no_deposit_amounts),
        _ => {}
    }
}

#[tokio::test]
async fn reel_asset_explicit_write_scope_is_not_broadened_by_tenant_read_scope() {
    let allowed_id = new_id();
    let denied_id = new_id();
    let authorization = AuthorizationPolicy {
        data_scopes: vec![
            DataScopeRule::allow("*", ScopeType::Tenant, None),
            DataScopeRule::allow(
                "reel_asset",
                ScopeType::Explicit,
                Some(allowed_id.to_string()),
            ),
        ],
        field_permissions: vec![FieldPermissionRule {
            field: "*".into(),
            effect: AccessEffect::Allow,
        }],
    };
    let server = spawn_server_with_auth(
        vec![permission::INVENTORY_VIEW, permission::INVENTORY_ADJUST],
        authorization,
    )
    .await;
    let service = ReelAssetService::new(server.db.clone());
    service
        .update_settings(UpdateCompanySettingsCommand {
            tenant_id: server.tenant_id,
            actor_user_id: server.admin_id,
            reel_asset_lending: true,
            expected_version: 1,
            idempotency_key: "seed-write-scope-settings".into(),
        })
        .await
        .unwrap();
    let mut tx = server.db.begin().await.unwrap();
    for (asset_id, code) in [
        (allowed_id, "DRUM-WRITE-ALLOWED"),
        (denied_id, "DRUM-WRITE-DENIED"),
    ] {
        let mut asset = ReelAsset::new(
            server.tenant_id,
            server.organization_id,
            code,
            None,
            None,
            Money::ZERO,
        )
        .unwrap();
        asset.id = asset_id;
        let mut event = ReelAssetEvent::new(
            &asset,
            ReelAssetEventKind::Created,
            None,
            None,
            Money::ZERO,
            None,
            server.admin_id,
        );
        // 触发器要求事件时间不早于资产创建时间；直接对齐避免时钟精度造成的误判。
        event.occurred_at = asset.created_at;
        let events = vec![event];
        tx.insert_reel_asset(&asset, &ReelAssetDeposit::empty(asset_id), &events)
            .await
            .unwrap();
    }
    tx.commit().await.unwrap();

    // Both assets are readable through the tenant read union.
    let listed = request(
        &server,
        "GET",
        "/api/v1/reel-assets",
        Some(&server.bootstrap_token),
        None,
        None,
    )
    .await;
    assert_eq!(listed.status, 200, "{listed:?}");
    assert_eq!(listed.body.as_array().unwrap().len(), 2);

    let create = request(
        &server,
        "POST",
        "/api/v1/reel-assets",
        Some(&server.bootstrap_token),
        Some("write-scope-create"),
        Some(json!({ "asset_code": "DRUM-WRITE-CREATE", "deposit_amount": "0" })),
    )
    .await;
    assert_eq!(create.status, 403, "{create:?}");

    for (asset_id, expected_status) in [(allowed_id, 200), (denied_id, 403)] {
        let transition = request(
            &server,
            "POST",
            &format!("/api/v1/reel-assets/{asset_id}/transitions"),
            Some(&server.bootstrap_token),
            Some(&format!("write-scope-{asset_id}")),
            Some(json!({
                "action": "lend",
                "partner_id": server.partner_id,
                "expected_version": 1
            })),
        )
        .await;
        assert_eq!(transition.status, expected_status, "{transition:?}");
    }

    // 详情接口按读取范围取并集：租户读取范围允许看到该资产；
    // 显式写入范围的约束仍由上面的 create / transition 断言守住。
    let readable = request(
        &server,
        "GET",
        &format!("/api/v1/reel-assets/{denied_id}"),
        Some(&server.bootstrap_token),
        None,
        None,
    )
    .await;
    assert_eq!(readable.status, 200, "{readable:?}");
    assert_eq!(readable.body["asset"]["id"], denied_id.to_string());
}

#[tokio::test]
async fn reel_asset_create_requires_finance_amount_field_permission() {
    let authorization = AuthorizationPolicy {
        data_scopes: vec![DataScopeRule::allow("*", ScopeType::Tenant, None)],
        field_permissions: Vec::new(),
    };
    let server = spawn_server_with_auth(vec![permission::INVENTORY_ADJUST], authorization).await;
    enable_lending(&server).await;
    let response = request(
        &server,
        "POST",
        "/api/v1/reel-assets",
        Some(&server.bootstrap_token),
        Some("denied-deposit-amount"),
        Some(json!({ "asset_code": "DRUM-AMOUNT-DENIED", "deposit_amount": "50" })),
    )
    .await;
    assert_eq!(response.status, 403, "{response:?}");
}
