use cablepilot_core::domain::identity::{
    permission, AccessEffect, AuthContext, AuthorizationPolicy, DataScopeRule, FieldPermissionRule,
    ScopeType,
};
use cablepilot_core::domain::ids::{new_id, OrganizationId, TenantId, UserId};
use cablepilot_core::domain::inventory::NewTransferOrderLine;
use cablepilot_core::domain::master::{Company, Warehouse};
use cablepilot_core::domain::partner::PartnerType;
use cablepilot_core::domain::print::{
    PrintFailure, PrintJobStatus, PrintMargins, PrintOrientation, PrintPaper, PrintPrinter,
    PrintSourceType,
};
use cablepilot_core::domain::purchase::{
    FinanceDirection, FinanceDocument, FinanceStatus, GoodsReceipt, GoodsReceiptLine,
    GoodsReceiptStatus, NewPurchaseOrderLine, PurchaseOrderStatus,
};
use cablepilot_core::domain::quality::QualityInspection;
use cablepilot_core::domain::quantity::{Meters, Money};
use cablepilot_core::domain::quote::NewQuoteLine;
use cablepilot_core::domain::reel::{CableReel, NewReel, QualityStatus};
use cablepilot_core::domain::sales::{
    NewSalesOrderLine, SalesDelivery, SalesDeliveryLine, SalesOrderStatus,
};
use cablepilot_core::repository::Database;
use cablepilot_core::services::inventory::CreateTransferOrderCommand;
use cablepilot_core::services::printing::{
    PreparePrintCommand, PrintService, GOODS_RECEIPT_TEMPLATE_ID, PARTNER_STATEMENT_TEMPLATE_ID,
    PURCHASE_ORDER_TEMPLATE_ID, QUALITY_INSPECTION_TEMPLATE_ID, REEL_TEMPLATE_ID,
    SALES_DELIVERY_TEMPLATE_ID, SALES_QUOTE_TEMPLATE_ID, STOCK_COUNT_TEMPLATE_ID,
    TRANSFER_ORDER_TEMPLATE_ID,
};
use cablepilot_core::services::{
    InventoryService, PartnerService, PurchaseService, QuoteService, SalesService, SetupService,
};
use cablepilot_core::AppError;
use cablepilot_storage::SqliteDatabase;
use rust_decimal::Decimal;
use std::sync::Arc;

fn command(source_id: uuid::Uuid, version: i64) -> PreparePrintCommand {
    PreparePrintCommand {
        source_type: PrintSourceType::SalesOrder,
        source_id,
        source_version: version,
        command: cablepilot_core::domain::print::PrintCommand {
            paper: PrintPaper {
                name: "A4".into(),
                width_mm: 210,
                height_mm: 297,
            },
            orientation: PrintOrientation::Portrait,
            margins: PrintMargins {
                top_mm: 15,
                right_mm: 15,
                bottom_mm: 15,
                left_mm: 15,
            },
            copies: 1,
            font_family: "Noto Sans SC".into(),
            font_sha256: "a".repeat(64),
            logo_sha256: None,
        },
        terminal_id: "test-terminal".into(),
    }
}

fn source_command(
    source_type: PrintSourceType,
    source_id: uuid::Uuid,
    version: i64,
) -> PreparePrintCommand {
    let mut request = command(source_id, version);
    request.source_type = source_type;
    request
}

fn purchase_command(source_id: uuid::Uuid, version: i64) -> PreparePrintCommand {
    source_command(PrintSourceType::PurchaseOrder, source_id, version)
}

fn assert_keys(value: &serde_json::Value, expected: &[&str]) {
    let mut actual: Vec<_> = value
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    let mut expected = expected.to_vec();
    actual.sort_unstable();
    expected.sort_unstable();
    assert_eq!(actual, expected);
}

fn test_actor(tenant_id: TenantId, _organization_id: OrganizationId) -> AuthContext {
    AuthContext {
        tenant_id,
        user_id: UserId::new_v4(),
        display_name: "打印测试员".into(),
        permissions: permission::ALL
            .iter()
            .map(|value| value.to_string())
            .collect(),
        authorization: AuthorizationPolicy::unrestricted(),
        team_ids: Vec::new(),
    }
}

async fn fixture() -> (
    Arc<SqliteDatabase>,
    PrintService,
    cablepilot_core::domain::master::Company,
    cablepilot_core::domain::master::Warehouse,
    uuid::Uuid,
    i64,
) {
    let db = Arc::new(SqliteDatabase::open_in_memory().await.unwrap());
    let setup = SetupService::new(db.clone());
    let company = setup.create_company("打印测试公司").await.unwrap();
    let warehouse = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
    let sku = setup
        .create_sku(company.tenant_id, "PRINT-SKU", "打印测试线缆", true)
        .await
        .unwrap();
    let partners = PartnerService::new(db.clone());
    let customer = partners
        .create_partner(
            company.tenant_id,
            "PRINT-CUSTOMER",
            PartnerType::Customer,
            "打印测试客户有限公司",
            "打印客户",
            None,
            Some("13800000000".into()),
            None,
            30,
            Decimal::ZERO,
        )
        .await
        .unwrap();
    let sales = SalesService::new(db.clone(), InventoryService::new(db.clone()));
    let (order, _) = sales
        .create_order(
            company.tenant_id,
            company.organization_id,
            customer.id,
            warehouse.id,
            vec![NewSalesOrderLine {
                sku_id: sku.id,
                ordered_qty: Decimal::from(12),
                unit_price: Decimal::from(18),
            }],
            Some("请安排配送".into()),
        )
        .await
        .unwrap();
    let version = order.version;
    assert_eq!(order.status, SalesOrderStatus::Draft);
    (
        db.clone(),
        PrintService::new(db),
        company,
        warehouse,
        order.id,
        version,
    )
}

struct PurchaseFixture {
    db: Arc<SqliteDatabase>,
    printing: PrintService,
    company: Company,
    warehouse: Warehouse,
    other_warehouse: Warehouse,
    order_id: uuid::Uuid,
    version: i64,
}

async fn purchase_fixture() -> PurchaseFixture {
    let db = Arc::new(SqliteDatabase::open_in_memory().await.unwrap());
    let setup = SetupService::new(db.clone());
    let company = setup.create_company("采购打印测试公司").await.unwrap();
    let warehouse = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
    let other_warehouse = Warehouse {
        id: new_id(),
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        code: "WH02".into(),
        name: "备用仓库".into(),
    };
    let mut tx = db.begin().await.unwrap();
    tx.insert_warehouse(&other_warehouse).await.unwrap();
    tx.commit().await.unwrap();
    let sku = setup
        .create_sku(company.tenant_id, "PRINT-PO-SKU", "采购测试线缆", true)
        .await
        .unwrap();
    let supplier = PartnerService::new(db.clone())
        .create_partner(
            company.tenant_id,
            "PRINT-SUPPLIER",
            PartnerType::Supplier,
            "采购测试供应商有限公司",
            "采购供应商",
            None,
            Some("13900000000".into()),
            None,
            30,
            Decimal::ZERO,
        )
        .await
        .unwrap();
    let purchase = PurchaseService::new(db.clone(), InventoryService::new(db.clone()));
    let (order, lines) = purchase
        .create_order(
            company.tenant_id,
            company.organization_id,
            supplier.id,
            warehouse.id,
            vec![NewPurchaseOrderLine {
                sku_id: sku.id,
                reel_count: 4,
                expected_length: Decimal::from(500),
                unit_cost: Decimal::new(125, 1),
            }],
            Some("采购测试备注".into()),
        )
        .await
        .unwrap();
    assert_eq!(order.status, PurchaseOrderStatus::Draft);
    assert_eq!(lines.len(), 1);
    PurchaseFixture {
        db: db.clone(),
        printing: PrintService::new(db),
        company,
        warehouse,
        other_warehouse,
        order_id: order.id,
        version: order.version,
    }
}

struct FirstReleaseFixture {
    db: Arc<SqliteDatabase>,
    printing: PrintService,
    company: Company,
    warehouse: Warehouse,
    other_warehouse: Warehouse,
    customer_id: uuid::Uuid,
    supplier_id: uuid::Uuid,
    receipt_id: uuid::Uuid,
    receipt_version: i64,
    delivery_id: uuid::Uuid,
    delivery_version: i64,
    delivery_line_id: uuid::Uuid,
    transfer_id: uuid::Uuid,
    transfer_version: i64,
    reel_id: uuid::Uuid,
    reel_version: i64,
    finance_id: uuid::Uuid,
    sales_order_id: uuid::Uuid,
    quote_id: uuid::Uuid,
    quote_version: i64,
    inspection_id: uuid::Uuid,
    inspection_version: i64,
}

async fn first_release_fixture() -> FirstReleaseFixture {
    let db = Arc::new(SqliteDatabase::open_in_memory().await.unwrap());
    let setup = SetupService::new(db.clone());
    let company = setup.create_company("首版打印测试公司").await.unwrap();
    let warehouse = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
    let other_warehouse = Warehouse {
        id: new_id(),
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        code: "PRINT-WH02".into(),
        name: "首版打印目的仓".into(),
    };
    let sku = setup
        .create_sku(company.tenant_id, "FIRST-PRINT-SKU", "首版打印线缆", true)
        .await
        .unwrap();
    let partners = PartnerService::new(db.clone());
    let customer = partners
        .create_partner(
            company.tenant_id,
            "FIRST-CUSTOMER",
            PartnerType::Customer,
            "首版打印客户有限公司",
            "首版客户",
            None,
            Some("13700000000".into()),
            None,
            30,
            Decimal::ZERO,
        )
        .await
        .unwrap();
    let supplier = partners
        .create_partner(
            company.tenant_id,
            "FIRST-SUPPLIER",
            PartnerType::Supplier,
            "首版打印供应商有限公司",
            "首版供应商",
            None,
            Some("13600000000".into()),
            None,
            30,
            Decimal::ZERO,
        )
        .await
        .unwrap();
    let sales = SalesService::new(db.clone(), InventoryService::new(db.clone()));
    let (sales_order, sales_order_lines) = sales
        .create_order(
            company.tenant_id,
            company.organization_id,
            customer.id,
            warehouse.id,
            vec![NewSalesOrderLine {
                sku_id: sku.id,
                ordered_qty: Decimal::from(100),
                unit_price: Decimal::from(20),
            }],
            Some("首版销售打印备注".into()),
        )
        .await
        .unwrap();
    let sales_order_line_id = sales_order_lines[0].id;
    let (quote, _) = QuoteService::new(db.clone(), sales)
        .create_quote(
            company.tenant_id,
            company.organization_id,
            customer.id,
            warehouse.id,
            vec![NewQuoteLine {
                sku_id: sku.id,
                quoted_qty: Decimal::from(80),
                unit_price: Decimal::from(25),
            }],
            Some("2026-12-31".into()),
            Some("首版报价打印备注".into()),
        )
        .await
        .unwrap();
    let reel = CableReel::receive(NewReel {
        tenant_id: company.tenant_id,
        sku_id: sku.id,
        warehouse_id: warehouse.id,
        location_id: None,
        reel_code: "FIRST-REEL-001".into(),
        lot_code: Some("FIRST-LOT".into()),
        length: Meters::new(Decimal::from(500), "length").unwrap(),
        cost_value: Money::new(Decimal::from(1250), "cost").unwrap(),
        quality_status: QualityStatus::Released,
    })
    .unwrap();
    let delivery = SalesDelivery {
        id: new_id(),
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        sales_order_id: sales_order.id,
        document_no: "SD-FIRST-001".into(),
        customer_id: customer.id,
        warehouse_id: warehouse.id,
        delivered_at: "2026-01-15T08:30:00Z".into(),
        idempotency_key: new_id().to_string(),
        version: 1,
    };
    let delivery_line = SalesDeliveryLine {
        id: new_id(),
        tenant_id: company.tenant_id,
        delivery_id: delivery.id,
        sales_order_id: sales_order.id,
        sales_order_line_id,
        line_no: 1,
        sku_id: sku.id,
        warehouse_id: warehouse.id,
        reel_id: Some(reel.id),
        lot_code: reel.lot_code.clone(),
        delivered_qty: Meters::new(Decimal::from(120), "delivered_qty").unwrap(),
        loss_qty: Meters::ZERO,
        unit_cost: Money::new(Decimal::from(10), "unit_cost").unwrap(),
        cost_amount: Money::new(Decimal::from(1200), "cost_amount").unwrap(),
        unit_price: Money::new(Decimal::from(20), "unit_price").unwrap(),
        sales_amount: Money::new(Decimal::from(2400), "sales_amount").unwrap(),
        quality_status: QualityStatus::Released.as_code().into(),
        source_ledger_line_no: 1,
        receivable_document_id: None,
        returned_qty: Meters::ZERO,
        returned_cost: Money::ZERO,
        returned_credit: Money::ZERO,
    };
    let mut receipt = GoodsReceipt::new(
        company.tenant_id,
        company.organization_id,
        "GR-FIRST-001".into(),
        None,
        Some(supplier.id),
        warehouse.id,
        Some("首版收货打印备注".into()),
    );
    receipt.status = GoodsReceiptStatus::Posted;
    let receipt_line = GoodsReceiptLine {
        id: new_id(),
        tenant_id: company.tenant_id,
        goods_receipt_id: receipt.id,
        line_no: 1,
        purchase_order_line_id: None,
        sku_id: sku.id,
        reel_code: "GR-FIRST-REEL".into(),
        lot_code: Some("FIRST-GR-LOT".into()),
        received_length: Meters::new(Decimal::from(300), "received_length").unwrap(),
        cost_value: Money::new(Decimal::from(750), "cost_value").unwrap(),
        quality_status: QualityStatus::Released,
    };
    let inspection = QualityInspection::submit(
        company.tenant_id,
        company.organization_id,
        reel.id,
        "首版质检打印原因".into(),
        UserId::new_v4(),
        time::OffsetDateTime::now_utc(),
    )
    .unwrap();
    let mut tx = db.begin().await.unwrap();
    tx.insert_warehouse(&other_warehouse).await.unwrap();
    tx.insert_reel(&reel).await.unwrap();
    tx.insert_quality_inspection(&inspection).await.unwrap();
    tx.commit().await.unwrap();
    let transfer = InventoryService::new(db.clone())
        .create_transfer_order(CreateTransferOrderCommand {
            tenant_id: company.tenant_id,
            organization_id: company.organization_id,
            from_warehouse_id: warehouse.id,
            to_warehouse_id: other_warehouse.id,
            note: Some("首版调拨打印备注".into()),
            lines: vec![NewTransferOrderLine {
                line_no: 1,
                sku_id: sku.id,
                reel_id: Some(reel.id),
                lot_code: reel.lot_code.clone(),
                quality_status: QualityStatus::Released,
                quantity: Decimal::from(500),
                unit_cost_value: Decimal::new(25, 1),
            }],
            idempotency_key: new_id().to_string(),
            actor_user_id: Some(UserId::new_v4()),
        })
        .await
        .unwrap()
        .order;
    let finance = FinanceDocument {
        id: new_id(),
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        document_no: "AR-FIRST-001".into(),
        direction: FinanceDirection::Receivable,
        partner_id: Some(customer.id),
        source_document_type: "sales_delivery".into(),
        source_document_id: delivery.id,
        amount: Money::new(Decimal::from(2400), "amount").unwrap(),
        settled_amount: Money::new(Decimal::from(400), "settled").unwrap(),
        status: FinanceStatus::PartiallySettled,
        due_date: Some("2026-02-15".into()),
        version: 1,
    };
    let mut tx = db.begin().await.unwrap();
    tx.insert_sales_delivery(&delivery, std::slice::from_ref(&delivery_line))
        .await
        .unwrap();
    tx.insert_goods_receipt(&receipt, &[receipt_line])
        .await
        .unwrap();
    tx.insert_finance_document(&finance).await.unwrap();
    tx.commit().await.unwrap();
    FirstReleaseFixture {
        db: db.clone(),
        printing: PrintService::new(db),
        company,
        warehouse,
        other_warehouse,
        customer_id: customer.id,
        supplier_id: supplier.id,
        receipt_id: receipt.id,
        receipt_version: receipt.version,
        delivery_id: delivery.id,
        delivery_version: delivery.version,
        delivery_line_id: delivery_line.id,
        transfer_id: transfer.id,
        transfer_version: transfer.version,
        reel_id: reel.id,
        reel_version: reel.version,
        finance_id: finance.id,
        sales_order_id: sales_order.id,
        quote_id: quote.id,
        quote_version: quote.version,
        inspection_id: inspection.id,
        inspection_version: inspection.version,
    }
}

#[tokio::test]
async fn prepare_freezes_authorized_sales_order_and_audits_snapshot() {
    let (_db, printing, company, _warehouse, order_id, version) = fixture().await;
    let actor = test_actor(company.tenant_id, company.organization_id);
    let job = printing
        .prepare(
            company.tenant_id,
            company.organization_id,
            &actor,
            command(order_id, version),
        )
        .await
        .unwrap();
    assert_eq!(job.status, PrintJobStatus::Prepared);
    assert!(job.snapshot().verify_hash().is_ok());
    let dto = &job.snapshot().redacted_dto;
    assert_eq!(dto["company"]["name"], "打印测试公司");
    assert_eq!(dto["lines"][0]["ordered_qty"], "12");
    assert_eq!(dto["lines"][0]["unit_price"], "18");
    assert_eq!(dto["total_amount"], "216");
    assert_eq!(dto["customer"]["phone"], "13800000000");
    let events = _db
        .list_audit_events(company.tenant_id, "print_job", job.id)
        .await
        .unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].action, "document.print.prepared");
    assert_eq!(
        events[0].detail["canonical_sha256"],
        job.snapshot().canonical_sha256
    );
    printing
        .record_export(
            company.tenant_id,
            company.organization_id,
            &actor,
            job.id,
            job.version,
            "c".repeat(64),
        )
        .await
        .unwrap();
    let events = _db
        .list_audit_events(company.tenant_id, "print_job", job.id)
        .await
        .unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[1].action, "document.print.exported");
    assert_eq!(events[1].detail["output_sha256"], "c".repeat(64));
    assert!(matches!(
        printing
            .record_export(
                company.tenant_id,
                company.organization_id,
                &actor,
                job.id,
                job.version + 1,
                "c".repeat(64),
            )
            .await,
        Err(AppError::Conflict(_))
    ));
}

#[tokio::test]
async fn field_denials_and_stale_source_versions_are_enforced() {
    let (_db, printing, company, _warehouse, order_id, version) = fixture().await;
    let mut actor = test_actor(company.tenant_id, company.organization_id);
    actor.authorization.field_permissions = vec![
        FieldPermissionRule {
            field: "*".into(),
            effect: AccessEffect::Allow,
        },
        FieldPermissionRule {
            field: "sales.unit_price".into(),
            effect: AccessEffect::Deny,
        },
        FieldPermissionRule {
            field: "partner.phone".into(),
            effect: AccessEffect::Deny,
        },
    ];
    let job = printing
        .prepare(
            company.tenant_id,
            company.organization_id,
            &actor,
            command(order_id, version),
        )
        .await
        .unwrap();
    assert!(job.snapshot().redacted_dto.get("total_amount").is_none());
    assert!(job.snapshot().redacted_dto["lines"][0]
        .get("unit_price")
        .is_none());
    assert!(job.snapshot().redacted_dto["customer"]["phone"].is_null());
    let error = printing
        .prepare(
            company.tenant_id,
            company.organization_id,
            &actor,
            command(order_id, version + 1),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, AppError::Conflict(_)));
}

#[tokio::test]
async fn lifecycle_uses_cas_and_preserves_snapshot_across_retry() {
    let (db, printing, company, _warehouse, order_id, version) = fixture().await;
    let actor = test_actor(company.tenant_id, company.organization_id);
    let job = printing
        .prepare(
            company.tenant_id,
            company.organization_id,
            &actor,
            command(order_id, version),
        )
        .await
        .unwrap();
    let printer = PrintPrinter {
        printer_id: "Microsoft Print to PDF".into(),
        driver_name: "Microsoft Print To PDF Driver".into(),
    };
    let rendering = printing
        .begin_render(
            company.tenant_id,
            company.organization_id,
            &actor,
            job.id,
            job.version,
            printer.clone(),
        )
        .await
        .unwrap();
    assert_eq!(rendering.status, PrintJobStatus::Rendering);
    let conflict = printing
        .begin_render(
            company.tenant_id,
            company.organization_id,
            &actor,
            job.id,
            job.version,
            printer.clone(),
        )
        .await
        .unwrap_err();
    assert!(matches!(conflict, AppError::Conflict(_)));
    let failed = printing
        .fail(
            company.tenant_id,
            company.organization_id,
            &actor,
            job.id,
            rendering.version,
            PrintFailure {
                code: "DEVICE_OFFLINE".into(),
                message: "打印机离线".into(),
                pages: None,
                output_sha256: None,
            },
        )
        .await
        .unwrap();
    let retried = printing
        .retry(
            company.tenant_id,
            company.organization_id,
            &actor,
            job.id,
            failed.version,
            printer.clone(),
        )
        .await
        .unwrap();
    assert_eq!(retried.attempts().len(), 2);
    assert_eq!(retried.snapshot(), rendering.snapshot());
    let spooled = printing
        .mark_spooled(
            company.tenant_id,
            company.organization_id,
            &actor,
            job.id,
            retried.version,
            1,
            "b".repeat(64),
        )
        .await
        .unwrap();
    assert_eq!(spooled.status, PrintJobStatus::Spooled);
    let stored = printing
        .get(company.tenant_id, company.organization_id, &actor, job.id)
        .await
        .unwrap();
    assert_eq!(stored, spooled);
    assert_eq!(
        db.list_audit_events(company.tenant_id, "print_job", job.id)
            .await
            .unwrap()
            .len(),
        5
    );
}

#[tokio::test]
async fn print_permission_and_object_scope_are_independent() {
    let (_db, printing, company, _warehouse, order_id, version) = fixture().await;
    let mut actor = test_actor(company.tenant_id, company.organization_id);
    actor
        .permissions
        .retain(|value| value != permission::PRINT_DOCUMENT);
    let error = printing
        .prepare(
            company.tenant_id,
            company.organization_id,
            &actor,
            command(order_id, version),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, AppError::Forbidden(_)));

    let mut actor = test_actor(company.tenant_id, company.organization_id);
    actor.authorization = AuthorizationPolicy::default();
    let error = printing
        .prepare(
            company.tenant_id,
            company.organization_id,
            &actor,
            command(order_id, version),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, AppError::Forbidden(_)));
}

#[tokio::test]
async fn sales_order_print_requires_operation_partner_and_warehouse_scopes() {
    let (_db, printing, company, _warehouse, order_id, version) = fixture().await;
    let actor = test_actor(company.tenant_id, company.organization_id);
    let mut denied = actor.clone();
    denied
        .permissions
        .retain(|value| value != permission::SALES_MANAGE);
    let error = printing
        .prepare(
            company.tenant_id,
            company.organization_id,
            &denied,
            command(order_id, version),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, AppError::Forbidden(_)));

    let job = printing
        .prepare(
            company.tenant_id,
            company.organization_id,
            &actor,
            command(order_id, version),
        )
        .await
        .unwrap();
    for resource in ["partner", "warehouse"] {
        let mut scoped = actor.clone();
        scoped.authorization.data_scopes = vec![
            DataScopeRule::allow(
                "sales_order",
                ScopeType::Organization,
                Some(company.organization_id.to_string()),
            ),
            DataScopeRule::deny(resource, ScopeType::Tenant, None),
        ];
        let error = printing
            .prepare(
                company.tenant_id,
                company.organization_id,
                &scoped,
                command(order_id, version),
            )
            .await
            .unwrap_err();
        assert!(matches!(error, AppError::Forbidden(_)), "{resource}");
        let error = printing
            .get(company.tenant_id, company.organization_id, &scoped, job.id)
            .await
            .unwrap_err();
        assert!(matches!(error, AppError::Forbidden(_)), "{resource}");
        assert!(printing
            .list(
                company.tenant_id,
                company.organization_id,
                &scoped,
                Some(PrintSourceType::SalesOrder),
                Some(order_id),
            )
            .await
            .unwrap()
            .is_empty());
    }
}

#[tokio::test]
async fn prepare_freezes_authorized_purchase_order_and_audits_snapshot() {
    let fixture = purchase_fixture().await;
    let actor = test_actor(fixture.company.tenant_id, fixture.company.organization_id);
    let job = fixture
        .printing
        .prepare(
            fixture.company.tenant_id,
            fixture.company.organization_id,
            &actor,
            purchase_command(fixture.order_id, fixture.version),
        )
        .await
        .unwrap();
    assert_eq!(job.status, PrintJobStatus::Prepared);
    assert!(job.snapshot().verify_hash().is_ok());
    assert_eq!(
        job.snapshot().document.source_type,
        PrintSourceType::PurchaseOrder
    );
    assert_eq!(job.snapshot().document.source_id, fixture.order_id);
    assert_eq!(job.snapshot().document.source_version, fixture.version);
    assert_eq!(
        job.snapshot().template.template_id,
        PURCHASE_ORDER_TEMPLATE_ID
    );
    assert_eq!(job.snapshot().template.template_version, 1);

    let dto = &job.snapshot().redacted_dto;
    assert_keys(
        dto,
        &[
            "schema_version",
            "document_type",
            "company",
            "document",
            "supplier",
            "warehouse",
            "lines",
            "total_amount",
        ],
    );
    assert_eq!(dto["schema_version"], 1);
    assert_eq!(dto["document_type"], "purchase_order");
    assert_eq!(dto["company"]["name"], "采购打印测试公司");
    assert_keys(&dto["company"], &["name"]);
    assert_keys(
        &dto["document"],
        &[
            "id",
            "document_no",
            "document_date",
            "status",
            "version",
            "warehouse_id",
            "note",
        ],
    );
    assert_eq!(dto["document"]["id"], fixture.order_id.to_string());
    assert!(dto["document"]["document_no"]
        .as_str()
        .unwrap()
        .starts_with("PO-"));
    assert_eq!(dto["document"]["document_date"].as_str().unwrap().len(), 10);
    assert_eq!(dto["document"]["status"], "draft");
    assert_eq!(dto["document"]["version"], fixture.version);
    assert_eq!(
        dto["document"]["warehouse_id"],
        fixture.warehouse.id.to_string()
    );
    assert_eq!(dto["document"]["note"], "采购测试备注");
    assert_keys(
        &dto["supplier"],
        &["id", "code", "legal_name", "display_name", "phone"],
    );
    assert_eq!(dto["supplier"]["code"], "PRINT-SUPPLIER");
    assert_eq!(dto["supplier"]["legal_name"], "采购测试供应商有限公司");
    assert_eq!(dto["supplier"]["display_name"], "采购供应商");
    assert_eq!(dto["supplier"]["phone"], "13900000000");
    assert_keys(&dto["warehouse"], &["code", "name"]);
    assert_eq!(dto["warehouse"]["code"], "WH01");
    assert_eq!(dto["warehouse"]["name"], "主仓库");
    assert_eq!(dto["lines"].as_array().unwrap().len(), 1);
    assert_keys(
        &dto["lines"][0],
        &[
            "line_no",
            "sku_code",
            "name",
            "unit",
            "reel_count",
            "expected_length",
            "received_reels",
            "unit_cost",
            "line_amount",
        ],
    );
    assert_eq!(dto["lines"][0]["line_no"], 1);
    assert_eq!(dto["lines"][0]["sku_code"], "PRINT-PO-SKU");
    assert_eq!(dto["lines"][0]["name"], "采购测试线缆");
    assert_eq!(dto["lines"][0]["unit"], "m");
    assert_eq!(dto["lines"][0]["reel_count"], 4);
    assert_eq!(dto["lines"][0]["expected_length"], "500");
    assert_eq!(dto["lines"][0]["received_reels"], 0);
    assert_eq!(dto["lines"][0]["unit_cost"], "12.5");
    assert_eq!(dto["lines"][0]["line_amount"], "50");
    assert_eq!(dto["total_amount"], "50");
    assert!(dto.get("tenant_id").is_none());
    assert!(!dto.to_string().contains("tenant_id"));
    assert!(!dto.to_string().contains("sku_id"));

    let stored = fixture
        .printing
        .get(
            fixture.company.tenant_id,
            fixture.company.organization_id,
            &actor,
            job.id,
        )
        .await
        .unwrap();
    assert_eq!(stored.snapshot(), job.snapshot());
    let events = fixture
        .db
        .list_audit_events(fixture.company.tenant_id, "print_job", job.id)
        .await
        .unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].action, "document.print.prepared");
    assert_eq!(events[0].detail["source_type"], "purchase_order");
    assert_eq!(events[0].detail["source_id"], fixture.order_id.to_string());
    assert_eq!(events[0].detail["source_version"], fixture.version);
    assert_eq!(
        events[0].detail["template_id"],
        PURCHASE_ORDER_TEMPLATE_ID.to_string()
    );
    assert_eq!(events[0].detail["template_version"], 1);
    assert_eq!(
        events[0].detail["canonical_sha256"],
        job.snapshot().canonical_sha256
    );
}

#[tokio::test]
async fn purchase_amounts_require_both_cost_permissions_and_phone_is_redacted() {
    let fixture = purchase_fixture().await;
    for denied_field in ["purchase_price", "inventory.cost"] {
        let mut actor = test_actor(fixture.company.tenant_id, fixture.company.organization_id);
        actor.authorization.field_permissions = vec![
            FieldPermissionRule {
                field: "*".into(),
                effect: AccessEffect::Allow,
            },
            FieldPermissionRule {
                field: denied_field.into(),
                effect: AccessEffect::Deny,
            },
            FieldPermissionRule {
                field: "partner.phone".into(),
                effect: AccessEffect::Deny,
            },
        ];
        let job = fixture
            .printing
            .prepare(
                fixture.company.tenant_id,
                fixture.company.organization_id,
                &actor,
                purchase_command(fixture.order_id, fixture.version),
            )
            .await
            .unwrap();
        let dto = &job.snapshot().redacted_dto;
        assert!(dto.get("total_amount").is_none());
        assert!(dto["lines"][0].get("unit_cost").is_none());
        assert!(dto["lines"][0].get("line_amount").is_none());
        assert!(dto["supplier"]["phone"].is_null());
        assert_eq!(dto["lines"][0]["reel_count"], 4);
        assert_eq!(dto["lines"][0]["expected_length"], "500");
    }
}

#[tokio::test]
async fn purchase_print_rejects_stale_versions_and_out_of_scope_warehouses() {
    let fixture = purchase_fixture().await;
    let actor = test_actor(fixture.company.tenant_id, fixture.company.organization_id);
    let mut denied = actor.clone();
    denied
        .permissions
        .retain(|value| value != permission::PURCHASE_MANAGE);
    let error = fixture
        .printing
        .prepare(
            fixture.company.tenant_id,
            fixture.company.organization_id,
            &denied,
            purchase_command(fixture.order_id, fixture.version),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, AppError::Forbidden(_)));
    let stale = fixture
        .printing
        .prepare(
            fixture.company.tenant_id,
            fixture.company.organization_id,
            &actor,
            purchase_command(fixture.order_id, fixture.version + 1),
        )
        .await
        .unwrap_err();
    assert!(matches!(stale, AppError::Conflict(_)));

    let job = fixture
        .printing
        .prepare(
            fixture.company.tenant_id,
            fixture.company.organization_id,
            &actor,
            purchase_command(fixture.order_id, fixture.version),
        )
        .await
        .unwrap();
    for resource in ["partner", "warehouse"] {
        let mut scoped = actor.clone();
        scoped.authorization.data_scopes = vec![
            DataScopeRule::allow(
                "purchase_order",
                ScopeType::Warehouse,
                Some(fixture.warehouse.id.to_string()),
            ),
            DataScopeRule::deny(resource, ScopeType::Tenant, None),
        ];
        let error = fixture
            .printing
            .prepare(
                fixture.company.tenant_id,
                fixture.company.organization_id,
                &scoped,
                purchase_command(fixture.order_id, fixture.version),
            )
            .await
            .unwrap_err();
        assert!(matches!(error, AppError::Forbidden(_)), "{resource}");
        let error = fixture
            .printing
            .get(
                fixture.company.tenant_id,
                fixture.company.organization_id,
                &scoped,
                job.id,
            )
            .await
            .unwrap_err();
        assert!(matches!(error, AppError::Forbidden(_)), "{resource}");
    }
    let mut scoped_actor = test_actor(fixture.company.tenant_id, fixture.company.organization_id);
    scoped_actor.authorization.data_scopes = vec![DataScopeRule::allow(
        "purchase_order",
        ScopeType::Warehouse,
        Some(fixture.other_warehouse.id.to_string()),
    )];
    let forbidden = fixture
        .printing
        .prepare(
            fixture.company.tenant_id,
            fixture.company.organization_id,
            &scoped_actor,
            purchase_command(fixture.order_id, fixture.version),
        )
        .await
        .unwrap_err();
    assert!(matches!(forbidden, AppError::Forbidden(_)));
    let forbidden = fixture
        .printing
        .get(
            fixture.company.tenant_id,
            fixture.company.organization_id,
            &scoped_actor,
            job.id,
        )
        .await
        .unwrap_err();
    assert!(matches!(forbidden, AppError::Forbidden(_)));
    let visible = fixture
        .printing
        .list(
            fixture.company.tenant_id,
            fixture.company.organization_id,
            &scoped_actor,
            Some(PrintSourceType::PurchaseOrder),
            Some(fixture.order_id),
        )
        .await
        .unwrap();
    assert!(visible.is_empty());
}

#[tokio::test]
async fn first_release_documents_freeze_contract_and_redact_sensitive_fields() {
    let fixture = first_release_fixture().await;
    let actor = test_actor(fixture.company.tenant_id, fixture.company.organization_id);
    let sources = [
        (
            PrintSourceType::SalesQuote,
            fixture.quote_id,
            fixture.quote_version,
            SALES_QUOTE_TEMPLATE_ID,
        ),
        (
            PrintSourceType::QualityInspection,
            fixture.inspection_id,
            fixture.inspection_version,
            QUALITY_INSPECTION_TEMPLATE_ID,
        ),
        (
            PrintSourceType::GoodsReceipt,
            fixture.receipt_id,
            fixture.receipt_version,
            GOODS_RECEIPT_TEMPLATE_ID,
        ),
        (
            PrintSourceType::SalesDelivery,
            fixture.delivery_id,
            fixture.delivery_version,
            SALES_DELIVERY_TEMPLATE_ID,
        ),
        (
            PrintSourceType::TransferOrder,
            fixture.transfer_id,
            fixture.transfer_version,
            TRANSFER_ORDER_TEMPLATE_ID,
        ),
        (
            PrintSourceType::Reel,
            fixture.reel_id,
            fixture.reel_version,
            REEL_TEMPLATE_ID,
        ),
    ];
    for (source_type, source_id, version, template_id) in sources {
        let job = fixture
            .printing
            .prepare(
                fixture.company.tenant_id,
                fixture.company.organization_id,
                &actor,
                source_command(source_type, source_id, version),
            )
            .await
            .unwrap();
        assert_eq!(job.snapshot().template.template_id, template_id);
        assert!(job.snapshot().verify_hash().is_ok());
        assert_eq!(
            fixture
                .printing
                .get(
                    fixture.company.tenant_id,
                    fixture.company.organization_id,
                    &actor,
                    job.id,
                )
                .await
                .unwrap(),
            job
        );
        assert_eq!(
            fixture
                .db
                .list_audit_events(fixture.company.tenant_id, "print_job", job.id)
                .await
                .unwrap()
                .len(),
            1
        );
        let dto = &job.snapshot().redacted_dto;
        assert_eq!(dto["schema_version"], 1);
        assert_eq!(dto["company"]["name"], "首版打印测试公司");
        assert_eq!(dto["document"]["version"], version);
        assert!(!dto["lines"].as_array().unwrap().is_empty());
        match source_type {
            PrintSourceType::SalesQuote => {
                assert_eq!(dto["document_type"], "sales_quote");
                assert_eq!(dto["document"]["valid_until"], "2026-12-31");
                assert_eq!(dto["customer"]["phone"], "13700000000");
                assert_eq!(dto["lines"][0]["quoted_qty"], "80");
                assert_eq!(dto["lines"][0]["unit_price"], "25");
                assert_eq!(dto["total_amount"], "2000");
            }
            PrintSourceType::QualityInspection => {
                assert_eq!(dto["document_type"], "quality_inspection");
                assert_eq!(dto["reel"]["reel_code"], "FIRST-REEL-001");
                assert_eq!(dto["inspection"]["reason"], "首版质检打印原因");
                assert_eq!(dto["lines"][0]["remaining_length"], "500");
                assert!(dto["inspection"]["approved_by"].is_null());
            }
            PrintSourceType::GoodsReceipt => {
                assert_eq!(dto["document_type"], "goods_receipt");
                assert_eq!(dto["supplier"]["phone"], "13600000000");
                assert_eq!(dto["lines"][0]["reel_code"], "GR-FIRST-REEL");
                assert_eq!(dto["lines"][0]["received_length"], "300");
                assert_eq!(dto["lines"][0]["unit_cost"], "2.5");
                assert_eq!(dto["lines"][0]["cost_value"], "750");
                assert_eq!(dto["total_amount"], "750");
            }
            PrintSourceType::SalesDelivery => {
                assert_eq!(dto["document_type"], "sales_delivery");
                assert_eq!(dto["document"]["document_date"], "2026-01-15");
                assert_eq!(dto["lines"][0]["reel_code"], "FIRST-REEL-001");
                assert_eq!(dto["lines"][0]["unit_cost"], "10");
                assert_eq!(dto["lines"][0]["unit_price"], "20");
                assert_eq!(dto["total_amount"], "2400");
            }
            PrintSourceType::TransferOrder => {
                assert_eq!(dto["document_type"], "transfer_order");
                assert_eq!(dto["from_warehouse"]["code"], fixture.warehouse.code);
                assert_eq!(dto["to_warehouse"]["code"], fixture.other_warehouse.code);
                assert_eq!(dto["lines"][0]["reel_code"], "FIRST-REEL-001");
                assert_eq!(dto["lines"][0]["unit_cost"], "2.5");
            }
            PrintSourceType::Reel => {
                assert_eq!(dto["document_type"], "reel");
                assert_eq!(dto["reel"]["reel_code"], "FIRST-REEL-001");
                assert_eq!(dto["reel"]["remaining_length"], "500");
                assert_eq!(dto["reel"]["cost_value"], "1250");
                assert_eq!(dto["sku"]["code"], "FIRST-PRINT-SKU");
            }
            _ => unreachable!(),
        }
    }

    let mut redacted = actor.clone();
    redacted.authorization.field_permissions = vec![
        FieldPermissionRule {
            field: "*".into(),
            effect: AccessEffect::Allow,
        },
        FieldPermissionRule {
            field: "inventory.cost".into(),
            effect: AccessEffect::Deny,
        },
        FieldPermissionRule {
            field: "sales.unit_price".into(),
            effect: AccessEffect::Deny,
        },
        FieldPermissionRule {
            field: "partner.phone".into(),
            effect: AccessEffect::Deny,
        },
    ];
    for (source_type, source_id, version, _) in sources {
        let job = fixture
            .printing
            .prepare(
                fixture.company.tenant_id,
                fixture.company.organization_id,
                &redacted,
                source_command(source_type, source_id, version),
            )
            .await
            .unwrap();
        let dto = &job.snapshot().redacted_dto;
        assert!(dto["lines"][0].get("cost_value").is_none());
        assert!(dto["lines"][0].get("unit_cost").is_none());
        assert!(dto["lines"][0].get("unit_price").is_none());
        assert!(dto.get("total_amount").is_none());
        if source_type == PrintSourceType::Reel {
            assert!(dto["reel"].get("cost_value").is_none());
        }
        if source_type == PrintSourceType::SalesQuote {
            assert!(dto["customer"]["phone"].is_null());
        }
        if source_type == PrintSourceType::GoodsReceipt {
            assert!(dto["supplier"]["phone"].is_null());
        }
        if source_type == PrintSourceType::SalesDelivery {
            assert!(dto["customer"]["phone"].is_null());
        }
    }
}

#[tokio::test]
async fn first_release_sources_enforce_operation_permission_scope_and_versions() {
    let fixture = first_release_fixture().await;
    let actor = test_actor(fixture.company.tenant_id, fixture.company.organization_id);
    let sources = [
        (
            PrintSourceType::SalesQuote,
            fixture.quote_id,
            fixture.quote_version,
            permission::SALES_MANAGE,
        ),
        (
            PrintSourceType::QualityInspection,
            fixture.inspection_id,
            fixture.inspection_version,
            permission::INVENTORY_VIEW,
        ),
        (
            PrintSourceType::GoodsReceipt,
            fixture.receipt_id,
            fixture.receipt_version,
            permission::INVENTORY_RECEIVE,
        ),
        (
            PrintSourceType::SalesDelivery,
            fixture.delivery_id,
            fixture.delivery_version,
            permission::SALES_MANAGE,
        ),
        (
            PrintSourceType::TransferOrder,
            fixture.transfer_id,
            fixture.transfer_version,
            permission::INVENTORY_ADJUST,
        ),
        (
            PrintSourceType::Reel,
            fixture.reel_id,
            fixture.reel_version,
            permission::INVENTORY_VIEW,
        ),
        (
            PrintSourceType::StockCount,
            fixture.warehouse.id,
            1,
            permission::INVENTORY_ADJUST,
        ),
        (
            PrintSourceType::PartnerStatement,
            fixture.customer_id,
            1,
            permission::FINANCE_VIEW,
        ),
    ];
    for (source_type, source_id, version, required_permission) in sources {
        let mut denied = actor.clone();
        denied
            .permissions
            .retain(|value| value != required_permission);
        let error = fixture
            .printing
            .prepare(
                fixture.company.tenant_id,
                fixture.company.organization_id,
                &denied,
                source_command(source_type, source_id, version),
            )
            .await
            .unwrap_err();
        assert!(matches!(error, AppError::Forbidden(_)), "{source_type:?}");

        let mut unscoped = actor.clone();
        unscoped.authorization = AuthorizationPolicy::default();
        let error = fixture
            .printing
            .prepare(
                fixture.company.tenant_id,
                fixture.company.organization_id,
                &unscoped,
                source_command(source_type, source_id, version),
            )
            .await
            .unwrap_err();
        assert!(matches!(error, AppError::Forbidden(_)), "{source_type:?}");

        let error = fixture
            .printing
            .prepare(
                fixture.company.tenant_id,
                fixture.company.organization_id,
                &actor,
                source_command(source_type, source_id, version + 1),
            )
            .await
            .unwrap_err();
        assert!(matches!(error, AppError::Conflict(_)), "{source_type:?}");
    }

    let mut transfer_scoped = actor.clone();
    transfer_scoped.authorization.data_scopes = vec![
        DataScopeRule::allow(
            "transfer_order",
            ScopeType::Warehouse,
            Some(fixture.warehouse.id.to_string()),
        ),
        DataScopeRule::allow(
            "warehouse",
            ScopeType::Warehouse,
            Some(fixture.warehouse.id.to_string()),
        ),
    ];
    let error = fixture
        .printing
        .prepare(
            fixture.company.tenant_id,
            fixture.company.organization_id,
            &transfer_scoped,
            source_command(
                PrintSourceType::TransferOrder,
                fixture.transfer_id,
                fixture.transfer_version,
            ),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, AppError::Forbidden(_)));

    let mut statement_scoped = actor.clone();
    statement_scoped.authorization.data_scopes = vec![
        DataScopeRule::allow(
            "partner_statement",
            ScopeType::Organization,
            Some(fixture.company.organization_id.to_string()),
        ),
        DataScopeRule::allow(
            "partner",
            ScopeType::Organization,
            Some(fixture.supplier_id.to_string()),
        ),
    ];
    let error = fixture
        .printing
        .prepare(
            fixture.company.tenant_id,
            fixture.company.organization_id,
            &statement_scoped,
            source_command(PrintSourceType::PartnerStatement, fixture.customer_id, 1),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, AppError::Forbidden(_)));

    let mut finance_scoped = actor.clone();
    finance_scoped.authorization.data_scopes = vec![
        DataScopeRule::allow(
            "partner_statement",
            ScopeType::Organization,
            Some(fixture.company.organization_id.to_string()),
        ),
        DataScopeRule::allow(
            "partner",
            ScopeType::Explicit,
            Some(fixture.customer_id.to_string()),
        ),
    ];
    let error = fixture
        .printing
        .prepare(
            fixture.company.tenant_id,
            fixture.company.organization_id,
            &finance_scoped,
            source_command(PrintSourceType::PartnerStatement, fixture.customer_id, 1),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, AppError::Forbidden(_)));

    let foreign_actor = AuthContext {
        tenant_id: TenantId::new_v4(),
        ..actor.clone()
    };
    let error = fixture
        .printing
        .prepare(
            fixture.company.tenant_id,
            fixture.company.organization_id,
            &foreign_actor,
            source_command(
                PrintSourceType::GoodsReceipt,
                fixture.receipt_id,
                fixture.receipt_version,
            ),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, AppError::Forbidden(_)));

    let foreign_organization = OrganizationId::new_v4();
    for (source_type, source_id, version) in [
        (
            PrintSourceType::GoodsReceipt,
            fixture.receipt_id,
            fixture.receipt_version,
        ),
        (
            PrintSourceType::SalesDelivery,
            fixture.delivery_id,
            fixture.delivery_version,
        ),
    ] {
        let error = fixture
            .printing
            .prepare(
                fixture.company.tenant_id,
                foreign_organization,
                &actor,
                source_command(source_type, source_id, version),
            )
            .await
            .unwrap_err();
        assert!(matches!(error, AppError::Conflict(_)));
    }
}

#[tokio::test]
async fn stock_count_is_a_redacted_worksheet_without_inventory_posting() {
    let fixture = first_release_fixture().await;
    let actor = test_actor(fixture.company.tenant_id, fixture.company.organization_id);
    let before = fixture
        .db
        .list_reels(fixture.company.tenant_id)
        .await
        .unwrap();
    let job = fixture
        .printing
        .prepare(
            fixture.company.tenant_id,
            fixture.company.organization_id,
            &actor,
            source_command(PrintSourceType::StockCount, fixture.warehouse.id, 1),
        )
        .await
        .unwrap();
    assert_eq!(job.snapshot().template.template_id, STOCK_COUNT_TEMPLATE_ID);
    let dto = &job.snapshot().redacted_dto;
    assert_eq!(dto["document"]["id"], fixture.warehouse.id.to_string());
    assert_eq!(dto["document"]["status"], "draft");
    assert_eq!(dto["lines"].as_array().unwrap().len(), 1);
    assert_eq!(dto["lines"][0]["reel_code"], "FIRST-REEL-001");
    assert_eq!(dto["lines"][0]["book_qty"], "500");
    assert!(dto["lines"][0]["counted_qty"].is_null());
    assert!(dto["lines"][0]["difference"].is_null());
    assert!(fixture
        .db
        .list_ledger_for_document(fixture.company.tenant_id, fixture.warehouse.id)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        before,
        fixture
            .db
            .list_reels(fixture.company.tenant_id)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn partner_statement_matches_direction_and_redacts_finance_amounts() {
    let fixture = first_release_fixture().await;
    let actor = test_actor(fixture.company.tenant_id, fixture.company.organization_id);
    let customer_request =
        source_command(PrintSourceType::PartnerStatement, fixture.customer_id, 1);
    let job = fixture
        .printing
        .prepare(
            fixture.company.tenant_id,
            fixture.company.organization_id,
            &actor,
            customer_request.clone(),
        )
        .await
        .unwrap();
    assert_eq!(
        job.snapshot().template.template_id,
        PARTNER_STATEMENT_TEMPLATE_ID
    );
    let dto = &job.snapshot().redacted_dto;
    assert_eq!(dto["document"]["direction"], "receivable");
    assert_eq!(
        dto["lines"][0]["document_id"],
        fixture.finance_id.to_string()
    );
    assert_eq!(dto["lines"][0]["document_date"].as_str().unwrap().len(), 10);
    assert_eq!(dto["lines"][0]["amount"], "2400");
    assert_eq!(dto["lines"][0]["settled_amount"], "400");
    assert_eq!(dto["lines"][0]["outstanding"], "2000");
    assert_eq!(dto["total_amount"], "2400");
    assert_eq!(dto["totals"]["outstanding"], "2000");

    let mut redacted = actor.clone();
    redacted.authorization.field_permissions = vec![
        FieldPermissionRule {
            field: "*".into(),
            effect: AccessEffect::Allow,
        },
        FieldPermissionRule {
            field: "finance.amount".into(),
            effect: AccessEffect::Deny,
        },
    ];
    let job = fixture
        .printing
        .prepare(
            fixture.company.tenant_id,
            fixture.company.organization_id,
            &redacted,
            customer_request,
        )
        .await
        .unwrap();
    let dto = &job.snapshot().redacted_dto;
    assert!(dto["lines"][0].get("amount").is_none());
    assert!(dto["lines"][0].get("settled_amount").is_none());
    assert!(dto["lines"][0].get("outstanding").is_none());
    assert!(dto.get("total_amount").is_none());
    assert!(dto.get("totals").is_none());

    let payable = FinanceDocument {
        id: new_id(),
        tenant_id: fixture.company.tenant_id,
        organization_id: fixture.company.organization_id,
        document_no: "AP-FIRST-001".into(),
        direction: FinanceDirection::Payable,
        partner_id: Some(fixture.supplier_id),
        source_document_type: "goods_receipt".into(),
        source_document_id: fixture.receipt_id,
        amount: Money::new(Decimal::from(750), "amount").unwrap(),
        settled_amount: Money::ZERO,
        status: FinanceStatus::Open,
        due_date: Some("2026-02-15".into()),
        version: 1,
    };
    let credit = FinanceDocument {
        id: new_id(),
        tenant_id: fixture.company.tenant_id,
        organization_id: fixture.company.organization_id,
        document_no: "APC-FIRST-001".into(),
        direction: FinanceDirection::Payable,
        partner_id: Some(fixture.supplier_id),
        source_document_type: "purchase_return".into(),
        source_document_id: new_id(),
        amount: Money::new(Decimal::from(-100), "amount").unwrap(),
        settled_amount: Money::ZERO,
        status: FinanceStatus::Open,
        due_date: None,
        version: 1,
    };
    let mut tx = fixture.db.begin().await.unwrap();
    tx.insert_finance_document(&payable).await.unwrap();
    tx.insert_finance_document(&credit).await.unwrap();
    tx.commit().await.unwrap();
    let supplier_job = fixture
        .printing
        .prepare(
            fixture.company.tenant_id,
            fixture.company.organization_id,
            &actor,
            source_command(PrintSourceType::PartnerStatement, fixture.supplier_id, 1),
        )
        .await
        .unwrap();
    assert_eq!(
        supplier_job.snapshot().redacted_dto["document"]["direction"],
        "payable"
    );
    let supplier_dto = &supplier_job.snapshot().redacted_dto;
    let credit_line = supplier_dto["lines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|line| line["document_no"] == "APC-FIRST-001")
        .unwrap();
    assert_eq!(credit_line["amount"], "-100");
    assert_eq!(credit_line["outstanding"], "-100");
    assert_eq!(credit_line["due_date"], credit_line["document_date"]);
    assert_eq!(supplier_dto["total_amount"], "650");
    assert_eq!(supplier_dto["totals"]["outstanding"], "650");

    let mut mismatched = payable;
    mismatched.id = new_id();
    mismatched.document_no = "AP-WRONG-PARTNER".into();
    mismatched.partner_id = Some(fixture.customer_id);
    mismatched.source_document_id = fixture.sales_order_id;
    let mut tx = fixture.db.begin().await.unwrap();
    tx.insert_finance_document(&mismatched).await.unwrap();
    tx.commit().await.unwrap();
    let error = fixture
        .printing
        .prepare(
            fixture.company.tenant_id,
            fixture.company.organization_id,
            &actor,
            source_command(PrintSourceType::PartnerStatement, fixture.customer_id, 1),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, AppError::Validation(_)));

    let wrong_type_partner = PartnerService::new(fixture.db.clone())
        .create_partner(
            fixture.company.tenant_id,
            "WRONG-TYPE-CUSTOMER",
            PartnerType::Customer,
            "方向不匹配客户有限公司",
            "方向不匹配客户",
            None,
            None,
            None,
            30,
            Decimal::ZERO,
        )
        .await
        .unwrap();
    let mut wrong_type = mismatched;
    wrong_type.id = new_id();
    wrong_type.document_no = "AP-WRONG-TYPE".into();
    wrong_type.partner_id = Some(wrong_type_partner.id);
    wrong_type.source_document_id = new_id();
    let mut tx = fixture.db.begin().await.unwrap();
    tx.insert_finance_document(&wrong_type).await.unwrap();
    tx.commit().await.unwrap();
    let error = fixture
        .printing
        .prepare(
            fixture.company.tenant_id,
            fixture.company.organization_id,
            &actor,
            source_command(PrintSourceType::PartnerStatement, wrong_type_partner.id, 1),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, AppError::Validation(_)));
}

#[tokio::test]
async fn storage_maps_receipt_date_and_advances_delivery_version_on_return() {
    let fixture = first_release_fixture().await;
    let receipts = fixture
        .db
        .list_goods_receipts(fixture.company.tenant_id)
        .await
        .unwrap();
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].0.version, 1);
    assert_eq!(receipts[0].0.document_date.len(), 10);

    let mut line = fixture
        .db
        .list_sales_deliveries(fixture.company.tenant_id, None)
        .await
        .unwrap()
        .into_iter()
        .find(|(delivery, _)| delivery.id == fixture.delivery_id)
        .unwrap()
        .1
        .remove(0);
    assert_eq!(line.id, fixture.delivery_line_id);
    let mut tx = fixture.db.begin().await.unwrap();
    line.returned_qty = Meters::new(Decimal::from(1), "returned_qty").unwrap();
    line.returned_cost = Money::new(Decimal::from(10), "returned_cost").unwrap();
    line.returned_credit = Money::new(Decimal::from(20), "returned_credit").unwrap();
    tx.update_sales_delivery_line_returned(&line, Decimal::ZERO, Money::ZERO, Money::ZERO)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let delivery = fixture
        .db
        .list_sales_deliveries(fixture.company.tenant_id, None)
        .await
        .unwrap()
        .into_iter()
        .find(|(delivery, _)| delivery.id == fixture.delivery_id)
        .unwrap()
        .0;
    assert_eq!(delivery.version, 2);
    let actor = test_actor(fixture.company.tenant_id, fixture.company.organization_id);
    let stale = fixture
        .printing
        .prepare(
            fixture.company.tenant_id,
            fixture.company.organization_id,
            &actor,
            source_command(
                PrintSourceType::SalesDelivery,
                fixture.delivery_id,
                fixture.delivery_version,
            ),
        )
        .await
        .unwrap_err();
    assert!(matches!(stale, AppError::Conflict(_)));
    fixture
        .printing
        .prepare(
            fixture.company.tenant_id,
            fixture.company.organization_id,
            &actor,
            source_command(
                PrintSourceType::SalesDelivery,
                fixture.delivery_id,
                delivery.version,
            ),
        )
        .await
        .unwrap();
}
