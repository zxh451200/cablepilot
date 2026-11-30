//! 真实 Axum router + SQLite 的企业调拨接口测试。

use cablepilot_core::ai::AiToolRegistry;
use cablepilot_core::domain::identity::{permission, AuthContext, AuthorizationPolicy, NewUser};
use cablepilot_core::domain::ids::new_id;
use cablepilot_core::domain::inventory::{BalanceKey, InventoryBalance, NewTransferOrderLine};
use cablepilot_core::domain::master::Warehouse;
use cablepilot_core::domain::reel::QualityStatus;
use cablepilot_core::export::ExportService;
use cablepilot_core::repository::Database;
use cablepilot_core::services::inventory::{CreateTransferOrderCommand, InventoryService};
use cablepilot_core::services::{
    AttachmentService, FinanceService, FulfillmentService, IdentityService, PartnerService,
    PurchaseService, QualityService, SalesService, SetupService,
};
use cablepilot_server::routes::router;
use cablepilot_server::state::AppState;
use cablepilot_storage::{FileSystemAttachmentStore, SqliteDatabase};
use rust_decimal::Decimal;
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
const LOT_CODE: &str = "LOT-TRANSFER-001";

struct TestServer {
    addr: SocketAddr,
    db: Arc<SqliteDatabase>,
    sql_pool: SqlitePool,
    tenant_id: Uuid,
    organization_id: Uuid,
    warehouse_user_id: Uuid,
    warehouse_token: String,
    manager_token: String,
    sku_id: Uuid,
    from_warehouse_id: Uuid,
    to_warehouse_id: Uuid,
    _db_dir: TempDir,
    _attachment_dir: TempDir,
}

#[derive(Debug)]
struct Response {
    status: u16,
    body: Value,
}

struct TransferOrder {
    id: Uuid,
    line_id: Uuid,
    version: i64,
}

async fn spawn_server() -> TestServer {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::ERROR)
        .try_init();
    let db_dir = tempfile::tempdir().unwrap();
    let db_path = db_dir.path().join("transfers.sqlite");
    let db = Arc::new(SqliteDatabase::open(&db_path).await.unwrap());
    let sql_pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(&db_path)
                .create_if_missing(false)
                .foreign_keys(true),
        )
        .await
        .unwrap();
    let setup = SetupService::new(db.clone());
    let company = setup.create_company("调拨路由测试公司").await.unwrap();
    let from_warehouse = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
    let to_warehouse = Warehouse {
        id: new_id(),
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        code: "WH02".into(),
        name: "目的仓".into(),
    };
    let sku = setup
        .create_sku(company.tenant_id, "TR-QUANTITY-SKU", "非盘号配件", false)
        .await
        .unwrap();

    let mut source_balance = InventoryBalance::empty(BalanceKey {
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        warehouse_id: from_warehouse.id,
        location_id: None,
        sku_id: sku.id,
        reel_id: None,
        lot_code: Some(LOT_CODE.into()),
        quality_status: QualityStatus::Released.as_code().into(),
    });
    source_balance.apply(Decimal::from(10)).unwrap();
    let mut tx = db.begin().await.unwrap();
    tx.insert_warehouse(&to_warehouse).await.unwrap();
    tx.save_balance(&source_balance).await.unwrap();
    tx.commit().await.unwrap();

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
    let warehouse_user = identity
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
    identity
        .create_user(
            company.tenant_id,
            NewUser {
                login_name: "manager".into(),
                display_name: "经理".into(),
                password: Some(PASSWORD.into()),
            },
            &["manager"],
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
        sql_pool,
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        warehouse_user_id: warehouse_user.id,
        warehouse_token: String::new(),
        manager_token: String::new(),
        sku_id: sku.id,
        from_warehouse_id: from_warehouse.id,
        to_warehouse_id: to_warehouse.id,
        _db_dir: db_dir,
        _attachment_dir: attachment_dir,
    };
    let warehouse_token = login(&server, "warehouse").await;
    let manager_token = login(&server, "manager").await;
    TestServer {
        warehouse_token,
        manager_token,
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

fn transfer_body(server: &TestServer, quantity: &str) -> Value {
    json!({
        "from_warehouse_id": server.from_warehouse_id,
        "to_warehouse_id": server.to_warehouse_id,
        "note": "非盘号数量调拨测试",
        "lines": [{
            "line_no": 1,
            "sku_id": server.sku_id,
            "reel_id": null,
            "lot_code": LOT_CODE,
            "quality_status": "released",
            "quantity": quantity,
            "unit_cost_value": "12.5"
        }]
    })
}

fn parse_transfer(body: &Value) -> TransferOrder {
    TransferOrder {
        id: Uuid::parse_str(body["order"]["id"].as_str().unwrap()).unwrap(),
        line_id: Uuid::parse_str(body["lines"][0]["id"].as_str().unwrap()).unwrap(),
        version: body["order"]["version"].as_i64().unwrap(),
    }
}

fn decimal_text(value: &Value) -> String {
    value
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| value.to_string())
}

async fn create_transfer(server: &TestServer, quantity: &str, key: &str) -> Response {
    request(
        server,
        "POST",
        "/api/v1/transfers",
        Some(&server.warehouse_token),
        &[("Idempotency-Key", key)],
        Some(transfer_body(server, quantity)),
    )
    .await
}

async fn transfer_action(
    server: &TestServer,
    order_id: Uuid,
    endpoint: &str,
    expected_version: i64,
    key: &str,
) -> Response {
    request(
        server,
        "POST",
        &format!("/api/v1/transfers/{order_id}/{endpoint}"),
        Some(&server.warehouse_token),
        &[("Idempotency-Key", key)],
        Some(json!({ "expected_version": expected_version })),
    )
    .await
}

async fn receive_line(
    server: &TestServer,
    order: &TransferOrder,
    received_qty: &str,
    expected_version: i64,
    key: &str,
) -> Response {
    request(
        server,
        "POST",
        &format!(
            "/api/v1/transfers/{}/lines/{}/receive",
            order.id, order.line_id
        ),
        Some(&server.warehouse_token),
        &[("Idempotency-Key", key)],
        Some(json!({
            "received_qty": received_qty,
            "expected_version": expected_version
        })),
    )
    .await
}

async fn quantity_balance(server: &TestServer, warehouse_id: Option<Uuid>) -> InventoryBalance {
    let key = if let Some(warehouse_id) = warehouse_id {
        BalanceKey {
            tenant_id: server.tenant_id,
            organization_id: server.organization_id,
            warehouse_id,
            location_id: None,
            sku_id: server.sku_id,
            reel_id: None,
            lot_code: Some(LOT_CODE.into()),
            quality_status: QualityStatus::Released.as_code().into(),
        }
    } else {
        BalanceKey::in_transit(
            server.tenant_id,
            server.organization_id,
            server.sku_id,
            None,
            Some(LOT_CODE.into()),
            QualityStatus::Released.as_code().into(),
        )
    };
    server.db.get_balance(&key).await.unwrap().unwrap()
}

#[tokio::test]
async fn quantity_transfer_lifecycle_permissions_and_idempotency() {
    let server = spawn_server().await;
    let create_body = transfer_body(&server, "8");

    assert_eq!(
        request(&server, "GET", "/api/v1/transfers", None, &[], None)
            .await
            .status,
        401
    );
    assert_eq!(
        request(
            &server,
            "GET",
            "/api/v1/transfers",
            Some(&server.manager_token),
            &[],
            None
        )
        .await
        .status,
        403
    );

    let mut write_cases = vec![("/api/v1/transfers".to_string(), create_body.clone())];
    for endpoint in ["submit", "approve", "ship", "in-transit", "cancel"] {
        write_cases.push((
            format!("/api/v1/transfers/{{id}}/{endpoint}"),
            json!({ "expected_version": 1 }),
        ));
    }
    write_cases.push((
        "/api/v1/transfers/{id}/lines/{line_id}/receive".into(),
        json!({ "received_qty": "1", "expected_version": 1 }),
    ));
    write_cases.push((
        "/api/v1/transfers/{id}/close-with-difference".into(),
        json!({ "reason": "无权限关闭", "expected_version": 1 }),
    ));

    // 经理具有 inventory.view/inventory.adjust，但没有 inventory.receive。
    // 建单后所有处理函数都必须拒绝该账号，且所有写请求都必须要求幂等键。
    let created = create_transfer(&server, "8", "quantity-create").await;
    assert_eq!(created.status, 200, "{created:?}");
    let order = parse_transfer(&created.body);
    assert_eq!(created.body["order"]["status"], "draft");
    assert_eq!(order.version, 1);
    assert_eq!(
        created.body["order"]["from_warehouse_id"],
        json!(server.from_warehouse_id)
    );
    assert_eq!(
        created.body["order"]["to_warehouse_id"],
        json!(server.to_warehouse_id)
    );
    assert_eq!(created.body["lines"][0]["line_no"], 1);
    assert_eq!(created.body["lines"][0]["sku_id"], json!(server.sku_id));
    assert!(created.body["lines"][0]["reel_id"].is_null());
    assert_eq!(created.body["lines"][0]["lot_code"], json!(LOT_CODE));
    assert_eq!(created.body["lines"][0]["quality_status"], "released");
    assert_eq!(decimal_text(&created.body["lines"][0]["planned_qty"]), "8");
    // 仓管员默认没有库存成本字段权限；调拨仍需提交成本快照，但响应必须脱敏。
    assert!(created.body["lines"][0]["unit_cost_value"].is_null());
    assert_eq!(decimal_text(&created.body["remaining_in_transit"]), "0");

    let create_replay = create_transfer(&server, "8", "quantity-create").await;
    assert_eq!(create_replay.status, 200, "{create_replay:?}");
    assert_eq!(create_replay.body, created.body);

    let listed = request(
        &server,
        "GET",
        "/api/v1/transfers",
        Some(&server.warehouse_token),
        &[],
        None,
    )
    .await;
    assert_eq!(listed.status, 200, "{listed:?}");
    assert_eq!(listed.body.as_array().unwrap().len(), 1);
    assert_eq!(listed.body[0], created.body);

    let detail_path = format!("/api/v1/transfers/{}", order.id);
    let detail = request(
        &server,
        "GET",
        &detail_path,
        Some(&server.warehouse_token),
        &[],
        None,
    )
    .await;
    assert_eq!(detail.status, 200, "{detail:?}");
    assert_eq!(detail.body, created.body);
    assert_eq!(
        request(
            &server,
            "GET",
            &detail_path,
            Some(&server.manager_token),
            &[],
            None
        )
        .await
        .status,
        403
    );

    for (index, (path_template, body)) in write_cases.iter().enumerate() {
        let path = path_template
            .replace("{id}", &order.id.to_string())
            .replace("{line_id}", &order.line_id.to_string());
        let denied = request(
            &server,
            "POST",
            &path,
            Some(&server.manager_token),
            &[("Idempotency-Key", &format!("denied-{index}"))],
            Some(body.clone()),
        )
        .await;
        assert_eq!(denied.status, 403, "{path}: {denied:?}");

        let missing_key = request(
            &server,
            "POST",
            &path,
            Some(&server.warehouse_token),
            &[],
            Some(body.clone()),
        )
        .await;
        assert_eq!(missing_key.status, 400, "{path}: {missing_key:?}");
    }

    let submitted = transfer_action(&server, order.id, "submit", 1, "quantity-submit").await;
    assert_eq!(submitted.status, 200, "{submitted:?}");
    assert_eq!(submitted.body["order"]["status"], "submitted");
    assert_eq!(submitted.body["order"]["version"], 2);

    let approved = transfer_action(&server, order.id, "approve", 2, "quantity-approve").await;
    assert_eq!(approved.status, 200, "{approved:?}");
    assert_eq!(approved.body["order"]["status"], "approved");
    assert_eq!(approved.body["order"]["version"], 3);

    // 幂等重放必须早于状态和版本校验，返回首次提交结果且不改变当前审批状态。
    let submit_replay = transfer_action(&server, order.id, "submit", 1, "quantity-submit").await;
    assert_eq!(submit_replay.status, 200, "{submit_replay:?}");
    assert_eq!(submit_replay.body, submitted.body);
    let after_replay = request(
        &server,
        "GET",
        &detail_path,
        Some(&server.warehouse_token),
        &[],
        None,
    )
    .await;
    assert_eq!(after_replay.body, approved.body);

    let shipped = transfer_action(&server, order.id, "ship", 3, "quantity-ship").await;
    assert_eq!(shipped.status, 200, "{shipped:?}");
    assert_eq!(shipped.body["order"]["status"], "shipped");
    assert_eq!(shipped.body["order"]["version"], 4);
    assert_eq!(decimal_text(&shipped.body["lines"][0]["shipped_qty"]), "8");
    assert!(shipped.body["lines"][0]["shipped_cost_value"].is_null());
    assert_eq!(decimal_text(&shipped.body["remaining_in_transit"]), "8");
    assert_eq!(
        quantity_balance(&server, Some(server.from_warehouse_id))
            .await
            .on_hand,
        Decimal::from(2)
    );
    assert_eq!(
        quantity_balance(&server, None).await.on_hand,
        Decimal::from(8)
    );

    let in_transit =
        transfer_action(&server, order.id, "in-transit", 4, "quantity-in-transit").await;
    assert_eq!(in_transit.status, 200, "{in_transit:?}");
    assert_eq!(in_transit.body["order"]["status"], "in_transit");
    assert_eq!(in_transit.body["order"]["version"], 5);

    let received = receive_line(&server, &order, "3", 5, "quantity-receive").await;
    assert_eq!(received.status, 200, "{received:?}");
    assert_eq!(received.body["order"]["status"], "partially_received");
    assert_eq!(received.body["order"]["version"], 6);
    assert_eq!(
        decimal_text(&received.body["lines"][0]["received_qty"]),
        "3"
    );
    assert!(received.body["lines"][0]["received_cost_value"].is_null());
    assert_eq!(decimal_text(&received.body["remaining_in_transit"]), "5");
    assert_eq!(
        quantity_balance(&server, Some(server.to_warehouse_id))
            .await
            .on_hand,
        Decimal::from(3)
    );
    assert_eq!(
        quantity_balance(&server, None).await.on_hand,
        Decimal::from(5)
    );

    let receive_replay = receive_line(&server, &order, "3", 5, "quantity-receive").await;
    assert_eq!(receive_replay.status, 200, "{receive_replay:?}");
    assert_eq!(receive_replay.body, received.body);
    assert_eq!(
        quantity_balance(&server, Some(server.to_warehouse_id))
            .await
            .on_hand,
        Decimal::from(3)
    );
    assert_eq!(
        quantity_balance(&server, None).await.on_hand,
        Decimal::from(5)
    );

    let close_path = format!("/api/v1/transfers/{}/close-with-difference", order.id);
    let close_body = json!({
        "reason": "运输短缺，经仓管确认按差异关闭",
        "expected_version": 6
    });
    let closed = request(
        &server,
        "POST",
        &close_path,
        Some(&server.warehouse_token),
        &[("Idempotency-Key", "quantity-close")],
        Some(close_body.clone()),
    )
    .await;
    assert_eq!(closed.status, 200, "{closed:?}");
    assert_eq!(closed.body["order"]["status"], "closed");
    assert_eq!(closed.body["order"]["version"], 7);
    assert_eq!(
        closed.body["order"]["difference_reason"],
        json!("运输短缺，经仓管确认按差异关闭")
    );
    assert_eq!(
        closed.body["order"]["difference_approved_by"],
        json!(server.warehouse_user_id)
    );
    assert!(closed.body["order"]["closed_at"].is_string());
    assert_eq!(
        decimal_text(&closed.body["lines"][0]["difference_qty"]),
        "5"
    );
    assert!(closed.body["lines"][0]["difference_cost_value"].is_null());
    assert_eq!(decimal_text(&closed.body["remaining_in_transit"]), "0");
    assert_eq!(
        quantity_balance(&server, Some(server.from_warehouse_id))
            .await
            .on_hand,
        Decimal::from(2)
    );
    assert_eq!(
        quantity_balance(&server, Some(server.to_warehouse_id))
            .await
            .on_hand,
        Decimal::from(3)
    );
    assert_eq!(quantity_balance(&server, None).await.on_hand, Decimal::ZERO);

    let final_detail = request(
        &server,
        "GET",
        &detail_path,
        Some(&server.warehouse_token),
        &[],
        None,
    )
    .await;
    assert_eq!(final_detail.status, 200, "{final_detail:?}");
    assert_eq!(final_detail.body, closed.body);

    let cancelled = create_transfer(&server, "1", "quantity-cancel-create").await;
    assert_eq!(cancelled.status, 200, "{cancelled:?}");
    let cancelled_order = parse_transfer(&cancelled.body);
    let cancel = transfer_action(
        &server,
        cancelled_order.id,
        "cancel",
        1,
        "quantity-cancel-action",
    )
    .await;
    assert_eq!(cancel.status, 200, "{cancel:?}");
    assert_eq!(cancel.body["order"]["status"], "cancelled");
    assert_eq!(cancel.body["order"]["version"], 2);
    assert!(cancel.body["order"]["cancelled_at"].is_string());
    let cancel_replay = transfer_action(
        &server,
        cancelled_order.id,
        "cancel",
        1,
        "quantity-cancel-action",
    )
    .await;
    assert_eq!(cancel_replay.status, 200, "{cancel_replay:?}");
    assert_eq!(cancel_replay.body, cancel.body);
}

#[tokio::test]
async fn transfer_orders_are_isolated_by_organization() {
    let server = spawn_server().await;
    let foreign_organization_id = new_id();
    sqlx::query("INSERT INTO organizations (id, tenant_id, name) VALUES (?, ?, ?)")
        .bind(foreign_organization_id)
        .bind(server.tenant_id)
        .bind("其他组织")
        .execute(&server.sql_pool)
        .await
        .unwrap();
    let foreign_from = Warehouse {
        id: new_id(),
        tenant_id: server.tenant_id,
        organization_id: foreign_organization_id,
        code: "WH-FOREIGN-01".into(),
        name: "其他组织来源仓".into(),
    };
    let foreign_to = Warehouse {
        id: new_id(),
        tenant_id: server.tenant_id,
        organization_id: foreign_organization_id,
        code: "WH-FOREIGN-02".into(),
        name: "其他组织目的仓".into(),
    };
    let mut tx = server.db.begin().await.unwrap();
    tx.insert_warehouse(&foreign_from).await.unwrap();
    tx.insert_warehouse(&foreign_to).await.unwrap();
    tx.commit().await.unwrap();

    let inventory = InventoryService::new(server.db.clone());
    let foreign_order = inventory
        .create_transfer_order(CreateTransferOrderCommand {
            tenant_id: server.tenant_id,
            organization_id: foreign_organization_id,
            from_warehouse_id: foreign_from.id,
            to_warehouse_id: foreign_to.id,
            note: Some("跨组织隔离夹具".into()),
            lines: vec![NewTransferOrderLine {
                line_no: 1,
                sku_id: server.sku_id,
                reel_id: None,
                lot_code: Some(LOT_CODE.into()),
                quality_status: QualityStatus::Released,
                quantity: Decimal::from(1),
                unit_cost_value: Decimal::from(10),
            }],
            idempotency_key: "foreign-transfer-fixture".into(),
            actor_user_id: Some(server.warehouse_user_id),
        })
        .await
        .unwrap();
    assert_eq!(
        inventory
            .get_transfer_order(
                server.tenant_id,
                foreign_organization_id,
                foreign_order.order.id,
            )
            .await
            .unwrap()
            .order
            .id,
        foreign_order.order.id
    );

    let listed = request(
        &server,
        "GET",
        "/api/v1/transfers",
        Some(&server.warehouse_token),
        &[],
        None,
    )
    .await;
    assert_eq!(listed.status, 200, "{listed:?}");
    assert!(listed.body.as_array().unwrap().is_empty());

    let foreign_path = format!("/api/v1/transfers/{}", foreign_order.order.id);
    let foreign_detail = request(
        &server,
        "GET",
        &foreign_path,
        Some(&server.warehouse_token),
        &[],
        None,
    )
    .await;
    assert_eq!(foreign_detail.status, 404, "{foreign_detail:?}");

    let foreign_action = request(
        &server,
        "POST",
        &format!("{foreign_path}/submit"),
        Some(&server.warehouse_token),
        &[("Idempotency-Key", "foreign-transfer-submit")],
        Some(json!({ "expected_version": 1 })),
    )
    .await;
    assert_eq!(foreign_action.status, 404, "{foreign_action:?}");

    // 建单时引用其他组织仓库由路由层拒绝，并与不存在的仓库同样返回 404，避免泄露跨组织对象。
    let mut cross_org_create = transfer_body(&server, "1");
    cross_org_create["from_warehouse_id"] = json!(foreign_from.id);
    let rejected_create = request(
        &server,
        "POST",
        "/api/v1/transfers",
        Some(&server.warehouse_token),
        &[("Idempotency-Key", "cross-org-create")],
        Some(cross_org_create),
    )
    .await;
    assert_eq!(rejected_create.status, 404, "{rejected_create:?}");

    let listed_after = request(
        &server,
        "GET",
        "/api/v1/transfers",
        Some(&server.warehouse_token),
        &[],
        None,
    )
    .await;
    assert_eq!(listed_after.status, 200, "{listed_after:?}");
    assert!(listed_after.body.as_array().unwrap().is_empty());
}
