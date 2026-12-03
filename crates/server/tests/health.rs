//! 公开健康检查的真实 Axum 路由集成测试（不直接调用 handler）。

use axum::body::to_bytes;
use axum::http::{Request, StatusCode};
use cablepilot_core::ai::AiToolRegistry;
use cablepilot_core::domain::background::{BackgroundJob, BackgroundJobStatus};
use cablepilot_core::domain::identity::{permission, AuthContext, AuthorizationPolicy};
use cablepilot_core::domain::master::Company;
use cablepilot_core::export::ExportService;
use cablepilot_core::repository::{Database, OutboxEvent, Transaction};
use cablepilot_core::services::{
    AttachmentService, FinanceService, FulfillmentService, IdentityService, InventoryService,
    PartnerService, PurchaseService, QualityService, SalesService, SetupService, ShipmentService,
};
use cablepilot_server::routes::{router, router_with_database};
use cablepilot_server::state::AppState;
use cablepilot_storage::{FileSystemAttachmentStore, SqliteDatabase};
use serde_json::{json, Value};
use std::sync::Arc;
use tempfile::TempDir;
use time::OffsetDateTime;
use tower::ServiceExt;
use uuid::Uuid;

struct TestContext {
    state: AppState,
    db: Arc<SqliteDatabase>,
    company: Company,
    _dir: TempDir,
}

impl TestContext {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(SqliteDatabase::open_in_memory().await.unwrap());
        let setup = SetupService::new(db.clone());
        let company = setup.create_company("健康检查测试公司").await.unwrap();
        let user_id = Uuid::new_v4();
        let state = AppState {
            company: company.clone(),
            setup,
            inventory: InventoryService::new(db.clone()),
            fulfillment: FulfillmentService::new(db.clone(), InventoryService::new(db.clone())),
            shipments: ShipmentService::new(db.clone()),
            partners: PartnerService::new(db.clone()),
            purchase: PurchaseService::new(db.clone(), InventoryService::new(db.clone())),
            sales: SalesService::new(db.clone(), InventoryService::new(db.clone())),
            finance: FinanceService::new(db.clone()),
            quality: QualityService::new(db.clone()),
            attachments: AttachmentService::new(
                db.clone(),
                Arc::new(
                    FileSystemAttachmentStore::new(dir.path().join("objects"))
                        .await
                        .unwrap(),
                ),
            ),
            upload_slots: Arc::new(tokio::sync::Semaphore::new(1)),
            ai_tools: AiToolRegistry::new(db.clone()),
            export: ExportService::new(db.clone()),
            export_dir: dir.path().to_string_lossy().into_owned(),
            identity: IdentityService::new(db.clone()),
            bootstrap_token: None,
            bootstrap_context: AuthContext {
                tenant_id: company.tenant_id,
                user_id,
                display_name: "健康检查测试".into(),
                permissions: permission::ALL.iter().map(|p| p.to_string()).collect(),
                authorization: AuthorizationPolicy::unrestricted(),
                team_ids: vec![],
            },
        };
        Self {
            state,
            db,
            company,
            _dir: dir,
        }
    }
}

async fn get_health(app: axum::Router) -> (StatusCode, Value, String) {
    // 不带 Authorization：验证健康检查确实公开，并经过完整 Axum 路由/Extension 管线。
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/health")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    let body = serde_json::from_slice(&bytes).unwrap();
    (status, body, text)
}

#[tokio::test]
async fn liveness_without_database_extension_is_public_and_ok() {
    let context = TestContext::new().await;
    let (status, body, text) = get_health(router(context.state)).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "ok");
    assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(body["checks"]["database"]["status"], "not_configured");
    assert!(body["checks"].get("outbox").is_none());
    assert!(body["checks"].get("background_jobs").is_none());
    assert!(!text.contains(&context.company.name));
}

#[tokio::test]
async fn database_readiness_is_ok_when_all_checks_pass() {
    let context = TestContext::new().await;
    let app = router_with_database(context.state, context.db);
    let (status, body, _) = get_health(app).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "ok");
    assert_eq!(body["checks"]["database"]["status"], "ok");
    assert_eq!(body["checks"]["outbox"]["status"], "ok");
    assert_eq!(body["checks"]["outbox"]["pending"], 0);
    assert_eq!(body["checks"]["outbox"]["pending_warn_threshold"], 1_000);
    assert!(body["checks"]["outbox"].get("published").is_none());
    assert_eq!(body["checks"]["background_jobs"]["status"], "ok");
    assert_eq!(body["checks"]["background_jobs"]["failed"], json!([]));
}

#[tokio::test]
async fn database_failure_returns_unavailable_without_raw_error() {
    let context = TestContext::new().await;
    let db = context.db.clone();
    let app = router_with_database(context.state, db.clone());

    // SqliteDatabase 自身是 Clone；克隆内部数据库对象后关闭共享连接池，确保后续查询得到真实存储错误。
    // 这里不能用 Arc::clone，因为 close(self) 需要消费 SqliteDatabase 本体。
    (*db).clone().close().await;
    let raw_error = db.find_company().await.unwrap_err().to_string();
    assert!(!raw_error.is_empty());

    let (status, body, text) = get_health(app).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["status"], "unavailable");
    assert_eq!(body["checks"]["database"]["status"], "failed");
    assert_eq!(body["checks"]["database"]["error"], "database_unavailable");
    assert_eq!(body["checks"]["outbox"]["error"], "database_unavailable");
    assert_eq!(
        body["checks"]["background_jobs"]["error"],
        "database_unavailable"
    );
    assert!(!text.contains(&raw_error));
    assert!(!text.contains("pool closed"));
}

#[tokio::test]
async fn outbox_backlog_at_threshold_is_degraded_without_event_payload() {
    let context = TestContext::new().await;
    let mut tx = context.db.begin().await.unwrap();
    for _ in 0..1_000 {
        tx.append_outbox(&OutboxEvent {
            id: Uuid::new_v4(),
            tenant_id: context.company.tenant_id,
            event_type: "health.test".into(),
            payload: json!({ "customer": "outbox-secret-payload" }),
            created_at: OffsetDateTime::now_utc(),
        })
        .await
        .unwrap();
    }
    tx.commit().await.unwrap();

    let app = router_with_database(context.state, context.db);
    let (status, body, text) = get_health(app).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "degraded");
    assert_eq!(body["checks"]["database"]["status"], "ok");
    assert_eq!(body["checks"]["outbox"]["status"], "degraded");
    assert_eq!(body["checks"]["outbox"]["pending"], 1_000);
    assert_eq!(body["checks"]["outbox"]["pending_warn_threshold"], 1_000);
    assert!(!text.contains("outbox-secret-payload"));
}

#[tokio::test]
async fn failed_jobs_are_degraded_without_input_result_or_error_message() {
    let context = TestContext::new().await;
    let mut job = BackgroundJob::queued(
        context.company.tenant_id,
        context.company.organization_id,
        Uuid::new_v4(),
        "export.csv".into(),
        json!({ "customer": "job-secret-input" }),
        3,
        60,
        None,
    )
    .unwrap();
    job.status = BackgroundJobStatus::Failed;
    job.result = json!({ "download_url": "job-secret-result" });
    job.error_code = Some("EXPORT_FAILED".into());
    job.error_message = Some("job-secret-error-message".into());
    job.finished_at = Some(OffsetDateTime::now_utc());
    let mut tx = context.db.begin().await.unwrap();
    tx.insert_background_job(&job).await.unwrap();
    tx.commit().await.unwrap();

    let app = router_with_database(context.state, context.db);
    let (status, body, text) = get_health(app).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "degraded");
    assert_eq!(body["checks"]["background_jobs"]["status"], "degraded");
    assert_eq!(
        body["checks"]["background_jobs"]["failed"][0]["error_code"],
        "EXPORT_FAILED"
    );
    assert!(!text.contains("job-secret-input"));
    assert!(!text.contains("job-secret-result"));
    assert!(!text.contains("job-secret-error-message"));
    assert!(body["checks"]["background_jobs"]["failed"][0]
        .get("input")
        .is_none());
    assert!(body["checks"]["background_jobs"]["failed"][0]
        .get("result")
        .is_none());
    assert!(body["checks"]["background_jobs"]["failed"][0]
        .get("error_message")
        .is_none());
}
