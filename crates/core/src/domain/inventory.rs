//! 库存账：只追加的库存流水 + 可以随时重算的余额（规格 8.3、22.5、24.1、24.3）。

use crate::domain::ids::{DocumentId, OrganizationId, ReelId, SkuId, TenantId, WarehouseId};
use crate::domain::location::WarehouseLocationId;
use crate::domain::quantity::Money;
use crate::domain::DomainError;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

/// 库存变化来自哪类单据。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceDocumentType {
    PurchaseReceipt,
    /// 采购退货：冲减原收货形成的库存成本层。
    PurchaseReturn,
    SalesIssue,
    /// 预留引用的销售订单（销售单据完整建模前的占位单据号）。
    SalesOrder,
    StockAdjustment,
    /// 同组织内即时移库。
    StockTransfer,
    /// 仓库调拨单及其在途库存。
    TransferOrder,
    /// 同仓盘号移库单。
    ReelLocationMove,
    /// 盘号冻结 / 解冻等状态操作。
    ReelStatusChange,
    /// 经审批的受控期初库存建账。
    OpeningBalance,
}

impl SourceDocumentType {
    pub fn as_code(self) -> &'static str {
        match self {
            SourceDocumentType::PurchaseReceipt => "purchase_receipt",
            SourceDocumentType::PurchaseReturn => "purchase_return",
            SourceDocumentType::SalesIssue => "sales_issue",
            SourceDocumentType::SalesOrder => "sales_order",
            SourceDocumentType::StockAdjustment => "stock_adjustment",
            SourceDocumentType::StockTransfer => "stock_transfer",
            SourceDocumentType::TransferOrder => "transfer_order",
            SourceDocumentType::ReelLocationMove => "reel_location_move",
            SourceDocumentType::ReelStatusChange => "reel_status_change",
            SourceDocumentType::OpeningBalance => "opening_balance",
        }
    }

    pub fn from_code(code: &str) -> Option<SourceDocumentType> {
        match code {
            "purchase_receipt" => Some(SourceDocumentType::PurchaseReceipt),
            "purchase_return" => Some(SourceDocumentType::PurchaseReturn),
            "sales_issue" => Some(SourceDocumentType::SalesIssue),
            "sales_order" => Some(SourceDocumentType::SalesOrder),
            "stock_adjustment" => Some(SourceDocumentType::StockAdjustment),
            "stock_transfer" => Some(SourceDocumentType::StockTransfer),
            "transfer_order" => Some(SourceDocumentType::TransferOrder),
            "reel_location_move" => Some(SourceDocumentType::ReelLocationMove),
            "reel_status_change" => Some(SourceDocumentType::ReelStatusChange),
            "opening_balance" => Some(SourceDocumentType::OpeningBalance),
            _ => None,
        }
    }
}

/// 库存变化的种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MovementKind {
    /// 采购入库新盘。
    ReceiveReel,
    /// 采购退货：按原收货成本冲减库存。
    PurchaseReturn,
    /// 零切交付给客户的长度。
    CutIssue,
    /// 零切的端头/锯缝损耗。
    CutLoss,
    /// 整盘出库。
    WholeReelIssue,
    /// 非盘号商品按数量出库。
    QuantityIssue,
    /// 盘点调整（盘盈 / 盘亏）。
    StockAdjustment,
    /// 同组织即时移库：来源仓出。
    TransferOut,
    /// 同组织即时移库：目的仓入。
    TransferIn,
    /// 冻结不可用数量；在库数量和成本不变。
    StockFreeze,
    /// 解冻恢复可用数量；在库数量和成本不变。
    StockUnfreeze,
    /// 调拨差异关闭：从未收在途桶冲销报损。
    TransferLoss,
    /// 受控期初库存建账。
    OpeningBalance,
}

impl MovementKind {
    pub fn as_code(self) -> &'static str {
        match self {
            MovementKind::ReceiveReel => "receive_reel",
            MovementKind::PurchaseReturn => "purchase_return",
            MovementKind::CutIssue => "cut_issue",
            MovementKind::CutLoss => "cut_loss",
            MovementKind::WholeReelIssue => "whole_reel_issue",
            MovementKind::QuantityIssue => "quantity_issue",
            MovementKind::StockAdjustment => "stock_adjustment",
            MovementKind::TransferOut => "transfer_out",
            MovementKind::TransferIn => "transfer_in",
            MovementKind::StockFreeze => "stock_freeze",
            MovementKind::StockUnfreeze => "stock_unfreeze",
            MovementKind::TransferLoss => "transfer_loss",
            MovementKind::OpeningBalance => "opening_balance",
        }
    }

    pub fn from_code(code: &str) -> Option<MovementKind> {
        match code {
            "receive_reel" => Some(MovementKind::ReceiveReel),
            "purchase_return" => Some(MovementKind::PurchaseReturn),
            "cut_issue" => Some(MovementKind::CutIssue),
            "cut_loss" => Some(MovementKind::CutLoss),
            "whole_reel_issue" => Some(MovementKind::WholeReelIssue),
            "quantity_issue" => Some(MovementKind::QuantityIssue),
            "stock_adjustment" => Some(MovementKind::StockAdjustment),
            "transfer_out" => Some(MovementKind::TransferOut),
            "transfer_in" => Some(MovementKind::TransferIn),
            "stock_freeze" => Some(MovementKind::StockFreeze),
            "stock_unfreeze" => Some(MovementKind::StockUnfreeze),
            "transfer_loss" => Some(MovementKind::TransferLoss),
            "opening_balance" => Some(MovementKind::OpeningBalance),
            _ => None,
        }
    }
}

/// 来源单据：哪类单据、哪一张。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SourceRef {
    pub doc_type: SourceDocumentType,
    pub doc_id: DocumentId,
}

/// 余额按这些维度分别记账：组织 + 仓库 + 库位 + 商品 + 盘号 + 批次 + 质量状态。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BalanceKey {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub warehouse_id: WarehouseId,
    pub location_id: Option<WarehouseLocationId>,
    pub sku_id: SkuId,
    pub reel_id: Option<ReelId>,
    pub lot_code: Option<String>,
    pub quality_status: String,
}

impl BalanceKey {
    /// 把所有维度拼成一个字符串，作为数据库里的唯一键。
    /// 没有盘号/批次/库位的位置留空，这样两种数据库对 NULL 的不同处理不会造成重复余额行。
    /// 普通仓位的键保持历史格式并在末尾追加库位；在途键增加 `t=1|`，库位始终为空。
    pub fn dimension_key(&self) -> String {
        let reel = match self.reel_id {
            Some(id) => id.to_string(),
            None => String::new(),
        };
        let lot = match &self.lot_code {
            Some(code) => code.clone(),
            None => String::new(),
        };
        let location = match self.location_id {
            Some(id) => id.to_string(),
            None => String::new(),
        };
        let location = if self.is_in_transit() {
            format!(
                "t=1|o={}|w=|s={}|r={}|l={}|q={}|p={}",
                self.organization_id, self.sku_id, reel, lot, self.quality_status, location
            )
        } else {
            format!(
                "o={}|w={}|s={}|r={}|l={}|q={}|p={}",
                self.organization_id,
                self.warehouse_id,
                self.sku_id,
                reel,
                lot,
                self.quality_status,
                location
            )
        };
        location
    }

    /// 在途不是仓库。用 nil 仓库 ID 作为领域标记，存储层把它写成 NULL 仓库 +
    /// `in_transit = true`，不会创建或伪装可用仓。普通 `BalanceKey` 的序列化格式不变。
    pub fn is_in_transit(&self) -> bool {
        self.warehouse_id.is_nil()
    }

    pub fn in_transit(
        tenant_id: TenantId,
        organization_id: OrganizationId,
        sku_id: SkuId,
        reel_id: Option<ReelId>,
        lot_code: Option<String>,
        quality_status: String,
    ) -> BalanceKey {
        BalanceKey {
            tenant_id,
            organization_id,
            warehouse_id: Uuid::nil(),
            location_id: None,
            sku_id,
            reel_id,
            lot_code,
            quality_status,
        }
    }
}

/// 调拨单状态。`shipped` 表示已签发，`in_transit` 表示运输责任已确认；
/// 两者都允许按行收货，避免运输回执成为库存过账的前置条件。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferOrderStatus {
    Draft,
    Submitted,
    Approved,
    Shipped,
    InTransit,
    PartiallyReceived,
    Received,
    Closed,
    Cancelled,
}

impl TransferOrderStatus {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Submitted => "submitted",
            Self::Approved => "approved",
            Self::Shipped => "shipped",
            Self::InTransit => "in_transit",
            Self::PartiallyReceived => "partially_received",
            Self::Received => "received",
            Self::Closed => "closed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "draft" => Some(Self::Draft),
            "submitted" => Some(Self::Submitted),
            "approved" => Some(Self::Approved),
            "shipped" => Some(Self::Shipped),
            "in_transit" => Some(Self::InTransit),
            "partially_received" => Some(Self::PartiallyReceived),
            "received" => Some(Self::Received),
            "closed" => Some(Self::Closed),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }

    pub fn can_receive(self) -> bool {
        matches!(
            self,
            Self::Shipped | Self::InTransit | Self::PartiallyReceived
        )
    }
}

/// 仓库调拨单头。所有时间戳使用 RFC3339 字符串，和现有单据领域保持一致。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferOrder {
    pub id: DocumentId,
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub document_no: String,
    pub from_warehouse_id: WarehouseId,
    pub to_warehouse_id: WarehouseId,
    pub status: TransferOrderStatus,
    pub note: Option<String>,
    pub version: i64,
    pub created_at: String,
    pub updated_at: String,
    pub shipped_at: Option<String>,
    pub received_at: Option<String>,
    pub closed_at: Option<String>,
    pub cancelled_at: Option<String>,
    pub difference_reason: Option<String>,
    pub difference_approved_by: Option<crate::domain::ids::UserId>,
}

impl TransferOrder {
    pub fn submit(&mut self) -> Result<(), DomainError> {
        self.require_status(TransferOrderStatus::Draft, "提交")?;
        self.status = TransferOrderStatus::Submitted;
        self.version += 1;
        Ok(())
    }

    pub fn approve(&mut self) -> Result<(), DomainError> {
        self.require_status(TransferOrderStatus::Submitted, "审批")?;
        self.status = TransferOrderStatus::Approved;
        self.version += 1;
        Ok(())
    }

    pub fn ship(&mut self) -> Result<(), DomainError> {
        self.require_status(TransferOrderStatus::Approved, "发出")?;
        self.status = TransferOrderStatus::Shipped;
        self.version += 1;
        Ok(())
    }

    pub fn mark_in_transit(&mut self) -> Result<(), DomainError> {
        self.require_status(TransferOrderStatus::Shipped, "确认在途")?;
        self.status = TransferOrderStatus::InTransit;
        self.version += 1;
        Ok(())
    }

    pub fn advance_on_receive(&mut self, all_received: bool) -> Result<(), DomainError> {
        if !self.status.can_receive() {
            return Err(DomainError::BalanceInvariant(format!(
                "调拨单 {} 当前状态 {} 不允许收货",
                self.document_no,
                self.status.as_code()
            )));
        }
        self.status = if all_received {
            TransferOrderStatus::Received
        } else {
            TransferOrderStatus::PartiallyReceived
        };
        self.version += 1;
        Ok(())
    }

    pub fn close(&mut self) -> Result<(), DomainError> {
        if !matches!(
            self.status,
            TransferOrderStatus::Shipped
                | TransferOrderStatus::InTransit
                | TransferOrderStatus::PartiallyReceived
                | TransferOrderStatus::Received
        ) {
            return Err(DomainError::BalanceInvariant(format!(
                "调拨单 {} 当前状态 {} 不允许关闭",
                self.document_no,
                self.status.as_code()
            )));
        }
        self.status = TransferOrderStatus::Closed;
        self.version += 1;
        Ok(())
    }

    pub fn cancel(&mut self) -> Result<(), DomainError> {
        self.require_status(TransferOrderStatus::Draft, "取消")?;
        self.status = TransferOrderStatus::Cancelled;
        self.version += 1;
        Ok(())
    }

    fn require_status(
        &self,
        expected: TransferOrderStatus,
        action: &str,
    ) -> Result<(), DomainError> {
        if self.status != expected {
            return Err(DomainError::BalanceInvariant(format!(
                "调拨单 {} 只有 {} 可以{action}（当前 {}）",
                self.document_no,
                expected.as_code(),
                self.status.as_code()
            )));
        }
        Ok(())
    }
}

/// 新建调拨行。盘号行的 `quantity` 是计划值，发出时以盘号剩余长度为准；
/// 非盘号行的 `quantity` 是实际发量，`unit_cost_value` 是该批数量成本快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewTransferOrderLine {
    pub line_no: i32,
    pub sku_id: SkuId,
    pub reel_id: Option<ReelId>,
    pub lot_code: Option<String>,
    pub quality_status: crate::domain::reel::QualityStatus,
    pub quantity: Decimal,
    pub unit_cost_value: Decimal,
}

/// 调拨行。整盘行只能一次收完；非盘号行可按数量分批收取。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferOrderLine {
    pub id: DocumentId,
    pub tenant_id: TenantId,
    pub transfer_order_id: DocumentId,
    pub line_no: i32,
    pub sku_id: SkuId,
    pub sku_code_snapshot: String,
    pub base_unit_code: String,
    pub reel_id: Option<ReelId>,
    pub lot_code: Option<String>,
    pub quality_status: crate::domain::reel::QualityStatus,
    pub planned_qty: Decimal,
    /// 非盘号行的单位成本快照；整盘行发出时使用盘号剩余成本。
    pub unit_cost_value: Money,
    pub shipped_qty: Decimal,
    pub received_qty: Decimal,
    pub shipped_cost_value: Money,
    pub received_cost_value: Money,
    /// 差异关闭经审批后按报损冲销的数量/成本。
    pub difference_qty: Decimal,
    pub difference_cost_value: Money,
    /// 随在途桶搬迁的冻结数量；预留桶不允许进入调拨。
    pub blocked_qty: Decimal,
    pub version: i64,
}

impl TransferOrderLine {
    pub fn remaining_in_transit(&self) -> Decimal {
        self.shipped_qty - self.received_qty - self.difference_qty
    }

    pub fn remaining_cost(&self) -> Money {
        self.shipped_cost_value - self.received_cost_value - self.difference_cost_value
    }

    pub fn record_shipment(
        &mut self,
        quantity: Decimal,
        cost: Money,
        blocked: Decimal,
    ) -> Result<(), DomainError> {
        if !self.shipped_qty.is_zero() || quantity <= Decimal::ZERO {
            return Err(DomainError::BalanceInvariant(
                "调拨行不能重复发出或发零数量".into(),
            ));
        }
        self.shipped_qty = quantity.normalize();
        self.shipped_cost_value = cost;
        self.blocked_qty = blocked.normalize();
        self.version += 1;
        Ok(())
    }

    pub fn record_receipt(&mut self, quantity: Decimal, cost: Money) -> Result<(), DomainError> {
        if quantity <= Decimal::ZERO || quantity > self.remaining_in_transit() {
            return Err(DomainError::BalanceInvariant(format!(
                "调拨行 {} 实收 {quantity} 超过剩余在途 {}",
                self.line_no,
                self.remaining_in_transit()
            )));
        }
        if self.reel_id.is_some() && quantity != self.shipped_qty {
            return Err(DomainError::BalanceInvariant(format!(
                "整盘调拨行 {} 不允许拆分收货",
                self.line_no
            )));
        }
        self.received_qty += quantity;
        self.received_cost_value = self.received_cost_value + cost;
        self.version += 1;
        Ok(())
    }

    pub fn record_difference(&mut self, quantity: Decimal, cost: Money) -> Result<(), DomainError> {
        if quantity <= Decimal::ZERO || quantity > self.remaining_in_transit() {
            return Err(DomainError::BalanceInvariant(format!(
                "调拨行 {} 差异数量 {quantity} 超过剩余在途 {}",
                self.line_no,
                self.remaining_in_transit()
            )));
        }
        self.difference_qty += quantity;
        self.difference_cost_value = self.difference_cost_value + cost;
        self.version += 1;
        Ok(())
    }
}

/// 某个维度上的库存余额。可用数量由公式计算，不单独保存。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InventoryBalance {
    pub key: BalanceKey,
    /// 在库数量。
    pub on_hand: Decimal,
    /// 已预留数量。
    pub reserved: Decimal,
    /// 冻结数量（待检、质量异常等）。
    pub blocked: Decimal,
    pub version: i64,
}

impl InventoryBalance {
    /// 这个维度还没有任何库存时的空余额。
    pub fn empty(key: BalanceKey) -> InventoryBalance {
        InventoryBalance {
            key,
            on_hand: Decimal::ZERO,
            reserved: Decimal::ZERO,
            blocked: Decimal::ZERO,
            version: 0,
        }
    }

    /// 可用数量 = 在库 - 预留 - 冻结。
    pub fn available(&self) -> Decimal {
        self.on_hand - self.reserved - self.blocked
    }

    /// 增减在库数量；默认不允许出现负库存。
    pub fn apply(&mut self, quantity_delta: Decimal) -> Result<(), DomainError> {
        let is_outbound = quantity_delta < Decimal::ZERO;
        if is_outbound && -quantity_delta > self.available() {
            return Err(DomainError::StockInsufficient {
                available: self.available().normalize().to_string(),
                required: (-quantity_delta).normalize().to_string(),
            });
        }
        self.on_hand = (self.on_hand + quantity_delta).normalize();
        self.check()
    }

    /// 检查余额是否自洽：各数量非负，且 预留 + 冻结 <= 在库。
    pub fn check(&self) -> Result<(), DomainError> {
        let has_negative = self.on_hand < Decimal::ZERO
            || self.reserved < Decimal::ZERO
            || self.blocked < Decimal::ZERO;
        let over_allocated = self.reserved + self.blocked > self.on_hand;
        if has_negative || over_allocated {
            return Err(DomainError::BalanceInvariant(format!(
                "{}: 在库={} 预留={} 冻结={}",
                self.key.dimension_key(),
                self.on_hand,
                self.reserved,
                self.blocked
            )));
        }
        Ok(())
    }
}

/// 一条库存流水。写入后不能修改或删除，更正只能再写一条反向流水。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerEntry {
    pub id: Uuid,
    pub key: BalanceKey,
    pub source: SourceRef,
    /// 同一张单据里的第几行。
    pub line_no: i32,
    pub kind: MovementKind,
    /// 数量变化（入库为正，出库为负）。电缆的基本单位是米。
    pub quantity_delta: Decimal,
    pub base_unit_code: String,
    /// 成本变化（入库为正，出库为负）。
    pub cost_delta: Money,
    /// 冻结桶变化；移库时随桶一起搬迁，冻结/解冻时单独变化。
    /// 与数量变化分开，避免把预留或冻结重复计为出库。
    #[serde(default)]
    pub blocked_delta: Decimal,
    pub correlation_id: Uuid,
    #[serde(with = "time::serde::rfc3339")]
    pub effective_at: OffsetDateTime,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::ids::new_id;

    #[test]
    fn balance_keys_include_location_and_keep_transit_unlocated() {
        let tenant_id = new_id();
        let organization_id = new_id();
        let warehouse_id = new_id();
        let location_id = new_id();
        let sku_id = new_id();
        let mut key = BalanceKey {
            tenant_id,
            organization_id,
            warehouse_id,
            location_id: Some(location_id),
            sku_id,
            reel_id: None,
            lot_code: None,
            quality_status: "released".into(),
        };
        assert!(key.dimension_key().ends_with(&format!("|p={location_id}")));
        key.location_id = None;
        assert!(key.dimension_key().ends_with("|p="));
        let transit = BalanceKey::in_transit(
            tenant_id,
            organization_id,
            sku_id,
            None,
            None,
            "released".into(),
        );
        assert!(transit.dimension_key().starts_with("t=1|"));
        assert!(transit.dimension_key().ends_with("|p="));
        assert!(SourceDocumentType::from_code("reel_location_move")
            .is_some_and(|source| source == SourceDocumentType::ReelLocationMove));
    }
}
