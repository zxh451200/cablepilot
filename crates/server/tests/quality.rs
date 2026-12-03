//! 真实 Axum router + SQLite 的质检提交、独立审批与库存对账回归测试。

use cablepilot_core::ai::AiToolRegistry;
use cablepilot_core::domain::identity::{
    permission, AccessEffect, AuthContext, AuthorizationPolicy, DataScopeRule, FieldPermissionRule,
    NewUser, ScopeType,
};
use cablepilot_core::domain::ids::new_id;
use cablepilot_core::domain::inventory::MovementKind;
use cablepilot_core::domain::reel::QualityStatus;
use cablepilot_core::export::ExportService;
use cablepilot_core::repository::Database;
use cablepilot_core::services::identity::IdentityStore;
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
use std::net::SocketAddr;
use std::str::FromStr;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use uuid::Uuid;

const PASSWORD: &str = "quality-test-password";

struct TestServer {
    addr: SocketAddr,
    db: Arc<SqliteDatabase>,
    tenant_id: Uuid,
    organization_id: Uuid,
    warehouse_id: Uuid,
    sku_id: Uuid,
    submitter_id: Uuid,
    approver_id: Uuid,
    self_approver_id: Uuid,
    submitter_token: String,
    approver_token: String,
    self_approver_token: String,
    reader_token: String,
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
    let company = setup.create_company("质检路由测试公司").await.unwrap();
    let warehouse = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
    let sku = setup
        .create_sku(company.tenant_id, "QUALITY-HTTP-SKU", "质检测试电缆", true)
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
    let warehouse_role = identity
        .roles(company.tenant_id)
        .await
        .unwrap()
        .into_iter()
        .find(|role| role.role_code == "warehouse")
        .unwrap();
    let mut warehouse_policy = identity
        .role_authorization(company.tenant_id, warehouse_role.id)
        .await
        .unwrap()
        .policy;
    warehouse_policy
        .field_permissions
        .push(FieldPermissionRule {
            field: "inventory.cost".into(),
            effect: AccessEffect::Allow,
        });
    identity
        .replace_role_authorization(
            company.tenant_id,
            admin.id,
            warehouse_role.id,
            warehouse_policy,
            warehouse_role.version,
            "质检对账测试需要读取库存成本",
            "quality-test-warehouse-cost",
        )
        .await
        .unwrap();
    let create_user = |login_name: &str, role: &str| {
        let identity = identity.clone();
        let tenant_id = company.tenant_id;
        let actor_id = admin.id;
        let login_name = login_name.to_string();
        let role = role.to_string();
        async move {
            identity
                .create_user_with_actor(
                    tenant_id,
                    NewUser {
                        login_name: login_name.clone(),
                        display_name: login_name,
                        password: Some(PASSWORD.into()),
                    },
                    &[role.as_str()],
                    Some(actor_id),
                )
                .await
                .unwrap()
        }
    };
    let submitter = create_user("quality-submitter", "warehouse").await;
    let approver = create_user("quality-approver", "manager").await;
    let self_approver = identity
        .create_user_with_actor(
            company.tenant_id,
            NewUser {
                login_name: "quality-self-approver".into(),
                display_name: "quality-self-approver".into(),
                password: Some(PASSWORD.into()),
            },
            &["warehouse", "manager"],
            Some(admin.id),
        )
        .await
        .unwrap();
    create_user("quality-reader", "sales").await;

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
        db,
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        warehouse_id: warehouse.id,
        sku_id: sku.id,
        submitter_id: submitter.id,
        approver_id: approver.id,
        self_approver_id: self_approver.id,
        submitter_token: String::new(),
        approver_token: String::new(),
        self_approver_token: String::new(),
        reader_token: String::new(),
        _attachment_dir: attachment_dir,
    };
    TestServer {
        submitter_token: login_token(&server, "quality-submitter").await,
        approver_token: login_token(&server, "quality-approver").await,
        self_approver_token: login_token(&server, "quality-self-approver").await,
        reader_token: login_token(&server, "quality-reader").await,
        ..server
    }
}

async fn login(server: &TestServer, login_name: &str, password: &str) -> Response {
    request(
        server,
        "POST",
        "/api/v1/auth/login",
        None,
        &[],
        Some(json!({ "login_name": login_name, "password": password })),
    )
    .await
}

async fn login_token(server: &TestServer, login_name: &str) -> String {
    let response = login(server, login_name, PASSWORD).await;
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

async fn receive_reel(server: &TestServer, code: &str) -> cablepilot_core::domain::reel::CableReel {
    InventoryService::new(server.db.clone())
        .receive_reel(ReceiveReelCommand {
            tenant_id: server.tenant_id,
            organization_id: server.organization_id,
            warehouse_id: server.warehouse_id,
            location_id: None,
            sku_id: server.sku_id,
            reel_code: code.into(),
            lot_code: None,
            length_m: Decimal::from(80),
            cost_value: Decimal::from(800),
            quality_status: QualityStatus::Released,
            receipt_id: new_id(),
            line_no: 1,
            idempotency_key: format!("quality-receive-{code}"),
            actor_user_id: Some(server.submitter_id),
        })
        .await
        .unwrap()
        .reel
}

fn submit_body(reel_id: Uuid, expected_version: i64, reason: &str) -> Value {
    json!({
        "reel_id": reel_id,
        "reason": reason,
        "expected_reel_version": expected_version
    })
}

fn decide_body(decision: &str, reason: &str, inspection_version: i64, reel_version: i64) -> Value {
    json!({
        "decision": decision,
        "reason": reason,
        "scrap_disposition": (decision == "scrap").then_some("cut_and_destroyed"),
        "expected_inspection_version": inspection_version,
        "expected_reel_version": reel_version
    })
}

async fn submit(
    server: &TestServer,
    reel_id: Uuid,
    expected_version: i64,
    reason: &str,
    key: Option<&str>,
) -> Response {
    submit_as(
        server,
        reel_id,
        expected_version,
        reason,
        key,
        &server.submitter_token,
    )
    .await
}

async fn submit_as(
    server: &TestServer,
    reel_id: Uuid,
    expected_version: i64,
    reason: &str,
    key: Option<&str>,
    token: &str,
) -> Response {
    let key_header = key.map(|key| ("Idempotency-Key", key));
    let headers: &[(&str, &str)] = match &key_header {
        Some(header) => std::slice::from_ref(header),
        None => &[],
    };
    request(
        server,
        "POST",
        "/api/v1/quality/inspections",
        Some(token),
        headers,
        Some(submit_body(reel_id, expected_version, reason)),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn decide(
    server: &TestServer,
    inspection_id: Uuid,
    decision: &str,
    reason: &str,
    inspection_version: i64,
    reel_version: i64,
    key: Option<&str>,
    token: &str,
) -> Response {
    let key_header = key.map(|key| ("Idempotency-Key", key));
    let headers: &[(&str, &str)] = match &key_header {
        Some(header) => std::slice::from_ref(header),
        None => &[],
    };
    request(
        server,
        "POST",
        &format!("/api/v1/quality/inspections/{inspection_id}/decide"),
        Some(token),
        headers,
        Some(decide_body(
            decision,
            reason,
            inspection_version,
            reel_version,
        )),
    )
    .await
}

fn id(value: &Value) -> Uuid {
    Uuid::parse_str(value.as_str().unwrap()).unwrap()
}

fn decimal(value: &Value) -> Decimal {
    value
        .as_str()
        .map(Decimal::from_str)
        .unwrap_or_else(|| value.to_string().parse())
        .unwrap_or_else(|error| panic!("无法解析十进制字段 {value}: {error}"))
}

async fn assert_history_and_detail(server: &TestServer, reel_id: Uuid, inspection: &Value) {
    let history = request(
        server,
        "GET",
        &format!("/api/v1/quality/inspections?reel_id={reel_id}"),
        Some(&server.reader_token),
        &[],
        None,
    )
    .await;
    assert_eq!(history.status, 200, "{history:?}");
    assert_eq!(history.body, json!([inspection]));

    let organization_history = request(
        server,
        "GET",
        "/api/v1/quality/inspections",
        Some(&server.reader_token),
        &[],
        None,
    )
    .await;
    assert_eq!(organization_history.status, 200, "{organization_history:?}");
    // 组织级历史包含该组织下所有盘号的检查；同一测试可能已为其它盘号创建检查，
    // 因此只断言当前检查在列表内，而不是列表恰好只有一条。
    assert!(
        organization_history
            .body
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item == inspection),
        "组织历史必须包含当前检查：{organization_history:?}"
    );

    let detail = request(
        server,
        "GET",
        &format!("/api/v1/quality/inspections/{}", id(&inspection["id"])),
        Some(&server.reader_token),
        &[],
        None,
    )
    .await;
    assert_eq!(detail.status, 200, "{detail:?}");
    assert_eq!(detail.body, *inspection);
}

async fn assert_reconciled(
    server: &TestServer,
    reel_id: Uuid,
    length: Decimal,
    cost: Decimal,
    blocked: Decimal,
) {
    let response = request(
        server,
        "GET",
        &format!("/api/v1/reels/{reel_id}/reconcile"),
        Some(&server.approver_token),
        &[],
        None,
    )
    .await;
    assert_eq!(response.status, 200, "{response:?}");
    let body = response.body;
    assert_eq!(body["reel_id"], json!(reel_id));
    assert_eq!(body["consistent"], true, "{body:?}");
    for field in [
        "recorded_remaining_m",
        "rebuilt_from_events_m",
        "rebuilt_from_ledger_m",
        "balance_on_hand",
    ] {
        assert_eq!(decimal(&body[field]), length, "{field}: {body:?}");
    }
    assert_eq!(decimal(&body["recorded_remaining_cost"]), cost, "{body:?}");
    assert_eq!(decimal(&body["rebuilt_from_ledger_cost"]), cost, "{body:?}");
    for field in [
        "recorded_reserved_m",
        "rebuilt_from_events_reserved_m",
        "balance_reserved",
    ] {
        assert_eq!(decimal(&body[field]), Decimal::ZERO, "{field}: {body:?}");
    }
    for field in [
        "recorded_blocked_m",
        "rebuilt_from_events_blocked_m",
        "rebuilt_from_ledger_blocked_m",
        "balance_blocked",
    ] {
        assert_eq!(decimal(&body[field]), blocked, "{field}: {body:?}");
    }
}

#[tokio::test]
async fn explicit_inspection_deny_filters_history_and_blocks_detail_and_decision() {
    let server = spawn_server().await;
    let reel = receive_reel(&server, "R-QUALITY-SCOPE").await;
    let submitted = submit(
        &server,
        reel.id,
        reel.version,
        "授权范围检查",
        Some("quality-scope-submit"),
    )
    .await;
    assert_eq!(submitted.status, 200, "{submitted:?}");
    let inspection_id = id(&submitted.body["inspection"]["id"]);

    let mut policy = AuthorizationPolicy::unrestricted();
    policy.data_scopes.push(DataScopeRule::deny(
        "quality_inspection",
        ScopeType::Explicit,
        Some(inspection_id.to_string()),
    ));
    let mut tx = server.db.begin_identity().await.unwrap();
    tx.replace_authorization(server.tenant_id, "user", server.self_approver_id, &policy)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let token = login_token(&server, "quality-self-approver").await;

    let history = request(
        &server,
        "GET",
        &format!("/api/v1/quality/inspections?reel_id={}", reel.id),
        Some(&token),
        &[],
        None,
    )
    .await;
    assert_eq!(history.status, 200, "{history:?}");
    assert_eq!(history.body, json!([]));

    let detail = request(
        &server,
        "GET",
        &format!("/api/v1/quality/inspections/{inspection_id}"),
        Some(&token),
        &[],
        None,
    )
    .await;
    assert_eq!(detail.status, 403, "{detail:?}");
    let decision = decide(
        &server,
        inspection_id,
        "release",
        "显式拒绝质检不得审批",
        1,
        2,
        Some("quality-scope-denied-decision"),
        &token,
    )
    .await;
    assert_eq!(decision.status, 403, "{decision:?}");
}

#[tokio::test]
async fn quality_login_permissions_and_read_access_are_enforced() {
    let server = spawn_server().await;
    let cases = [
        (
            "quality-submitter",
            &server.submitter_token,
            permission::INVENTORY_RECEIVE,
            permission::QUALITY_APPROVE,
        ),
        (
            "quality-approver",
            &server.approver_token,
            permission::QUALITY_APPROVE,
            permission::INVENTORY_RECEIVE,
        ),
        (
            "quality-reader",
            &server.reader_token,
            permission::INVENTORY_VIEW,
            permission::INVENTORY_RECEIVE,
        ),
    ];
    for (login_name, token, granted, denied) in cases {
        let response = login(&server, login_name, PASSWORD).await;
        assert_eq!(response.status, 200, "{response:?}");
        let permissions = response.body["permissions"].as_array().unwrap();
        assert!(permissions.contains(&json!(granted)), "{response:?}");
        assert!(!permissions.contains(&json!(denied)), "{response:?}");
        let me = request(&server, "GET", "/api/v1/auth/me", Some(token), &[], None).await;
        assert_eq!(me.status, 200, "{me:?}");
        assert_eq!(me.body["permissions"], response.body["permissions"]);
    }

    let reel = receive_reel(&server, "R-QUALITY-AUTH").await;
    let submitted = submit(
        &server,
        reel.id,
        reel.version,
        "入库外观检查",
        Some("quality-auth-submit"),
    )
    .await;
    assert_eq!(submitted.status, 200, "{submitted:?}");
    let inspection = submitted.body["inspection"].clone();
    let inspection_id = id(&inspection["id"]);

    for path in [
        format!("/api/v1/quality/inspections?reel_id={}", reel.id),
        format!("/api/v1/quality/inspections/{inspection_id}"),
    ] {
        assert_eq!(
            request(&server, "GET", &path, None, &[], None).await.status,
            401
        );
    }
    assert_history_and_detail(&server, reel.id, &inspection).await;
    let reconcile = request(
        &server,
        "GET",
        &format!("/api/v1/reels/{}/reconcile", reel.id),
        Some(&server.reader_token),
        &[],
        None,
    )
    .await;
    assert_eq!(reconcile.status, 200, "{reconcile:?}");
    assert!(reconcile.body["recorded_remaining_cost"].is_null());
    assert!(reconcile.body["rebuilt_from_ledger_cost"].is_null());

    let forbidden_submit = request(
        &server,
        "POST",
        "/api/v1/quality/inspections",
        Some(&server.reader_token),
        &[("Idempotency-Key", "quality-reader-cannot-submit")],
        Some(submit_body(reel.id, 2, "销售账号不能提交质检")),
    )
    .await;
    assert_eq!(forbidden_submit.status, 403, "{forbidden_submit:?}");
    let forbidden_decide = decide(
        &server,
        inspection_id,
        "release",
        "销售账号不能审批",
        1,
        2,
        Some("quality-reader-cannot-decide"),
        &server.reader_token,
    )
    .await;
    assert_eq!(forbidden_decide.status, 403, "{forbidden_decide:?}");
    let warehouse_decide = decide(
        &server,
        inspection_id,
        "release",
        "仓管默认不能审批质量处置",
        1,
        2,
        Some("quality-warehouse-cannot-decide"),
        &server.submitter_token,
    )
    .await;
    assert_eq!(warehouse_decide.status, 403, "{warehouse_decide:?}");
}

#[tokio::test]
async fn quality_submit_is_idempotent_versioned_and_release_requires_independent_approval() {
    let server = spawn_server().await;
    let reel = receive_reel(&server, "R-QUALITY-RELEASE").await;
    let reason = " 入库外观与长度复核 ";
    let submitter_token = &server.self_approver_token;
    let missing_key = submit_as(
        &server,
        reel.id,
        reel.version,
        reason,
        None,
        submitter_token,
    )
    .await;
    assert_eq!(missing_key.status, 400, "{missing_key:?}");
    let stale_submit = submit_as(
        &server,
        reel.id,
        reel.version + 10,
        reason,
        Some("quality-release-stale-submit"),
        submitter_token,
    )
    .await;
    assert_eq!(stale_submit.status, 409, "{stale_submit:?}");

    let submitted = submit_as(
        &server,
        reel.id,
        reel.version,
        reason,
        Some("quality-release-submit"),
        submitter_token,
    )
    .await;
    assert_eq!(submitted.status, 200, "{submitted:?}");
    let pending = submitted.body["inspection"].clone();
    assert_eq!(pending["status"], "pending_approval");
    assert_eq!(pending["version"], 1);
    assert_eq!(pending["reason"], reason.trim());
    assert_eq!(pending["submitted_by"], json!(server.self_approver_id));
    assert!(pending["approved_by"].is_null());
    assert_eq!(submitted.body["reel"]["quality_status"], "pending");
    assert_eq!(submitted.body["reel"]["status"], "frozen");
    assert_eq!(submitted.body["reel"]["version"], 2);
    assert_eq!(
        decimal(&submitted.body["reel"]["remaining_length"]),
        Decimal::from(80)
    );
    assert_eq!(
        decimal(&submitted.body["reel"]["remaining_cost_value"]),
        Decimal::from(800)
    );

    let replay = submit_as(
        &server,
        reel.id,
        reel.version,
        reason,
        Some("quality-release-submit"),
        submitter_token,
    )
    .await;
    assert_eq!(replay.status, 200, "{replay:?}");
    assert_eq!(replay.body, submitted.body);
    let changed_replay = submit_as(
        &server,
        reel.id,
        reel.version,
        "同键不同原因",
        Some("quality-release-submit"),
        submitter_token,
    )
    .await;
    assert_eq!(changed_replay.status, 409, "{changed_replay:?}");
    assert_history_and_detail(&server, reel.id, &pending).await;

    let inspection_id = id(&pending["id"]);
    let missing_decision_key = decide(
        &server,
        inspection_id,
        "release",
        "缺少审批幂等键",
        1,
        2,
        None,
        &server.approver_token,
    )
    .await;
    assert_eq!(missing_decision_key.status, 400, "{missing_decision_key:?}");
    for (key, inspection_version, reel_version) in [
        ("quality-release-stale-inspection", 10, 2),
        ("quality-release-stale-reel", 1, 1),
    ] {
        let stale = decide(
            &server,
            inspection_id,
            "release",
            "过期版本不能审批",
            inspection_version,
            reel_version,
            Some(key),
            &server.approver_token,
        )
        .await;
        assert_eq!(stale.status, 409, "{stale:?}");
    }
    let self_approval = decide(
        &server,
        inspection_id,
        "release",
        "提交人不能审批自己的检查",
        1,
        2,
        Some("quality-release-self-approval"),
        submitter_token,
    )
    .await;
    assert_eq!(self_approval.status, 409, "{self_approval:?}");
    assert!(self_approval.body["detail"]
        .as_str()
        .unwrap()
        .contains("self_approval_forbidden"));
    assert_history_and_detail(&server, reel.id, &pending).await;

    let release = decide(
        &server,
        inspection_id,
        "release",
        "独立审批人确认合格",
        1,
        2,
        Some("quality-release-decide"),
        &server.approver_token,
    )
    .await;
    assert_eq!(release.status, 200, "{release:?}");
    let released = release.body["inspection"].clone();
    assert_eq!(released["status"], "released");
    assert_eq!(released["version"], 2);
    assert_eq!(released["approved_by"], json!(server.approver_id));
    assert_eq!(released["decision_reason"], "独立审批人确认合格");
    assert!(released["decided_at"].is_string());
    assert_eq!(release.body["reel"]["quality_status"], "released");
    assert_eq!(release.body["reel"]["status"], "available");
    assert_eq!(release.body["reel"]["version"], 3);
    assert_eq!(
        decimal(&release.body["reel"]["remaining_length"]),
        Decimal::from(80)
    );
    assert_eq!(
        decimal(&release.body["reel"]["remaining_cost_value"]),
        Decimal::from(800)
    );

    let release_replay = decide(
        &server,
        inspection_id,
        "release",
        "独立审批人确认合格",
        1,
        2,
        Some("quality-release-decide"),
        &server.approver_token,
    )
    .await;
    assert_eq!(release_replay.status, 200, "{release_replay:?}");
    assert_eq!(release_replay.body, release.body);
    let changed_decision_replay = decide(
        &server,
        inspection_id,
        "release",
        "同键不同审批原因",
        1,
        2,
        Some("quality-release-decide"),
        &server.approver_token,
    )
    .await;
    assert_eq!(
        changed_decision_replay.status, 409,
        "{changed_decision_replay:?}"
    );
    assert_history_and_detail(&server, reel.id, &released).await;
    assert_reconciled(
        &server,
        reel.id,
        Decimal::from(80),
        Decimal::from(800),
        Decimal::ZERO,
    )
    .await;
}

#[tokio::test]
async fn quality_reject_and_scrap_preserve_history_and_reconcile_length_and_cost() {
    let server = spawn_server().await;
    let rejected_reel = receive_reel(&server, "R-QUALITY-REJECT").await;
    let rejected_pending = submit(
        &server,
        rejected_reel.id,
        rejected_reel.version,
        "盘号标识不符合验收要求",
        Some("quality-reject-submit"),
    )
    .await;
    assert_eq!(rejected_pending.status, 200, "{rejected_pending:?}");
    let rejected = decide(
        &server,
        id(&rejected_pending.body["inspection"]["id"]),
        "reject",
        "退回供应商重新标识",
        1,
        2,
        Some("quality-reject-decide"),
        &server.approver_token,
    )
    .await;
    assert_eq!(rejected.status, 200, "{rejected:?}");
    assert_eq!(rejected.body["inspection"]["status"], "rejected");
    assert_eq!(
        rejected.body["inspection"]["approved_by"],
        json!(server.approver_id)
    );
    assert_eq!(rejected.body["reel"]["quality_status"], "rejected");
    assert_eq!(rejected.body["reel"]["status"], "frozen");
    assert_eq!(
        decimal(&rejected.body["reel"]["remaining_length"]),
        Decimal::from(80)
    );
    assert_eq!(
        decimal(&rejected.body["reel"]["remaining_cost_value"]),
        Decimal::from(800)
    );
    assert_history_and_detail(&server, rejected_reel.id, &rejected.body["inspection"]).await;
    assert_reconciled(
        &server,
        rejected_reel.id,
        Decimal::from(80),
        Decimal::from(800),
        Decimal::from(80),
    )
    .await;

    let scrap_reel = receive_reel(&server, "R-QUALITY-SCRAP").await;
    let scrap_pending = submit(
        &server,
        scrap_reel.id,
        scrap_reel.version,
        "护套破损，申请报废",
        Some("quality-scrap-submit"),
    )
    .await;
    assert_eq!(scrap_pending.status, 200, "{scrap_pending:?}");
    let scrap_inspection_id = id(&scrap_pending.body["inspection"]["id"]);
    let missing_disposition = request(
        &server,
        "POST",
        &format!("/api/v1/quality/inspections/{scrap_inspection_id}/decide"),
        Some(&server.approver_token),
        &[("Idempotency-Key", "quality-scrap-missing-disposition")],
        Some(json!({
            "decision": "scrap",
            "reason": "缺少实物处理方式",
            "expected_inspection_version": 1,
            "expected_reel_version": 2
        })),
    )
    .await;
    assert_eq!(missing_disposition.status, 422, "{missing_disposition:?}");
    let scrapped = decide(
        &server,
        scrap_inspection_id,
        "scrap",
        "确认无法修复，冲销库存长度和成本",
        1,
        2,
        Some("quality-scrap-decide"),
        &server.approver_token,
    )
    .await;
    assert_eq!(scrapped.status, 200, "{scrapped:?}");
    assert_eq!(scrapped.body["inspection"]["status"], "scrapped");
    assert_eq!(scrapped.body["inspection"]["version"], 2);
    assert_eq!(
        scrapped.body["inspection"]["scrap_disposition"],
        "cut_and_destroyed"
    );
    assert_eq!(
        scrapped.body["inspection"]["approved_by"],
        json!(server.approver_id)
    );
    assert_eq!(scrapped.body["reel"]["quality_status"], "rejected");
    assert_eq!(scrapped.body["reel"]["status"], "scrapped");
    assert_eq!(
        decimal(&scrapped.body["reel"]["remaining_length"]),
        Decimal::ZERO
    );
    assert_eq!(
        decimal(&scrapped.body["reel"]["remaining_cost_value"]),
        Decimal::ZERO
    );
    assert_eq!(
        decimal(&scrapped.body["reel"]["reserved_length"]),
        Decimal::ZERO
    );

    let stored = server
        .db
        .get_reel(server.tenant_id, scrap_reel.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status.as_code(), "scrapped");
    assert_eq!(stored.remaining_length.value(), Decimal::ZERO);
    assert_eq!(stored.remaining_cost_value.value(), Decimal::ZERO);
    let ledger = server
        .db
        .list_ledger_for_reel(server.tenant_id, scrap_reel.id)
        .await
        .unwrap();
    let adjustment = ledger
        .iter()
        .find(|entry| {
            entry.kind == MovementKind::StockAdjustment
                && entry.source.doc_id == scrap_inspection_id
        })
        .expect("报废应写入库存冲销流水");
    assert_eq!(adjustment.quantity_delta, Decimal::from(-80));
    assert_eq!(adjustment.cost_delta.value(), Decimal::from(-800));
    assert_eq!(adjustment.blocked_delta, Decimal::from(-80));
    assert_eq!(
        ledger
            .iter()
            .map(|entry| entry.quantity_delta)
            .sum::<Decimal>(),
        Decimal::ZERO
    );
    assert_eq!(
        ledger
            .iter()
            .map(|entry| entry.cost_delta.value())
            .sum::<Decimal>(),
        Decimal::ZERO
    );

    assert_history_and_detail(&server, scrap_reel.id, &scrapped.body["inspection"]).await;
    assert_reconciled(
        &server,
        scrap_reel.id,
        Decimal::ZERO,
        Decimal::ZERO,
        Decimal::ZERO,
    )
    .await;
}
