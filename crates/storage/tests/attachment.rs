//! 附件专用集成测试：真实 SQLite 执行双库共享契约，并覆盖数据库提交失败。

#[path = "common/attachment.rs"]
mod attachment_contract;

use cablepilot_core::domain::attachment::{AttachmentSourceType, AttachmentVisibility};
use cablepilot_core::domain::identity::{permission, AuthContext, AuthorizationPolicy};
use cablepilot_core::repository::Database;
use cablepilot_core::services::attachment::{AttachmentService, UploadAttachmentCommand};
use cablepilot_core::services::SetupService;
use cablepilot_core::AppError;
use cablepilot_storage::{FileSystemAttachmentStore, SqliteDatabase};
use std::sync::Arc;
use uuid::Uuid;

#[tokio::test]
async fn attachment_lifecycle_sqlite() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    attachment_contract::attachment_lifecycle_contract(Arc::new(db)).await;
}

#[tokio::test]
async fn attachment_commit_failure_rolls_back_database_and_leaves_only_unreachable_object() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("attachment-commit.db");
    let objects = dir.path().join("objects");
    let db = Arc::new(SqliteDatabase::open(&path).await.unwrap());
    let service = AttachmentService::new(
        db.clone(),
        Arc::new(FileSystemAttachmentStore::new(&objects).await.unwrap()),
    );
    let setup = SetupService::new(db.clone());
    let company = setup.create_company("附件提交失败公司").await.unwrap();
    let sku = setup
        .create_sku(company.tenant_id, "ATTACH-COMMIT", "提交失败商品", false)
        .await
        .unwrap();
    let command = UploadAttachmentCommand {
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        source_type: AttachmentSourceType::ProductSku,
        source_id: sku.id,
        original_name: "commit.pdf".into(),
        declared_mime: "application/pdf".into(),
        visibility: AttachmentVisibility::Private,
        idempotency_key: "attachment-commit-failure".into(),
        actor: AuthContext {
            tenant_id: company.tenant_id,
            user_id: Uuid::now_v7(),
            display_name: "提交失败测试".into(),
            permissions: vec![permission::SKU_MANAGE.into()],
            authorization: AuthorizationPolicy::unrestricted(),
            team_ids: Vec::new(),
        },
        content: b"%PDF-1.7\ncommit failure".to_vec(),
    };

    let raw = sqlx::SqlitePool::connect(&format!("sqlite://{}", path.display()))
        .await
        .unwrap();
    // 延迟外键让 INSERT/审计/幂等都成功，仅在 COMMIT 时失败，真实覆盖 publish 后的提交边界。
    sqlx::raw_sql(
        r#"
        CREATE TABLE attachment_commit_guard (
            id BLOB PRIMARY KEY,
            missing_tenant_id BLOB NOT NULL REFERENCES tenants(id)
                DEFERRABLE INITIALLY DEFERRED
        );
        CREATE TRIGGER force_attachment_commit_failure AFTER INSERT ON attachments
        BEGIN
            INSERT INTO attachment_commit_guard (id, missing_tenant_id)
            VALUES (NEW.id, randomblob(16));
        END;
        "#,
    )
    .execute(&raw)
    .await
    .unwrap();

    assert!(matches!(
        service.upload(command.clone()).await,
        Err(AppError::Storage(_))
    ));
    assert!(db
        .list_attachments(
            company.tenant_id,
            company.organization_id,
            AttachmentSourceType::ProductSku,
            sku.id,
        )
        .await
        .unwrap()
        .is_empty());
    let claimed: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM idempotency_keys WHERE tenant_id = ? AND key = ?")
            .bind(company.tenant_id)
            .bind(&command.idempotency_key)
            .fetch_one(&raw)
            .await
            .unwrap();
    assert_eq!(claimed, 0);
    let uploaded_audits: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM audit_events WHERE action = 'attachment.uploaded'",
    )
    .fetch_one(&raw)
    .await
    .unwrap();
    assert_eq!(uploaded_audits, 0);
    let uploaded_outbox: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM outbox_events WHERE event_type = 'attachment.uploaded'",
    )
    .fetch_one(&raw)
    .await
    .unwrap();
    assert_eq!(uploaded_outbox, 0);
    assert_eq!(
        std::fs::read_dir(objects.join("staging")).unwrap().count(),
        0
    );
    assert_eq!(
        std::fs::read_dir(objects.join("objects")).unwrap().count(),
        1,
        "提交失败允许留下不可寻址孤儿，但不能暴露元数据"
    );

    sqlx::raw_sql(
        "DROP TRIGGER force_attachment_commit_failure;\
         DROP TABLE attachment_commit_guard;",
    )
    .execute(&raw)
    .await
    .unwrap();
    let uploaded = service.upload(command).await.unwrap();
    assert!(uploaded.object_key.is_object());
    assert_eq!(
        db.list_attachments(
            company.tenant_id,
            company.organization_id,
            AttachmentSourceType::ProductSku,
            sku.id,
        )
        .await
        .unwrap(),
        vec![uploaded]
    );
    assert_eq!(
        std::fs::read_dir(objects.join("objects")).unwrap().count(),
        2,
        "重试必须使用新对象键，不得覆盖或删除孤儿对象"
    );
    raw.close().await;
}
