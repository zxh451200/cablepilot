use cablepilot_core::domain::ids::{new_id, DocumentId, OrganizationId, TenantId, UserId};
use cablepilot_core::domain::opening_stock::{OpeningStockLineStatus, OpeningStockStatus};
use cablepilot_core::repository::Database;
use cablepilot_core::services::opening_stock::{
    CreateOpeningStockCommand, OpeningStockService, OpeningStockTransitionCommand,
};
use cablepilot_core::services::SetupService;
use cablepilot_core::AppError;
use cablepilot_storage::SqliteDatabase;
use std::sync::Arc;

fn create_command(
    tenant_id: TenantId,
    organization_id: OrganizationId,
    actor: UserId,
    key: &str,
    csv: String,
) -> CreateOpeningStockCommand {
    CreateOpeningStockCommand {
        tenant_id,
        organization_id,
        actor_user_id: actor,
        file_name: "opening.csv".into(),
        declared_mime: "text/csv".into(),
        content: csv.into_bytes(),
        idempotency_key: key.into(),
        reason: "系统上线期初建账".into(),
    }
}

fn transition(
    tenant_id: TenantId,
    organization_id: OrganizationId,
    actor: UserId,
    batch_id: DocumentId,
    version: i64,
) -> OpeningStockTransitionCommand {
    OpeningStockTransitionCommand {
        tenant_id,
        organization_id,
        actor_user_id: actor,
        batch_id,
        expected_version: version,
    }
}

async fn fixture() -> (
    Arc<SqliteDatabase>,
    OpeningStockService,
    cablepilot_core::domain::master::Company,
    cablepilot_core::domain::master::Warehouse,
    cablepilot_core::domain::master::Sku,
    cablepilot_core::domain::master::Sku,
) {
    let db = Arc::new(SqliteDatabase::open_in_memory().await.unwrap());
    let setup = SetupService::new(db.clone());
    let company = setup.create_company("期初库存测试公司").await.unwrap();
    let warehouse = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
    let reel_sku = setup
        .create_sku(company.tenant_id, "OPEN-REEL", "盘号期初商品", true)
        .await
        .unwrap();
    let quantity_sku = setup
        .create_sku(company.tenant_id, "OPEN-QTY", "数量期初商品", false)
        .await
        .unwrap();
    (
        db.clone(),
        OpeningStockService::new(db),
        company,
        warehouse,
        reel_sku,
        quantity_sku,
    )
}

#[tokio::test]
async fn opening_stock_requires_separate_approval_and_posts_atomically() {
    let (db, service, company, warehouse, reel_sku, quantity_sku) = fixture().await;
    let creator = new_id();
    let approver = new_id();
    let csv = format!(
        "sku_code,warehouse_code,reel_code,lot_code,quantity,cost_value,quality_status\n\
         {},{},OPEN-001,LOT-1,100,12345.67,released\n\
         {},{},,,25,250.5,released\n\
         MISSING,{},BAD-001,,10,100,released\n\
         {},{},OPEN-001,,20,200,released\n",
        reel_sku.code,
        warehouse.code,
        quantity_sku.code,
        warehouse.code,
        warehouse.code,
        reel_sku.code,
        warehouse.code,
    );
    let command = create_command(
        company.tenant_id,
        company.organization_id,
        creator,
        "opening-invalid",
        csv.clone(),
    );
    let state = service.create(command.clone()).await.unwrap();
    assert_eq!(state.batch.status, OpeningStockStatus::Draft);
    assert_eq!((state.batch.valid_rows, state.batch.invalid_rows), (2, 2));
    assert!(state.lines.iter().any(|line| {
        line.status == OpeningStockLineStatus::Invalid
            && line.errors.iter().any(|error| error.code == "NOT_FOUND")
    }));
    assert!(state.lines.iter().any(|line| {
        line.status == OpeningStockLineStatus::Invalid
            && line
                .errors
                .iter()
                .any(|error| error.code == "DUPLICATE_IN_FILE")
    }));
    let replay = service.create(command).await.unwrap();
    assert_eq!(replay.batch.id, state.batch.id);
    assert!(matches!(
        service
            .approve(transition(
                company.tenant_id,
                company.organization_id,
                creator,
                state.batch.id,
                state.batch.version,
            ))
            .await,
        Err(AppError::Forbidden(_))
    ));
    assert!(matches!(
        service
            .approve(transition(
                company.tenant_id,
                company.organization_id,
                approver,
                state.batch.id,
                state.batch.version,
            ))
            .await,
        Err(AppError::Validation(_))
    ));
    let refreshed = service
        .get(company.tenant_id, company.organization_id, state.batch.id)
        .await
        .unwrap();
    assert_eq!(refreshed.batch.invalid_rows, 2);
    service
        .cancel(transition(
            company.tenant_id,
            company.organization_id,
            creator,
            state.batch.id,
            refreshed.batch.version,
        ))
        .await
        .unwrap();

    let valid_csv = format!(
        "sku_code,warehouse_code,reel_code,lot_code,quantity,cost_value,quality_status\n\
         {},{},OPEN-001,LOT-1,100,12345.67,released\n\
         {},{},,,25,250.5,released\n",
        reel_sku.code, warehouse.code, quantity_sku.code, warehouse.code,
    );
    let valid = service
        .create(create_command(
            company.tenant_id,
            company.organization_id,
            creator,
            "opening-valid",
            valid_csv.clone(),
        ))
        .await
        .unwrap();
    let approved = service
        .approve(transition(
            company.tenant_id,
            company.organization_id,
            approver,
            valid.batch.id,
            valid.batch.version,
        ))
        .await
        .unwrap();
    assert_eq!(approved.batch.status, OpeningStockStatus::Approved);
    assert!(matches!(
        service
            .post(transition(
                company.tenant_id,
                company.organization_id,
                creator,
                valid.batch.id,
                approved.batch.version,
            ))
            .await,
        Err(AppError::Forbidden(_))
    ));
    let report = service
        .post(transition(
            company.tenant_id,
            company.organization_id,
            approver,
            valid.batch.id,
            approved.batch.version,
        ))
        .await
        .unwrap();
    assert_eq!(
        (report.sku_count, report.warehouse_count, report.reel_count),
        (2, 1, 1)
    );
    assert_eq!(report.total_quantity.to_string(), "125");
    assert_eq!(report.total_cost.to_string(), "12596.17");
    let replay = service
        .post(transition(
            company.tenant_id,
            company.organization_id,
            approver,
            valid.batch.id,
            approved.batch.version,
        ))
        .await
        .unwrap();
    assert_eq!(replay.total_quantity, report.total_quantity);
    assert_eq!(db.list_reels(company.tenant_id).await.unwrap().len(), 1);
    let ledger = db
        .list_ledger_for_document(company.tenant_id, valid.batch.id)
        .await
        .unwrap();
    assert_eq!(ledger.len(), 2);
    assert!(ledger.iter().all(|entry| {
        entry.kind.as_code() == "opening_balance"
            && entry.source.doc_type.as_code() == "opening_balance"
    }));
    let audit = db
        .list_audit_events(company.tenant_id, "opening_stock_batch", valid.batch.id)
        .await
        .unwrap();
    assert!(audit
        .iter()
        .any(|event| event.action == "opening_stock.posted"));
    assert!(db
        .list_outbox_events(company.tenant_id, "opening_stock.posted")
        .await
        .unwrap()
        .iter()
        .any(|event| event.event_type == "opening_stock.posted"));
    assert!(matches!(
        service
            .create(create_command(
                company.tenant_id,
                company.organization_id,
                creator,
                "opening-duplicate-file",
                valid_csv,
            ))
            .await,
        Err(AppError::Conflict(_))
    ));
}

#[tokio::test]
async fn concurrent_drafts_cannot_post_the_same_reel_twice() {
    let (db, service, company, warehouse, reel_sku, _) = fixture().await;
    let creator = new_id();
    let approver = new_id();
    let csv = format!(
        "sku_code,warehouse_code,reel_code,quantity,cost_value\n{}, {},RACE-REEL,10,100\n",
        reel_sku.code, warehouse.code,
    );
    let first = service
        .create(create_command(
            company.tenant_id,
            company.organization_id,
            creator,
            "race-1",
            csv.clone(),
        ))
        .await
        .unwrap();
    let second = service
        .create(create_command(
            company.tenant_id,
            company.organization_id,
            creator,
            "race-2",
            csv.replacen("10,100", "20,200", 1),
        ))
        .await
        .unwrap();
    for state in [&first, &second] {
        service
            .approve(transition(
                company.tenant_id,
                company.organization_id,
                approver,
                state.batch.id,
                state.batch.version,
            ))
            .await
            .unwrap();
    }
    service
        .post(transition(
            company.tenant_id,
            company.organization_id,
            approver,
            first.batch.id,
            first.batch.version + 1,
        ))
        .await
        .unwrap();
    assert!(matches!(
        service
            .post(transition(
                company.tenant_id,
                company.organization_id,
                approver,
                second.batch.id,
                second.batch.version + 1,
            ))
            .await,
        Err(AppError::Validation(_))
    ));
    assert_eq!(db.list_reels(company.tenant_id).await.unwrap().len(), 1);
    assert_eq!(
        db.list_ledger_for_document(company.tenant_id, second.batch.id)
            .await
            .unwrap()
            .len(),
        0
    );
    assert_eq!(
        service
            .get(company.tenant_id, company.organization_id, second.batch.id)
            .await
            .unwrap()
            .batch
            .status,
        OpeningStockStatus::Approved
    );
}

#[tokio::test]
async fn opening_stock_accepts_100_skus_and_300_reels() {
    let (db, service, company, warehouse, _, _) = fixture().await;
    let setup = SetupService::new(db.clone());
    let mut csv = String::from(
        "sku_code,warehouse_code,reel_code,lot_code,quantity,cost_value,quality_status\n",
    );
    for sku_no in 0..100 {
        let code = format!("BULK-{sku_no:03}");
        setup
            .create_sku(company.tenant_id, &code, "批量期初商品", true)
            .await
            .unwrap();
        for reel_no in 0..3 {
            csv.push_str(&format!(
                "{code},{},BULK-{sku_no:03}-{reel_no},LOT-{sku_no:03},10,100,released\n",
                warehouse.code
            ));
        }
    }
    let creator = new_id();
    let approver = new_id();
    let state = service
        .create(create_command(
            company.tenant_id,
            company.organization_id,
            creator,
            "opening-bulk",
            csv,
        ))
        .await
        .unwrap();
    assert_eq!((state.batch.valid_rows, state.batch.invalid_rows), (300, 0));
    service
        .approve(transition(
            company.tenant_id,
            company.organization_id,
            approver,
            state.batch.id,
            state.batch.version,
        ))
        .await
        .unwrap();
    let report = service
        .post(transition(
            company.tenant_id,
            company.organization_id,
            approver,
            state.batch.id,
            state.batch.version + 1,
        ))
        .await
        .unwrap();
    assert_eq!((report.sku_count, report.reel_count), (100, 300));
    assert_eq!(report.total_quantity.to_string(), "3000");
    assert_eq!(report.total_cost.to_string(), "30000");
    assert_eq!(db.list_reels(company.tenant_id).await.unwrap().len(), 300);
}
