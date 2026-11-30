//! #56 真实 Axum + TCP + SQLite 回归：货架、库位、接收入库与同仓移库。

use cablepilot_core::ai::AiToolRegistry;
use cablepilot_core::domain::identity::{permission, AuthContext, AuthorizationPolicy, NewUser};
use cablepilot_core::domain::ids::new_id;
use cablepilot_core::domain::inventory::{BalanceKey, MovementKind};
use cablepilot_core::domain::location::{WarehouseLocation, WarehouseRack, WarehouseZoneType};
use cablepilot_core::domain::master::Warehouse;
use cablepilot_core::domain::reel::QualityStatus;
use cablepilot_core::export::ExportService;
use cablepilot_core::repository::Database as _;
use cablepilot_core::services::inventory::{InventoryService, ReceiveReelCommand};
use cablepilot_core::services::location::{
    CreateReelLocationMoveCommand, CreateWarehouseLocationCommand, CreateWarehouseRackCommand,
    CreateWarehouseZoneCommand,
};
use cablepilot_core::services::{
    AttachmentService, FinanceService, FulfillmentService, IdentityService, PartnerService,
    PurchaseService, QualityService, SalesService, SetupService,
};
use cablepilot_server::routes::router_with_database;
use cablepilot_server::state::AppState;
use cablepilot_storage::{FileSystemAttachmentStore, SqliteDatabase};
use rust_decimal::Decimal;
use serde_json::{json, Value};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use std::net::SocketAddr;
use std::sync::Arc;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use uuid::Uuid;

const PASSWORD: &str = "location-http-password";

struct Server {
    addr: SocketAddr,
    db: Arc<SqliteDatabase>,
    tenant_id: Uuid,
    organization_id: Uuid,
    warehouse_id: Uuid,
    sku_id: Uuid,
    warehouse_token: String,
    viewer_token: String,
    denied_token: String,
    other_warehouse_id: Uuid,
    other_from_id: Uuid,
    other_to_id: Uuid,
    foreign_warehouse_id: Uuid,
    foreign_from_id: Uuid,
    foreign_move_id: Uuid,
    _workdir: TempDir,
}

#[derive(Debug)]
struct Response {
    status: u16,
    body: Value,
}

struct LocationFixture {
    zone_id: Uuid,
    zone_version: i64,
    rack_id: Uuid,
    parent_id: Uuid,
    destination_id: Uuid,
    reel_id: Uuid,
    reel_version: i64,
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
    let header_end = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("HTTP headers");
    let status = std::str::from_utf8(&raw[..header_end])
        .unwrap()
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

fn id(value: &Value) -> Uuid {
    Uuid::parse_str(value.as_str().unwrap()).unwrap()
}

async fn create_zone(
    db: &Arc<SqliteDatabase>,
    tenant_id: Uuid,
    organization_id: Uuid,
    warehouse_id: Uuid,
    actor_id: Uuid,
    code: &str,
) -> cablepilot_core::domain::location::WarehouseZone {
    InventoryService::new(db.clone())
        .create_warehouse_zone(CreateWarehouseZoneCommand {
            tenant_id,
            organization_id,
            warehouse_id,
            code: code.into(),
            name: format!("{code} 区域"),
            zone_type: WarehouseZoneType::Normal,
            idempotency_key: format!("fixture-zone-{code}"),
            actor_user_id: Some(actor_id),
        })
        .await
        .unwrap()
}

async fn create_rack(
    db: &Arc<SqliteDatabase>,
    tenant_id: Uuid,
    organization_id: Uuid,
    warehouse_id: Uuid,
    zone_id: Uuid,
    actor_id: Uuid,
    code: &str,
) -> WarehouseRack {
    InventoryService::new(db.clone())
        .create_warehouse_rack(CreateWarehouseRackCommand {
            tenant_id,
            organization_id,
            warehouse_id,
            zone_id,
            code: code.into(),
            name: format!("{code} 货架"),
            idempotency_key: format!("fixture-rack-{code}"),
            actor_user_id: Some(actor_id),
        })
        .await
        .unwrap()
}

async fn create_location(
    db: &Arc<SqliteDatabase>,
    tenant_id: Uuid,
    organization_id: Uuid,
    warehouse_id: Uuid,
    rack_id: Uuid,
    actor_id: Uuid,
    code: &str,
) -> WarehouseLocation {
    InventoryService::new(db.clone())
        .create_warehouse_location(CreateWarehouseLocationCommand {
            tenant_id,
            organization_id,
            warehouse_id,
            rack_id,
            parent_id: None,
            code: code.into(),
            name: format!("{code} 库位"),
            location_type: "bin".into(),
            picking_sequence: 10,
            is_active: true,
            idempotency_key: format!("fixture-location-{code}"),
            actor_user_id: Some(actor_id),
        })
        .await
        .unwrap()
}

async fn spawn_server() -> Server {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::ERROR)
        .try_init();
    let workdir = tempfile::tempdir().unwrap();
    let db_path = workdir.path().join("locations.sqlite3");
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
    let inventory = InventoryService::new(db.clone());
    let company = setup.create_company("库位 HTTP 测试公司").await.unwrap();
    let warehouse = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
    let sku = setup
        .create_sku(
            company.tenant_id,
            "LOCATION-HTTP-SKU",
            "库位 HTTP 电缆",
            true,
        )
        .await
        .unwrap();
    let other_warehouse = Warehouse {
        id: new_id(),
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        code: "WH-LOCATION-02".into(),
        name: "同组织第二仓".into(),
    };
    let foreign_organization_id = new_id();
    sqlx::query("INSERT INTO organizations (id, tenant_id, name) VALUES (?, ?, ?)")
        .bind(foreign_organization_id)
        .bind(company.tenant_id)
        .bind("同租户其他组织")
        .execute(&pool)
        .await
        .unwrap();
    let foreign_warehouse = Warehouse {
        id: new_id(),
        tenant_id: company.tenant_id,
        organization_id: foreign_organization_id,
        code: "WH-LOCATION-FOREIGN".into(),
        name: "其他组织仓".into(),
    };
    let mut tx = db.begin().await.unwrap();
    tx.insert_warehouse(&other_warehouse).await.unwrap();
    tx.insert_warehouse(&foreign_warehouse).await.unwrap();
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
                login_name: "location-admin".into(),
                display_name: "管理员".into(),
                password: Some(PASSWORD.into()),
            },
            &["admin"],
        )
        .await
        .unwrap();
    identity
        .create_user(
            company.tenant_id,
            NewUser {
                login_name: "location-warehouse".into(),
                display_name: "仓管".into(),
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
                login_name: "location-viewer".into(),
                display_name: "只读财务".into(),
                password: Some(PASSWORD.into()),
            },
            &["finance"],
        )
        .await
        .unwrap();
    let denied_user = identity
        .create_user(
            company.tenant_id,
            NewUser {
                login_name: "location-denied".into(),
                display_name: "拒权仓管".into(),
                password: Some(PASSWORD.into()),
            },
            &["warehouse"],
        )
        .await
        .unwrap();
    for resource in ["warehouse", "reel"] {
        sqlx::query(
            "INSERT INTO authorization_scopes \
             (tenant_id, subject_type, subject_id, resource_code, scope_type, scope_key, effect) \
             VALUES (?, 'user', ?, ?, 'warehouse', ?, 'deny')",
        )
        .bind(company.tenant_id)
        .bind(denied_user.id)
        .bind(resource)
        .bind(warehouse.id.to_string())
        .execute(&pool)
        .await
        .unwrap();
    }

    let other_zone = create_zone(
        &db,
        company.tenant_id,
        company.organization_id,
        other_warehouse.id,
        admin.id,
        "OTHER-ZONE",
    )
    .await;
    let foreign_zone = create_zone(
        &db,
        company.tenant_id,
        foreign_organization_id,
        foreign_warehouse.id,
        admin.id,
        "FOREIGN-ZONE",
    )
    .await;
    let other_rack = create_rack(
        &db,
        company.tenant_id,
        company.organization_id,
        other_warehouse.id,
        other_zone.id,
        admin.id,
        "OTHER",
    )
    .await;
    let other_from = create_location(
        &db,
        company.tenant_id,
        company.organization_id,
        other_warehouse.id,
        other_rack.id,
        admin.id,
        "OTHER-01",
    )
    .await;
    let other_to = create_location(
        &db,
        company.tenant_id,
        company.organization_id,
        other_warehouse.id,
        other_rack.id,
        admin.id,
        "OTHER-02",
    )
    .await;
    let foreign_rack = create_rack(
        &db,
        company.tenant_id,
        foreign_organization_id,
        foreign_warehouse.id,
        foreign_zone.id,
        admin.id,
        "FOREIGN",
    )
    .await;
    let foreign_from = create_location(
        &db,
        company.tenant_id,
        foreign_organization_id,
        foreign_warehouse.id,
        foreign_rack.id,
        admin.id,
        "FOREIGN-01",
    )
    .await;
    let foreign_to = create_location(
        &db,
        company.tenant_id,
        foreign_organization_id,
        foreign_warehouse.id,
        foreign_rack.id,
        admin.id,
        "FOREIGN-02",
    )
    .await;
    let foreign_receive = inventory
        .receive_reel(ReceiveReelCommand {
            tenant_id: company.tenant_id,
            organization_id: foreign_organization_id,
            warehouse_id: foreign_warehouse.id,
            location_id: Some(foreign_from.id),
            sku_id: sku.id,
            reel_code: "R-FOREIGN-LOCATION".into(),
            lot_code: None,
            length_m: Decimal::from(50),
            cost_value: Decimal::from(500),
            quality_status: QualityStatus::Released,
            receipt_id: new_id(),
            line_no: 1,
            idempotency_key: "foreign-location-receive".into(),
            actor_user_id: Some(admin.id),
        })
        .await
        .unwrap();
    let foreign_move = inventory
        .create_reel_location_move(CreateReelLocationMoveCommand {
            tenant_id: company.tenant_id,
            organization_id: foreign_organization_id,
            warehouse_id: foreign_warehouse.id,
            document_no: "LM-FOREIGN".into(),
            reel_id: foreign_receive.reel.id,
            from_location_id: foreign_from.id,
            to_location_id: foreign_to.id,
            reason: "跨组织隔离夹具".into(),
            created_by: admin.id,
            idempotency_key: "foreign-location-move".into(),
        })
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
        inventory: inventory.clone(),
        fulfillment: FulfillmentService::new(db.clone(), inventory.clone()),
        shipments: cablepilot_core::services::ShipmentService::new(db.clone()),
        partners: PartnerService::new(db.clone()),
        purchase: PurchaseService::new(db.clone(), inventory.clone()),
        sales: SalesService::new(db.clone(), inventory.clone()),
        finance: FinanceService::new(db.clone()),
        quality: QualityService::new(db.clone()),
        attachments: AttachmentService::new(db.clone(), attachment_objects),
        upload_slots: Arc::new(tokio::sync::Semaphore::new(2)),
        ai_tools: AiToolRegistry::new(db.clone()),
        export: ExportService::new(db.clone()),
        export_dir: workdir.path().to_string_lossy().into_owned(),
        identity,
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
    let router_db = db.clone();
    tokio::spawn(async move {
        axum::serve(listener, router_with_database(state, router_db))
            .await
            .unwrap()
    });
    let mut server = Server {
        addr,
        db,
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        warehouse_id: warehouse.id,
        sku_id: sku.id,
        warehouse_token: String::new(),
        viewer_token: String::new(),
        denied_token: String::new(),
        other_warehouse_id: other_warehouse.id,
        other_from_id: other_from.id,
        other_to_id: other_to.id,
        foreign_warehouse_id: foreign_warehouse.id,
        foreign_from_id: foreign_from.id,
        foreign_move_id: foreign_move.id,
        _workdir: workdir,
    };
    server.warehouse_token = login(&server, "location-warehouse").await;
    server.viewer_token = login(&server, "location-viewer").await;
    server.denied_token = login(&server, "location-denied").await;
    server
}

async fn create_fixture(server: &Server) -> LocationFixture {
    let zones_path = format!("/api/v1/warehouses/{}/zones", server.warehouse_id);
    let zone_body = json!({
        "code": "ZONE-A",
        "name": "正常存储区",
        "zone_type": "normal"
    });
    let zone = request(
        server,
        "POST",
        &zones_path,
        Some(&server.warehouse_token),
        Some("zone-create"),
        Some(zone_body.clone()),
    )
    .await;
    assert_eq!(zone.status, 200, "{zone:?}");
    assert_eq!(zone.body["zone_type"], "normal");
    assert_eq!(zone.body["version"], 1);
    let zone_replay = request(
        server,
        "POST",
        &zones_path,
        Some(&server.warehouse_token),
        Some("zone-create"),
        Some(zone_body),
    )
    .await;
    assert_eq!(zone_replay.status, 200, "{zone_replay:?}");
    assert_eq!(zone_replay.body, zone.body);
    let zone_id = id(&zone.body["id"]);
    let zone_version = zone.body["version"].as_i64().unwrap();

    let rack_path = format!("/api/v1/warehouses/{}/racks", server.warehouse_id);
    let rack_body = json!({ "zone_id": zone_id, "code": "A", "name": "A 区货架" });
    let rack = request(
        server,
        "POST",
        &rack_path,
        Some(&server.warehouse_token),
        Some("rack-create"),
        Some(rack_body.clone()),
    )
    .await;
    assert_eq!(rack.status, 200, "{rack:?}");
    assert_eq!(rack.body["code"], "A");
    assert_eq!(rack.body["is_active"], true);
    let rack_replay = request(
        server,
        "POST",
        &rack_path,
        Some(&server.warehouse_token),
        Some("rack-create"),
        Some(rack_body),
    )
    .await;
    assert_eq!(rack_replay.status, 200, "{rack_replay:?}");
    assert_eq!(rack_replay.body, rack.body);
    let rack_id = id(&rack.body["id"]);

    let locations_path = format!("/api/v1/warehouses/{}/locations", server.warehouse_id);
    let parent_body = json!({
        "rack_id": rack_id,
        "parent_id": null,
        "code": "A-01",
        "name": "来源库位",
        "location_type": "storage",
        "picking_sequence": 20,
        "is_active": true
    });
    let parent = request(
        server,
        "POST",
        &locations_path,
        Some(&server.warehouse_token),
        Some("location-parent"),
        Some(parent_body),
    )
    .await;
    assert_eq!(parent.status, 200, "{parent:?}");
    let parent_id = id(&parent.body["id"]);
    assert_eq!(parent.body["picking_sequence"], 20);
    assert_eq!(parent.body["parent_id"], Value::Null);

    let child = request(
        server,
        "POST",
        &locations_path,
        Some(&server.warehouse_token),
        Some("location-child"),
        Some(json!({
            "rack_id": rack_id,
            "parent_id": parent_id,
            "code": "A-01-01",
            "name": "停用子库位",
            "location_type": "bin",
            "picking_sequence": 10,
            "is_active": false
        })),
    )
    .await;
    assert_eq!(child.status, 200, "{child:?}");
    let child_id = id(&child.body["id"]);
    assert_eq!(child.body["parent_id"], json!(parent_id));
    assert_eq!(child.body["is_active"], false);

    let destination = request(
        server,
        "POST",
        &locations_path,
        Some(&server.warehouse_token),
        Some("location-destination"),
        Some(json!({
            "rack_id": rack_id,
            "code": "A-02",
            "name": "目的库位",
            "picking_sequence": 30
        })),
    )
    .await;
    assert_eq!(destination.status, 200, "{destination:?}");
    assert_eq!(destination.body["location_type"], "storage");
    assert_eq!(destination.body["is_active"], true);
    let destination_id = id(&destination.body["id"]);

    let listed = request(
        server,
        "GET",
        &locations_path,
        Some(&server.warehouse_token),
        None,
        None,
    )
    .await;
    assert_eq!(listed.status, 200, "{listed:?}");
    let listed = listed.body.as_array().unwrap();
    assert_eq!(listed.len(), 3);
    assert_eq!(id(&listed[0]["id"]), child_id);

    let receive_body = json!({
        "warehouse_id": server.warehouse_id,
        "location_id": parent_id,
        "sku_id": server.sku_id,
        "reel_code": "R-LOCATION-HTTP",
        "lot_code": null,
        "length_m": "100",
        "cost_value": "1234.56",
        "quality_status": "released",
        "receipt_id": new_id()
    });
    let received = request(
        server,
        "POST",
        "/api/v1/reels/receive",
        Some(&server.warehouse_token),
        Some("receive-with-location"),
        Some(receive_body),
    )
    .await;
    assert_eq!(received.status, 200, "{received:?}");
    assert_eq!(received.body["reel"]["location_id"], json!(parent_id));
    assert!(received.body["reel"]["remaining_cost_value"].is_null());
    let reel = server
        .db
        .get_reel(server.tenant_id, id(&received.body["reel"]["id"]))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reel.location_id, Some(parent_id));
    assert_eq!(reel.remaining_cost_value.value(), Decimal::new(123456, 2));

    LocationFixture {
        zone_id,
        zone_version,
        rack_id,
        parent_id,
        destination_id,
        reel_id: reel.id,
        reel_version: reel.version,
    }
}

fn move_body(
    server: &Server,
    fixture: &LocationFixture,
    document_no: &str,
    from_location_id: Uuid,
    to_location_id: Uuid,
) -> Value {
    json!({
        "warehouse_id": server.warehouse_id,
        "document_no": document_no,
        "reel_id": fixture.reel_id,
        "from_location_id": from_location_id,
        "to_location_id": to_location_id,
        "reason": "整理库位"
    })
}

fn balance_key(server: &Server, reel_id: Uuid, location_id: Uuid) -> BalanceKey {
    BalanceKey {
        tenant_id: server.tenant_id,
        organization_id: server.organization_id,
        warehouse_id: server.warehouse_id,
        location_id: Some(location_id),
        sku_id: server.sku_id,
        reel_id: Some(reel_id),
        lot_code: None,
        quality_status: QualityStatus::Released.as_code().into(),
    }
}

#[tokio::test]
async fn warehouse_zone_http_contract_enforces_rbac_idempotency_cas_and_audit() {
    let server = spawn_server().await;
    let zones_path = format!("/api/v1/warehouses/{}/zones", server.warehouse_id);
    let create_body = json!({
        "code": "ZONE-HTTP",
        "name": "待检区",
        "zone_type": "quarantine"
    });
    let created = request(
        &server,
        "POST",
        &zones_path,
        Some(&server.warehouse_token),
        Some("zone-http-create"),
        Some(create_body.clone()),
    )
    .await;
    assert_eq!(created.status, 200, "{created:?}");
    assert_eq!(created.body["code"], "ZONE-HTTP");
    assert_eq!(created.body["zone_type"], "quarantine");
    assert_eq!(created.body["is_active"], true);
    let zone_id = id(&created.body["id"]);

    let replay = request(
        &server,
        "POST",
        &zones_path,
        Some(&server.warehouse_token),
        Some("zone-http-create"),
        Some(create_body.clone()),
    )
    .await;
    assert_eq!(replay.status, 200, "{replay:?}");
    assert_eq!(replay.body, created.body);
    let duplicate = request(
        &server,
        "POST",
        &zones_path,
        Some(&server.warehouse_token),
        Some("zone-http-duplicate"),
        Some(create_body),
    )
    .await;
    assert_eq!(duplicate.status, 409, "{duplicate:?}");

    let listed = request(
        &server,
        "GET",
        &zones_path,
        Some(&server.warehouse_token),
        None,
        None,
    )
    .await;
    assert_eq!(listed.status, 200, "{listed:?}");
    assert_eq!(listed.body.as_array().unwrap().len(), 1);
    assert_eq!(listed.body[0]["id"], json!(zone_id));
    assert!(listed.body[0]["racks"].as_array().unwrap().is_empty());
    assert_eq!(
        request(
            &server,
            "GET",
            &zones_path,
            Some(&server.denied_token),
            None,
            None
        )
        .await
        .status,
        403
    );
    assert_eq!(
        request(
            &server,
            "POST",
            &zones_path,
            Some(&server.viewer_token),
            Some("zone-viewer-denied"),
            Some(json!({ "code": "DENIED", "name": "禁止写入", "zone_type": "normal" }))
        )
        .await
        .status,
        403
    );
    assert_eq!(
        request(
            &server,
            "POST",
            &zones_path,
            Some(&server.warehouse_token),
            None,
            Some(json!({ "code": "NO-KEY", "name": "缺少幂等键", "zone_type": "normal" }))
        )
        .await
        .status,
        400
    );

    let zone_path = format!("{zones_path}/{zone_id}");
    let update_body = json!({
        "name": "质量待检区",
        "zone_type": "quarantine",
        "expected_version": 1
    });
    let updated = request(
        &server,
        "PATCH",
        &zone_path,
        Some(&server.warehouse_token),
        Some("zone-http-update"),
        Some(update_body.clone()),
    )
    .await;
    assert_eq!(updated.status, 200, "{updated:?}");
    assert_eq!(updated.body["name"], "质量待检区");
    assert_eq!(updated.body["version"], 2);
    let stale = request(
        &server,
        "PATCH",
        &zone_path,
        Some(&server.warehouse_token),
        Some("zone-http-stale"),
        Some(update_body),
    )
    .await;
    assert_eq!(stale.status, 409, "{stale:?}");

    let status_path = format!("{zone_path}/status");
    let disabled = request(
        &server,
        "POST",
        &status_path,
        Some(&server.warehouse_token),
        Some("zone-http-disable"),
        Some(json!({ "is_active": false, "expected_version": 2 })),
    )
    .await;
    assert_eq!(disabled.status, 200, "{disabled:?}");
    assert_eq!(disabled.body["is_active"], false);
    assert_eq!(disabled.body["version"], 3);

    let foreign_path = format!(
        "/api/v1/warehouses/{}/zones/{zone_id}",
        server.other_warehouse_id
    );
    assert_eq!(
        request(
            &server,
            "PATCH",
            &foreign_path,
            Some(&server.warehouse_token),
            Some("zone-http-cross-warehouse"),
            Some(json!({ "name": "跨仓", "zone_type": "normal", "expected_version": 3 }))
        )
        .await
        .status,
        404
    );

    let audit = server
        .db
        .list_audit_events(server.tenant_id, "warehouse_zone", zone_id)
        .await
        .unwrap();
    assert_eq!(audit.len(), 3);
    assert_eq!(audit[0].action, "warehouse.zone_created");
    assert_eq!(audit[1].action, "warehouse.zone_updated");
    assert_eq!(audit[2].action, "warehouse.zone_status_changed");
}

#[tokio::test]
async fn rack_location_receive_http_contract_enforces_scope_rbac_and_idempotency() {
    let server = spawn_server().await;
    let fixture = create_fixture(&server).await;
    let rack_path = format!("/api/v1/warehouses/{}/racks", server.warehouse_id);
    let locations_path = format!("/api/v1/warehouses/{}/locations", server.warehouse_id);

    assert_eq!(
        request(&server, "GET", &rack_path, None, None, None)
            .await
            .status,
        401
    );
    assert_eq!(
        request(
            &server,
            "POST",
            &rack_path,
            Some(&server.viewer_token),
            Some("viewer-write-denied"),
            Some(json!({ "zone_id": fixture.zone_id, "code": "DENIED", "name": "无写权限" }))
        )
        .await
        .status,
        403
    );
    assert_eq!(
        request(
            &server,
            "GET",
            &rack_path,
            Some(&server.denied_token),
            None,
            None
        )
        .await
        .status,
        403
    );
    assert_eq!(
        request(
            &server,
            "POST",
            &rack_path,
            Some(&server.warehouse_token),
            None,
            Some(
                json!({ "zone_id": fixture.zone_id, "code": "MISSING-KEY", "name": "缺少幂等键" })
            )
        )
        .await
        .status,
        400
    );
    assert_eq!(
        request(
            &server,
            "POST",
            &locations_path,
            Some(&server.warehouse_token),
            None,
            Some(json!({
                "rack_id": fixture.rack_id,
                "code": "MISSING-KEY",
                "name": "缺少幂等键"
            }))
        )
        .await
        .status,
        400
    );

    let foreign_parent = request(
        &server,
        "POST",
        &locations_path,
        Some(&server.warehouse_token),
        Some("foreign-parent"),
        Some(json!({
            "rack_id": fixture.rack_id,
            "parent_id": server.foreign_from_id,
            "code": "A-FOREIGN-PARENT",
            "name": "跨组织父级"
        })),
    )
    .await;
    assert_eq!(foreign_parent.status, 404, "{foreign_parent:?}");
    let foreign_rack_path = format!("/api/v1/warehouses/{}/racks", server.foreign_warehouse_id);
    let foreign_rack = request(
        &server,
        "POST",
        &foreign_rack_path,
        Some(&server.warehouse_token),
        Some("foreign-rack"),
        Some(json!({ "zone_id": new_id(), "code": "X", "name": "跨组织货架" })),
    )
    .await;
    assert_eq!(foreign_rack.status, 404, "{foreign_rack:?}");

    // 旧调用不传 location_id 时继续兼容，盘号落在未指定库位。
    let legacy_receive = request(
        &server,
        "POST",
        "/api/v1/reels/receive",
        Some(&server.warehouse_token),
        Some("receive-without-location"),
        Some(json!({
            "warehouse_id": server.warehouse_id,
            "sku_id": server.sku_id,
            "reel_code": "R-LEGACY-LOCATION",
            "lot_code": null,
            "length_m": "10",
            "cost_value": "100",
            "quality_status": "released",
            "receipt_id": new_id()
        })),
    )
    .await;
    assert_eq!(legacy_receive.status, 200, "{legacy_receive:?}");
    assert!(legacy_receive.body["reel"]["location_id"].is_null());

    let viewer_racks = request(
        &server,
        "GET",
        &rack_path,
        Some(&server.viewer_token),
        None,
        None,
    )
    .await;
    assert_eq!(viewer_racks.status, 200, "{viewer_racks:?}");
    assert_eq!(viewer_racks.body.as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn reel_location_move_http_lifecycle_conserves_stock_cost_and_rejects_stale_or_cross_warehouse(
) {
    let server = spawn_server().await;
    let fixture = create_fixture(&server).await;
    let move_path = "/api/v1/reel-location-moves".to_string();

    let empty = request(
        &server,
        "GET",
        &move_path,
        Some(&server.warehouse_token),
        None,
        None,
    )
    .await;
    assert_eq!(empty.status, 200, "{empty:?}");
    assert!(empty.body.as_array().unwrap().is_empty());
    assert_eq!(
        request(
            &server,
            "GET",
            &format!("{move_path}/{}", server.foreign_move_id),
            Some(&server.warehouse_token),
            None,
            None
        )
        .await
        .status,
        404
    );

    let create_body = move_body(
        &server,
        &fixture,
        "LM-HTTP-001",
        fixture.parent_id,
        fixture.destination_id,
    );
    let missing_create_key = request(
        &server,
        "POST",
        &move_path,
        Some(&server.warehouse_token),
        None,
        Some(create_body.clone()),
    )
    .await;
    assert_eq!(missing_create_key.status, 400, "{missing_create_key:?}");
    let created = request(
        &server,
        "POST",
        &move_path,
        Some(&server.warehouse_token),
        Some("move-create"),
        Some(create_body.clone()),
    )
    .await;
    assert_eq!(created.status, 200, "{created:?}");
    assert_eq!(created.body["status"], "draft");
    assert_eq!(created.body["version"], 1);
    let move_id = id(&created.body["id"]);
    let detail_path = format!("{move_path}/{move_id}");

    let create_replay = request(
        &server,
        "POST",
        &move_path,
        Some(&server.warehouse_token),
        Some("move-create"),
        Some(create_body.clone()),
    )
    .await;
    assert_eq!(create_replay.status, 200, "{create_replay:?}");
    assert_eq!(create_replay.body, created.body);
    let mut changed_create = create_body.clone();
    changed_create["reason"] = json!("不同请求体");
    assert_eq!(
        request(
            &server,
            "POST",
            &move_path,
            Some(&server.warehouse_token),
            Some("move-create"),
            Some(changed_create)
        )
        .await
        .status,
        409
    );

    let listed = request(
        &server,
        "GET",
        &move_path,
        Some(&server.warehouse_token),
        None,
        None,
    )
    .await;
    assert_eq!(listed.status, 200, "{listed:?}");
    assert_eq!(listed.body.as_array().unwrap().len(), 1);
    assert_eq!(listed.body[0], created.body);
    let detail = request(
        &server,
        "GET",
        &detail_path,
        Some(&server.warehouse_token),
        None,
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
            Some(&server.denied_token),
            None,
            None
        )
        .await
        .status,
        403
    );
    let denied_list = request(
        &server,
        "GET",
        &move_path,
        Some(&server.denied_token),
        None,
        None,
    )
    .await;
    assert_eq!(denied_list.status, 200, "{denied_list:?}");
    assert!(denied_list.body.as_array().unwrap().is_empty());

    let post_path = format!("{move_path}/{move_id}/post");
    assert_eq!(
        request(
            &server,
            "POST",
            &post_path,
            Some(&server.warehouse_token),
            None,
            Some(json!({
                "expected_document_version": 1,
                "expected_reel_version": fixture.reel_version
            }))
        )
        .await
        .status,
        400
    );
    assert_eq!(
        request(
            &server,
            "POST",
            &post_path,
            Some(&server.viewer_token),
            Some("viewer-post-denied"),
            Some(json!({
                "expected_document_version": 1,
                "expected_reel_version": fixture.reel_version
            }))
        )
        .await
        .status,
        403
    );
    assert_eq!(
        request(
            &server,
            "POST",
            &move_path,
            Some(&server.viewer_token),
            Some("viewer-create-denied"),
            Some(create_body.clone())
        )
        .await
        .status,
        403
    );

    let stale_document = request(
        &server,
        "POST",
        &post_path,
        Some(&server.warehouse_token),
        Some("stale-document"),
        Some(json!({
            "expected_document_version": 2,
            "expected_reel_version": fixture.reel_version
        })),
    )
    .await;
    assert_eq!(stale_document.status, 409, "{stale_document:?}");
    let stale_reel = request(
        &server,
        "POST",
        &post_path,
        Some(&server.warehouse_token),
        Some("stale-reel"),
        Some(json!({
            "expected_document_version": 1,
            "expected_reel_version": fixture.reel_version + 1
        })),
    )
    .await;
    assert_eq!(stale_reel.status, 409, "{stale_reel:?}");

    let wrong_source = request(
        &server,
        "POST",
        &move_path,
        Some(&server.warehouse_token),
        Some("wrong-source"),
        Some(move_body(
            &server,
            &fixture,
            "LM-WRONG-SOURCE",
            fixture.destination_id,
            fixture.parent_id,
        )),
    )
    .await;
    assert_eq!(wrong_source.status, 422, "{wrong_source:?}");

    let mut cross_warehouse = move_body(
        &server,
        &fixture,
        "LM-CROSS-WAREHOUSE",
        server.other_from_id,
        server.other_to_id,
    );
    cross_warehouse["warehouse_id"] = json!(server.other_warehouse_id);
    let cross_warehouse = request(
        &server,
        "POST",
        &move_path,
        Some(&server.warehouse_token),
        Some("cross-warehouse"),
        Some(cross_warehouse),
    )
    .await;
    assert_eq!(cross_warehouse.status, 422, "{cross_warehouse:?}");

    let post_body = json!({
        "expected_document_version": 1,
        "expected_reel_version": fixture.reel_version
    });
    let posted = request(
        &server,
        "POST",
        &post_path,
        Some(&server.warehouse_token),
        Some("move-post"),
        Some(post_body.clone()),
    )
    .await;
    assert_eq!(posted.status, 200, "{posted:?}");
    assert_eq!(posted.body["movement"]["status"], "posted");
    assert_eq!(posted.body["movement"]["version"], 2);
    assert_eq!(
        posted.body["reel"]["location_id"],
        json!(fixture.destination_id)
    );
    assert!(posted.body["reel"]["remaining_cost_value"].is_null());
    assert!(posted.body["transfer_out"]["cost_delta"].is_null());
    assert!(posted.body["transfer_in"]["cost_delta"].is_null());

    // 同一幂等键重放早于终态和版本校验；新幂等键重复过账仍返回 409。
    let post_replay = request(
        &server,
        "POST",
        &post_path,
        Some(&server.warehouse_token),
        Some("move-post"),
        Some(post_body.clone()),
    )
    .await;
    assert_eq!(post_replay.status, 200, "{post_replay:?}");
    assert_eq!(post_replay.body, posted.body);
    let duplicate_post = request(
        &server,
        "POST",
        &post_path,
        Some(&server.warehouse_token),
        Some("move-post-new-key"),
        Some(post_body),
    )
    .await;
    assert_eq!(duplicate_post.status, 409, "{duplicate_post:?}");

    // 建单重放也不能因盘号已经到达目的库位而失败。
    let create_after_post = request(
        &server,
        "POST",
        &move_path,
        Some(&server.warehouse_token),
        Some("move-create"),
        Some(create_body),
    )
    .await;
    assert_eq!(create_after_post.status, 200, "{create_after_post:?}");
    assert_eq!(create_after_post.body, created.body);

    let reel_after = server
        .db
        .get_reel(server.tenant_id, fixture.reel_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reel_after.location_id, Some(fixture.destination_id));
    assert_eq!(reel_after.version, fixture.reel_version + 1);
    assert_eq!(reel_after.remaining_length.value(), Decimal::from(100));
    assert_eq!(
        reel_after.remaining_cost_value.value(),
        Decimal::new(123456, 2)
    );

    let source = server
        .db
        .get_balance(&balance_key(&server, fixture.reel_id, fixture.parent_id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(source.on_hand, Decimal::ZERO);
    assert_eq!(source.reserved, Decimal::ZERO);
    assert_eq!(source.blocked, Decimal::ZERO);
    let destination = server
        .db
        .get_balance(&balance_key(
            &server,
            fixture.reel_id,
            fixture.destination_id,
        ))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(destination.on_hand, Decimal::from(100));
    assert_eq!(destination.reserved, source.reserved);
    assert_eq!(destination.blocked, source.blocked);

    let ledger = server
        .db
        .list_ledger_for_reel(server.tenant_id, fixture.reel_id)
        .await
        .unwrap();
    let mut pair: Vec<_> = ledger
        .into_iter()
        .filter(|entry| entry.source.doc_id == move_id)
        .collect();
    pair.sort_by_key(|entry| entry.line_no);
    assert_eq!(pair.len(), 2);
    assert_eq!(pair[0].kind, MovementKind::TransferOut);
    assert_eq!(pair[1].kind, MovementKind::TransferIn);
    assert_eq!(pair[0].correlation_id, pair[1].correlation_id);
    assert_eq!(pair[0].key.location_id, Some(fixture.parent_id));
    assert_eq!(pair[1].key.location_id, Some(fixture.destination_id));
    assert_eq!(pair[0].key.warehouse_id, pair[1].key.warehouse_id);
    assert_eq!(
        pair[0].quantity_delta + pair[1].quantity_delta,
        Decimal::ZERO
    );
    assert_eq!(
        pair[0].cost_delta.value() + pair[1].cost_delta.value(),
        Decimal::ZERO
    );
    assert_eq!(pair[0].blocked_delta + pair[1].blocked_delta, Decimal::ZERO);

    let wrong_source_after_post = request(
        &server,
        "POST",
        &move_path,
        Some(&server.warehouse_token),
        Some("wrong-source-after-post"),
        Some(move_body(
            &server,
            &fixture,
            "LM-WRONG-SOURCE-AFTER",
            fixture.parent_id,
            fixture.destination_id,
        )),
    )
    .await;
    assert_eq!(
        wrong_source_after_post.status, 422,
        "{wrong_source_after_post:?}"
    );

    let final_list = request(
        &server,
        "GET",
        &move_path,
        Some(&server.warehouse_token),
        None,
        None,
    )
    .await;
    assert_eq!(final_list.status, 200, "{final_list:?}");
    assert_eq!(final_list.body.as_array().unwrap().len(), 1);
    assert_eq!(final_list.body[0]["status"], "posted");
    assert_eq!(final_list.body[0]["version"], 2);
}
