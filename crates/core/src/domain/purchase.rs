//! 采购单据：采购订单 + 收货单（规格 3.6、23.1、23.2）。
//!
//! 状态机（23.1）：draft → confirmed → partially_received → completed；
//! draft 可以取消；confirmed/partially_received 可以关闭。
//! 收货过账走 InventoryService（同一过账入口，24.1），本模块不直接写库存。

use crate::domain::ids::{
    new_id, DocumentId, OrganizationId, PartnerId, ReelId, SkuId, TenantId, WarehouseId,
};
use crate::domain::quantity::{Meters, Money};
use crate::domain::reel::QualityStatus;
use crate::domain::DomainError;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// 采购订单状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PurchaseOrderStatus {
    Draft,
    Confirmed,
    PartiallyReceived,
    Completed,
    Closed,
    Cancelled,
}

impl PurchaseOrderStatus {
    pub fn as_code(self) -> &'static str {
        match self {
            PurchaseOrderStatus::Draft => "draft",
            PurchaseOrderStatus::Confirmed => "confirmed",
            PurchaseOrderStatus::PartiallyReceived => "partially_received",
            PurchaseOrderStatus::Completed => "completed",
            PurchaseOrderStatus::Closed => "closed",
            PurchaseOrderStatus::Cancelled => "cancelled",
        }
    }

    pub fn from_code(code: &str) -> Option<PurchaseOrderStatus> {
        match code {
            "draft" => Some(PurchaseOrderStatus::Draft),
            "confirmed" => Some(PurchaseOrderStatus::Confirmed),
            "partially_received" => Some(PurchaseOrderStatus::PartiallyReceived),
            "completed" => Some(PurchaseOrderStatus::Completed),
            "closed" => Some(PurchaseOrderStatus::Closed),
            "cancelled" => Some(PurchaseOrderStatus::Cancelled),
            _ => None,
        }
    }

    /// 能否过账收货。
    pub fn is_receivable(self) -> bool {
        matches!(
            self,
            PurchaseOrderStatus::Confirmed | PurchaseOrderStatus::PartiallyReceived
        )
    }
}

/// 采购订单头。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PurchaseOrder {
    pub id: DocumentId,
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub document_no: String,
    pub supplier_id: PartnerId,
    pub warehouse_id: WarehouseId,
    /// 单据日期（YYYY-MM-DD）。
    pub document_date: String,
    pub status: PurchaseOrderStatus,
    pub note: Option<String>,
    pub version: i64,
}

/// 采购订单行（盘号管理商品：订购盘数 × 每盘预计长度 × 每盘成本）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PurchaseOrderLine {
    pub id: DocumentId,
    pub tenant_id: TenantId,
    pub purchase_order_id: DocumentId,
    pub line_no: i32,
    pub sku_id: SkuId,
    /// 建单时的商品编码/名称快照（商品改名不影响历史单据）。
    pub sku_code_snapshot: String,
    pub name_snapshot: String,
    pub base_unit_code: String,
    pub reel_count: u32,
    /// 每盘预计长度（米）。
    pub expected_length: crate::domain::quantity::Meters,
    /// 每盘采购成本。
    pub unit_cost: Money,
    /// 已收货盘数。
    pub received_reels: u32,
}

/// 采购订单状态推进（23.1）。非法流转返回错误。
impl PurchaseOrder {
    pub fn confirm(&mut self) -> Result<(), DomainError> {
        if self.status != PurchaseOrderStatus::Draft {
            return Err(DomainError::BalanceInvariant(format!(
                "采购订单 {} 只有草稿可以确认（当前 {}）",
                self.document_no,
                self.status.as_code()
            )));
        }
        self.status = PurchaseOrderStatus::Confirmed;
        self.version += 1;
        Ok(())
    }

    pub fn cancel(&mut self) -> Result<(), DomainError> {
        if self.status != PurchaseOrderStatus::Draft {
            return Err(DomainError::BalanceInvariant(format!(
                "采购订单 {} 只有草稿可以取消（当前 {}）",
                self.document_no,
                self.status.as_code()
            )));
        }
        self.status = PurchaseOrderStatus::Cancelled;
        self.version += 1;
        Ok(())
    }

    pub fn close(&mut self) -> Result<(), DomainError> {
        if !matches!(
            self.status,
            PurchaseOrderStatus::Confirmed | PurchaseOrderStatus::PartiallyReceived
        ) {
            return Err(DomainError::BalanceInvariant(format!(
                "采购订单 {} 只有已确认状态可以关闭（当前 {}）",
                self.document_no,
                self.status.as_code()
            )));
        }
        self.status = PurchaseOrderStatus::Closed;
        self.version += 1;
        Ok(())
    }

    /// 收货推进：一行全部收完后由服务调用（在过账事务里）。
    pub fn advance_on_receive(&mut self, all_completed: bool) -> Result<(), DomainError> {
        match self.status {
            PurchaseOrderStatus::Confirmed | PurchaseOrderStatus::PartiallyReceived => {
                self.status = if all_completed {
                    PurchaseOrderStatus::Completed
                } else {
                    PurchaseOrderStatus::PartiallyReceived
                };
                self.version += 1;
                Ok(())
            }
            other => Err(DomainError::BalanceInvariant(format!(
                "采购订单 {} 当前状态不能收货（{}）",
                self.document_no,
                other.as_code()
            ))),
        }
    }
}

/// 收货单状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoodsReceiptStatus {
    Draft,
    Posted,
}

impl GoodsReceiptStatus {
    pub fn as_code(self) -> &'static str {
        match self {
            GoodsReceiptStatus::Draft => "draft",
            GoodsReceiptStatus::Posted => "posted",
        }
    }

    pub fn from_code(code: &str) -> Option<GoodsReceiptStatus> {
        match code {
            "draft" => Some(GoodsReceiptStatus::Draft),
            "posted" => Some(GoodsReceiptStatus::Posted),
            _ => None,
        }
    }
}

/// 收货单头。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoodsReceipt {
    pub id: DocumentId,
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub document_no: String,
    /// 关联的采购订单（可选：现货直收）。
    pub purchase_order_id: Option<DocumentId>,
    pub supplier_id: Option<PartnerId>,
    pub warehouse_id: WarehouseId,
    pub status: GoodsReceiptStatus,
    pub note: Option<String>,
    /// 与存储 created_at 对应的日历日（YYYY-MM-DD）。
    pub document_date: String,
    pub version: i64,
}

/// 收货行：一行 = 一盘（盘号管理商品）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoodsReceiptLine {
    pub id: DocumentId,
    pub tenant_id: TenantId,
    pub goods_receipt_id: DocumentId,
    pub line_no: i32,
    /// 关联的采购订单行（无订单直收为 None）。
    pub purchase_order_line_id: Option<DocumentId>,
    pub sku_id: SkuId,
    pub reel_code: String,
    pub lot_code: Option<String>,
    pub received_length: crate::domain::quantity::Meters,
    pub cost_value: Money,
    pub quality_status: QualityStatus,
}

/// 采购退货状态。提交审批只记录审批请求，批准后才进入 approved。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PurchaseReturnStatus {
    Draft,
    Approved,
    Posted,
    Cancelled,
}

impl PurchaseReturnStatus {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Approved => "approved",
            Self::Posted => "posted",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "draft" => Some(Self::Draft),
            "approved" => Some(Self::Approved),
            "posted" => Some(Self::Posted),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }

    pub fn is_editable(self) -> bool {
        self == Self::Draft
    }
}

/// 采购退货单头。仓库和供应商是原收货快照，不允许跨来源归属。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PurchaseReturn {
    pub id: DocumentId,
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub document_no: String,
    pub supplier_id: Option<PartnerId>,
    pub warehouse_id: WarehouseId,
    pub document_date: String,
    pub status: PurchaseReturnStatus,
    pub note: Option<String>,
    pub version: i64,
    pub approved_at: Option<time::OffsetDateTime>,
    pub posted_at: Option<time::OffsetDateTime>,
    pub cancelled_at: Option<time::OffsetDateTime>,
}

impl PurchaseReturn {
    pub fn new(
        tenant_id: TenantId,
        organization_id: OrganizationId,
        document_no: String,
        supplier_id: Option<PartnerId>,
        warehouse_id: WarehouseId,
        note: Option<String>,
    ) -> Self {
        Self {
            id: new_id(),
            tenant_id,
            organization_id,
            document_no,
            supplier_id,
            warehouse_id,
            document_date: time::OffsetDateTime::now_utc().date().to_string(),
            status: PurchaseReturnStatus::Draft,
            note,
            version: 1,
            approved_at: None,
            posted_at: None,
            cancelled_at: None,
        }
    }

    pub fn approve(&mut self) -> Result<(), DomainError> {
        if self.status != PurchaseReturnStatus::Draft {
            return Err(DomainError::BalanceInvariant(format!(
                "采购退货单 {} 只有草稿可以批准（当前 {}）",
                self.document_no,
                self.status.as_code()
            )));
        }
        self.status = PurchaseReturnStatus::Approved;
        self.approved_at = Some(time::OffsetDateTime::now_utc());
        self.version += 1;
        Ok(())
    }

    pub fn post(&mut self) -> Result<(), DomainError> {
        if self.status != PurchaseReturnStatus::Approved {
            return Err(DomainError::BalanceInvariant(format!(
                "采购退货单 {} 只有已批准状态可以过账（当前 {}）",
                self.document_no,
                self.status.as_code()
            )));
        }
        self.status = PurchaseReturnStatus::Posted;
        self.posted_at = Some(time::OffsetDateTime::now_utc());
        self.version += 1;
        Ok(())
    }

    pub fn cancel(&mut self) -> Result<(), DomainError> {
        if self.status != PurchaseReturnStatus::Draft {
            return Err(DomainError::BalanceInvariant(format!(
                "采购退货单 {} 只有草稿可以取消（当前 {}）",
                self.document_no,
                self.status.as_code()
            )));
        }
        self.status = PurchaseReturnStatus::Cancelled;
        self.cancelled_at = Some(time::OffsetDateTime::now_utc());
        self.version += 1;
        Ok(())
    }
}

/// 采购退货行：SKU、仓库、盘号、质量、单位成本均为原收货快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PurchaseReturnLine {
    pub id: DocumentId,
    pub tenant_id: TenantId,
    pub purchase_return_id: DocumentId,
    pub line_no: i32,
    pub receipt_line_id: DocumentId,
    pub sku_id: SkuId,
    pub warehouse_id: WarehouseId,
    /// 盘号管理商品必填；非盘号商品必须为空。
    pub reel_id: Option<ReelId>,
    pub reel_code_snapshot: Option<String>,
    pub lot_code: Option<String>,
    pub return_qty: Meters,
    /// 原收货总成本 / 原收货数量，保留六位小数。
    pub unit_cost: Money,
    /// 本次冲减成本。多次部分退货按累计数量比例分配，尾差归最后一笔。
    pub cost_value: Money,
    pub quality_status: QualityStatus,
    pub reason: String,
}

impl PurchaseReturnLine {
    pub fn validate(&self) -> Result<(), DomainError> {
        Meters::positive(self.return_qty.value(), "return_qty")?;
        if self.unit_cost.value() < Decimal::ZERO || self.cost_value.value() < Decimal::ZERO {
            return Err(DomainError::Negative {
                field: "purchase_return_cost",
            });
        }
        if self.reason.trim().is_empty() {
            return Err(DomainError::BalanceInvariant("退货原因不能为空".into()));
        }
        Ok(())
    }
}

/// 新建/编辑采购退货的输入行；成本和商品信息只从原收货行派生。
#[derive(Debug, Clone)]
pub struct NewPurchaseReturnLine {
    pub receipt_line_id: DocumentId,
    pub reel_id: Option<ReelId>,
    pub return_qty: Decimal,
    pub reason: String,
}

/// 锁原收货行时返回的完整来源快照，供创建、编辑和过账复用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PurchaseReturnSourceLine {
    pub receipt_id: DocumentId,
    pub receipt_line_id: DocumentId,
    pub receipt_line_no: i32,
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub warehouse_id: WarehouseId,
    pub supplier_id: Option<PartnerId>,
    pub sku_id: SkuId,
    pub base_unit_code: String,
    pub reel_tracked: bool,
    pub reel_code: String,
    pub lot_code: Option<String>,
    pub received_qty: Meters,
    pub returned_qty: Meters,
    pub received_cost: Money,
    /// 已按累计比例冲减的原收货成本，用于尾差守恒。
    pub returned_cost: Money,
    pub unit_cost: Money,
    pub quality_status: QualityStatus,
}

/// 建采购订单的输入行。
#[derive(Debug, Clone)]
pub struct NewPurchaseOrderLine {
    pub sku_id: SkuId,
    pub reel_count: u32,
    pub expected_length: Decimal,
    pub unit_cost: Decimal,
}

/// 建收货单的输入行。
#[derive(Debug, Clone)]
pub struct NewGoodsReceiptLine {
    pub purchase_order_line_id: Option<DocumentId>,
    pub sku_id: SkuId,
    pub reel_code: String,
    pub lot_code: Option<String>,
    pub received_length: Decimal,
    pub cost_value: Decimal,
    pub quality_status: QualityStatus,
}

impl GoodsReceipt {
    pub fn new(
        tenant_id: TenantId,
        organization_id: OrganizationId,
        document_no: String,
        purchase_order_id: Option<DocumentId>,
        supplier_id: Option<PartnerId>,
        warehouse_id: WarehouseId,
        note: Option<String>,
    ) -> GoodsReceipt {
        GoodsReceipt {
            id: new_id(),
            tenant_id,
            organization_id,
            document_no,
            purchase_order_id,
            supplier_id,
            warehouse_id,
            status: GoodsReceiptStatus::Draft,
            note,
            document_date: time::OffsetDateTime::now_utc().date().to_string(),
            version: 1,
        }
    }
}

/// 财务往来单据方向。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinanceDirection {
    /// 应收（销售形成）。
    Receivable,
    /// 应付（采购形成）。
    Payable,
}

impl FinanceDirection {
    pub fn as_code(self) -> &'static str {
        match self {
            FinanceDirection::Receivable => "receivable",
            FinanceDirection::Payable => "payable",
        }
    }

    pub fn from_code(code: &str) -> Option<FinanceDirection> {
        match code {
            "receivable" => Some(FinanceDirection::Receivable),
            "payable" => Some(FinanceDirection::Payable),
            _ => None,
        }
    }
}

/// 财务往来单据：应收/应付（规格 3.12）。收款/核销在财务服务里推进状态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinanceDocument {
    pub id: DocumentId,
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub document_no: String,
    pub direction: FinanceDirection,
    pub partner_id: Option<PartnerId>,
    /// 来源单据（如收货单 / 出库单）。
    pub source_document_type: String,
    pub source_document_id: DocumentId,
    pub amount: Money,
    /// 已结算金额（收付款核销累计）。
    pub settled_amount: Money,
    pub status: FinanceStatus,
    /// 到期日（YYYY-MM-DD），按伙伴账期推算。
    pub due_date: Option<String>,
    pub version: i64,
}

/// 财务单据状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinanceStatus {
    Open,
    PartiallySettled,
    Settled,
    Void,
}

impl FinanceStatus {
    pub fn as_code(self) -> &'static str {
        match self {
            FinanceStatus::Open => "open",
            FinanceStatus::PartiallySettled => "partially_settled",
            FinanceStatus::Settled => "settled",
            FinanceStatus::Void => "void",
        }
    }

    pub fn from_code(code: &str) -> Option<FinanceStatus> {
        match code {
            "open" => Some(FinanceStatus::Open),
            "partially_settled" => Some(FinanceStatus::PartiallySettled),
            "settled" => Some(FinanceStatus::Settled),
            "void" => Some(FinanceStatus::Void),
            _ => None,
        }
    }
}

/// 兼容旧导入路径；收付款及分配实体已归入 finance 领域。
pub use crate::domain::finance::FinancePayment;
