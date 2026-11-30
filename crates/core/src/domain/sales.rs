//! 销售单据：销售订单 + 交付（规格 3.7、23.4、23.5）。
//!
//! 状态机（23.4）：draft → confirmed → partially_allocated/allocated →
//! partially_delivered → delivered；已确认订单可取消/关闭，关闭前释放未履约预留。
//! 交付复用 InventoryService 的统一过账入口（零切 / 整盘 / 按数量出库）。

use crate::domain::ids::{
    DocumentId, OrganizationId, PartnerId, ReelId, SkuId, TenantId, UserId, WarehouseId,
};
use crate::domain::quantity::Money;
use crate::domain::DomainError;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// 销售订单状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SalesOrderStatus {
    Draft,
    Confirmed,
    PartiallyAllocated,
    Allocated,
    PartiallyDelivered,
    Delivered,
    Closed,
    Cancelled,
}

impl SalesOrderStatus {
    pub fn as_code(self) -> &'static str {
        match self {
            SalesOrderStatus::Draft => "draft",
            SalesOrderStatus::Confirmed => "confirmed",
            SalesOrderStatus::PartiallyAllocated => "partially_allocated",
            SalesOrderStatus::Allocated => "allocated",
            SalesOrderStatus::PartiallyDelivered => "partially_delivered",
            SalesOrderStatus::Delivered => "delivered",
            SalesOrderStatus::Closed => "closed",
            SalesOrderStatus::Cancelled => "cancelled",
        }
    }

    pub fn from_code(code: &str) -> Option<SalesOrderStatus> {
        match code {
            "draft" => Some(SalesOrderStatus::Draft),
            "confirmed" => Some(SalesOrderStatus::Confirmed),
            "partially_allocated" => Some(SalesOrderStatus::PartiallyAllocated),
            "allocated" => Some(SalesOrderStatus::Allocated),
            "partially_delivered" => Some(SalesOrderStatus::PartiallyDelivered),
            "delivered" => Some(SalesOrderStatus::Delivered),
            "closed" => Some(SalesOrderStatus::Closed),
            "cancelled" => Some(SalesOrderStatus::Cancelled),
            _ => None,
        }
    }

    /// 能否交付。
    pub fn is_deliverable(self) -> bool {
        matches!(
            self,
            SalesOrderStatus::Confirmed
                | SalesOrderStatus::PartiallyAllocated
                | SalesOrderStatus::Allocated
                | SalesOrderStatus::PartiallyDelivered
        )
    }
}

/// 销售订单头。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SalesOrder {
    pub id: DocumentId,
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub document_no: String,
    pub customer_id: PartnerId,
    pub warehouse_id: WarehouseId,
    /// 创建时写入认证用户；历史数据为 None，不会因负责人规则自动获权。
    #[serde(default)]
    pub owner_user_id: Option<UserId>,
    /// 可选团队；必须与负责人一样属于当前租户的有效成员关系。
    #[serde(default)]
    pub team_id: Option<crate::domain::ids::TeamId>,
    pub document_date: String,
    pub status: SalesOrderStatus,
    /// 审批状态：not_required / pending / approved / rejected（规格 26.5、23.10）。
    pub approval_status: ApprovalStatus,
    pub note: Option<String>,
    pub version: i64,
}

/// 单据审批状态（P1 审批流的第一步：销售订单确认前需要审批时用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalStatus {
    NotRequired,
    Pending,
    Approved,
    Rejected,
}

impl ApprovalStatus {
    pub fn as_code(self) -> &'static str {
        match self {
            ApprovalStatus::NotRequired => "not_required",
            ApprovalStatus::Pending => "pending",
            ApprovalStatus::Approved => "approved",
            ApprovalStatus::Rejected => "rejected",
        }
    }

    pub fn from_code(code: &str) -> Option<ApprovalStatus> {
        match code {
            "not_required" => Some(ApprovalStatus::NotRequired),
            "pending" => Some(ApprovalStatus::Pending),
            "approved" => Some(ApprovalStatus::Approved),
            "rejected" => Some(ApprovalStatus::Rejected),
            _ => None,
        }
    }
}

/// 销售订单行。ordered_qty 为基本单位数量（盘号商品 = 米；其他 = 件）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SalesOrderLine {
    pub id: DocumentId,
    pub tenant_id: TenantId,
    pub sales_order_id: DocumentId,
    pub line_no: i32,
    pub sku_id: SkuId,
    pub sku_code_snapshot: String,
    pub name_snapshot: String,
    pub base_unit_code: String,
    pub ordered_qty: crate::domain::quantity::Meters,
    pub unit_price: Money,
    /// 已交付数量（基本单位）。
    pub delivered_qty: crate::domain::quantity::Meters,
}

/// 状态推进（23.4）。
impl SalesOrder {
    pub fn confirm(&mut self) -> Result<(), DomainError> {
        if self.status != SalesOrderStatus::Draft {
            return Err(DomainError::BalanceInvariant(format!(
                "销售订单 {} 只有草稿可以确认（当前 {}）",
                self.document_no,
                self.status.as_code()
            )));
        }
        // 待审批 / 已拒绝的订单不能确认（规格 23.10：审批通过是确认的前置）。
        if matches!(
            self.approval_status,
            ApprovalStatus::Pending | ApprovalStatus::Rejected
        ) {
            return Err(DomainError::BalanceInvariant(format!(
                "销售订单 {} 审批未通过（{}），不能确认",
                self.document_no,
                self.approval_status.as_code()
            )));
        }
        self.status = SalesOrderStatus::Confirmed;
        self.version += 1;
        Ok(())
    }

    /// 能否交付。审批状态是交付的前置条件，不能只依赖订单状态。
    pub fn ensure_deliverable(&self) -> Result<(), DomainError> {
        if !self.status.is_deliverable() {
            return Err(DomainError::BalanceInvariant(format!(
                "销售订单 {} 当前状态不能交付（{}）",
                self.document_no,
                self.status.as_code()
            )));
        }
        if matches!(
            self.approval_status,
            ApprovalStatus::Pending | ApprovalStatus::Rejected
        ) {
            return Err(DomainError::BalanceInvariant(format!(
                "销售订单 {} 审批未通过（{}），不能交付",
                self.document_no,
                self.approval_status.as_code()
            )));
        }
        Ok(())
    }

    /// 审批通过 / 拒绝。
    pub fn approve(&mut self) -> Result<(), DomainError> {
        if self.approval_status != ApprovalStatus::Pending {
            return Err(DomainError::BalanceInvariant("没有待审批的订单".into()));
        }
        self.approval_status = ApprovalStatus::Approved;
        self.version += 1;
        Ok(())
    }

    pub fn reject_approval(&mut self) -> Result<(), DomainError> {
        if self.approval_status != ApprovalStatus::Pending {
            return Err(DomainError::BalanceInvariant("没有待审批的订单".into()));
        }
        self.approval_status = ApprovalStatus::Rejected;
        self.version += 1;
        Ok(())
    }

    /// 已确认且审批通过的订单才允许分配库存。
    pub(crate) fn ensure_reservable(&self) -> Result<(), DomainError> {
        if !matches!(
            self.status,
            SalesOrderStatus::Confirmed
                | SalesOrderStatus::PartiallyAllocated
                | SalesOrderStatus::Allocated
                | SalesOrderStatus::PartiallyDelivered
        ) {
            return Err(DomainError::BalanceInvariant(format!(
                "销售订单 {} 当前状态不能预留（{}）",
                self.document_no,
                self.status.as_code()
            )));
        }
        self.ensure_approval_passed()
    }

    fn ensure_approval_passed(&self) -> Result<(), DomainError> {
        if matches!(
            self.approval_status,
            ApprovalStatus::Pending | ApprovalStatus::Rejected
        ) {
            return Err(DomainError::BalanceInvariant(format!(
                "销售订单 {} 审批未通过（{}）",
                self.document_no,
                self.approval_status.as_code()
            )));
        }
        Ok(())
    }

    pub fn cancel(&mut self) -> Result<(), DomainError> {
        if !matches!(
            self.status,
            SalesOrderStatus::Draft
                | SalesOrderStatus::Confirmed
                | SalesOrderStatus::PartiallyAllocated
                | SalesOrderStatus::Allocated
                | SalesOrderStatus::PartiallyDelivered
        ) {
            return Err(DomainError::BalanceInvariant(format!(
                "销售订单 {} 当前状态不能取消（{}）；已交付数量不能通过取消冲销",
                self.document_no,
                self.status.as_code()
            )));
        }
        self.status = SalesOrderStatus::Cancelled;
        self.version += 1;
        Ok(())
    }

    pub fn close(&mut self) -> Result<(), DomainError> {
        if !matches!(
            self.status,
            SalesOrderStatus::Confirmed
                | SalesOrderStatus::PartiallyAllocated
                | SalesOrderStatus::Allocated
                | SalesOrderStatus::PartiallyDelivered
        ) {
            return Err(DomainError::BalanceInvariant(format!(
                "销售订单 {} 当前状态不能关闭（{}）",
                self.document_no,
                self.status.as_code()
            )));
        }
        self.status = SalesOrderStatus::Closed;
        self.version += 1;
        Ok(())
    }

    /// 预留或释放后，根据全部订单行的剩余需求和有效预留重算分配状态。
    /// 已经发生交付时，交付状态优先于分配状态。
    pub fn advance_after_reservation_change(
        &mut self,
        remaining_demand: Decimal,
        active_reserved: Decimal,
        delivered_qty: Decimal,
    ) -> Result<(), DomainError> {
        self.ensure_reservable()?;
        if remaining_demand < Decimal::ZERO
            || active_reserved < Decimal::ZERO
            || delivered_qty < Decimal::ZERO
            || active_reserved > remaining_demand
        {
            return Err(DomainError::BalanceInvariant(format!(
                "销售订单 {} 预留汇总不合法：剩余需求={} 有效预留={} 已交付={}",
                self.document_no, remaining_demand, active_reserved, delivered_qty
            )));
        }
        self.status = if delivered_qty > Decimal::ZERO {
            SalesOrderStatus::PartiallyDelivered
        } else if active_reserved.is_zero() {
            SalesOrderStatus::Confirmed
        } else if active_reserved == remaining_demand {
            SalesOrderStatus::Allocated
        } else {
            SalesOrderStatus::PartiallyAllocated
        };
        self.version += 1;
        Ok(())
    }

    pub fn advance_on_deliver(&mut self, all_delivered: bool) -> Result<(), DomainError> {
        self.ensure_deliverable()?;
        match self.status {
            SalesOrderStatus::Confirmed
            | SalesOrderStatus::PartiallyAllocated
            | SalesOrderStatus::Allocated
            | SalesOrderStatus::PartiallyDelivered => {
                self.status = if all_delivered {
                    SalesOrderStatus::Delivered
                } else {
                    SalesOrderStatus::PartiallyDelivered
                };
                self.version += 1;
                Ok(())
            }
            other => Err(DomainError::BalanceInvariant(format!(
                "销售订单 {} 当前状态不能交付（{}）",
                self.document_no,
                other.as_code()
            ))),
        }
    }
}

/// 交付方式：三种都走 InventoryService 的统一过账入口。
#[derive(Debug, Clone)]
pub enum DeliveryMode {
    /// 零切：从指定盘切出一段（规格 23.5）。
    Cut {
        reel_id: ReelId,
        planned: Decimal,
        actual: Decimal,
        loss: Decimal,
        tolerance: Decimal,
    },
    /// 整盘出库：交付整盘剩余长度。
    WholeReel { reel_id: ReelId },
    /// 非盘号商品按数量出库，兼容旧调用：交付订单行全部剩余数量。
    Quantity,
    /// 非盘号商品按明确数量分批出库；数量必须在交付服务中校验。
    QuantityRequested { requested: Decimal },
}

/// 建销售订单的输入行。
#[derive(Debug, Clone)]
pub struct NewSalesOrderLine {
    pub sku_id: SkuId,
    pub ordered_qty: Decimal,
    pub unit_price: Decimal,
}

/// 一次真实销售交付的头记录。交付明细独立于订单行累计值保存。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SalesDelivery {
    pub id: DocumentId,
    pub tenant_id: TenantId,
    pub organization_id: crate::domain::ids::OrganizationId,
    pub sales_order_id: DocumentId,
    pub document_no: String,
    pub customer_id: PartnerId,
    pub warehouse_id: WarehouseId,
    pub delivered_at: String,
    pub idempotency_key: String,
    /// 出库单版本；交付明细退货等变化同步推进头版本。
    pub version: i64,
}

/// 一次交付的库存/成本/成交价快照；退货只能引用这种真实交付明细。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SalesDeliveryLine {
    pub id: DocumentId,
    pub tenant_id: TenantId,
    pub delivery_id: DocumentId,
    pub sales_order_id: DocumentId,
    pub sales_order_line_id: DocumentId,
    pub line_no: i32,
    pub sku_id: SkuId,
    pub warehouse_id: WarehouseId,
    /// 原出库盘号；非盘号商品为 None。
    pub reel_id: Option<ReelId>,
    pub lot_code: Option<String>,
    pub delivered_qty: crate::domain::quantity::Meters,
    pub loss_qty: crate::domain::quantity::Meters,
    pub unit_cost: Money,
    pub cost_amount: Money,
    /// 原订单行成交单价快照，不受后续改价影响。
    pub unit_price: Money,
    /// 本次交付实际形成的应收金额（累计差额过账后的精确值）。
    pub sales_amount: Money,
    pub quality_status: String,
    pub source_ledger_line_no: i32,
    pub receivable_document_id: Option<DocumentId>,
    pub returned_qty: crate::domain::quantity::Meters,
    pub returned_cost: Money,
    pub returned_credit: Money,
}

impl SalesDeliveryLine {
    pub fn remaining_returnable(&self) -> Decimal {
        self.delivered_qty.value() - self.returned_qty.value()
    }
}

/// 销售退货状态。posted 表示已进入待检/隔离桶；质量处置由后续流程接续。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SalesReturnStatus {
    Draft,
    Approved,
    Posted,
    Released,
    Restocked,
    Rejected,
    Scrapped,
    ReturnedToCustomer,
    Cancelled,
}

impl SalesReturnStatus {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Approved => "approved",
            Self::Posted => "posted",
            Self::Released => "released",
            Self::Restocked => "restocked",
            Self::Rejected => "rejected",
            Self::Scrapped => "scrapped",
            Self::ReturnedToCustomer => "returned_to_customer",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "draft" => Some(Self::Draft),
            "approved" => Some(Self::Approved),
            "posted" => Some(Self::Posted),
            "released" => Some(Self::Released),
            "restocked" => Some(Self::Restocked),
            "rejected" => Some(Self::Rejected),
            "scrapped" => Some(Self::Scrapped),
            "returned_to_customer" => Some(Self::ReturnedToCustomer),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }
}

/// 销售退货单头。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SalesReturn {
    pub id: DocumentId,
    pub tenant_id: TenantId,
    pub organization_id: crate::domain::ids::OrganizationId,
    pub document_no: String,
    pub customer_id: PartnerId,
    pub warehouse_id: WarehouseId,
    pub document_date: String,
    pub status: SalesReturnStatus,
    pub note: Option<String>,
    pub version: i64,
    pub posted_at: Option<String>,
    pub rejected_at: Option<String>,
    pub cancelled_at: Option<String>,
}

/// 新建退货行：只接受原交付明细，SKU/仓库/盘号/成本/价均从原交付快照派生。
#[derive(Debug, Clone)]
pub struct NewSalesReturnLine {
    pub delivery_line_id: DocumentId,
    pub return_qty: Decimal,
    pub reason: String,
}

/// 销售退货行。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SalesReturnLine {
    pub id: DocumentId,
    pub tenant_id: TenantId,
    pub sales_return_id: DocumentId,
    pub line_no: i32,
    pub delivery_line_id: DocumentId,
    pub sales_order_id: DocumentId,
    pub sales_order_line_id: DocumentId,
    pub sku_id: SkuId,
    pub warehouse_id: WarehouseId,
    /// 原交付盘号；实际待检入库使用 returned_reel_id 标识明确子盘。
    pub reel_id: Option<ReelId>,
    pub return_qty: crate::domain::quantity::Meters,
    pub original_unit_cost: Money,
    pub cost_amount: Money,
    pub original_unit_price: Money,
    pub credit_amount: Money,
    pub reason: String,
    pub returned_reel_id: Option<ReelId>,
    pub ledger_entry_id: Option<DocumentId>,
}

/// 退货生成的 AR 贷项/冲销凭证。金额为正，冲减原应收敞口。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SalesReturnCredit {
    pub id: DocumentId,
    pub tenant_id: TenantId,
    pub organization_id: crate::domain::ids::OrganizationId,
    pub sales_return_id: DocumentId,
    pub sales_return_line_id: DocumentId,
    pub original_receivable_id: DocumentId,
    pub customer_id: PartnerId,
    pub document_no: String,
    pub amount: Money,
    pub original_unit_price: Money,
    pub status: String,
    pub created_at: String,
}

/// 0011 兼容迁移审计：旧版本只有订单行累计交付，无法可靠还原真实交付明细。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegacySalesDeliveryAudit {
    pub id: DocumentId,
    pub tenant_id: TenantId,
    pub sales_order_id: DocumentId,
    pub sales_order_line_id: DocumentId,
    pub delivered_qty: crate::domain::quantity::Meters,
    pub reason: String,
    pub migrated_at: String,
}

impl SalesReturn {
    pub fn approve(&mut self) -> Result<(), DomainError> {
        if self.status != SalesReturnStatus::Draft {
            return Err(DomainError::BalanceInvariant(format!(
                "销售退货 {} 只有草稿可以审批（当前 {}）",
                self.document_no,
                self.status.as_code()
            )));
        }
        self.status = SalesReturnStatus::Approved;
        self.version += 1;
        Ok(())
    }

    pub fn reject(&mut self, now: String) -> Result<(), DomainError> {
        if !matches!(
            self.status,
            SalesReturnStatus::Draft | SalesReturnStatus::Approved
        ) {
            return Err(DomainError::BalanceInvariant(format!(
                "销售退货 {} 当前状态不能拒收（{}）",
                self.document_no,
                self.status.as_code()
            )));
        }
        self.status = SalesReturnStatus::Rejected;
        self.rejected_at = Some(now);
        self.version += 1;
        Ok(())
    }

    pub fn cancel(&mut self, now: String) -> Result<(), DomainError> {
        if !matches!(
            self.status,
            SalesReturnStatus::Draft | SalesReturnStatus::Approved
        ) {
            return Err(DomainError::BalanceInvariant(format!(
                "销售退货 {} 当前状态不能取消（{}）",
                self.document_no,
                self.status.as_code()
            )));
        }
        self.status = SalesReturnStatus::Cancelled;
        self.cancelled_at = Some(now);
        self.version += 1;
        Ok(())
    }

    pub fn post(&mut self, now: String) -> Result<(), DomainError> {
        if self.status != SalesReturnStatus::Approved {
            return Err(DomainError::BalanceInvariant(format!(
                "销售退货 {} 只有已审批状态可以过账（当前 {}）",
                self.document_no,
                self.status.as_code()
            )));
        }
        self.status = SalesReturnStatus::Posted;
        self.posted_at = Some(now);
        self.version += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::ids::new_id;

    fn order(status: SalesOrderStatus, approval_status: ApprovalStatus) -> SalesOrder {
        SalesOrder {
            id: new_id(),
            tenant_id: new_id(),
            organization_id: new_id(),
            document_no: "SO-TEST".into(),
            customer_id: new_id(),
            warehouse_id: new_id(),
            owner_user_id: None,
            team_id: None,
            document_date: "2026-11-25".into(),
            status,
            approval_status,
            note: None,
            version: 1,
        }
    }

    #[test]
    fn delivery_requires_both_deliverable_status_and_passed_approval() {
        for approval in [ApprovalStatus::NotRequired, ApprovalStatus::Approved] {
            let mut confirmed = order(SalesOrderStatus::Confirmed, approval);
            assert!(confirmed.ensure_deliverable().is_ok());
            assert!(confirmed.advance_on_deliver(true).is_ok());
            assert_eq!(confirmed.status, SalesOrderStatus::Delivered);
        }

        for approval in [ApprovalStatus::Pending, ApprovalStatus::Rejected] {
            let mut confirmed = order(SalesOrderStatus::Confirmed, approval);
            let error = confirmed.advance_on_deliver(true).unwrap_err();
            assert!(error.to_string().contains("审批未通过"));
            assert_eq!(confirmed.status, SalesOrderStatus::Confirmed);
            assert_eq!(confirmed.version, 1);
        }
    }

    #[test]
    fn allocation_status_codes_round_trip_and_allocated_orders_deliver() {
        for status in [
            SalesOrderStatus::PartiallyAllocated,
            SalesOrderStatus::Allocated,
        ] {
            assert_eq!(SalesOrderStatus::from_code(status.as_code()), Some(status));
            let mut allocated = order(status, ApprovalStatus::Approved);
            assert!(allocated.ensure_deliverable().is_ok());
            allocated.advance_on_deliver(false).unwrap();
            assert_eq!(allocated.status, SalesOrderStatus::PartiallyDelivered);
        }
        assert_eq!(SalesOrderStatus::from_code("unknown"), None);
    }

    #[test]
    fn reservation_change_recomputes_allocation_and_delivery_takes_priority() {
        let mut confirmed = order(SalesOrderStatus::Confirmed, ApprovalStatus::NotRequired);
        confirmed
            .advance_after_reservation_change(Decimal::from(10), Decimal::from(4), Decimal::ZERO)
            .unwrap();
        assert_eq!(confirmed.status, SalesOrderStatus::PartiallyAllocated);
        confirmed
            .advance_after_reservation_change(Decimal::from(10), Decimal::from(10), Decimal::ZERO)
            .unwrap();
        assert_eq!(confirmed.status, SalesOrderStatus::Allocated);
        confirmed
            .advance_after_reservation_change(Decimal::from(10), Decimal::ZERO, Decimal::ZERO)
            .unwrap();
        assert_eq!(confirmed.status, SalesOrderStatus::Confirmed);
        confirmed
            .advance_after_reservation_change(Decimal::from(6), Decimal::from(3), Decimal::from(4))
            .unwrap();
        assert_eq!(confirmed.status, SalesOrderStatus::PartiallyDelivered);
        let version = confirmed.version;
        assert!(confirmed
            .advance_after_reservation_change(Decimal::from(6), Decimal::from(7), Decimal::from(4))
            .is_err());
        assert_eq!(confirmed.version, version);
    }

    #[test]
    fn confirmed_orders_can_cancel_or_close_but_delivered_orders_cannot() {
        for status in [
            SalesOrderStatus::Draft,
            SalesOrderStatus::Confirmed,
            SalesOrderStatus::PartiallyAllocated,
            SalesOrderStatus::Allocated,
            SalesOrderStatus::PartiallyDelivered,
        ] {
            let mut cancellable = order(status, ApprovalStatus::NotRequired);
            cancellable.cancel().unwrap();
            assert_eq!(cancellable.status, SalesOrderStatus::Cancelled);
        }
        for status in [
            SalesOrderStatus::Confirmed,
            SalesOrderStatus::PartiallyAllocated,
            SalesOrderStatus::Allocated,
            SalesOrderStatus::PartiallyDelivered,
        ] {
            let mut closable = order(status, ApprovalStatus::NotRequired);
            closable.close().unwrap();
            assert_eq!(closable.status, SalesOrderStatus::Closed);
        }
        for status in [SalesOrderStatus::Delivered, SalesOrderStatus::Closed] {
            let mut terminal = order(status, ApprovalStatus::NotRequired);
            assert!(terminal.cancel().is_err());
            assert!(terminal.close().is_err());
            assert_eq!(terminal.version, 1);
        }
    }

    #[test]
    fn sales_return_transitions_and_codes_are_explicit() {
        let mut returned = SalesReturn {
            id: new_id(),
            tenant_id: new_id(),
            organization_id: new_id(),
            document_no: "SR-TEST".into(),
            customer_id: new_id(),
            warehouse_id: new_id(),
            document_date: "2026-11-25".into(),
            status: SalesReturnStatus::Draft,
            note: None,
            version: 1,
            posted_at: None,
            rejected_at: None,
            cancelled_at: None,
        };
        assert!(returned.post("now".into()).is_err());
        returned.approve().unwrap();
        returned.post("now".into()).unwrap();
        assert_eq!(returned.status, SalesReturnStatus::Posted);
        assert!(returned.post("later".into()).is_err());
        assert!(returned.cancel("later".into()).is_err());
        assert_eq!(returned.version, 3);

        let mut rejected = SalesReturn {
            status: SalesReturnStatus::Approved,
            version: 1,
            ..returned
        };
        rejected.reject("now".into()).unwrap();
        assert_eq!(rejected.status, SalesReturnStatus::Rejected);
        assert!(rejected.post("later".into()).is_err());

        for status in [
            SalesReturnStatus::Draft,
            SalesReturnStatus::Approved,
            SalesReturnStatus::Posted,
            SalesReturnStatus::Released,
            SalesReturnStatus::Restocked,
            SalesReturnStatus::Rejected,
            SalesReturnStatus::Scrapped,
            SalesReturnStatus::ReturnedToCustomer,
            SalesReturnStatus::Cancelled,
        ] {
            assert_eq!(SalesReturnStatus::from_code(status.as_code()), Some(status));
        }
    }
}
