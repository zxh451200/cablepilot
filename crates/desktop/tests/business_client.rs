//! Business 模式端到端测试：真实 Axum router + `BusinessBackend` HTTP 客户端。
//!
//! 数据库用内存 SQLite（server 的路由只依赖 core 服务，不关心具体数据库）。
//! 覆盖：配对（load）、商品、伙伴、入库、预留、零切、取消预留、整盘出库、追溯、对账，
//! 登录会话签发，以及错误令牌被拒绝。

use cablepilot_core::ai::AiToolRegistry;
use cablepilot_core::domain::identity::{
    permission, AccessEffect, AuthContext, AuthorizationPolicy, DataScopeRule, FieldPermissionRule,
    NewRole, NewUser, ScopeType,
};
use cablepilot_core::domain::ids::new_id;
use cablepilot_core::domain::master::Company;
use cablepilot_core::domain::partner::PartnerType;
use cablepilot_core::domain::purchase::{FinanceDirection, FinanceDocument, FinanceStatus};
use cablepilot_core::domain::quality::QualityDecision;
use cablepilot_core::domain::quantity::Money;
use cablepilot_core::domain::quote::QuoteStatus;
use cablepilot_core::domain::reel::{CableReel, QualityStatus, ReelStatus};
use cablepilot_core::domain::reservation::{ReservationStatus, StockReservation};
use cablepilot_core::domain::sales::{ApprovalStatus, SalesOrderStatus};
use cablepilot_core::export::ExportService;
use cablepilot_core::repository::Database as _;
use cablepilot_core::services::inventory::ReserveReelCommand;
use cablepilot_core::services::{
    AttachmentService, FinanceService, FulfillmentService, IdentityService, InventoryService,
    PartnerService, PurchaseService, QualityService, SalesService, SetupService,
};
use cablepilot_core::AppError;
use cablepilot_desktop::backend::{
    BusinessBackend, CloseTransferInput, ConfirmShipmentSignoffInput, CreatePartnerInput,
    CreateQuoteInput, CreateQuoteLineInput, CreateReceiptInput, CreateReceiptLineInput,
    CreateSalesOrderInput, CreateSalesOrderLineInput, CreateShipmentInput,
    CreateShipmentSignoffInput, CreateTransferInput, CreateTransferLineInput, CutInput,
    DecideQualityInput, DeliverLineInput, LinkShipmentEvidenceInput, NewUserInput,
    OpenShipmentExceptionInput, ReceiveInput, ReceiveTransferLineInput,
    RecordShipmentTrackingInput, ReleaseLegacyReservationInput, ReleaseReservationInput,
    ReplaceAuthorizationInput, ReserveOrderLineInput, ResolveShipmentExceptionInput, ServerConfig,
    SetReelFrozenInput, ShipmentSignoffLineInput, SubmitQualityInput, TransferOrderAction,
    TransferOrderActionInput, TransferReelInput, UploadAttachmentInput, VoidFinanceDocumentInput,
    WorkspaceBackend,
};
use cablepilot_desktop::workbench::Tab;
use rust_decimal::Decimal;
use std::str::FromStr;
use std::sync::Arc;

const TOKEN: &str = "test-token-0123456789abcdef0123456789abcdef";

fn d(text: &str) -> Decimal {
    Decimal::from_str(text).unwrap()
}

async fn login_token(config: &ServerConfig, name: &str) -> String {
    BusinessBackend::login(&config.server_url, name, "quality-password")
        .await
        .unwrap()
        .token
}

/// 服务端测试装配：内存 SQLite + 默认角色 + 引导管理员，监听随机端口。
async fn spawn_server() -> (ServerConfig, uuid::Uuid, Arc<IdentityService>) {
    let (config, tenant, identity, _db) = spawn_server_with_db().await;
    (config, tenant, identity)
}

async fn spawn_server_with_db() -> (
    ServerConfig,
    uuid::Uuid,
    Arc<IdentityService>,
    Arc<cablepilot_storage::SqliteDatabase>,
) {
    let db = Arc::new(
        cablepilot_storage::SqliteDatabase::open_in_memory()
            .await
            .unwrap(),
    );
    let setup = SetupService::new(db.clone());
    let company = setup.create_company("测试电缆有限公司").await.unwrap();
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
        export_dir: "./exports-test".into(),
        identity: identity.clone(),
        bootstrap_token: Some(Arc::new(TOKEN.to_string())),
        bootstrap_context: AuthContext {
            tenant_id: company.tenant_id,
            user_id: admin.id,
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
        if let Err(error) = axum::serve(listener, router).await {
            eprintln!("CablePilot test server stopped: {error}");
        }
    });
    (
        ServerConfig {
            server_url: format!("http://{addr}"),
            api_token: TOKEN.to_string(),
        },
        company.tenant_id,
        Arc::new(identity),
        db,
    )
}

async fn seed_legacy_http(
    db: Arc<cablepilot_storage::SqliteDatabase>,
    backend: &BusinessBackend,
) -> (Company, CableReel, StockReservation, uuid::Uuid) {
    let data = backend.load().await.unwrap();
    let sku = backend
        .create_sku("SKU-LEGACY-HTTP", "历史无主预留测试盘", true)
        .await
        .unwrap();
    let customer = backend
        .create_partner(CreatePartnerInput {
            partner_code: "CUST-LEGACY-HTTP".into(),
            partner_type: PartnerType::Customer,
            legal_name: "历史预留客户".into(),
            display_name: "历史预留客户".into(),
            phone: None,
            email: None,
            payment_term_days: 0,
            credit_limit: Decimal::ZERO,
        })
        .await
        .unwrap();
    let reel = backend
        .receive_reel(ReceiveInput {
            sku_id: sku.id,
            reel_code: "R-LEGACY-HTTP".into(),
            lot_code: None,
            length_m: d("100"),
            cost_value: d("1000"),
            quality_status: QualityStatus::Released,
        })
        .await
        .unwrap()
        .reel;
    let create_order = || CreateSalesOrderInput {
        customer_id: customer.id,
        team_id: None,
        lines: vec![CreateSalesOrderLineInput {
            sku_id: sku.id,
            ordered_qty: d("20"),
            unit_price: d("10"),
        }],
        note: None,
    };
    let (placeholder_order, _) = backend.create_sales_order(create_order()).await.unwrap();
    let (_, other_order_lines) = backend.create_sales_order(create_order()).await.unwrap();

    let inventory = InventoryService::new(db.clone());
    inventory
        .reserve_reel(ReserveReelCommand {
            tenant_id: data.company.tenant_id,
            organization_id: data.company.organization_id,
            reel_id: reel.id,
            length_m: d("10"),
            order_id: placeholder_order.id,
            idempotency_key: format!("legacy-http-seed-{}", new_id()),
            actor_user_id: None,
        })
        .await
        .unwrap();
    let reservation = StockReservation {
        id: new_id(),
        tenant_id: data.company.tenant_id,
        organization_id: data.company.organization_id,
        source_document_id: placeholder_order.id,
        source_line_id: other_order_lines[0].id,
        sku_id: sku.id,
        warehouse_id: reel.warehouse_id,
        reel_id: Some(reel.id),
        reserved_qty: d("10"),
        fulfilled_qty: Decimal::ZERO,
        released_qty: Decimal::ZERO,
        status: ReservationStatus::Active,
        version: 1,
        allocation_rule: "legacy_reel_reservation".into(),
        algorithm_version: "legacy-v1".into(),
        expires_at: None,
        created_at: time::OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap(),
        released_at: None,
    };
    let mut tx = db.begin().await.unwrap();
    tx.insert_stock_reservation(&reservation).await.unwrap();
    tx.commit().await.unwrap();
    (data.company, reel, reservation, placeholder_order.id)
}

#[tokio::test]
async fn pairing_load_and_full_reel_loop() {
    let (config, _tenant, _identity) = spawn_server().await;
    let backend = BusinessBackend::new(config);

    // 1. 配对：拿到企业、默认仓库和空列表。
    let data = backend.load().await.unwrap();
    assert_eq!(data.company.name, "测试电缆有限公司");
    assert_eq!(data.warehouse.code, "WH01");
    assert!(data.skus.is_empty());
    assert!(data.reels.is_empty());
    assert!(data.partners.is_empty());

    // 2. 建商品 + 客户。
    let sku = backend
        .create_sku("YJV-B-TEST", "YJV 3×120+1×70 0.6/1kV", true)
        .await
        .unwrap();
    assert!(sku.reel_tracked);
    let partner = backend
        .create_partner(CreatePartnerInput {
            partner_code: "CUST-001".into(),
            partner_type: PartnerType::Customer,
            legal_name: "某建筑工程有限公司".into(),
            display_name: "某建筑".into(),
            phone: None,
            email: None,
            payment_term_days: 30,
            credit_limit: d("500000"),
        })
        .await
        .unwrap();
    assert_eq!(partner.display_name, "某建筑");

    // 3. 建真实销售订单并完成审批、确认；后续预留必须归属这张订单和它的行。
    let (order, order_lines) = backend
        .create_sales_order(CreateSalesOrderInput {
            customer_id: partner.id,
            team_id: None,
            lines: vec![CreateSalesOrderLineInput {
                sku_id: sku.id,
                ordered_qty: d("300"),
                unit_price: d("18"),
            }],
            note: Some("真实订单预留闭环".into()),
        })
        .await
        .unwrap();
    let approved = backend
        .approve_sales_order(order.id, order.version)
        .await
        .unwrap();
    let confirmed = backend
        .confirm_sales_order(order.id, approved.version)
        .await
        .unwrap();
    assert_eq!(confirmed.status, SalesOrderStatus::Confirmed);
    let line_id = order_lines[0].id;

    // 4. 入库一盘 300 米。
    let posting = backend
        .receive_reel(ReceiveInput {
            sku_id: sku.id,
            reel_code: "R-BIZ-001".into(),
            lot_code: Some("LOT-1".into()),
            length_m: d("300"),
            cost_value: d("3000"),
            quality_status: QualityStatus::Released,
        })
        .await
        .unwrap();
    let reel_id = posting.reel.id;
    assert_eq!(posting.delivered_m, d("300"));

    // 5. 给真实订单行预留 100 米：可用降到 200。
    let reserved = backend
        .reserve_order_line(ReserveOrderLineInput {
            order_id: order.id,
            line_id,
            reel_id: Some(reel_id),
            quantity: d("100"),
            allocation_rule: "fifo".into(),
        })
        .await
        .unwrap();
    assert_eq!(reserved.source_document_id, order.id);
    assert_eq!(reserved.source_line_id, line_id);
    assert_eq!(reserved.reel_id, Some(reel_id));
    assert_eq!(reserved.reserved_qty, d("100"));
    assert_eq!(reserved.status, ReservationStatus::Active);

    // 6. 零切 150 米（可用之内）：剩 150，可用 50。
    let cut = backend
        .cut_reel(CutInput {
            reel_id,
            planned_length_m: d("150"),
            actual_length_m: d("150"),
            loss_length_m: d("0"),
            tolerance_m: d("0.5"),
        })
        .await
        .unwrap();
    assert_eq!(cut.reel.remaining_length.value(), d("150"));
    assert_eq!(cut.reel.available_length().value(), d("50"));

    // 6. 超出公差：服务器拒绝，错误传回客户端。
    let bad_cut = backend
        .cut_reel(CutInput {
            reel_id,
            planned_length_m: d("50"),
            actual_length_m: d("60"),
            loss_length_m: d("0"),
            tolerance_m: d("0"),
        })
        .await;
    assert!(
        matches!(bad_cut, Err(cablepilot_core::AppError::Conflict(_))),
        "业务错误应是 Conflict：{bad_cut:?}"
    );

    // 8. 按订单 + 预留 ID 释放全部剩余量，并查询订单预留列表。
    let released = backend
        .release_order_reservation(ReleaseReservationInput {
            order_id: order.id,
            reservation_id: reserved.id,
            quantity: d("100"),
            reason: "测试释放真实订单预留".into(),
        })
        .await
        .unwrap();
    assert_eq!(released.released_qty, d("100"));
    assert_eq!(released.remaining(), d("0"));
    assert_eq!(released.status, ReservationStatus::Released);
    let reservations = backend.list_order_reservations(order.id).await.unwrap();
    assert_eq!(reservations.len(), 1);
    assert_eq!(reservations[0].id, reserved.id);
    assert_eq!(reservations[0].source_document_id, order.id);

    // 9. 整盘出库：清空。
    let emptied = backend.issue_whole_reel(reel_id).await.unwrap();
    assert_eq!(emptied.reel.status.as_code(), "empty");

    // 9. 追溯 + 对账。
    let events = backend.reel_history(reel_id).await.unwrap();
    let types: Vec<&str> = events.iter().map(|e| e.event_type.as_str()).collect();
    assert_eq!(
        types,
        vec![
            "received",
            "stock_reserved",
            "cut",
            "stock_reservation_released",
            "issued_whole"
        ]
    );

    let check = backend.reconcile_reel(reel_id).await.unwrap();
    assert!(check.consistent, "{check:?}");

    let data = backend.load().await.unwrap();
    assert_eq!(data.order_reservations.len(), 1);
    assert_eq!(data.order_reservations[0].source_document_id, order.id);
    assert_eq!(
        data.order_reservations[0].status,
        ReservationStatus::Released
    );
}

#[tokio::test]
async fn login_session_and_rejected_tokens() {
    let (config, _tenant, _identity) = spawn_server().await;

    // 1. 引导令牌可以正常工作（配对路径）。
    let admin = BusinessBackend::new(config.clone());
    admin.create_sku("SKU-1", "测试商品", false).await.unwrap();
    let data = admin.load().await.unwrap();
    assert_eq!(data.skus.len(), 1);

    // 2. 错误令牌被拒。
    let bad = BusinessBackend::new(ServerConfig {
        server_url: config.server_url.clone(),
        api_token: "definitely-not-the-right-token-0123456789".to_string(),
    });
    assert!(bad.load().await.is_err());

    // 3. 登录服务：密码错误 / 正确的完整路径 + 权限点断言（独立内存库，建自己的租户）。
    let login_db = Arc::new(
        cablepilot_storage::SqliteDatabase::open_in_memory()
            .await
            .unwrap(),
    );
    let login_setup = SetupService::new(login_db.clone());
    let login_company = login_setup.create_company("登录测试公司").await.unwrap();
    let identity = IdentityService::new(login_db.clone());
    let tenant = login_company.tenant_id;
    identity.seed_default_roles(tenant).await.unwrap();
    identity
        .create_user(
            tenant,
            NewUser {
                login_name: "xiaowang".into(),
                display_name: "小王".into(),
                password: Some("secret-123456".into()),
            },
            &["sales"],
        )
        .await
        .unwrap();
    assert!(identity
        .login(tenant, "xiaowang", "wrong-password")
        .await
        .is_err());
    let (token, context) = identity
        .login(tenant, "xiaowang", "secret-123456")
        .await
        .unwrap();
    assert_eq!(context.display_name, "小王");
    assert!(context.can(permission::SALES_MANAGE));
    assert!(!context.can(permission::ADMIN_MANAGE), "销售不能有管理权限");
    assert!(!token.is_empty());

    // 4. 会话校验：签发后立即可认证。
    assert!(identity.authenticate(&token).await.unwrap().is_some());
}

#[tokio::test]
async fn business_ai_catalog_and_tool_permissions_are_enforced() {
    let (config, tenant, identity) = spawn_server().await;
    identity
        .create_user(
            tenant,
            NewUser {
                login_name: "ai-sales".into(),
                display_name: "AI 销售".into(),
                password: Some("quality-password".into()),
            },
            &["sales"],
        )
        .await
        .unwrap();
    let token = login_token(&config, "ai-sales").await;
    let sales = BusinessBackend::new(ServerConfig {
        server_url: config.server_url,
        api_token: token,
    });

    let catalog = sales.ai_tools().await.unwrap();
    assert_eq!(catalog.len(), AiToolRegistry::catalog().len());
    let finance = catalog
        .iter()
        .find(|tool| tool.name == "finance_overview")
        .unwrap();
    assert_eq!(finance.required_permission, permission::FINANCE_VIEW);

    let inventory = sales
        .invoke_ai_tool("inventory_summary", serde_json::json!({}))
        .await
        .unwrap();
    assert_eq!(inventory.tool, "inventory_summary");
    assert_eq!(inventory.data, serde_json::json!([]));

    let error = sales
        .invoke_ai_tool("finance_overview", serde_json::json!({}))
        .await
        .unwrap_err();
    assert!(matches!(error, AppError::Forbidden(_)));
}

#[tokio::test]
async fn desktop_quote_and_sales_approval_workflow() {
    let (config, tenant, identity) = spawn_server().await;
    let admin = Arc::new(BusinessBackend::new(config.clone()));
    let sku = admin
        .create_sku("SKU-APPROVAL", "审批测试商品", false)
        .await
        .unwrap();
    let customer = admin
        .create_partner(CreatePartnerInput {
            partner_code: "CUST-APPROVAL".into(),
            partner_type: PartnerType::Customer,
            legal_name: "审批测试客户".into(),
            display_name: "审批测试客户".into(),
            phone: None,
            email: None,
            payment_term_days: 30,
            credit_limit: d("1000"),
        })
        .await
        .unwrap();

    // 普通销售可以建单和提交报价，但不能自行审批。
    identity
        .create_user(
            tenant,
            NewUser {
                login_name: "approval-sales".into(),
                display_name: "销售员".into(),
                password: Some("secret-123456".into()),
            },
            &["sales"],
        )
        .await
        .unwrap();
    let login = BusinessBackend::login(&config.server_url, "approval-sales", "secret-123456")
        .await
        .unwrap();
    let sales = Arc::new(BusinessBackend::new(ServerConfig {
        server_url: config.server_url.clone(),
        api_token: login.token,
    }));

    let make_order = |backend: &Arc<BusinessBackend>, qty: &str| {
        let backend = backend.clone();
        let sku_id = sku.id;
        let customer_id = customer.id;
        let qty = d(qty);
        async move {
            backend
                .create_sales_order(CreateSalesOrderInput {
                    customer_id,
                    team_id: None,
                    lines: vec![CreateSalesOrderLineInput {
                        sku_id,
                        ordered_qty: qty,
                        unit_price: d("10"),
                    }],
                    note: None,
                })
                .await
                .unwrap()
                .0
        }
    };
    let make_quote = |backend: &Arc<BusinessBackend>| {
        let backend = backend.clone();
        let sku_id = sku.id;
        let customer_id = customer.id;
        async move {
            backend
                .create_quote(CreateQuoteInput {
                    customer_id,
                    team_id: None,
                    lines: vec![CreateQuoteLineInput {
                        sku_id,
                        quoted_qty: d("10"),
                        unit_price: d("12"),
                    }],
                    valid_until: Some("2999-12-31".into()),
                    note: Some("桌面审批测试".into()),
                })
                .await
                .unwrap()
                .0
        }
    };

    let order = make_order(&sales, "10").await;
    assert_eq!(order.approval_status, ApprovalStatus::Pending);
    assert!(sales
        .confirm_sales_order(order.id, order.version)
        .await
        .is_err());
    assert!(sales
        .approve_sales_order(order.id, order.version)
        .await
        .is_err());
    assert!(sales
        .reject_sales_order_approval(order.id, order.version)
        .await
        .is_err());
    assert!(matches!(
        admin.approve_sales_order(order.id, order.version - 1).await,
        Err(cablepilot_core::AppError::Conflict(_))
    ));
    let approved = admin
        .approve_sales_order(order.id, order.version)
        .await
        .unwrap();
    assert_eq!(approved.approval_status, ApprovalStatus::Approved);
    assert_eq!(approved.status, SalesOrderStatus::Draft);
    let confirmed = admin
        .confirm_sales_order(order.id, approved.version)
        .await
        .unwrap();
    assert_eq!(confirmed.status, SalesOrderStatus::Confirmed);

    let rejected_order = make_order(&sales, "20").await;
    let rejected = admin
        .reject_sales_order_approval(rejected_order.id, rejected_order.version)
        .await
        .unwrap();
    assert_eq!(rejected.approval_status, ApprovalStatus::Rejected);
    assert_eq!(rejected.status, SalesOrderStatus::Draft);
    assert!(admin
        .confirm_sales_order(rejected_order.id, rejected.version)
        .await
        .is_err());

    let quote = make_quote(&sales).await;
    assert_eq!(quote.status, QuoteStatus::Draft);
    let pending = sales.submit_quote(quote.id, quote.version).await.unwrap();
    assert_eq!(pending.status, QuoteStatus::PendingApproval);
    assert!(sales
        .approve_quote(quote.id, pending.version)
        .await
        .is_err());
    assert!(sales
        .reject_quote_approval(quote.id, pending.version)
        .await
        .is_err());
    assert!(matches!(
        admin.approve_quote(quote.id, quote.version).await,
        Err(cablepilot_core::AppError::Conflict(_))
    ));
    let approved_quote = admin
        .approve_quote(quote.id, pending.version)
        .await
        .unwrap();
    assert_eq!(approved_quote.status, QuoteStatus::Approved);
    assert!(matches!(
        sales.convert_quote_to_order(approved_quote.id).await,
        Err(cablepilot_core::AppError::Conflict(_))
    ));
    let sent_quote = sales
        .send_quote(approved_quote.id, approved_quote.version)
        .await
        .unwrap();
    assert_eq!(sent_quote.status, QuoteStatus::Sent);
    assert!(sales
        .accept_quote(approved_quote.id, approved_quote.version)
        .await
        .is_err());
    let accepted_quote = sales
        .accept_quote(approved_quote.id, sent_quote.version)
        .await
        .unwrap();
    assert_eq!(accepted_quote.status, QuoteStatus::Accepted);
    let (converted_order, converted_lines) = sales
        .convert_quote_to_order(approved_quote.id)
        .await
        .unwrap();
    assert_eq!(converted_order.status, SalesOrderStatus::Draft);
    assert_eq!(converted_order.customer_id, customer.id);
    assert_eq!(converted_lines[0].sku_id, sku.id);
    assert_eq!(converted_lines[0].ordered_qty.value(), d("10"));
    assert_eq!(converted_lines[0].unit_price.value(), d("12"));
    assert!(matches!(
        sales.convert_quote_to_order(approved_quote.id).await,
        Err(cablepilot_core::AppError::Conflict(_))
    ));

    let rejected_quote = make_quote(&sales).await;
    let pending = sales
        .submit_quote(rejected_quote.id, rejected_quote.version)
        .await
        .unwrap();
    let rejected_quote = admin
        .reject_quote_approval(rejected_quote.id, pending.version)
        .await
        .unwrap();
    assert_eq!(rejected_quote.status, QuoteStatus::Rejected);
    assert!(admin
        .submit_quote(rejected_quote.id, rejected_quote.version)
        .await
        .is_err());
    assert!(admin
        .convert_quote_to_order(rejected_quote.id)
        .await
        .is_err());

    // 客户拒绝已发送报价，与上面的审批驳回分别走不同动作和状态前置。
    let customer_rejected_quote = make_quote(&sales).await;
    let pending = sales
        .submit_quote(customer_rejected_quote.id, customer_rejected_quote.version)
        .await
        .unwrap();
    let approved = admin
        .approve_quote(customer_rejected_quote.id, pending.version)
        .await
        .unwrap();
    let sent = sales
        .send_quote(customer_rejected_quote.id, approved.version)
        .await
        .unwrap();
    let customer_rejected = sales
        .reject_quote(customer_rejected_quote.id, sent.version)
        .await
        .unwrap();
    assert_eq!(customer_rejected.status, QuoteStatus::Rejected);
    assert!(sales
        .convert_quote_to_order(customer_rejected_quote.id)
        .await
        .is_err());

    let data = admin.load().await.unwrap();
    assert_eq!(data.sales_quotes.len(), 3);
    assert_eq!(data.sales_orders.len(), 3);
    let (stored_quote, _) = data
        .sales_quotes
        .iter()
        .find(|(quote, _)| quote.id == approved_quote.id)
        .unwrap();
    assert_eq!(stored_quote.status, QuoteStatus::Converted);
    assert_eq!(stored_quote.converted_order_id, Some(converted_order.id));
    assert_eq!(stored_quote.version, accepted_quote.version + 1);
}

#[tokio::test]
async fn partial_delivery_consumes_reservation_and_close_requires_reason() {
    let (config, _tenant, _identity) = spawn_server().await;
    let backend = BusinessBackend::new(config);
    let sku = backend
        .create_sku("SKU-RESERVE-DELIVER", "预留交付测试盘", true)
        .await
        .unwrap();
    let customer = backend
        .create_partner(CreatePartnerInput {
            partner_code: "CUST-RESERVE-DELIVER".into(),
            partner_type: PartnerType::Customer,
            legal_name: "预留交付测试客户".into(),
            display_name: "预留交付测试客户".into(),
            phone: None,
            email: None,
            payment_term_days: 30,
            credit_limit: Decimal::ZERO,
        })
        .await
        .unwrap();
    let (order, lines) = backend
        .create_sales_order(CreateSalesOrderInput {
            customer_id: customer.id,
            team_id: None,
            lines: vec![CreateSalesOrderLineInput {
                sku_id: sku.id,
                ordered_qty: d("100"),
                unit_price: d("20"),
            }],
            note: None,
        })
        .await
        .unwrap();
    let confirmed = backend
        .confirm_sales_order(order.id, order.version)
        .await
        .unwrap();
    let posting = backend
        .receive_reel(ReceiveInput {
            sku_id: sku.id,
            reel_code: "R-RESERVE-DELIVER".into(),
            lot_code: None,
            length_m: d("300"),
            cost_value: d("3000"),
            quality_status: QualityStatus::Released,
        })
        .await
        .unwrap();
    let reservation = backend
        .reserve_order_line(ReserveOrderLineInput {
            order_id: order.id,
            line_id: lines[0].id,
            reel_id: Some(posting.reel.id),
            quantity: d("80"),
            allocation_rule: "fifo".into(),
        })
        .await
        .unwrap();
    assert_eq!(reservation.source_document_id, order.id);
    assert_eq!(reservation.source_line_id, lines[0].id);
    assert_eq!(reservation.status, ReservationStatus::Active);

    // 交付表单的 actual 输入必须穿透 Business wire，核销本订单本行预留。
    let delivery_input = DeliverLineInput {
        order_id: order.id,
        line_id: lines[0].id,
        mode: cablepilot_core::domain::sales::DeliveryMode::Cut {
            reel_id: posting.reel.id,
            planned: d("30"),
            actual: d("30"),
            loss: d("0"),
            tolerance: d("0.5"),
        },
        idempotency_key: "business-client-delivery-30".into(),
    };
    let (delivered, amount) = backend
        .deliver_sales_line(delivery_input.clone())
        .await
        .unwrap();
    let (replayed_delivered, replayed_amount) = backend
        .deliver_sales_line(delivery_input.clone())
        .await
        .unwrap();
    assert_eq!(delivered, d("30"));
    assert_eq!(amount, d("600"));
    assert_eq!(replayed_delivered, delivered);
    assert_eq!(replayed_amount, amount);
    let changed_delivery = DeliverLineInput {
        mode: cablepilot_core::domain::sales::DeliveryMode::Cut {
            reel_id: posting.reel.id,
            planned: d("31"),
            actual: d("31"),
            loss: d("0"),
            tolerance: d("0.5"),
        },
        ..delivery_input
    };
    assert!(matches!(
        backend.deliver_sales_line(changed_delivery).await,
        Err(cablepilot_core::AppError::Conflict(_))
    ));
    let reservations = backend.list_order_reservations(order.id).await.unwrap();
    assert_eq!(reservations.len(), 1);
    assert_eq!(reservations[0].fulfilled_qty, d("30"));
    assert_eq!(reservations[0].remaining(), d("50"));
    assert_eq!(reservations[0].status, ReservationStatus::Active);

    let (partially_delivered, _) = backend
        .list_sales_orders()
        .await
        .unwrap()
        .into_iter()
        .find(|(stored, _)| stored.id == order.id)
        .unwrap();
    assert_eq!(confirmed.status, SalesOrderStatus::Confirmed);
    assert_eq!(
        partially_delivered.status,
        SalesOrderStatus::PartiallyDelivered
    );
    assert!(matches!(
        backend
            .close_sales_order_with_reason(
                partially_delivered.id,
                partially_delivered.version,
                String::new(),
            )
            .await,
        Err(cablepilot_core::AppError::Validation(_))
    ));
    let closed = backend
        .close_sales_order_with_reason(
            partially_delivered.id,
            partially_delivered.version,
            "客户终止剩余需求".into(),
        )
        .await
        .unwrap();
    assert_eq!(closed.status, SalesOrderStatus::Closed);
    let reservations = backend.list_order_reservations(order.id).await.unwrap();
    assert_eq!(reservations[0].fulfilled_qty, d("30"));
    assert_eq!(reservations[0].released_qty, d("50"));
    assert_eq!(reservations[0].remaining(), Decimal::ZERO);
    assert_eq!(reservations[0].status, ReservationStatus::Released);
}

#[derive(Debug)]
struct CapturedReservationRequest {
    method: String,
    path: String,
    idempotency_key: Option<String>,
    body: serde_json::Value,
}

async fn capture_reserve(
    axum::extract::State(captures): axum::extract::State<
        Arc<std::sync::Mutex<Vec<CapturedReservationRequest>>>,
    >,
    axum::extract::Path(order_id): axum::extract::Path<uuid::Uuid>,
    headers: axum::http::HeaderMap,
    axum::Json(body): axum::Json<serde_json::Value>,
) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
    captures.lock().unwrap().push(CapturedReservationRequest {
        method: "POST".into(),
        path: format!("/api/v1/sales/orders/{order_id}/reservations"),
        idempotency_key: headers
            .get("Idempotency-Key")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string),
        body,
    });
    (
        axum::http::StatusCode::UNPROCESSABLE_ENTITY,
        axum::Json(serde_json::json!({ "detail": "contract captured" })),
    )
}

async fn capture_release(
    axum::extract::State(captures): axum::extract::State<
        Arc<std::sync::Mutex<Vec<CapturedReservationRequest>>>,
    >,
    axum::extract::Path((order_id, reservation_id)): axum::extract::Path<(uuid::Uuid, uuid::Uuid)>,
    headers: axum::http::HeaderMap,
    axum::Json(body): axum::Json<serde_json::Value>,
) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
    captures.lock().unwrap().push(CapturedReservationRequest {
        method: "POST".into(),
        path: format!("/api/v1/sales/orders/{order_id}/reservations/{reservation_id}/release"),
        idempotency_key: headers
            .get("Idempotency-Key")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string),
        body,
    });
    (
        axum::http::StatusCode::UNPROCESSABLE_ENTITY,
        axum::Json(serde_json::json!({ "detail": "contract captured" })),
    )
}

async fn capture_list(
    axum::extract::State(captures): axum::extract::State<
        Arc<std::sync::Mutex<Vec<CapturedReservationRequest>>>,
    >,
    axum::extract::Path(order_id): axum::extract::Path<uuid::Uuid>,
) -> axum::Json<Vec<serde_json::Value>> {
    captures.lock().unwrap().push(CapturedReservationRequest {
        method: "GET".into(),
        path: format!("/api/v1/sales/orders/{order_id}/reservations"),
        idempotency_key: None,
        body: serde_json::Value::Null,
    });
    axum::Json(Vec::new())
}

#[tokio::test]
async fn sales_reservation_http_contract_uses_real_ids_and_idempotency_headers() {
    let captures = Arc::new(std::sync::Mutex::new(Vec::new()));
    let app = axum::Router::new()
        .route(
            "/api/v1/sales/orders/{order_id}/reservations",
            axum::routing::post(capture_reserve).get(capture_list),
        )
        .route(
            "/api/v1/sales/orders/{order_id}/reservations/{reservation_id}/release",
            axum::routing::post(capture_release),
        )
        .with_state(captures.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let backend = BusinessBackend::new(ServerConfig {
        server_url: format!("http://{address}"),
        api_token: TOKEN.into(),
    });
    let order_id = uuid::Uuid::now_v7();
    let line_id = uuid::Uuid::now_v7();
    let reel_id = uuid::Uuid::now_v7();
    let reservation_id = uuid::Uuid::now_v7();

    //  mock 返回 422，但请求已经到达；分别验证盘号和非盘号请求体。
    assert!(backend
        .reserve_order_line(ReserveOrderLineInput {
            order_id,
            line_id,
            reel_id: Some(reel_id),
            quantity: d("12.5"),
            allocation_rule: "fifo".into(),
        })
        .await
        .is_err());
    assert!(backend
        .reserve_order_line(ReserveOrderLineInput {
            order_id,
            line_id,
            reel_id: None,
            quantity: d("8"),
            allocation_rule: "fifo".into(),
        })
        .await
        .is_err());
    assert!(backend
        .release_order_reservation(ReleaseReservationInput {
            order_id,
            reservation_id,
            quantity: d("3.5"),
            reason: "客户变更".into(),
        })
        .await
        .is_err());
    assert!(backend
        .list_order_reservations(order_id)
        .await
        .unwrap()
        .is_empty());

    let requests = captures.lock().unwrap();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(
        requests[0].path,
        format!("/api/v1/sales/orders/{order_id}/reservations")
    );
    assert_eq!(requests[0].body["line_id"], serde_json::json!(line_id));
    assert_eq!(requests[0].body["reel_id"], serde_json::json!(reel_id));
    assert_eq!(requests[0].body["quantity"], serde_json::json!("12.5"));
    assert_eq!(requests[0].body["allocation_rule"], "fifo");
    assert!(requests[1].body["reel_id"].is_null());
    assert_eq!(requests[2].method, "POST");
    assert_eq!(
        requests[2].path,
        format!("/api/v1/sales/orders/{order_id}/reservations/{reservation_id}/release")
    );
    assert_eq!(requests[2].body["quantity"], serde_json::json!("3.5"));
    assert_eq!(requests[2].body["reason"], "客户变更");
    for request in &requests[..3] {
        let key = request.idempotency_key.as_deref().unwrap();
        assert!(!key.is_empty());
        assert!(uuid::Uuid::parse_str(key).is_ok(), "幂等头应为 UUID：{key}");
    }
    assert_eq!(requests[3].method, "GET");
    assert_eq!(
        requests[3].path,
        format!("/api/v1/sales/orders/{order_id}/reservations")
    );
}

#[tokio::test]
async fn warehouse_role_loads_only_available_modules() {
    let (config, tenant, identity) = spawn_server().await;
    let admin = BusinessBackend::new(config.clone());
    let sku = admin
        .create_sku("SKU-WAREHOUSE-HTTP", "仓管成本权限测试盘", true)
        .await
        .unwrap();
    let reel = admin
        .receive_reel(ReceiveInput {
            sku_id: sku.id,
            reel_code: "R-WAREHOUSE-HTTP".into(),
            lot_code: None,
            length_m: d("80"),
            cost_value: d("800"),
            quality_status: QualityStatus::Released,
        })
        .await
        .unwrap()
        .reel;
    identity
        .create_user(
            tenant,
            NewUser {
                login_name: "warehouse-user".into(),
                display_name: "仓管员".into(),
                password: Some("secret-123456".into()),
            },
            &["warehouse"],
        )
        .await
        .unwrap();
    let login = BusinessBackend::login(&config.server_url, "warehouse-user", "secret-123456")
        .await
        .unwrap();
    let backend = BusinessBackend::new(ServerConfig {
        server_url: config.server_url,
        api_token: login.token,
    });

    let data = backend.load().await.unwrap();
    assert_eq!(data.access.display_name, "仓管员");
    assert!(data.access.can(permission::INVENTORY_VIEW));
    assert!(!data.access.can(permission::ADMIN_MANAGE));
    assert!(data.access.unavailable_modules.contains(&"partners".into()));
    assert!(data.access.unavailable_modules.contains(&"quotes".into()));
    assert!(data.access.unavailable_modules.contains(&"finance".into()));
    assert_eq!(data.reels.len(), 1);
    assert_eq!(data.reels[0].id, reel.id);
    assert_eq!(data.reels[0].remaining_cost_value.value(), Decimal::ZERO);
    let reconciliation = backend.reconcile_reel(reel.id).await.unwrap();
    assert!(reconciliation.consistent);
    assert_eq!(reconciliation.recorded_remaining_cost, Decimal::ZERO);
    assert_eq!(reconciliation.rebuilt_from_ledger_cost, Decimal::ZERO);
    assert!(Tab::Reels.is_available(&data.access));
    assert!(Tab::Receive.is_available(&data.access));
    assert!(Tab::Cut.is_available(&data.access));
    assert!(Tab::Settings.is_available(&data.access));
    assert!(!Tab::Partners.is_available(&data.access));
    assert!(!Tab::Sales.is_available(&data.access));
    assert!(!Tab::Finance.is_available(&data.access));
    assert!(!Tab::Users.is_available(&data.access));
    assert!(matches!(
        backend.list_managed_users().await,
        Err(cablepilot_core::AppError::Forbidden(_))
    ));
}

#[tokio::test]
async fn receive_only_account_can_manage_goods_receipt_attachments_without_purchase_tab() {
    use cablepilot_core::domain::attachment::{AttachmentSourceType, AttachmentVisibility};

    let (config, tenant, identity) = spawn_server().await;
    let admin = BusinessBackend::new(config.clone());
    let sku = admin
        .create_sku("SKU-RECEIVE-ATTACH-HTTP", "收货附件测试盘", true)
        .await
        .unwrap();
    let (receipt, _) = admin
        .create_goods_receipt(CreateReceiptInput {
            purchase_order_id: None,
            lines: vec![CreateReceiptLineInput {
                purchase_order_line_id: None,
                sku_id: sku.id,
                reel_code: "R-RECEIVE-ATTACH-HTTP".into(),
                lot_code: None,
                received_length_m: d("10"),
                cost_value: d("100"),
                quality_status: QualityStatus::Released,
            }],
            note: None,
        })
        .await
        .unwrap();
    let admin_user = identity
        .list_users(tenant)
        .await
        .unwrap()
        .into_iter()
        .find(|user| user.login_name == "bootstrap-admin")
        .unwrap();
    let role = identity
        .create_role(
            tenant,
            admin_user.id,
            NewRole {
                role_code: "desktop_receive_only".into(),
                role_name: "仅桌面收货附件".into(),
                permissions: vec![permission::INVENTORY_RECEIVE.into()],
            },
            "desktop-receive-only-role",
        )
        .await
        .unwrap();
    identity
        .create_user_with_actor(
            tenant,
            NewUser {
                login_name: "desktop-receive-only".into(),
                display_name: "仅收货附件账号".into(),
                password: Some("receive-only-password".into()),
            },
            &[&role.role_code],
            Some(admin_user.id),
        )
        .await
        .unwrap();
    let login = BusinessBackend::login(
        &config.server_url,
        "desktop-receive-only",
        "receive-only-password",
    )
    .await
    .unwrap();
    let backend = BusinessBackend::new(ServerConfig {
        server_url: config.server_url,
        api_token: login.token,
    });

    let data = backend.load().await.unwrap();
    assert!(data.access.can(permission::INVENTORY_RECEIVE));
    assert!(!data.access.can(permission::PURCHASE_MANAGE));
    assert!(data
        .goods_receipts
        .iter()
        .any(|(loaded, _)| loaded.id == receipt.id));
    assert!(Tab::Receive.is_available(&data.access));
    assert!(!Tab::Purchase.is_available(&data.access));

    let uploaded = backend
        .upload_attachment(UploadAttachmentInput {
            source_type: AttachmentSourceType::GoodsReceipt,
            source_id: receipt.id,
            original_name: "receipt-note.txt".into(),
            declared_mime: "text/plain".into(),
            visibility: AttachmentVisibility::Organization,
            idempotency_key: "desktop-receive-only-attachment".into(),
            content: "采购收货附件".as_bytes().to_vec(),
        })
        .await
        .unwrap();
    assert_eq!(
        backend
            .list_attachments(AttachmentSourceType::GoodsReceipt, receipt.id)
            .await
            .unwrap(),
        vec![uploaded]
    );
    assert!(matches!(
        backend
            .upload_attachment(UploadAttachmentInput {
                source_type: AttachmentSourceType::PurchaseOrder,
                source_id: uuid::Uuid::new_v4(),
                original_name: "purchase.txt".into(),
                declared_mime: "text/plain".into(),
                visibility: AttachmentVisibility::Organization,
                idempotency_key: "desktop-receive-only-purchase-denied".into(),
                content: b"must not upload".to_vec(),
            })
            .await,
        Err(AppError::Forbidden(_))
    ));
}

#[tokio::test]
async fn managed_user_roles_status_sessions_and_audit_work_end_to_end() {
    use cablepilot_core::domain::identity::UserStatus;

    let (config, _tenant, _identity) = spawn_server().await;
    let admin = BusinessBackend::new(config.clone());
    let roles = admin.list_roles().await.unwrap();
    assert!(roles.iter().any(|role| role.role_code == "warehouse"));

    let created = admin
        .create_managed_user(NewUserInput {
            login_name: "managed-user".into(),
            display_name: "受管用户".into(),
            password: "secret-123456".into(),
            role_codes: vec!["sales".into()],
        })
        .await
        .unwrap();
    assert_eq!(created.role_codes, ["sales"]);
    assert!(admin
        .list_managed_users()
        .await
        .unwrap()
        .iter()
        .any(|user| user.id == created.id));

    let login = BusinessBackend::login(&config.server_url, "managed-user", "secret-123456")
        .await
        .unwrap();
    let managed = BusinessBackend::new(ServerConfig {
        server_url: config.server_url.clone(),
        api_token: login.token,
    });
    let sessions = admin.list_managed_user_sessions(created.id).await.unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].user_id, created.id);

    let reworked = admin
        .replace_managed_user_roles(created.id, vec!["warehouse".into()], created.version)
        .await
        .unwrap();
    assert_eq!(reworked.role_codes, ["warehouse"]);
    assert!(admin
        .list_managed_user_sessions(created.id)
        .await
        .unwrap()
        .is_empty());
    assert!(matches!(
        managed.load().await,
        Err(cablepilot_core::AppError::Validation(_))
    ));

    let relogin = BusinessBackend::login(&config.server_url, "managed-user", "secret-123456")
        .await
        .unwrap();
    let managed = BusinessBackend::new(ServerConfig {
        server_url: config.server_url.clone(),
        api_token: relogin.token,
    });
    let sessions = admin.list_managed_user_sessions(created.id).await.unwrap();
    assert_eq!(sessions.len(), 1);
    admin
        .revoke_managed_user_session(created.id, sessions[0].id)
        .await
        .unwrap();
    assert!(matches!(
        managed.load().await,
        Err(cablepilot_core::AppError::Validation(_))
    ));

    let locked = admin
        .set_managed_user_status(created.id, UserStatus::Locked, reworked.version)
        .await
        .unwrap();
    assert_eq!(locked.status, UserStatus::Locked);
    let active = admin
        .set_managed_user_status(created.id, UserStatus::Active, locked.version)
        .await
        .unwrap();
    assert_eq!(active.status, UserStatus::Active);
    let audit = admin.managed_user_audit(created.id).await.unwrap();
    for action in [
        "user.created",
        "user.roles_changed",
        "session.revoked",
        "user.status_changed",
    ] {
        assert!(
            audit.iter().any(|event| event.action == action),
            "缺少审计：{action}"
        );
    }
}

#[tokio::test]
async fn authorization_catalog_user_and_role_round_trip_conflict_and_session_invalidation() {
    let (config, _tenant, _identity) = spawn_server().await;
    let admin = BusinessBackend::new(config.clone());
    let data = admin.load().await.unwrap();
    let catalog = admin.authorization_catalog().await.unwrap();
    assert!(catalog.resources.contains(&"reel".to_string()));
    assert!(catalog.fields.contains(&"inventory.cost".to_string()));
    assert!(catalog.scope_types.contains(&"warehouse".to_string()));

    let created = admin
        .create_managed_user(NewUserInput {
            login_name: "authorization-user".into(),
            display_name: "授权受管用户".into(),
            password: "secret-123456".into(),
            role_codes: vec!["sales".into()],
        })
        .await
        .unwrap();
    let login = BusinessBackend::login(&config.server_url, "authorization-user", "secret-123456")
        .await
        .unwrap();
    let managed = BusinessBackend::new(ServerConfig {
        server_url: config.server_url.clone(),
        api_token: login.token,
    });
    let initial = admin.managed_user_authorization(created.id).await.unwrap();
    let user_policy = AuthorizationPolicy {
        data_scopes: vec![
            DataScopeRule::allow("reel", ScopeType::Tenant, None),
            DataScopeRule::deny(
                "reel",
                ScopeType::Warehouse,
                Some(data.warehouse.id.to_string()),
            ),
        ],
        field_permissions: vec![FieldPermissionRule {
            field: "inventory.cost".into(),
            effect: AccessEffect::Deny,
        }],
    };
    let user_input = ReplaceAuthorizationInput {
        policy: user_policy.clone(),
        expected_version: initial.version,
        reason: "限制仓库并隐藏成本".into(),
        idempotency_key: new_id().to_string(),
    };
    assert!(matches!(
        admin
            .replace_managed_user_authorization(
                created.id,
                ReplaceAuthorizationInput {
                    reason: "   ".into(),
                    idempotency_key: new_id().to_string(),
                    ..user_input.clone()
                },
            )
            .await,
        Err(cablepilot_core::AppError::Validation(_))
    ));
    let saved = admin
        .replace_managed_user_authorization(created.id, user_input.clone())
        .await
        .unwrap();
    assert_eq!(saved.policy, user_policy);
    assert_eq!(saved.version, initial.version + 1);
    assert_eq!(
        admin
            .replace_managed_user_authorization(created.id, user_input.clone())
            .await
            .unwrap(),
        saved,
        "相同幂等键必须精确重放且不能再次递增版本"
    );
    assert!(matches!(
        admin
            .replace_managed_user_authorization(
                created.id,
                ReplaceAuthorizationInput {
                    idempotency_key: new_id().to_string(),
                    ..user_input
                },
            )
            .await,
        Err(cablepilot_core::AppError::Conflict(_))
    ));
    assert_eq!(
        admin.managed_user_authorization(created.id).await.unwrap(),
        saved
    );
    assert!(matches!(
        managed.load().await,
        Err(cablepilot_core::AppError::Validation(_))
    ));

    let relogin = BusinessBackend::login(&config.server_url, "authorization-user", "secret-123456")
        .await
        .unwrap();
    let managed = BusinessBackend::new(ServerConfig {
        server_url: config.server_url.clone(),
        api_token: relogin.token,
    });
    let role = admin
        .list_roles()
        .await
        .unwrap()
        .into_iter()
        .find(|role| role.role_code == "sales")
        .unwrap();
    let role_initial = admin.managed_role_authorization(role.id).await.unwrap();
    let role_policy = AuthorizationPolicy {
        data_scopes: vec![DataScopeRule::allow("*", ScopeType::Tenant, None)],
        field_permissions: vec![FieldPermissionRule {
            field: "*".into(),
            effect: AccessEffect::Allow,
        }],
    };
    let role_saved = admin
        .replace_managed_role_authorization(
            role.id,
            ReplaceAuthorizationInput {
                policy: role_policy.clone(),
                expected_version: role_initial.version,
                reason: "更新销售角色默认授权".into(),
                idempotency_key: new_id().to_string(),
            },
        )
        .await
        .unwrap();
    assert_eq!(role_saved.policy, role_policy);
    assert_eq!(role_saved.version, role_initial.version + 1);
    assert_eq!(
        admin.managed_role_authorization(role.id).await.unwrap(),
        role_saved
    );
    assert!(matches!(
        managed.load().await,
        Err(cablepilot_core::AppError::Validation(_))
    ));

    let relogin = BusinessBackend::login(&config.server_url, "authorization-user", "secret-123456")
        .await
        .unwrap();
    let managed = BusinessBackend::new(ServerConfig {
        server_url: config.server_url,
        api_token: relogin.token,
    });
    assert!(matches!(
        managed.authorization_catalog().await,
        Err(cablepilot_core::AppError::Forbidden(_))
    ));
    assert!(matches!(
        managed
            .replace_managed_user_authorization(
                created.id,
                ReplaceAuthorizationInput {
                    policy: AuthorizationPolicy::default(),
                    expected_version: saved.version,
                    reason: "无权限修改".into(),
                    idempotency_key: new_id().to_string(),
                },
            )
            .await,
        Err(cablepilot_core::AppError::Forbidden(_))
    ));
    assert!(matches!(
        managed
            .replace_managed_role_authorization(
                role.id,
                ReplaceAuthorizationInput {
                    policy: AuthorizationPolicy::default(),
                    expected_version: role_saved.version,
                    reason: "无权限修改".into(),
                    idempotency_key: new_id().to_string(),
                },
            )
            .await,
        Err(cablepilot_core::AppError::Forbidden(_))
    ));
}

#[tokio::test]
async fn legacy_reservation_http_release_is_audited_idempotent_and_keeps_old_routes_closed() {
    let (config, tenant, identity, db) = spawn_server_with_db().await;
    let admin = BusinessBackend::new(config.clone());
    let (company, reel, reservation, source_order_id) = seed_legacy_http(db.clone(), &admin).await;
    let admin_user = identity
        .list_users(tenant)
        .await
        .unwrap()
        .into_iter()
        .find(|user| user.login_name == "bootstrap-admin")
        .unwrap();
    let release_url = format!(
        "{}/api/v1/reels/{}/legacy-reservations/{}/release",
        config.server_url, reel.id, reservation.id
    );
    let http = reqwest::Client::new();

    let listed = admin.list_legacy_reservations(reel.id).await.unwrap();
    assert_eq!(listed.as_slice(), std::slice::from_ref(&reservation));

    // 两个旧盘号入口必须继续拒绝，不能重新成为随机 order_id 的绕过路径。
    for (path, body) in [
        (
            format!("/api/v1/reels/{}/reserve", reel.id),
            serde_json::json!({ "length_m": "1", "order_id": new_id() }),
        ),
        (
            format!("/api/v1/reels/{}/release-reservation", reel.id),
            serde_json::json!({ "length_m": "1", "order_id": new_id() }),
        ),
    ] {
        let response = http
            .post(format!("{}{path}", config.server_url))
            .bearer_auth(TOKEN)
            .header("idempotency-key", new_id().to_string())
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            axum::http::StatusCode::UNPROCESSABLE_ENTITY
        );
        let problem = response.json::<serde_json::Value>().await.unwrap();
        assert!(problem["detail"].as_str().unwrap().contains("已停用"));
    }
    assert!(admin
        .release_order_reservation(ReleaseReservationInput {
            order_id: source_order_id,
            reservation_id: reservation.id,
            quantity: d("1"),
            reason: "伪订单释放".into(),
        })
        .await
        .is_err());

    // 缺少幂等键是 400；空原因和超释放是 422，且都不能改动预留。
    let missing_key = http
        .post(&release_url)
        .bearer_auth(TOKEN)
        .json(&serde_json::json!({ "quantity": "1", "reason": "缺少幂等键" }))
        .send()
        .await
        .unwrap();
    assert_eq!(missing_key.status(), axum::http::StatusCode::BAD_REQUEST);
    for (quantity, reason, key) in [
        ("1", "   ", "empty-reason"),
        ("11", "超释放", "over-release"),
    ] {
        let response = http
            .post(&release_url)
            .bearer_auth(TOKEN)
            .header("idempotency-key", key)
            .json(&serde_json::json!({ "quantity": quantity, "reason": reason }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            axum::http::StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    assert_eq!(
        db.list_stock_reservations(tenant, None)
            .await
            .unwrap()
            .into_iter()
            .find(|value| value.id == reservation.id)
            .unwrap(),
        reservation
    );

    let body = serde_json::json!({ "quantity": "4", "reason": "  清理历史占位预留  " });
    let first = http
        .post(&release_url)
        .bearer_auth(TOKEN)
        .header("idempotency-key", "legacy-http-fixed-key")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(first.status(), axum::http::StatusCode::OK);
    let first_json = first.json::<serde_json::Value>().await.unwrap();
    assert_eq!(first_json["reason"], "清理历史占位预留");
    assert_eq!(first_json["released_length_m"], "4");
    assert_eq!(first_json["reservation"]["released_qty"], "4");
    assert_eq!(first_json["reservation"]["status"], "active");

    let events = admin.reel_history(reel.id).await.unwrap();
    let event = events
        .iter()
        .find(|event| event.event_type == "legacy_reservation_released")
        .unwrap();
    assert_eq!(event.actor_user_id, Some(admin_user.id));
    assert_eq!(event.reservation_id, Some(reservation.id));
    assert_eq!(event.reservation_delta_m, d("-4"));

    // 同键同请求精确重放；同键不同数量冲突，不能产生第二笔事件。
    let replay = http
        .post(&release_url)
        .bearer_auth(TOKEN)
        .header("idempotency-key", "legacy-http-fixed-key")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(replay.status(), axum::http::StatusCode::OK);
    assert_eq!(
        replay.json::<serde_json::Value>().await.unwrap(),
        first_json
    );
    let changed = http
        .post(&release_url)
        .bearer_auth(TOKEN)
        .header("idempotency-key", "legacy-http-fixed-key")
        .json(&serde_json::json!({ "quantity": "3", "reason": "清理历史占位预留" }))
        .send()
        .await
        .unwrap();
    assert_eq!(changed.status(), axum::http::StatusCode::CONFLICT);
    assert_eq!(admin.reel_history(reel.id).await.unwrap(), events);

    let other_reel = admin
        .receive_reel(ReceiveInput {
            sku_id: reel.sku_id,
            reel_code: "R-LEGACY-HTTP-OTHER".into(),
            lot_code: None,
            length_m: d("100"),
            cost_value: d("1000"),
            quality_status: QualityStatus::Released,
        })
        .await
        .unwrap()
        .reel;
    assert!(admin
        .release_legacy_reservation(ReleaseLegacyReservationInput {
            reel_id: other_reel.id,
            reservation_id: reservation.id,
            quantity: d("1"),
            reason: "错误盘号".into(),
            idempotency_key: uuid::Uuid::new_v4().to_string(),
        })
        .await
        .is_err());

    let completed_input = ReleaseLegacyReservationInput {
        reel_id: reel.id,
        reservation_id: reservation.id,
        quantity: d("6"),
        reason: "释放全部剩余历史预留".into(),
        idempotency_key: uuid::Uuid::new_v4().to_string(),
    };
    let completed = admin
        .release_legacy_reservation(completed_input.clone())
        .await
        .unwrap();
    let replayed = admin
        .release_legacy_reservation(completed_input.clone())
        .await
        .unwrap();
    assert_eq!(replayed, completed);
    assert!(matches!(
        admin
            .release_legacy_reservation(ReleaseLegacyReservationInput {
                quantity: d("5"),
                ..completed_input
            })
            .await,
        Err(cablepilot_core::AppError::Conflict(_))
    ));
    assert_eq!(completed.reservation.status, ReservationStatus::Released);
    assert!(completed.reservation.released_at.is_some());
    assert!(admin
        .list_legacy_reservations(reel.id)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(company.tenant_id, tenant);
}

#[tokio::test]
async fn legacy_reservation_http_requires_admin_manage_permission() {
    let (config, tenant, identity, db) = spawn_server_with_db().await;
    let admin = BusinessBackend::new(config.clone());
    let (_, reel, reservation, _) = seed_legacy_http(db, &admin).await;

    for (login_name, role_code) in [("legacy-sales", "sales"), ("legacy-warehouse", "warehouse")] {
        identity
            .create_user(
                tenant,
                NewUser {
                    login_name: login_name.into(),
                    display_name: login_name.into(),
                    password: Some("secret-123456".into()),
                },
                &[role_code],
            )
            .await
            .unwrap();
        let (token, _) = identity
            .login(tenant, login_name, "secret-123456")
            .await
            .unwrap();
        let user = BusinessBackend::new(ServerConfig {
            server_url: config.server_url.clone(),
            api_token: token,
        });
        assert!(matches!(
            user.list_legacy_reservations(reel.id).await,
            Err(cablepilot_core::AppError::Forbidden(_))
        ));
        assert!(matches!(
            user.release_legacy_reservation(ReleaseLegacyReservationInput {
                reel_id: reel.id,
                reservation_id: reservation.id,
                quantity: d("1"),
                reason: "无权限释放".into(),
                idempotency_key: uuid::Uuid::new_v4().to_string(),
            })
            .await,
            Err(cablepilot_core::AppError::Forbidden(_))
        ));
    }
}

#[tokio::test]
async fn legacy_reservation_http_load_failure_is_not_an_empty_list() {
    async fn unavailable() -> axum::http::StatusCode {
        axum::http::StatusCode::SERVICE_UNAVAILABLE
    }
    let app = axum::Router::new().route(
        "/api/v1/reels/{reel_id}/legacy-reservations",
        axum::routing::get(unavailable),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let backend = BusinessBackend::new(ServerConfig {
        server_url: format!("http://{address}"),
        api_token: TOKEN.into(),
    });
    assert!(backend.list_legacy_reservations(new_id()).await.is_err());
}

#[tokio::test]
async fn reel_transfer_freeze_and_unfreeze_through_business_backend() {
    let (config, tenant, _identity, db) = spawn_server_with_db().await;
    let backend = BusinessBackend::new(config);
    let data = backend.load().await.unwrap();
    let sku = backend
        .create_sku("SKU-REEL-MOVE-HTTP", "盘号移动测试", true)
        .await
        .unwrap();
    let received = backend
        .receive_reel(ReceiveInput {
            sku_id: sku.id,
            reel_code: "R-MOVE-HTTP".into(),
            lot_code: None,
            length_m: d("75"),
            cost_value: d("750"),
            quality_status: QualityStatus::Released,
        })
        .await
        .unwrap()
        .reel;
    let destination = cablepilot_core::domain::master::Warehouse {
        id: new_id(),
        tenant_id: tenant,
        organization_id: data.company.organization_id,
        code: "WH-MOVE-DEST".into(),
        name: "盘号移动目的仓".into(),
    };
    let mut tx = db.begin().await.unwrap();
    tx.insert_warehouse(&destination).await.unwrap();
    tx.commit().await.unwrap();

    let transfer = TransferReelInput {
        reel_id: received.id,
        operation_id: new_id(),
        from_warehouse_id: received.warehouse_id,
        to_warehouse_id: destination.id,
        reason: "紧急调配至项目仓".into(),
        expected_version: received.version,
        idempotency_key: new_id().to_string(),
    };
    let moved = backend.transfer_reel(transfer.clone()).await.unwrap();
    assert_eq!(moved.reel.warehouse_id, destination.id);
    assert_eq!(moved.transferred_m, d("75"));
    assert_eq!(moved.transferred_cost_value.value(), d("750"));
    assert_eq!(moved.reel.version, received.version + 1);
    assert_eq!(moved.reel.status, ReelStatus::Available);
    assert_eq!(
        backend.transfer_reel(transfer.clone()).await.unwrap(),
        moved
    );
    assert!(matches!(
        backend
            .transfer_reel(TransferReelInput {
                reason: "篡改原移库请求".into(),
                ..transfer.clone()
            })
            .await,
        Err(cablepilot_core::AppError::Conflict(_))
    ));
    let stale_version = backend
        .transfer_reel(TransferReelInput {
            reel_id: received.id,
            operation_id: new_id(),
            expected_version: received.version,
            idempotency_key: new_id().to_string(),
            from_warehouse_id: moved.reel.warehouse_id,
            to_warehouse_id: received.warehouse_id,
            reason: "使用过期版本".into(),
        })
        .await;
    assert!(
        matches!(stale_version, Err(cablepilot_core::AppError::Conflict(_))),
        "{stale_version:?}"
    );

    let freeze = SetReelFrozenInput {
        reel_id: moved.reel.id,
        operation_id: new_id(),
        frozen: true,
        reason: "外包装待复核".into(),
        expected_version: moved.reel.version,
        idempotency_key: new_id().to_string(),
    };
    let frozen = backend.set_reel_frozen(freeze.clone()).await.unwrap();
    assert!(frozen.frozen);
    assert_eq!(frozen.blocked_length_m, d("75"));
    assert_eq!(frozen.reel.status, ReelStatus::Frozen);
    assert_eq!(frozen.reel.remaining_length.value(), d("75"));
    assert_eq!(frozen.reel.version, moved.reel.version + 1);
    assert_eq!(
        backend.set_reel_frozen(freeze.clone()).await.unwrap(),
        frozen
    );
    assert!(matches!(
        backend
            .set_reel_frozen(SetReelFrozenInput {
                reason: "篡改原冻结请求".into(),
                ..freeze.clone()
            })
            .await,
        Err(cablepilot_core::AppError::Conflict(_))
    ));

    let unfreeze = SetReelFrozenInput {
        reel_id: frozen.reel.id,
        operation_id: new_id(),
        frozen: false,
        reason: "复核通过恢复可用".into(),
        expected_version: frozen.reel.version,
        idempotency_key: new_id().to_string(),
    };
    let restored = backend.set_reel_frozen(unfreeze.clone()).await.unwrap();
    assert!(!restored.frozen);
    assert_eq!(restored.blocked_length_m, d("75"));
    assert_eq!(restored.reel.status, ReelStatus::Available);
    assert_eq!(restored.reel.version, frozen.reel.version + 1);
    assert_eq!(
        backend.set_reel_frozen(unfreeze.clone()).await.unwrap(),
        restored
    );
    assert!(matches!(
        backend
            .set_reel_frozen(SetReelFrozenInput {
                reason: "篡改原解冻请求".into(),
                ..unfreeze.clone()
            })
            .await,
        Err(cablepilot_core::AppError::Conflict(_))
    ));

    let stored = db.get_reel(tenant, received.id).await.unwrap().unwrap();
    assert_eq!(stored, restored.reel);
    assert!(
        backend
            .reconcile_reel(received.id)
            .await
            .unwrap()
            .consistent
    );
    let history = backend.reel_history(received.id).await.unwrap();
    assert_eq!(history.len(), 4);
    for event_type in ["received", "transferred", "frozen", "unfrozen"] {
        assert_eq!(
            history
                .iter()
                .filter(|event| event.event_type == event_type)
                .count(),
            1
        );
    }
    assert!(history.iter().all(|event| event.actor_user_id.is_some()));
}

#[tokio::test]
async fn transfer_order_round_trip_through_business_backend() {
    let (config, tenant, _identity, db) = spawn_server_with_db().await;
    let backend = BusinessBackend::new(config);
    let data = backend.load().await.unwrap();
    let sku = backend
        .create_sku("SKU-TRANSFER-HTTP", "企业调拨测试盘", true)
        .await
        .unwrap();
    let reel = backend
        .receive_reel(ReceiveInput {
            sku_id: sku.id,
            reel_code: "R-TRANSFER-HTTP".into(),
            lot_code: Some("LOT-TRANSFER".into()),
            length_m: d("120"),
            cost_value: d("1200"),
            quality_status: QualityStatus::Released,
        })
        .await
        .unwrap()
        .reel;
    let destination = cablepilot_core::domain::master::Warehouse {
        id: new_id(),
        tenant_id: tenant,
        organization_id: data.company.organization_id,
        code: "WH-DEST".into(),
        name: "调拨目的仓".into(),
    };
    let mut tx = db.begin().await.unwrap();
    tx.insert_warehouse(&destination).await.unwrap();
    tx.commit().await.unwrap();
    let created = backend
        .create_transfer_order(CreateTransferInput {
            from_warehouse_id: reel.warehouse_id,
            to_warehouse_id: destination.id,
            note: Some("企业客户端调拨闭环".into()),
            lines: vec![CreateTransferLineInput {
                line_no: 1,
                sku_id: sku.id,
                reel_id: Some(reel.id),
                lot_code: reel.lot_code.clone(),
                quality_status: QualityStatus::Released,
                quantity: d("120"),
                unit_cost_value: Decimal::ZERO,
            }],
            idempotency_key: new_id().to_string(),
        })
        .await
        .unwrap();
    let mut current = created;
    for operation in [
        TransferOrderAction::Submit,
        TransferOrderAction::Approve,
        TransferOrderAction::Ship,
        TransferOrderAction::InTransit,
    ] {
        current = backend
            .apply_transfer_order_action(TransferOrderActionInput {
                transfer_order_id: current.order.id,
                operation,
                expected_version: current.order.version,
                idempotency_key: new_id().to_string(),
            })
            .await
            .unwrap();
    }
    assert_eq!(current.order.status.as_code(), "in_transit");
    assert_eq!(current.remaining_in_transit, d("120"));
    let line_id = current.lines[0].id;
    let received = backend
        .receive_transfer_line(ReceiveTransferLineInput {
            transfer_order_id: current.order.id,
            line_id,
            received_qty: d("120"),
            expected_version: current.order.version,
            idempotency_key: new_id().to_string(),
        })
        .await
        .unwrap();
    assert_eq!(received.order.status.as_code(), "received");
    assert_eq!(received.remaining_in_transit, d("0"));
    let closed = backend
        .close_transfer_order(CloseTransferInput {
            transfer_order_id: received.order.id,
            reason: "目的仓清点无误".into(),
            expected_version: received.order.version,
            idempotency_key: new_id().to_string(),
        })
        .await
        .unwrap();
    assert_eq!(closed.order.status.as_code(), "closed");
    let stored = backend.get_transfer_order(closed.order.id).await.unwrap();
    assert_eq!(stored, closed);
    let reloaded = backend.load().await.unwrap();
    assert_eq!(reloaded.transfer_orders.len(), 1);
    assert_eq!(reloaded.transfer_orders[0].order.id, closed.order.id);
    let moved = db.get_reel(tenant, reel.id).await.unwrap().unwrap();
    assert_eq!(moved.warehouse_id, destination.id);
    assert_eq!(moved.remaining_length.value(), d("120"));
    let reconciliation = backend.reconcile_reel(reel.id).await.unwrap();
    assert!(reconciliation.consistent, "{reconciliation:?}");
}

#[tokio::test]
async fn quality_inspection_requires_independent_approval_through_business_backend() {
    let (config, tenant, identity, db) = spawn_server_with_db().await;
    let admin = BusinessBackend::new(config.clone());
    let sku = admin
        .create_sku("SKU-QUALITY-HTTP", "企业质检测试盘", true)
        .await
        .unwrap();
    let receive = |reel_code: &str| ReceiveInput {
        sku_id: sku.id,
        reel_code: reel_code.into(),
        lot_code: None,
        length_m: d("80"),
        cost_value: d("800"),
        quality_status: QualityStatus::Released,
    };
    let submitter = identity
        .create_user(
            tenant,
            NewUser {
                login_name: "quality-submitter".into(),
                display_name: "质检提交人".into(),
                password: Some("quality-password".into()),
            },
            &["warehouse"],
        )
        .await
        .unwrap();
    let approver = identity
        .create_user(
            tenant,
            NewUser {
                login_name: "quality-approver".into(),
                display_name: "质检审批人".into(),
                password: Some("quality-password".into()),
            },
            &["manager"],
        )
        .await
        .unwrap();
    identity
        .create_user(
            tenant,
            NewUser {
                login_name: "quality-reader".into(),
                display_name: "只读销售".into(),
                password: Some("quality-password".into()),
            },
            &["sales"],
        )
        .await
        .unwrap();
    let warehouse = BusinessBackend::new(ServerConfig {
        server_url: config.server_url.clone(),
        api_token: login_token(&config, "quality-submitter").await,
    });
    let manager = BusinessBackend::new(ServerConfig {
        server_url: config.server_url.clone(),
        api_token: login_token(&config, "quality-approver").await,
    });
    let sales = BusinessBackend::new(ServerConfig {
        server_url: config.server_url.clone(),
        api_token: login_token(&config, "quality-reader").await,
    });

    let reel = admin
        .receive_reel(receive("R-QUALITY-SELF"))
        .await
        .unwrap()
        .reel;
    let pending = admin
        .submit_quality_inspection(SubmitQualityInput {
            reel_id: reel.id,
            reason: "入库外观复核".into(),
            expected_reel_version: reel.version,
            idempotency_key: new_id().to_string(),
        })
        .await
        .unwrap();
    assert_eq!(
        pending.inspection.status,
        cablepilot_core::domain::quality::QualityInspectionStatus::PendingApproval
    );
    assert_eq!(pending.reel.quality_status.as_code(), "pending");
    assert_eq!(pending.reel.status.as_code(), "frozen");
    let missing_key = reqwest::Client::new()
        .post(format!(
            "{}/api/v1/quality/inspections/{}/decide",
            config.server_url, pending.inspection.id
        ))
        .bearer_auth(&config.api_token)
        .json(&serde_json::json!({
            "decision": "release",
            "reason": "缺少幂等键",
            "expected_inspection_version": pending.inspection.version,
            "expected_reel_version": pending.reel.version
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(missing_key.status(), reqwest::StatusCode::BAD_REQUEST);
    let self_approval_error = admin
        .decide_quality_inspection(DecideQualityInput {
            inspection_id: pending.inspection.id,
            decision: QualityDecision::Release,
            reason: "不能审批自己的检查".into(),
            scrap_disposition: None,
            expected_inspection_version: pending.inspection.version,
            expected_reel_version: pending.reel.version,
            idempotency_key: new_id().to_string(),
        })
        .await
        .unwrap_err();
    assert!(
        matches!(
            &self_approval_error,
            cablepilot_core::AppError::Conflict(detail)
                if detail.contains("self_approval_forbidden")
        ),
        "{self_approval_error:?}"
    );
    let release_input = DecideQualityInput {
        inspection_id: pending.inspection.id,
        decision: QualityDecision::Release,
        reason: "外观与长度复核通过".into(),
        scrap_disposition: None,
        expected_inspection_version: pending.inspection.version,
        expected_reel_version: pending.reel.version,
        idempotency_key: new_id().to_string(),
    };
    let released = manager
        .decide_quality_inspection(release_input.clone())
        .await
        .unwrap();
    assert_eq!(
        manager
            .decide_quality_inspection(release_input)
            .await
            .unwrap(),
        released
    );
    assert_eq!(released.inspection.approved_by, Some(approver.id));
    assert_eq!(released.reel.quality_status.as_code(), "released");
    assert_eq!(released.reel.remaining_length.value(), d("80"));
    assert!(sales.list_quality_inspections(reel.id).await.is_ok());
    assert!(matches!(
        sales
            .submit_quality_inspection(SubmitQualityInput {
                reel_id: reel.id,
                reason: "无提交权限".into(),
                expected_reel_version: released.reel.version,
                idempotency_key: new_id().to_string(),
            })
            .await,
        Err(cablepilot_core::AppError::Forbidden(_))
    ));

    let reject_reel = admin
        .receive_reel(receive("R-QUALITY-REJECT"))
        .await
        .unwrap()
        .reel;
    let reject_pending = warehouse
        .submit_quality_inspection(SubmitQualityInput {
            reel_id: reject_reel.id,
            reason: "标识不符合验收要求".into(),
            expected_reel_version: reject_reel.version,
            idempotency_key: new_id().to_string(),
        })
        .await
        .unwrap();
    let rejected = manager
        .decide_quality_inspection(DecideQualityInput {
            inspection_id: reject_pending.inspection.id,
            decision: QualityDecision::Reject,
            reason: "退回供应商重新标识".into(),
            scrap_disposition: None,
            expected_inspection_version: reject_pending.inspection.version,
            expected_reel_version: reject_pending.reel.version,
            idempotency_key: new_id().to_string(),
        })
        .await
        .unwrap();
    assert_eq!(
        rejected.inspection.status,
        cablepilot_core::domain::quality::QualityInspectionStatus::Rejected
    );
    assert_eq!(rejected.reel.quality_status.as_code(), "rejected");
    assert_eq!(rejected.reel.status.as_code(), "frozen");
    assert_eq!(rejected.reel.remaining_length.value(), d("80"));
    assert!(
        manager
            .reconcile_reel(reject_reel.id)
            .await
            .unwrap()
            .consistent
    );

    let scrap_reel = admin
        .receive_reel(receive("R-QUALITY-SCRAP"))
        .await
        .unwrap()
        .reel;
    let scrap_input = SubmitQualityInput {
        reel_id: scrap_reel.id,
        reason: "护套破损，申请报废".into(),
        expected_reel_version: scrap_reel.version,
        idempotency_key: new_id().to_string(),
    };
    let scrap_pending = warehouse
        .submit_quality_inspection(scrap_input.clone())
        .await
        .unwrap();
    let replayed = warehouse
        .submit_quality_inspection(scrap_input)
        .await
        .unwrap();
    assert_eq!(replayed, scrap_pending);
    assert_eq!(scrap_pending.inspection.submitted_by, submitter.id);
    let scrapped = manager
        .decide_quality_inspection(DecideQualityInput {
            inspection_id: scrap_pending.inspection.id,
            decision: QualityDecision::Scrap,
            reason: "确认无法修复，冲销库存".into(),
            scrap_disposition: Some(cablepilot_core::domain::quality::ScrapDisposition::Recycled),
            expected_inspection_version: scrap_pending.inspection.version,
            expected_reel_version: scrap_pending.reel.version,
            idempotency_key: new_id().to_string(),
        })
        .await
        .unwrap();
    assert_eq!(
        scrapped.inspection.status,
        cablepilot_core::domain::quality::QualityInspectionStatus::Scrapped
    );
    assert_eq!(scrapped.reel.remaining_length.value(), Decimal::ZERO);
    assert_eq!(scrapped.reel.remaining_cost_value.value(), Decimal::ZERO);
    let stored = db.get_reel(tenant, scrap_reel.id).await.unwrap().unwrap();
    assert_eq!(stored.remaining_length.value(), Decimal::ZERO);
    let history = manager
        .list_quality_inspections(scrap_reel.id)
        .await
        .unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0], scrapped.inspection);
    assert_eq!(
        manager
            .get_quality_inspection(scrapped.inspection.id)
            .await
            .unwrap(),
        scrapped.inspection
    );
    assert!(
        manager
            .reconcile_reel(scrap_reel.id)
            .await
            .unwrap()
            .consistent
    );
}

#[tokio::test]
async fn shipment_signoff_exception_evidence_and_close_use_real_http_routes() {
    use cablepilot_core::domain::attachment::{AttachmentSourceType, AttachmentVisibility};
    use cablepilot_core::domain::shipment::{
        DeliveryExceptionStatus, DeliveryExceptionType, ShipmentStatus, SignoffStatus,
    };

    let (config, _tenant, _identity) = spawn_server().await;
    let backend = BusinessBackend::new(config);
    let sku = backend
        .create_sku("SKU-SHIPMENT-HTTP", "物流签收测试盘", true)
        .await
        .unwrap();
    let customer = backend
        .create_partner(CreatePartnerInput {
            partner_code: "CUST-SHIPMENT-HTTP".into(),
            partner_type: PartnerType::Customer,
            legal_name: "物流签收测试客户".into(),
            display_name: "物流签收测试客户".into(),
            phone: None,
            email: None,
            payment_term_days: 0,
            credit_limit: Decimal::ZERO,
        })
        .await
        .unwrap();
    let (order, order_lines) = backend
        .create_sales_order(CreateSalesOrderInput {
            customer_id: customer.id,
            team_id: None,
            lines: vec![CreateSalesOrderLineInput {
                sku_id: sku.id,
                ordered_qty: d("40"),
                unit_price: d("20"),
            }],
            note: Some("物流签收真实来源".into()),
        })
        .await
        .unwrap();
    backend
        .confirm_sales_order(order.id, order.version)
        .await
        .unwrap();
    let reel = backend
        .receive_reel(ReceiveInput {
            sku_id: sku.id,
            reel_code: "R-SHIPMENT-HTTP".into(),
            lot_code: Some("LOT-SHIPMENT-001".into()),
            length_m: d("100"),
            cost_value: d("1000"),
            quality_status: QualityStatus::Released,
        })
        .await
        .unwrap()
        .reel;
    backend
        .reserve_order_line(ReserveOrderLineInput {
            order_id: order.id,
            line_id: order_lines[0].id,
            reel_id: Some(reel.id),
            quantity: d("40"),
            allocation_rule: "fifo".into(),
        })
        .await
        .unwrap();
    backend
        .deliver_sales_line(DeliverLineInput {
            order_id: order.id,
            line_id: order_lines[0].id,
            mode: cablepilot_core::domain::sales::DeliveryMode::Cut {
                reel_id: reel.id,
                planned: d("40"),
                actual: d("40"),
                loss: d("0"),
                tolerance: d("0.5"),
            },
            idempotency_key: "shipment-http-source-delivery".into(),
        })
        .await
        .unwrap();
    let deliveries = backend.list_sales_deliveries(Some(order.id)).await.unwrap();
    assert_eq!(deliveries.len(), 1);
    let delivery = deliveries[0].0.clone();

    let created = backend
        .create_shipment(CreateShipmentInput {
            sales_delivery_id: delivery.id,
            document_no: "SH-HTTP-001".into(),
            carrier: Some("测试承运".into()),
            tracking_no: Some("TRACK-HTTP-001".into()),
            idempotency_key: "shipment-http-create".into(),
        })
        .await
        .unwrap();
    let shipment_id = created.shipment.id;
    assert_eq!(created.shipment.status, ShipmentStatus::Draft);
    assert_eq!(created.lines.len(), 1);
    assert_eq!(created.lines[0].shipped_qty, d("40"));
    assert_eq!(
        created.lines[0].sales_delivery_line_id,
        deliveries[0].1[0].id
    );
    assert_eq!(backend.list_shipments().await.unwrap()[0], created);
    assert_eq!(backend.get_shipment(shipment_id).await.unwrap(), created);

    backend
        .record_shipment_tracking_event(RecordShipmentTrackingInput {
            shipment_id,
            expected_version: created.shipment.version,
            event_type: "picked_up".into(),
            description: Some("承运商已提货".into()),
            location: Some("上海仓".into()),
            occurred_at: "2026-11-25T08:00:00Z".into(),
            new_status: Some(ShipmentStatus::InTransit),
            idempotency_key: "shipment-http-dispatch".into(),
        })
        .await
        .unwrap();
    let in_transit = backend.get_shipment(shipment_id).await.unwrap();
    assert_eq!(in_transit.shipment.status, ShipmentStatus::InTransit);

    let invalid_lines = vec![ShipmentSignoffLineInput {
        shipment_line_id: created.lines[0].id,
        signed_qty: d("39"),
        refused_qty: d("2"),
        unresolved_qty: Decimal::ZERO,
    }];
    assert!(backend
        .create_shipment_signoff(CreateShipmentSignoffInput {
            shipment_id,
            receiver_name: "现场签收人".into(),
            note: None,
            lines: invalid_lines,
            idempotency_key: "shipment-http-invalid-signoff".into(),
        })
        .await
        .is_err());
    let (signoff, signoff_lines) = backend
        .create_shipment_signoff(CreateShipmentSignoffInput {
            shipment_id,
            receiver_name: "现场签收人".into(),
            note: Some("短缺 2 米".into()),
            lines: vec![ShipmentSignoffLineInput {
                shipment_line_id: created.lines[0].id,
                signed_qty: d("38"),
                refused_qty: d("2"),
                unresolved_qty: Decimal::ZERO,
            }],
            idempotency_key: "shipment-http-create-signoff".into(),
        })
        .await
        .unwrap();
    assert_eq!(signoff.status, SignoffStatus::Draft);
    let confirmed = backend
        .confirm_shipment_signoff(ConfirmShipmentSignoffInput {
            shipment_id,
            expected_version: in_transit.shipment.version,
            signed_at: "2026-11-25T10:00:00Z".into(),
            idempotency_key: "shipment-http-confirm-signoff".into(),
        })
        .await
        .unwrap();
    assert_eq!(confirmed.shipment.status, ShipmentStatus::Signed);
    assert_eq!(
        confirmed.signoff.as_ref().unwrap().0.status,
        SignoffStatus::Confirmed
    );

    let exception = backend
        .open_shipment_exception(OpenShipmentExceptionInput {
            shipment_id,
            signoff_line_id: Some(signoff_lines[0].id),
            exception_type: DeliveryExceptionType::Shortage,
            description: "到场短缺 2 米".into(),
            idempotency_key: "shipment-http-open-exception".into(),
        })
        .await
        .unwrap();
    assert_eq!(exception.status, DeliveryExceptionStatus::Open);
    let attachment = backend
        .upload_attachment(UploadAttachmentInput {
            source_type: AttachmentSourceType::SalesDelivery,
            source_id: delivery.id,
            original_name: "shortage-evidence.txt".into(),
            declared_mime: "text/plain".into(),
            visibility: AttachmentVisibility::Organization,
            idempotency_key: "shipment-http-evidence-upload".into(),
            content: "短缺凭证：现场测量 38 米，短缺 2 米".as_bytes().to_vec(),
        })
        .await
        .unwrap();
    assert_eq!(attachment.source_id, delivery.id);
    assert_eq!(
        backend
            .list_attachments(AttachmentSourceType::SalesDelivery, delivery.id)
            .await
            .unwrap(),
        vec![attachment.clone()]
    );
    let evidence = backend
        .link_shipment_evidence(LinkShipmentEvidenceInput {
            shipment_id,
            attachment_id: attachment.id,
            signoff_id: None,
            exception_id: Some(exception.id),
            idempotency_key: "shipment-http-link-evidence".into(),
        })
        .await
        .unwrap();
    assert_eq!(evidence.exception_id, Some(exception.id));
    assert!(matches!(
        backend
            .record_shipment_tracking_event(RecordShipmentTrackingInput {
                shipment_id,
                expected_version: confirmed.shipment.version,
                event_type: "closed".into(),
                description: None,
                location: None,
                occurred_at: "2026-11-25T11:00:00Z".into(),
                new_status: Some(ShipmentStatus::Closed),
                idempotency_key: "shipment-http-close-before-resolve".into(),
            })
            .await,
        Err(AppError::Validation(_))
    ));
    let resolved = backend
        .resolve_shipment_exception(ResolveShipmentExceptionInput {
            shipment_id,
            exception_id: exception.id,
            expected_version: exception.version,
            resolution_note: "已与客户确认按实收数量结算".into(),
            idempotency_key: "shipment-http-resolve-exception".into(),
        })
        .await
        .unwrap();
    assert_eq!(resolved.status, DeliveryExceptionStatus::Resolved);
    backend
        .record_shipment_tracking_event(RecordShipmentTrackingInput {
            shipment_id,
            expected_version: confirmed.shipment.version,
            event_type: "closed".into(),
            description: Some("签收与异常处理完成".into()),
            location: None,
            occurred_at: "2026-11-25T11:00:00Z".into(),
            new_status: Some(ShipmentStatus::Closed),
            idempotency_key: "shipment-http-close".into(),
        })
        .await
        .unwrap();
    let closed = backend.get_shipment(shipment_id).await.unwrap();
    assert_eq!(closed.shipment.status, ShipmentStatus::Closed);
    assert_eq!(
        closed.exceptions[0].status,
        DeliveryExceptionStatus::Resolved
    );
    assert_eq!(closed.evidence_links, vec![evidence]);
    assert!(closed
        .tracking_events
        .iter()
        .any(|event| event.event_type == "closed"));
    let data = backend.load().await.unwrap();
    assert_eq!(data.shipments, vec![closed]);
}

#[tokio::test]
async fn finance_document_void_http_request_replays_and_preserves_version_contract() {
    let (config, _, _, db) = spawn_server_with_db().await;
    let backend = BusinessBackend::new(config);
    let data = backend.load().await.unwrap();
    let document = FinanceDocument {
        id: new_id(),
        tenant_id: data.company.tenant_id,
        organization_id: data.company.organization_id,
        document_no: "FIN-BUSINESS-VOID".into(),
        direction: FinanceDirection::Receivable,
        partner_id: None,
        source_document_type: "sales_order".into(),
        source_document_id: new_id(),
        amount: Money::new(Decimal::from(80), "amount").unwrap(),
        settled_amount: Money::ZERO,
        status: FinanceStatus::Open,
        due_date: None,
        version: 1,
    };
    let mut tx = db.begin().await.unwrap();
    tx.insert_finance_document(&document).await.unwrap();
    tx.commit().await.unwrap();

    let input = VoidFinanceDocumentInput {
        document_id: document.id,
        expected_version: document.version,
        reason: "重复登记作废".into(),
        idempotency_key: "business-finance-void".into(),
    };
    let voided = backend.void_finance_document(input.clone()).await.unwrap();
    let replay = backend.void_finance_document(input).await.unwrap();
    assert_eq!(voided, replay);
    assert_eq!(voided.status, FinanceStatus::Void);
    assert_eq!(voided.version, 2);
    assert!(matches!(
        backend
            .void_finance_document(VoidFinanceDocumentInput {
                document_id: document.id,
                expected_version: 2,
                reason: "重复登记作废".into(),
                idempotency_key: "business-finance-void-again".into(),
            })
            .await,
        Err(AppError::Conflict(_))
    ));
    let documents = backend.list_finance_documents().await.unwrap();
    assert_eq!(
        documents
            .iter()
            .find(|document| document.id == document.id)
            .unwrap()
            .status,
        FinanceStatus::Void
    );
}
