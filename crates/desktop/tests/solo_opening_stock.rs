use cablepilot_core::domain::opening_stock::OpeningStockStatus;
use cablepilot_core::services::SetupService;
use cablepilot_desktop::backend::{CreateOpeningStockInput, SoloBackend, WorkspaceBackend};
use cablepilot_storage::SqliteDatabase;
use std::sync::Arc;

#[tokio::test]
async fn solo_opening_stock_uses_independent_reviewer_and_posts_once() {
    let directory = tempfile::tempdir().unwrap();
    let database_path = directory.path().join("opening.sqlite3");
    let (backend, workspace) = SoloBackend::open(&database_path).await.unwrap();
    let db = Arc::new(SqliteDatabase::open(&database_path).await.unwrap());
    let sku = SetupService::new(db)
        .create_sku(
            workspace.company.tenant_id,
            "SOLO-OPENING",
            "本机期初商品",
            false,
        )
        .await
        .unwrap();
    let csv = format!(
        "sku_code,warehouse_code,quantity,cost_value\n{}, {},8,80.50\n",
        sku.code, workspace.warehouse.code,
    );
    let input = CreateOpeningStockInput {
        file_name: "opening.csv".into(),
        declared_mime: "text/csv".into(),
        idempotency_key: "solo-opening-create".into(),
        content: csv.into_bytes(),
        reason: "本机上线期初建账".into(),
    };
    let draft = backend.create_opening_stock(input.clone()).await.unwrap();
    assert_eq!(draft.batch.status, OpeningStockStatus::Draft);
    let replay = backend.create_opening_stock(input).await.unwrap();
    assert_eq!(replay.batch.id, draft.batch.id);
    let approved = backend
        .approve_opening_stock(draft.batch.id, draft.batch.version)
        .await
        .unwrap();
    assert_eq!(approved.batch.status, OpeningStockStatus::Approved);
    let posted = backend
        .post_opening_stock(draft.batch.id, approved.batch.version)
        .await
        .unwrap();
    assert_eq!(posted.batch.status, OpeningStockStatus::Posted);
    assert_eq!(posted.batch.total_quantity.to_string(), "8");
    let replay = backend
        .post_opening_stock(draft.batch.id, approved.batch.version)
        .await
        .unwrap();
    assert_eq!(replay.batch.status, OpeningStockStatus::Posted);
    assert_eq!(backend.list_opening_stock().await.unwrap().len(), 1);
}
