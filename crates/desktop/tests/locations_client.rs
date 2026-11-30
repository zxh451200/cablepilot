//! 库位/同仓移库闭环：Solo 直调与 Business HTTP 双路径回归。

use cablepilot_core::ai::AiToolRegistry;
use cablepilot_core::domain::identity::{permission, AuthContext, NewUser};
use cablepilot_core::domain::location::WarehouseZoneType;
use cablepilot_core::domain::master::Sku;
use cablepilot_core::domain::quantity::Money;
use cablepilot_core::domain::reel::QualityStatus;
use cablepilot_core::export::ExportService;
use cablepilot_core::services::inventory::ReceiveReelCommand;
use cablepilot_core::services::{
    AttachmentService, FinanceService, FulfillmentService, IdentityService, InventoryService,
    PartnerService, PurchaseService, QualityService, SalesService, SetupService,
};
use cablepilot_core::AppError;
use cablepilot_desktop::backend::{
    BusinessBackend, CreateReelLocationMoveInput, CreateWarehouseLocationInput,
    CreateWarehouseRackInput, CreateWarehouseZoneInput, PostReelLocationMoveInput, ServerConfig,
    SoloBackend, WorkspaceBackend,
};
use rust_decimal::Decimal;
use std::sync::Arc;

const TOKEN: &str = "test-token-0123456789abcdef0123456789abcdef";

async fn spawn_server(
    permissions: Vec<&'static str>,
) -> (ServerConfig, Arc<cablepilot_storage::SqliteDatabase>) {
    let db = Arc::new(
        cablepilot_storage::SqliteDatabase::open_in_memory()
            .await
            .unwrap(),
    );
    let setup = SetupService::new(db.clone());
    let company = setup.create_company("库位移库测试有限公司").await.unwrap();
    let identity = IdentityService::new(db.clone());
    identity
        .seed_default_roles(company.tenant_id)
        .await
        .unwrap();
    let admin = identity
        .create_user(
            company.tenant_id,
            NewUser {
                login_name: "bootstrap-admin".into(),
                display_name: "引导管理员".into(),
                password: None,
            },
            &["admin"],
        )
        .await
        .unwrap();
    let state = cablepilot_server::state::AppState {
        company: company.clone(),
        setup,
        inventory: InventoryService::new(db.clone()),
        partners: PartnerService::new(db.clone()),
        purchase: PurchaseService::new(db.clone(), InventoryService::new(db.clone())),
        sales: SalesService::new(db.clone(), InventoryService::new(db.clone())),
        finance: FinanceService::new(db.clone()),
        quality: QualityService::new(db.clone()),
        fulfillment: FulfillmentService::new(db.clone(), InventoryService::new(db.clone())),
        shipments: cablepilot_core::services::ShipmentService::new(db.clone()),
        attachments: AttachmentService::new(
            db.clone(),
            Arc::new(
                cablepilot_storage::FileSystemAttachmentStore::new(
                    std::env::temp_dir()
                        .join(format!("cablepilot-location-test-{}", std::process::id())),
                )
                .await
                .unwrap(),
            ),
        ),
        upload_slots: Arc::new(tokio::sync::Semaphore::new(2)),
        ai_tools: AiToolRegistry::new(db.clone()),
        export: ExportService::new(db.clone()),
        export_dir: "./exports-location-test".into(),
        identity,
        bootstrap_token: Some(Arc::new(TOKEN.into())),
        bootstrap_context: AuthContext {
            tenant_id: company.tenant_id,
            user_id: admin.id,
            display_name: "引导管理员".into(),
            permissions: permissions.into_iter().map(str::to_string).collect(),
            authorization: cablepilot_core::domain::identity::AuthorizationPolicy::unrestricted(),
            team_ids: Vec::new(),
        },
    };
    let database: Arc<dyn cablepilot_core::repository::Database> = db.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let router = cablepilot_server::routes::router(state).layer(axum::Extension(database));
        let _ = axum::serve(listener, router).await;
    });
    (
        ServerConfig {
            server_url: format!("http://{addr}"),
            api_token: TOKEN.into(),
        },
        db,
    )
}

async fn receive_at_location(
    db: Arc<cablepilot_storage::SqliteDatabase>,
    sku: &Sku,
    warehouse_id: uuid::Uuid,
    location_id: uuid::Uuid,
    tenant_id: uuid::Uuid,
    organization_id: uuid::Uuid,
) -> cablepilot_core::domain::reel::CableReel {
    InventoryService::new(db)
        .receive_reel(ReceiveReelCommand {
            tenant_id,
            organization_id,
            warehouse_id,
            location_id: Some(location_id),
            sku_id: sku.id,
            reel_code: format!("R-LOC-{}", uuid::Uuid::new_v4()),
            lot_code: None,
            length_m: Decimal::from(100),
            cost_value: Decimal::from(1000),
            quality_status: QualityStatus::Released,
            receipt_id: uuid::Uuid::new_v4(),
            line_no: 1,
            idempotency_key: uuid::Uuid::new_v4().to_string(),
            actor_user_id: None,
        })
        .await
        .unwrap()
        .reel
}

async fn exercise_locations<B: WorkspaceBackend>(
    backend: &B,
    db: Arc<cablepilot_storage::SqliteDatabase>,
) {
    let data = backend.load().await.unwrap();
    let warehouse_id = data.warehouse.id;
    let sku = backend
        .create_sku("SKU-LOCATION", "库位移库测试电缆", true)
        .await
        .unwrap();
    let zone_input = CreateWarehouseZoneInput {
        warehouse_id,
        code: "ZONE-A".into(),
        name: "正常存储区".into(),
        zone_type: WarehouseZoneType::Normal,
        idempotency_key: "zone-create".into(),
    };
    let zone = backend
        .create_warehouse_zone(zone_input.clone())
        .await
        .unwrap();
    assert_eq!(
        backend.create_warehouse_zone(zone_input).await.unwrap(),
        zone
    );
    assert!(backend
        .list_warehouse_zones(warehouse_id)
        .await
        .unwrap()
        .iter()
        .any(|tree| tree.zone == zone));
    let rack_input = CreateWarehouseRackInput {
        warehouse_id,
        zone_id: zone.id,
        code: "A".into(),
        name: "电缆区".into(),
        idempotency_key: "rack-create".into(),
    };
    let rack = backend
        .create_warehouse_rack(rack_input.clone())
        .await
        .unwrap();
    assert_eq!(
        backend.create_warehouse_rack(rack_input).await.unwrap(),
        rack
    );
    let parent_input = CreateWarehouseLocationInput {
        warehouse_id,
        rack_id: rack.id,
        parent_id: None,
        code: "A-01".into(),
        name: "一层".into(),
        location_type: "storage".into(),
        picking_sequence: 10,
        is_active: true,
        idempotency_key: "parent-create".into(),
    };
    let parent = backend
        .create_warehouse_location(parent_input.clone())
        .await
        .unwrap();
    assert_eq!(
        backend
            .create_warehouse_location(parent_input)
            .await
            .unwrap(),
        parent
    );
    let child = backend
        .create_warehouse_location(CreateWarehouseLocationInput {
            warehouse_id,
            rack_id: rack.id,
            parent_id: Some(parent.id),
            code: "A-01-01".into(),
            name: "一层货位".into(),
            location_type: "storage".into(),
            picking_sequence: 20,
            is_active: true,
            idempotency_key: "child-create".into(),
        })
        .await
        .unwrap();
    assert_eq!(child.parent_id, Some(parent.id));
    assert!(backend
        .list_warehouse_racks(warehouse_id)
        .await
        .unwrap()
        .contains(&rack));
    assert!(backend
        .list_warehouse_locations(warehouse_id)
        .await
        .unwrap()
        .contains(&child));

    let reel = receive_at_location(
        db,
        &sku,
        warehouse_id,
        parent.id,
        data.company.tenant_id,
        data.company.organization_id,
    )
    .await;
    let move_input = CreateReelLocationMoveInput {
        warehouse_id,
        document_no: "LM-TEST-001".into(),
        reel_id: reel.id,
        from_location_id: parent.id,
        to_location_id: child.id,
        reason: "整理货位".into(),
        idempotency_key: "move-create".into(),
    };
    let movement = backend
        .create_reel_location_move(move_input.clone())
        .await
        .unwrap();
    assert_eq!(
        backend.create_reel_location_move(move_input).await.unwrap(),
        movement
    );
    assert_eq!(
        backend.get_reel_location_move(movement.id).await.unwrap(),
        movement
    );
    let post = PostReelLocationMoveInput {
        move_id: movement.id,
        expected_document_version: movement.version,
        expected_reel_version: reel.version,
        idempotency_key: "move-post".into(),
    };
    let result = backend.post_reel_location_move(post.clone()).await.unwrap();
    assert_eq!(result.reel.location_id, Some(child.id));
    assert_eq!(
        result.transfer_out.quantity_delta + result.transfer_in.quantity_delta,
        Decimal::ZERO
    );
    assert_eq!(
        result.transfer_out.cost_delta + result.transfer_in.cost_delta,
        Money::ZERO
    );
    assert_eq!(backend.post_reel_location_move(post).await.unwrap(), result);
    assert!(matches!(
        backend
            .post_reel_location_move(PostReelLocationMoveInput {
                move_id: movement.id,
                expected_document_version: movement.version,
                expected_reel_version: reel.version,
                idempotency_key: "stale-post".into(),
            })
            .await,
        Err(AppError::Conflict(_))
    ));
    assert!(matches!(
        backend.list_warehouse_racks(uuid::Uuid::new_v4()).await,
        Err(AppError::NotFound(_))
    ));
}

#[tokio::test]
async fn solo_location_move_is_idempotent_and_conserves_quantity_and_cost() {
    let path = std::env::temp_dir().join(format!(
        "cablepilot-location-{}.sqlite",
        uuid::Uuid::new_v4()
    ));
    let (backend, _) = SoloBackend::open(&path).await.unwrap();
    let db = Arc::new(
        cablepilot_storage::SqliteDatabase::open(&path)
            .await
            .unwrap(),
    );
    exercise_locations(backend.as_ref(), db).await;
}

#[tokio::test]
async fn business_location_move_uses_existing_http_endpoints() {
    let (config, db) = spawn_server(permission::ALL.to_vec()).await;
    let backend = BusinessBackend::new(config);
    exercise_locations(&backend, db).await;
}

#[tokio::test]
async fn business_view_only_account_can_read_but_cannot_adjust_locations() {
    let (config, db) = spawn_server(vec![permission::INVENTORY_VIEW]).await;
    let backend = BusinessBackend::new(config);
    let data = backend.load().await.unwrap();
    assert!(data.warehouse_racks.is_empty());
    assert!(matches!(
        backend
            .create_warehouse_rack(CreateWarehouseRackInput {
                warehouse_id: data.warehouse.id,
                zone_id: uuid::Uuid::new_v4(),
                code: "DENIED".into(),
                name: "禁止写入".into(),
                idempotency_key: "denied-rack".into(),
            })
            .await,
        Err(AppError::Forbidden(_))
    ));
    // 只读账号也不能通过移库接口绕过写权限。
    assert!(matches!(
        backend
            .create_reel_location_move(CreateReelLocationMoveInput {
                warehouse_id: data.warehouse.id,
                document_no: "LM-DENIED".into(),
                reel_id: uuid::Uuid::new_v4(),
                from_location_id: uuid::Uuid::new_v4(),
                to_location_id: uuid::Uuid::new_v4(),
                reason: "禁止写入".into(),
                idempotency_key: "denied-move".into(),
            })
            .await,
        Err(AppError::Forbidden(_))
    ));
    drop(db);
}
