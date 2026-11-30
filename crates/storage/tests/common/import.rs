//! 导入任务的双库契约：幂等上传、扫描映射、逐行校验、原子提交、取消和审计。

use super::{AppError, Database};
use cablepilot_core::domain::identity::{permission, AuthContext, AuthorizationPolicy};
use cablepilot_core::domain::ids::{OrganizationId, TenantId, UserId};
use cablepilot_core::domain::import::{ImportMapping, ImportRowStatus, ImportStatus, ImportTarget};
use cablepilot_core::domain::master::Sku;
use cablepilot_core::services::{ImportService, SetupService};
use std::sync::Arc;

fn actor(tenant_id: TenantId, user_id: UserId) -> AuthContext {
    AuthContext {
        tenant_id,
        user_id,
        display_name: "导入测试员".into(),
        permissions: permission::ALL
            .iter()
            .map(|value| value.to_string())
            .collect(),
        authorization: AuthorizationPolicy::unrestricted(),
        team_ids: Vec::new(),
    }
}

async fn upload(
    service: &ImportService,
    actor: &AuthContext,
    organization_id: OrganizationId,
    key: &str,
    content: &str,
) -> cablepilot_core::domain::import::ImportJob {
    service
        .upload(
            actor,
            organization_id,
            ImportTarget::Sku,
            "skus.csv".into(),
            "text/csv".into(),
            content.as_bytes().to_vec(),
            key,
        )
        .await
        .unwrap()
}

pub async fn import_lifecycle_contract(db: Arc<dyn Database>) {
    let setup = SetupService::new(db.clone());
    let service = ImportService::new(db.clone());
    let company = setup.create_company("导入测试公司").await.unwrap();
    let organization_id = company.organization_id;
    let creator = actor(company.tenant_id, UserId::new_v4());
    let operator = actor(company.tenant_id, UserId::new_v4());
    let csv = "商品编码,商品名称,盘号管理\nIMPORT-001,导入商品一,是\n\nIMPORT-DUP,重复行,false\nIMPORT-DUP,重复行二,0\nEXISTING,已有商品,true\n,缺少编码,false\nIMPORT-BOOL,布尔错误,也许\n";
    let first = upload(&service, &creator, organization_id, "import-1", csv).await;
    let replay = upload(&service, &creator, organization_id, "import-1", csv).await;
    assert_eq!(first.id, replay.id);
    assert_eq!(first.batch_id, replay.batch_id);
    assert_eq!(
        service
            .list(&creator, organization_id, None, None, 100)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(service
        .list(&creator, organization_id, None, None, 100)
        .await
        .unwrap()[0]
        .file_content
        .is_empty());

    let scanned = service
        .scan(&operator, organization_id, first.id)
        .await
        .unwrap();
    assert_eq!(scanned.status, ImportStatus::PreviewReady);
    assert_eq!(scanned.total_rows, 6);
    assert_eq!(scanned.source_headers, ["商品编码", "商品名称", "盘号管理"]);
    let pending = service
        .rows(&operator, organization_id, first.id, 100, 0)
        .await
        .unwrap();
    assert_eq!(
        pending.iter().map(|row| row.row_no).collect::<Vec<_>>(),
        [2, 4, 5, 6, 7, 8]
    );
    assert!(pending
        .iter()
        .all(|row| row.status == ImportRowStatus::Pending));

    let custom = ImportMapping {
        template_version: 1,
        columns: [
            ("name", "商品名称"),
            ("code", "商品编码"),
            ("reel_tracked", "盘号管理"),
        ]
        .into_iter()
        .map(|(field, header)| (field.into(), header.into()))
        .collect(),
    };
    assert_eq!(
        service
            .map(&operator, organization_id, first.id, custom)
            .await
            .unwrap()
            .status,
        ImportStatus::PreviewReady
    );
    setup
        .create_sku(company.tenant_id, "EXISTING", "已有商品", true)
        .await
        .unwrap();
    let validated = service
        .validate(&operator, organization_id, first.id)
        .await
        .unwrap();
    assert_eq!(validated.status, ImportStatus::ReadyToCommit);
    assert_eq!((validated.valid_rows, validated.invalid_rows), (1, 5));
    let rows = service
        .rows(&operator, organization_id, first.id, 100, 0)
        .await
        .unwrap();
    let valid = rows
        .iter()
        .find(|row| row.business_key == "IMPORT-001")
        .unwrap();
    assert_eq!(valid.status, ImportRowStatus::Valid);
    assert_eq!(valid.values["raw"]["商品编码"], "IMPORT-001");
    assert_eq!(valid.values["mapped"]["code"], "IMPORT-001");
    assert!(rows
        .iter()
        .filter(|row| row.business_key == "IMPORT-DUP")
        .any(|row| row
            .errors
            .iter()
            .any(|error| error.code == "DUPLICATE_IN_FILE")));
    assert!(rows
        .iter()
        .filter(|row| row.business_key == "IMPORT-BOOL")
        .any(|row| row
            .errors
            .iter()
            .any(|error| error.code == "INVALID_BOOLEAN")));

    let committed = service
        .commit(&operator, organization_id, first.id)
        .await
        .unwrap();
    assert_eq!(committed.status, ImportStatus::Completed);
    assert_eq!(committed.committed_rows, 1);
    assert_eq!(
        setup
            .get_sku(
                company.tenant_id,
                service
                    .rows(&operator, organization_id, first.id, 100, 0)
                    .await
                    .unwrap()
                    .iter()
                    .find(|row| row.business_key == "IMPORT-001")
                    .unwrap()
                    .entity_id
                    .unwrap()
            )
            .await
            .unwrap()
            .code,
        "IMPORT-001"
    );
    assert!(matches!(
        service.commit(&operator, organization_id, first.id).await,
        Err(AppError::Conflict(_))
    ));
    let audit = db
        .list_audit_events(company.tenant_id, "import_job", first.id)
        .await
        .unwrap();
    assert!(audit
        .iter()
        .any(|event| event.action == "import.uploaded"
            && event.actor_user_id == Some(creator.user_id)));
    assert!(audit
        .iter()
        .any(|event| event.action == "import.completed"
            && event.actor_user_id == Some(operator.user_id)));

    let race = upload(
        &service,
        &operator,
        organization_id,
        "import-race",
        "商品编码,商品名称,盘号管理\nRACE-001,并发商品,false\n",
    )
    .await;
    service
        .scan(&operator, organization_id, race.id)
        .await
        .unwrap();
    service
        .validate(&operator, organization_id, race.id)
        .await
        .unwrap();
    setup
        .create_sku(company.tenant_id, "RACE-001", "并发创建的商品", true)
        .await
        .unwrap();
    let partial = service
        .commit(&operator, organization_id, race.id)
        .await
        .unwrap();
    assert_eq!(partial.status, ImportStatus::PartiallyRejected);
    assert_eq!((partial.committed_rows, partial.rejected_rows), (0, 1));

    let cancelled = upload(
        &service,
        &operator,
        organization_id,
        "import-cancel",
        "商品编码,商品名称,盘号管理\nCANCEL-001,待取消,false\n",
    )
    .await;
    assert_eq!(
        service
            .cancel(&operator, organization_id, cancelled.id)
            .await
            .unwrap()
            .status,
        ImportStatus::Cancelled
    );
    assert!(matches!(
        service.scan(&operator, organization_id, cancelled.id).await,
        Err(AppError::Conflict(_))
    ));

    let invalid = upload(
        &service,
        &operator,
        organization_id,
        "import-invalid",
        "商品编码,商品名称,盘号管理\nBAD-001,错误布尔,maybe\n",
    )
    .await;
    service
        .scan(&operator, organization_id, invalid.id)
        .await
        .unwrap();
    assert!(matches!(
        service
            .validate(&operator, organization_id, invalid.id)
            .await,
        Err(AppError::Validation(_))
    ));
    let failed = service
        .get(&operator, organization_id, invalid.id)
        .await
        .unwrap();
    assert_eq!(failed.status, ImportStatus::Failed);
    assert_eq!(failed.error_code.as_deref(), Some("IMPORT_NO_VALID_ROWS"));
    assert!(!failed.retryable);

    let bad_file = service
        .upload(
            &operator,
            organization_id,
            ImportTarget::Sku,
            "bad.csv".into(),
            "text/csv".into(),
            b"code,name\0bad".to_vec(),
            "import-bad-file",
        )
        .await;
    assert!(matches!(bad_file, Err(AppError::Validation(_))));
    assert!(matches!(
        service
            .get(&operator, OrganizationId::new_v4(), first.id)
            .await,
        Err(AppError::NotFound(_))
    ));

    let mut batch_csv = String::from("商品编码,商品名称,盘号管理\n");
    for index in 0..501 {
        std::fmt::write(
            &mut batch_csv,
            format_args!("BATCH-{index:04},批量商品 {index},false\n"),
        )
        .unwrap();
    }
    let batch = upload(
        &service,
        &operator,
        organization_id,
        "import-batch",
        &batch_csv,
    )
    .await;
    service
        .scan(&operator, organization_id, batch.id)
        .await
        .unwrap();
    service
        .validate(&operator, organization_id, batch.id)
        .await
        .unwrap();
    let completed_batch = service
        .commit(&operator, organization_id, batch.id)
        .await
        .unwrap();
    assert_eq!(completed_batch.status, ImportStatus::Completed);
    assert_eq!(completed_batch.committed_rows, 501);
    assert!(completed_batch.version > batch.version + 5);

    let mut tx = db.begin().await.unwrap();
    let _ = tx
        .insert_sku_if_absent(
            &Sku::new(
                company.tenant_id,
                "CONFLICT-SAFE".into(),
                "冲突安全".into(),
                false,
            )
            .unwrap(),
        )
        .await
        .unwrap();
    assert!(!tx
        .insert_sku_if_absent(
            &Sku::new(
                company.tenant_id,
                "CONFLICT-SAFE".into(),
                "冲突安全".into(),
                false
            )
            .unwrap()
        )
        .await
        .unwrap());
    tx.commit().await.unwrap();
}
