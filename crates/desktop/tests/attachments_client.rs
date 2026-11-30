//! 附件桌面后端回归：Solo 直调 AttachmentService，Business 走真实 Axum HTTP。

use cablepilot_core::ai::AiToolRegistry;
use cablepilot_core::domain::attachment::{
    AttachmentSourceType, AttachmentVisibility, MAX_ATTACHMENT_BYTES,
};
use cablepilot_core::domain::identity::{permission, AuthContext};
use cablepilot_core::domain::reel::QualityStatus;
use cablepilot_core::export::ExportService;
use cablepilot_core::services::{
    AttachmentService, FinanceService, FulfillmentService, IdentityService, InventoryService,
    PartnerService, PurchaseService, QualityService, SalesService, SetupService,
};
use cablepilot_desktop::backend::{
    BusinessBackend, CreateOrderInput, CreatePartnerInput, CreateQuoteInput, CreateQuoteLineInput,
    CreateReceiptInput, CreateReceiptLineInput, CreateSalesOrderInput, ReceiveInput, ServerConfig,
    SoloBackend, SubmitQualityInput, UploadAttachmentInput, WorkspaceBackend,
};
use cablepilot_server::state::AppState;
use sha2::{Digest, Sha256};
use std::sync::Arc;

const TOKEN: &str = "attachment-client-token-0123456789abcdef0123456789abcdef";

async fn business_backend(object_root: std::path::PathBuf) -> BusinessBackend {
    let db = Arc::new(
        cablepilot_storage::SqliteDatabase::open_in_memory()
            .await
            .unwrap(),
    );
    let setup = SetupService::new(db.clone());
    let company = setup.create_company("附件客户端测试公司").await.unwrap();
    let store = cablepilot_storage::FileSystemAttachmentStore::new(object_root)
        .await
        .unwrap();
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
        attachments: AttachmentService::new(db.clone(), Arc::new(store)),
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
            permissions: permission::ALL
                .iter()
                .map(|item| item.to_string())
                .collect(),
            authorization: cablepilot_core::domain::identity::AuthorizationPolicy::unrestricted(),
            team_ids: Vec::new(),
        },
    };
    let database: Arc<dyn cablepilot_core::repository::Database> = db.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let router = cablepilot_server::routes::router(state).layer(axum::Extension(database));
        if let Err(error) = axum::serve(listener, router).await {
            eprintln!("CablePilot attachment test server stopped: {error}");
        }
    });
    BusinessBackend::new(ServerConfig {
        server_url: format!("http://{address}"),
        api_token: TOKEN.into(),
    })
}

fn upload_input(sku_id: uuid::Uuid, content: Vec<u8>, key: &str) -> UploadAttachmentInput {
    upload_input_for(AttachmentSourceType::ProductSku, sku_id, content, key)
}

fn upload_input_for(
    source_type: AttachmentSourceType,
    source_id: uuid::Uuid,
    content: Vec<u8>,
    key: &str,
) -> UploadAttachmentInput {
    UploadAttachmentInput {
        source_type,
        source_id,
        original_name: "电缆图纸.pdf".into(),
        declared_mime: "application/pdf".into(),
        visibility: AttachmentVisibility::Organization,
        idempotency_key: key.into(),
        content,
    }
}

async fn exercise_attachment_lifecycle(backend: Arc<dyn WorkspaceBackend>) {
    let sku = backend
        .create_sku("ATTACH-CLIENT-50", "附件测试电缆", true)
        .await
        .unwrap();
    assert!(backend
        .list_attachments(AttachmentSourceType::ProductSku, sku.id)
        .await
        .unwrap()
        .is_empty());

    // 含非 UTF-8 字节，确保 HTTP 下载走原始字节而不是 JSON 文本。
    let content = b"%PDF-1.7\n\x00\x01\x80\xff\nattachment-client".to_vec();
    let expected_hash = hex::encode(Sha256::digest(&content));
    let request = upload_input(sku.id, content.clone(), "attachment-upload-50");
    let uploaded = backend.upload_attachment(request.clone()).await.unwrap();
    assert_eq!(uploaded.source_id, sku.id);
    assert_eq!(uploaded.original_name, "电缆图纸.pdf");
    assert_eq!(uploaded.sha256, expected_hash);
    assert_eq!(uploaded.size_bytes, content.len() as u64);

    let listed = backend
        .list_attachments(AttachmentSourceType::ProductSku, sku.id)
        .await
        .unwrap();
    assert_eq!(listed, vec![uploaded.clone()]);

    let downloaded = backend.download_attachment(uploaded.id).await.unwrap();
    assert_eq!(downloaded.attachment, uploaded);
    assert_eq!(downloaded.bytes, content);

    let matched = backend
        .verify_attachment_hash(uploaded.id, Some(&expected_hash))
        .await
        .unwrap();
    assert!(matched.matches);
    assert_eq!(matched.expected_sha256, expected_hash);
    assert_eq!(matched.actual_sha256, expected_hash);

    let metadata_match = backend
        .verify_attachment_hash(uploaded.id, None)
        .await
        .unwrap();
    assert!(metadata_match.matches);

    let mismatched = backend
        .verify_attachment_hash(uploaded.id, Some(&"0".repeat(64)))
        .await
        .unwrap();
    assert!(!mismatched.matches);
    assert_eq!(mismatched.expected_sha256, "0".repeat(64));
    assert_eq!(mismatched.actual_sha256, expected_hash);

    // 完整请求重放返回同一附件，不会生成第二个对象或元数据行。
    assert_eq!(
        backend.upload_attachment(request.clone()).await.unwrap(),
        uploaded
    );
    assert_eq!(
        backend
            .list_attachments(AttachmentSourceType::ProductSku, sku.id)
            .await
            .unwrap(),
        vec![uploaded.clone()]
    );

    let mut changed = request;
    changed.content = b"%PDF-1.7\nchanged-content".to_vec();
    assert!(matches!(
        backend.upload_attachment(changed).await,
        Err(cablepilot_core::AppError::Conflict(_))
    ));
    assert_eq!(
        backend
            .list_attachments(AttachmentSourceType::ProductSku, sku.id)
            .await
            .unwrap(),
        vec![uploaded]
    );

    // 同一通用 Backend 契约覆盖所有通用面板来源；销售交付仍由物流凭证专用流程验证。
    let partner = backend
        .create_partner(CreatePartnerInput {
            partner_code: "ATTACH-BOTH".into(),
            partner_type: cablepilot_core::domain::partner::PartnerType::Both,
            legal_name: "附件订单客户供应商".into(),
            display_name: "附件订单伙伴".into(),
            phone: None,
            email: None,
            payment_term_days: 30,
            credit_limit: rust_decimal::Decimal::ZERO,
        })
        .await
        .unwrap();
    let (sales_order, _) = backend
        .create_sales_order(CreateSalesOrderInput {
            customer_id: partner.id,
            team_id: None,
            lines: vec![cablepilot_desktop::backend::CreateSalesOrderLineInput {
                sku_id: sku.id,
                ordered_qty: rust_decimal::Decimal::ONE,
                unit_price: rust_decimal::Decimal::ONE,
            }],
            note: None,
        })
        .await
        .unwrap();
    let (purchase_order, _) = backend
        .create_purchase_order(CreateOrderInput {
            supplier_id: partner.id,
            lines: vec![cablepilot_desktop::backend::CreateOrderLineInput {
                sku_id: sku.id,
                reel_count: 1,
                expected_length_m: rust_decimal::Decimal::ONE,
                unit_cost: rust_decimal::Decimal::ONE,
            }],
            note: None,
        })
        .await
        .unwrap();
    let (quote, _) = backend
        .create_quote(CreateQuoteInput {
            customer_id: partner.id,
            team_id: None,
            lines: vec![CreateQuoteLineInput {
                sku_id: sku.id,
                quoted_qty: rust_decimal::Decimal::ONE,
                unit_price: rust_decimal::Decimal::ONE,
            }],
            valid_until: None,
            note: None,
        })
        .await
        .unwrap();
    let (goods_receipt, _) = backend
        .create_goods_receipt(CreateReceiptInput {
            purchase_order_id: None,
            lines: vec![CreateReceiptLineInput {
                purchase_order_line_id: None,
                sku_id: sku.id,
                reel_code: "ATTACH-GR-001".into(),
                lot_code: None,
                received_length_m: rust_decimal::Decimal::ONE,
                cost_value: rust_decimal::Decimal::ONE,
                quality_status: QualityStatus::Released,
            }],
            note: None,
        })
        .await
        .unwrap();
    let quality_reel = backend
        .receive_reel(ReceiveInput {
            sku_id: sku.id,
            reel_code: "ATTACH-QUALITY-001".into(),
            lot_code: None,
            length_m: rust_decimal::Decimal::ONE,
            cost_value: rust_decimal::Decimal::ONE,
            quality_status: QualityStatus::Released,
        })
        .await
        .unwrap()
        .reel;
    let quality_inspection = backend
        .submit_quality_inspection(SubmitQualityInput {
            reel_id: quality_reel.id,
            reason: "附件来源检查".into(),
            expected_reel_version: quality_reel.version,
            idempotency_key: "attachment-quality-inspection-50".into(),
        })
        .await
        .unwrap()
        .inspection;
    for (source_type, source_id) in [
        (AttachmentSourceType::BusinessPartner, partner.id),
        (AttachmentSourceType::SalesQuote, quote.id),
        (AttachmentSourceType::SalesOrder, sales_order.id),
        (AttachmentSourceType::PurchaseOrder, purchase_order.id),
        (AttachmentSourceType::GoodsReceipt, goods_receipt.id),
        (
            AttachmentSourceType::QualityInspection,
            quality_inspection.id,
        ),
    ] {
        let content = b"%PDF-1.7\norder-attachment".to_vec();
        let request = upload_input_for(
            source_type,
            source_id,
            content.clone(),
            &format!("attachment-{}-50", source_type.as_code()),
        );
        let uploaded = backend.upload_attachment(request.clone()).await.unwrap();
        assert_eq!(uploaded.source_type, source_type);
        assert_eq!(uploaded.source_id, source_id);
        assert_eq!(
            backend
                .list_attachments(source_type, source_id)
                .await
                .unwrap(),
            vec![uploaded.clone()]
        );
        assert_eq!(
            backend
                .download_attachment(uploaded.id)
                .await
                .unwrap()
                .bytes,
            content
        );
        assert_eq!(backend.upload_attachment(request).await.unwrap(), uploaded);
    }

    let missing_source = upload_input(
        uuid::Uuid::new_v4(),
        b"%PDF-1.7\nmissing-source".to_vec(),
        "attachment-missing-source-50",
    );
    assert!(matches!(
        backend.upload_attachment(missing_source).await,
        Err(cablepilot_core::AppError::NotFound(_))
    ));

    // Solo 直接返回 core 校验错误，Business 经 HTTP 返回 422；两者都必须视为确定失败，
    // 不能进入“结果未知” pending_upload 重试状态。
    let before_oversized = backend
        .list_attachments(AttachmentSourceType::ProductSku, sku.id)
        .await
        .unwrap();
    let oversized = upload_input(
        sku.id,
        vec![b' '; (MAX_ATTACHMENT_BYTES + 1) as usize],
        "attachment-oversized-50",
    );
    let error = backend.upload_attachment(oversized).await.unwrap_err();
    assert!(
        matches!(
            &error,
            cablepilot_core::AppError::Validation(_)
                | cablepilot_core::AppError::Domain(
                    cablepilot_core::domain::DomainError::AttachmentValidation(_)
                )
        ),
        "oversized upload must be a definite failure, got {error:?}"
    );
    assert_eq!(
        backend
            .list_attachments(AttachmentSourceType::ProductSku, sku.id)
            .await
            .unwrap(),
        before_oversized
    );
}

#[tokio::test]
async fn solo_attachments_use_core_service_and_configured_object_root() {
    let temp = tempfile::tempdir().unwrap();
    let database = temp.path().join("solo-attachments.sqlite");
    let object_root = database.with_extension("attachments");
    let (backend, _) = SoloBackend::open(&database).await.unwrap();
    exercise_attachment_lifecycle(backend.clone()).await;
    assert!(object_root.join("objects").is_dir());
    assert!(object_root.join("staging").is_dir());
    // TempDir 在断言之后才释放，服务端/数据库整个测试期间都能读取对象。
    drop(backend);
    assert!(temp.path().is_dir());
}

#[tokio::test]
async fn business_attachments_match_real_axum_http_contract() {
    let temp = tempfile::tempdir().unwrap();
    let object_root = temp.path().join("objects");
    let backend = business_backend(object_root.clone()).await;
    exercise_attachment_lifecycle(Arc::new(backend)).await;
    assert!(object_root.join("objects").is_dir());
    assert!(object_root.join("staging").is_dir());
    assert!(temp.path().is_dir());
}
