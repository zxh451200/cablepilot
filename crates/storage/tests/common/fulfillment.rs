//! 销售出库履约场景：分配计划 → 拣货扫码 → 独立复核 → 原子过账。
//! SQLite 与 PostgreSQL 必须得到同样的数量、成本和证据链结果。

use super::{d, Database};
use cablepilot_core::domain::fulfillment::{
    FulfillmentPlanStatus, PickScanCommand, PickScanContent, PickingTaskStatus,
    ReviewSnapshotStatus, ScanResult,
};
use cablepilot_core::domain::identity::{permission, NewUser, Role, UserAccount};
use cablepilot_core::domain::ids::new_id;
use cablepilot_core::domain::partner::PartnerType;
use cablepilot_core::domain::purchase::NewPurchaseOrderLine;
use cablepilot_core::domain::sales::NewSalesOrderLine;
use cablepilot_core::services::fulfillment::{
    AllocateFulfillmentPlanCommand, CancelFulfillmentPlanCommand, CompleteFulfillmentPickCommand,
    CreateFulfillmentPlanCommand, FulfillmentPlanCommand, FulfillmentTaskAssignment,
    FulfillmentTaskCommand, RecordFulfillmentScanCommand, RejectFulfillmentReviewCommand,
    ReviseFulfillmentPlanLineCommand,
};
use cablepilot_core::services::{
    FulfillmentService, InventoryService, PartnerService, PurchaseService, SalesService,
    SetupService,
};
use rust_decimal::Decimal;
use std::sync::Arc;

struct Fixture {
    db: Arc<dyn Database>,
    tenant_id: uuid::Uuid,
    organization_id: uuid::Uuid,
    warehouse_id: uuid::Uuid,
    customer_id: uuid::Uuid,
    sku_id: uuid::Uuid,
    order_id: uuid::Uuid,
    order_line_id: uuid::Uuid,
    reservation_id: uuid::Uuid,
    reel_id: uuid::Uuid,
    picker: uuid::Uuid,
    reviewer: uuid::Uuid,
    fulfillment: FulfillmentService,
}

async fn fixture(db: Arc<dyn Database>, label: &str) -> Fixture {
    let setup = SetupService::new(db.clone());
    let inventory = InventoryService::new(db.clone());
    let purchase = PurchaseService::new(db.clone(), inventory.clone());
    let sales = SalesService::new(db.clone(), inventory.clone());
    let partners = PartnerService::new(db.clone());
    let fulfillment = FulfillmentService::new(db.clone(), inventory.clone());

    let company = setup
        .create_company(&format!("履约测试-{label}"))
        .await
        .unwrap();
    let warehouse = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
    let sku = setup
        .create_sku(
            company.tenant_id,
            &format!("FP-{label}"),
            "履约测试电缆",
            true,
        )
        .await
        .unwrap();
    let customer = partners
        .create_partner(
            company.tenant_id,
            &format!("CUST-{label}"),
            PartnerType::Customer,
            "履约客户",
            "客户",
            None,
            None,
            None,
            0,
            d("0"),
        )
        .await
        .unwrap();
    let supplier = partners
        .create_partner(
            company.tenant_id,
            &format!("SUPP-{label}"),
            PartnerType::Supplier,
            "履约供应商",
            "供应商",
            None,
            None,
            None,
            0,
            d("0"),
        )
        .await
        .unwrap();

    let (po, po_lines) = purchase
        .create_order(
            company.tenant_id,
            company.organization_id,
            supplier.id,
            warehouse.id,
            vec![NewPurchaseOrderLine {
                sku_id: sku.id,
                reel_count: 1,
                expected_length: d("100"),
                unit_cost: d("1000"),
            }],
            None,
        )
        .await
        .unwrap();
    purchase
        .confirm_order(company.tenant_id, po.id, po.version)
        .await
        .unwrap();
    let (receipt, _) = purchase
        .create_receipt(
            company.tenant_id,
            company.organization_id,
            Some(po.id),
            warehouse.id,
            vec![super::receipt_line_helper(
                po_lines[0].id,
                sku.id,
                &format!("REEL-{label}"),
                "100",
                "1000",
            )],
            None,
        )
        .await
        .unwrap();
    purchase
        .post_receipt(company.tenant_id, receipt.id, &format!("{label}-receive"))
        .await
        .unwrap();
    let reel = inventory
        .list_reels(company.tenant_id)
        .await
        .unwrap()
        .remove(0);

    let (order, lines) = sales
        .create_order(
            company.tenant_id,
            company.organization_id,
            customer.id,
            warehouse.id,
            vec![NewSalesOrderLine {
                sku_id: sku.id,
                ordered_qty: d("70"),
                unit_price: d("20"),
            }],
            None,
        )
        .await
        .unwrap();
    sales
        .confirm_order(company.tenant_id, order.id, order.version)
        .await
        .unwrap();
    let picker = UserAccount::create(
        NewUser {
            login_name: format!("picker-{label}"),
            display_name: "履约拣货员".into(),
            password: None,
        },
        None,
    )
    .unwrap();
    let picker_role = Role {
        id: new_id(),
        tenant_id: company.tenant_id,
        role_code: format!("fulfillment_picker_{label}"),
        role_name: "履约拣货员".into(),
        permissions: vec![permission::INVENTORY_ISSUE.into()],
        version: 1,
        deleted_at: None,
    };
    let mut tx = db.begin().await.unwrap();
    tx.insert_user(company.tenant_id, &picker).await.unwrap();
    let picker_role_id = tx.upsert_role(&picker_role).await.unwrap();
    tx.assign_role(company.tenant_id, picker.id, picker_role_id)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let reservation = sales
        .reserve_order_line_with_actor(
            company.tenant_id,
            order.id,
            lines[0].id,
            Some(reel.id),
            d("60"),
            "fifo".into(),
            &format!("{label}-reserve"),
            Some(picker.id),
        )
        .await
        .unwrap();

    Fixture {
        db,
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        warehouse_id: warehouse.id,
        customer_id: customer.id,
        sku_id: sku.id,
        order_id: order.id,
        order_line_id: lines[0].id,
        reservation_id: reservation.id,
        reel_id: reel.id,
        picker: picker.id,
        reviewer: new_id(),
        fulfillment,
    }
}

impl Fixture {
    async fn create_plan(&self, key: &str) -> cablepilot_core::repository::FulfillmentPlanState {
        self.fulfillment
            .create_plan(CreateFulfillmentPlanCommand {
                tenant_id: self.tenant_id,
                organization_id: self.organization_id,
                sales_order_id: self.order_id,
                customer_id: self.customer_id,
                warehouse_id: self.warehouse_id,
                document_no: format!("FP-{key}"),
                allocation_rule: "fifo".into(),
                algorithm_version: "v1".into(),
                created_by: self.picker,
                lines: vec![
                    cablepilot_core::services::fulfillment::NewFulfillmentPlanLine {
                        line_no: 1,
                        sales_order_line_id: self.order_line_id,
                        reservation_id: self.reservation_id,
                        sku_id: self.sku_id,
                        reel_id: Some(self.reel_id),
                        lot_code: None,
                        location_code: None,
                        planned_qty: d("60"),
                        tolerance: d("0.5"),
                        assigned_to: self.picker,
                    },
                ],
                idempotency_key: key.into(),
            })
            .await
            .unwrap()
    }

    async fn allocate(
        &self,
        state: &cablepilot_core::repository::FulfillmentPlanState,
        key: &str,
    ) -> cablepilot_core::repository::FulfillmentPlanState {
        self.fulfillment
            .allocate_plan(AllocateFulfillmentPlanCommand {
                plan: FulfillmentPlanCommand {
                    tenant_id: self.tenant_id,
                    organization_id: self.organization_id,
                    plan_id: state.plan.id,
                    expected_plan_version: state.plan.version,
                    actor_user_id: self.picker,
                    idempotency_key: key.into(),
                },
                assignments: vec![FulfillmentTaskAssignment {
                    plan_line_id: state.lines[0].id,
                    assigned_to: self.picker,
                }],
            })
            .await
            .unwrap()
    }

    async fn scan(
        &self,
        task_id: uuid::Uuid,
        key: &str,
        observed_qty: Decimal,
    ) -> cablepilot_core::domain::fulfillment::PickScanEvent {
        self.scan_as(task_id, key, observed_qty, self.picker)
            .await
            .unwrap()
    }

    async fn scan_as(
        &self,
        task_id: uuid::Uuid,
        key: &str,
        observed_qty: Decimal,
        scanned_by: uuid::Uuid,
    ) -> Result<cablepilot_core::domain::fulfillment::PickScanEvent, cablepilot_core::AppError>
    {
        self.fulfillment
            .record_scan(RecordFulfillmentScanCommand {
                tenant_id: self.tenant_id,
                organization_id: self.organization_id,
                task_id,
                scan: PickScanCommand {
                    scan_key: key.into(),
                    content: PickScanContent {
                        sku_id: self.sku_id,
                        warehouse_id: self.warehouse_id,
                        reel_id: Some(self.reel_id),
                        location_code: None,
                        observed_qty: Some(observed_qty),
                    },
                    scanned_by,
                    scanned_at: "2026-11-26T20:00:00Z".into(),
                },
            })
            .await
    }

    async fn task_command(
        &self,
        task_id: uuid::Uuid,
        version: i64,
        key: &str,
    ) -> FulfillmentTaskCommand {
        FulfillmentTaskCommand {
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            task_id,
            expected_task_version: version,
            actor_user_id: self.picker,
            idempotency_key: key.into(),
        }
    }
}

/// 正常闭环：计划、分配、扫码、独立复核、原子过账，并检查库存/成本/证据链。
pub async fn fulfillment_lifecycle_contract(db: Arc<dyn Database>) {
    let f = fixture(db.clone(), "LIFE").await;
    let draft = f.create_plan("life-create").await;
    assert_eq!(draft.plan.status, FulfillmentPlanStatus::Draft);
    assert!(draft.tasks.is_empty());

    let allocated = f.allocate(&draft, "life-allocate").await;
    assert_eq!(allocated.plan.status, FulfillmentPlanStatus::Allocated);
    assert_eq!(allocated.tasks.len(), 1);
    assert_eq!(allocated.tasks[0].status, PickingTaskStatus::Pending);
    let task = allocated.tasks[0].clone();

    let started = f
        .fulfillment
        .start_task(f.task_command(task.id, task.version, "life-start").await)
        .await
        .unwrap();
    assert_eq!(started.tasks[0].status, PickingTaskStatus::Picking);

    let scan = f.scan(task.id, "life-scan-1", d("60")).await;
    assert_eq!(scan.result, ScanResult::Matched);
    let replay = f.scan(task.id, "life-scan-1", d("60")).await;
    assert_eq!(replay.id, scan.id);
    assert_eq!(
        f.fulfillment
            .list_scans(f.tenant_id, f.organization_id, task.id)
            .await
            .unwrap()
            .len(),
        1,
        "重复 scan_key 不得追加第二条事件"
    );

    let picked = f
        .fulfillment
        .complete_pick(CompleteFulfillmentPickCommand {
            task: f
                .task_command(task.id, started.tasks[0].version, "life-pick")
                .await,
            actual_qty: d("60"),
        })
        .await
        .unwrap();
    assert_eq!(picked.tasks[0].status, PickingTaskStatus::Picked);

    let review = f
        .fulfillment
        .submit_review(
            f.task_command(task.id, picked.tasks[0].version, "life-submit")
                .await,
        )
        .await
        .unwrap();
    assert_eq!(review.tasks[0].status, PickingTaskStatus::ReviewPending);
    assert_eq!(
        review.review_snapshots[0].status,
        ReviewSnapshotStatus::Pending
    );

    let mut approve = f
        .task_command(task.id, review.tasks[0].version, "life-approve")
        .await;
    approve.actor_user_id = f.picker;
    assert!(
        f.fulfillment.approve_review(approve).await.is_err(),
        "拣货人不能复核自己的任务"
    );

    let mut approve = f
        .task_command(task.id, review.tasks[0].version, "life-approve")
        .await;
    approve.actor_user_id = f.reviewer;
    let approved = f.fulfillment.approve_review(approve).await.unwrap();
    assert_eq!(approved.tasks[0].status, PickingTaskStatus::Approved);
    assert_eq!(
        approved.review_snapshots[0].status,
        ReviewSnapshotStatus::Approved
    );

    let posted = f
        .fulfillment
        .post_task(
            f.task_command(task.id, approved.tasks[0].version, "life-post")
                .await,
        )
        .await
        .unwrap();
    assert_eq!(posted.state.plan.status, FulfillmentPlanStatus::Completed);
    assert_eq!(posted.state.tasks[0].status, PickingTaskStatus::Posted);
    assert_eq!(posted.state.delivery_lines.len(), 1);
    assert_eq!(posted.sales_delivery_line.delivered_qty.value(), d("60"));
    assert_eq!(posted.sales_delivery_line.cost_amount.value(), d("600"));
    assert!(posted.receivable_document_id.is_some(), "应形成应收来源");

    let reel =
        f.db.get_reel(f.tenant_id, f.reel_id)
            .await
            .unwrap()
            .unwrap();
    assert_eq!(reel.remaining_length.value(), d("40"));
    assert_eq!(reel.remaining_cost_value.value(), d("400"));
    let balance =
        f.db.get_balance(&cablepilot_core::domain::inventory::BalanceKey {
            tenant_id: f.tenant_id,
            organization_id: f.organization_id,
            warehouse_id: f.warehouse_id,
            location_id: None,
            sku_id: f.sku_id,
            reel_id: Some(f.reel_id),
            lot_code: None,
            quality_status: "released".into(),
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(balance.on_hand, d("40"));
    assert_eq!(balance.reserved, Decimal::ZERO);
    assert_eq!(
        f.db.list_ledger_for_document(f.tenant_id, f.order_id)
            .await
            .unwrap()
            .len(),
        1,
        "一次出库对应一条负向库存流水"
    );
    assert!(
        f.db.list_reel_events(f.tenant_id, f.reel_id)
            .await
            .unwrap()
            .len()
            >= 3,
        "预留 + 核销 + 出库应留下追加式盘号事件"
    );
    assert!(
        f.db.list_audit_events(f.tenant_id, "picking_task", task.id)
            .await
            .unwrap()
            .len()
            >= 5,
        "开始/扫码/完成/提交/批准/过账均应有审计"
    );
    assert!(!f
        .db
        .list_outbox_events(f.tenant_id, "fulfillment.task_posted")
        .await
        .unwrap()
        .is_empty());
}

/// 守卫场景：修订使快照失效、驳回后可修正重提、取消释放预留。
pub async fn fulfillment_review_guard_contract(db: Arc<dyn Database>) {
    let f = fixture(db, "GUARD").await;
    let draft = f.create_plan("guard-create").await;
    let allocated = f.allocate(&draft, "guard-allocate").await;
    let task = allocated.tasks[0].clone();
    let started = f
        .fulfillment
        .start_task(f.task_command(task.id, task.version, "guard-start").await)
        .await
        .unwrap();
    f.scan(task.id, "guard-scan", d("60")).await;
    let picked = f
        .fulfillment
        .complete_pick(CompleteFulfillmentPickCommand {
            task: f
                .task_command(task.id, started.tasks[0].version, "guard-pick")
                .await,
            actual_qty: d("60"),
        })
        .await
        .unwrap();
    let review = f
        .fulfillment
        .submit_review(
            f.task_command(task.id, picked.tasks[0].version, "guard-submit")
                .await,
        )
        .await
        .unwrap();

    let revised = f
        .fulfillment
        .revise_plan_line(ReviseFulfillmentPlanLineCommand {
            plan: FulfillmentPlanCommand {
                tenant_id: f.tenant_id,
                organization_id: f.organization_id,
                plan_id: allocated.plan.id,
                expected_plan_version: review.plan.version,
                actor_user_id: f.picker,
                idempotency_key: "guard-revise".into(),
            },
            plan_line_id: allocated.lines[0].id,
            expected_plan_line_version: review.lines[0].version,
            planned_qty: d("60.2"),
            tolerance: d("0.5"),
            reason: "客户改单".into(),
        })
        .await
        .unwrap();
    assert_eq!(
        revised.review_snapshots[0].status,
        ReviewSnapshotStatus::Invalidated
    );
    let mut approve = f
        .task_command(task.id, revised.tasks[0].version, "guard-approve-invalid")
        .await;
    approve.actor_user_id = f.reviewer;
    assert!(f.fulfillment.approve_review(approve).await.is_err());

    let mut reject = f
        .task_command(task.id, revised.tasks[0].version, "guard-reject")
        .await;
    reject.actor_user_id = f.reviewer;
    let rejected = f
        .fulfillment
        .reject_review(RejectFulfillmentReviewCommand {
            task: reject,
            reason: "计划已修订".into(),
        })
        .await
        .unwrap();
    assert_eq!(rejected.tasks[0].status, PickingTaskStatus::Picked);

    f.scan(task.id, "guard-scan-corrected", d("60.2")).await;
    let corrected = f
        .fulfillment
        .correct_actual(CompleteFulfillmentPickCommand {
            task: f
                .task_command(task.id, rejected.tasks[0].version, "guard-correct")
                .await,
            actual_qty: d("60.2"),
        })
        .await
        .unwrap();
    let resubmitted = f
        .fulfillment
        .submit_review(
            f.task_command(task.id, corrected.tasks[0].version, "guard-resubmit")
                .await,
        )
        .await
        .unwrap();
    assert_eq!(resubmitted.review_snapshots.len(), 2);
    assert_eq!(
        resubmitted.review_snapshots[1].status,
        ReviewSnapshotStatus::Pending
    );

    let cancelled = f
        .fulfillment
        .cancel_plan(CancelFulfillmentPlanCommand {
            plan: FulfillmentPlanCommand {
                tenant_id: f.tenant_id,
                organization_id: f.organization_id,
                plan_id: resubmitted.plan.id,
                expected_plan_version: resubmitted.plan.version,
                actor_user_id: f.picker,
                idempotency_key: "guard-cancel".into(),
            },
            reason: "客户取消订单".into(),
        })
        .await
        .unwrap();
    assert_eq!(cancelled.plan.status, FulfillmentPlanStatus::Cancelled);
    assert_eq!(
        cancelled.review_snapshots[1].status,
        ReviewSnapshotStatus::Invalidated
    );
    let reservations =
        f.db.list_stock_reservations(f.tenant_id, Some(f.order_id))
            .await
            .unwrap();
    assert_eq!(reservations[0].remaining(), Decimal::ZERO, "取消应释放预留");
}

pub async fn fulfillment_actor_and_version_guard_contract(db: Arc<dyn Database>) {
    let f = fixture(db, "ACTOR").await;
    let draft = f.create_plan("actor-create").await;
    let allocated = f.allocate(&draft, "actor-allocate").await;
    let task = allocated.tasks[0].clone();

    assert!(f
        .scan_as(task.id, "actor-wrong-scan", d("60"), f.reviewer)
        .await
        .is_err());
    let started = f
        .fulfillment
        .start_task(f.task_command(task.id, task.version, "actor-start").await)
        .await
        .unwrap();
    f.scan(task.id, "actor-scan", d("60")).await;

    let mut wrong_complete = f
        .task_command(task.id, started.tasks[0].version, "actor-wrong-complete")
        .await;
    wrong_complete.actor_user_id = f.reviewer;
    assert!(f
        .fulfillment
        .complete_pick(CompleteFulfillmentPickCommand {
            task: wrong_complete,
            actual_qty: d("60"),
        })
        .await
        .is_err());

    let picked = f
        .fulfillment
        .complete_pick(CompleteFulfillmentPickCommand {
            task: f
                .task_command(task.id, started.tasks[0].version, "actor-complete")
                .await,
            actual_qty: d("60"),
        })
        .await
        .unwrap();
    let mut wrong_submit = f
        .task_command(task.id, picked.tasks[0].version, "actor-wrong-submit")
        .await;
    wrong_submit.actor_user_id = f.reviewer;
    assert!(f.fulfillment.submit_review(wrong_submit).await.is_err());

    let review = f
        .fulfillment
        .submit_review(
            f.task_command(task.id, picked.tasks[0].version, "actor-submit")
                .await,
        )
        .await
        .unwrap();
    assert!(f
        .fulfillment
        .list_scans(f.tenant_id, new_id(), task.id)
        .await
        .is_err());

    let mut reject = f
        .task_command(task.id, review.tasks[0].version, "actor-reject")
        .await;
    reject.actor_user_id = f.reviewer;
    let rejected = f
        .fulfillment
        .reject_review(RejectFulfillmentReviewCommand {
            task: reject,
            reason: "需要修正".into(),
        })
        .await
        .unwrap();
    assert_eq!(rejected.tasks[0].status, PickingTaskStatus::Picked);

    let stale_complete = f
        .task_command(task.id, picked.tasks[0].version, "actor-stale-complete")
        .await;
    assert!(f
        .fulfillment
        .complete_pick(CompleteFulfillmentPickCommand {
            task: stale_complete,
            actual_qty: d("60"),
        })
        .await
        .is_err());
    let current = f
        .fulfillment
        .get_task(f.tenant_id, f.organization_id, task.id)
        .await
        .unwrap();
    assert_eq!(current.version, rejected.tasks[0].version);
}

pub async fn fulfillment_concurrent_start_contract(db: Arc<dyn Database>) {
    let f = fixture(db, "CONCURRENT").await;
    let draft = f.create_plan("concurrent-create").await;
    let allocated = f.allocate(&draft, "concurrent-allocate").await;
    let task = allocated.tasks[0].clone();
    let left = f
        .task_command(task.id, task.version, "concurrent-start-left")
        .await;
    let right = f
        .task_command(task.id, task.version, "concurrent-start-right")
        .await;
    let (left, right) = tokio::join!(
        f.fulfillment.start_task(left),
        f.fulfillment.start_task(right)
    );
    assert!(left.is_ok() ^ right.is_ok());
    let current = f
        .fulfillment
        .get_task(f.tenant_id, f.organization_id, task.id)
        .await
        .unwrap();
    assert_eq!(current.status, PickingTaskStatus::Picking);
    assert_eq!(current.version, task.version + 1);
}
