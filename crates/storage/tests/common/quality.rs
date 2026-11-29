//! 盘号质量检查双库契约：提交/审批分离、质量冻结、处置库存、幂等与并发。

use super::{d, AppError, Database};
use cablepilot_core::domain::ids::{new_id, OrganizationId, SkuId, TenantId, UserId, WarehouseId};
use cablepilot_core::domain::inventory::{BalanceKey, InventoryBalance, MovementKind};
use cablepilot_core::domain::quality::{
    QualityDecision, QualityInspectionStatus, ScrapDisposition,
};
use cablepilot_core::domain::reel::{CableReel, QualityStatus, ReelStatus};
use cablepilot_core::services::inventory::{
    IssueWholeReelCommand, ReceiveReelCommand, ReserveReelCommand,
};
use cablepilot_core::services::quality::{
    ApproveQualityInspectionCommand, QualityInspectionResult, SubmitQualityInspectionCommand,
};
use cablepilot_core::services::{InventoryService, QualityService, SetupService};
use std::sync::Arc;

#[derive(Clone)]
struct Context {
    db: Arc<dyn Database>,
    quality: QualityService,
    inventory: InventoryService,
    tenant_id: TenantId,
    organization_id: OrganizationId,
    warehouse_id: WarehouseId,
    sku_id: SkuId,
    submitter: UserId,
    approver: UserId,
}

async fn context(db: Arc<dyn Database>, name: &str) -> Context {
    let setup = SetupService::new(db.clone());
    let company = setup.create_company(name).await.unwrap();
    let warehouse = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
    let sku = setup
        .create_sku(
            company.tenant_id,
            &format!("QUALITY-{}", new_id()),
            "质量检查测试电缆",
            true,
        )
        .await
        .unwrap();
    Context {
        db: db.clone(),
        quality: QualityService::new(db.clone()),
        inventory: InventoryService::new(db),
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        warehouse_id: warehouse.id,
        sku_id: sku.id,
        submitter: new_id(),
        approver: new_id(),
    }
}

async fn receive(ctx: &Context, code: &str) -> CableReel {
    ctx.inventory
        .receive_reel(ReceiveReelCommand {
            tenant_id: ctx.tenant_id,
            organization_id: ctx.organization_id,
            warehouse_id: ctx.warehouse_id,
            location_id: None,
            sku_id: ctx.sku_id,
            reel_code: code.into(),
            lot_code: None,
            length_m: d("100"),
            cost_value: d("1000"),
            quality_status: QualityStatus::Released,
            receipt_id: new_id(),
            line_no: 1,
            idempotency_key: format!("quality-receive-{code}"),
            actor_user_id: None,
        })
        .await
        .unwrap()
        .reel
}

fn submit(ctx: &Context, reel: &CableReel, key: &str) -> SubmitQualityInspectionCommand {
    SubmitQualityInspectionCommand {
        tenant_id: ctx.tenant_id,
        organization_id: ctx.organization_id,
        reel_id: reel.id,
        reason: " 来料质量检查 ".into(),
        expected_reel_version: reel.version,
        idempotency_key: key.into(),
        submitted_by: ctx.submitter,
    }
}

fn approve(
    ctx: &Context,
    result: &QualityInspectionResult,
    decision: QualityDecision,
    key: &str,
) -> ApproveQualityInspectionCommand {
    ApproveQualityInspectionCommand {
        tenant_id: ctx.tenant_id,
        organization_id: ctx.organization_id,
        inspection_id: result.inspection.id,
        decision,
        reason: " 质量经理审批 ".into(),
        scrap_disposition: (decision == QualityDecision::Scrap)
            .then_some(ScrapDisposition::CutAndDestroyed),
        expected_inspection_version: result.inspection.version,
        expected_reel_version: result.reel.version,
        idempotency_key: key.into(),
        approved_by: ctx.approver,
    }
}

fn balance_key(ctx: &Context, reel: &CableReel) -> BalanceKey {
    BalanceKey {
        tenant_id: ctx.tenant_id,
        organization_id: ctx.organization_id,
        warehouse_id: reel.warehouse_id,
        location_id: reel.location_id,
        sku_id: reel.sku_id,
        reel_id: Some(reel.id),
        lot_code: reel.lot_code.clone(),
        quality_status: reel.quality_status.as_code().into(),
    }
}

async fn balance(ctx: &Context, reel: &CableReel) -> InventoryBalance {
    ctx.db
        .get_balance(&balance_key(ctx, reel))
        .await
        .unwrap()
        .unwrap()
}

async fn assert_consistent(ctx: &Context, reel: &CableReel) {
    let reconciliation = ctx
        .inventory
        .reconcile_reel(ctx.tenant_id, ctx.organization_id, reel.id)
        .await
        .unwrap();
    assert!(reconciliation.consistent, "{reconciliation:?}");
}

async fn issue(ctx: &Context, reel: &CableReel, key: &str) {
    let _ = ctx
        .inventory
        .issue_whole_reel(IssueWholeReelCommand {
            tenant_id: ctx.tenant_id,
            organization_id: ctx.organization_id,
            reel_id: reel.id,
            issue_id: new_id(),
            idempotency_key: key.into(),
            actor_user_id: None,
        })
        .await;
}

/// 四态检查记录、审批证据、质量维度库存、冻结阻止分配、报废结清及时间线。
pub async fn quality_lifecycle_and_storage_contract(db: Arc<dyn Database>) {
    let ctx = context(db, "质量检查闭环契约").await;
    let reel = receive(&ctx, "QUALITY-RELEASE").await;

    let command = submit(&ctx, &reel, "quality-submit-release");
    let pending = ctx
        .quality
        .submit_inspection(command.clone())
        .await
        .unwrap();
    assert_eq!(
        pending.inspection.status,
        QualityInspectionStatus::PendingApproval
    );
    assert_eq!(pending.inspection.reason, "来料质量检查");
    assert_eq!(pending.inspection.submitted_by, ctx.submitter);
    assert_eq!(pending.inspection.approved_by, None);
    assert_eq!(pending.inspection.decision_reason, None);
    assert_eq!(pending.inspection.decided_at, None);
    assert_eq!(pending.inspection.version, 1);
    assert_eq!(pending.reel.quality_status, QualityStatus::Pending);
    assert_eq!(pending.reel.status, ReelStatus::Frozen);
    assert_eq!(pending.reel.version, reel.version + 1);
    let pending_balance = balance(&ctx, &pending.reel).await;
    assert_eq!(pending_balance.on_hand, d("100"));
    assert_eq!(pending_balance.blocked, d("100"));
    assert_eq!(pending_balance.available(), d("0"));
    assert_eq!(balance(&ctx, &reel).await.on_hand, d("0"));
    assert_consistent(&ctx, &pending.reel).await;

    // 同键同请求完整重放；同键变更请求冲突。
    assert_eq!(
        ctx.quality
            .submit_inspection(command.clone())
            .await
            .unwrap(),
        pending
    );
    let mut changed = command.clone();
    changed.reason = "不同检查原因".into();
    assert!(matches!(
        ctx.quality.submit_inspection(changed).await,
        Err(AppError::Conflict(_))
    ));
    assert_eq!(
        ctx.quality
            .list_inspections(ctx.tenant_id, ctx.organization_id, reel.id)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        ctx.quality
            .list_inspections_for_organization(ctx.tenant_id, ctx.organization_id)
            .await
            .unwrap(),
        vec![pending.inspection.clone()]
    );
    assert!(ctx
        .quality
        .list_inspections_for_organization(ctx.tenant_id, new_id())
        .await
        .unwrap()
        .is_empty());
    assert!(ctx
        .quality
        .list_inspections(ctx.tenant_id, new_id(), reel.id)
        .await
        .unwrap()
        .is_empty());

    // 质量冻结禁止预留和出库；提交人不能自审。
    let reserve = ctx
        .inventory
        .reserve_reel(ReserveReelCommand {
            tenant_id: ctx.tenant_id,
            organization_id: ctx.organization_id,
            reel_id: reel.id,
            length_m: d("10"),
            order_id: new_id(),
            idempotency_key: "quality-blocked-reserve".into(),
            actor_user_id: None,
        })
        .await;
    assert!(matches!(reserve, Err(AppError::Domain(_))), "{reserve:?}");
    issue(&ctx, &reel, "quality-blocked-issue").await;
    assert_eq!(
        ctx.db
            .get_reel(ctx.tenant_id, reel.id)
            .await
            .unwrap()
            .unwrap(),
        pending.reel
    );
    let mut self_approval = approve(&ctx, &pending, QualityDecision::Release, "quality-self");
    self_approval.approved_by = ctx.submitter;
    assert!(ctx.quality.approve_inspection(self_approval).await.is_err());
    assert_eq!(
        ctx.quality
            .get_inspection(ctx.tenant_id, ctx.organization_id, pending.inspection.id)
            .await
            .unwrap(),
        pending.inspection
    );

    // 跨组织不能读取或审批检查。
    let wrong_org = new_id();
    assert!(matches!(
        ctx.quality
            .get_inspection(ctx.tenant_id, wrong_org, pending.inspection.id)
            .await,
        Err(AppError::NotFound(_))
    ));
    let mut wrong_org_approval = approve(&ctx, &pending, QualityDecision::Release, "wrong-org");
    wrong_org_approval.organization_id = wrong_org;
    assert!(matches!(
        ctx.quality.approve_inspection(wrong_org_approval).await,
        Err(AppError::NotFound(_))
    ));

    // 放行才恢复可用，审批人与提交人、原因、时间均保留。
    let release = approve(&ctx, &pending, QualityDecision::Release, "quality-release");
    let released = ctx
        .quality
        .approve_inspection(release.clone())
        .await
        .unwrap();
    assert_eq!(
        released.inspection.status,
        QualityInspectionStatus::Released
    );
    assert_eq!(released.inspection.version, 2);
    assert_eq!(released.inspection.submitted_by, ctx.submitter);
    assert_eq!(released.inspection.approved_by, Some(ctx.approver));
    assert_eq!(
        released.inspection.decision_reason.as_deref(),
        Some("质量经理审批")
    );
    assert!(released.inspection.decided_at.is_some());
    assert_eq!(released.reel.quality_status, QualityStatus::Released);
    assert_eq!(released.reel.status, ReelStatus::Available);
    let released_balance = balance(&ctx, &released.reel).await;
    assert_eq!(released_balance.on_hand, d("100"));
    assert_eq!(released_balance.blocked, d("0"));
    assert_eq!(released_balance.available(), d("100"));
    assert_eq!(balance(&ctx, &pending.reel).await.on_hand, d("0"));
    assert_eq!(
        ctx.quality
            .approve_inspection(release.clone())
            .await
            .unwrap(),
        released
    );
    let mut release_conflict = release;
    release_conflict.reason = "改审批结论".into();
    assert!(matches!(
        ctx.quality.approve_inspection(release_conflict).await,
        Err(AppError::Conflict(_))
    ));
    let audits = ctx
        .db
        .list_audit_events(ctx.tenant_id, "quality_inspection", pending.inspection.id)
        .await
        .unwrap();
    assert_eq!(audits.len(), 2);
    assert_eq!(audits[0].action, "quality.inspection_submitted");
    assert_eq!(audits[1].action, "quality.inspection_released");
    assert_eq!(audits[0].actor_user_id, Some(ctx.submitter));
    assert_eq!(audits[1].actor_user_id, Some(ctx.approver));
    for audit in &audits {
        assert_eq!(
            audit.detail["organization_id"],
            serde_json::json!(ctx.organization_id)
        );
        assert_eq!(audit.target_type, "quality_inspection");
        assert_eq!(audit.target_id, pending.inspection.id);
    }
    let released_events = ctx
        .db
        .list_outbox_events(ctx.tenant_id, "quality.inspection_released")
        .await
        .unwrap();
    assert_eq!(released_events.len(), 1);
    assert_eq!(
        released_events[0].payload["organization_id"],
        serde_json::json!(ctx.organization_id)
    );
    assert_eq!(
        released_events[0].payload["approved_by"],
        serde_json::json!(ctx.approver)
    );
    assert_consistent(&ctx, &released.reel).await;

    // 放行后可正常预留；已有预留的盘放行后必须保留预留桶并恢复 Reserved 状态。
    ctx.inventory
        .reserve_reel(ReserveReelCommand {
            tenant_id: ctx.tenant_id,
            organization_id: ctx.organization_id,
            reel_id: reel.id,
            length_m: d("20"),
            order_id: new_id(),
            idempotency_key: "quality-after-release-reserve".into(),
            actor_user_id: None,
        })
        .await
        .unwrap();

    let reserved_reel = receive(&ctx, "QUALITY-RELEASE-RESERVED").await;
    ctx.inventory
        .reserve_reel(ReserveReelCommand {
            tenant_id: ctx.tenant_id,
            organization_id: ctx.organization_id,
            reel_id: reserved_reel.id,
            length_m: d("30"),
            order_id: new_id(),
            idempotency_key: "quality-release-pre-reserve".into(),
            actor_user_id: None,
        })
        .await
        .unwrap();
    let reserved_reel = ctx
        .db
        .get_reel(ctx.tenant_id, reserved_reel.id)
        .await
        .unwrap()
        .unwrap();
    let reserved_pending = ctx
        .quality
        .submit_inspection(submit(&ctx, &reserved_reel, "quality-release-reserved"))
        .await
        .unwrap();
    assert_eq!(balance(&ctx, &reserved_pending.reel).await.blocked, d("70"));
    let reserved_released = ctx
        .quality
        .approve_inspection(approve(
            &ctx,
            &reserved_pending,
            QualityDecision::Release,
            "quality-release-reserved-decision",
        ))
        .await
        .unwrap();
    assert_eq!(
        reserved_released.reel.quality_status,
        QualityStatus::Released
    );
    assert_eq!(reserved_released.reel.status, ReelStatus::Reserved);
    assert_eq!(reserved_released.reel.reserved_length.value(), d("30"));
    let reserved_balance = balance(&ctx, &reserved_released.reel).await;
    assert_eq!(reserved_balance.on_hand, d("100"));
    assert_eq!(reserved_balance.reserved, d("30"));
    assert_eq!(reserved_balance.blocked, d("0"));
    assert_eq!(reserved_balance.available(), d("70"));
    assert_eq!(balance(&ctx, &reserved_pending.reel).await.on_hand, d("0"));
    assert_consistent(&ctx, &reserved_released.reel).await;

    let reject_reel = receive(&ctx, "QUALITY-REJECT").await;
    let rejected_pending = ctx
        .quality
        .submit_inspection(submit(&ctx, &reject_reel, "quality-submit-reject"))
        .await
        .unwrap();
    let rejected = ctx
        .quality
        .approve_inspection(approve(
            &ctx,
            &rejected_pending,
            QualityDecision::Reject,
            "quality-reject",
        ))
        .await
        .unwrap();
    assert_eq!(
        rejected.inspection.status,
        QualityInspectionStatus::Rejected
    );
    assert_eq!(rejected.reel.quality_status, QualityStatus::Rejected);
    assert_eq!(rejected.reel.status, ReelStatus::Frozen);
    assert_eq!(balance(&ctx, &rejected.reel).await.blocked, d("100"));
    assert_consistent(&ctx, &rejected.reel).await;
    let resubmitted = ctx
        .quality
        .submit_inspection(submit(&ctx, &rejected.reel, "quality-resubmit"))
        .await
        .unwrap();
    assert_eq!(
        resubmitted.inspection.status,
        QualityInspectionStatus::PendingApproval
    );
    assert_eq!(resubmitted.reel.quality_status, QualityStatus::Pending);
    assert_eq!(
        ctx.quality
            .list_inspections(ctx.tenant_id, ctx.organization_id, reject_reel.id)
            .await
            .unwrap()
            .len(),
        2
    );

    // 有预留的盘禁止报废，失败事务不能改变待审批检查或库存。
    let reserved_reel = receive(&ctx, "QUALITY-RESERVED").await;
    ctx.inventory
        .reserve_reel(ReserveReelCommand {
            tenant_id: ctx.tenant_id,
            organization_id: ctx.organization_id,
            reel_id: reserved_reel.id,
            length_m: d("30"),
            order_id: new_id(),
            idempotency_key: "quality-pre-reserve".into(),
            actor_user_id: None,
        })
        .await
        .unwrap();
    let reserved_reel = ctx
        .db
        .get_reel(ctx.tenant_id, reserved_reel.id)
        .await
        .unwrap()
        .unwrap();
    let reserved_pending = ctx
        .quality
        .submit_inspection(submit(&ctx, &reserved_reel, "quality-submit-reserved"))
        .await
        .unwrap();
    assert_eq!(balance(&ctx, &reserved_pending.reel).await.blocked, d("70"));
    let failed_scrap = ctx
        .quality
        .approve_inspection(approve(
            &ctx,
            &reserved_pending,
            QualityDecision::Scrap,
            "quality-scrap-reserved",
        ))
        .await;
    assert!(failed_scrap.is_err(), "{failed_scrap:?}");
    assert_eq!(
        ctx.db
            .get_reel(ctx.tenant_id, reserved_reel.id)
            .await
            .unwrap()
            .unwrap(),
        reserved_pending.reel
    );
    assert_eq!(
        ctx.quality
            .get_inspection(
                ctx.tenant_id,
                ctx.organization_id,
                reserved_pending.inspection.id
            )
            .await
            .unwrap(),
        reserved_pending.inspection
    );
    assert_consistent(&ctx, &reserved_pending.reel).await;

    // 无预留报废：长度/成本/预留/blocked 全部归零，流水和时间线可追溯。
    let scrap_reel = receive(&ctx, "QUALITY-SCRAP").await;
    let scrap_pending = ctx
        .quality
        .submit_inspection(submit(&ctx, &scrap_reel, "quality-submit-scrap"))
        .await
        .unwrap();
    let mut missing_disposition = approve(
        &ctx,
        &scrap_pending,
        QualityDecision::Scrap,
        "quality-scrap-missing-disposition",
    );
    missing_disposition.scrap_disposition = None;
    assert!(matches!(
        ctx.quality.approve_inspection(missing_disposition).await,
        Err(AppError::Domain(_))
    ));
    assert_eq!(
        ctx.quality
            .get_inspection(
                ctx.tenant_id,
                ctx.organization_id,
                scrap_pending.inspection.id
            )
            .await
            .unwrap(),
        scrap_pending.inspection
    );
    let scrap_command = approve(
        &ctx,
        &scrap_pending,
        QualityDecision::Scrap,
        "quality-scrap",
    );
    let scrapped = ctx
        .quality
        .approve_inspection(scrap_command.clone())
        .await
        .unwrap();
    assert_eq!(
        scrapped.inspection.status,
        QualityInspectionStatus::Scrapped
    );
    assert_eq!(scrapped.inspection.version, 2);
    assert_eq!(
        scrapped.inspection.scrap_disposition,
        Some(ScrapDisposition::CutAndDestroyed)
    );
    assert_eq!(
        ctx.quality
            .get_inspection(ctx.tenant_id, ctx.organization_id, scrapped.inspection.id)
            .await
            .unwrap(),
        scrapped.inspection
    );
    assert_eq!(scrapped.reel.status, ReelStatus::Scrapped);
    assert_eq!(scrapped.reel.quality_status, QualityStatus::Rejected);
    assert!(scrapped.reel.remaining_length.is_zero());
    assert!(scrapped.reel.remaining_cost_value.is_zero());
    assert!(scrapped.reel.reserved_length.is_zero());
    let scrapped_balance = balance(&ctx, &scrapped.reel).await;
    assert_eq!(scrapped_balance.on_hand, d("0"));
    assert_eq!(scrapped_balance.reserved, d("0"));
    assert_eq!(scrapped_balance.blocked, d("0"));
    assert_eq!(balance(&ctx, &scrap_pending.reel).await.on_hand, d("0"));
    let scrap_ledger = ctx
        .db
        .list_ledger_for_document(ctx.tenant_id, scrap_pending.inspection.id)
        .await
        .unwrap();
    let adjustment = scrap_ledger
        .iter()
        .find(|entry| entry.kind == MovementKind::StockAdjustment)
        .unwrap();
    assert_eq!(adjustment.quantity_delta, d("-100"));
    assert_eq!(adjustment.cost_delta.value(), d("-1000"));
    assert_eq!(adjustment.blocked_delta, d("-100"));
    assert_eq!(
        ctx.quality.approve_inspection(scrap_command).await.unwrap(),
        scrapped
    );
    assert_consistent(&ctx, &scrapped.reel).await;

    let history = ctx
        .db
        .list_reel_events(ctx.tenant_id, scrap_reel.id)
        .await
        .unwrap();
    let scrap_event = history
        .iter()
        .find(|event| event.event_type == "quality_inspection_scrapped")
        .unwrap();
    assert_eq!(scrap_event.source_document_id, scrap_pending.inspection.id);
    assert_eq!(scrap_event.actor_user_id, Some(ctx.approver));
    assert_eq!(scrap_event.reason.as_deref(), Some("质量经理审批"));
    assert_eq!(scrap_event.length_delta_m, d("-100"));
    assert_eq!(scrap_event.blocked_delta_m, d("-100"));

    // 终态不可再次审批，已报废盘不能再提交或出库。
    let mut repeat_approval = approve(&ctx, &scrap_pending, QualityDecision::Release, "terminal");
    repeat_approval.expected_reel_version = scrapped.reel.version;
    assert!(ctx
        .quality
        .approve_inspection(repeat_approval)
        .await
        .is_err());
    assert!(ctx
        .quality
        .submit_inspection(submit(&ctx, &scrapped.reel, "scrapped-resubmit"))
        .await
        .is_err());
    issue(&ctx, &scrapped.reel, "scrapped-issue").await;
    assert_eq!(
        ctx.db
            .get_reel(ctx.tenant_id, scrap_reel.id)
            .await
            .unwrap()
            .unwrap(),
        scrapped.reel
    );
}

/// 并发与重复请求：提交唯一性、审批互斥、幂等重放及库存最终一致性。
pub async fn quality_concurrency_contract(db: Arc<dyn Database>) {
    let ctx = context(db, "质量检查并发契约").await;
    let reel = receive(&ctx, "QUALITY-CONCURRENT-SUBMIT").await;
    let command = submit(&ctx, &reel, "quality-concurrent-submit");
    let (first, second) = tokio::join!(
        ctx.quality.submit_inspection(command.clone()),
        ctx.quality.submit_inspection(command.clone())
    );
    let first = first.unwrap();
    let second = second.unwrap();
    assert_eq!(first, second);
    assert_eq!(
        ctx.quality
            .list_inspections(ctx.tenant_id, ctx.organization_id, reel.id)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        ctx.db
            .list_audit_events(ctx.tenant_id, "quality_inspection", first.inspection.id)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_consistent(&ctx, &first.reel).await;

    // 同键异载荷并发只能成功一个。
    let conflict_reel = receive(&ctx, "QUALITY-CONCURRENT-HASH").await;
    let command = submit(&ctx, &conflict_reel, "quality-concurrent-hash");
    let mut changed = command.clone();
    changed.reason = "并发异载荷".into();
    let (first, second) = tokio::join!(
        ctx.quality.submit_inspection(command),
        ctx.quality.submit_inspection(changed)
    );
    assert_eq!(usize::from(first.is_ok()) + usize::from(second.is_ok()), 1);
    let current = ctx
        .db
        .get_reel(ctx.tenant_id, conflict_reel.id)
        .await
        .unwrap()
        .unwrap();
    assert_consistent(&ctx, &current).await;

    // 不同键提交同一版本也只能形成一个待审批记录。
    let duplicate_reel = receive(&ctx, "QUALITY-CONCURRENT-PENDING").await;
    let (first, second) = tokio::join!(
        ctx.quality
            .submit_inspection(submit(&ctx, &duplicate_reel, "pending-one")),
        ctx.quality
            .submit_inspection(submit(&ctx, &duplicate_reel, "pending-two"))
    );
    assert_eq!(usize::from(first.is_ok()) + usize::from(second.is_ok()), 1);
    let current = ctx
        .db
        .get_reel(ctx.tenant_id, duplicate_reel.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.status, ReelStatus::Frozen);
    assert_eq!(
        ctx.quality
            .list_inspections(ctx.tenant_id, ctx.organization_id, duplicate_reel.id)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_consistent(&ctx, &current).await;

    // 放行和报废竞争同一检查：只能一个终态成功。
    let decision_reel = receive(&ctx, "QUALITY-CONCURRENT-DECISION").await;
    let pending = ctx
        .quality
        .submit_inspection(submit(&ctx, &decision_reel, "decision-submit"))
        .await
        .unwrap();
    let (release, scrap) = tokio::join!(
        ctx.quality.approve_inspection(approve(
            &ctx,
            &pending,
            QualityDecision::Release,
            "decision-release"
        )),
        ctx.quality.approve_inspection(approve(
            &ctx,
            &pending,
            QualityDecision::Scrap,
            "decision-scrap"
        ))
    );
    assert_eq!(usize::from(release.is_ok()) + usize::from(scrap.is_ok()), 1);
    let current = ctx
        .db
        .get_reel(ctx.tenant_id, decision_reel.id)
        .await
        .unwrap()
        .unwrap();
    if release.is_ok() {
        assert_eq!(current.status, ReelStatus::Available);
        assert_eq!(current.remaining_length.value(), d("100"));
        assert_eq!(current.remaining_cost_value.value(), d("1000"));
    } else {
        assert_eq!(current.status, ReelStatus::Scrapped);
        assert!(current.remaining_length.is_zero());
        assert!(current.remaining_cost_value.is_zero());
    }
    assert!(ctx
        .quality
        .get_inspection(ctx.tenant_id, ctx.organization_id, pending.inspection.id)
        .await
        .unwrap()
        .status
        .is_terminal());
    assert_eq!(
        ctx.db
            .list_audit_events(ctx.tenant_id, "quality_inspection", pending.inspection.id)
            .await
            .unwrap()
            .len(),
        2
    );
    assert_consistent(&ctx, &current).await;

    // 相同审批键并发重放返回完全相同的响应。
    let replay_reel = receive(&ctx, "QUALITY-CONCURRENT-APPROVAL-REPLAY").await;
    let pending = ctx
        .quality
        .submit_inspection(submit(&ctx, &replay_reel, "replay-submit"))
        .await
        .unwrap();
    let command = approve(&ctx, &pending, QualityDecision::Release, "approval-replay");
    let (first, second) = tokio::join!(
        ctx.quality.approve_inspection(command.clone()),
        ctx.quality.approve_inspection(command)
    );
    assert_eq!(first.unwrap(), second.unwrap());
    let current = ctx
        .db
        .get_reel(ctx.tenant_id, replay_reel.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.status, ReelStatus::Available);
    assert_consistent(&ctx, &current).await;
}
