//! SQLite / PostgreSQL 共用的打印任务持久化契约。

use cablepilot_core::domain::ids::{new_id, DocumentId, OrganizationId, TenantId};
use cablepilot_core::domain::master::Company;
use cablepilot_core::domain::print::{
    prepare, PrintCommand, PrintContext, PrintDocumentRef, PrintJob, PrintJobStatus, PrintMargins,
    PrintOrientation, PrintPaper, PrintPrinter, PrintSourceType, PrintTemplateRef,
};
use cablepilot_core::repository::Database;
use cablepilot_core::services::SetupService;
use cablepilot_core::AppError;
use serde_json::json;
use std::sync::Arc;
use time::{macros::datetime, Duration, OffsetDateTime};

const HASH_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const BASE_TIME: OffsetDateTime = datetime!(2026-11-28 10:00 UTC);

struct Fixture {
    db: Arc<dyn Database>,
    company: Company,
    other_company: Company,
    source_a: DocumentId,
    source_b: DocumentId,
}

async fn fixture(db: Arc<dyn Database>) -> Fixture {
    let company = SetupService::new(db.clone())
        .create_company("打印任务契约公司")
        .await
        .unwrap();
    let other_company = Company {
        tenant_id: new_id(),
        organization_id: new_id(),
        name: "另一打印租户".into(),
    };
    let mut tx = db.begin().await.unwrap();
    tx.insert_company(&other_company).await.unwrap();
    tx.commit().await.unwrap();
    Fixture {
        db,
        company,
        other_company,
        source_a: new_id(),
        source_b: new_id(),
    }
}

fn prepared_job(
    tenant_id: TenantId,
    organization_id: OrganizationId,
    source_type: PrintSourceType,
    source_id: DocumentId,
    prepared_at: OffsetDateTime,
    marker: &str,
) -> PrintJob {
    prepare(
        PrintDocumentRef {
            source_type,
            source_id,
            source_version: 3,
        },
        json!({"marker": marker, "redacted": true}),
        PrintTemplateRef {
            template_id: new_id(),
            template_version: 7,
        },
        PrintCommand {
            paper: PrintPaper {
                name: "A4".into(),
                width_mm: 210,
                height_mm: 297,
            },
            orientation: PrintOrientation::Portrait,
            margins: PrintMargins {
                top_mm: 10,
                right_mm: 10,
                bottom_mm: 10,
                left_mm: 10,
            },
            copies: 1,
            font_family: "Noto Sans CJK SC".into(),
            font_sha256: HASH_A.into(),
            logo_sha256: None,
        },
        PrintContext {
            tenant_id,
            organization_id,
            actor_user_id: new_id(),
            terminal_id: "terminal-print-contract".into(),
            prepared_at,
        },
    )
    .unwrap()
}

fn fixture_job(
    fixture: &Fixture,
    source_type: PrintSourceType,
    source_id: DocumentId,
    at: OffsetDateTime,
    marker: &str,
) -> PrintJob {
    prepared_job(
        fixture.company.tenant_id,
        fixture.company.organization_id,
        source_type,
        source_id,
        at,
        marker,
    )
}

async fn insert_jobs(db: &Arc<dyn Database>, jobs: &[PrintJob]) {
    let mut tx = db.begin().await.unwrap();
    for job in jobs {
        tx.insert_print_job(job).await.unwrap();
    }
    tx.commit().await.unwrap();
}

fn newest_first(mut jobs: Vec<PrintJob>) -> Vec<PrintJob> {
    jobs.sort_by(|left, right| {
        right
            .updated_at
            .cmp(&left.updated_at)
            .then_with(|| right.id.cmp(&left.id))
    });
    jobs
}

pub async fn print_jobs_read_isolation_and_filters_contract(db: Arc<dyn Database>) {
    let fixture = fixture(db).await;
    let mut jobs = vec![
        fixture_job(
            &fixture,
            PrintSourceType::SalesOrder,
            fixture.source_a,
            BASE_TIME,
            "first",
        ),
        fixture_job(
            &fixture,
            PrintSourceType::SalesOrder,
            fixture.source_a,
            BASE_TIME + Duration::minutes(1),
            "second",
        ),
        fixture_job(
            &fixture,
            PrintSourceType::PurchaseOrder,
            fixture.source_a,
            BASE_TIME + Duration::minutes(2),
            "third",
        ),
        fixture_job(
            &fixture,
            PrintSourceType::SalesOrder,
            fixture.source_b,
            BASE_TIME + Duration::minutes(3),
            "fourth",
        ),
        fixture_job(
            &fixture,
            PrintSourceType::GoodsReceipt,
            fixture.source_b,
            BASE_TIME + Duration::minutes(3),
            "tie",
        ),
    ];
    // 同一时刻允许不同偏移表示；SQLite 的 TEXT 投影必须归一化 UTC 后才能正确排序。
    jobs[4].updated_at = jobs[4]
        .updated_at
        .to_offset(time::UtcOffset::from_hms(8, 0, 0).unwrap());
    let other_tenant_job = prepared_job(
        fixture.other_company.tenant_id,
        fixture.other_company.organization_id,
        PrintSourceType::SalesOrder,
        fixture.source_a,
        BASE_TIME + Duration::minutes(5),
        "other-tenant",
    );
    insert_jobs(
        &fixture.db,
        &[jobs.clone(), vec![other_tenant_job.clone()]].concat(),
    )
    .await;

    for job in &jobs {
        assert_eq!(
            fixture
                .db
                .get_print_job(
                    fixture.company.tenant_id,
                    fixture.company.organization_id,
                    job.id,
                )
                .await
                .unwrap(),
            Some(job.clone())
        );
    }
    assert!(fixture
        .db
        .get_print_job(
            fixture.company.tenant_id,
            fixture.other_company.organization_id,
            jobs[0].id,
        )
        .await
        .unwrap()
        .is_none());
    assert!(fixture
        .db
        .get_print_job(
            fixture.other_company.tenant_id,
            fixture.company.organization_id,
            jobs[0].id,
        )
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        fixture
            .db
            .get_print_job(
                fixture.other_company.tenant_id,
                fixture.other_company.organization_id,
                other_tenant_job.id,
            )
            .await
            .unwrap(),
        Some(other_tenant_job)
    );

    assert_eq!(
        fixture
            .db
            .list_print_jobs(
                fixture.company.tenant_id,
                fixture.company.organization_id,
                None,
                None,
            )
            .await
            .unwrap(),
        newest_first(jobs.clone())
    );
    assert_eq!(
        fixture
            .db
            .list_print_jobs(
                fixture.company.tenant_id,
                fixture.company.organization_id,
                Some(PrintSourceType::SalesOrder),
                None,
            )
            .await
            .unwrap(),
        newest_first(
            jobs.iter()
                .filter(|job| job.snapshot().document.source_type == PrintSourceType::SalesOrder)
                .cloned()
                .collect()
        )
    );
    assert_eq!(
        fixture
            .db
            .list_print_jobs(
                fixture.company.tenant_id,
                fixture.company.organization_id,
                None,
                Some(fixture.source_a),
            )
            .await
            .unwrap(),
        newest_first(
            jobs.iter()
                .filter(|job| job.snapshot().document.source_id == fixture.source_a)
                .cloned()
                .collect()
        )
    );
    assert_eq!(
        fixture
            .db
            .list_print_jobs(
                fixture.company.tenant_id,
                fixture.company.organization_id,
                Some(PrintSourceType::SalesOrder),
                Some(fixture.source_a),
            )
            .await
            .unwrap(),
        newest_first(jobs[..2].to_vec())
    );
    assert!(fixture
        .db
        .list_print_jobs(
            fixture.company.tenant_id,
            fixture.company.organization_id,
            Some(PrintSourceType::SalesQuote),
            Some(fixture.source_a),
        )
        .await
        .unwrap()
        .is_empty());
    assert!(fixture
        .db
        .list_print_jobs(
            fixture.company.tenant_id,
            fixture.other_company.organization_id,
            None,
            None,
        )
        .await
        .unwrap()
        .is_empty());
    assert!(fixture
        .db
        .list_print_jobs(
            fixture.other_company.tenant_id,
            fixture.company.organization_id,
            None,
            None,
        )
        .await
        .unwrap()
        .is_empty());

    let mut duplicate = fixture.db.begin().await.unwrap();
    assert!(matches!(
        duplicate.insert_print_job(&jobs[0]).await,
        Err(AppError::Conflict(_))
    ));
}

pub async fn print_jobs_cas_snapshot_and_rollback_contract(db: Arc<dyn Database>) {
    let fixture = fixture(db).await;
    let job = fixture_job(
        &fixture,
        PrintSourceType::SalesOrder,
        fixture.source_a,
        BASE_TIME,
        "cas",
    );
    insert_jobs(&fixture.db, std::slice::from_ref(&job)).await;

    let mut tx = fixture.db.begin().await.unwrap();
    assert_eq!(
        tx.find_print_job_for_update(
            fixture.company.tenant_id,
            fixture.company.organization_id,
            job.id,
        )
        .await
        .unwrap(),
        Some(job.clone())
    );
    assert!(tx
        .find_print_job_for_update(
            fixture.company.tenant_id,
            fixture.other_company.organization_id,
            job.id,
        )
        .await
        .unwrap()
        .is_none());
    drop(tx);

    let mut rolled_back = job.clone();
    rolled_back
        .begin_render(
            PrintPrinter {
                printer_id: "printer-rollback".into(),
                driver_name: "native-driver".into(),
            },
            BASE_TIME + Duration::seconds(1),
        )
        .unwrap();
    let mut tx = fixture.db.begin().await.unwrap();
    tx.update_print_job(&rolled_back, job.version)
        .await
        .unwrap();
    drop(tx);
    assert_eq!(
        fixture
            .db
            .get_print_job(
                fixture.company.tenant_id,
                fixture.company.organization_id,
                job.id,
            )
            .await
            .unwrap(),
        Some(job.clone())
    );

    let mut rendering = job.clone();
    rendering
        .begin_render(
            PrintPrinter {
                printer_id: "printer-a".into(),
                driver_name: "native-driver".into(),
            },
            BASE_TIME + Duration::seconds(2),
        )
        .unwrap();
    let mut tx = fixture.db.begin().await.unwrap();
    tx.update_print_job(&rendering, job.version).await.unwrap();
    tx.commit().await.unwrap();
    let stored = fixture
        .db
        .get_print_job(
            fixture.company.tenant_id,
            fixture.company.organization_id,
            job.id,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored, rendering);
    assert_eq!(stored.status, PrintJobStatus::Rendering);
    assert_eq!(stored.attempts().len(), 1);

    let mut stale = stored.clone();
    stale
        .mark_spooled(1, HASH_A.into(), BASE_TIME + Duration::seconds(3))
        .unwrap();
    let mut tx = fixture.db.begin().await.unwrap();
    assert!(matches!(
        tx.update_print_job(&stale, job.version).await,
        Err(AppError::Conflict(_))
    ));
    drop(tx);
    assert_eq!(
        fixture
            .db
            .get_print_job(
                fixture.company.tenant_id,
                fixture.company.organization_id,
                job.id,
            )
            .await
            .unwrap(),
        Some(stored.clone())
    );

    let mut tampered_json = serde_json::to_value(&stored).unwrap();
    tampered_json["snapshot"]["redacted_dto"]["marker"] = json!("tampered");
    let tampered: PrintJob = serde_json::from_value(tampered_json).unwrap();
    let mut tx = fixture.db.begin().await.unwrap();
    assert!(matches!(
        tx.update_print_job(&tampered, stored.version).await,
        Err(AppError::Storage(_))
    ));
    drop(tx);

    let snapshot = stored.snapshot().clone();
    let replacement_snapshot = prepare(
        snapshot.document.clone(),
        json!({"marker": "valid-but-different", "redacted": true}),
        snapshot.template.clone(),
        snapshot.command.clone(),
        PrintContext {
            tenant_id: snapshot.tenant_id,
            organization_id: snapshot.organization_id,
            actor_user_id: snapshot.actor_user_id,
            terminal_id: snapshot.terminal_id.clone(),
            prepared_at: snapshot.prepared_at,
        },
    )
    .unwrap();
    let mut changed_snapshot = replacement_snapshot;
    changed_snapshot.id = stored.id;
    changed_snapshot.status = PrintJobStatus::Rendering;
    changed_snapshot.updated_at = stored.updated_at + Duration::seconds(4);
    changed_snapshot.version = stored.version + 1;
    let mut tx = fixture.db.begin().await.unwrap();
    assert!(matches!(
        tx.update_print_job(&changed_snapshot, stored.version).await,
        Err(AppError::Conflict(_))
    ));
    drop(tx);

    let mut changed_document = snapshot.document.clone();
    changed_document.source_version += 1;
    let replacement_source = prepare(
        changed_document,
        snapshot.redacted_dto.clone(),
        snapshot.template.clone(),
        snapshot.command.clone(),
        PrintContext {
            tenant_id: snapshot.tenant_id,
            organization_id: snapshot.organization_id,
            actor_user_id: snapshot.actor_user_id,
            terminal_id: snapshot.terminal_id.clone(),
            prepared_at: snapshot.prepared_at,
        },
    )
    .unwrap();
    let mut changed_source = replacement_source;
    changed_source.id = stored.id;
    changed_source.status = PrintJobStatus::Rendering;
    changed_source.updated_at = stored.updated_at + Duration::seconds(5);
    changed_source.version = stored.version + 1;
    let mut tx = fixture.db.begin().await.unwrap();
    assert!(matches!(
        tx.update_print_job(&changed_source, stored.version).await,
        Err(AppError::Conflict(_))
    ));
    drop(tx);

    let uncommitted = fixture_job(
        &fixture,
        PrintSourceType::PurchaseOrder,
        fixture.source_b,
        BASE_TIME + Duration::minutes(1),
        "rollback-insert",
    );
    let mut tx = fixture.db.begin().await.unwrap();
    tx.insert_print_job(&uncommitted).await.unwrap();
    drop(tx);
    assert!(fixture
        .db
        .get_print_job(
            fixture.company.tenant_id,
            fixture.company.organization_id,
            uncommitted.id,
        )
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        fixture
            .db
            .list_print_jobs(
                fixture.company.tenant_id,
                fixture.company.organization_id,
                None,
                None,
            )
            .await
            .unwrap(),
        vec![stored]
    );
}
