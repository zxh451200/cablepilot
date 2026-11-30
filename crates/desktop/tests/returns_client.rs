//! 退货 Business 模式端到端回归：真实 Axum router + 内存 SQLite。
//!
//! 所有业务写入和列表读取均通过 `BusinessBackend`；数据库只用于核对router 未暴露的库存流水、余额和 AR 贷项。

use cablepilot_core::ai::AiToolRegistry;
use cablepilot_core::domain::identity::{permission, AuthContext, NewUser};
use cablepilot_core::domain::inventory::BalanceKey;
use cablepilot_core::domain::partner::PartnerType;
use cablepilot_core::domain::purchase::{FinanceDirection, FinanceStatus};
use cablepilot_core::domain::reel::{CableReel, QualityStatus, ReelStatus};
use cablepilot_core::domain::reservation::ReservationStatus;
use cablepilot_core::domain::sales::{
    ApprovalStatus, DeliveryMode, SalesOrderStatus, SalesReturnStatus,
};
use cablepilot_core::export::ExportService;
use cablepilot_core::repository::Database as _;
use cablepilot_core::services::{
    AttachmentService, FinanceService, FulfillmentService, IdentityService, InventoryService,
    PartnerService, PurchaseService, QualityService, SalesService, SetupService,
};
use cablepilot_desktop::backend::{
    BusinessBackend, CreateOrderInput, CreateOrderLineInput, CreatePartnerInput,
    CreatePurchaseReturnInput, CreateReceiptInput, CreateReceiptLineInput, CreateSalesOrderInput,
    CreateSalesOrderLineInput, CreateSalesReturnInput, DeliverLineInput, PostPurchaseReturnInput,
    PostSalesReturnInput, PurchaseReturnAction, PurchaseReturnActionInput, PurchaseReturnLineInput,
    ReceiveInput, ReserveOrderLineInput, SalesReturnAction, SalesReturnActionInput,
    SalesReturnLineInput, ServerConfig, UpdatePurchaseReturnInput, WorkspaceBackend,
};
use rust_decimal::Decimal;
use std::str::FromStr;
use std::sync::Arc;

const TOKEN: &str = "test-token-0123456789abcdef0123456789abcdef";

fn d(text: &str) -> Decimal {
    Decimal::from_str(text).unwrap()
}

/// 与 business_client.rs 相同装配：内存 SQLite、默认角色、bootstrap admin、随机端口。
async fn spawn_server_with_db() -> (
    ServerConfig,
    uuid::Uuid,
    Arc<cablepilot_storage::SqliteDatabase>,
) {
    let db = Arc::new(
        cablepilot_storage::SqliteDatabase::open_in_memory()
            .await
            .unwrap(),
    );
    let setup = SetupService::new(db.clone());
    let company = setup.create_company("退货回归测试有限公司").await.unwrap();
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
            eprintln!("CablePilot returns test server stopped: {error}");
        }
    });
    (
        ServerConfig {
            server_url: format!("http://{addr}"),
            api_token: TOKEN.to_string(),
        },
        company.tenant_id,
        db,
    )
}

fn partner_input(code: &str, name: &str, partner_type: PartnerType) -> CreatePartnerInput {
    CreatePartnerInput {
        partner_code: code.into(),
        partner_type,
        legal_name: name.into(),
        display_name: name.into(),
        phone: None,
        email: None,
        payment_term_days: 30,
        credit_limit: Decimal::ZERO,
    }
}

async fn reel_by_code(backend: &BusinessBackend, reel_code: &str) -> CableReel {
    backend
        .load()
        .await
        .unwrap()
        .reels
        .into_iter()
        .find(|reel| reel.reel_code == reel_code)
        .unwrap()
}

#[tokio::test]
async fn purchase_return_posts_stock_and_payable_credit_with_guards() {
    let (config, tenant, db) = spawn_server_with_db().await;
    let backend = BusinessBackend::new(config);
    let data = backend.load().await.unwrap();
    let warehouse_id = data.warehouse.id;
    let sku = backend
        .create_sku("SKU-PR-RETURN", "采购退货测试盘", true)
        .await
        .unwrap();
    let supplier = backend
        .create_partner(partner_input(
            "SUP-PR-RETURN",
            "采购退货测试供应商",
            PartnerType::Supplier,
        ))
        .await
        .unwrap();
    // 关联采购订单的两行真实收货单过账，供应商快照必须穿透建单、编辑和过账。
    let (order, order_lines) = backend
        .create_purchase_order(CreateOrderInput {
            supplier_id: supplier.id,
            lines: vec![
                CreateOrderLineInput {
                    sku_id: sku.id,
                    reel_count: 1,
                    expected_length_m: d("100"),
                    unit_cost: d("12.3456"),
                },
                CreateOrderLineInput {
                    sku_id: sku.id,
                    reel_count: 1,
                    expected_length_m: d("80"),
                    unit_cost: d("10"),
                },
            ],
            note: None,
        })
        .await
        .unwrap();
    backend
        .confirm_purchase_order(order.id, order.version)
        .await
        .unwrap();
    let (receipt, receipt_lines) = backend
        .create_goods_receipt(CreateReceiptInput {
            purchase_order_id: Some(order.id),
            lines: vec![
                CreateReceiptLineInput {
                    purchase_order_line_id: Some(order_lines[0].id),
                    sku_id: sku.id,
                    reel_code: "R-PR-001".into(),
                    lot_code: Some("LOT-PR-001".into()),
                    received_length_m: d("100"),
                    cost_value: d("1234.56"),
                    quality_status: QualityStatus::Released,
                },
                CreateReceiptLineInput {
                    purchase_order_line_id: Some(order_lines[1].id),
                    sku_id: sku.id,
                    reel_code: "R-PR-002".into(),
                    lot_code: Some("LOT-PR-002".into()),
                    received_length_m: d("80"),
                    cost_value: d("800"),
                    quality_status: QualityStatus::Released,
                },
            ],
            note: None,
        })
        .await
        .unwrap();
    assert_eq!(receipt.supplier_id, Some(supplier.id));
    let receipt_post = backend.post_goods_receipt(receipt.id).await.unwrap();
    assert_eq!(receipt_post.posted_lines, 2);
    assert_eq!(receipt_post.total_amount, d("2034.56"));
    let source_a = receipt_lines
        .iter()
        .find(|line| line.reel_code == "R-PR-001")
        .unwrap();
    let source_b = receipt_lines
        .iter()
        .find(|line| line.reel_code == "R-PR-002")
        .unwrap();
    let reel_a = reel_by_code(&backend, "R-PR-001").await;
    let reel_b = reel_by_code(&backend, "R-PR-002").await;

    // 超退在建单时即被原收货快照拒绝。
    let over_return = backend
        .create_purchase_return(CreatePurchaseReturnInput {
            warehouse_id,
            lines: vec![PurchaseReturnLineInput {
                receipt_line_id: source_a.id,
                reel_id: Some(reel_a.id),
                return_qty: d("100.000001"),
                reason: "超退拒绝".into(),
            }],
            note: None,
        })
        .await;
    assert!(matches!(
        over_return,
        Err(cablepilot_core::AppError::Validation(_))
    ));

    let line_a = PurchaseReturnLineInput {
        receipt_line_id: source_a.id,
        reel_id: Some(reel_a.id),
        return_qty: d("10"),
        reason: "采购退货第一行".into(),
    };
    let line_b = PurchaseReturnLineInput {
        receipt_line_id: source_b.id,
        reel_id: Some(reel_b.id),
        return_qty: d("5"),
        reason: "采购退货第二行".into(),
    };
    let (draft, draft_lines) = backend
        .create_purchase_return(CreatePurchaseReturnInput {
            warehouse_id,
            lines: vec![line_a.clone()],
            note: Some("初始一行".into()),
        })
        .await
        .unwrap();
    assert_eq!(draft.status.as_code(), "draft");
    assert_eq!(draft.version, 1);
    assert_eq!(draft_lines.len(), 1);
    assert_eq!(
        draft_lines[0].unit_cost.value(),
        source_a.cost_value.value() / source_a.received_length.value()
    );

    // 草稿整单替换为多行，保留原来源、盘号、质量和成本快照。
    let (updated, updated_lines) = backend
        .update_purchase_return(UpdatePurchaseReturnInput {
            return_id: draft.id,
            lines: vec![line_b.clone(), line_a.clone()],
            note: Some("更新为多行退货".into()),
            expected_version: draft.version,
        })
        .await
        .unwrap();
    assert_eq!(updated.version, 2);
    assert_eq!(updated_lines.len(), 2);
    assert_eq!(updated.supplier_id, Some(supplier.id));
    for line in &updated_lines {
        let source = if line.receipt_line_id == source_a.id {
            source_a
        } else {
            source_b
        };
        assert_eq!(line.warehouse_id, warehouse_id);
        assert_eq!(line.quality_status, QualityStatus::Released);
        assert_eq!(
            line.unit_cost.value(),
            source.cost_value.value() / source.received_length.value()
        );
    }
    let stale_update = backend
        .update_purchase_return(UpdatePurchaseReturnInput {
            return_id: draft.id,
            lines: vec![line_a.clone(), line_b.clone()],
            note: Some("过期版本".into()),
            expected_version: draft.version,
        })
        .await;
    assert!(matches!(
        stale_update,
        Err(cablepilot_core::AppError::Conflict(_))
    ));

    let submitted = backend
        .apply_purchase_return_action(PurchaseReturnActionInput {
            return_id: updated.id,
            action: PurchaseReturnAction::Submit,
            expected_version: updated.version,
        })
        .await
        .unwrap();
    assert_eq!(submitted.status.as_code(), "draft");
    assert_eq!(submitted.version, updated.version);
    let approved = backend
        .apply_purchase_return_action(PurchaseReturnActionInput {
            return_id: updated.id,
            action: PurchaseReturnAction::Approve,
            expected_version: submitted.version,
        })
        .await
        .unwrap();
    assert_eq!(approved.status.as_code(), "approved");
    assert!(approved.approved_at.is_some());
    let stale_post = backend
        .post_purchase_return(PostPurchaseReturnInput {
            return_id: approved.id,
            expected_version: updated.version,
            idempotency_key: "purchase-return-stale-version".into(),
        })
        .await;
    assert!(matches!(
        stale_post,
        Err(cablepilot_core::AppError::Conflict(_))
    ));

    let post_input = PostPurchaseReturnInput {
        return_id: approved.id,
        expected_version: approved.version,
        idempotency_key: "purchase-return-post-same-key".into(),
    };
    let posted = backend
        .post_purchase_return(post_input.clone())
        .await
        .unwrap();
    let replayed = backend.post_purchase_return(post_input).await.unwrap();
    assert_eq!(replayed, posted);
    assert_eq!(posted.document.status.as_code(), "posted");
    assert!(posted.document.posted_at.is_some());
    assert_eq!(posted.document.version, approved.version + 1);
    assert_eq!(posted.lines.len(), 2);
    assert_eq!(posted.postings.len(), 2);
    assert_eq!(posted.total_amount, d("173.456"));
    assert_eq!(posted.credit_note.amount.value(), d("-173.456"));
    assert_eq!(posted.credit_note.direction, FinanceDirection::Payable);
    assert_eq!(posted.credit_note.status, FinanceStatus::Open);
    assert_eq!(posted.credit_note.partner_id, Some(supplier.id));
    assert_eq!(posted.credit_note.source_document_type, "purchase_return");
    assert_eq!(posted.credit_note.source_document_id, posted.document.id);

    // 同键重放不重复扣库存或生成贷项；两个原盘的长度和成本均按原单位成本减少。
    let after_a = backend
        .load()
        .await
        .unwrap()
        .reels
        .into_iter()
        .find(|reel| reel.id == reel_a.id)
        .unwrap();
    let after_b = backend
        .load()
        .await
        .unwrap()
        .reels
        .into_iter()
        .find(|reel| reel.id == reel_b.id)
        .unwrap();
    assert_eq!(after_a.remaining_length.value(), d("90"));
    assert_eq!(after_a.remaining_cost_value.value(), d("1111.104"));
    assert_eq!(after_b.remaining_length.value(), d("75"));
    assert_eq!(after_b.remaining_cost_value.value(), d("750"));
    let ledger = db
        .list_ledger_for_document(tenant, posted.document.id)
        .await
        .unwrap();
    assert_eq!(ledger.len(), 2);
    assert_eq!(
        ledger
            .iter()
            .map(|entry| entry.quantity_delta)
            .sum::<Decimal>(),
        d("-15")
    );
    assert_eq!(
        ledger
            .iter()
            .map(|entry| entry.cost_delta.value())
            .sum::<Decimal>(),
        d("-173.456")
    );
    assert!(backend.reconcile_reel(reel_a.id).await.unwrap().consistent);
    assert!(backend.reconcile_reel(reel_b.id).await.unwrap().consistent);

    let finance = backend.list_finance_documents().await.unwrap();
    let payable = finance
        .iter()
        .find(|document| document.source_document_type == "goods_receipt")
        .unwrap();
    assert_eq!(payable.amount.value(), d("2034.56"));
    let credits: Vec<_> = finance
        .iter()
        .filter(|document| document.source_document_type == "purchase_return")
        .collect();
    assert_eq!(credits.len(), 1);
    assert_eq!(credits[0].id, posted.credit_note.id);
    assert_eq!(credits[0].amount.value(), d("-173.456"));
    let stored_returns = backend.list_purchase_returns().await.unwrap();
    let stored = stored_returns
        .iter()
        .find(|(document, _)| document.id == posted.document.id)
        .unwrap();
    assert_eq!(stored.0.status.as_code(), "posted");
    assert_eq!(stored.1.len(), 2);
}

#[tokio::test]
async fn sales_return_posts_pending_child_and_ar_credit_with_guards() {
    let (config, tenant, db) = spawn_server_with_db().await;
    let backend = BusinessBackend::new(config);
    let data = backend.load().await.unwrap();
    let warehouse_id = data.warehouse.id;
    let sku = backend
        .create_sku("SKU-SR-RETURN", "销售退货测试盘", true)
        .await
        .unwrap();
    let mut customer_input =
        partner_input("CUST-SR-RETURN", "销售退货测试客户", PartnerType::Customer);
    // 启用信用额度，使订单进入待审批状态，覆盖真实的审批 → 确认前置流程。
    customer_input.credit_limit = d("10000");
    let customer = backend.create_partner(customer_input).await.unwrap();

    // 真实收货盘 + 已审批并确认的销售订单 + 本订单本行预留 + 零切交付。
    let posting = backend
        .receive_reel(ReceiveInput {
            sku_id: sku.id,
            reel_code: "R-SR-ORIGINAL".into(),
            lot_code: Some("LOT-SR-001".into()),
            length_m: d("100"),
            cost_value: d("1000"),
            quality_status: QualityStatus::Released,
        })
        .await
        .unwrap();
    let original_reel_id = posting.reel.id;
    let (order, order_lines) = backend
        .create_sales_order(CreateSalesOrderInput {
            customer_id: customer.id,
            team_id: None,
            lines: vec![CreateSalesOrderLineInput {
                sku_id: sku.id,
                ordered_qty: d("40"),
                unit_price: d("20"),
            }],
            note: Some("销售退货真实来源".into()),
        })
        .await
        .unwrap();
    let order_approved = backend
        .approve_sales_order(order.id, order.version)
        .await
        .unwrap();
    assert_eq!(order_approved.approval_status, ApprovalStatus::Approved);
    let confirmed = backend
        .confirm_sales_order(order.id, order_approved.version)
        .await
        .unwrap();
    assert_eq!(confirmed.status, SalesOrderStatus::Confirmed);
    let reservation = backend
        .reserve_order_line(ReserveOrderLineInput {
            order_id: order.id,
            line_id: order_lines[0].id,
            reel_id: Some(original_reel_id),
            quantity: d("40"),
            allocation_rule: "fifo".into(),
        })
        .await
        .unwrap();
    assert_eq!(reservation.status, ReservationStatus::Active);
    assert_eq!(reservation.source_line_id, order_lines[0].id);
    let (delivered, amount) = backend
        .deliver_sales_line(DeliverLineInput {
            order_id: order.id,
            line_id: order_lines[0].id,
            mode: DeliveryMode::Cut {
                reel_id: original_reel_id,
                planned: d("40"),
                actual: d("40"),
                loss: d("0"),
                tolerance: d("0.5"),
            },
            idempotency_key: "sales-return-source-delivery".into(),
        })
        .await
        .unwrap();
    assert_eq!(delivered, d("40"));
    assert_eq!(amount, d("800"));
    let deliveries = backend.list_sales_deliveries(Some(order.id)).await.unwrap();
    assert_eq!(deliveries.len(), 1);
    let delivery = &deliveries[0].0;
    let delivery_line = &deliveries[0].1[0];
    assert_eq!(delivery.sales_order_id, order.id);
    assert_eq!(delivery.customer_id, customer.id);
    assert_eq!(delivery.warehouse_id, warehouse_id);
    assert_eq!(delivery_line.sales_order_line_id, order_lines[0].id);
    assert_eq!(delivery_line.delivered_qty.value(), d("40"));
    assert_eq!(delivery_line.unit_cost.value(), d("10"));
    assert_eq!(delivery_line.cost_amount.value(), d("400"));
    assert_eq!(delivery_line.sales_amount.value(), d("800"));
    let original_receivable_id = delivery_line.receivable_document_id.unwrap();
    let original_reel = backend
        .load()
        .await
        .unwrap()
        .reels
        .into_iter()
        .find(|reel| reel.id == original_reel_id)
        .unwrap();
    assert_eq!(original_reel.remaining_length.value(), d("60"));
    assert_eq!(original_reel.remaining_cost_value.value(), d("600"));

    let over_return = backend
        .create_sales_return(CreateSalesReturnInput {
            customer_id: customer.id,
            warehouse_id,
            lines: vec![SalesReturnLineInput {
                delivery_line_id: delivery_line.id,
                return_qty: d("40.000001"),
                reason: "超退拒绝".into(),
            }],
            note: None,
        })
        .await;
    assert!(matches!(
        over_return,
        Err(cablepilot_core::AppError::Validation(_))
    ));

    let (draft, draft_lines) = backend
        .create_sales_return(CreateSalesReturnInput {
            customer_id: customer.id,
            warehouse_id,
            lines: vec![SalesReturnLineInput {
                delivery_line_id: delivery_line.id,
                return_qty: d("15"),
                reason: "客户退回未使用电缆".into(),
            }],
            note: Some("销售退货待检".into()),
        })
        .await
        .unwrap();
    assert_eq!(draft.status, SalesReturnStatus::Draft);
    assert_eq!(draft_lines.len(), 1);
    assert_eq!(draft_lines[0].delivery_line_id, delivery_line.id);
    assert_eq!(draft_lines[0].original_unit_cost, delivery_line.unit_cost);
    assert_eq!(draft_lines[0].original_unit_price, delivery_line.unit_price);

    // 审批后使用旧版本过账必须冲突，不能产生部分库存或财务写入。
    let stale_approve = backend
        .apply_sales_return_action(SalesReturnActionInput {
            return_id: draft.id,
            action: SalesReturnAction::Approve,
            expected_version: 0,
            reason: None,
        })
        .await;
    assert!(matches!(
        stale_approve,
        Err(cablepilot_core::AppError::Conflict(_))
    ));
    let approved = backend
        .apply_sales_return_action(SalesReturnActionInput {
            return_id: draft.id,
            action: SalesReturnAction::Approve,
            expected_version: draft.version,
            reason: None,
        })
        .await
        .unwrap();
    assert_eq!(approved.status, SalesReturnStatus::Approved);
    assert_eq!(approved.version, 2);
    let stale_post = backend
        .post_sales_return(PostSalesReturnInput {
            return_id: approved.id,
            expected_version: draft.version,
            idempotency_key: "sales-return-stale-version".into(),
        })
        .await;
    assert!(matches!(
        stale_post,
        Err(cablepilot_core::AppError::Conflict(_))
    ));

    let post_input = PostSalesReturnInput {
        return_id: approved.id,
        expected_version: approved.version,
        idempotency_key: "sales-return-post-same-key".into(),
    };
    let posted = backend.post_sales_return(post_input.clone()).await.unwrap();
    let replayed = backend.post_sales_return(post_input).await.unwrap();
    assert_eq!(replayed, posted);
    assert_eq!(posted.status, SalesReturnStatus::Posted);
    assert_eq!(posted.version, approved.version + 1);
    assert!(posted.posted_at.is_some());

    let stored_returns = backend.list_sales_returns().await.unwrap();
    let (stored_return, stored_lines) = stored_returns
        .iter()
        .find(|(document, _)| document.id == posted.id)
        .unwrap();
    assert_eq!(stored_return.status, SalesReturnStatus::Posted);
    assert_eq!(stored_lines.len(), 1);
    let stored_line = &stored_lines[0];
    assert_eq!(stored_line.return_qty.value(), d("15"));
    assert_eq!(stored_line.original_unit_cost, delivery_line.unit_cost);
    assert_eq!(stored_line.cost_amount.value(), d("150"));
    assert_eq!(stored_line.credit_amount.value(), d("300"));
    let child_id = stored_line
        .returned_reel_id
        .expect("盘号商品退货必须生成子盘");
    assert!(stored_line.ledger_entry_id.is_some());
    let child = backend
        .load()
        .await
        .unwrap()
        .reels
        .into_iter()
        .find(|reel| reel.id == child_id)
        .unwrap();
    assert_ne!(child.id, original_reel_id);
    assert_eq!(child.parent_reel_id, Some(original_reel_id));
    assert_eq!(child.sku_id, sku.id);
    assert_eq!(child.warehouse_id, warehouse_id);
    assert_eq!(child.lot_code.as_deref(), Some("LOT-SR-001"));
    assert_eq!(child.remaining_length.value(), d("15"));
    assert_eq!(child.remaining_cost_value.value(), d("150"));
    assert_eq!(child.quality_status, QualityStatus::Pending);
    assert_eq!(child.status, ReelStatus::Quarantined);
    assert!(child.reel_code.contains(&original_reel.reel_code));

    // 待检子盘只增加 on_hand + blocked，不增加可用库存；原交付盘不被退货修改。
    let key = BalanceKey {
        tenant_id: tenant,
        organization_id: data.company.organization_id,
        warehouse_id,
        location_id: child.location_id,
        sku_id: sku.id,
        reel_id: Some(child_id),
        lot_code: child.lot_code.clone(),
        quality_status: QualityStatus::Pending.as_code().into(),
    };
    let balance = db.get_balance(&key).await.unwrap().unwrap();
    assert_eq!(balance.on_hand, d("15"));
    assert_eq!(balance.blocked, d("15"));
    assert_eq!(balance.reserved, Decimal::ZERO);
    assert_eq!(balance.available(), Decimal::ZERO);
    let unchanged_original = backend
        .load()
        .await
        .unwrap()
        .reels
        .into_iter()
        .find(|reel| reel.id == original_reel_id)
        .unwrap();
    assert_eq!(
        unchanged_original.remaining_length,
        original_reel.remaining_length
    );
    assert_eq!(
        unchanged_original.remaining_cost_value,
        original_reel.remaining_cost_value
    );
    let child_history = backend.reel_history(child_id).await.unwrap();
    assert_eq!(child_history.len(), 1);
    assert_eq!(child_history[0].event_type, "sales_return_received_pending");
    assert_eq!(child_history[0].blocked_delta_m, d("15"));
    let return_ledger = db
        .list_ledger_for_document(tenant, posted.id)
        .await
        .unwrap();
    assert_eq!(return_ledger.len(), 1);
    assert_eq!(return_ledger[0].id, stored_line.ledger_entry_id.unwrap());
    assert_eq!(return_ledger[0].quantity_delta, d("15"));
    assert_eq!(return_ledger[0].cost_delta.value(), d("150"));
    assert_eq!(return_ledger[0].blocked_delta, d("15"));

    // 同键重放只保留一张 AR 贷项，并正确冲减原应收；原应收单本身不被改写。
    let credits = db.list_sales_return_credits(tenant).await.unwrap();
    assert_eq!(credits.len(), 1);
    let credit = &credits[0];
    assert_eq!(credit.sales_return_id, posted.id);
    assert_eq!(credit.sales_return_line_id, stored_line.id);
    assert_eq!(credit.original_receivable_id, original_receivable_id);
    assert_eq!(credit.customer_id, customer.id);
    assert_eq!(credit.amount.value(), d("300"));
    assert_eq!(credit.original_unit_price, delivery_line.unit_price);
    assert_eq!(credit.status, "issued");
    let finance = backend.list_finance_documents().await.unwrap();
    assert_eq!(finance.len(), 1);
    assert_eq!(finance[0].id, original_receivable_id);
    assert_eq!(finance[0].direction, FinanceDirection::Receivable);
    assert_eq!(finance[0].amount.value(), d("800"));
    let updated_delivery = backend.list_sales_deliveries(Some(order.id)).await.unwrap();
    assert_eq!(updated_delivery[0].1.len(), 1);
    let updated_line = &updated_delivery[0].1[0];
    assert_eq!(updated_line.returned_qty.value(), d("15"));
    assert_eq!(updated_line.returned_cost.value(), d("150"));
    assert_eq!(updated_line.returned_credit.value(), d("300"));
    assert_eq!(updated_line.remaining_returnable(), d("25"));
}
