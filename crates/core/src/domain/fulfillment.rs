//! 销售出库履约领域；库存副作用和持久化约束由服务与存储层负责。

use crate::domain::ids::{
    new_id, DocumentId, OrganizationId, PartnerId, ReelId, SkuId, TenantId, UserId, WarehouseId,
};
use crate::domain::quantity::SCALE;
use crate::domain::DomainError;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// 分配计划状态。只有草稿可以分配；完成后不能取消。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FulfillmentPlanStatus {
    Draft,
    Allocated,
    Completed,
    Cancelled,
}

impl FulfillmentPlanStatus {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Allocated => "allocated",
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "draft" => Some(Self::Draft),
            "allocated" => Some(Self::Allocated),
            "completed" => Some(Self::Completed),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }
}

/// 一张销售订单的库存分配计划。计划行、任务和交付行作为持久化明细独立存储。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FulfillmentPlan {
    pub id: DocumentId,
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub sales_order_id: DocumentId,
    pub customer_id: PartnerId,
    pub warehouse_id: WarehouseId,
    pub document_no: String,
    pub status: FulfillmentPlanStatus,
    /// 分配规则与算法版本必须留痕，便于复现和审计。
    pub allocation_rule: String,
    pub algorithm_version: String,
    pub created_by: UserId,
    pub created_at: String,
    pub updated_at: String,
    pub allocated_at: Option<String>,
    pub completed_at: Option<String>,
    pub cancelled_at: Option<String>,
    pub cancellation_reason: Option<String>,
    pub version: i64,
}

impl FulfillmentPlan {
    #[allow(clippy::too_many_arguments)]
    pub fn draft(
        tenant_id: TenantId,
        organization_id: OrganizationId,
        sales_order_id: DocumentId,
        customer_id: PartnerId,
        warehouse_id: WarehouseId,
        document_no: String,
        allocation_rule: String,
        algorithm_version: String,
        created_by: UserId,
        created_at: String,
    ) -> Result<Self, DomainError> {
        let mut plan = Self {
            id: new_id(),
            tenant_id,
            organization_id,
            sales_order_id,
            customer_id,
            warehouse_id,
            document_no: require_text(document_no, "document_no")?,
            status: FulfillmentPlanStatus::Draft,
            allocation_rule: require_text(allocation_rule, "allocation_rule")?,
            algorithm_version: require_text(algorithm_version, "algorithm_version")?,
            created_by,
            created_at: require_text(created_at, "created_at")?,
            updated_at: String::new(),
            allocated_at: None,
            completed_at: None,
            cancelled_at: None,
            cancellation_reason: None,
            version: 1,
        };
        plan.updated_at = plan.created_at.clone();
        plan.validate()?;
        Ok(plan)
    }

    pub fn validate(&self) -> Result<(), DomainError> {
        require_version(self.version, "plan.version")?;
        if self.document_no.trim().is_empty()
            || self.allocation_rule.trim().is_empty()
            || self.algorithm_version.trim().is_empty()
            || self.created_at.trim().is_empty()
            || self.updated_at.trim().is_empty()
        {
            return Err(DomainError::BalanceInvariant(
                "分配计划缺少单号、分配规则、算法版本或时间".into(),
            ));
        }
        match self.status {
            FulfillmentPlanStatus::Allocated if self.allocated_at.is_none() => {
                return Err(DomainError::BalanceInvariant(
                    "已分配计划必须记录分配时间".into(),
                ));
            }
            FulfillmentPlanStatus::Completed
                if self.allocated_at.is_none() || self.completed_at.is_none() =>
            {
                return Err(DomainError::BalanceInvariant(
                    "已完成计划必须记录分配和完成时间".into(),
                ));
            }
            FulfillmentPlanStatus::Cancelled
                if self.cancelled_at.is_none() || self.cancellation_reason.is_none() =>
            {
                return Err(DomainError::BalanceInvariant(
                    "已取消计划必须记录取消时间和原因".into(),
                ));
            }
            _ => {}
        }
        Ok(())
    }

    /// 分配时锁定计划行集合：行号、行 ID 和 reservation_id 均不能重复。
    pub fn allocate(
        &mut self,
        lines: &[FulfillmentPlanLine],
        allocated_at: String,
    ) -> Result<(), DomainError> {
        self.require_status(FulfillmentPlanStatus::Draft, "分配")?;
        self.validate_lines(lines)?;
        let allocated_at = require_text(allocated_at, "allocated_at")?;
        self.status = FulfillmentPlanStatus::Allocated;
        self.allocated_at = Some(allocated_at.clone());
        self.updated_at = allocated_at;
        self.version += 1;
        self.validate()
    }

    /// 在任务终态前修订计划数量/公差。修订会使相关待复核或已复核快照失效。
    pub fn revise_line(
        &mut self,
        line: &mut FulfillmentPlanLine,
        planned_qty: Decimal,
        tolerance: Decimal,
        tasks: &mut [PickingTask],
        updated_at: String,
    ) -> Result<(), DomainError> {
        self.require_status(FulfillmentPlanStatus::Allocated, "修订计划行")?;
        if line.plan_id != self.id {
            return Err(DomainError::BalanceInvariant(
                "计划行不属于当前分配计划".into(),
            ));
        }
        for task in tasks.iter().filter(|task| task.plan_line_id == line.id) {
            if matches!(
                task.status,
                PickingTaskStatus::Picking
                    | PickingTaskStatus::Approved
                    | PickingTaskStatus::Posted
            ) {
                return Err(DomainError::BalanceInvariant(format!(
                    "拣货任务 {} 当前状态为 {}，不能修订计划行",
                    task.id,
                    task.status.as_code()
                )));
            }
            task.validate_binding(self, line)?;
        }
        validate_quantity(planned_qty, true, "planned_qty")?;
        validate_quantity(tolerance, false, "tolerance")?;
        let updated_at = require_text(updated_at, "updated_at")?;
        line.planned_qty = planned_qty;
        line.tolerance = tolerance;
        line.version += 1;
        line.validate()?;
        self.updated_at = updated_at.clone();
        self.version += 1;
        for task in tasks.iter_mut().filter(|task| task.plan_line_id == line.id) {
            task.invalidate_review("分配计划已修订", updated_at.clone());
        }
        self.validate()
    }

    /// 取消只改变计划状态。服务必须在同一事务释放本计划建立的预留。
    pub fn cancel(
        &mut self,
        tasks: &[PickingTask],
        reason: String,
        cancelled_at: String,
    ) -> Result<(), DomainError> {
        self.require_status(FulfillmentPlanStatus::Allocated, "取消")?;
        if tasks
            .iter()
            .any(|task| task.plan_id == self.id && task.status == PickingTaskStatus::Posted)
        {
            return Err(DomainError::BalanceInvariant(
                "已有拣货任务过账，不能取消分配计划".into(),
            ));
        }
        let cancellation_reason = require_text(reason, "cancellation_reason")?;
        let cancelled_at = require_text(cancelled_at, "cancelled_at")?;
        self.status = FulfillmentPlanStatus::Cancelled;
        self.cancelled_at = Some(cancelled_at.clone());
        self.cancellation_reason = Some(cancellation_reason);
        self.updated_at = cancelled_at;
        self.version += 1;
        self.validate()
    }

    /// 全部计划行必须各有一个已过账任务和一个最终交付行。
    pub fn complete(
        &mut self,
        lines: &[FulfillmentPlanLine],
        tasks: &[PickingTask],
        delivery_lines: &[FulfillmentDeliveryLine],
        completed_at: String,
    ) -> Result<(), DomainError> {
        self.require_status(FulfillmentPlanStatus::Allocated, "完成")?;
        self.validate_lines(lines)?;
        self.validate_tasks(lines, tasks)?;
        self.validate_delivery_lines(lines, tasks, delivery_lines)?;
        if tasks.len() != lines.len() || delivery_lines.len() != lines.len() {
            return Err(DomainError::BalanceInvariant(
                "计划完成要求每个计划行恰好一个拣货任务和一个交付行".into(),
            ));
        }
        if tasks
            .iter()
            .any(|task| task.status != PickingTaskStatus::Posted)
        {
            return Err(DomainError::BalanceInvariant(
                "存在尚未过账的拣货任务，不能完成分配计划".into(),
            ));
        }
        let completed_at = require_text(completed_at, "completed_at")?;
        self.status = FulfillmentPlanStatus::Completed;
        self.completed_at = Some(completed_at.clone());
        self.updated_at = completed_at;
        self.version += 1;
        self.validate()
    }

    pub fn validate_lines(&self, lines: &[FulfillmentPlanLine]) -> Result<(), DomainError> {
        if lines.is_empty() {
            return Err(DomainError::BalanceInvariant(
                "分配计划至少需要一个计划行".into(),
            ));
        }
        let mut ids = HashSet::new();
        let mut line_numbers = HashSet::new();
        let mut reservations = HashSet::new();
        for line in lines {
            line.validate()?;
            if line.tenant_id != self.tenant_id
                || line.organization_id != self.organization_id
                || line.plan_id != self.id
                || line.warehouse_id != self.warehouse_id
            {
                return Err(DomainError::BalanceInvariant(format!(
                    "计划行 {} 的租户、组织、计划或仓库不匹配",
                    line.id
                )));
            }
            if !ids.insert(line.id)
                || !line_numbers.insert(line.line_no)
                || !reservations.insert(line.reservation_id)
            {
                return Err(DomainError::BalanceInvariant(
                    "计划行 ID、行号或 reservation_id 重复".into(),
                ));
            }
        }
        Ok(())
    }

    pub fn validate_tasks(
        &self,
        lines: &[FulfillmentPlanLine],
        tasks: &[PickingTask],
    ) -> Result<(), DomainError> {
        self.validate_lines(lines)?;
        let mut task_ids = HashSet::new();
        let mut task_lines = HashSet::new();
        for task in tasks {
            if !task_ids.insert(task.id) || !task_lines.insert(task.plan_line_id) {
                return Err(DomainError::BalanceInvariant(
                    "拣货任务 ID 或计划行归属重复".into(),
                ));
            }
            let line = find_line(lines, task.plan_line_id)?;
            task.validate_binding(self, line)?;
        }
        Ok(())
    }

    pub fn validate_delivery_lines(
        &self,
        lines: &[FulfillmentPlanLine],
        tasks: &[PickingTask],
        delivery_lines: &[FulfillmentDeliveryLine],
    ) -> Result<(), DomainError> {
        self.validate_tasks(lines, tasks)?;
        let mut ids = HashSet::new();
        let mut plan_lines = HashSet::new();
        for delivery in delivery_lines {
            delivery.validate()?;
            let line = find_line(lines, delivery.plan_line_id)?;
            let task = tasks
                .iter()
                .find(|task| task.id == delivery.task_id)
                .ok_or_else(|| {
                    DomainError::BalanceInvariant(format!(
                        "交付行 {} 引用了不存在的拣货任务",
                        delivery.id
                    ))
                })?;
            delivery.matches(self, line, task)?;
            if !ids.insert(delivery.id) || !plan_lines.insert(delivery.plan_line_id) {
                return Err(DomainError::BalanceInvariant(
                    "最终交付行 ID 或 plan_line_id 重复".into(),
                ));
            }
        }
        Ok(())
    }

    fn require_status(
        &self,
        expected: FulfillmentPlanStatus,
        action: &str,
    ) -> Result<(), DomainError> {
        if self.status != expected {
            return Err(DomainError::BalanceInvariant(format!(
                "分配计划 {} 当前状态为 {}，不能{}",
                self.document_no,
                self.status.as_code(),
                action
            )));
        }
        Ok(())
    }
}

/// 一行订单需求到一笔库存预留的绑定。reservation_id 非空且在同一计划内唯一。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FulfillmentPlanLine {
    pub id: DocumentId,
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub plan_id: DocumentId,
    pub line_no: i32,
    pub sales_order_line_id: DocumentId,
    pub reservation_id: DocumentId,
    pub sku_id: SkuId,
    pub warehouse_id: WarehouseId,
    pub reel_id: Option<ReelId>,
    pub lot_code: Option<String>,
    pub location_code: Option<String>,
    pub sku_code_snapshot: String,
    pub unit_code: String,
    pub planned_qty: Decimal,
    /// 允许的实际值与计划值绝对偏差。
    pub tolerance: Decimal,
    pub version: i64,
}

impl FulfillmentPlanLine {
    pub fn validate(&self) -> Result<(), DomainError> {
        require_version(self.version, "plan_line.version")?;
        if self.line_no <= 0 {
            return Err(DomainError::NotPositive { field: "line_no" });
        }
        validate_quantity(self.planned_qty, true, "planned_qty")?;
        validate_quantity(self.tolerance, false, "tolerance")?;
        if self.sku_code_snapshot.trim().is_empty() || self.unit_code.trim().is_empty() {
            return Err(DomainError::BalanceInvariant(
                "计划行缺少 SKU 或单位快照".into(),
            ));
        }
        Ok(())
    }

    pub fn validate_actual(&self, actual_qty: Decimal) -> Result<(), DomainError> {
        validate_quantity(actual_qty, true, "actual_qty")?;
        let deviation = (actual_qty - self.planned_qty).abs();
        if deviation > self.tolerance {
            return Err(DomainError::ToleranceExceeded {
                deviation: deviation.to_string(),
                tolerance: self.tolerance.to_string(),
            });
        }
        Ok(())
    }
}

/// 拣货任务状态。posted 是终态；驳回使任务回到 picked 以便修正并重新复核。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PickingTaskStatus {
    Pending,
    Picking,
    Picked,
    ReviewPending,
    Approved,
    Posted,
}

impl PickingTaskStatus {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Picking => "picking",
            Self::Picked => "picked",
            Self::ReviewPending => "review_pending",
            Self::Approved => "approved",
            Self::Posted => "posted",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "pending" => Some(Self::Pending),
            "picking" => Some(Self::Picking),
            "picked" => Some(Self::Picked),
            "review_pending" => Some(Self::ReviewPending),
            "approved" => Some(Self::Approved),
            "posted" => Some(Self::Posted),
            _ => None,
        }
    }
}

/// 一张计划行对应一个拣货任务；任务只归属一个计划和一个计划行。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PickingTask {
    pub id: DocumentId,
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub plan_id: DocumentId,
    pub plan_line_id: DocumentId,
    pub status: PickingTaskStatus,
    pub assigned_to: UserId,
    pub picked_by: Option<UserId>,
    pub actual_qty: Option<Decimal>,
    pub carrier: Option<String>,
    pub tracking_no: Option<String>,
    pub review_snapshot: Option<ReviewSnapshot>,
    pub reviewed_by: Option<UserId>,
    pub reviewed_at: Option<String>,
    pub review_rejection_reason: Option<String>,
    pub created_at: String,
    pub started_at: Option<String>,
    pub picked_at: Option<String>,
    pub posted_at: Option<String>,
    pub version: i64,
}

impl PickingTask {
    pub fn new(
        plan: &FulfillmentPlan,
        line: &FulfillmentPlanLine,
        assigned_to: UserId,
        created_at: String,
    ) -> Result<Self, DomainError> {
        if plan.status != FulfillmentPlanStatus::Allocated {
            return Err(DomainError::BalanceInvariant(
                "只有已分配计划可以创建拣货任务".into(),
            ));
        }
        let task = Self {
            id: new_id(),
            tenant_id: plan.tenant_id,
            organization_id: plan.organization_id,
            plan_id: plan.id,
            plan_line_id: line.id,
            status: PickingTaskStatus::Pending,
            assigned_to,
            picked_by: None,
            actual_qty: None,
            carrier: None,
            tracking_no: None,
            review_snapshot: None,
            reviewed_by: None,
            reviewed_at: None,
            review_rejection_reason: None,
            created_at: require_text(created_at, "created_at")?,
            started_at: None,
            picked_at: None,
            posted_at: None,
            version: 1,
        };
        task.validate_binding(plan, line)?;
        Ok(task)
    }

    pub fn start(&mut self, picked_by: UserId, started_at: String) -> Result<(), DomainError> {
        self.require_status(PickingTaskStatus::Pending, "开始拣货")?;
        let started_at = require_text(started_at, "started_at")?;
        self.picked_by = Some(picked_by);
        self.started_at = Some(started_at);
        self.status = PickingTaskStatus::Picking;
        self.version += 1;
        Ok(())
    }

    pub fn set_logistics(
        &mut self,
        carrier: Option<String>,
        tracking_no: Option<String>,
        updated_at: String,
    ) -> Result<(), DomainError> {
        if !matches!(
            self.status,
            PickingTaskStatus::Picking | PickingTaskStatus::Picked
        ) {
            return Err(DomainError::BalanceInvariant(
                "仅拣货中或已拣货任务可以修改物流信息".into(),
            ));
        }
        let carrier = optional_text(carrier, "carrier")?;
        let tracking_no = optional_text(tracking_no, "tracking_no")?;
        let updated_at = require_text(updated_at, "updated_at")?;
        self.carrier = carrier;
        self.tracking_no = tracking_no;
        if self.status == PickingTaskStatus::Picked {
            self.invalidate_review("物流信息已修改", updated_at);
        }
        self.version += 1;
        Ok(())
    }

    /// 完成拣货要求最新一次扫码正确，并校验实测值公差和扫码数量。
    pub fn complete_pick(
        &mut self,
        line: &FulfillmentPlanLine,
        scans: &[PickScanEvent],
        actual_qty: Decimal,
        picked_at: String,
    ) -> Result<(), DomainError> {
        self.require_status(PickingTaskStatus::Picking, "完成拣货")?;
        self.validate_pick(line, scans, actual_qty)?;
        let picked_at = require_text(picked_at, "picked_at")?;
        self.actual_qty = Some(actual_qty);
        self.picked_at = Some(picked_at);
        self.status = PickingTaskStatus::Picked;
        self.version += 1;
        Ok(())
    }

    /// 驳回后只修正实际值，状态仍为 picked；修正立即使旧复核快照失效。
    pub fn correct_actual(
        &mut self,
        line: &FulfillmentPlanLine,
        scans: &[PickScanEvent],
        actual_qty: Decimal,
        corrected_at: String,
    ) -> Result<(), DomainError> {
        self.require_status(PickingTaskStatus::Picked, "修正实测值")?;
        self.validate_pick(line, scans, actual_qty)?;
        let corrected_at = require_text(corrected_at, "corrected_at")?;
        self.actual_qty = Some(actual_qty);
        self.picked_at = Some(corrected_at.clone());
        self.reviewed_by = None;
        self.reviewed_at = None;
        self.review_rejection_reason = None;
        self.invalidate_review("实测值已修正", corrected_at);
        self.version += 1;
        Ok(())
    }

    pub fn submit_review(
        &mut self,
        plan: &FulfillmentPlan,
        line: &FulfillmentPlanLine,
        submitted_at: String,
    ) -> Result<(), DomainError> {
        self.require_status(PickingTaskStatus::Picked, "提交复核")?;
        self.validate_binding(plan, line)?;
        if plan.status != FulfillmentPlanStatus::Allocated {
            return Err(DomainError::BalanceInvariant(
                "分配计划当前状态不能提交出库复核".into(),
            ));
        }
        let submitted_at = require_text(submitted_at, "submitted_at")?;
        let next_version = self.version + 1;
        let revision = self
            .review_snapshot
            .as_ref()
            .map_or(1, |snapshot| snapshot.revision + 1);
        let snapshot = ReviewSnapshot::capture(
            plan,
            self,
            line,
            revision,
            next_version,
            submitted_at.clone(),
        )?;
        self.status = PickingTaskStatus::ReviewPending;
        self.version = next_version;
        self.review_snapshot = Some(snapshot);
        self.reviewed_by = None;
        self.reviewed_at = None;
        self.review_rejection_reason = None;
        Ok(())
    }

    pub fn approve_review(
        &mut self,
        plan: &FulfillmentPlan,
        line: &FulfillmentPlanLine,
        reviewed_by: UserId,
        reviewed_at: String,
    ) -> Result<(), DomainError> {
        self.require_status(PickingTaskStatus::ReviewPending, "批准复核")?;
        self.ensure_separate_reviewer(reviewed_by)?;
        self.validate_binding(plan, line)?;
        let reviewed_at = require_text(reviewed_at, "reviewed_at")?;
        let snapshot = self
            .review_snapshot
            .as_ref()
            .ok_or_else(|| DomainError::BalanceInvariant("拣货任务缺少出库复核快照".into()))?;
        if !snapshot.is_valid(plan, self, line) {
            return Err(DomainError::BalanceInvariant(
                "出库复核快照已失效，必须驳回后重新提交".into(),
            ));
        }
        self.review_snapshot
            .as_mut()
            .expect("validated review snapshot")
            .mark_approved(reviewed_by, reviewed_at.clone())?;
        self.reviewed_by = Some(reviewed_by);
        self.reviewed_at = Some(reviewed_at);
        self.status = PickingTaskStatus::Approved;
        self.version += 1;
        Ok(())
    }

    pub fn reject_review(
        &mut self,
        plan: &FulfillmentPlan,
        line: &FulfillmentPlanLine,
        reviewed_by: UserId,
        reason: String,
        reviewed_at: String,
    ) -> Result<(), DomainError> {
        self.require_status(PickingTaskStatus::ReviewPending, "驳回复核")?;
        self.ensure_separate_reviewer(reviewed_by)?;
        self.validate_binding(plan, line)?;
        let reason = require_text(reason, "review_rejection_reason")?;
        let reviewed_at = require_text(reviewed_at, "reviewed_at")?;
        let snapshot_status = self
            .review_snapshot
            .as_ref()
            .ok_or_else(|| DomainError::BalanceInvariant("拣货任务缺少出库复核快照".into()))?
            .status;
        if snapshot_status == ReviewSnapshotStatus::Pending {
            self.review_snapshot
                .as_mut()
                .expect("validated review snapshot")
                .mark_rejected(reviewed_by, reviewed_at.clone())?;
        } else if snapshot_status != ReviewSnapshotStatus::Invalidated {
            return Err(DomainError::BalanceInvariant("当前复核快照不能驳回".into()));
        }
        self.reviewed_by = Some(reviewed_by);
        self.reviewed_at = Some(reviewed_at);
        self.review_rejection_reason = Some(reason);
        self.status = PickingTaskStatus::Picked;
        self.version += 1;
        Ok(())
    }

    pub fn post(
        &mut self,
        plan: &FulfillmentPlan,
        line: &FulfillmentPlanLine,
        posted_at: String,
    ) -> Result<(), DomainError> {
        self.require_status(PickingTaskStatus::Approved, "过账")?;
        self.validate_binding(plan, line)?;
        if plan.status != FulfillmentPlanStatus::Allocated {
            return Err(DomainError::BalanceInvariant(
                "分配计划当前状态不能过账拣货任务".into(),
            ));
        }
        let snapshot = self
            .review_snapshot
            .as_ref()
            .ok_or_else(|| DomainError::BalanceInvariant("拣货任务缺少出库复核快照".into()))?;
        if !snapshot.is_valid_for_posting(plan, self, line) {
            return Err(DomainError::BalanceInvariant(
                "出库复核快照已失效，不能过账".into(),
            ));
        }
        let posted_at = require_text(posted_at, "posted_at")?;
        self.status = PickingTaskStatus::Posted;
        self.posted_at = Some(posted_at);
        self.version += 1;
        Ok(())
    }

    /// 计划或实测值变化后由聚合/服务显式调用，保留快照历史但不能再批准/过账。
    pub fn invalidate_review(&mut self, reason: &str, invalidated_at: String) {
        if let Some(snapshot) = self.review_snapshot.as_mut() {
            if matches!(
                snapshot.status,
                ReviewSnapshotStatus::Pending | ReviewSnapshotStatus::Approved
            ) {
                let _ = snapshot.mark_invalidated(reason, invalidated_at);
            }
        }
    }

    pub fn validate_binding(
        &self,
        plan: &FulfillmentPlan,
        line: &FulfillmentPlanLine,
    ) -> Result<(), DomainError> {
        line.validate()?;
        if self.tenant_id != plan.tenant_id
            || self.tenant_id != line.tenant_id
            || self.organization_id != plan.organization_id
            || self.organization_id != line.organization_id
            || self.plan_id != plan.id
            || self.plan_line_id != line.id
        {
            return Err(DomainError::BalanceInvariant(format!(
                "拣货任务 {} 的租户、组织、计划或计划行归属不匹配",
                self.id
            )));
        }
        require_version(self.version, "task.version")?;
        if self.created_at.trim().is_empty() {
            return Err(DomainError::BalanceInvariant("拣货任务缺少创建时间".into()));
        }
        if let Some(actual) = self.actual_qty {
            validate_quantity(actual, true, "actual_qty")?;
        }
        Ok(())
    }

    fn validate_pick(
        &self,
        line: &FulfillmentPlanLine,
        scans: &[PickScanEvent],
        actual_qty: Decimal,
    ) -> Result<(), DomainError> {
        line.validate_actual(actual_qty)?;
        if scans.is_empty() {
            return Err(DomainError::BalanceInvariant(
                "完成拣货前至少需要一次有效扫码".into(),
            ));
        }
        let mut latest = None;
        for scan in scans {
            if scan.tenant_id != self.tenant_id || scan.task_id != self.id {
                return Err(DomainError::BalanceInvariant(
                    "扫码事件不属于当前拣货任务".into(),
                ));
            }
            latest = Some(scan);
        }
        let latest = latest.expect("non-empty scan list");
        if latest.result != ScanResult::Matched {
            return Err(DomainError::BalanceInvariant(format!(
                "最新扫码事件 {} 为错扫，不能完成拣货",
                latest.id
            )));
        }
        if latest
            .content
            .observed_qty
            .is_some_and(|qty| qty != actual_qty)
        {
            return Err(DomainError::BalanceInvariant(
                "扫码数量/长度与实测值不一致".into(),
            ));
        }
        Ok(())
    }

    fn ensure_separate_reviewer(&self, reviewed_by: UserId) -> Result<(), DomainError> {
        if self.picked_by == Some(reviewed_by) {
            return Err(DomainError::BalanceInvariant(
                "出库复核人不得与拣货人相同".into(),
            ));
        }
        Ok(())
    }

    fn require_status(&self, expected: PickingTaskStatus, action: &str) -> Result<(), DomainError> {
        if self.status != expected {
            return Err(DomainError::BalanceInvariant(format!(
                "拣货任务 {} 当前状态为 {}，不能{}",
                self.id,
                self.status.as_code(),
                action
            )));
        }
        Ok(())
    }
}

/// 扫码内容。重复 scan_key 必须逐字段相同，演员和时间也属于幂等请求内容。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PickScanContent {
    pub sku_id: SkuId,
    pub warehouse_id: WarehouseId,
    pub reel_id: Option<ReelId>,
    pub location_code: Option<String>,
    pub observed_qty: Option<Decimal>,
}

/// 一次扫码请求。scan_key 由调用方提供，重复请求重放第一次事件和结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PickScanCommand {
    pub scan_key: String,
    pub content: PickScanContent,
    pub scanned_by: UserId,
    pub scanned_at: String,
}

/// 错扫原因。错扫作为不可变事实追加，不被后续正确扫码覆盖。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScanMismatch {
    WrongSku,
    WrongWarehouse,
    WrongReel,
    WrongLocation,
    QuantityMismatch,
}

/// 一次扫码的领域判定结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScanResult {
    Matched,
    Mismatch(ScanMismatch),
}

/// 追加式扫码事件。没有修改/删除 API；重放返回原事件，不会追加第二条。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PickScanEvent {
    pub id: DocumentId,
    pub tenant_id: TenantId,
    pub task_id: DocumentId,
    pub scan_key: String,
    pub content: PickScanContent,
    pub scanned_by: UserId,
    pub scanned_at: String,
    pub result: ScanResult,
}

/// 在任务开始后追加扫码。同一租户内 scan_key 唯一；不同内容返回领域冲突错误。
pub fn append_pick_scan(
    events: &mut Vec<PickScanEvent>,
    task: &PickingTask,
    line: &FulfillmentPlanLine,
    command: PickScanCommand,
) -> Result<PickScanEvent, DomainError> {
    if let Some(existing) = events
        .iter()
        .find(|event| event.tenant_id == task.tenant_id && event.scan_key == command.scan_key)
    {
        if existing.task_id == task.id
            && existing.content == command.content
            && existing.scanned_by == command.scanned_by
            && existing.scanned_at == command.scanned_at
        {
            return Ok(existing.clone());
        }
        return Err(DomainError::BalanceInvariant(format!(
            "scan_key {} 已用于不同扫码内容",
            command.scan_key
        )));
    }
    if !matches!(
        task.status,
        PickingTaskStatus::Picking | PickingTaskStatus::Picked
    ) {
        return Err(DomainError::BalanceInvariant(format!(
            "拣货任务 {} 当前状态为 {}，不能扫码",
            task.id,
            task.status.as_code()
        )));
    }
    if task.plan_line_id != line.id || task.tenant_id != line.tenant_id {
        return Err(DomainError::BalanceInvariant(
            "扫码任务与计划行不匹配".into(),
        ));
    }
    let scan_key = require_text(command.scan_key, "scan_key")?;
    if scan_key.len() > 200 {
        return Err(DomainError::BalanceInvariant(
            "scan_key 不能超过 200 字符".into(),
        ));
    }
    let scanned_at = require_text(command.scanned_at, "scanned_at")?;
    if let Some(qty) = command.content.observed_qty {
        validate_quantity(qty, true, "observed_qty")?;
    }
    let result = evaluate_scan(task, line, &command.content);
    let event = PickScanEvent {
        id: new_id(),
        tenant_id: task.tenant_id,
        task_id: task.id,
        scan_key,
        content: command.content,
        scanned_by: command.scanned_by,
        scanned_at,
        result,
    };
    events.push(event.clone());
    Ok(event)
}

fn evaluate_scan(
    task: &PickingTask,
    line: &FulfillmentPlanLine,
    content: &PickScanContent,
) -> ScanResult {
    let mismatch = if content.sku_id != line.sku_id {
        Some(ScanMismatch::WrongSku)
    } else if content.warehouse_id != line.warehouse_id {
        Some(ScanMismatch::WrongWarehouse)
    } else if content.reel_id != line.reel_id {
        Some(ScanMismatch::WrongReel)
    } else if content.location_code != line.location_code {
        Some(ScanMismatch::WrongLocation)
    } else if let Some(observed) = content.observed_qty {
        let quantity_matches = match task.status {
            PickingTaskStatus::Picking => task.actual_qty.map_or(
                (observed - line.planned_qty).abs() <= line.tolerance,
                |actual| actual == observed,
            ),
            // 驳回后重新扫码时，任务仍保留旧实测值；新扫码先按计划公差核验，
            // correct_actual 再要求最新扫码值与修正后的实测值完全一致。
            PickingTaskStatus::Picked => (observed - line.planned_qty).abs() <= line.tolerance,
            _ => false,
        };
        (!quantity_matches).then_some(ScanMismatch::QuantityMismatch)
    } else {
        None
    };
    mismatch.map_or(ScanResult::Matched, ScanResult::Mismatch)
}

/// 复核快照状态。快照内容不覆盖修改，只能推进结论或显式失效。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewSnapshotStatus {
    Pending,
    Approved,
    Rejected,
    Invalidated,
}

impl ReviewSnapshotStatus {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::Rejected => "rejected",
            Self::Invalidated => "invalidated",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "pending" => Some(Self::Pending),
            "approved" => Some(Self::Approved),
            "rejected" => Some(Self::Rejected),
            "invalidated" => Some(Self::Invalidated),
            _ => None,
        }
    }
}

/// 提交复核时的计划、任务、库存维度和实测值快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewSnapshot {
    pub id: DocumentId,
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub plan_id: DocumentId,
    pub plan_line_id: DocumentId,
    pub task_id: DocumentId,
    pub revision: i64,
    pub status: ReviewSnapshotStatus,
    pub plan_version: i64,
    pub plan_line_version: i64,
    /// 提交复核后的任务版本；批准只增加一个元数据版本。
    pub task_version: i64,
    pub actual_qty: Decimal,
    pub sales_order_id: DocumentId,
    pub sales_order_line_id: DocumentId,
    pub customer_id: PartnerId,
    pub document_no: String,
    pub warehouse_id: WarehouseId,
    pub sku_id: SkuId,
    pub reel_id: Option<ReelId>,
    pub lot_code: Option<String>,
    pub location_code: Option<String>,
    pub planned_qty: Decimal,
    pub tolerance: Decimal,
    pub picked_by: Option<UserId>,
    pub carrier: Option<String>,
    pub tracking_no: Option<String>,
    pub captured_at: String,
    pub reviewed_by: Option<UserId>,
    pub reviewed_at: Option<String>,
    pub invalidated_at: Option<String>,
    pub invalidation_reason: Option<String>,
}

impl ReviewSnapshot {
    fn capture(
        plan: &FulfillmentPlan,
        task: &PickingTask,
        line: &FulfillmentPlanLine,
        revision: i64,
        task_version: i64,
        captured_at: String,
    ) -> Result<Self, DomainError> {
        let actual_qty = task
            .actual_qty
            .ok_or_else(|| DomainError::BalanceInvariant("提交复核前必须记录实测值".into()))?;
        line.validate_actual(actual_qty)?;
        Ok(Self {
            id: new_id(),
            tenant_id: plan.tenant_id,
            organization_id: plan.organization_id,
            plan_id: plan.id,
            plan_line_id: line.id,
            task_id: task.id,
            revision,
            status: ReviewSnapshotStatus::Pending,
            plan_version: plan.version,
            plan_line_version: line.version,
            task_version,
            actual_qty,
            sales_order_id: plan.sales_order_id,
            sales_order_line_id: line.sales_order_line_id,
            customer_id: plan.customer_id,
            document_no: plan.document_no.clone(),
            warehouse_id: line.warehouse_id,
            sku_id: line.sku_id,
            reel_id: line.reel_id,
            lot_code: line.lot_code.clone(),
            location_code: line.location_code.clone(),
            planned_qty: line.planned_qty,
            tolerance: line.tolerance,
            picked_by: task.picked_by,
            carrier: task.carrier.clone(),
            tracking_no: task.tracking_no.clone(),
            captured_at,
            reviewed_by: None,
            reviewed_at: None,
            invalidated_at: None,
            invalidation_reason: None,
        })
    }

    /// 内容和版本是否仍与当前聚合一致；结论状态由调用方单独检查。
    pub fn content_matches(
        &self,
        plan: &FulfillmentPlan,
        task: &PickingTask,
        line: &FulfillmentPlanLine,
    ) -> bool {
        let expected_task_version = match self.status {
            ReviewSnapshotStatus::Pending => self.task_version,
            ReviewSnapshotStatus::Approved => self.task_version + 1,
            ReviewSnapshotStatus::Rejected => self.task_version + 1,
            ReviewSnapshotStatus::Invalidated => return false,
        };
        self.tenant_id == plan.tenant_id
            && self.tenant_id == task.tenant_id
            && self.tenant_id == line.tenant_id
            && self.organization_id == plan.organization_id
            && self.organization_id == task.organization_id
            && self.organization_id == line.organization_id
            && self.plan_id == plan.id
            && self.plan_id == task.plan_id
            && self.plan_id == line.plan_id
            && self.plan_line_id == line.id
            && self.plan_line_id == task.plan_line_id
            && self.task_id == task.id
            && plan.status == FulfillmentPlanStatus::Allocated
            && self.plan_version == plan.version
            && self.plan_line_version == line.version
            && expected_task_version == task.version
            && self.actual_qty == task.actual_qty.unwrap_or(Decimal::NEGATIVE_ONE)
            && self.sales_order_id == plan.sales_order_id
            && self.sales_order_line_id == line.sales_order_line_id
            && self.customer_id == plan.customer_id
            && self.document_no == plan.document_no
            && self.warehouse_id == line.warehouse_id
            && self.sku_id == line.sku_id
            && self.reel_id == line.reel_id
            && self.lot_code == line.lot_code
            && self.location_code == line.location_code
            && self.planned_qty == line.planned_qty
            && self.tolerance == line.tolerance
            && self.picked_by == task.picked_by
            && self.carrier == task.carrier
            && self.tracking_no == task.tracking_no
    }

    pub fn is_valid(
        &self,
        plan: &FulfillmentPlan,
        task: &PickingTask,
        line: &FulfillmentPlanLine,
    ) -> bool {
        self.status == ReviewSnapshotStatus::Pending
            && task.status == PickingTaskStatus::ReviewPending
            && self.content_matches(plan, task, line)
    }

    pub fn is_valid_for_posting(
        &self,
        plan: &FulfillmentPlan,
        task: &PickingTask,
        line: &FulfillmentPlanLine,
    ) -> bool {
        self.status == ReviewSnapshotStatus::Approved
            && task.status == PickingTaskStatus::Approved
            && self.content_matches(plan, task, line)
    }

    fn mark_approved(
        &mut self,
        reviewed_by: UserId,
        reviewed_at: String,
    ) -> Result<(), DomainError> {
        self.require_status(ReviewSnapshotStatus::Pending, "批准")?;
        self.status = ReviewSnapshotStatus::Approved;
        self.reviewed_by = Some(reviewed_by);
        self.reviewed_at = Some(reviewed_at);
        Ok(())
    }

    fn mark_rejected(
        &mut self,
        reviewed_by: UserId,
        reviewed_at: String,
    ) -> Result<(), DomainError> {
        self.require_status(ReviewSnapshotStatus::Pending, "驳回")?;
        self.status = ReviewSnapshotStatus::Rejected;
        self.reviewed_by = Some(reviewed_by);
        self.reviewed_at = Some(reviewed_at);
        Ok(())
    }

    fn mark_invalidated(
        &mut self,
        reason: &str,
        invalidated_at: String,
    ) -> Result<(), DomainError> {
        if !matches!(
            self.status,
            ReviewSnapshotStatus::Pending | ReviewSnapshotStatus::Approved
        ) {
            return Err(DomainError::BalanceInvariant(
                "只有待复核或已批准快照可以失效".into(),
            ));
        }
        self.status = ReviewSnapshotStatus::Invalidated;
        self.invalidated_at = Some(invalidated_at);
        self.invalidation_reason = Some(reason.to_string());
        Ok(())
    }

    fn require_status(
        &self,
        expected: ReviewSnapshotStatus,
        action: &str,
    ) -> Result<(), DomainError> {
        if self.status != expected {
            return Err(DomainError::BalanceInvariant(format!(
                "复核快照 {} 当前状态为 {}，不能{}",
                self.id,
                self.status.as_code(),
                action
            )));
        }
        Ok(())
    }
}

/// 最终销售交付行。一个 plan_line_id 只能形成一条最终交付行。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FulfillmentDeliveryLine {
    pub id: DocumentId,
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub plan_id: DocumentId,
    pub plan_line_id: DocumentId,
    pub task_id: DocumentId,
    pub sales_order_id: DocumentId,
    pub sales_order_line_id: DocumentId,
    pub line_no: i32,
    pub sku_id: SkuId,
    pub warehouse_id: WarehouseId,
    pub reel_id: Option<ReelId>,
    pub lot_code: Option<String>,
    pub unit_code: String,
    pub delivered_qty: Decimal,
    pub posted_at: String,
    /// 本行对应的真实销售交付头/行；库存、应收和履约交付必须同事务产生。
    pub sales_delivery_id: DocumentId,
    pub sales_delivery_line_id: DocumentId,
    pub version: i64,
}

impl FulfillmentDeliveryLine {
    pub fn validate(&self) -> Result<(), DomainError> {
        require_version(self.version, "delivery_line.version")?;
        if self.line_no <= 0 {
            return Err(DomainError::NotPositive { field: "line_no" });
        }
        validate_quantity(self.delivered_qty, true, "delivered_qty")?;
        if self.unit_code.trim().is_empty() || self.posted_at.trim().is_empty() {
            return Err(DomainError::BalanceInvariant(
                "最终交付行缺少单位或过账时间".into(),
            ));
        }
        Ok(())
    }

    pub fn matches(
        &self,
        plan: &FulfillmentPlan,
        line: &FulfillmentPlanLine,
        task: &PickingTask,
    ) -> Result<(), DomainError> {
        if task.status != PickingTaskStatus::Posted
            || self.tenant_id != plan.tenant_id
            || self.tenant_id != line.tenant_id
            || self.tenant_id != task.tenant_id
            || self.organization_id != plan.organization_id
            || self.organization_id != line.organization_id
            || self.organization_id != task.organization_id
            || self.plan_id != plan.id
            || self.plan_id != line.plan_id
            || self.plan_id != task.plan_id
            || self.plan_line_id != line.id
            || self.plan_line_id != task.plan_line_id
            || self.task_id != task.id
            || self.sales_order_id != plan.sales_order_id
            || self.sales_order_line_id != line.sales_order_line_id
            || self.line_no != line.line_no
            || self.sku_id != line.sku_id
            || self.warehouse_id != line.warehouse_id
            || self.reel_id != line.reel_id
            || self.lot_code != line.lot_code
            || self.unit_code != line.unit_code
            || self.delivered_qty != task.actual_qty.unwrap_or(Decimal::NEGATIVE_ONE)
        {
            return Err(DomainError::BalanceInvariant(format!(
                "最终交付行 {} 与计划行或已过账任务不一致",
                self.id
            )));
        }
        Ok(())
    }
}

fn find_line(
    lines: &[FulfillmentPlanLine],
    line_id: DocumentId,
) -> Result<&FulfillmentPlanLine, DomainError> {
    lines.iter().find(|line| line.id == line_id).ok_or_else(|| {
        DomainError::BalanceInvariant(format!("计划行 {} 不属于当前分配计划", line_id))
    })
}

fn require_text(value: String, field: &'static str) -> Result<String, DomainError> {
    let value = value.trim().to_string();
    if value.is_empty() {
        return Err(DomainError::NotPositive { field });
    }
    Ok(value)
}

fn optional_text(
    value: Option<String>,
    field: &'static str,
) -> Result<Option<String>, DomainError> {
    value.map(|value| require_text(value, field)).transpose()
}

fn require_version(version: i64, field: &'static str) -> Result<(), DomainError> {
    if version < 1 {
        return Err(DomainError::BalanceInvariant(format!("{field} 必须大于 0")));
    }
    Ok(())
}

fn validate_quantity(
    value: Decimal,
    positive: bool,
    field: &'static str,
) -> Result<(), DomainError> {
    if value < Decimal::ZERO {
        return Err(DomainError::Negative { field });
    }
    if positive && value == Decimal::ZERO {
        return Err(DomainError::NotPositive { field });
    }
    if value.normalize().scale() > SCALE {
        return Err(DomainError::PrecisionExceeded {
            field,
            scale: SCALE,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    const T0: &str = "2026-11-26T00:00:00Z";
    const T1: &str = "2026-11-26T00:01:00Z";
    const T2: &str = "2026-11-26T00:02:00Z";
    const T3: &str = "2026-11-26T00:03:00Z";
    const T4: &str = "2026-11-26T00:04:00Z";

    fn fixture() -> (FulfillmentPlan, FulfillmentPlanLine, PickingTask) {
        let mut plan = FulfillmentPlan::draft(
            new_id(),
            new_id(),
            new_id(),
            new_id(),
            new_id(),
            "FP-TEST".into(),
            "fifo".into(),
            "v1".into(),
            new_id(),
            T0.into(),
        )
        .unwrap();
        let line = FulfillmentPlanLine {
            id: new_id(),
            tenant_id: plan.tenant_id,
            organization_id: plan.organization_id,
            plan_id: plan.id,
            line_no: 1,
            sales_order_line_id: new_id(),
            reservation_id: new_id(),
            sku_id: new_id(),
            warehouse_id: plan.warehouse_id,
            reel_id: Some(new_id()),
            lot_code: Some("LOT-1".into()),
            location_code: Some("A-01".into()),
            sku_code_snapshot: "CABLE-1".into(),
            unit_code: "m".into(),
            planned_qty: Decimal::from(10),
            tolerance: Decimal::from_str("0.1").unwrap(),
            version: 1,
        };
        plan.allocate(std::slice::from_ref(&line), T1.into())
            .unwrap();
        let task = PickingTask::new(&plan, &line, new_id(), T1.into()).unwrap();
        (plan, line, task)
    }

    fn scan_command(task: &PickingTask, line: &FulfillmentPlanLine, key: &str) -> PickScanCommand {
        PickScanCommand {
            scan_key: key.into(),
            content: PickScanContent {
                sku_id: line.sku_id,
                warehouse_id: line.warehouse_id,
                reel_id: line.reel_id,
                location_code: line.location_code.clone(),
                observed_qty: Some(Decimal::from(10)),
            },
            scanned_by: task.assigned_to,
            scanned_at: T2.into(),
        }
    }

    fn start_and_scan(
        task: &mut PickingTask,
        line: &FulfillmentPlanLine,
        events: &mut Vec<PickScanEvent>,
    ) {
        task.start(task.assigned_to, T1.into()).unwrap();
        append_pick_scan(events, task, line, scan_command(task, line, "scan-1")).unwrap();
    }

    fn picked() -> (
        FulfillmentPlan,
        FulfillmentPlanLine,
        PickingTask,
        Vec<PickScanEvent>,
    ) {
        let (plan, line, mut task) = fixture();
        let mut events = Vec::new();
        start_and_scan(&mut task, &line, &mut events);
        task.complete_pick(&line, &events, Decimal::from(10), T2.into())
            .unwrap();
        (plan, line, task, events)
    }

    fn review_pending() -> (
        FulfillmentPlan,
        FulfillmentPlanLine,
        PickingTask,
        Vec<PickScanEvent>,
    ) {
        let (plan, line, mut task, events) = picked();
        task.submit_review(&plan, &line, T3.into()).unwrap();
        (plan, line, task, events)
    }

    fn approved() -> (
        FulfillmentPlan,
        FulfillmentPlanLine,
        PickingTask,
        Vec<PickScanEvent>,
    ) {
        let (plan, line, mut task, events) = review_pending();
        task.approve_review(&plan, &line, new_id(), T3.into())
            .unwrap();
        (plan, line, task, events)
    }

    fn delivery(
        plan: &FulfillmentPlan,
        line: &FulfillmentPlanLine,
        task: &PickingTask,
    ) -> FulfillmentDeliveryLine {
        FulfillmentDeliveryLine {
            id: new_id(),
            tenant_id: plan.tenant_id,
            organization_id: plan.organization_id,
            plan_id: plan.id,
            plan_line_id: line.id,
            task_id: task.id,
            sales_order_id: plan.sales_order_id,
            sales_order_line_id: line.sales_order_line_id,
            line_no: line.line_no,
            sku_id: line.sku_id,
            warehouse_id: line.warehouse_id,
            reel_id: line.reel_id,
            lot_code: line.lot_code.clone(),
            unit_code: line.unit_code.clone(),
            delivered_qty: task.actual_qty.unwrap(),
            posted_at: T4.into(),
            sales_delivery_id: new_id(),
            sales_delivery_line_id: new_id(),
            version: 1,
        }
    }

    #[test]
    fn status_codes_and_entities_round_trip_through_serde() {
        for status in [
            FulfillmentPlanStatus::Draft,
            FulfillmentPlanStatus::Allocated,
            FulfillmentPlanStatus::Completed,
            FulfillmentPlanStatus::Cancelled,
        ] {
            assert_eq!(
                FulfillmentPlanStatus::from_code(status.as_code()),
                Some(status)
            );
        }
        for status in [
            PickingTaskStatus::Pending,
            PickingTaskStatus::Picking,
            PickingTaskStatus::Picked,
            PickingTaskStatus::ReviewPending,
            PickingTaskStatus::Approved,
            PickingTaskStatus::Posted,
        ] {
            assert_eq!(PickingTaskStatus::from_code(status.as_code()), Some(status));
        }
        for status in [
            ReviewSnapshotStatus::Pending,
            ReviewSnapshotStatus::Approved,
            ReviewSnapshotStatus::Rejected,
            ReviewSnapshotStatus::Invalidated,
        ] {
            assert_eq!(
                ReviewSnapshotStatus::from_code(status.as_code()),
                Some(status)
            );
        }
        assert_eq!(FulfillmentPlanStatus::from_code("unknown"), None);
        let (plan, _, task, _) = picked();
        let decoded: PickingTask =
            serde_json::from_str(&serde_json::to_string(&task).unwrap()).unwrap();
        assert_eq!(decoded, task);
        let decoded: FulfillmentPlan =
            serde_json::from_str(&serde_json::to_string(&plan).unwrap()).unwrap();
        assert_eq!(decoded, plan);
    }

    #[test]
    fn plan_rejects_illegal_transitions_and_duplicate_reservations_without_mutation() {
        let mut plan = FulfillmentPlan::draft(
            new_id(),
            new_id(),
            new_id(),
            new_id(),
            new_id(),
            "FP-1".into(),
            "fifo".into(),
            "v1".into(),
            new_id(),
            T0.into(),
        )
        .unwrap();
        let mut line = FulfillmentPlanLine {
            id: new_id(),
            tenant_id: plan.tenant_id,
            organization_id: plan.organization_id,
            plan_id: plan.id,
            line_no: 1,
            sales_order_line_id: new_id(),
            reservation_id: new_id(),
            sku_id: new_id(),
            warehouse_id: plan.warehouse_id,
            reel_id: None,
            lot_code: None,
            location_code: None,
            sku_code_snapshot: "SKU".into(),
            unit_code: "pcs".into(),
            planned_qty: Decimal::from(2),
            tolerance: Decimal::ZERO,
            version: 1,
        };
        let before = plan.clone();
        assert!(plan
            .complete(std::slice::from_ref(&line), &[], &[], T2.into())
            .is_err());
        assert_eq!(plan, before);
        let mut duplicate = line.clone();
        duplicate.id = new_id();
        duplicate.line_no = 2;
        assert!(plan
            .allocate(&[line.clone(), duplicate], T1.into())
            .is_err());
        assert_eq!(plan, before);
        plan.allocate(std::slice::from_ref(&line), T1.into())
            .unwrap();
        assert_eq!(plan.status, FulfillmentPlanStatus::Allocated);
        assert!(plan
            .allocate(std::slice::from_ref(&line), T2.into())
            .is_err());
        plan.cancel(&[], "不再发货".into(), T2.into()).unwrap();
        assert_eq!(plan.status, FulfillmentPlanStatus::Cancelled);
        assert!(plan.cancel(&[], "再次取消".into(), T3.into()).is_err());
        line.planned_qty = Decimal::ZERO;
        assert!(matches!(
            line.validate(),
            Err(DomainError::NotPositive {
                field: "planned_qty"
            })
        ));
    }

    #[test]
    fn plan_cannot_cancel_after_post_and_requires_every_line_posted_once() {
        let (mut plan, line, mut task, _) = approved();
        task.post(&plan, &line, T4.into()).unwrap();
        let before = plan.clone();
        assert!(plan
            .cancel(std::slice::from_ref(&task), "取消".into(), T4.into())
            .is_err());
        assert_eq!(plan, before);
        assert!(plan
            .complete(
                std::slice::from_ref(&line),
                std::slice::from_ref(&task),
                &[],
                T4.into()
            )
            .is_err());
        let delivered = delivery(&plan, &line, &task);
        plan.complete(
            std::slice::from_ref(&line),
            std::slice::from_ref(&task),
            std::slice::from_ref(&delivered),
            T4.into(),
        )
        .unwrap();
        assert_eq!(plan.status, FulfillmentPlanStatus::Completed);
        assert!(plan
            .complete(
                std::slice::from_ref(&line),
                std::slice::from_ref(&task),
                &[delivered.clone(), delivered],
                T4.into()
            )
            .is_err());
    }

    #[test]
    fn task_rejects_skipped_states_and_posted_is_immutable() {
        let (plan, line, mut task) = fixture();
        let before = task.clone();
        assert!(task
            .complete_pick(&line, &[], Decimal::from(10), T2.into())
            .is_err());
        assert_eq!(task, before);
        task.start(task.assigned_to, T1.into()).unwrap();
        assert!(task.submit_review(&plan, &line, T2.into()).is_err());
        assert!(task.start(task.assigned_to, T2.into()).is_err());
        let (plan, line, mut task, events) = picked();
        assert_eq!(task.status, PickingTaskStatus::Picked);
        task.submit_review(&plan, &line, T3.into()).unwrap();
        task.approve_review(&plan, &line, new_id(), T3.into())
            .unwrap();
        task.post(&plan, &line, T4.into()).unwrap();
        let posted = task.clone();
        assert!(task.post(&plan, &line, T4.into()).is_err());
        assert!(task
            .correct_actual(&line, &events, Decimal::from(10), T4.into())
            .is_err());
        assert!(task
            .reject_review(&plan, &line, new_id(), "驳回".into(), T4.into())
            .is_err());
        assert_eq!(task, posted);
    }

    #[test]
    fn missing_required_timestamps_and_reasons_do_not_mutate_state() {
        let (mut plan, _line, mut task) = fixture();
        let before = plan.clone();
        assert!(plan.cancel(&[], "  ".into(), T2.into()).is_err());
        assert_eq!(plan, before);

        let before = task.clone();
        assert!(task.start(task.assigned_to, "  ".into()).is_err());
        assert_eq!(task, before);

        let (_plan, line, mut task) = fixture();
        let mut events = Vec::new();
        start_and_scan(&mut task, &line, &mut events);
        let before = task.clone();
        assert!(task
            .complete_pick(&line, &events, Decimal::from(10), "  ".into())
            .is_err());
        assert_eq!(task, before);

        let (plan, line, mut task, _events) = approved();
        let before = task.clone();
        assert!(task.post(&plan, &line, "  ".into()).is_err());
        assert_eq!(task, before);
    }

    #[test]
    fn logistics_is_bound_to_review_and_can_be_updated_after_rejection() {
        let (plan, line, mut task, _) = picked();
        let version = task.version;
        task.set_logistics(
            Some("顺丰速运".into()),
            Some("SF123456789".into()),
            T3.into(),
        )
        .unwrap();
        assert_eq!(task.version, version + 1);
        assert_eq!(task.carrier.as_deref(), Some("顺丰速运"));
        assert_eq!(task.tracking_no.as_deref(), Some("SF123456789"));

        task.submit_review(&plan, &line, T3.into()).unwrap();
        let snapshot = task.review_snapshot.as_ref().unwrap();
        assert_eq!(snapshot.carrier.as_deref(), Some("顺丰速运"));
        assert_eq!(snapshot.tracking_no.as_deref(), Some("SF123456789"));
        task.reject_review(&plan, &line, new_id(), "补充物流信息".into(), T3.into())
            .unwrap();
        task.set_logistics(Some("京东物流".into()), None, T3.into())
            .unwrap();
        assert_eq!(task.status, PickingTaskStatus::Picked);
        assert_eq!(task.carrier.as_deref(), Some("京东物流"));
        assert_eq!(task.tracking_no, None);

        let before = task.clone();
        assert!(task
            .set_logistics(Some("承运商".into()), Some("  ".into()), T3.into())
            .is_err());
        assert_eq!(task, before);
    }

    #[test]
    fn reviewer_must_differ_from_picker_for_approve_and_reject() {
        let (plan, line, mut task, _) = review_pending();
        let picker = task.picked_by.unwrap();
        let before = task.clone();
        assert!(task
            .approve_review(&plan, &line, picker, T3.into())
            .is_err());
        assert_eq!(task, before);
        assert!(task
            .reject_review(&plan, &line, picker, "错扫".into(), T3.into())
            .is_err());
        assert_eq!(task, before);
        task.reject_review(&plan, &line, new_id(), "重新核对".into(), T3.into())
            .unwrap();
        assert_eq!(task.status, PickingTaskStatus::Picked);
        assert_eq!(
            task.review_snapshot.as_ref().unwrap().status,
            ReviewSnapshotStatus::Rejected
        );
    }

    #[test]
    fn duplicate_scan_key_replays_same_event_and_different_content_conflicts() {
        let (plan, line, mut task) = fixture();
        task.start(task.assigned_to, T1.into()).unwrap();
        let mut events = Vec::new();
        let command = scan_command(&task, &line, "stable-key");
        let first = append_pick_scan(&mut events, &task, &line, command.clone()).unwrap();
        let replay = append_pick_scan(&mut events, &task, &line, command).unwrap();
        assert_eq!(first, replay);
        assert_eq!(events.len(), 1);
        let mut conflict = scan_command(&task, &line, "stable-key");
        conflict.content.reel_id = Some(new_id());
        let before = events.clone();
        assert!(append_pick_scan(&mut events, &task, &line, conflict).is_err());
        assert_eq!(events, before);
        drop(plan);
    }

    #[test]
    fn wrong_scans_are_immutable_facts_and_block_completion() {
        let (plan, line, mut task) = fixture();
        task.start(task.assigned_to, T1.into()).unwrap();
        for (key, mismatch) in [
            ("wrong-sku", ScanMismatch::WrongSku),
            ("wrong-reel", ScanMismatch::WrongReel),
            ("wrong-location", ScanMismatch::WrongLocation),
            ("wrong-qty", ScanMismatch::QuantityMismatch),
        ] {
            let mut events = Vec::new();
            let mut command = scan_command(&task, &line, key);
            match mismatch {
                ScanMismatch::WrongSku => command.content.sku_id = new_id(),
                ScanMismatch::WrongReel => command.content.reel_id = Some(new_id()),
                ScanMismatch::WrongLocation => command.content.location_code = Some("B-02".into()),
                ScanMismatch::WrongWarehouse => command.content.warehouse_id = new_id(),
                ScanMismatch::QuantityMismatch => {
                    command.content.observed_qty = Some(Decimal::from(9))
                }
            }
            let event = append_pick_scan(&mut events, &task, &line, command).unwrap();
            assert_eq!(event.result, ScanResult::Mismatch(mismatch));
            let before = task.clone();
            assert!(task
                .complete_pick(&line, &events, Decimal::from(10), T2.into())
                .is_err());
            assert_eq!(task, before);
            assert_eq!(events, vec![event]);
        }
        drop(plan);
    }

    #[test]
    fn tolerance_boundary_quantity_mismatch_and_precision_are_enforced() {
        let (_plan, line, mut task) = fixture();
        let mut events = Vec::new();
        task.start(task.assigned_to, T1.into()).unwrap();
        let mut boundary_scan = scan_command(&task, &line, "scan-boundary");
        boundary_scan.content.observed_qty = Some(Decimal::from_str("10.1").unwrap());
        append_pick_scan(&mut events, &task, &line, boundary_scan).unwrap();
        task.complete_pick(
            &line,
            &events,
            Decimal::from_str("10.1").unwrap(),
            T2.into(),
        )
        .unwrap();
        assert_eq!(task.actual_qty, Some(Decimal::from_str("10.1").unwrap()));

        let (plan, line, mut task) = fixture();
        let mut events = Vec::new();
        start_and_scan(&mut task, &line, &mut events);
        let before = task.clone();
        let error = task
            .complete_pick(
                &line,
                &events,
                Decimal::from_str("10.100001").unwrap(),
                T2.into(),
            )
            .unwrap_err();
        assert!(matches!(error, DomainError::ToleranceExceeded { .. }));
        assert_eq!(task, before);
        assert!(task
            .complete_pick(
                &line,
                &events,
                Decimal::from_str("10.0000001").unwrap(),
                T2.into()
            )
            .is_err());
        assert_eq!(task, before);
        assert!(task
            .complete_pick(&line, &[], Decimal::from(10), T2.into())
            .is_err());
        assert_eq!(task, before);

        let mut command = scan_command(&task, &line, "scan-qty");
        command.content.observed_qty = Some(Decimal::from(9));
        let event = append_pick_scan(&mut events, &task, &line, command).unwrap();
        assert_eq!(
            event.result,
            ScanResult::Mismatch(ScanMismatch::QuantityMismatch)
        );
        assert!(task
            .complete_pick(&line, &events[1..], Decimal::from(10), T2.into())
            .is_err());
        drop(plan);
    }

    #[test]
    fn snapshot_binds_versions_actual_values_and_inventory_dimensions() {
        let (mut plan, mut line, mut task, _) = review_pending();
        let snapshot = task.review_snapshot.clone().unwrap();
        assert!(snapshot.is_valid(&plan, &task, &line));
        assert_eq!(snapshot.plan_version, plan.version);
        assert_eq!(snapshot.actual_qty, Decimal::from(10));

        plan.version += 1;
        assert!(!snapshot.content_matches(&plan, &task, &line));
        assert!(!snapshot.is_valid(&plan, &task, &line));
        plan.version -= 1;
        task.actual_qty = Some(Decimal::from_str("10.05").unwrap());
        assert!(!snapshot.is_valid(&plan, &task, &line));
        task.actual_qty = Some(Decimal::from(10));
        line.location_code = Some("B-01".into());
        assert!(!snapshot.is_valid(&plan, &task, &line));
        line.location_code = snapshot.location_code.clone();
        assert!(snapshot.is_valid(&plan, &task, &line));

        let reviewer = new_id();
        task.approve_review(&plan, &line, reviewer, T3.into())
            .unwrap();
        let approved_snapshot = task.review_snapshot.clone().unwrap();
        assert!(approved_snapshot.is_valid_for_posting(&plan, &task, &line));
        plan.version += 1;
        let before = task.clone();
        assert!(task.post(&plan, &line, T4.into()).is_err());
        assert_eq!(task, before);
        assert!(!approved_snapshot.is_valid_for_posting(&plan, &task, &line));
    }

    #[test]
    fn plan_revision_and_actual_correction_invalidate_review_then_allow_resubmission() {
        let (mut plan, mut line, mut task, events) = review_pending();
        plan.revise_line(
            &mut line,
            Decimal::from_str("10.05").unwrap(),
            Decimal::from_str("0.1").unwrap(),
            std::slice::from_mut(&mut task),
            T3.into(),
        )
        .unwrap();
        assert_eq!(
            task.review_snapshot.as_ref().unwrap().status,
            ReviewSnapshotStatus::Invalidated
        );
        let reviewer = new_id();
        assert!(task
            .approve_review(&plan, &line, reviewer, T3.into())
            .is_err());
        task.reject_review(&plan, &line, reviewer, "计划已变更".into(), T3.into())
            .unwrap();

        let mut events = events;
        let mut correction = scan_command(&task, &line, "scan-corrected");
        correction.content.observed_qty = Some(Decimal::from_str("10.05").unwrap());
        append_pick_scan(&mut events, &task, &line, correction).unwrap();
        task.correct_actual(
            &line,
            &events,
            Decimal::from_str("10.05").unwrap(),
            T3.into(),
        )
        .unwrap();
        task.submit_review(&plan, &line, T3.into()).unwrap();
        let snapshot = task.review_snapshot.as_ref().unwrap();
        assert_eq!(snapshot.revision, 2);
        assert_eq!(snapshot.actual_qty, Decimal::from_str("10.05").unwrap());
        assert!(snapshot.is_valid(&plan, &task, &line));
    }

    #[test]
    fn task_and_delivery_bindings_are_unique_and_validated() {
        let (plan, line, task, _) = picked();
        let mut foreign = task.clone();
        foreign.id = new_id();
        foreign.plan_id = new_id();
        assert!(plan
            .validate_tasks(std::slice::from_ref(&line), &[task.clone(), foreign])
            .is_err());
        let duplicate_line_task = PickingTask {
            id: new_id(),
            ..task.clone()
        };
        assert!(plan
            .validate_tasks(
                std::slice::from_ref(&line),
                &[task.clone(), duplicate_line_task]
            )
            .is_err());

        let mut posted = task;
        posted.status = PickingTaskStatus::Posted;
        posted.posted_at = Some(T4.into());
        let delivered = delivery(&plan, &line, &posted);
        let mut duplicate = delivered.clone();
        duplicate.id = new_id();
        assert!(plan
            .validate_delivery_lines(
                std::slice::from_ref(&line),
                std::slice::from_ref(&posted),
                &[delivered.clone(), duplicate]
            )
            .is_err());
        let mut wrong_actual = delivered;
        wrong_actual.delivered_qty = Decimal::from(9);
        assert!(wrong_actual.matches(&plan, &line, &posted).is_err());
    }
}
