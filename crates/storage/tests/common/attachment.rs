//! SQLite / PostgreSQL 共用的附件服务契约。

use async_trait::async_trait;
use cablepilot_core::domain::attachment::{
    AttachmentObjectKey, AttachmentSourceType, AttachmentVisibility,
};
use cablepilot_core::domain::identity::{permission, AuthContext, AuthorizationPolicy};
use cablepilot_core::domain::ids::new_id;
use cablepilot_core::domain::master::Company;
use cablepilot_core::domain::partner::PartnerType;
use cablepilot_core::domain::purchase::{PurchaseOrder, PurchaseOrderStatus};
use cablepilot_core::domain::sales::{ApprovalStatus, SalesOrder, SalesOrderStatus};
use cablepilot_core::repository::Database;
use cablepilot_core::services::attachment::{
    AttachmentObjectStore, AttachmentService, UploadAttachmentCommand,
};
use cablepilot_core::services::{PartnerService, SetupService};
use cablepilot_core::AppError;
use cablepilot_storage::FileSystemAttachmentStore;
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use uuid::Uuid;

struct CorruptingStore {
    inner: FileSystemAttachmentStore,
    corrupt_reads: AtomicBool,
    fail_publish: AtomicBool,
    skip_publish: AtomicBool,
    staged_writes: AtomicUsize,
    reads: AtomicUsize,
}

#[async_trait]
impl AttachmentObjectStore for CorruptingStore {
    async fn write_staged(&self, key: &AttachmentObjectKey, bytes: &[u8]) -> Result<(), AppError> {
        self.inner.write_staged(key, bytes).await?;
        self.staged_writes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn publish(
        &self,
        staged_key: &AttachmentObjectKey,
        object_key: &AttachmentObjectKey,
    ) -> Result<(), AppError> {
        if self.fail_publish.load(Ordering::SeqCst) {
            return Err(AppError::Storage("forced publish failure".into()));
        }
        if self.skip_publish.load(Ordering::SeqCst) {
            return Ok(());
        }
        self.inner.publish(staged_key, object_key).await
    }

    async fn read(&self, object_key: &AttachmentObjectKey) -> Result<Vec<u8>, AppError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        let mut bytes = self.inner.read(object_key).await?;
        if self.corrupt_reads.load(Ordering::SeqCst) {
            bytes.push(b'X');
        }
        Ok(bytes)
    }

    async fn delete_staged(&self, key: &AttachmentObjectKey) -> Result<(), AppError> {
        self.inner.delete_staged(key).await
    }
}

pub async fn attachment_lifecycle_contract(db: Arc<dyn Database>) {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(CorruptingStore {
        inner: FileSystemAttachmentStore::new(dir.path().join("attachments"))
            .await
            .unwrap(),
        corrupt_reads: AtomicBool::new(false),
        fail_publish: AtomicBool::new(false),
        skip_publish: AtomicBool::new(false),
        staged_writes: AtomicUsize::new(0),
        reads: AtomicUsize::new(0),
    });
    let service = AttachmentService::new(db.clone(), store.clone());
    let setup = SetupService::new(db.clone());
    let company = setup.create_company("附件契约公司").await.unwrap();
    let sku = setup
        .create_sku(company.tenant_id, "ATTACH-SKU", "附件商品", false)
        .await
        .unwrap();
    let wrong_org = Uuid::now_v7();
    let warehouse = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
    let partner = PartnerService::new(db.clone())
        .create_partner(
            company.tenant_id,
            "ATTACH-PARTNER",
            PartnerType::Customer,
            "附件来源客户",
            "附件来源客户",
            None,
            None,
            None,
            0,
            rust_decimal::Decimal::ZERO,
        )
        .await
        .unwrap();
    let order = SalesOrder {
        id: new_id(),
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        document_no: "SO-ATTACHMENT".into(),
        customer_id: partner.id,
        warehouse_id: warehouse.id,
        owner_user_id: None,
        team_id: None,
        document_date: "2026-11-25".into(),
        status: SalesOrderStatus::Draft,
        approval_status: ApprovalStatus::NotRequired,
        note: None,
        version: 1,
    };
    let mut tx = db.begin().await.unwrap();
    tx.insert_sales_order(&order, &[]).await.unwrap();
    tx.commit().await.unwrap();
    let purchase_order = PurchaseOrder {
        id: new_id(),
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        document_no: "PO-ATTACHMENT".into(),
        supplier_id: partner.id,
        warehouse_id: warehouse.id,
        document_date: "2026-11-25".into(),
        status: PurchaseOrderStatus::Draft,
        note: None,
        version: 1,
    };
    let mut tx = db.begin().await.unwrap();
    tx.insert_purchase_order(&purchase_order, &[])
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let mut tx = db.begin().await.unwrap();
    for (source_type, source_id) in [
        (AttachmentSourceType::ProductSku, sku.id),
        (AttachmentSourceType::BusinessPartner, partner.id),
        (AttachmentSourceType::SalesOrder, order.id),
        (AttachmentSourceType::PurchaseOrder, purchase_order.id),
    ] {
        assert!(tx
            .attachment_source_exists(
                company.tenant_id,
                company.organization_id,
                source_type,
                source_id,
            )
            .await
            .unwrap());
        assert!(!tx
            .attachment_source_exists(company.tenant_id, wrong_org, source_type, source_id,)
            .await
            .unwrap());
    }
    drop(tx);
    let actor = AuthContext {
        tenant_id: company.tenant_id,
        user_id: Uuid::now_v7(),
        display_name: "附件操作员".into(),
        permissions: vec![permission::SKU_MANAGE.into()],
        authorization: AuthorizationPolicy::unrestricted(),
        team_ids: Vec::new(),
    };
    let colleague = AuthContext {
        user_id: Uuid::now_v7(),
        permissions: actor.permissions.clone(),
        ..actor.clone()
    };
    let content = b"%PDF-1.7\nattachment contract\n%%EOF".to_vec();
    let command = UploadAttachmentCommand {
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        source_type: AttachmentSourceType::ProductSku,
        source_id: sku.id,
        original_name: "spec.pdf".into(),
        declared_mime: "application/pdf".into(),
        visibility: AttachmentVisibility::Private,
        idempotency_key: "attachment-upload".into(),
        actor: actor.clone(),
        content: content.clone(),
    };

    let writes_before = store.staged_writes.load(Ordering::SeqCst);
    // 路径、控制字符、扩展名/MIME 和 magic 都在写对象前拒绝。
    for name in ["../spec.pdf", "..\\spec.pdf", "spec\n.pdf", "spec.pdf:evil"] {
        let mut invalid = command.clone();
        invalid.original_name = name.into();
        invalid.idempotency_key = Uuid::now_v7().to_string();
        assert!(matches!(
            service.upload(invalid).await,
            Err(AppError::Domain(_))
        ));
    }
    let mut invalid = command.clone();
    invalid.declared_mime = "image/png".into();
    invalid.idempotency_key = Uuid::now_v7().to_string();
    assert!(service.upload(invalid).await.is_err());
    let mut invalid = command.clone();
    invalid.content = b"not pdf".to_vec();
    invalid.idempotency_key = Uuid::now_v7().to_string();
    assert!(service.upload(invalid).await.is_err());
    let mut missing = command.clone();
    missing.source_id = Uuid::now_v7();
    missing.idempotency_key = "attachment-missing-source".into();
    assert!(matches!(
        service.upload(missing).await,
        Err(AppError::NotFound(_))
    ));
    let mut wrong_organization = command.clone();
    wrong_organization.organization_id = wrong_org;
    wrong_organization.idempotency_key = "attachment-wrong-organization".into();
    assert!(matches!(
        service.upload(wrong_organization).await,
        Err(AppError::NotFound(_))
    ));
    assert_eq!(store.staged_writes.load(Ordering::SeqCst), writes_before);
    assert!(std::fs::read_dir(dir.path().join("attachments/staging"))
        .unwrap()
        .next()
        .is_none());

    let uploaded = service.upload(command.clone()).await.unwrap();
    assert!(uploaded.object_key.is_object());
    assert_eq!(uploaded.size_bytes, content.len() as u64);
    assert_eq!(uploaded.sha256, hex::encode(Sha256::digest(&content)));
    assert_eq!(uploaded.acl.visibility, AttachmentVisibility::Private);
    let replay = service.upload(command.clone()).await.unwrap();
    assert_eq!(replay, uploaded);
    assert_eq!(
        store.staged_writes.load(Ordering::SeqCst),
        writes_before + 1,
        "幂等重放不得再次写暂存对象"
    );
    assert!(std::fs::read_dir(dir.path().join("attachments/staging"))
        .unwrap()
        .next()
        .is_none());
    let mut conflict = command.clone();
    conflict.content.push(b'X');
    assert!(matches!(
        service.upload(conflict).await,
        Err(AppError::Conflict(_))
    ));
    assert_eq!(
        store.staged_writes.load(Ordering::SeqCst),
        writes_before + 1,
        "幂等冲突不得写暂存对象"
    );

    // 列表、下载均带组织和 ACL 过滤；跨租户统一 NotFound，不读取对象。
    assert_eq!(
        service
            .list(
                company.tenant_id,
                company.organization_id,
                AttachmentSourceType::ProductSku,
                sku.id,
                &actor,
            )
            .await
            .unwrap(),
        vec![uploaded.clone()]
    );
    assert!(service
        .list(
            company.tenant_id,
            company.organization_id,
            AttachmentSourceType::ProductSku,
            sku.id,
            &colleague,
        )
        .await
        .unwrap()
        .is_empty());
    let reads_before_denied = store.reads.load(Ordering::SeqCst);
    let denied = AuthContext {
        permissions: vec![],
        ..actor.clone()
    };
    assert!(matches!(
        service
            .download(
                company.tenant_id,
                company.organization_id,
                uploaded.id,
                &denied,
            )
            .await,
        Err(AppError::Forbidden(_))
    ));
    assert!(matches!(
        service
            .download(company.tenant_id, wrong_org, uploaded.id, &actor)
            .await,
        Err(AppError::NotFound(_))
    ));
    let other_company = Company {
        tenant_id: Uuid::now_v7(),
        organization_id: Uuid::now_v7(),
        name: "另一租户".into(),
    };
    let mut tx = db.begin().await.unwrap();
    tx.insert_company(&other_company).await.unwrap();
    tx.commit().await.unwrap();
    let other_actor = AuthContext {
        tenant_id: other_company.tenant_id,
        ..actor.clone()
    };
    assert!(matches!(
        service
            .download(
                other_company.tenant_id,
                other_company.organization_id,
                uploaded.id,
                &other_actor,
            )
            .await,
        Err(AppError::NotFound(_))
    ));
    assert_eq!(
        store.reads.load(Ordering::SeqCst),
        reads_before_denied,
        "越权或越界读取不得接触对象存储"
    );
    let mut tx = db.begin().await.unwrap();
    for (source_type, source_id) in [
        (AttachmentSourceType::ProductSku, sku.id),
        (AttachmentSourceType::BusinessPartner, partner.id),
        (AttachmentSourceType::SalesOrder, order.id),
        (AttachmentSourceType::PurchaseOrder, purchase_order.id),
    ] {
        assert!(!tx
            .attachment_source_exists(
                other_company.tenant_id,
                other_company.organization_id,
                source_type,
                source_id,
            )
            .await
            .unwrap());
    }
    drop(tx);
    let writes_before_cross_tenant = store.staged_writes.load(Ordering::SeqCst);
    let mut cross_tenant = command.clone();
    cross_tenant.tenant_id = other_company.tenant_id;
    cross_tenant.organization_id = other_company.organization_id;
    cross_tenant.actor = other_actor;
    cross_tenant.idempotency_key = "attachment-cross-tenant".into();
    assert!(matches!(
        service.upload(cross_tenant).await,
        Err(AppError::NotFound(_))
    ));
    assert_eq!(
        store.staged_writes.load(Ordering::SeqCst),
        writes_before_cross_tenant
    );

    for (visibility, key) in [
        (
            AttachmentVisibility::Organization,
            "attachment-organization",
        ),
        (AttachmentVisibility::Tenant, "attachment-tenant"),
    ] {
        let mut shared = command.clone();
        shared.visibility = visibility;
        shared.idempotency_key = key.into();
        let attachment = service.upload(shared).await.unwrap();
        assert!(service
            .list(
                company.tenant_id,
                company.organization_id,
                AttachmentSourceType::ProductSku,
                sku.id,
                &colleague,
            )
            .await
            .unwrap()
            .contains(&attachment));
        assert!(matches!(
            service
                .get(company.tenant_id, wrong_org, attachment.id, &colleague)
                .await,
            Err(AppError::NotFound(_))
        ));
    }

    let downloaded = service
        .download(
            company.tenant_id,
            company.organization_id,
            uploaded.id,
            &actor,
        )
        .await
        .unwrap();
    assert_eq!(downloaded.bytes, content);
    let verified = service
        .verify_hash(
            company.tenant_id,
            company.organization_id,
            uploaded.id,
            Some(&uploaded.sha256),
            &actor,
        )
        .await
        .unwrap();
    assert!(verified.matches);
    let mismatch = service
        .verify_hash(
            company.tenant_id,
            company.organization_id,
            uploaded.id,
            Some(&"0".repeat(64)),
            &actor,
        )
        .await
        .unwrap();
    assert!(!mismatch.matches);

    // 对象被篡改后，下载不返回任何字节；迁移哈希核对返回 matches=false。
    store.corrupt_reads.store(true, Ordering::SeqCst);
    assert!(matches!(
        service
            .download(
                company.tenant_id,
                company.organization_id,
                uploaded.id,
                &actor,
            )
            .await,
        Err(AppError::Validation(_))
    ));
    let corrupt = service
        .verify_hash(
            company.tenant_id,
            company.organization_id,
            uploaded.id,
            Some(&uploaded.sha256),
            &actor,
        )
        .await
        .unwrap();
    assert!(!corrupt.matches);
    assert_ne!(corrupt.actual_sha256, uploaded.sha256);

    // 发布失败必须回滚元数据/审计/幂等并清理暂存；同键随后可以重新执行。
    store.corrupt_reads.store(false, Ordering::SeqCst);
    let attachments_before_failures = db
        .list_attachments(
            company.tenant_id,
            company.organization_id,
            AttachmentSourceType::ProductSku,
            sku.id,
        )
        .await
        .unwrap()
        .len();
    let mut publish_failure = command.clone();
    publish_failure.idempotency_key = "attachment-publish-failure".into();
    store.fail_publish.store(true, Ordering::SeqCst);
    assert!(matches!(
        service.upload(publish_failure.clone()).await,
        Err(AppError::Storage(_))
    ));
    assert_eq!(
        db.list_attachments(
            company.tenant_id,
            company.organization_id,
            AttachmentSourceType::ProductSku,
            sku.id,
        )
        .await
        .unwrap()
        .len(),
        attachments_before_failures
    );
    assert!(std::fs::read_dir(dir.path().join("attachments/staging"))
        .unwrap()
        .next()
        .is_none());
    store.fail_publish.store(false, Ordering::SeqCst);
    service.upload(publish_failure).await.unwrap();

    // 适配器即使错误地“发布成功”但对象不存在，服务也不能提交成功或返回成功。
    let mut missing_object = command.clone();
    missing_object.idempotency_key = "attachment-missing-object".into();
    store.skip_publish.store(true, Ordering::SeqCst);
    assert!(matches!(
        service.upload(missing_object.clone()).await,
        Err(AppError::NotFound(_))
    ));
    assert_eq!(
        db.list_attachments(
            company.tenant_id,
            company.organization_id,
            AttachmentSourceType::ProductSku,
            sku.id,
        )
        .await
        .unwrap()
        .len(),
        attachments_before_failures + 1
    );
    assert!(std::fs::read_dir(dir.path().join("attachments/staging"))
        .unwrap()
        .next()
        .is_none());
    store.skip_publish.store(false, Ordering::SeqCst);
    service.upload(missing_object).await.unwrap();

    let audits = db
        .list_audit_events(company.tenant_id, "attachment", uploaded.id)
        .await
        .unwrap();
    assert_eq!(
        audits
            .iter()
            .filter(|event| event.action == "attachment.uploaded")
            .count(),
        1,
        "幂等重放不得重复审计"
    );
    assert_eq!(
        audits
            .iter()
            .filter(|event| event.action == "attachment.downloaded")
            .count(),
        1
    );
    assert_eq!(
        audits
            .iter()
            .filter(|event| event.action == "attachment.hash_verified")
            .count(),
        3
    );
    assert_eq!(
        db.list_outbox_events(company.tenant_id, "attachment.uploaded")
            .await
            .unwrap()
            .len(),
        5,
        "失败上传和幂等重放不得产生 Outbox 事件"
    );
    assert_eq!(
        db.list_outbox_events(company.tenant_id, "attachment.downloaded")
            .await
            .unwrap()
            .len(),
        1
    );
}
