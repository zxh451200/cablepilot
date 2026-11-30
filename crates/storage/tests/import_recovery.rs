use cablepilot_core::domain::identity::{permission, AuthContext, AuthorizationPolicy};
use cablepilot_core::domain::ids::OrganizationId;
use cablepilot_core::domain::import::{ImportStatus, ImportTarget};
use cablepilot_core::repository::Database;
use cablepilot_core::services::{ImportService, SetupService};
use cablepilot_storage::SqliteDatabase;
use std::sync::Arc;

#[tokio::test]
async fn failed_second_batch_can_retry_without_duplicate_skus() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("import-recovery.sqlite3");
    let db = Arc::new(SqliteDatabase::open(&path).await.unwrap());
    let setup = SetupService::new(db.clone());
    let company = setup.create_company("导入恢复测试公司").await.unwrap();
    let actor = AuthContext {
        tenant_id: company.tenant_id,
        user_id: uuid::Uuid::new_v4(),
        display_name: "导入恢复测试员".into(),
        permissions: permission::ALL
            .iter()
            .map(|value| value.to_string())
            .collect(),
        authorization: AuthorizationPolicy::unrestricted(),
        team_ids: Vec::new(),
    };
    let service = ImportService::new(db.clone());
    let mut csv = String::from("商品编码,商品名称,盘号管理\n");
    for index in 0..501 {
        std::fmt::write(
            &mut csv,
            format_args!("RECOVERY-{index:04},恢复商品 {index},false\n"),
        )
        .unwrap();
    }
    let job = service
        .upload(
            &actor,
            company.organization_id,
            ImportTarget::Sku,
            "recovery.csv".into(),
            "text/csv".into(),
            csv.into_bytes(),
            "import-recovery",
        )
        .await
        .unwrap();
    service
        .scan(&actor, company.organization_id, job.id)
        .await
        .unwrap();
    service
        .validate(&actor, company.organization_id, job.id)
        .await
        .unwrap();
    let pool = sqlx::SqlitePool::connect(path.to_str().unwrap())
        .await
        .unwrap();
    sqlx::query(
        "CREATE TRIGGER fail_recovery_second_batch BEFORE INSERT ON product_skus \
         WHEN NEW.code = 'RECOVERY-0500' BEGIN SELECT RAISE(ABORT, 'forced batch failure'); END",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert!(service
        .commit(&actor, company.organization_id, job.id)
        .await
        .is_err());
    let failed = service
        .get(&actor, company.organization_id, job.id)
        .await
        .unwrap();
    assert_eq!(failed.status, ImportStatus::Failed);
    assert!(failed.retryable);
    assert_eq!(failed.committed_rows, 500);
    assert_eq!(
        db.list_skus(company.tenant_id)
            .await
            .unwrap()
            .iter()
            .filter(|sku| sku.code.starts_with("RECOVERY-"))
            .count(),
        500
    );
    sqlx::query("DROP TRIGGER fail_recovery_second_batch")
        .execute(&pool)
        .await
        .unwrap();
    let completed = service
        .retry(&actor, company.organization_id, job.id)
        .await
        .unwrap();
    assert_eq!(completed.status, ImportStatus::Completed);
    assert_eq!(completed.committed_rows, 501);
    assert_eq!(
        db.list_skus(company.tenant_id)
            .await
            .unwrap()
            .iter()
            .filter(|sku| sku.code.starts_with("RECOVERY-"))
            .count(),
        501
    );
    assert_eq!(
        db.list_outbox_events(company.tenant_id, "sku.created")
            .await
            .unwrap()
            .iter()
            .filter(|event| event.payload["import_job_id"] == job.id.to_string())
            .count(),
        501
    );
    assert!(matches!(
        service.get(&actor, OrganizationId::new_v4(), job.id).await,
        Err(cablepilot_core::AppError::NotFound(_))
    ));
}
