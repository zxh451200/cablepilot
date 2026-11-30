use cablepilot_core::domain::background::{BackgroundJob, BackgroundJobStatus};
use cablepilot_core::domain::identity::{permission, AuthContext, AuthorizationPolicy};
use cablepilot_core::domain::ids::new_id;
use cablepilot_core::repository::{Database, OutboxEvent};
use cablepilot_core::services::background::{JobControl, JobFailure};
use cablepilot_core::services::{
    AuditOutboxHandler, BackgroundJobHandler, BackgroundService, BackgroundWorker, OutboxWorker,
    SetupService,
};
use cablepilot_storage::SqliteDatabase;
use serde_json::{json, Value};
use std::sync::Arc;
use time::OffsetDateTime;

async fn fixture() -> (
    Arc<SqliteDatabase>,
    AuthContext,
    uuid::Uuid,
    tempfile::TempDir,
) {
    let directory = tempfile::tempdir().unwrap();
    let db = Arc::new(
        SqliteDatabase::open(&directory.path().join("background.sqlite3"))
            .await
            .unwrap(),
    );
    let setup = SetupService::new(db.clone());
    let company = setup.create_company("后台任务测试公司").await.unwrap();
    let actor = AuthContext {
        tenant_id: company.tenant_id,
        user_id: uuid::Uuid::new_v4(),
        display_name: "后台任务测试员".into(),
        permissions: permission::ALL
            .iter()
            .map(|value| value.to_string())
            .collect(),
        authorization: AuthorizationPolicy::unrestricted(),
        team_ids: Vec::new(),
    };
    (db, actor, company.organization_id, directory)
}

struct SucceedHandler;

#[async_trait::async_trait]
impl BackgroundJobHandler for SucceedHandler {
    async fn execute(
        &self,
        _job: &BackgroundJob,
        control: JobControl,
    ) -> Result<Value, JobFailure> {
        control.progress(json!({"stage": "done"})).await?;
        Ok(json!({"ok": true}))
    }
}

#[tokio::test]
async fn background_worker_executes_and_records_progress() {
    let (db, actor, organization_id, _directory) = fixture().await;
    let service = BackgroundService::new(db);
    let job = service
        .enqueue(
            &actor,
            organization_id,
            "test.success".into(),
            json!({}),
            1,
            30,
        )
        .await
        .unwrap();
    let worker = BackgroundWorker::new(service.clone(), 30);
    assert_eq!(
        worker
            .run_once(actor.tenant_id, "test.success", 1, Arc::new(SucceedHandler))
            .await
            .unwrap(),
        1
    );
    let finished = service.get(&actor, organization_id, job.id).await.unwrap();
    assert_eq!(finished.status, BackgroundJobStatus::Succeeded);
    assert_eq!(finished.progress["stage"], "done");
    assert_eq!(finished.result["ok"], true);
    assert!(finished.lease_token.is_none());
    assert!(finished.lease_until.is_none());
}

#[tokio::test]
async fn background_enqueue_is_idempotent_and_rejects_reused_keys() {
    let (db, actor, organization_id, _directory) = fixture().await;
    let service = BackgroundService::new(db);
    let first = service
        .enqueue_idempotent(
            &actor,
            organization_id,
            "test.idempotent".into(),
            json!({"dataset": "skus"}),
            1,
            30,
            "same-request",
        )
        .await
        .unwrap();
    let replay = service
        .enqueue_idempotent(
            &actor,
            organization_id,
            "test.idempotent".into(),
            json!({"dataset": "skus"}),
            1,
            30,
            "same-request",
        )
        .await
        .unwrap();
    assert_eq!(first.id, replay.id);
    assert!(service
        .enqueue_idempotent(
            &actor,
            organization_id,
            "test.idempotent".into(),
            json!({"dataset": "reels"}),
            1,
            30,
            "same-request",
        )
        .await
        .is_err());
}

#[tokio::test]
async fn outbox_worker_delivers_once_and_updates_stats() {
    let (db, actor, _, _directory) = fixture().await;
    let mut tx = db.begin().await.unwrap();
    tx.append_outbox(&OutboxEvent {
        id: new_id(),
        tenant_id: actor.tenant_id,
        event_type: "test.event".into(),
        payload: json!({"value": 42}),
        created_at: OffsetDateTime::now_utc(),
    })
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let worker = OutboxWorker::new(db.clone(), 30, 50);
    let handler: Arc<dyn cablepilot_core::services::OutboxHandler> =
        Arc::new(AuditOutboxHandler::new(db.clone()));
    assert_eq!(
        worker
            .run_once(actor.tenant_id, handler.clone())
            .await
            .unwrap(),
        1
    );
    assert_eq!(worker.run_once(actor.tenant_id, handler).await.unwrap(), 0);
    let stats = worker.stats(actor.tenant_id).await.unwrap();
    assert!(stats.published >= 1);
    assert_eq!(stats.pending, 0);
    assert_eq!(stats.retrying, 0);
}

#[tokio::test]
async fn expired_background_job_is_recovered_and_executed_once() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("job-expired.sqlite3");
    let db = Arc::new(SqliteDatabase::open(&path).await.unwrap());
    let setup = SetupService::new(db.clone());
    let company = setup.create_company("后台恢复测试公司").await.unwrap();
    let actor = AuthContext {
        tenant_id: company.tenant_id,
        user_id: uuid::Uuid::new_v4(),
        display_name: "后台恢复测试员".into(),
        permissions: permission::ALL
            .iter()
            .map(|value| value.to_string())
            .collect(),
        authorization: AuthorizationPolicy::unrestricted(),
        team_ids: Vec::new(),
    };
    let service = BackgroundService::new(db.clone());
    let job = service
        .enqueue(
            &actor,
            company.organization_id,
            "test.recover".into(),
            json!({}),
            2,
            30,
        )
        .await
        .unwrap();
    let worker = BackgroundWorker::new(service.clone(), 30);
    assert_eq!(
        worker
            .run_once(actor.tenant_id, "test.recover", 1, Arc::new(SucceedHandler))
            .await
            .unwrap(),
        1
    );
    let pool = sqlx::SqlitePool::connect(path.to_str().unwrap())
        .await
        .unwrap();
    sqlx::query(
        "UPDATE background_jobs SET status = 'running', attempts = 1, lease_token = ?, lease_until = ? WHERE id = ?",
    )
    .bind(uuid::Uuid::new_v4())
    .bind(OffsetDateTime::now_utc() - time::Duration::seconds(1))
    .bind(job.id)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(worker.recover(actor.tenant_id, 10).await.unwrap(), 1);
    let recovered = service
        .get(&actor, company.organization_id, job.id)
        .await
        .unwrap();
    assert_eq!(recovered.status, BackgroundJobStatus::Queued);
    assert!(recovered.lease_token.is_none());
    assert!(recovered.lease_until.is_none());
    assert_eq!(
        worker
            .run_once(actor.tenant_id, "test.recover", 1, Arc::new(SucceedHandler))
            .await
            .unwrap(),
        1
    );
    let finished = service
        .get(&actor, company.organization_id, job.id)
        .await
        .unwrap();
    assert_eq!(finished.status, BackgroundJobStatus::Succeeded);
    assert_eq!(finished.attempts, 2);
}

#[tokio::test]
async fn outbox_expired_lease_stops_at_attempt_budget() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("outbox-expired.sqlite3");
    let db = Arc::new(SqliteDatabase::open(&path).await.unwrap());
    let setup = SetupService::new(db.clone());
    let company = setup.create_company("Outbox 恢复测试公司").await.unwrap();
    let event_id = new_id();
    let mut tx = db.begin().await.unwrap();
    tx.append_outbox(&OutboxEvent {
        id: event_id,
        tenant_id: company.tenant_id,
        event_type: "test.expired".into(),
        payload: json!({}),
        created_at: OffsetDateTime::now_utc(),
    })
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let pool = sqlx::SqlitePool::connect(path.to_str().unwrap())
        .await
        .unwrap();
    sqlx::query(
        "UPDATE outbox_events SET attempt_count = 20, lease_token = ?, lease_until = ? WHERE id = ?",
    )
    .bind(uuid::Uuid::new_v4())
    .bind(OffsetDateTime::now_utc() - time::Duration::seconds(1))
    .bind(event_id)
    .execute(&pool)
    .await
    .unwrap();
    let worker = OutboxWorker::new(db.clone(), 30, 50);
    let handler: Arc<dyn cablepilot_core::services::OutboxHandler> =
        Arc::new(AuditOutboxHandler::new(db));
    assert_eq!(
        worker.run_once(company.tenant_id, handler).await.unwrap(),
        0
    );
    let stats = worker.stats(company.tenant_id).await.unwrap();
    assert_eq!(stats.dead_lettered, 1);
    assert_eq!(stats.retrying, 0);
}
