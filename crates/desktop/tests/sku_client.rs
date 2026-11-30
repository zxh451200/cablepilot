//! SKU 工作台后端回归：Business 走真实 HTTP，Solo 走本机 SQLite。

use cablepilot_core::ai::AiToolRegistry;
use cablepilot_core::domain::identity::{permission, AuthContext};
use cablepilot_core::domain::master::{Sku, SkuStatus};
use cablepilot_core::export::ExportService;
use cablepilot_core::services::{
    AttachmentService, FinanceService, FulfillmentService, IdentityService, InventoryService,
    PartnerService, PurchaseService, QualityService, SalesService, SetupService,
};
use cablepilot_desktop::backend::{
    BusinessBackend, ServerConfig, SetSkuStatusInput, SoloBackend, UpdateSkuInput, WorkspaceBackend,
};
use cablepilot_server::state::AppState;
use std::sync::Arc;

const TOKEN: &str = "sku-client-token-0123456789abcdef0123456789abcdef";

async fn business_backend() -> BusinessBackend {
    let db = Arc::new(
        cablepilot_storage::SqliteDatabase::open_in_memory()
            .await
            .unwrap(),
    );
    let setup = SetupService::new(db.clone());
    let company = setup.create_company("SKU 客户端测试公司").await.unwrap();
    let state = AppState {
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
                cablepilot_storage::FileSystemAttachmentStore::new(std::env::temp_dir().join(
                    format!("cablepilot-test-attachments-{}", std::process::id()),
                ))
                .await
                .unwrap(),
            ),
        ),
        upload_slots: Arc::new(tokio::sync::Semaphore::new(2)),
        ai_tools: AiToolRegistry::new(db.clone()),
        export: ExportService::new(db.clone()),
        export_dir: std::env::temp_dir().to_string_lossy().into_owned(),
        identity: IdentityService::new(db.clone()),
        bootstrap_token: Some(Arc::new(TOKEN.into())),
        bootstrap_context: AuthContext {
            tenant_id: company.tenant_id,
            user_id: uuid::Uuid::new_v4(),
            display_name: "引导管理员".into(),
            permissions: permission::ALL.iter().map(|p| p.to_string()).collect(),
            authorization: cablepilot_core::domain::identity::AuthorizationPolicy::unrestricted(),
            team_ids: Vec::new(),
        },
    };
    let database: Arc<dyn cablepilot_core::repository::Database> = db.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let router = cablepilot_server::routes::router(state).layer(axum::Extension(database));
        axum::serve(listener, router).await.unwrap();
    });
    BusinessBackend::new(ServerConfig {
        server_url: format!("http://{addr}"),
        api_token: TOKEN.into(),
    })
}

fn update_input(sku: &Sku, name: &str, key: &str) -> UpdateSkuInput {
    UpdateSkuInput {
        sku_id: sku.id,
        name: name.into(),
        specification: Some("0.6/1kV".into()),
        reason: "完善商品规格".into(),
        expected_version: sku.version,
        idempotency_key: key.into(),
    }
}

fn status_input(sku: &Sku, status: SkuStatus, key: &str) -> SetSkuStatusInput {
    SetSkuStatusInput {
        sku_id: sku.id,
        status,
        reason: "调整商品可用状态".into(),
        expected_version: sku.version,
        idempotency_key: key.into(),
    }
}

async fn exercise_sku_lifecycle(backend: Arc<dyn WorkspaceBackend>) {
    let sku = backend
        .create_sku("YJV-CLIENT-43", "客户端测试电缆", true)
        .await
        .unwrap();
    assert_eq!(backend.get_sku(sku.id).await.unwrap(), sku);

    let mut stale = update_input(&sku, "旧版本编辑", "sku-client-stale");
    stale.expected_version = 0;
    assert!(matches!(
        backend.update_sku(stale).await,
        Err(cablepilot_core::AppError::Conflict(_))
    ));

    let request = update_input(&sku, "客户端测试电缆（修订）", "sku-client-edit");
    let updated = backend.update_sku(request.clone()).await.unwrap();
    assert_eq!(updated.name, "客户端测试电缆（修订）");
    assert_eq!(updated.specification.as_deref(), Some("0.6/1kV"));
    assert_eq!(updated.code, sku.code);
    assert_eq!(updated.base_unit_code, "m");
    assert!(updated.reel_tracked);
    assert_eq!(updated.version, sku.version + 1);
    assert_eq!(backend.update_sku(request).await.unwrap(), updated);

    let mut changed = update_input(&updated, "同名键不同内容", "sku-client-edit");
    changed.expected_version = sku.version;
    assert!(matches!(
        backend.update_sku(changed).await,
        Err(cablepilot_core::AppError::Conflict(_))
    ));
    assert_eq!(backend.get_sku(sku.id).await.unwrap(), updated);

    let status_request = status_input(&updated, SkuStatus::Inactive, "sku-client-status");
    let inactive = backend
        .set_sku_status(status_request.clone())
        .await
        .unwrap();
    assert_eq!(inactive.status, SkuStatus::Inactive);
    assert_eq!(inactive.version, updated.version + 1);
    assert_eq!(
        backend.set_sku_status(status_request).await.unwrap(),
        inactive
    );
    assert_eq!(backend.get_sku(sku.id).await.unwrap(), inactive);

    let mut changed_status = status_input(&inactive, SkuStatus::Active, "sku-client-status");
    changed_status.expected_version = updated.version;
    assert!(matches!(
        backend.set_sku_status(changed_status).await,
        Err(cablepilot_core::AppError::Conflict(_))
    ));
    let mut stale_status = status_input(&inactive, SkuStatus::Active, "sku-client-status-stale");
    stale_status.expected_version = updated.version;
    assert!(matches!(
        backend.set_sku_status(stale_status).await,
        Err(cablepilot_core::AppError::Conflict(_))
    ));

    let active = backend
        .set_sku_status(status_input(
            &inactive,
            SkuStatus::Active,
            "sku-client-reactivate",
        ))
        .await
        .unwrap();
    assert_eq!(active.status, SkuStatus::Active);
    assert_eq!(active.version, inactive.version + 1);
    let refreshed = backend.load().await.unwrap();
    assert_eq!(
        refreshed.skus.into_iter().find(|item| item.id == sku.id),
        Some(active)
    );
}

#[tokio::test]
async fn business_sku_methods_match_http_lifecycle_contract() {
    exercise_sku_lifecycle(Arc::new(business_backend().await)).await;
}

#[tokio::test]
async fn solo_sku_methods_share_core_version_and_idempotency_rules() {
    let path = std::env::temp_dir().join(format!(
        "cablepilot-sku-client-{}.sqlite",
        uuid::Uuid::new_v4()
    ));
    let (backend, _) = SoloBackend::open(&path).await.unwrap();
    exercise_sku_lifecycle(backend).await;
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
}
