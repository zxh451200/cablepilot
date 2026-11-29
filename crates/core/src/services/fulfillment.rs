//! 销售出库履约服务；以计划头串行化写操作，并在同一事务内完成库存与销售过账。

use crate::domain::fulfillment::{
    append_pick_scan, FulfillmentDeliveryLine, FulfillmentPlan, FulfillmentPlanLine,
    FulfillmentPlanStatus, PickScanCommand, PickScanEvent, PickingTask, PickingTaskStatus,
    ReviewSnapshot,
};
use crate::domain::identity::permission;
use crate::domain::ids::{
    new_id, DocumentId, OrganizationId, PartnerId, ReelId, SkuId, TenantId, UserId, WarehouseId,
};
use crate::domain::inventory::{BalanceKey, InventoryBalance, MovementKind};
use crate::domain::partner::PartnerStatus;
use crate::domain::purchase::{FinanceDirection, FinanceDocument, FinanceStatus};
use crate::domain::quantity::{Meters, Money};
use crate::domain::reel::{CableReel, QualityStatus, ReelStatus};
use crate::domain::reservation::{ReservationStatus, StockReservation};
use crate::domain::sales::{SalesDelivery, SalesDeliveryLine, SalesOrder, SalesOrderLine};
use crate::repository::{
    AuditEvent, Database, FulfillmentPlanState, IdempotencyClaim, OutboxEvent, ReelEvent,
    Transaction,
};
use crate::services::inventory::{
    CutReelCommand, InventoryService, IssueQuantityCommand, IssueWholeReelCommand, PostingResult,
};
use crate::AppError;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use time::OffsetDateTime;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewFulfillmentPlanLine {
    pub line_no: i32,
    pub sales_order_line_id: DocumentId,
    pub reservation_id: DocumentId,
    pub sku_id: SkuId,
    pub reel_id: Option<ReelId>,
    pub lot_code: Option<String>,
    pub location_code: Option<String>,
    pub planned_qty: Decimal,
    pub tolerance: Decimal,
    pub assigned_to: UserId,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateFulfillmentPlanCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub sales_order_id: DocumentId,
    pub customer_id: PartnerId,
    pub warehouse_id: WarehouseId,
    pub document_no: String,
    pub allocation_rule: String,
    pub algorithm_version: String,
    pub created_by: UserId,
    pub lines: Vec<NewFulfillmentPlanLine>,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FulfillmentPlanCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub plan_id: DocumentId,
    pub expected_plan_version: i64,
    pub actor_user_id: UserId,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FulfillmentTaskAssignment {
    pub plan_line_id: DocumentId,
    pub assigned_to: UserId,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AllocateFulfillmentPlanCommand {
    #[serde(flatten)]
    pub plan: FulfillmentPlanCommand,
    pub assignments: Vec<FulfillmentTaskAssignment>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviseFulfillmentPlanLineCommand {
    #[serde(flatten)]
    pub plan: FulfillmentPlanCommand,
    pub plan_line_id: DocumentId,
    pub expected_plan_line_version: i64,
    pub planned_qty: Decimal,
    pub tolerance: Decimal,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CancelFulfillmentPlanCommand {
    #[serde(flatten)]
    pub plan: FulfillmentPlanCommand,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FulfillmentTaskCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub task_id: DocumentId,
    pub expected_task_version: i64,
    pub actor_user_id: UserId,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompleteFulfillmentPickCommand {
    #[serde(flatten)]
    pub task: FulfillmentTaskCommand,
    pub actual_qty: Decimal,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateFulfillmentLogisticsCommand {
    pub task: FulfillmentTaskCommand,
    pub carrier: Option<String>,
    pub tracking_no: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordFulfillmentScanCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub task_id: DocumentId,
    pub scan: PickScanCommand,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RejectFulfillmentReviewCommand {
    #[serde(flatten)]
    pub task: FulfillmentTaskCommand,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FulfillmentPostingResult {
    pub state: FulfillmentPlanState,
    pub sales_delivery: SalesDelivery,
    pub sales_delivery_line: SalesDeliveryLine,
    pub receivable_document_id: Option<DocumentId>,
}

#[derive(Clone)]
pub struct FulfillmentService {
    db: Arc<dyn Database>,
    inventory: InventoryService,
}

impl FulfillmentService {
    pub fn new(db: Arc<dyn Database>, inventory: InventoryService) -> Self {
        Self { db, inventory }
    }

    /// 建立草稿计划和初始行；此时不创建任务，也不改变库存预留。
    pub async fn create_plan(
        &self,
        cmd: CreateFulfillmentPlanCommand,
    ) -> Result<FulfillmentPlanState, AppError> {
        validate_version(cmd_expected_version(&cmd)?)?;
        let request_hash = hash_request(&cmd)?;
        let key = storage_key("create", &cmd.idempotency_key)?;
        let now = now_text()?;
        let mut tx = self.db.begin().await?;
        if let Some(result) = claim(&mut tx, cmd.tenant_id, &key, &request_hash).await? {
            return Ok(result);
        }
        let (order, order_lines) = lock_order(&mut tx, cmd.tenant_id, cmd.sales_order_id).await?;
        validate_order_binding(
            &order,
            cmd.organization_id,
            cmd.customer_id,
            cmd.warehouse_id,
        )?;
        order.ensure_deliverable()?;
        if tx
            .get_warehouse(cmd.tenant_id, cmd.organization_id, cmd.warehouse_id)
            .await?
            .is_none()
        {
            return Err(AppError::Validation("仓库不存在或不属于当前组织".into()));
        }
        let plan = FulfillmentPlan::draft(
            cmd.tenant_id,
            cmd.organization_id,
            cmd.sales_order_id,
            cmd.customer_id,
            cmd.warehouse_id,
            cmd.document_no,
            cmd.allocation_rule,
            cmd.algorithm_version,
            cmd.created_by,
            now.clone(),
        )?;
        let mut lines = Vec::with_capacity(cmd.lines.len());
        let mut seen_order_lines = HashSet::new();
        for input in cmd.lines {
            let order_line = order_lines
                .iter()
                .find(|line| line.id == input.sales_order_line_id)
                .ok_or_else(|| {
                    AppError::NotFound(format!("销售订单行 {}", input.sales_order_line_id))
                })?;
            if order_line.sku_id != input.sku_id
                || !seen_order_lines.insert(input.sales_order_line_id)
            {
                return Err(AppError::Validation(
                    "计划行 SKU 或销售订单行归属重复/不匹配".into(),
                ));
            }
            let sku = tx
                .get_sku(cmd.tenant_id, input.sku_id)
                .await?
                .ok_or_else(|| AppError::NotFound(format!("商品 {}", input.sku_id)))?;
            if sku.reel_tracked != input.reel_id.is_some() {
                return Err(AppError::Validation(
                    "计划行盘号管理方式与商品不一致".into(),
                ));
            }
            if !sku.reel_tracked && input.lot_code.is_some() {
                return Err(AppError::Validation("非盘号计划行不能指定库存批次".into()));
            }
            lines.push(FulfillmentPlanLine {
                id: new_id(),
                tenant_id: cmd.tenant_id,
                organization_id: cmd.organization_id,
                plan_id: plan.id,
                line_no: input.line_no,
                sales_order_line_id: input.sales_order_line_id,
                reservation_id: input.reservation_id,
                sku_id: input.sku_id,
                warehouse_id: cmd.warehouse_id,
                reel_id: input.reel_id,
                lot_code: clean_optional(input.lot_code, "lot_code")?,
                location_code: clean_optional(input.location_code, "location_code")?,
                sku_code_snapshot: sku.code,
                unit_code: sku.base_unit_code,
                planned_qty: input.planned_qty,
                tolerance: input.tolerance,
                version: 1,
            });
        }
        plan.validate_lines(&lines)?;
        validate_plan_demand(&order_lines, &lines)?;
        tx.insert_fulfillment_plan(&plan, &lines).await?;
        let result = FulfillmentPlanState {
            plan,
            lines,
            tasks: Vec::new(),
            review_snapshots: Vec::new(),
            delivery_lines: Vec::new(),
        };
        finish(
            &mut tx,
            cmd.tenant_id,
            &key,
            cmd.created_by,
            "fulfillment.plan_created",
            "fulfillment_plan",
            result.plan.id,
            &result,
            serde_json::json!({
                "organization_id": cmd.organization_id,
                "plan_id": result.plan.id,
                "sales_order_id": result.plan.sales_order_id,
                "line_count": result.lines.len(),
            }),
            OffsetDateTime::now_utc(),
        )
        .await?;
        tx.commit().await?;
        Ok(result)
    }

    /// 验证真实预留与库存后分配计划，并为每行创建一个Pending任务。
    pub async fn allocate_plan(
        &self,
        cmd: AllocateFulfillmentPlanCommand,
    ) -> Result<FulfillmentPlanState, AppError> {
        validate_version(cmd.plan.expected_plan_version)?;
        // 服务层再次校验租户成员关系与出库权限，避免调用方绕过 HTTP 路由。
        // 账号 active 状态由身份存储在路由层校验；校验先于幂等声明，撤权后不能重放。
        self.validate_pickers(
            cmd.plan.tenant_id,
            &cmd.assignments
                .iter()
                .map(|assignment| assignment.assigned_to)
                .collect::<Vec<_>>(),
        )
        .await?;
        let request_hash = hash_request(&cmd)?;
        let key = storage_key("allocate", &cmd.plan.idempotency_key)?;
        let mut tx = self.db.begin().await?;
        if let Some(result) = claim(&mut tx, cmd.plan.tenant_id, &key, &request_hash).await? {
            return Ok(result);
        }
        let mut state = lock_state(
            &mut tx,
            cmd.plan.tenant_id,
            cmd.plan.organization_id,
            cmd.plan.plan_id,
        )
        .await?;
        ensure_plan_version(&state.plan, cmd.plan.expected_plan_version)?;
        if !state.tasks.is_empty() {
            return Err(AppError::Validation("分配计划已存在拣货任务".into()));
        }
        let (order, order_lines) =
            lock_order(&mut tx, state.plan.tenant_id, state.plan.sales_order_id).await?;
        validate_order_binding(
            &order,
            state.plan.organization_id,
            state.plan.customer_id,
            state.plan.warehouse_id,
        )?;
        order.ensure_deliverable()?;
        state.plan.validate_lines(&state.lines)?;
        validate_plan_demand(&order_lines, &state.lines)?;

        let mut assignments = HashMap::new();
        for assignment in cmd.assignments {
            if assignments
                .insert(assignment.plan_line_id, assignment.assigned_to)
                .is_some()
            {
                return Err(AppError::Validation("同一计划行存在重复任务分配".into()));
            }
        }
        if assignments.len() != state.lines.len() {
            return Err(AppError::Validation(
                "每个计划行必须恰好指定一个拣货人".into(),
            ));
        }
        let now = now_text()?;
        let expected_version = state.plan.version;
        state.plan.allocate(&state.lines, now.clone())?;
        for line in &state.lines {
            let reservation = lock_reservation(&mut tx, line).await?;
            validate_reservation_binding(&reservation, &state.plan, line)?;
            if reservation.reserved_qty != line.planned_qty {
                return Err(AppError::Validation(format!(
                    "预留 {} 数量 {} 与计划行数量 {} 不一致",
                    reservation.id, reservation.reserved_qty, line.planned_qty
                )));
            }
            validate_stock_reservation(&mut tx, &state.plan, line, &reservation).await?;
            let assigned_to = assignments
                .get(&line.id)
                .copied()
                .ok_or_else(|| AppError::Validation(format!("计划行 {} 缺少拣货人", line.id)))?;
            let task = PickingTask::new(&state.plan, line, assigned_to, now.clone())?;
            tx.insert_picking_task(&task).await?;
            state.tasks.push(task);
        }
        state.plan.validate_tasks(&state.lines, &state.tasks)?;
        tx.update_fulfillment_plan(&state.plan, expected_version)
            .await?;
        let result = refresh_state(
            &mut tx,
            cmd.plan.tenant_id,
            cmd.plan.organization_id,
            state.plan.id,
        )
        .await?;
        finish(
            &mut tx,
            cmd.plan.tenant_id,
            &key,
            cmd.plan.actor_user_id,
            "fulfillment.plan_allocated",
            "fulfillment_plan",
            result.plan.id,
            &result,
            serde_json::json!({
                "organization_id": cmd.plan.organization_id,
                "plan_id": result.plan.id,
                "task_count": result.tasks.len(),
                "status": result.plan.status.as_code(),
            }),
            OffsetDateTime::now_utc(),
        )
        .await?;
        tx.commit().await?;
        Ok(result)
    }

    /// 修订数量/公差并同事务调整预留；待复核或已批准快照立即失效。
    pub async fn revise_plan_line(
        &self,
        cmd: ReviseFulfillmentPlanLineCommand,
    ) -> Result<FulfillmentPlanState, AppError> {
        validate_version(cmd.plan.expected_plan_version)?;
        validate_version(cmd.expected_plan_line_version)?;
        let reason = require_text(cmd.reason.clone(), "修订原因")?;
        let request_hash = hash_request(&cmd)?;
        let key = storage_key("revise", &cmd.plan.idempotency_key)?;
        let mut tx = self.db.begin().await?;
        if let Some(result) = claim(&mut tx, cmd.plan.tenant_id, &key, &request_hash).await? {
            return Ok(result);
        }
        let mut state = lock_state(
            &mut tx,
            cmd.plan.tenant_id,
            cmd.plan.organization_id,
            cmd.plan.plan_id,
        )
        .await?;
        ensure_plan_version(&state.plan, cmd.plan.expected_plan_version)?;
        let line_index = state
            .lines
            .iter()
            .position(|line| line.id == cmd.plan_line_id)
            .ok_or_else(|| AppError::NotFound(format!("计划行 {}", cmd.plan_line_id)))?;
        if state.lines[line_index].version != cmd.expected_plan_line_version {
            return Err(AppError::Conflict(format!(
                "计划行 {} 版本已过期",
                cmd.plan_line_id
            )));
        }
        let (mut order, order_lines) =
            lock_order(&mut tx, state.plan.tenant_id, state.plan.sales_order_id).await?;
        validate_order_binding(
            &order,
            state.plan.organization_id,
            state.plan.customer_id,
            state.plan.warehouse_id,
        )?;
        let old_line = state.lines[line_index].clone();
        let old_tasks = state.tasks.clone();
        let old_snapshots = state.review_snapshots.clone();
        let expected_plan_version = state.plan.version;
        let now = now_text()?;
        state.plan.revise_line(
            &mut state.lines[line_index],
            cmd.planned_qty,
            cmd.tolerance,
            &mut state.tasks,
            now.clone(),
        )?;
        let revised_lines = state.lines.clone();
        validate_plan_demand(&order_lines, &revised_lines)?;
        let line = state.lines[line_index].clone();
        let mut reservation = lock_reservation(&mut tx, &line).await?;
        validate_reservation_binding(&reservation, &state.plan, &line)?;
        if reservation.fulfilled_qty != Decimal::ZERO || reservation.released_qty != Decimal::ZERO {
            return Err(AppError::Validation(
                "已有核销或释放记录的预留不能修订".into(),
            ));
        }
        let expected_reservation_version = reservation.version;
        let delta = line.planned_qty - old_line.planned_qty;
        if !delta.is_zero() {
            reservation.reserved_qty = line.planned_qty;
            reservation.version += 1;
            reservation.validate()?;
            apply_reservation_delta(
                &mut tx,
                &state.plan,
                &line,
                &reservation,
                delta,
                "fulfillment_reservation_revised",
                cmd.plan.actor_user_id,
            )
            .await?;
            tx.update_stock_reservation(&reservation, expected_reservation_version)
                .await?;
        }
        sync_review_snapshots(&mut state);
        persist_review_changes(
            &mut tx,
            &old_tasks,
            &state.tasks,
            &old_snapshots,
            &state.review_snapshots,
        )
        .await?;
        tx.update_fulfillment_plan_line(&line, old_line.version)
            .await?;
        tx.update_fulfillment_plan(&state.plan, expected_plan_version)
            .await?;
        refresh_order_allocation(&mut tx, &mut order, &order_lines).await?;
        let result = refresh_state(
            &mut tx,
            cmd.plan.tenant_id,
            cmd.plan.organization_id,
            state.plan.id,
        )
        .await?;
        finish(
            &mut tx,
            cmd.plan.tenant_id,
            &key,
            cmd.plan.actor_user_id,
            "fulfillment.plan_line_revised",
            "fulfillment_plan",
            result.plan.id,
            &result,
            serde_json::json!({
                "organization_id": cmd.plan.organization_id,
                "plan_id": result.plan.id,
                "plan_line_id": cmd.plan_line_id,
                "before_qty": old_line.planned_qty.to_string(),
                "after_qty": cmd.planned_qty.to_string(),
                "reservation_delta": delta.to_string(),
                "reason": reason,
            }),
            OffsetDateTime::now_utc(),
        )
        .await?;
        tx.commit().await?;
        Ok(result)
    }

    /// 取消未过账计划，并在同一事务释放全部剩余预留和失效复核快照。
    pub async fn cancel_plan(
        &self,
        cmd: CancelFulfillmentPlanCommand,
    ) -> Result<FulfillmentPlanState, AppError> {
        validate_version(cmd.plan.expected_plan_version)?;
        let reason = require_text(cmd.reason.clone(), "取消原因")?;
        let request_hash = hash_request(&cmd)?;
        let key = storage_key("cancel", &cmd.plan.idempotency_key)?;
        let mut tx = self.db.begin().await?;
        if let Some(result) = claim(&mut tx, cmd.plan.tenant_id, &key, &request_hash).await? {
            return Ok(result);
        }
        let mut state = lock_state(
            &mut tx,
            cmd.plan.tenant_id,
            cmd.plan.organization_id,
            cmd.plan.plan_id,
        )
        .await?;
        ensure_plan_version(&state.plan, cmd.plan.expected_plan_version)?;
        let (mut order, order_lines) =
            lock_order(&mut tx, state.plan.tenant_id, state.plan.sales_order_id).await?;
        validate_order_binding(
            &order,
            state.plan.organization_id,
            state.plan.customer_id,
            state.plan.warehouse_id,
        )?;
        let expected_plan_version = state.plan.version;
        let old_tasks = state.tasks.clone();
        let old_snapshots = state.review_snapshots.clone();
        let now = now_text()?;
        state.plan.cancel(&state.tasks, reason, now.clone())?;
        for task in &mut state.tasks {
            task.invalidate_review("分配计划已取消", now.clone());
        }
        let mut released = Decimal::ZERO;
        for line in &state.lines {
            let mut reservation = lock_reservation(&mut tx, line).await?;
            validate_reservation_binding(&reservation, &state.plan, line)?;
            let quantity = reservation.remaining();
            if quantity.is_zero() {
                continue;
            }
            let expected_reservation_version = reservation.version;
            reservation.release(quantity)?;
            apply_reservation_delta(
                &mut tx,
                &state.plan,
                line,
                &reservation,
                -quantity,
                "fulfillment_reservation_released",
                cmd.plan.actor_user_id,
            )
            .await?;
            tx.update_stock_reservation(&reservation, expected_reservation_version)
                .await?;
            released += quantity;
        }
        sync_review_snapshots(&mut state);
        persist_review_changes(
            &mut tx,
            &old_tasks,
            &state.tasks,
            &old_snapshots,
            &state.review_snapshots,
        )
        .await?;
        tx.update_fulfillment_plan(&state.plan, expected_plan_version)
            .await?;
        refresh_order_allocation(&mut tx, &mut order, &order_lines).await?;
        let result = refresh_state(
            &mut tx,
            cmd.plan.tenant_id,
            cmd.plan.organization_id,
            state.plan.id,
        )
        .await?;
        finish(
            &mut tx,
            cmd.plan.tenant_id,
            &key,
            cmd.plan.actor_user_id,
            "fulfillment.plan_cancelled",
            "fulfillment_plan",
            result.plan.id,
            &result,
            serde_json::json!({
                "organization_id": cmd.plan.organization_id,
                "plan_id": result.plan.id,
                "released_qty": released.to_string(),
                "status": result.plan.status.as_code(),
            }),
            OffsetDateTime::now_utc(),
        )
        .await?;
        tx.commit().await?;
        Ok(result)
    }

    /// 开始拣货；只有被指派的拣货人可以开始。
    pub async fn start_task(
        &self,
        cmd: FulfillmentTaskCommand,
    ) -> Result<FulfillmentPlanState, AppError> {
        validate_version(cmd.expected_task_version)?;
        let request_hash = hash_request(&cmd)?;
        let key = storage_key("start", &cmd.idempotency_key)?;
        let mut tx = self.db.begin().await?;
        if let Some(result) = claim(&mut tx, cmd.tenant_id, &key, &request_hash).await? {
            return Ok(result);
        }
        let mut state = self.lock_task_state(&mut tx, &cmd).await?;
        ensure_allocated(&state.plan)?;
        let index = task_index(&state, cmd.task_id)?;
        if state.tasks[index].assigned_to != cmd.actor_user_id {
            return Err(AppError::Forbidden("只有被指派的拣货人可以开始任务".into()));
        }
        let old_version = state.tasks[index].version;
        state.tasks[index].start(cmd.actor_user_id, now_text()?)?;
        tx.update_picking_task(&state.tasks[index], old_version)
            .await?;
        let result =
            refresh_state(&mut tx, cmd.tenant_id, cmd.organization_id, state.plan.id).await?;
        finish_task(
            &mut tx,
            &key,
            cmd.actor_user_id,
            "fulfillment.task_started",
            &result,
            cmd.task_id,
        )
        .await?;
        tx.commit().await?;
        Ok(result)
    }

    pub async fn update_logistics(
        &self,
        cmd: UpdateFulfillmentLogisticsCommand,
    ) -> Result<FulfillmentPlanState, AppError> {
        validate_version(cmd.task.expected_task_version)?;
        let request_hash = hash_request(&cmd)?;
        let key = storage_key("logistics", &cmd.task.idempotency_key)?;
        let mut tx = self.db.begin().await?;
        if let Some(result) = claim(&mut tx, cmd.task.tenant_id, &key, &request_hash).await? {
            return Ok(result);
        }
        let mut state = self.lock_task_state(&mut tx, &cmd.task).await?;
        ensure_allocated(&state.plan)?;
        let index = task_index(&state, cmd.task.task_id)?;
        ensure_picker(&state.tasks[index], cmd.task.actor_user_id)?;
        let old_version = state.tasks[index].version;
        state.tasks[index].set_logistics(cmd.carrier, cmd.tracking_no, now_text()?)?;
        tx.update_picking_task(&state.tasks[index], old_version)
            .await?;
        let result = refresh_state(
            &mut tx,
            cmd.task.tenant_id,
            cmd.task.organization_id,
            state.plan.id,
        )
        .await?;
        finish_task(
            &mut tx,
            &key,
            cmd.task.actor_user_id,
            "fulfillment.logistics_updated",
            &result,
            cmd.task.task_id,
        )
        .await?;
        tx.commit().await?;
        Ok(result)
    }

    /// 追加一次扫码；scan_key同时作为业务幂等键，错扫也作为不可变事实保存。
    pub async fn record_scan(
        &self,
        cmd: RecordFulfillmentScanCommand,
    ) -> Result<PickScanEvent, AppError> {
        let request_hash = hash_request(&cmd)?;
        let key = storage_key("scan", &cmd.scan.scan_key)?;
        let mut tx = self.db.begin().await?;
        if let Some(result) = claim(&mut tx, cmd.tenant_id, &key, &request_hash).await? {
            return Ok(result);
        }
        let state = self.lock_task_state_for_scan(&mut tx, &cmd).await?;
        ensure_allocated(&state.plan)?;
        let task = state
            .tasks
            .iter()
            .find(|task| task.id == cmd.task_id)
            .ok_or_else(|| AppError::NotFound(format!("拣货任务 {}", cmd.task_id)))?;
        ensure_picker(task, cmd.scan.scanned_by)?;
        let line = state
            .lines
            .iter()
            .find(|line| line.id == task.plan_line_id)
            .ok_or_else(|| AppError::NotFound("任务计划行不存在".into()))?;
        let mut events = tx
            .list_pick_scan_events_in_transaction(cmd.tenant_id, cmd.task_id)
            .await?;
        let event = append_pick_scan(&mut events, task, line, cmd.scan)?;
        tx.insert_pick_scan_event(&event).await?;
        let detail = serde_json::json!({
            "organization_id": cmd.organization_id,
            "plan_id": state.plan.id,
            "task_id": event.task_id,
            "scan_event_id": event.id,
            "scan_key": event.scan_key,
            "scanned_by": event.scanned_by,
        });
        finish(
            &mut tx,
            cmd.tenant_id,
            &key,
            event.scanned_by,
            "fulfillment.scan_recorded",
            "picking_task",
            event.task_id,
            &event,
            detail,
            OffsetDateTime::now_utc(),
        )
        .await?;
        tx.commit().await?;
        Ok(event)
    }

    /// 完成拣货，要求最新一次扫码匹配且实测值在公差内。
    pub async fn complete_pick(
        &self,
        cmd: CompleteFulfillmentPickCommand,
    ) -> Result<FulfillmentPlanState, AppError> {
        validate_version(cmd.task.expected_task_version)?;
        let request_hash = hash_request(&cmd)?;
        let key = storage_key("complete-pick", &cmd.task.idempotency_key)?;
        let mut tx = self.db.begin().await?;
        if let Some(result) = claim(&mut tx, cmd.task.tenant_id, &key, &request_hash).await? {
            return Ok(result);
        }
        let mut state = self.lock_task_state(&mut tx, &cmd.task).await?;
        ensure_allocated(&state.plan)?;
        let index = task_index(&state, cmd.task.task_id)?;
        ensure_picker(&state.tasks[index], cmd.task.actor_user_id)?;
        let line = task_line(&state, index)?.clone();
        let events = tx
            .list_pick_scan_events_in_transaction(cmd.task.tenant_id, cmd.task.task_id)
            .await?;
        let old_version = state.tasks[index].version;
        state.tasks[index].complete_pick(&line, &events, cmd.actual_qty, now_text()?)?;
        tx.update_picking_task(&state.tasks[index], old_version)
            .await?;
        let result = refresh_state(
            &mut tx,
            cmd.task.tenant_id,
            cmd.task.organization_id,
            state.plan.id,
        )
        .await?;
        finish_task(
            &mut tx,
            &key,
            cmd.task.actor_user_id,
            "fulfillment.pick_completed",
            &result,
            cmd.task.task_id,
        )
        .await?;
        tx.commit().await?;
        Ok(result)
    }

    /// 驳回后修正实测值；最新匹配扫码必须与修正值完全一致。
    pub async fn correct_actual(
        &self,
        cmd: CompleteFulfillmentPickCommand,
    ) -> Result<FulfillmentPlanState, AppError> {
        validate_version(cmd.task.expected_task_version)?;
        let request_hash = hash_request(&cmd)?;
        let key = storage_key("correct-actual", &cmd.task.idempotency_key)?;
        let mut tx = self.db.begin().await?;
        if let Some(result) = claim(&mut tx, cmd.task.tenant_id, &key, &request_hash).await? {
            return Ok(result);
        }
        let mut state = self.lock_task_state(&mut tx, &cmd.task).await?;
        ensure_allocated(&state.plan)?;
        let index = task_index(&state, cmd.task.task_id)?;
        ensure_picker(&state.tasks[index], cmd.task.actor_user_id)?;
        let line = task_line(&state, index)?.clone();
        let events = tx
            .list_pick_scan_events_in_transaction(cmd.task.tenant_id, cmd.task.task_id)
            .await?;
        let old_version = state.tasks[index].version;
        state.tasks[index].correct_actual(&line, &events, cmd.actual_qty, now_text()?)?;
        tx.update_picking_task(&state.tasks[index], old_version)
            .await?;
        let result = refresh_state(
            &mut tx,
            cmd.task.tenant_id,
            cmd.task.organization_id,
            state.plan.id,
        )
        .await?;
        finish_task(
            &mut tx,
            &key,
            cmd.task.actor_user_id,
            "fulfillment.actual_corrected",
            &result,
            cmd.task.task_id,
        )
        .await?;
        tx.commit().await?;
        Ok(result)
    }

    /// 提交复核并保存不可变内容快照。
    pub async fn submit_review(
        &self,
        cmd: FulfillmentTaskCommand,
    ) -> Result<FulfillmentPlanState, AppError> {
        validate_version(cmd.expected_task_version)?;
        let request_hash = hash_request(&cmd)?;
        let key = storage_key("submit-review", &cmd.idempotency_key)?;
        let mut tx = self.db.begin().await?;
        if let Some(result) = claim(&mut tx, cmd.tenant_id, &key, &request_hash).await? {
            return Ok(result);
        }
        let mut state = self.lock_task_state(&mut tx, &cmd).await?;
        ensure_allocated(&state.plan)?;
        let index = task_index(&state, cmd.task_id)?;
        ensure_picker(&state.tasks[index], cmd.actor_user_id)?;
        let line = task_line(&state, index)?.clone();
        let old_version = state.tasks[index].version;
        state.tasks[index].submit_review(&state.plan, &line, now_text()?)?;
        let snapshot = state.tasks[index]
            .review_snapshot
            .clone()
            .ok_or_else(|| AppError::Storage("提交复核后缺少快照".into()))?;
        tx.insert_review_snapshot(&snapshot).await?;
        tx.update_picking_task(&state.tasks[index], old_version)
            .await?;
        let result =
            refresh_state(&mut tx, cmd.tenant_id, cmd.organization_id, state.plan.id).await?;
        finish_task(
            &mut tx,
            &key,
            cmd.actor_user_id,
            "fulfillment.review_submitted",
            &result,
            cmd.task_id,
        )
        .await?;
        tx.commit().await?;
        Ok(result)
    }

    /// 独立复核人批准；服务再次校验快照内容、版本和拣货/复核人分离。
    pub async fn approve_review(
        &self,
        cmd: FulfillmentTaskCommand,
    ) -> Result<FulfillmentPlanState, AppError> {
        validate_version(cmd.expected_task_version)?;
        let request_hash = hash_request(&cmd)?;
        let key = storage_key("approve-review", &cmd.idempotency_key)?;
        let mut tx = self.db.begin().await?;
        if let Some(result) = claim(&mut tx, cmd.tenant_id, &key, &request_hash).await? {
            return Ok(result);
        }
        let mut state = self.lock_task_state(&mut tx, &cmd).await?;
        ensure_allocated(&state.plan)?;
        let index = task_index(&state, cmd.task_id)?;
        let line = task_line(&state, index)?.clone();
        let old_version = state.tasks[index].version;
        let old_snapshot = state.tasks[index]
            .review_snapshot
            .clone()
            .ok_or_else(|| AppError::Validation("任务缺少复核快照".into()))?;
        state.tasks[index].approve_review(&state.plan, &line, cmd.actor_user_id, now_text()?)?;
        let snapshot = state.tasks[index].review_snapshot.clone().unwrap();
        tx.transition_review_snapshot(&snapshot, old_snapshot.status)
            .await?;
        tx.update_picking_task(&state.tasks[index], old_version)
            .await?;
        let result =
            refresh_state(&mut tx, cmd.tenant_id, cmd.organization_id, state.plan.id).await?;
        finish_task(
            &mut tx,
            &key,
            cmd.actor_user_id,
            "fulfillment.review_approved",
            &result,
            cmd.task_id,
        )
        .await?;
        tx.commit().await?;
        Ok(result)
    }

    /// 独立复核人驳回，任务回到picked以便修正并重新提交。
    pub async fn reject_review(
        &self,
        cmd: RejectFulfillmentReviewCommand,
    ) -> Result<FulfillmentPlanState, AppError> {
        validate_version(cmd.task.expected_task_version)?;
        let reason = require_text(cmd.reason.clone(), "驳回原因")?;
        let request_hash = hash_request(&cmd)?;
        let key = storage_key("reject-review", &cmd.task.idempotency_key)?;
        let mut tx = self.db.begin().await?;
        if let Some(result) = claim(&mut tx, cmd.task.tenant_id, &key, &request_hash).await? {
            return Ok(result);
        }
        let mut state = self.lock_task_state(&mut tx, &cmd.task).await?;
        ensure_allocated(&state.plan)?;
        let index = task_index(&state, cmd.task.task_id)?;
        let line = task_line(&state, index)?.clone();
        let old_version = state.tasks[index].version;
        let old_snapshot = state.tasks[index]
            .review_snapshot
            .clone()
            .ok_or_else(|| AppError::Validation("任务缺少复核快照".into()))?;
        state.tasks[index].reject_review(
            &state.plan,
            &line,
            cmd.task.actor_user_id,
            reason,
            now_text()?,
        )?;
        let snapshot = state.tasks[index].review_snapshot.clone().unwrap();
        if snapshot.status != old_snapshot.status {
            tx.transition_review_snapshot(&snapshot, old_snapshot.status)
                .await?;
        }
        tx.update_picking_task(&state.tasks[index], old_version)
            .await?;
        let result = refresh_state(
            &mut tx,
            cmd.task.tenant_id,
            cmd.task.organization_id,
            state.plan.id,
        )
        .await?;
        finish_task(
            &mut tx,
            &key,
            cmd.task.actor_user_id,
            "fulfillment.review_rejected",
            &result,
            cmd.task.task_id,
        )
        .await?;
        tx.commit().await?;
        Ok(result)
    }

    /// 唯一安全的发货过账入口：预留、库存、订单、应收、销售交付和履约交付原子提交。
    pub async fn post_task(
        &self,
        cmd: FulfillmentTaskCommand,
    ) -> Result<FulfillmentPostingResult, AppError> {
        validate_version(cmd.expected_task_version)?;
        let request_hash = hash_request(&cmd)?;
        let key = storage_key("post", &cmd.idempotency_key)?;
        let mut tx = self.db.begin().await?;
        if let Some(result) = claim(&mut tx, cmd.tenant_id, &key, &request_hash).await? {
            return Ok(result);
        }
        let mut state = self.lock_task_state(&mut tx, &cmd).await?;
        ensure_allocated(&state.plan)?;
        let index = task_index(&state, cmd.task_id)?;
        let task = state.tasks[index].clone();
        let line = task_line(&state, index)?.clone();
        if state
            .delivery_lines
            .iter()
            .any(|line| line.task_id == task.id)
        {
            return Err(AppError::Validation("拣货任务已形成最终交付".into()));
        }
        let actual = task
            .actual_qty
            .ok_or_else(|| AppError::Validation("过账前必须记录实测值".into()))?;
        line.validate_actual(actual)?;
        let (mut order, mut order_lines) =
            lock_order(&mut tx, state.plan.tenant_id, state.plan.sales_order_id).await?;
        validate_order_binding(
            &order,
            state.plan.organization_id,
            state.plan.customer_id,
            state.plan.warehouse_id,
        )?;
        order.ensure_deliverable()?;
        let order_line_index = order_lines
            .iter()
            .position(|order_line| order_line.id == line.sales_order_line_id)
            .ok_or_else(|| AppError::NotFound("销售订单行不存在".into()))?;
        if order_lines[order_line_index].sku_id != line.sku_id {
            return Err(AppError::Validation("计划行与销售订单行 SKU 不一致".into()));
        }
        let remaining = order_lines[order_line_index].ordered_qty.value()
            - order_lines[order_line_index].delivered_qty.value();
        if actual > remaining {
            return Err(AppError::Validation(format!(
                "实测数量 {actual} 超过订单剩余可交付数量 {remaining}"
            )));
        }
        let customer = tx
            .lock_partner_for_update(state.plan.tenant_id, state.plan.customer_id)
            .await?
            .ok_or_else(|| AppError::NotFound("客户不存在".into()))?;
        if customer.status != PartnerStatus::Active {
            return Err(AppError::Validation("客户已冻结，不能过账出库".into()));
        }
        let sku = tx
            .lock_sku_for_update(state.plan.tenant_id, line.sku_id)
            .await?
            .ok_or_else(|| AppError::NotFound("商品不存在".into()))?;
        if sku.reel_tracked != line.reel_id.is_some() {
            return Err(AppError::Validation(
                "计划行与商品盘号管理方式不一致".into(),
            ));
        }
        let ledger_line_no = tx
            .next_sales_issue_line_no(state.plan.tenant_id, order.id)
            .await?;
        let mut reservation = lock_reservation(&mut tx, &line).await?;
        validate_reservation_binding(&reservation, &state.plan, &line)?;
        if reservation.remaining() < actual {
            return Err(AppError::Validation(
                "计划预留数量不足，不能过账实测数量".into(),
            ));
        }
        validate_stock_reservation(&mut tx, &state.plan, &line, &reservation).await?;
        let now = OffsetDateTime::now_utc();
        let now_text = now
            .format(&time::format_description::well_known::Rfc3339)
            .map_err(|e| AppError::Validation(e.to_string()))?;

        // 先核销实际数量，再释放计划差额；任何后续库存/销售写入失败都会一起回滚。
        let expected_reservation_version = reservation.version;
        reservation.consume(actual)?;
        apply_reservation_delta(
            &mut tx,
            &state.plan,
            &line,
            &reservation,
            -actual,
            "fulfillment_reservation_consumed",
            cmd.actor_user_id,
        )
        .await?;
        tx.update_stock_reservation(&reservation, expected_reservation_version)
            .await?;
        let remainder = reservation.remaining();
        if !remainder.is_zero() {
            let expected_reservation_version = reservation.version;
            reservation.release(remainder)?;
            apply_reservation_delta(
                &mut tx,
                &state.plan,
                &line,
                &reservation,
                -remainder,
                "fulfillment_reservation_released",
                cmd.actor_user_id,
            )
            .await?;
            tx.update_stock_reservation(&reservation, expected_reservation_version)
                .await?;
        }

        let (posted, cost_out, movement_kind) = if let Some(reel_id) = line.reel_id {
            let reel = tx
                .lock_reel(state.plan.tenant_id, reel_id)
                .await?
                .ok_or_else(|| AppError::NotFound("计划盘号不存在".into()))?;
            validate_posting_reel(&reel, &state.plan, &line)?;
            if actual > reel.remaining_length.value() {
                return Err(AppError::Validation("盘号剩余长度不足".into()));
            }
            if actual == reel.remaining_length.value() {
                let result = self
                    .inventory
                    .issue_whole_reel_in_transaction(
                        &mut tx,
                        IssueWholeReelCommand {
                            tenant_id: state.plan.tenant_id,
                            organization_id: state.plan.organization_id,
                            reel_id,
                            issue_id: order.id,
                            idempotency_key: key.clone(),
                            actor_user_id: Some(cmd.actor_user_id),
                        },
                        Some(line.sku_id),
                        Some(line.warehouse_id),
                        Some(actual),
                        ledger_line_no,
                    )
                    .await?;
                let cost_out = result.cost_out;
                (result, cost_out, MovementKind::WholeReelIssue)
            } else {
                let result = self
                    .inventory
                    .cut_reel_in_transaction(
                        &mut tx,
                        CutReelCommand {
                            tenant_id: state.plan.tenant_id,
                            organization_id: state.plan.organization_id,
                            reel_id,
                            planned_length_m: actual,
                            actual_length_m: actual,
                            loss_length_m: Decimal::ZERO,
                            tolerance_m: Decimal::ZERO,
                            issue_id: order.id,
                            idempotency_key: key.clone(),
                            actor_user_id: Some(cmd.actor_user_id),
                        },
                        Some(line.sku_id),
                        Some(line.warehouse_id),
                        Some(actual),
                        ledger_line_no,
                    )
                    .await?;
                let cost_out = result.cost_out;
                (result, cost_out, MovementKind::CutIssue)
            }
        } else {
            let _result = self
                .inventory
                .issue_quantity_in_transaction(
                    &mut tx,
                    IssueQuantityCommand {
                        tenant_id: state.plan.tenant_id,
                        organization_id: state.plan.organization_id,
                        warehouse_id: line.warehouse_id,
                        sku_id: line.sku_id,
                        quantity: actual,
                        order_id: order.id,
                        idempotency_key: key.clone(),
                        actor_user_id: Some(cmd.actor_user_id),
                    },
                    Some(line.sku_id),
                    Some(line.warehouse_id),
                    Some(actual),
                    ledger_line_no,
                )
                .await?;
            (
                PostingResult {
                    reel: CableReel {
                        id: new_id(),
                        tenant_id: state.plan.tenant_id,
                        sku_id: line.sku_id,
                        warehouse_id: line.warehouse_id,
                        location_id: None,
                        reel_code: String::new(),
                        lot_code: None,
                        parent_reel_id: None,
                        original_length: Meters::ZERO,
                        remaining_length: Meters::ZERO,
                        reserved_length: Meters::ZERO,
                        remaining_cost_value: Money::ZERO,
                        quality_status: QualityStatus::Released,
                        status: ReelStatus::Empty,
                        version: 1,
                    },
                    delivered_m: actual,
                    loss_m: Decimal::ZERO,
                    cost_out: Decimal::ZERO,
                },
                Decimal::ZERO,
                MovementKind::QuantityIssue,
            )
        };
        if posted.delivered_m != actual {
            return Err(AppError::Storage("库存过账数量与实测数量不一致".into()));
        }

        let delivered_before = order_lines[order_line_index].delivered_qty.value();
        let unit_price = order_lines[order_line_index].unit_price;
        order_lines[order_line_index].delivered_qty =
            Meters::new(delivered_before + actual, "delivered_qty")?;
        let all_delivered = order_lines
            .iter()
            .all(|line| line.delivered_qty.value() >= line.ordered_qty.value());
        let expected_order_version = order.version;
        order.advance_on_deliver(all_delivered)?;
        tx.update_sales_order_line_delivered(
            order.tenant_id,
            line.sales_order_line_id,
            delivered_before + actual,
        )
        .await?;
        tx.update_sales_order_status(&order, expected_order_version)
            .await?;

        let delivered_after = delivered_before + actual;
        let amount = Money::rounded(delivered_after * unit_price.value())
            - Money::rounded(delivered_before * unit_price.value());
        let mut receivable_document_id = None;
        if amount.value() > Decimal::ZERO {
            let receivable = FinanceDocument {
                id: new_id(),
                tenant_id: order.tenant_id,
                organization_id: order.organization_id,
                document_no: format!(
                    "AR-{}-{}-{}",
                    order.document_no.trim_start_matches("SO-"),
                    line.line_no,
                    ledger_line_no
                ),
                direction: FinanceDirection::Receivable,
                partner_id: Some(order.customer_id),
                source_document_type: "sales_order".into(),
                source_document_id: order.id,
                amount,
                settled_amount: Money::ZERO,
                status: FinanceStatus::Open,
                due_date: Some(
                    (now + time::Duration::days(customer.payment_term_days as i64))
                        .date()
                        .to_string(),
                ),
                version: 1,
            };
            tx.insert_finance_document(&receivable).await?;
            receivable_document_id = Some(receivable.id);
        }
        let delivery_id = new_id();
        let delivery_no = tx
            .next_document_number(order.tenant_id, "sales_delivery", "SD")
            .await?;
        let sales_delivery = SalesDelivery {
            id: delivery_id,
            tenant_id: order.tenant_id,
            organization_id: order.organization_id,
            sales_order_id: order.id,
            document_no: delivery_no,
            customer_id: order.customer_id,
            warehouse_id: order.warehouse_id,
            delivered_at: now_text.clone(),
            idempotency_key: key.clone(),
            version: 1,
        };
        let delivered_cost = Money::new(cost_out, "delivered_cost")?;
        let sales_delivery_line = SalesDeliveryLine {
            id: new_id(),
            tenant_id: order.tenant_id,
            delivery_id,
            sales_order_id: order.id,
            sales_order_line_id: line.sales_order_line_id,
            line_no: 1,
            sku_id: line.sku_id,
            warehouse_id: line.warehouse_id,
            reel_id: line.reel_id,
            lot_code: line.lot_code.clone(),
            delivered_qty: Meters::positive(actual, "delivered_qty")?,
            loss_qty: Meters::ZERO,
            unit_cost: Money::rounded(delivered_cost.value() / actual),
            cost_amount: delivered_cost,
            unit_price,
            sales_amount: amount,
            quality_status: if line.reel_id.is_some() {
                posted.reel.quality_status.as_code().into()
            } else {
                QualityStatus::Released.as_code().into()
            },
            source_ledger_line_no: ledger_line_no,
            receivable_document_id,
            returned_qty: Meters::ZERO,
            returned_cost: Money::ZERO,
            returned_credit: Money::ZERO,
        };
        tx.insert_sales_delivery(&sales_delivery, std::slice::from_ref(&sales_delivery_line))
            .await?;

        let expected_task_version = state.tasks[index].version;
        let expected_plan_version = state.plan.version;
        state.tasks[index].post(&state.plan, &line, now_text.clone())?;
        let delivery_line = FulfillmentDeliveryLine {
            id: new_id(),
            tenant_id: state.plan.tenant_id,
            organization_id: state.plan.organization_id,
            plan_id: state.plan.id,
            plan_line_id: line.id,
            task_id: task.id,
            sales_order_id: order.id,
            sales_order_line_id: line.sales_order_line_id,
            line_no: line.line_no,
            sku_id: line.sku_id,
            warehouse_id: line.warehouse_id,
            reel_id: line.reel_id,
            lot_code: line.lot_code.clone(),
            unit_code: line.unit_code.clone(),
            delivered_qty: actual,
            posted_at: now_text.clone(),
            sales_delivery_id: sales_delivery.id,
            sales_delivery_line_id: sales_delivery_line.id,
            version: 1,
        };
        delivery_line.matches(&state.plan, &line, &state.tasks[index])?;
        tx.insert_fulfillment_delivery_line(&delivery_line).await?;
        tx.update_picking_task(&state.tasks[index], expected_task_version)
            .await?;
        state.delivery_lines.push(delivery_line);
        if state
            .tasks
            .iter()
            .all(|task| task.status == PickingTaskStatus::Posted)
            && state.delivery_lines.len() == state.lines.len()
        {
            state
                .plan
                .complete(&state.lines, &state.tasks, &state.delivery_lines, now_text)?;
            tx.update_fulfillment_plan(&state.plan, expected_plan_version)
                .await?;
        }
        let result = FulfillmentPostingResult {
            state: refresh_state(&mut tx, cmd.tenant_id, cmd.organization_id, state.plan.id)
                .await?,
            sales_delivery,
            sales_delivery_line,
            receivable_document_id,
        };
        let detail = serde_json::json!({
            "organization_id": cmd.organization_id,
            "plan_id": result.state.plan.id,
            "task_id": cmd.task_id,
            "delivery_line_id": result.state.delivery_lines.iter().find(|line| line.task_id == cmd.task_id).map(|line| line.id),
            "sales_delivery_id": result.sales_delivery.id,
            "sales_delivery_line_id": result.sales_delivery_line.id,
            "delivered_qty": actual.to_string(),
            "movement_kind": format!("{movement_kind:?}"),
            "receivable_document_id": result.receivable_document_id,
            "plan_status": result.state.plan.status.as_code(),
        });
        finish(
            &mut tx,
            cmd.tenant_id,
            &key,
            cmd.actor_user_id,
            "fulfillment.task_posted",
            "picking_task",
            cmd.task_id,
            &result,
            detail,
            now,
        )
        .await?;
        tx.commit().await?;
        Ok(result)
    }

    async fn validate_pickers(
        &self,
        tenant_id: TenantId,
        assigned_user_ids: &[UserId],
    ) -> Result<(), AppError> {
        let mut checked = HashSet::new();
        for user_id in assigned_user_ids {
            if !checked.insert(*user_id) {
                continue;
            }
            let permissions = self.db.permissions_for_user(tenant_id, *user_id).await?;
            if permissions.is_empty() {
                return Err(AppError::NotFound(format!(
                    "拣货人 {user_id} 不属于当前租户"
                )));
            }
            if !permissions
                .iter()
                .any(|granted| granted == permission::INVENTORY_ISSUE)
            {
                return Err(AppError::Forbidden(format!(
                    "拣货人 {user_id} 缺少出库权限 {}",
                    permission::INVENTORY_ISSUE
                )));
            }
        }
        Ok(())
    }

    pub async fn get_plan(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        plan_id: DocumentId,
    ) -> Result<FulfillmentPlanState, AppError> {
        self.db
            .get_fulfillment_plan(tenant_id, organization_id, plan_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("履约计划 {plan_id}")))
    }

    pub async fn list_plans(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
    ) -> Result<Vec<FulfillmentPlanState>, AppError> {
        self.db
            .list_fulfillment_plans(tenant_id, organization_id)
            .await
    }

    pub async fn get_task(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        task_id: DocumentId,
    ) -> Result<PickingTask, AppError> {
        let (plan_id, _) = self
            .db
            .find_picking_task_location(tenant_id, organization_id, task_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("拣货任务 {task_id}")))?;
        let state = self.get_plan(tenant_id, organization_id, plan_id).await?;
        state
            .tasks
            .into_iter()
            .find(|task| task.id == task_id)
            .ok_or_else(|| AppError::NotFound(format!("拣货任务 {task_id}")))
    }

    pub async fn list_scans(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        task_id: DocumentId,
    ) -> Result<Vec<PickScanEvent>, AppError> {
        self.db
            .find_picking_task_location(tenant_id, organization_id, task_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("拣货任务 {task_id}")))?;
        self.db.list_pick_scan_events(tenant_id, task_id).await
    }

    async fn lock_task_state(
        &self,
        tx: &mut Box<dyn Transaction>,
        cmd: &FulfillmentTaskCommand,
    ) -> Result<FulfillmentPlanState, AppError> {
        let (plan_id, plan_line_id) = tx
            .find_picking_task_location(cmd.tenant_id, cmd.organization_id, cmd.task_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("拣货任务 {}", cmd.task_id)))?;
        let state = lock_state(tx, cmd.tenant_id, cmd.organization_id, plan_id).await?;
        let task = state
            .tasks
            .iter()
            .find(|task| task.id == cmd.task_id)
            .ok_or_else(|| AppError::NotFound(format!("拣货任务 {}", cmd.task_id)))?;
        if task.plan_line_id != plan_line_id {
            return Err(AppError::Storage("拣货任务归属索引与聚合不一致".into()));
        }
        if task.version != cmd.expected_task_version {
            return Err(AppError::Conflict(format!(
                "拣货任务 {} 当前版本 {}，请求版本 {} 已过期",
                task.id, task.version, cmd.expected_task_version
            )));
        }
        Ok(state)
    }
}

// RecordFulfillmentScanCommand 与任务命令共享同一解析入口，但不要求版本或操作人字段。
impl FulfillmentService {
    async fn lock_task_state_for_scan(
        &self,
        tx: &mut Box<dyn Transaction>,
        cmd: &RecordFulfillmentScanCommand,
    ) -> Result<FulfillmentPlanState, AppError> {
        let (plan_id, plan_line_id) = tx
            .find_picking_task_location(cmd.tenant_id, cmd.organization_id, cmd.task_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("拣货任务 {}", cmd.task_id)))?;
        let state = lock_state(tx, cmd.tenant_id, cmd.organization_id, plan_id).await?;
        let task = state
            .tasks
            .iter()
            .find(|task| task.id == cmd.task_id)
            .ok_or_else(|| AppError::NotFound(format!("拣货任务 {}", cmd.task_id)))?;
        if task.plan_line_id != plan_line_id {
            return Err(AppError::Storage("拣货任务归属索引与聚合不一致".into()));
        }
        Ok(state)
    }
}

fn cmd_expected_version(cmd: &CreateFulfillmentPlanCommand) -> Result<i64, AppError> {
    if cmd.lines.is_empty() {
        return Err(AppError::Validation("履约计划至少需要一行".into()));
    }
    Ok(1)
}

fn validate_version(version: i64) -> Result<(), AppError> {
    if version < 1 {
        return Err(AppError::Validation("expected_version 必须大于 0".into()));
    }
    Ok(())
}

fn ensure_plan_version(plan: &FulfillmentPlan, expected: i64) -> Result<(), AppError> {
    if plan.version != expected {
        return Err(AppError::Conflict(format!(
            "履约计划 {} 当前版本 {}，请求版本 {expected} 已过期",
            plan.document_no, plan.version
        )));
    }
    Ok(())
}

fn ensure_allocated(plan: &FulfillmentPlan) -> Result<(), AppError> {
    if plan.status != FulfillmentPlanStatus::Allocated {
        return Err(AppError::Validation(format!(
            "履约计划当前状态 {}，不能执行拣货/复核/过账",
            plan.status.as_code()
        )));
    }
    Ok(())
}

fn task_index(state: &FulfillmentPlanState, task_id: DocumentId) -> Result<usize, AppError> {
    state
        .tasks
        .iter()
        .position(|task| task.id == task_id)
        .ok_or_else(|| AppError::NotFound(format!("拣货任务 {task_id}")))
}

fn ensure_picker(task: &PickingTask, actor_user_id: UserId) -> Result<(), AppError> {
    if task.picked_by.unwrap_or(task.assigned_to) != actor_user_id {
        return Err(AppError::Forbidden("只有当前拣货人可以执行该操作".into()));
    }
    Ok(())
}

fn task_line(
    state: &FulfillmentPlanState,
    task_index: usize,
) -> Result<&FulfillmentPlanLine, AppError> {
    state
        .lines
        .iter()
        .find(|line| line.id == state.tasks[task_index].plan_line_id)
        .ok_or_else(|| AppError::Storage("拣货任务缺少计划行".into()))
}

async fn lock_state(
    tx: &mut Box<dyn Transaction>,
    tenant_id: TenantId,
    organization_id: OrganizationId,
    plan_id: DocumentId,
) -> Result<FulfillmentPlanState, AppError> {
    tx.find_fulfillment_plan_for_update(tenant_id, organization_id, plan_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("履约计划 {plan_id}")))
}

async fn refresh_state(
    tx: &mut Box<dyn Transaction>,
    tenant_id: TenantId,
    organization_id: OrganizationId,
    plan_id: DocumentId,
) -> Result<FulfillmentPlanState, AppError> {
    lock_state(tx, tenant_id, organization_id, plan_id).await
}

async fn lock_order(
    tx: &mut Box<dyn Transaction>,
    tenant_id: TenantId,
    order_id: DocumentId,
) -> Result<(SalesOrder, Vec<SalesOrderLine>), AppError> {
    tx.find_sales_order_for_update(tenant_id, order_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("销售订单 {order_id}")))
}

fn validate_order_binding(
    order: &SalesOrder,
    organization_id: OrganizationId,
    customer_id: PartnerId,
    warehouse_id: WarehouseId,
) -> Result<(), AppError> {
    if order.organization_id != organization_id
        || order.customer_id != customer_id
        || order.warehouse_id != warehouse_id
    {
        return Err(AppError::Validation(
            "履约计划与销售订单组织、客户或仓库不一致".into(),
        ));
    }
    Ok(())
}

fn validate_plan_demand(
    order_lines: &[SalesOrderLine],
    plan_lines: &[FulfillmentPlanLine],
) -> Result<(), AppError> {
    let mut demand = HashMap::<DocumentId, Decimal>::new();
    for line in plan_lines {
        *demand.entry(line.sales_order_line_id).or_default() += line.planned_qty;
    }
    for (line_id, planned) in demand {
        let order_line = order_lines
            .iter()
            .find(|line| line.id == line_id)
            .ok_or_else(|| AppError::Validation("计划行引用不存在的销售订单行".into()))?;
        let remaining = order_line.ordered_qty.value() - order_line.delivered_qty.value();
        if planned > remaining {
            return Err(AppError::Validation(format!(
                "销售订单行 {} 计划数量 {planned} 超过剩余需求 {remaining}",
                order_line.line_no
            )));
        }
    }
    Ok(())
}

async fn lock_reservation(
    tx: &mut Box<dyn Transaction>,
    line: &FulfillmentPlanLine,
) -> Result<StockReservation, AppError> {
    tx.find_stock_reservation_for_update(line.tenant_id, line.reservation_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("预留 {}", line.reservation_id)))
}

fn validate_reservation_binding(
    reservation: &StockReservation,
    plan: &FulfillmentPlan,
    line: &FulfillmentPlanLine,
) -> Result<(), AppError> {
    validate_reservation_identity(reservation, plan, line)?;
    if reservation.status != ReservationStatus::Active {
        return Err(AppError::Validation(format!(
            "预留 {} 当前状态不可调整",
            reservation.id
        )));
    }
    Ok(())
}

fn validate_reservation_identity(
    reservation: &StockReservation,
    plan: &FulfillmentPlan,
    line: &FulfillmentPlanLine,
) -> Result<(), AppError> {
    reservation.validate()?;
    if reservation.tenant_id != plan.tenant_id
        || reservation.organization_id != plan.organization_id
        || reservation.source_document_id != plan.sales_order_id
        || reservation.source_line_id != line.sales_order_line_id
        || reservation.sku_id != line.sku_id
        || reservation.warehouse_id != line.warehouse_id
        || reservation.reel_id != line.reel_id
    {
        return Err(AppError::Validation(format!(
            "预留 {} 与履约计划行归属不一致",
            reservation.id
        )));
    }
    Ok(())
}

fn line_balance_key(
    plan: &FulfillmentPlan,
    line: &FulfillmentPlanLine,
    location_id: Option<crate::domain::location::WarehouseLocationId>,
) -> BalanceKey {
    BalanceKey {
        tenant_id: plan.tenant_id,
        organization_id: plan.organization_id,
        warehouse_id: line.warehouse_id,
        location_id,
        sku_id: line.sku_id,
        reel_id: line.reel_id,
        lot_code: line.lot_code.clone(),
        quality_status: QualityStatus::Released.as_code().into(),
    }
}

fn validate_posting_reel(
    reel: &CableReel,
    plan: &FulfillmentPlan,
    line: &FulfillmentPlanLine,
) -> Result<(), AppError> {
    if reel.tenant_id != plan.tenant_id
        || reel.sku_id != line.sku_id
        || reel.warehouse_id != line.warehouse_id
        || reel.lot_code != line.lot_code
        || reel.quality_status != QualityStatus::Released
        || matches!(
            reel.status,
            ReelStatus::Frozen | ReelStatus::Scrapped | ReelStatus::InTransit
        )
        || reel.remaining_length.is_zero()
    {
        return Err(AppError::Validation(
            "计划盘号仓库、批次、质量状态或剩余长度不可出库".into(),
        ));
    }
    Ok(())
}

async fn validate_stock_reservation(
    tx: &mut Box<dyn Transaction>,
    plan: &FulfillmentPlan,
    line: &FulfillmentPlanLine,
    reservation: &StockReservation,
) -> Result<(), AppError> {
    if let Some(reel_id) = line.reel_id {
        let reel = tx
            .lock_reel(plan.tenant_id, reel_id)
            .await?
            .ok_or_else(|| AppError::NotFound("计划盘号不存在".into()))?;
        validate_posting_reel(&reel, plan, line)?;
        let key = line_balance_key(plan, line, reel.location_id);
        let balance = tx
            .lock_balance(&key)
            .await?
            .ok_or_else(|| AppError::NotFound("计划盘号缺少库存余额".into()))?;
        if balance.on_hand != reel.remaining_length.value()
            || balance.reserved != reel.reserved_length.value()
            || balance.reserved < reservation.reserved_qty
        {
            return Err(AppError::Validation(
                "盘号库存余额与实物或预留不一致".into(),
            ));
        }
        balance.check()?;
    } else {
        if line.lot_code.is_some() {
            return Err(AppError::Validation("非盘号库存预留不能绑定批次".into()));
        }
        let key = line_balance_key(plan, line, None);
        let balance = tx
            .lock_balance(&key)
            .await?
            .unwrap_or_else(|| InventoryBalance::empty(key));
        if balance.reserved < reservation.reserved_qty {
            return Err(AppError::Validation("非盘号库存预留桶不足".into()));
        }
        balance.check()?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn apply_reservation_delta(
    tx: &mut Box<dyn Transaction>,
    plan: &FulfillmentPlan,
    line: &FulfillmentPlanLine,
    reservation: &StockReservation,
    delta: Decimal,
    event_type: &str,
    actor_user_id: UserId,
) -> Result<(), AppError> {
    if delta.is_zero() {
        return Ok(());
    }
    validate_reservation_identity(reservation, plan, line)?;
    let valid_status = if event_type == "fulfillment_reservation_consumed" {
        reservation.status == ReservationStatus::Fulfilled
    } else {
        reservation.status == ReservationStatus::Active
            || reservation.status == ReservationStatus::Released
    };
    if !valid_status {
        return Err(AppError::Validation(format!(
            "预留 {} 当前状态不能执行 {}",
            reservation.id, event_type
        )));
    }
    let now = OffsetDateTime::now_utc();
    if let Some(reel_id) = line.reel_id {
        let mut reel = tx
            .lock_reel(plan.tenant_id, reel_id)
            .await?
            .ok_or_else(|| AppError::NotFound("计划盘号不存在".into()))?;
        validate_posting_reel(&reel, plan, line)?;
        let quantity = Meters::positive(delta.abs(), "reservation_delta")?;
        if delta > Decimal::ZERO {
            reel.reserve(quantity)?;
        } else {
            reel.release(quantity)?;
        }
        let key = line_balance_key(plan, line, reel.location_id);
        let mut balance = tx
            .lock_balance(&key)
            .await?
            .ok_or_else(|| AppError::NotFound("计划盘号缺少库存余额".into()))?;
        if balance.on_hand != reel.remaining_length.value() {
            return Err(AppError::Validation("盘号库存余额与实物不一致".into()));
        }
        balance.reserved = reel.reserved_length.value();
        balance.check()?;
        let old_version = reel.version;
        reel.version += 1;
        tx.update_reel(&reel, old_version).await?;
        tx.save_balance(&balance).await?;
        tx.append_reel_event(&ReelEvent {
            id: new_id(),
            tenant_id: reel.tenant_id,
            reel_id: reel.id,
            event_type: event_type.into(),
            source_document_type: "sales_order".into(),
            source_document_id: plan.sales_order_id,
            length_delta_m: Decimal::ZERO,
            loss_length_m: Decimal::ZERO,
            reservation_id: Some(reservation.id),
            reservation_delta_m: delta.normalize(),
            blocked_delta_m: Decimal::ZERO,
            from_warehouse_id: None,
            to_warehouse_id: None,
            from_location_id: None,
            to_location_id: None,
            reason: None,
            actor_user_id: Some(actor_user_id),
            occurred_at: now,
        })
        .await?;
    } else {
        let key = line_balance_key(plan, line, None);
        let mut balance = tx
            .lock_balance(&key)
            .await?
            .unwrap_or_else(|| InventoryBalance::empty(key));
        if delta > Decimal::ZERO {
            if delta > balance.available() {
                return Err(AppError::Validation(
                    "非盘号可用库存不足，不能增加计划预留".into(),
                ));
            }
            balance.reserved += delta;
        } else {
            if -delta > balance.reserved {
                return Err(AppError::Validation("非盘号库存预留桶不足".into()));
            }
            balance.reserved -= -delta;
        }
        balance.check()?;
        tx.save_balance(&balance).await?;
    }
    Ok(())
}

/// 领域对象把复核失效写在任务的最新快照上；同步回聚合后才能由仓储按状态 CAS 持久化。
fn sync_review_snapshots(state: &mut FulfillmentPlanState) {
    for task in &state.tasks {
        let Some(current) = task.review_snapshot.as_ref() else {
            continue;
        };
        if let Some(snapshot) = state
            .review_snapshots
            .iter_mut()
            .find(|snapshot| snapshot.id == current.id)
        {
            *snapshot = current.clone();
        } else {
            state.review_snapshots.push(current.clone());
        }
    }
}

async fn persist_review_changes(
    tx: &mut Box<dyn Transaction>,
    old_tasks: &[PickingTask],
    new_tasks: &[PickingTask],
    old_snapshots: &[ReviewSnapshot],
    new_snapshots: &[ReviewSnapshot],
) -> Result<(), AppError> {
    for old in old_snapshots {
        let new = new_snapshots
            .iter()
            .find(|snapshot| snapshot.id == old.id)
            .ok_or_else(|| AppError::Storage("复核快照历史被删除".into()))?;
        if new.status != old.status {
            tx.transition_review_snapshot(new, old.status).await?;
        }
    }
    for old in old_tasks {
        let new = new_tasks
            .iter()
            .find(|task| task.id == old.id)
            .ok_or_else(|| AppError::Storage("拣货任务被删除".into()))?;
        if new != old {
            tx.update_picking_task(new, old.version).await?;
        }
    }
    Ok(())
}

async fn refresh_order_allocation(
    tx: &mut Box<dyn Transaction>,
    order: &mut SalesOrder,
    order_lines: &[SalesOrderLine],
) -> Result<(), AppError> {
    let reservations = tx
        .list_stock_reservations_in_transaction(order.tenant_id, Some(order.id))
        .await?;
    let mut active = Decimal::ZERO;
    for reservation in reservations
        .iter()
        .filter(|reservation| reservation.status == ReservationStatus::Active)
    {
        let line = order_lines
            .iter()
            .find(|line| line.id == reservation.source_line_id)
            .ok_or_else(|| AppError::Validation("订单预留引用不存在的订单行".into()))?;
        if reservation.tenant_id != order.tenant_id
            || reservation.organization_id != order.organization_id
            || reservation.source_document_id != order.id
            || reservation.sku_id != line.sku_id
            || reservation.warehouse_id != order.warehouse_id
        {
            return Err(AppError::Validation("订单预留归属不一致".into()));
        }
        active += reservation.remaining();
    }
    let remaining: Decimal = order_lines
        .iter()
        .map(|line| line.ordered_qty.value() - line.delivered_qty.value())
        .sum();
    let delivered: Decimal = order_lines
        .iter()
        .map(|line| line.delivered_qty.value())
        .sum();
    let expected_version = order.version;
    order.advance_after_reservation_change(remaining, active, delivered)?;
    tx.update_sales_order_status(order, expected_version).await
}

async fn claim<T: serde::de::DeserializeOwned>(
    tx: &mut Box<dyn Transaction>,
    tenant_id: TenantId,
    key: &str,
    request_hash: &str,
) -> Result<Option<T>, AppError> {
    match tx.claim_idempotency(tenant_id, key, request_hash).await? {
        IdempotencyClaim::New => Ok(None),
        IdempotencyClaim::Replay(json) => serde_json::from_str(&json)
            .map(Some)
            .map_err(|e| AppError::Storage(format!("幂等结果无法解析：{e}"))),
    }
}

#[allow(clippy::too_many_arguments)]
async fn finish<T: Serialize>(
    tx: &mut Box<dyn Transaction>,
    tenant_id: TenantId,
    key: &str,
    actor: UserId,
    action: &str,
    target_type: &str,
    target_id: DocumentId,
    result: &T,
    detail: serde_json::Value,
    now: OffsetDateTime,
) -> Result<(), AppError> {
    tx.append_audit(&AuditEvent {
        id: new_id(),
        tenant_id,
        actor_user_id: Some(actor),
        action: action.into(),
        target_type: target_type.into(),
        target_id,
        detail: detail.clone(),
        occurred_at: now,
    })
    .await?;
    tx.append_outbox(&OutboxEvent {
        id: new_id(),
        tenant_id,
        event_type: action.into(),
        payload: detail,
        created_at: now,
    })
    .await?;
    let response = serde_json::to_string(result).map_err(|e| AppError::Storage(e.to_string()))?;
    tx.save_idempotency_response(tenant_id, key, &response)
        .await
}

async fn finish_task(
    tx: &mut Box<dyn Transaction>,
    key: &str,
    actor: UserId,
    action: &str,
    state: &FulfillmentPlanState,
    task_id: DocumentId,
) -> Result<(), AppError> {
    finish(
        tx,
        state.plan.tenant_id,
        key,
        actor,
        action,
        "picking_task",
        task_id,
        state,
        serde_json::json!({
            "organization_id": state.plan.organization_id,
            "plan_id": state.plan.id,
            "task_id": task_id,
        }),
        OffsetDateTime::now_utc(),
    )
    .await
}

fn storage_key(action: &str, key: &str) -> Result<String, AppError> {
    let key = require_text(key.to_string(), "idempotency_key")?;
    let digest = Sha256::digest(format!("{action}\0{key}").as_bytes());
    Ok(format!("fulfillment-{action}-{}", hex::encode(digest)))
}

fn hash_request<T: Serialize>(command: &T) -> Result<String, AppError> {
    let bytes = serde_json::to_vec(command).map_err(|e| AppError::Validation(e.to_string()))?;
    Ok(hex::encode(Sha256::digest(bytes)))
}

fn now_text() -> Result<String, AppError> {
    OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .map_err(|e| AppError::Validation(e.to_string()))
}

fn require_text(value: String, field: &str) -> Result<String, AppError> {
    let value = value.trim().to_string();
    if value.is_empty() {
        return Err(AppError::Validation(format!("{field}不能为空")));
    }
    Ok(value)
}

fn clean_optional(value: Option<String>, field: &str) -> Result<Option<String>, AppError> {
    value
        .map(|value| {
            let value = value.trim().to_string();
            if value.is_empty() {
                Err(AppError::Validation(format!("{field}不能为空字符串")))
            } else {
                Ok(value)
            }
        })
        .transpose()
}
