//! 盘具借还桌面闭环：Solo 服务直调、Business 真实路由与 HTTP 请求契约。

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::IntoResponse;
use axum::{Json, Router};
use cablepilot_core::ai::AiToolRegistry;
use cablepilot_core::domain::identity::{
    permission, AuthContext, AuthorizationPolicy, DataScopeRule, NewUser, ScopeType,
};
use cablepilot_core::domain::partner::PartnerType;
use cablepilot_core::domain::reel_asset::{CompanySettings, ReelAssetAction, ReelAssetStatus};
use cablepilot_core::export::ExportService;
use cablepilot_core::services::reel_asset::{
    CreateReelAssetCommand, ReelAssetService, UpdateCompanySettingsCommand,
};
use cablepilot_core::services::{
    AttachmentService, FinanceService, FulfillmentService, IdentityService, InventoryService,
    PartnerService, PurchaseService, QualityService, SalesService, SetupService,
};
use cablepilot_core::AppError;
use cablepilot_desktop::backend::{
    BusinessBackend, CreatePartnerInput, CreateReelAssetInput, ServerConfig, SoloBackend,
    TransitionReelAssetInput, UpdateReelAssetSettingsInput, WorkspaceBackend,
};
use cablepilot_desktop::workbench::Tab;
use rust_decimal::Decimal;
use serde_json::{json, Value};
use std::sync::Arc;
use uuid::Uuid;

const TOKEN: &str = "test-token-0123456789abcdef0123456789abcdef";

async fn spawn_server(
    permissions: Vec<&'static str>,
) -> (ServerConfig, Arc<cablepilot_storage::SqliteDatabase>) {
    spawn_server_with_auth(permissions, AuthorizationPolicy::unrestricted()).await
}

async fn spawn_server_with_auth(
    permissions: Vec<&'static str>,
    authorization: AuthorizationPolicy,
) -> (ServerConfig, Arc<cablepilot_storage::SqliteDatabase>) {
    let db = Arc::new(
        cablepilot_storage::SqliteDatabase::open_in_memory()
            .await
            .unwrap(),
    );
    let setup = SetupService::new(db.clone());
    let company = setup.create_company("盘具借还测试有限公司").await.unwrap();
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
                        .join(format!("cablepilot-reel-asset-test-{}", std::process::id())),
                )
                .await
                .unwrap(),
            ),
        ),
        upload_slots: Arc::new(tokio::sync::Semaphore::new(2)),
        ai_tools: AiToolRegistry::new(db.clone()),
        export: ExportService::new(db.clone()),
        export_dir: "./exports-reel-asset-test".into(),
        identity,
        bootstrap_token: Some(Arc::new(TOKEN.into())),
        bootstrap_context: AuthContext {
            tenant_id: company.tenant_id,
            user_id: admin.id,
            display_name: "引导管理员".into(),
            permissions: permissions.into_iter().map(str::to_string).collect(),
            team_ids: Vec::new(),
            authorization,
        },
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let database: Arc<dyn cablepilot_core::repository::Database> = db.clone();
    tokio::spawn(async move {
        let router = cablepilot_server::routes::router_with_database(state, database);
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

async fn exercise_reel_asset_loop<B: WorkspaceBackend>(backend: &B) {
    let initial = backend.load().await.unwrap();
    assert!(!initial.reel_asset_settings.reel_asset_lending);
    assert_eq!(initial.reel_asset_settings.version, 1);
    assert!(initial.reel_assets.is_empty());
    assert!(initial
        .access
        .unavailable_modules
        .contains(&"reel_assets".into()));
    assert!(!Tab::ReelAssets.is_available(&initial.access));

    let create_disabled = CreateReelAssetInput {
        asset_code: "DRUM-DISABLED".into(),
        specification: None,
        owner_partner_id: None,
        deposit_amount: Decimal::from(50),
        idempotency_key: "disabled-create".into(),
    };
    assert!(matches!(
        backend.create_reel_asset(create_disabled).await,
        Err(AppError::Forbidden(_))
    ));

    let settings_input = UpdateReelAssetSettingsInput {
        reel_asset_lending: true,
        expected_version: initial.reel_asset_settings.version,
        idempotency_key: "enable-reel-assets".into(),
    };
    let enabled = backend
        .update_reel_asset_settings(settings_input.clone())
        .await
        .unwrap();
    assert!(enabled.reel_asset_lending);
    assert_eq!(enabled.version, initial.reel_asset_settings.version + 1);
    assert_eq!(
        backend
            .update_reel_asset_settings(settings_input)
            .await
            .unwrap(),
        enabled
    );
    assert!(matches!(
        backend
            .update_reel_asset_settings(UpdateReelAssetSettingsInput {
                reel_asset_lending: false,
                expected_version: initial.reel_asset_settings.version,
                idempotency_key: "stale-settings".into(),
            })
            .await,
        Err(AppError::Conflict(_))
    ));
    let loaded = backend.load().await.unwrap();
    assert_eq!(loaded.reel_asset_settings, enabled);
    assert!(loaded.reel_asset_settings.reel_asset_lending);
    assert!(!loaded
        .access
        .unavailable_modules
        .contains(&"reel_assets".into()));
    assert!(Tab::ReelAssets.is_available(&loaded.access));

    let partner = backend
        .create_partner(CreatePartnerInput {
            partner_code: "CUST-REEL-ASSET".into(),
            partner_type: PartnerType::Customer,
            legal_name: "盘具往来单位".into(),
            display_name: "盘具往来单位".into(),
            phone: None,
            email: None,
            payment_term_days: 0,
            credit_limit: Decimal::ZERO,
        })
        .await
        .unwrap();
    let create = CreateReelAssetInput {
        asset_code: "DRUM-001".into(),
        specification: Some("木盘".into()),
        owner_partner_id: Some(partner.id),
        deposit_amount: Decimal::from(50),
        idempotency_key: "create-reel-asset".into(),
    };
    let created = backend.create_reel_asset(create.clone()).await.unwrap();
    assert_eq!(backend.create_reel_asset(create).await.unwrap(), created);
    assert_eq!(created.asset.status, ReelAssetStatus::Available);
    assert_eq!(created.deposit.balance.value(), Decimal::ZERO);
    assert!(backend.list_reel_assets().await.unwrap().contains(&created));
    assert_eq!(
        backend.get_reel_asset(created.asset.id).await.unwrap(),
        created
    );
    assert!(matches!(
        backend
            .transition_reel_asset(TransitionReelAssetInput {
                asset_id: created.asset.id,
                action: ReelAssetAction::Lend,
                partner_id: Some(partner.id),
                reason: None,
                expected_version: created.asset.version - 1,
                idempotency_key: "stale-asset".into(),
            })
            .await,
        Err(AppError::Conflict(_))
    ));

    let lend = TransitionReelAssetInput {
        asset_id: created.asset.id,
        action: ReelAssetAction::Lend,
        partner_id: Some(partner.id),
        reason: None,
        expected_version: created.asset.version,
        idempotency_key: "lend-reel-asset".into(),
    };
    let lent = backend.transition_reel_asset(lend.clone()).await.unwrap();
    assert_eq!(backend.transition_reel_asset(lend).await.unwrap(), lent);
    assert_eq!(lent.asset.status, ReelAssetStatus::Lent);
    assert_eq!(lent.deposit.balance.value(), Decimal::from(50));
    let loan_id = lent.asset.open_loan_id.unwrap();
    assert!(lent.events.iter().any(|event| {
        event.kind.as_code() == "deposit_received" && event.loan_id == Some(loan_id)
    }));
    assert!(matches!(
        backend
            .transition_reel_asset(TransitionReelAssetInput {
                asset_id: created.asset.id,
                action: ReelAssetAction::Return,
                partner_id: None,
                reason: None,
                expected_version: created.asset.version,
                idempotency_key: "stale-return".into(),
            })
            .await,
        Err(AppError::Conflict(_))
    ));
    assert!(matches!(
        backend
            .transition_reel_asset(TransitionReelAssetInput {
                asset_id: created.asset.id,
                action: ReelAssetAction::Return,
                partner_id: None,
                reason: None,
                expected_version: lent.asset.version,
                idempotency_key: "lend-reel-asset".into(),
            })
            .await,
        Err(AppError::Conflict(_))
    ));

    let returned = backend
        .transition_reel_asset(TransitionReelAssetInput {
            asset_id: created.asset.id,
            action: ReelAssetAction::Return,
            partner_id: None,
            reason: None,
            expected_version: lent.asset.version,
            idempotency_key: "return-reel-asset".into(),
        })
        .await
        .unwrap();
    assert_eq!(returned.asset.status, ReelAssetStatus::Available);
    assert!(returned.asset.open_loan_id.is_none());
    assert!(returned.deposit.balance.is_zero());
    assert_eq!(returned.deposit.refunded_total.value(), Decimal::from(50));

    let lent_again = backend
        .transition_reel_asset(TransitionReelAssetInput {
            asset_id: created.asset.id,
            action: ReelAssetAction::Lend,
            partner_id: Some(partner.id),
            reason: None,
            expected_version: returned.asset.version,
            idempotency_key: "lend-again".into(),
        })
        .await
        .unwrap();
    assert!(matches!(
        backend
            .transition_reel_asset(TransitionReelAssetInput {
                asset_id: created.asset.id,
                action: ReelAssetAction::Lose,
                partner_id: None,
                reason: Some("  ".into()),
                expected_version: lent_again.asset.version,
                idempotency_key: "lost-without-reason".into(),
            })
            .await,
        Err(AppError::Validation(_))
    ));
    let lost = backend
        .transition_reel_asset(TransitionReelAssetInput {
            asset_id: created.asset.id,
            action: ReelAssetAction::Lose,
            partner_id: None,
            reason: Some("搬运遗失".into()),
            expected_version: lent_again.asset.version,
            idempotency_key: "lose-reel-asset".into(),
        })
        .await
        .unwrap();
    assert_eq!(lost.asset.status, ReelAssetStatus::Lost);
    assert!(lost.deposit.balance.is_zero());
    assert_eq!(lost.deposit.forfeited_total.value(), Decimal::from(50));

    let scrap = backend
        .create_reel_asset(CreateReelAssetInput {
            asset_code: "DRUM-002".into(),
            specification: None,
            owner_partner_id: None,
            deposit_amount: Decimal::ZERO,
            idempotency_key: "create-scrap-reel".into(),
        })
        .await
        .unwrap();
    let scrapped = backend
        .transition_reel_asset(TransitionReelAssetInput {
            asset_id: scrap.asset.id,
            action: ReelAssetAction::Scrap,
            partner_id: None,
            reason: Some("损坏报废".into()),
            expected_version: scrap.asset.version,
            idempotency_key: "scrap-reel-asset".into(),
        })
        .await
        .unwrap();
    assert_eq!(scrapped.asset.status, ReelAssetStatus::Scrapped);
    assert!(matches!(
        backend
            .transition_reel_asset(TransitionReelAssetInput {
                asset_id: scrapped.asset.id,
                action: ReelAssetAction::Return,
                partner_id: None,
                reason: None,
                expected_version: scrapped.asset.version,
                idempotency_key: "return-scrapped".into(),
            })
            .await,
        Err(AppError::Conflict(_))
    ));

    let open_loan = backend
        .create_reel_asset(CreateReelAssetInput {
            asset_code: "DRUM-OPEN-LOAN".into(),
            specification: None,
            owner_partner_id: None,
            deposit_amount: Decimal::from(20),
            idempotency_key: "create-open-loan".into(),
        })
        .await
        .unwrap();
    let open_loan = backend
        .transition_reel_asset(TransitionReelAssetInput {
            asset_id: open_loan.asset.id,
            action: ReelAssetAction::Lend,
            partner_id: Some(partner.id),
            reason: None,
            expected_version: open_loan.asset.version,
            idempotency_key: "lend-open-loan".into(),
        })
        .await
        .unwrap();

    let disabled = backend
        .update_reel_asset_settings(UpdateReelAssetSettingsInput {
            reel_asset_lending: false,
            expected_version: enabled.version,
            idempotency_key: "disable-reel-assets".into(),
        })
        .await
        .unwrap();
    assert!(!disabled.reel_asset_lending);
    let reloaded = backend.load().await.unwrap();
    assert!(!reloaded.reel_asset_settings.reel_asset_lending);
    assert_eq!(reloaded.reel_assets, vec![open_loan.clone()]);
    assert!(Tab::ReelAssets.is_available(&reloaded.access));
    assert!(matches!(
        backend
            .create_reel_asset(CreateReelAssetInput {
                asset_code: "DRUM-DISABLED-WITH-LOAN".into(),
                specification: None,
                owner_partner_id: None,
                deposit_amount: Decimal::ZERO,
                idempotency_key: "disabled-create-with-loan".into(),
            })
            .await,
        Err(AppError::Forbidden(_))
    ));
    assert!(matches!(
        backend
            .transition_reel_asset(TransitionReelAssetInput {
                asset_id: open_loan.asset.id,
                action: ReelAssetAction::Lend,
                partner_id: Some(partner.id),
                reason: None,
                expected_version: open_loan.asset.version,
                idempotency_key: "disabled-lend-with-loan".into(),
            })
            .await,
        Err(AppError::Forbidden(_))
    ));
    let settled = backend
        .transition_reel_asset(TransitionReelAssetInput {
            asset_id: open_loan.asset.id,
            action: ReelAssetAction::Return,
            partner_id: None,
            reason: None,
            expected_version: open_loan.asset.version,
            idempotency_key: "settle-while-disabled".into(),
        })
        .await
        .unwrap();
    assert_eq!(settled.asset.status, ReelAssetStatus::Available);
    assert!(settled.deposit.balance.is_zero());
    let reloaded = backend.load().await.unwrap();
    assert!(reloaded.reel_assets.is_empty());
    assert!(!Tab::ReelAssets.is_available(&reloaded.access));
}

#[tokio::test]
async fn solo_reel_asset_lending_defaults_off_and_service_loop_conserves_deposit() {
    let path =
        std::env::temp_dir().join(format!("cablepilot-reel-assets-{}.sqlite", Uuid::new_v4()));
    let (backend, _) = SoloBackend::open(&path).await.unwrap();
    exercise_reel_asset_loop(backend.as_ref()).await;
}

#[tokio::test]
async fn business_reel_asset_lending_uses_real_http_endpoints() {
    let (config, _db) = spawn_server(permission::ALL.to_vec()).await;
    let backend = BusinessBackend::new(config);
    exercise_reel_asset_loop(&backend).await;
}

#[tokio::test]
async fn business_view_only_account_reads_assets_but_cannot_write_or_toggle() {
    let (config, db) = spawn_server(vec![permission::INVENTORY_VIEW]).await;
    let setup = SetupService::new(db.clone());
    let company = setup.company().await.unwrap().unwrap();
    let service = ReelAssetService::new(db.clone());
    let enabled = service
        .update_settings(UpdateCompanySettingsCommand {
            tenant_id: company.tenant_id,
            actor_user_id: company.tenant_id.into(),
            reel_asset_lending: true,
            expected_version: 1,
            idempotency_key: "seed-enable".into(),
        })
        .await
        .unwrap();
    assert!(enabled.reel_asset_lending);
    let seeded = service
        .create(CreateReelAssetCommand {
            tenant_id: company.tenant_id,
            organization_id: company.organization_id,
            actor_user_id: company.tenant_id.into(),
            asset_code: "DRUM-VIEW".into(),
            specification: Some("木盘".into()),
            owner_partner_id: None,
            deposit_amount: Decimal::from(80),
            idempotency_key: "seed-view-asset".into(),
        })
        .await
        .unwrap();

    let backend = BusinessBackend::new(config);
    let data = backend.load().await.unwrap();
    assert!(data.reel_asset_settings.reel_asset_lending);
    assert!(data.reel_assets.contains(&seeded));
    assert!(Tab::ReelAssets.is_available(&data.access));
    assert_eq!(
        backend.get_reel_asset(seeded.asset.id).await.unwrap(),
        seeded
    );
    assert!(matches!(
        backend
            .update_reel_asset_settings(UpdateReelAssetSettingsInput {
                reel_asset_lending: false,
                expected_version: enabled.version,
                idempotency_key: "view-only-disable".into(),
            })
            .await,
        Err(AppError::Forbidden(_))
    ));
    assert!(matches!(
        backend
            .create_reel_asset(CreateReelAssetInput {
                asset_code: "DENIED".into(),
                specification: None,
                owner_partner_id: None,
                deposit_amount: Decimal::ZERO,
                idempotency_key: "view-only-create".into(),
            })
            .await,
        Err(AppError::Forbidden(_))
    ));
    assert!(matches!(
        backend
            .transition_reel_asset(TransitionReelAssetInput {
                asset_id: seeded.asset.id,
                action: ReelAssetAction::Lend,
                partner_id: Some(company.tenant_id.into()),
                reason: None,
                expected_version: seeded.asset.version,
                idempotency_key: "view-only-lend".into(),
            })
            .await,
        Err(AppError::Forbidden(_))
    ));
}

#[tokio::test]
async fn business_inventory_adjuster_can_select_scoped_partner_without_partner_management() {
    let (config, db) = spawn_server(vec![
        permission::INVENTORY_VIEW,
        permission::INVENTORY_ADJUST,
    ])
    .await;
    let setup = SetupService::new(db.clone());
    let company = setup.company().await.unwrap().unwrap();
    let partner = PartnerService::new(db.clone())
        .create_partner(
            company.tenant_id,
            "REEL-SCOPED-PARTNER",
            PartnerType::Customer,
            "盘具客户",
            "盘具客户",
            None,
            None,
            None,
            0,
            Decimal::ZERO,
        )
        .await
        .unwrap();
    let service = ReelAssetService::new(db.clone());
    service
        .update_settings(UpdateCompanySettingsCommand {
            tenant_id: company.tenant_id,
            actor_user_id: company.tenant_id,
            reel_asset_lending: true,
            expected_version: 1,
            idempotency_key: "seed-partner-workflow-settings".into(),
        })
        .await
        .unwrap();
    let seeded = service
        .create(CreateReelAssetCommand {
            tenant_id: company.tenant_id,
            organization_id: company.organization_id,
            actor_user_id: company.tenant_id,
            asset_code: "DRUM-PARTNER-WORKFLOW".into(),
            specification: None,
            owner_partner_id: None,
            deposit_amount: Decimal::from(40),
            idempotency_key: "seed-partner-workflow-asset".into(),
        })
        .await
        .unwrap();
    let backend = BusinessBackend::new(config);
    let data = backend.load().await.unwrap();
    assert!(data.partners.is_empty());
    assert!(data.access.unavailable_modules.contains(&"partners".into()));
    assert_eq!(data.reel_asset_partner_options.len(), 1);
    assert_eq!(data.reel_asset_partner_options[0].id, partner.id);
    let lent = backend
        .transition_reel_asset(TransitionReelAssetInput {
            asset_id: seeded.asset.id,
            action: ReelAssetAction::Lend,
            partner_id: Some(partner.id),
            reason: None,
            expected_version: seeded.asset.version,
            idempotency_key: "scoped-partner-lend".into(),
        })
        .await
        .unwrap();
    assert_eq!(lent.asset.status, ReelAssetStatus::Lent);
}

#[tokio::test]
async fn business_redacted_reel_deposits_decode_as_zero_placeholders() {
    let authorization = AuthorizationPolicy {
        data_scopes: vec![DataScopeRule::allow("*", ScopeType::Tenant, None)],
        field_permissions: Vec::new(),
    };
    let (config, db) =
        spawn_server_with_auth(vec![permission::INVENTORY_VIEW], authorization).await;
    let setup = SetupService::new(db.clone());
    let company = setup.company().await.unwrap().unwrap();
    let service = ReelAssetService::new(db.clone());
    service
        .update_settings(UpdateCompanySettingsCommand {
            tenant_id: company.tenant_id,
            actor_user_id: company.tenant_id,
            reel_asset_lending: true,
            expected_version: 1,
            idempotency_key: "seed-redaction-settings".into(),
        })
        .await
        .unwrap();
    service
        .create(CreateReelAssetCommand {
            tenant_id: company.tenant_id,
            organization_id: company.organization_id,
            actor_user_id: company.tenant_id,
            asset_code: "DRUM-REDACTED-CLIENT".into(),
            specification: None,
            owner_partner_id: None,
            deposit_amount: Decimal::from(90),
            idempotency_key: "seed-redaction-asset".into(),
        })
        .await
        .unwrap();
    let backend = BusinessBackend::new(config);
    let listed = backend.list_reel_assets().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert!(
        backend
            .load()
            .await
            .unwrap()
            .access
            .reel_asset_amounts_redacted
    );
    let state = &listed[0];
    assert_eq!(state.asset.deposit_amount.value(), Decimal::ZERO);
    assert!(state.deposit.balance.is_zero());
    assert!(state.deposit.received_total.is_zero());
    assert!(state.deposit.refunded_total.is_zero());
    assert!(state.deposit.forfeited_total.is_zero());
    assert!(state.events.iter().all(|event| event.amount.is_zero()));
    assert_eq!(
        backend.get_reel_asset(state.asset.id).await.unwrap(),
        *state
    );
}

#[derive(Debug, Clone)]
struct CapturedRequest {
    method: String,
    path: String,
    idempotency_key: Option<String>,
    body: Value,
}

fn captured_state(asset_id: Uuid, body: &Value) -> Value {
    let action = body.get("action").and_then(Value::as_str).unwrap_or("");
    let status = match action {
        "lend" => "lent",
        "lose" => "lost",
        "scrap" => "scrapped",
        _ => "available",
    };
    let now = "2026-01-01T00:00:00Z";
    let balance = if status == "lent" { "50" } else { "0" };
    let version = body
        .get("expected_version")
        .and_then(Value::as_i64)
        .map(|version| version + 1)
        .unwrap_or(1);
    let asset_code = body
        .get("asset_code")
        .and_then(Value::as_str)
        .unwrap_or("DRUM-HTTP");
    json!({
        "asset": {
            "id": asset_id,
            "tenant_id": Uuid::new_v4(),
            "organization_id": Uuid::new_v4(),
            "asset_code": asset_code,
            "specification": "木盘",
            "owner_partner_id": null,
            "deposit_amount": "50",
            "status": status,
            "open_loan_id": null,
            "version": version,
            "created_at": now,
            "updated_at": now,
        },
        "deposit": {
            "asset_id": asset_id,
            "balance": balance,
            "received_total": balance,
            "refunded_total": "0",
            "forfeited_total": "0",
        },
        "events": [],
    })
}

async fn capture_request(
    State(captures): State<Arc<std::sync::Mutex<Vec<CapturedRequest>>>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    let body = if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&body).unwrap_or(Value::Null)
    };
    captures.lock().unwrap().push(CapturedRequest {
        method: method.to_string(),
        path: uri.path().into(),
        idempotency_key: headers
            .get("Idempotency-Key")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string),
        body: body.clone(),
    });
    let generated_asset_id = Uuid::new_v4();
    let path_asset_id = uri
        .path()
        .split('/')
        .nth(4)
        .and_then(|value| value.parse::<Uuid>().ok())
        .unwrap_or(generated_asset_id);
    let response = match uri.path() {
        "/api/v1/reel-asset-settings" => {
            let enabled = body
                .get("reel_asset_lending")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let version = body
                .get("expected_version")
                .and_then(Value::as_i64)
                .map(|version| version + 1)
                .unwrap_or(1);
            json!({
                "tenant_id": Uuid::new_v4(),
                "reel_asset_lending": enabled,
                "version": version,
            })
        }
        "/api/v1/reel-assets" if method == Method::GET => json!([]),
        "/api/v1/reel-assets" => captured_state(generated_asset_id, &body),
        path if path.starts_with("/api/v1/reel-assets/") && path.ends_with("/transitions") => {
            captured_state(path_asset_id, &body)
        }
        path if path.starts_with("/api/v1/reel-assets/") => captured_state(path_asset_id, &body),
        _ => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"detail": "unexpected path"})),
            )
                .into_response()
        }
    };
    Json(response).into_response()
}

#[tokio::test]
async fn business_reel_asset_client_preserves_methods_paths_bodies_and_idempotency_keys() {
    let captures = Arc::new(std::sync::Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = Router::new()
        .fallback(axum::routing::any(capture_request))
        .with_state(captures.clone());
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    let backend = BusinessBackend::new(ServerConfig {
        server_url: format!("http://{addr}"),
        api_token: TOKEN.into(),
    });

    let settings: CompanySettings = backend.get_reel_asset_settings().await.unwrap();
    assert!(!settings.reel_asset_lending);
    backend
        .update_reel_asset_settings(UpdateReelAssetSettingsInput {
            reel_asset_lending: true,
            expected_version: settings.version,
            idempotency_key: "settings-key".into(),
        })
        .await
        .unwrap();
    assert!(backend.list_reel_assets().await.unwrap().is_empty());
    let created = backend
        .create_reel_asset(CreateReelAssetInput {
            asset_code: "DRUM-HTTP".into(),
            specification: Some("木盘".into()),
            owner_partner_id: None,
            deposit_amount: Decimal::from(50),
            idempotency_key: "create-key".into(),
        })
        .await
        .unwrap();
    let asset_id = created.asset.id;
    backend.get_reel_asset(asset_id).await.unwrap();
    let partner_id = Uuid::new_v4();
    backend
        .transition_reel_asset(TransitionReelAssetInput {
            asset_id,
            action: ReelAssetAction::Lend,
            partner_id: Some(partner_id),
            reason: None,
            expected_version: created.asset.version,
            idempotency_key: "transition-key".into(),
        })
        .await
        .unwrap();

    let requests = captures.lock().unwrap();
    let pairs: Vec<_> = requests
        .iter()
        .map(|request| (request.method.clone(), request.path.clone()))
        .collect();
    let expected = [
        ("GET", "/api/v1/reel-asset-settings"),
        ("PUT", "/api/v1/reel-asset-settings"),
        ("GET", "/api/v1/reel-assets"),
        ("POST", "/api/v1/reel-assets"),
        ("GET", &format!("/api/v1/reel-assets/{asset_id}")),
        (
            "POST",
            &format!("/api/v1/reel-assets/{asset_id}/transitions"),
        ),
    ]
    .map(|(method, path)| (method.to_string(), path.to_string()));
    assert_eq!(pairs, expected.to_vec());
    assert_eq!(requests[0].idempotency_key, None);
    assert_eq!(
        requests[1].body,
        json!({"reel_asset_lending": true, "expected_version": 1})
    );
    assert_eq!(requests[1].idempotency_key.as_deref(), Some("settings-key"));
    assert_eq!(requests[3].body["deposit_amount"], "50");
    assert_eq!(requests[3].idempotency_key.as_deref(), Some("create-key"));
    assert_eq!(requests[5].body["action"], "lend");
    assert_eq!(requests[5].body["partner_id"], json!(partner_id));
    assert_eq!(requests[5].body["reason"], Value::Null);
    assert_eq!(requests[5].body["expected_version"], created.asset.version);
    assert_eq!(
        requests[5].idempotency_key.as_deref(),
        Some("transition-key")
    );
}
