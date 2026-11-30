//! 工作台数据后端抽象：UI 只认这里的 trait，不关心数据在本机 SQLite 还是企业服务器上。
//!
//! - `SoloBackend`：直接调用 cablepilot-core 服务（本机 SQLite）。
//! - `BusinessBackend`：通过 HTTPS 调用 CablePilot Server（Axum API，Bearer 令牌）。
//!
//! 调用方向遵守主规格：UI → 应用层（这里）→ 服务；UI 里不出现 SQL / HTTP 细节。

use async_trait::async_trait;
use cablepilot_core::ai::{AiTool, AiToolRegistry, AiToolResult};
use cablepilot_core::domain::attachment::{Attachment, AttachmentSourceType, AttachmentVisibility};
use cablepilot_core::domain::background::BackgroundJob;
use cablepilot_core::domain::finance::{
    FinanceAgingQuery, FinanceAgingReport, FinancePayment, FinancePaymentResult,
    NewPaymentAllocation, PaymentAllocation,
};
use cablepilot_core::domain::fulfillment::{PickScanCommand, PickScanContent, PickScanEvent};
use cablepilot_core::domain::identity::{
    permission, AuthContext, AuthorizationPolicy, AuthorizationSettings, ManagedUser, Role,
    SessionInfo, UserStatus,
};
use cablepilot_core::domain::ids::{new_id, DocumentId, ReelId, UserId};
use cablepilot_core::domain::import::{
    ImportJob, ImportMapping, ImportRow, ImportStatus, ImportTarget,
};
use cablepilot_core::domain::inventory::{NewTransferOrderLine, TransferOrderLine};
use cablepilot_core::domain::invoice::{
    ExternalInvoiceEventKind, InvoiceHandoffOutcome, InvoiceRequestKind, InvoiceRequestSourceType,
};
use cablepilot_core::domain::location::{
    ReelLocationMove, WarehouseLocation, WarehouseLocationId, WarehouseRack, WarehouseZone,
    WarehouseZoneId, WarehouseZoneTree, WarehouseZoneType,
};
use cablepilot_core::domain::master::{Company, Sku, SkuStatus, UpdateSkuCommand, Warehouse};
use cablepilot_core::domain::opening_stock::OpeningStockBatch;
use cablepilot_core::domain::partner::{BusinessPartner, PartnerContact, PartnerType};
use cablepilot_core::domain::print::{PrintFailure, PrintJob, PrintPrinter, PrintSourceType};
use cablepilot_core::domain::purchase::{
    FinanceDocument, GoodsReceipt, GoodsReceiptLine, NewGoodsReceiptLine, NewPurchaseOrderLine,
    NewPurchaseReturnLine, PurchaseOrder, PurchaseOrderLine, PurchaseReturn, PurchaseReturnLine,
};
use cablepilot_core::domain::quality::{QualityDecision, QualityInspection, ScrapDisposition};
use cablepilot_core::domain::quantity::Money;
use cablepilot_core::domain::quote::{SalesQuote, SalesQuoteLine};
use cablepilot_core::domain::reservation::{ReservationStatus, StockReservation};
use cablepilot_core::domain::sales::{
    DeliveryMode, NewSalesReturnLine, SalesDelivery, SalesDeliveryLine, SalesOrder, SalesOrderLine,
    SalesReturn, SalesReturnLine,
};
use cablepilot_core::domain::shipment::{
    DeliveryException, DeliveryExceptionType, DeliverySignoff, EvidenceLink, ShipmentStatus,
    SignoffLine, TrackingEvent,
};
use cablepilot_core::domain::stock_policy::{
    PurchaseRequestDraft, PurchaseSuggestion, StockAlert, StockAlertStatus, StockPolicy,
};
use cablepilot_core::repository::{
    FulfillmentPlanState, InvoiceEventResult, InvoiceHandoffState, InvoiceRequestState,
    ShipmentState,
};
use cablepilot_core::services::invoice::{
    ApproveInvoiceRequestCommand, CancelInvoiceRequestCommand, CompleteInvoiceHandoffCommand,
    CreateExternalInvoiceCommand, CreateInvoiceRequestCommand, InvoiceHandoffReconciliation,
    InvoiceHandoffReconciliationOutcome, InvoiceRequestDetail, NewInvoiceRequestSource,
    QueueInvoiceHandoffCommand, ReconcileInvoiceHandoffCommand, RecordExternalInvoiceEventCommand,
    RejectInvoiceRequestCommand, StartInvoiceHandoffCommand, SubmitInvoiceRequestCommand,
};
use cablepilot_core::services::location::{
    CreateReelLocationMoveCommand, CreateWarehouseLocationCommand, CreateWarehouseRackCommand,
    CreateWarehouseZoneCommand, PostReelLocationMoveCommand, ReelLocationMoveResult,
    SetWarehouseZoneStatusCommand, UpdateWarehouseZoneCommand,
};
use cablepilot_core::services::opening_stock::{
    CreateOpeningStockCommand, OpeningStockService, OpeningStockState,
    OpeningStockTransitionCommand,
};
use cablepilot_core::services::printing::{PreparePrintCommand, PrintService};
use cablepilot_core::services::purchase::PurchaseReturnPostResult;
use cablepilot_core::services::reel_asset::{
    CreateReelAssetCommand, ReelAssetTransitionCommand, UpdateCompanySettingsCommand,
};
use cablepilot_core::services::shipment::{
    ConfirmSignoffCommand, CreateShipmentCommand, CreateSignoffCommand, LinkEvidenceCommand,
    NewSignoffLine, OpenExceptionCommand, RecordTrackingEventCommand, ResolveExceptionCommand,
};
use cablepilot_core::services::stock_policy::{
    AcknowledgeStockAlertCommand, ConvertPurchaseSuggestionCommand, RefreshStockPlanningCommand,
    SaveStockPolicyCommand, StockPlanningService, StockRefreshResult,
};
use cablepilot_core::services::{FulfillmentService, QuoteService, SalesService};

use cablepilot_core::domain::reel::{CableReel, QualityStatus, ReelStatus};
use cablepilot_core::domain::reel_asset::{
    CompanySettings, ReelAssetAction, ReelAssetState, ReelAssetStatus,
};
use cablepilot_core::repository::AuditEvent;
use cablepilot_core::repository::Database as _;
use cablepilot_core::repository::ReelEvent;
use cablepilot_core::services::attachment::{
    AttachmentDownload, AttachmentHashVerification, UploadAttachmentCommand,
};
use cablepilot_core::services::fulfillment::{
    AllocateFulfillmentPlanCommand, CancelFulfillmentPlanCommand, CompleteFulfillmentPickCommand,
    CreateFulfillmentPlanCommand, FulfillmentPlanCommand, FulfillmentPostingResult,
    FulfillmentTaskAssignment, FulfillmentTaskCommand, NewFulfillmentPlanLine,
    RecordFulfillmentScanCommand, RejectFulfillmentReviewCommand, ReviseFulfillmentPlanLineCommand,
    UpdateFulfillmentLogisticsCommand,
};
use cablepilot_core::services::inventory::TransferOrderResult;
use cablepilot_core::services::inventory::{
    CloseTransferDifferenceCommand, CreateTransferOrderCommand, CutReelCommand, FreezeReelCommand,
    IssueWholeReelCommand, LegacyReservationReleaseResult, PostingResult, ReceiveReelCommand,
    ReceiveTransferLineCommand, ReelFreezeResult, ReelReconciliation,
    ReleaseLegacyReservationCommand, TransferOrderCommand, TransferReelCommand, TransferReelResult,
    UnfreezeReelCommand,
};
use cablepilot_core::services::{
    AttachmentService, BackgroundService, FinanceService, ImportService, InventoryService,
    InvoiceService, PartnerService, PurchaseService, QualityService, ReelAssetService,
    SetupService, ShipmentService,
};
use cablepilot_core::AppError;
use cablepilot_storage::{FileSystemAttachmentStore, SqliteDatabase};
use rust_decimal::Decimal;
use std::str::FromStr;
use std::sync::Arc;
use uuid::Uuid;

/// 当前账号可见的功能与企业加载时被明确拒绝的模块。
#[derive(Debug, Clone)]
pub struct WorkspaceAccess {
    pub display_name: String,
    pub permissions: Vec<String>,
    pub unavailable_modules: Vec<String>,
    pub reel_asset_amounts_redacted: bool,
}

impl WorkspaceAccess {
    pub fn solo() -> Self {
        Self {
            display_name: crate::config::current_solo_operator().display_name().into(),
            permissions: permission::ALL.iter().map(|p| p.to_string()).collect(),
            unavailable_modules: Vec::new(),
            reel_asset_amounts_redacted: false,
        }
    }

    pub fn can(&self, required: &str) -> bool {
        self.permissions.iter().any(|p| p == required)
    }

    fn mark_unavailable(&mut self, module: &str) {
        if !self.unavailable_modules.iter().any(|m| m == module) {
            self.unavailable_modules.push(module.to_string());
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ReelAssetPartnerOption {
    pub id: Uuid,
    pub partner_code: String,
    pub display_name: String,
    pub status: PartnerStatus,
}

/// 打开工作台需要的一次性数据。
#[derive(Debug, Clone)]
pub struct WorkspaceData {
    pub company: Company,
    pub warehouse: Warehouse,
    /// 同组织仓库列表，用于盘号移库的目的仓选择。
    pub warehouses: Vec<Warehouse>,
    pub skus: Vec<Sku>,
    pub reels: Vec<CableReel>,
    pub partners: Vec<BusinessPartner>,
    pub purchase_orders: Vec<(PurchaseOrder, Vec<PurchaseOrderLine>)>,
    pub goods_receipts: Vec<(GoodsReceipt, Vec<GoodsReceiptLine>)>,
    pub sales_quotes: Vec<(SalesQuote, Vec<SalesQuoteLine>)>,
    pub quality_inspections: Vec<QualityInspection>,
    pub sales_orders: Vec<(SalesOrder, Vec<SalesOrderLine>)>,
    /// 物流单聚合；签收、异常、轨迹和证据均来自真实服务。
    pub shipments: Vec<ShipmentState>,
    pub order_reservations: Vec<StockReservation>,
    pub transfer_orders: Vec<TransferOrderResult>,
    /// 当前组织可见的区域、货架、库位与同仓盘号移库单。
    pub warehouse_zones: Vec<WarehouseZoneTree>,
    pub warehouse_racks: Vec<WarehouseRack>,
    pub warehouse_locations: Vec<WarehouseLocation>,
    pub reel_location_moves: Vec<ReelLocationMove>,
    /// 企业盘具借还开关与当前组织可见的资产投影。
    pub reel_asset_settings: CompanySettings,
    pub reel_assets: Vec<ReelAssetState>,
    pub reel_asset_partner_options: Vec<ReelAssetPartnerOption>,
    pub finance_documents: Vec<FinanceDocument>,
    pub finance_payments: Vec<(FinancePayment, Vec<PaymentAllocation>)>,
    pub finance_aging: FinanceAgingReport,
    pub access: WorkspaceAccess,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct NewUserInput {
    pub login_name: String,
    pub display_name: String,
    pub password: String,
    pub role_codes: Vec<String>,
}

/// 服务端授权目录，界面只展示服务端已注册的资源、字段和范围类型。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AuthorizationCatalog {
    pub resources: Vec<String>,
    pub fields: Vec<String>,
    pub scope_types: Vec<String>,
}

/// 完整替换用户或角色授权；幂等键由界面在未知结果重试时保持不变。
#[derive(Debug, Clone, PartialEq)]
pub struct ReplaceAuthorizationInput {
    pub policy: AuthorizationPolicy,
    pub expected_version: i64,
    pub reason: String,
    pub idempotency_key: String,
}

/// 采购入库的界面输入。租户 / 组织 / 仓库 / 幂等键由后端自己补齐。
#[derive(Debug, Clone)]
pub struct ReceiveInput {
    pub sku_id: Uuid,
    pub reel_code: String,
    pub lot_code: Option<String>,
    pub length_m: Decimal,
    pub cost_value: Decimal,
    pub quality_status: QualityStatus,
}

/// 建采购订单的界面输入。
#[derive(Debug, Clone)]
pub struct CreateOrderInput {
    pub supplier_id: Uuid,
    pub lines: Vec<CreateOrderLineInput>,
    pub note: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CreateOrderLineInput {
    pub sku_id: Uuid,
    pub reel_count: u32,
    pub expected_length_m: Decimal,
    pub unit_cost: Decimal,
}

/// 建收货单的界面输入。
#[derive(Debug, Clone)]
pub struct CreateReceiptInput {
    pub purchase_order_id: Option<Uuid>,
    pub lines: Vec<CreateReceiptLineInput>,
    pub note: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CreateReceiptLineInput {
    pub purchase_order_line_id: Option<Uuid>,
    pub sku_id: Uuid,
    pub reel_code: String,
    pub lot_code: Option<String>,
    pub received_length_m: Decimal,
    pub cost_value: Decimal,
    pub quality_status: QualityStatus,
}

/// 过账结果（收货单）。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PostReceiptResult {
    pub posted_lines: usize,
    pub total_amount: Decimal,
}

/// 建报价单的界面输入。
#[derive(Debug, Clone)]
pub struct CreateQuoteInput {
    pub customer_id: Uuid,
    pub team_id: Option<Uuid>,
    pub lines: Vec<CreateQuoteLineInput>,
    pub valid_until: Option<String>,
    pub note: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CreateQuoteLineInput {
    pub sku_id: Uuid,
    pub quoted_qty: Decimal,
    pub unit_price: Decimal,
}

/// 建销售订单的界面输入。
#[derive(Debug, Clone)]
pub struct CreateSalesOrderInput {
    pub customer_id: Uuid,
    pub team_id: Option<Uuid>,
    pub lines: Vec<CreateSalesOrderLineInput>,
    pub note: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CreateSalesOrderLineInput {
    pub sku_id: Uuid,
    pub ordered_qty: Decimal,
    pub unit_price: Decimal,
}

/// 交付一行的界面输入。
#[derive(Debug, Clone)]
pub struct DeliverLineInput {
    pub order_id: Uuid,
    pub line_id: Uuid,
    pub mode: DeliveryMode,
    pub idempotency_key: String,
}

/// 给真实销售订单行预留库存。租户、组织和幂等键由后端补齐。
#[derive(Debug, Clone)]
pub struct ReserveOrderLineInput {
    pub order_id: Uuid,
    pub line_id: Uuid,
    pub reel_id: Option<ReelId>,
    pub quantity: Decimal,
    pub allocation_rule: String,
}

/// 释放真实销售订单的一条预留。
#[derive(Debug, Clone)]
pub struct ReleaseReservationInput {
    pub order_id: Uuid,
    pub reservation_id: Uuid,
    pub quantity: Decimal,
    pub reason: String,
}

/// 管理员释放指定盘号上的历史无主预留。
#[derive(Debug, Clone)]
pub struct ReleaseLegacyReservationInput {
    pub reel_id: ReelId,
    pub reservation_id: Uuid,
    pub quantity: Decimal,
    pub reason: String,
    pub idempotency_key: String,
}

/// 附件上传的完整不可变快照。未知结果重试只复制这份请求，绝不重新读取文件或表单。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadAttachmentInput {
    pub source_type: AttachmentSourceType,
    pub source_id: Uuid,
    pub original_name: String,
    pub declared_mime: String,
    pub visibility: AttachmentVisibility,
    pub idempotency_key: String,
    pub content: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct UploadImportInput {
    pub target_type: ImportTarget,
    pub file_name: String,
    pub declared_mime: String,
    pub idempotency_key: String,
    pub content: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateOpeningStockInput {
    pub file_name: String,
    pub declared_mime: String,
    pub idempotency_key: String,
    pub content: Vec<u8>,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SaveStockPolicyInput {
    pub warehouse_id: Uuid,
    pub sku_id: Uuid,
    pub target_stock: Decimal,
    pub min_order_qty: Decimal,
    pub order_multiple: Decimal,
    pub lead_time_days: u32,
    pub enabled: bool,
    /// None 新建；Some 按当前策略版本 CAS 更新。
    pub expected_version: Option<i64>,
    pub reason: String,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RefreshStockPlanningInput {
    pub warehouse_id: Uuid,
    pub sku_id: Uuid,
    pub as_of: time::OffsetDateTime,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AcknowledgeStockAlertInput {
    pub warehouse_id: Uuid,
    pub sku_id: Uuid,
    pub expected_episode_no: i64,
    pub expected_policy_version: i64,
    pub acknowledged_at: time::OffsetDateTime,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ConvertPurchaseSuggestionInput {
    pub warehouse_id: Uuid,
    pub sku_id: Uuid,
    pub suggestion_id: Uuid,
    pub supplier_id: Option<Uuid>,
    pub note: Option<String>,
    pub converted_at: time::OffsetDateTime,
    pub idempotency_key: String,
}

/// 保留未知结果的写请求；相同输入重试复用幂等键，输入变化则启用新请求。
#[derive(Clone, Debug)]
pub(crate) struct PendingWrite<T> {
    request: Option<T>,
    idempotency_key: Option<String>,
}

impl<T> Default for PendingWrite<T> {
    fn default() -> Self {
        Self {
            request: None,
            idempotency_key: None,
        }
    }
}

impl<T: RetryableRequest> PendingWrite<T> {
    pub(crate) fn prepare(&mut self, mut request: T) -> T {
        request.set_idempotency_key(String::new());
        let unchanged = self.request.as_ref().is_some_and(|pending| {
            let mut pending = pending.clone();
            pending.set_idempotency_key(String::new());
            pending == request
        });
        if !unchanged {
            self.idempotency_key = Some(new_id().to_string());
            self.request = Some(request.clone());
        }
        request.set_idempotency_key(self.idempotency_key.clone().unwrap());
        request
    }

    pub(crate) fn request(&self) -> Option<T> {
        self.request.clone()
    }

    pub(crate) fn has_request(&self) -> bool {
        self.request.is_some()
    }

    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }
}

pub(crate) trait RetryableRequest: Clone + PartialEq {
    fn set_idempotency_key(&mut self, key: String);
}

macro_rules! impl_retryable_request {
    ($($ty:ty),+ $(,)?) => {
        $(
            impl RetryableRequest for $ty {
                fn set_idempotency_key(&mut self, key: String) {
                    self.idempotency_key = key;
                }
            }
        )+
    };
}

impl_retryable_request!(
    CreateTransferInput,
    TransferOrderActionInput,
    ReceiveTransferLineInput,
    CloseTransferInput,
    CreateWarehouseRackInput,
    CreateWarehouseLocationInput,
    CreateReelLocationMoveInput,
    PostReelLocationMoveInput,
    UpdateReelAssetSettingsInput,
    CreateReelAssetInput,
    TransitionReelAssetInput,
    SubmitQualityInput,
    DecideQualityInput,
    PostPurchaseReturnInput,
    PostSalesReturnInput,
    RecordPaymentInput,
    ReversePaymentInput,
    VoidFinanceDocumentInput,
    SetSkuStatusInput,
    UpdateSkuInput,
    UploadAttachmentInput,
    UploadImportInput,
    CreateOpeningStockInput,
    CreateFulfillmentPlanInput,
    AllocateFulfillmentPlanInput,
    ReviseFulfillmentPlanLineInput,
    CancelFulfillmentPlanInput,
    FulfillmentTaskActionInput,
    FulfillmentPostInput,
    CreateShipmentInput,
    RecordShipmentTrackingInput,
    CreateShipmentSignoffInput,
    ConfirmShipmentSignoffInput,
    OpenShipmentExceptionInput,
    ResolveShipmentExceptionInput,
    LinkShipmentEvidenceInput,
    CreateInvoiceRequestInput,
    InvoiceRequestActionInput,
    InvoiceRequestReasonInput,
    QueueInvoiceHandoffInput,
    InvoiceHandoffActionInput,
    CompleteInvoiceHandoffInput,
    ReconcileInvoiceHandoffInput,
    CreateExternalInvoiceInput,
    RecordExternalInvoiceEventInput,
    SaveStockPolicyInput,
    RefreshStockPlanningInput,
    AcknowledgeStockAlertInput,
    ConvertPurchaseSuggestionInput,
);

/// 建调拨单的界面输入；幂等键随完整输入保留，未知结果重试时不得更换。
#[derive(Debug, Clone, PartialEq)]
pub struct CreateTransferInput {
    pub from_warehouse_id: Uuid,
    pub to_warehouse_id: Uuid,
    pub note: Option<String>,
    pub lines: Vec<CreateTransferLineInput>,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateTransferLineInput {
    pub line_no: i32,
    pub sku_id: Uuid,
    pub reel_id: Option<ReelId>,
    pub lot_code: Option<String>,
    pub quality_status: QualityStatus,
    pub quantity: Decimal,
    pub unit_cost_value: Decimal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferOrderAction {
    Submit,
    Approve,
    Ship,
    InTransit,
    Cancel,
}

impl TransferOrderAction {
    fn endpoint(self) -> &'static str {
        match self {
            Self::Submit => "submit",
            Self::Approve => "approve",
            Self::Ship => "ship",
            Self::InTransit => "in-transit",
            Self::Cancel => "cancel",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct TransferOrderActionInput {
    pub transfer_order_id: Uuid,
    pub operation: TransferOrderAction,
    pub expected_version: i64,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ReceiveTransferLineInput {
    pub transfer_order_id: Uuid,
    pub line_id: Uuid,
    pub received_qty: Decimal,
    pub expected_version: i64,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CloseTransferInput {
    pub transfer_order_id: Uuid,
    pub reason: String,
    pub expected_version: i64,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateWarehouseZoneInput {
    pub warehouse_id: Uuid,
    pub code: String,
    pub name: String,
    pub zone_type: WarehouseZoneType,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct UpdateWarehouseZoneInput {
    pub warehouse_id: Uuid,
    pub zone_id: WarehouseZoneId,
    pub name: String,
    pub zone_type: WarehouseZoneType,
    pub expected_version: i64,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SetWarehouseZoneStatusInput {
    pub warehouse_id: Uuid,
    pub zone_id: WarehouseZoneId,
    pub is_active: bool,
    pub expected_version: i64,
    pub idempotency_key: String,
}

/// 新建货架；身份、组织和仓库由后端补齐/校验。
#[derive(Debug, Clone, PartialEq)]
pub struct CreateWarehouseRackInput {
    pub warehouse_id: Uuid,
    pub zone_id: WarehouseZoneId,
    pub code: String,
    pub name: String,
    pub idempotency_key: String,
}

/// 新建货架下的库位，可选父级库位。
#[derive(Debug, Clone, PartialEq)]
pub struct CreateWarehouseLocationInput {
    pub warehouse_id: Uuid,
    pub rack_id: Uuid,
    pub parent_id: Option<WarehouseLocationId>,
    pub code: String,
    pub name: String,
    pub location_type: String,
    pub picking_sequence: i32,
    pub is_active: bool,
    pub idempotency_key: String,
}

/// 同仓盘号移库草稿；不提供跨仓目的仓字段。
#[derive(Debug, Clone, PartialEq)]
pub struct CreateReelLocationMoveInput {
    pub warehouse_id: Uuid,
    pub document_no: String,
    pub reel_id: ReelId,
    pub from_location_id: WarehouseLocationId,
    pub to_location_id: WarehouseLocationId,
    pub reason: String,
    pub idempotency_key: String,
}

/// 以单据和盘号的当前版本过账同仓移库。
#[derive(Debug, Clone, PartialEq)]
pub struct PostReelLocationMoveInput {
    pub move_id: Uuid,
    pub expected_document_version: i64,
    pub expected_reel_version: i64,
    pub idempotency_key: String,
}

/// 盘具借还开关；仅管理员可修改，版本用于并发保护。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateReelAssetSettingsInput {
    pub reel_asset_lending: bool,
    pub expected_version: i64,
    pub idempotency_key: String,
}

/// 新建可复用盘具；身份、组织和幂等键由后端补齐/保留。
#[derive(Debug, Clone, PartialEq)]
pub struct CreateReelAssetInput {
    pub asset_code: String,
    pub specification: Option<String>,
    pub owner_partner_id: Option<Uuid>,
    pub deposit_amount: Decimal,
    pub idempotency_key: String,
}

/// 按资产当前版本执行借出、归还、遗失或报废。
#[derive(Debug, Clone, PartialEq)]
pub struct TransitionReelAssetInput {
    pub asset_id: Uuid,
    pub action: ReelAssetAction,
    pub partner_id: Option<Uuid>,
    pub reason: Option<String>,
    pub expected_version: i64,
    pub idempotency_key: String,
}

pub(crate) fn is_active_reservation(reservation: &StockReservation) -> bool {
    reservation.status == ReservationStatus::Active
}

pub(crate) fn reel_can_transfer(
    reel: &CableReel,
    from_warehouse: Option<Uuid>,
    reservations: &[StockReservation],
) -> bool {
    reel.warehouse_id == from_warehouse.unwrap_or_default()
        && matches!(
            reel.quality_status,
            QualityStatus::Released | QualityStatus::Quarantined
        )
        && matches!(
            reel.status,
            ReelStatus::Available | ReelStatus::Frozen | ReelStatus::Quarantined
        )
        && reel.reserved_length.is_zero()
        && reel.remaining_length.value() > Decimal::ZERO
        && !reservations.iter().any(|reservation| {
            reservation.reel_id == Some(reel.id)
                && is_active_reservation(reservation)
                && reservation.remaining() > Decimal::ZERO
        })
}

pub(crate) fn quality_submission_blocked(reel: &CableReel) -> Option<&'static str> {
    if matches!(
        reel.status,
        ReelStatus::Empty | ReelStatus::InTransit | ReelStatus::Picking | ReelStatus::Scrapped
    ) {
        return Some("空盘、在途、拣货中或已报废盘号不能提交质量检查。");
    }
    if reel.status == ReelStatus::Frozen && reel.quality_status == QualityStatus::Released {
        return Some("已放行盘号处于普通冻结状态，请先解冻再提交质量检查。");
    }
    None
}

pub(crate) fn in_transit_by_unit(lines: &[TransferOrderLine]) -> String {
    let mut totals = std::collections::BTreeMap::<&str, Decimal>::new();
    for line in lines {
        let remaining = line.remaining_in_transit();
        if remaining > Decimal::ZERO {
            *totals.entry(line.base_unit_code.as_str()).or_default() += remaining;
        }
    }
    if totals.is_empty() {
        return "0".into();
    }
    totals
        .into_iter()
        .map(|(unit, quantity)| format!("{quantity} {unit}"))
        .collect::<Vec<_>>()
        .join(" + ")
}

/// 编辑 SKU 名称与规格；编码、单位和盘号管理属性由服务层保持不变。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateSkuInput {
    pub sku_id: Uuid,
    pub name: String,
    pub specification: Option<String>,
    pub reason: String,
    pub expected_version: i64,
    pub idempotency_key: String,
}

/// 启停 SKU；未知结果重试必须复用完整请求的幂等键。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetSkuStatusInput {
    pub sku_id: Uuid,
    pub status: SkuStatus,
    pub reason: String,
    pub expected_version: i64,
    pub idempotency_key: String,
}

/// 新建业务伙伴的界面输入。
#[derive(Debug, Clone)]
pub struct CreatePartnerInput {
    pub partner_code: String,
    pub partner_type: PartnerType,
    pub legal_name: String,
    pub display_name: String,
    pub phone: Option<String>,
    pub email: Option<String>,
    pub payment_term_days: u32,
    pub credit_limit: Decimal,
}

/// 新增联系人的界面输入。
#[derive(Debug, Clone)]
pub struct AddContactInput {
    pub name: String,
    pub phone: Option<String>,
    pub email: Option<String>,
    pub role_title: Option<String>,
    pub is_primary: bool,
}

/// 零切的界面输入。
#[derive(Debug, Clone)]
pub struct CutInput {
    pub reel_id: ReelId,
    pub planned_length_m: Decimal,
    pub actual_length_m: Decimal,
    pub loss_length_m: Decimal,
    pub tolerance_m: Decimal,
}

/// 同组织即时移库。版本号取界面当前加载的盘号，动作 ID 由后端生成，幂等键由调用方保留。
#[derive(Debug, Clone)]
pub struct TransferReelInput {
    pub reel_id: ReelId,
    pub operation_id: Uuid,
    pub from_warehouse_id: Uuid,
    pub to_warehouse_id: Uuid,
    pub reason: String,
    pub expected_version: i64,
    pub idempotency_key: String,
}

/// 冻结 / 解冻盘号。`frozen` 为 true 时冻结，否则解冻。
#[derive(Debug, Clone)]
pub struct SetReelFrozenInput {
    pub reel_id: ReelId,
    pub operation_id: Uuid,
    pub frozen: bool,
    pub reason: String,
    pub expected_version: i64,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SubmitQualityInput {
    pub reel_id: ReelId,
    pub reason: String,
    pub expected_reel_version: i64,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DecideQualityInput {
    pub inspection_id: Uuid,
    pub decision: QualityDecision,
    pub reason: String,
    pub scrap_disposition: Option<ScrapDisposition>,
    pub expected_inspection_version: i64,
    pub expected_reel_version: i64,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PurchaseReturnLineInput {
    pub receipt_line_id: Uuid,
    pub reel_id: Option<ReelId>,
    pub return_qty: Decimal,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreatePurchaseReturnInput {
    pub warehouse_id: Uuid,
    pub lines: Vec<PurchaseReturnLineInput>,
    pub note: Option<String>,
}

#[derive(Debug, Clone)]
pub struct UpdatePurchaseReturnInput {
    pub return_id: Uuid,
    pub lines: Vec<PurchaseReturnLineInput>,
    pub note: Option<String>,
    pub expected_version: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PurchaseReturnAction {
    Submit,
    Approve,
    Cancel,
}

#[derive(Debug, Clone)]
pub struct PurchaseReturnActionInput {
    pub return_id: Uuid,
    pub action: PurchaseReturnAction,
    pub expected_version: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PostPurchaseReturnInput {
    pub return_id: Uuid,
    pub expected_version: i64,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SalesReturnLineInput {
    pub delivery_line_id: Uuid,
    pub return_qty: Decimal,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateSalesReturnInput {
    pub customer_id: Uuid,
    pub warehouse_id: Uuid,
    pub lines: Vec<SalesReturnLineInput>,
    pub note: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SalesReturnAction {
    Approve,
    Reject,
    Cancel,
}

#[derive(Debug, Clone)]
pub struct SalesReturnActionInput {
    pub return_id: Uuid,
    pub action: SalesReturnAction,
    pub expected_version: i64,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PostSalesReturnInput {
    pub return_id: Uuid,
    pub expected_version: i64,
    pub idempotency_key: String,
}

/// 跨单收付款输入；幂等键由界面保留，未知结果重试不得更换。
#[derive(Debug, Clone, PartialEq)]
pub struct RecordPaymentInput {
    pub allocations: Vec<NewPaymentAllocation>,
    pub method: String,
    pub note: Option<String>,
    pub idempotency_key: String,
}

/// 整笔冲销输入，必须记录原因并保留幂等键。
#[derive(Debug, Clone, PartialEq)]
pub struct ReversePaymentInput {
    pub payment_id: Uuid,
    pub reason: String,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VoidFinanceDocumentInput {
    pub document_id: Uuid,
    pub expected_version: i64,
    pub reason: String,
    pub idempotency_key: String,
}

// ---------- 销售出库履约：界面输入 ----------
// 租户、组织、操作人由后端补齐；写入口保留界面幂等键以便未知结果重试。

#[derive(Debug, Clone, PartialEq)]
pub struct NewFulfillmentPlanLineInput {
    pub line_no: i32,
    pub sales_order_line_id: Uuid,
    pub reservation_id: Uuid,
    pub sku_id: Uuid,
    pub reel_id: Option<ReelId>,
    pub lot_code: Option<String>,
    pub location_code: Option<String>,
    pub planned_qty: Decimal,
    pub tolerance: Decimal,
    pub assigned_to: Uuid,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateFulfillmentPlanInput {
    pub sales_order_id: Uuid,
    pub customer_id: Uuid,
    pub warehouse_id: Uuid,
    pub document_no: String,
    pub allocation_rule: String,
    pub algorithm_version: String,
    pub lines: Vec<NewFulfillmentPlanLineInput>,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FulfillmentAssignmentInput {
    pub plan_line_id: Uuid,
    pub assigned_to: Uuid,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AllocateFulfillmentPlanInput {
    pub plan_id: Uuid,
    pub expected_plan_version: i64,
    pub assignments: Vec<FulfillmentAssignmentInput>,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ReviseFulfillmentPlanLineInput {
    pub plan_id: Uuid,
    pub expected_plan_version: i64,
    pub plan_line_id: Uuid,
    pub expected_plan_line_version: i64,
    pub planned_qty: Decimal,
    pub tolerance: Decimal,
    pub reason: String,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CancelFulfillmentPlanInput {
    pub plan_id: Uuid,
    pub expected_plan_version: i64,
    pub reason: String,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FulfillmentTaskAction {
    Start,
    CompletePick,
    CorrectActual,
    UpdateLogistics,
    SubmitReview,
    ApproveReview,
    RejectReview,
}

impl FulfillmentTaskAction {
    fn endpoint(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::CompletePick => "complete-pick",
            Self::CorrectActual => "correct-actual",
            Self::UpdateLogistics => "logistics",
            Self::SubmitReview => "submit-review",
            Self::ApproveReview => "approve-review",
            Self::RejectReview => "reject-review",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct FulfillmentTaskActionInput {
    pub task_id: Uuid,
    pub action: FulfillmentTaskAction,
    pub expected_task_version: i64,
    /// complete-pick / correct-actual 必填。
    pub actual_qty: Option<Decimal>,
    /// reject-review 必填。
    pub reason: Option<String>,
    /// update-logistics 使用；空字符串表示清空。
    pub carrier: Option<String>,
    pub tracking_no: Option<String>,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FulfillmentPostInput {
    pub task_id: Uuid,
    pub expected_task_version: i64,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RecordFulfillmentScanInput {
    pub task_id: Uuid,
    pub scan_key: String,
    pub sku_id: Uuid,
    pub warehouse_id: Uuid,
    pub reel_id: Option<ReelId>,
    pub location_code: Option<String>,
    pub observed_qty: Option<Decimal>,
    pub scanned_at: String,
}

/// 物流签收界面输入。租户、组织和操作人由后端注入，幂等键由界面保留。
#[derive(Debug, Clone, PartialEq)]
pub struct CreateShipmentInput {
    pub sales_delivery_id: Uuid,
    pub document_no: String,
    pub carrier: Option<String>,
    pub tracking_no: Option<String>,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RecordShipmentTrackingInput {
    pub shipment_id: Uuid,
    pub expected_version: i64,
    pub event_type: String,
    pub description: Option<String>,
    pub location: Option<String>,
    pub occurred_at: String,
    pub new_status: Option<ShipmentStatus>,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ShipmentSignoffLineInput {
    pub shipment_line_id: Uuid,
    pub signed_qty: Decimal,
    pub refused_qty: Decimal,
    pub unresolved_qty: Decimal,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateShipmentSignoffInput {
    pub shipment_id: Uuid,
    pub receiver_name: String,
    pub note: Option<String>,
    pub lines: Vec<ShipmentSignoffLineInput>,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ConfirmShipmentSignoffInput {
    pub shipment_id: Uuid,
    pub expected_version: i64,
    pub signed_at: String,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OpenShipmentExceptionInput {
    pub shipment_id: Uuid,
    pub signoff_line_id: Option<Uuid>,
    pub exception_type: DeliveryExceptionType,
    pub description: String,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResolveShipmentExceptionInput {
    pub shipment_id: Uuid,
    pub exception_id: Uuid,
    pub expected_version: i64,
    pub resolution_note: String,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LinkShipmentEvidenceInput {
    pub shipment_id: Uuid,
    pub attachment_id: Uuid,
    pub signoff_id: Option<Uuid>,
    pub exception_id: Option<Uuid>,
    pub idempotency_key: String,
}

// ---------- 开票管理：界面输入 ----------
// 租户、组织、操作人和服务端字段授权均由后端补齐；版本与幂等键来自当前真实聚合。

#[derive(Debug, Clone, PartialEq)]
pub struct CreateInvoiceRequestSourceInput {
    pub source_type: InvoiceRequestSourceType,
    pub source_document_id: DocumentId,
    pub amount: Money,
    pub currency: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateInvoiceRequestInput {
    pub document_no: String,
    pub kind: InvoiceRequestKind,
    pub sources: Vec<CreateInvoiceRequestSourceInput>,
    pub amount: Money,
    pub currency: String,
    pub original_invoice_id: Option<DocumentId>,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct InvoiceRequestActionInput {
    pub request_id: DocumentId,
    pub expected_version: i64,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct InvoiceRequestReasonInput {
    pub request_id: DocumentId,
    pub expected_version: i64,
    pub reason: String,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct QueueInvoiceHandoffInput {
    pub request_id: DocumentId,
    pub expected_version: i64,
    pub provider: String,
    pub amount: Money,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct InvoiceHandoffActionInput {
    pub handoff_id: DocumentId,
    pub expected_version: i64,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CompleteInvoiceHandoffInput {
    pub handoff_id: DocumentId,
    pub expected_version: i64,
    pub attempt_id: DocumentId,
    pub outcome: InvoiceHandoffOutcome,
    pub provider_reference: Option<String>,
    pub external_invoice_id: Option<DocumentId>,
    pub failure_code: Option<String>,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ReconcileInvoiceHandoffInput {
    pub handoff_id: DocumentId,
    pub expected_version: i64,
    pub outcome: InvoiceHandoffReconciliationOutcome,
    pub evidence: String,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateExternalInvoiceInput {
    pub handoff_id: DocumentId,
    pub expected_version: i64,
    pub external_invoice_id: DocumentId,
    pub invoice_no: String,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RecordExternalInvoiceEventInput {
    pub external_invoice_id: DocumentId,
    pub event_id: String,
    pub sequence: u64,
    pub kind: ExternalInvoiceEventKind,
    pub amount: Money,
    pub currency: String,
    pub occurred_at: String,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct MobilePairingInfo {
    pub code: String,
    pub mobile_path: String,
    pub expires_at: time::OffsetDateTime,
}

#[async_trait]
pub trait WorkspaceBackend: Send + Sync {
    /// 读取工作台需要的全部基础数据（企业、默认仓库、商品、盘号）。
    async fn load(&self) -> Result<WorkspaceData, AppError>;

    /// 新增商品。
    async fn create_sku(&self, code: &str, name: &str, reel_tracked: bool)
        -> Result<Sku, AppError>;

    /// 商品详情，包括停用商品。
    async fn get_sku(&self, sku_id: Uuid) -> Result<Sku, AppError>;

    async fn list_sku_barcodes(&self, sku_id: Uuid) -> Result<Vec<String>, AppError>;
    async fn replace_sku_barcodes(
        &self,
        sku_id: Uuid,
        barcodes: Vec<String>,
    ) -> Result<Vec<String>, AppError>;

    /// 版本化编辑商品名称与规格，保留调用方幂等键。
    async fn update_sku(&self, input: UpdateSkuInput) -> Result<Sku, AppError>;

    /// 逻辑启停商品，保留调用方幂等键。
    async fn set_sku_status(&self, input: SetSkuStatusInput) -> Result<Sku, AppError>;

    /// 列出当前账号有权读取的来源附件。
    async fn list_attachments(
        &self,
        source_type: AttachmentSourceType,
        source_id: Uuid,
    ) -> Result<Vec<Attachment>, AppError>;

    /// 上传完整字节快照；相同幂等键重试返回原附件。
    async fn upload_attachment(&self, input: UploadAttachmentInput)
        -> Result<Attachment, AppError>;

    async fn list_import_jobs(
        &self,
        status: Option<ImportStatus>,
        target_type: Option<ImportTarget>,
    ) -> Result<Vec<ImportJob>, AppError>;
    async fn get_import_job(&self, job_id: Uuid) -> Result<ImportJob, AppError>;
    async fn list_import_rows(
        &self,
        job_id: Uuid,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<ImportRow>, AppError>;
    async fn upload_import(&self, input: UploadImportInput) -> Result<ImportJob, AppError>;
    async fn map_import(&self, job_id: Uuid, mapping: ImportMapping)
        -> Result<ImportJob, AppError>;
    async fn validate_import(&self, job_id: Uuid) -> Result<ImportJob, AppError>;
    async fn commit_import(&self, job_id: Uuid) -> Result<ImportJob, AppError>;
    async fn cancel_import(&self, job_id: Uuid) -> Result<ImportJob, AppError>;
    async fn retry_import(&self, job_id: Uuid) -> Result<ImportJob, AppError>;
    async fn list_opening_stock(&self) -> Result<Vec<OpeningStockBatch>, AppError>;
    async fn get_opening_stock(&self, batch_id: Uuid) -> Result<OpeningStockState, AppError>;
    async fn create_opening_stock(
        &self,
        input: CreateOpeningStockInput,
    ) -> Result<OpeningStockState, AppError>;
    async fn approve_opening_stock(
        &self,
        batch_id: Uuid,
        expected_version: i64,
    ) -> Result<OpeningStockState, AppError>;
    async fn post_opening_stock(
        &self,
        batch_id: Uuid,
        expected_version: i64,
    ) -> Result<OpeningStockState, AppError>;
    async fn cancel_opening_stock(
        &self,
        batch_id: Uuid,
        expected_version: i64,
    ) -> Result<OpeningStockState, AppError>;
    async fn list_background_jobs(&self) -> Result<Vec<BackgroundJob>, AppError>;
    async fn cancel_background_job(&self, job_id: Uuid) -> Result<BackgroundJob, AppError>;
    async fn retry_background_job(&self, job_id: Uuid) -> Result<BackgroundJob, AppError>;

    /// 下载已通过大小和 SHA-256 核验的原始字节。
    async fn download_attachment(
        &self,
        attachment_id: Uuid,
    ) -> Result<AttachmentDownload, AppError>;

    /// 核对对象哈希；expected_sha256 为 None 时使用元数据中的哈希。
    async fn verify_attachment_hash(
        &self,
        attachment_id: Uuid,
        expected_sha256: Option<&str>,
    ) -> Result<AttachmentHashVerification, AppError>;

    /// 采购入库一整盘。
    async fn receive_reel(&self, input: ReceiveInput) -> Result<PostingResult, AppError>;

    /// 零切出库。
    async fn cut_reel(&self, input: CutInput) -> Result<PostingResult, AppError>;

    /// 整盘出库。
    async fn issue_whole_reel(&self, reel_id: ReelId) -> Result<PostingResult, AppError>;

    /// 同组织即时移库，保留调用方幂等键。
    async fn transfer_reel(&self, input: TransferReelInput)
        -> Result<TransferReelResult, AppError>;

    /// 冻结 / 解冻盘号，保留调用方幂等键。
    async fn set_reel_frozen(
        &self,
        input: SetReelFrozenInput,
    ) -> Result<ReelFreezeResult, AppError>;

    /// 调拨单列表 / 明细，业务权限由各后端强制检查。
    async fn list_transfer_orders(&self) -> Result<Vec<TransferOrderResult>, AppError>;
    async fn get_transfer_order(
        &self,
        transfer_order_id: Uuid,
    ) -> Result<TransferOrderResult, AppError>;

    /// 建调拨单，保留调用方幂等键以便重放完整请求。
    async fn create_transfer_order(
        &self,
        input: CreateTransferInput,
    ) -> Result<TransferOrderResult, AppError>;

    /// 提交 / 审批 / 发出 / 确认在途 / 取消，保留动作和版本。
    async fn apply_transfer_order_action(
        &self,
        input: TransferOrderActionInput,
    ) -> Result<TransferOrderResult, AppError>;

    /// 按调拨单行收货。
    async fn receive_transfer_line(
        &self,
        input: ReceiveTransferLineInput,
    ) -> Result<TransferOrderResult, AppError>;

    /// 以差异损失关闭可关闭的调拨单。
    async fn close_transfer_order(
        &self,
        input: CloseTransferInput,
    ) -> Result<TransferOrderResult, AppError>;

    /// 区域 / 货架 / 库位与同仓盘号移库。读权限为 inventory.view，写权限为 inventory.adjust。
    async fn list_warehouse_zones(
        &self,
        warehouse_id: Uuid,
    ) -> Result<Vec<WarehouseZoneTree>, AppError>;
    async fn create_warehouse_zone(
        &self,
        input: CreateWarehouseZoneInput,
    ) -> Result<WarehouseZone, AppError>;
    async fn update_warehouse_zone(
        &self,
        input: UpdateWarehouseZoneInput,
    ) -> Result<WarehouseZone, AppError>;
    async fn set_warehouse_zone_status(
        &self,
        input: SetWarehouseZoneStatusInput,
    ) -> Result<WarehouseZone, AppError>;
    async fn list_warehouse_racks(
        &self,
        warehouse_id: Uuid,
    ) -> Result<Vec<WarehouseRack>, AppError>;
    async fn create_warehouse_rack(
        &self,
        input: CreateWarehouseRackInput,
    ) -> Result<WarehouseRack, AppError>;
    async fn list_warehouse_locations(
        &self,
        warehouse_id: Uuid,
    ) -> Result<Vec<WarehouseLocation>, AppError>;
    async fn create_warehouse_location(
        &self,
        input: CreateWarehouseLocationInput,
    ) -> Result<WarehouseLocation, AppError>;
    async fn list_reel_location_moves(&self) -> Result<Vec<ReelLocationMove>, AppError>;
    async fn get_reel_location_move(&self, move_id: Uuid) -> Result<ReelLocationMove, AppError>;
    async fn create_reel_location_move(
        &self,
        input: CreateReelLocationMoveInput,
    ) -> Result<ReelLocationMove, AppError>;
    async fn post_reel_location_move(
        &self,
        input: PostReelLocationMoveInput,
    ) -> Result<ReelLocationMoveResult, AppError>;

    /// 盘具资产与押金。读取 inventory.view，设置更新 admin.manage，写入 inventory.adjust。
    async fn get_reel_asset_settings(&self) -> Result<CompanySettings, AppError>;
    async fn update_reel_asset_settings(
        &self,
        input: UpdateReelAssetSettingsInput,
    ) -> Result<CompanySettings, AppError>;
    async fn list_reel_assets(&self) -> Result<Vec<ReelAssetState>, AppError>;
    async fn get_reel_asset(&self, asset_id: Uuid) -> Result<ReelAssetState, AppError>;
    async fn create_reel_asset(
        &self,
        input: CreateReelAssetInput,
    ) -> Result<ReelAssetState, AppError>;
    async fn transition_reel_asset(
        &self,
        input: TransitionReelAssetInput,
    ) -> Result<ReelAssetState, AppError>;

    /// 查询真实销售订单的预留明细。
    async fn list_order_reservations(
        &self,
        order_id: Uuid,
    ) -> Result<Vec<StockReservation>, AppError>;

    /// 给销售订单行预留库存；盘号商品由界面指定盘号，非盘号商品按规则分配。
    async fn reserve_order_line(
        &self,
        input: ReserveOrderLineInput,
    ) -> Result<StockReservation, AppError>;

    /// 释放指定销售订单名下的预留。
    async fn release_order_reservation(
        &self,
        input: ReleaseReservationInput,
    ) -> Result<StockReservation, AppError>;

    /// 查询指定盘号的历史无主预留；失败必须返回 Err，不能伪装成空列表。
    async fn list_legacy_reservations(
        &self,
        reel_id: ReelId,
    ) -> Result<Vec<StockReservation>, AppError>;

    /// 管理员释放历史无主预留；Solo 与 Business 都走 core 的同一事务服务。
    async fn release_legacy_reservation(
        &self,
        input: ReleaseLegacyReservationInput,
    ) -> Result<LegacyReservationReleaseResult, AppError>;

    /// 客户 / 供应商列表。`partner_type` 为 None 时返回全部。
    async fn list_partners(
        &self,
        partner_type: Option<PartnerType>,
    ) -> Result<Vec<BusinessPartner>, AppError>;

    /// 新建业务伙伴。
    async fn create_partner(&self, input: CreatePartnerInput) -> Result<BusinessPartner, AppError>;

    /// 冻结 / 解冻业务伙伴（带乐观锁）。
    async fn set_partner_status(
        &self,
        partner_id: ReelId,
        blocked: bool,
        expected_version: i64,
    ) -> Result<BusinessPartner, AppError>;

    /// 联系人列表。
    async fn list_contacts(&self, partner_id: ReelId) -> Result<Vec<PartnerContact>, AppError>;

    /// 新增联系人。
    async fn add_contact(
        &self,
        partner_id: ReelId,
        input: AddContactInput,
    ) -> Result<PartnerContact, AppError>;

    /// 删除联系人。
    async fn remove_contact(&self, partner_id: ReelId, contact_id: ReelId) -> Result<(), AppError>;

    /// 采购订单列表（含行）。
    async fn list_purchase_orders(
        &self,
    ) -> Result<Vec<(PurchaseOrder, Vec<PurchaseOrderLine>)>, AppError>;

    /// 建采购订单（草稿）。
    async fn create_purchase_order(
        &self,
        input: CreateOrderInput,
    ) -> Result<(PurchaseOrder, Vec<PurchaseOrderLine>), AppError>;

    /// 确认 / 取消采购订单。
    async fn confirm_purchase_order(
        &self,
        order_id: Uuid,
        expected_version: i64,
    ) -> Result<PurchaseOrder, AppError>;
    async fn cancel_purchase_order(
        &self,
        order_id: Uuid,
        expected_version: i64,
    ) -> Result<PurchaseOrder, AppError>;

    /// 收货单列表（含行）。
    async fn list_goods_receipts(
        &self,
    ) -> Result<Vec<(GoodsReceipt, Vec<GoodsReceiptLine>)>, AppError>;

    /// 建收货单（草稿）。
    async fn create_goods_receipt(
        &self,
        input: CreateReceiptInput,
    ) -> Result<(GoodsReceipt, Vec<GoodsReceiptLine>), AppError>;

    /// 过账收货单：入库 + 订单核销 + 应付形成。
    async fn post_goods_receipt(&self, receipt_id: Uuid) -> Result<PostReceiptResult, AppError>;

    async fn list_purchase_returns(
        &self,
    ) -> Result<Vec<(PurchaseReturn, Vec<PurchaseReturnLine>)>, AppError>;
    async fn create_purchase_return(
        &self,
        input: CreatePurchaseReturnInput,
    ) -> Result<(PurchaseReturn, Vec<PurchaseReturnLine>), AppError>;
    async fn update_purchase_return(
        &self,
        input: UpdatePurchaseReturnInput,
    ) -> Result<(PurchaseReturn, Vec<PurchaseReturnLine>), AppError>;
    async fn apply_purchase_return_action(
        &self,
        input: PurchaseReturnActionInput,
    ) -> Result<PurchaseReturn, AppError>;
    async fn post_purchase_return(
        &self,
        input: PostPurchaseReturnInput,
    ) -> Result<PurchaseReturnPostResult, AppError>;

    /// 财务往来单据列表（应收应付）。
    async fn list_finance_documents(&self) -> Result<Vec<FinanceDocument>, AppError>;

    /// 报价单列表（含价格快照行）。
    async fn list_quotes(&self) -> Result<Vec<(SalesQuote, Vec<SalesQuoteLine>)>, AppError>;

    /// 建报价单（草稿）。
    async fn create_quote(
        &self,
        input: CreateQuoteInput,
    ) -> Result<(SalesQuote, Vec<SalesQuoteLine>), AppError>;

    /// 提交 / 通过 / 驳回报价审批，均带乐观锁。
    async fn submit_quote(
        &self,
        quote_id: Uuid,
        expected_version: i64,
    ) -> Result<SalesQuote, AppError>;
    async fn approve_quote(
        &self,
        quote_id: Uuid,
        expected_version: i64,
    ) -> Result<SalesQuote, AppError>;
    async fn reject_quote_approval(
        &self,
        quote_id: Uuid,
        expected_version: i64,
    ) -> Result<SalesQuote, AppError>;

    /// 发送报价 / 记录客户接受或拒绝，均带乐观锁。
    async fn send_quote(
        &self,
        quote_id: Uuid,
        expected_version: i64,
    ) -> Result<SalesQuote, AppError>;
    async fn accept_quote(
        &self,
        quote_id: Uuid,
        expected_version: i64,
    ) -> Result<SalesQuote, AppError>;
    async fn reject_quote(
        &self,
        quote_id: Uuid,
        expected_version: i64,
    ) -> Result<SalesQuote, AppError>;

    /// 已接受报价转销售订单草稿；同一报价重复转换不会生成两张订单。
    async fn convert_quote_to_order(
        &self,
        quote_id: Uuid,
    ) -> Result<(SalesOrder, Vec<SalesOrderLine>), AppError>;

    /// 销售订单列表（含行）。
    async fn list_sales_orders(&self) -> Result<Vec<(SalesOrder, Vec<SalesOrderLine>)>, AppError>;

    /// 建销售订单（草稿）。
    async fn create_sales_order(
        &self,
        input: CreateSalesOrderInput,
    ) -> Result<(SalesOrder, Vec<SalesOrderLine>), AppError>;

    /// 通过 / 驳回销售订单审批，均带乐观锁。
    async fn approve_sales_order(
        &self,
        order_id: Uuid,
        expected_version: i64,
    ) -> Result<SalesOrder, AppError>;
    async fn reject_sales_order_approval(
        &self,
        order_id: Uuid,
        expected_version: i64,
    ) -> Result<SalesOrder, AppError>;

    /// 确认 / 取消销售订单。
    async fn confirm_sales_order(
        &self,
        order_id: Uuid,
        expected_version: i64,
    ) -> Result<SalesOrder, AppError>;
    async fn cancel_sales_order(
        &self,
        order_id: Uuid,
        expected_version: i64,
    ) -> Result<SalesOrder, AppError>;

    /// 取消销售订单并记录原因；部分交付后的取消必须填写原因。
    async fn cancel_sales_order_with_reason(
        &self,
        order_id: Uuid,
        expected_version: i64,
        reason: String,
    ) -> Result<SalesOrder, AppError>;

    /// 关闭销售订单并记录原因。
    async fn close_sales_order_with_reason(
        &self,
        order_id: Uuid,
        expected_version: i64,
        reason: String,
    ) -> Result<SalesOrder, AppError>;

    /// 交付一行（零切 / 整盘 / 按数量），返回 (交付数量, 金额)。
    async fn deliver_sales_line(
        &self,
        input: DeliverLineInput,
    ) -> Result<(Decimal, Decimal), AppError>;

    async fn list_sales_deliveries(
        &self,
        order_id: Option<Uuid>,
    ) -> Result<Vec<(SalesDelivery, Vec<SalesDeliveryLine>)>, AppError>;

    /// 物流单聚合：轨迹、签收、异常和证据一次读取，避免桌面端拼装假状态。
    async fn list_shipments(&self) -> Result<Vec<ShipmentState>, AppError>;
    async fn get_shipment(&self, shipment_id: Uuid) -> Result<ShipmentState, AppError>;
    async fn create_shipment(&self, input: CreateShipmentInput) -> Result<ShipmentState, AppError>;
    async fn record_shipment_tracking_event(
        &self,
        input: RecordShipmentTrackingInput,
    ) -> Result<TrackingEvent, AppError>;
    async fn create_shipment_signoff(
        &self,
        input: CreateShipmentSignoffInput,
    ) -> Result<(DeliverySignoff, Vec<SignoffLine>), AppError>;
    async fn confirm_shipment_signoff(
        &self,
        input: ConfirmShipmentSignoffInput,
    ) -> Result<ShipmentState, AppError>;
    async fn open_shipment_exception(
        &self,
        input: OpenShipmentExceptionInput,
    ) -> Result<DeliveryException, AppError>;
    async fn resolve_shipment_exception(
        &self,
        input: ResolveShipmentExceptionInput,
    ) -> Result<DeliveryException, AppError>;
    async fn link_shipment_evidence(
        &self,
        input: LinkShipmentEvidenceInput,
    ) -> Result<EvidenceLink, AppError>;

    /// 开票申请、供应商交接、外部票及其事件。权限与身份由各后端强制检查。
    async fn list_invoice_requests(&self) -> Result<Vec<InvoiceRequestState>, AppError>;
    async fn get_invoice_request(
        &self,
        request_id: DocumentId,
    ) -> Result<InvoiceRequestDetail, AppError>;
    async fn create_invoice_request(
        &self,
        input: CreateInvoiceRequestInput,
    ) -> Result<InvoiceRequestState, AppError>;
    async fn submit_invoice_request(
        &self,
        input: InvoiceRequestActionInput,
    ) -> Result<InvoiceRequestState, AppError>;
    async fn approve_invoice_request(
        &self,
        input: InvoiceRequestActionInput,
    ) -> Result<InvoiceRequestState, AppError>;
    async fn reject_invoice_request(
        &self,
        input: InvoiceRequestReasonInput,
    ) -> Result<InvoiceRequestState, AppError>;
    async fn cancel_invoice_request(
        &self,
        input: InvoiceRequestReasonInput,
    ) -> Result<InvoiceRequestState, AppError>;
    async fn list_invoice_handoffs(
        &self,
        request_id: DocumentId,
    ) -> Result<Vec<InvoiceHandoffState>, AppError>;
    async fn get_invoice_handoff(
        &self,
        handoff_id: DocumentId,
    ) -> Result<InvoiceHandoffState, AppError>;
    async fn queue_invoice_handoff(
        &self,
        input: QueueInvoiceHandoffInput,
    ) -> Result<InvoiceHandoffState, AppError>;
    async fn start_invoice_handoff(
        &self,
        input: InvoiceHandoffActionInput,
    ) -> Result<InvoiceHandoffState, AppError>;
    async fn complete_invoice_handoff(
        &self,
        input: CompleteInvoiceHandoffInput,
    ) -> Result<InvoiceHandoffState, AppError>;
    async fn reconcile_invoice_handoff(
        &self,
        input: ReconcileInvoiceHandoffInput,
    ) -> Result<InvoiceHandoffReconciliation, AppError>;
    async fn list_external_invoices(
        &self,
        request_id: Option<DocumentId>,
    ) -> Result<Vec<cablepilot_core::domain::invoice::ExternalInvoice>, AppError>;
    async fn get_external_invoice(
        &self,
        external_invoice_id: DocumentId,
    ) -> Result<cablepilot_core::domain::invoice::ExternalInvoice, AppError>;
    async fn create_external_invoice(
        &self,
        input: CreateExternalInvoiceInput,
    ) -> Result<cablepilot_core::domain::invoice::ExternalInvoice, AppError>;
    async fn list_external_invoice_events(
        &self,
        external_invoice_id: DocumentId,
    ) -> Result<Vec<cablepilot_core::domain::invoice::ExternalInvoiceEvent>, AppError>;
    async fn record_external_invoice_event(
        &self,
        input: RecordExternalInvoiceEventInput,
    ) -> Result<InvoiceEventResult, AppError>;

    async fn list_sales_returns(
        &self,
    ) -> Result<Vec<(SalesReturn, Vec<SalesReturnLine>)>, AppError>;
    async fn create_sales_return(
        &self,
        input: CreateSalesReturnInput,
    ) -> Result<(SalesReturn, Vec<SalesReturnLine>), AppError>;
    async fn apply_sales_return_action(
        &self,
        input: SalesReturnActionInput,
    ) -> Result<SalesReturn, AppError>;
    async fn post_sales_return(&self, input: PostSalesReturnInput)
        -> Result<SalesReturn, AppError>;

    /// 收付款头及分配明细。
    async fn list_finance_payments(
        &self,
    ) -> Result<Vec<(FinancePayment, Vec<PaymentAllocation>)>, AppError>;

    /// 按统计时点、到期日和账龄区间查询。
    async fn finance_aging(&self, query: FinanceAgingQuery)
        -> Result<FinanceAgingReport, AppError>;

    /// 一笔收付款跨单分配，返回流水、分配和更新后的单据。
    async fn record_allocated_payment(
        &self,
        input: RecordPaymentInput,
    ) -> Result<FinancePaymentResult, AppError>;

    /// 整笔退款/冲销，恢复原分配余额。
    async fn reverse_payment(
        &self,
        input: ReversePaymentInput,
    ) -> Result<FinancePaymentResult, AppError>;

    async fn void_finance_document(
        &self,
        input: VoidFinanceDocumentInput,
    ) -> Result<FinanceDocument, AppError>;

    /// 登记收款 / 付款并核销。返回 (流水, 更新后的单据)。
    async fn record_payment(
        &self,
        document_id: Uuid,
        amount: Decimal,
        method: String,
    ) -> Result<
        (
            cablepilot_core::domain::purchase::FinancePayment,
            FinanceDocument,
        ),
        AppError,
    >;

    /// 盘点调整：实测长度 → 差异过账。返回差异（0 = 一致）。
    async fn adjust_reel(
        &self,
        reel_id: Uuid,
        counted_length_m: Decimal,
        reason: String,
    ) -> Result<Decimal, AppError>;

    /// 盘号事件追溯。
    async fn reel_history(&self, reel_id: ReelId) -> Result<Vec<ReelEvent>, AppError>;

    /// 盘号对账（只读）。
    async fn reconcile_reel(&self, reel_id: ReelId) -> Result<ReelReconciliation, AppError>;

    async fn list_all_quality_inspections(&self) -> Result<Vec<QualityInspection>, AppError>;
    async fn list_quality_inspections(
        &self,
        reel_id: ReelId,
    ) -> Result<Vec<QualityInspection>, AppError>;
    async fn get_quality_inspection(
        &self,
        inspection_id: Uuid,
    ) -> Result<QualityInspection, AppError>;
    async fn submit_quality_inspection(
        &self,
        input: SubmitQualityInput,
    ) -> Result<cablepilot_core::services::quality::QualityInspectionResult, AppError>;
    async fn decide_quality_inspection(
        &self,
        input: DecideQualityInput,
    ) -> Result<cablepilot_core::services::quality::QualityInspectionResult, AppError>;

    async fn list_managed_users(&self) -> Result<Vec<ManagedUser>, AppError>;
    async fn list_roles(&self) -> Result<Vec<Role>, AppError>;
    async fn authorization_catalog(&self) -> Result<AuthorizationCatalog, AppError>;
    async fn managed_user_authorization(
        &self,
        user_id: Uuid,
    ) -> Result<AuthorizationSettings, AppError>;
    async fn managed_role_authorization(
        &self,
        role_id: Uuid,
    ) -> Result<AuthorizationSettings, AppError>;
    async fn replace_managed_user_authorization(
        &self,
        user_id: Uuid,
        input: ReplaceAuthorizationInput,
    ) -> Result<AuthorizationSettings, AppError>;
    async fn replace_managed_role_authorization(
        &self,
        role_id: Uuid,
        input: ReplaceAuthorizationInput,
    ) -> Result<AuthorizationSettings, AppError>;
    async fn create_managed_user(&self, input: NewUserInput) -> Result<ManagedUser, AppError>;
    async fn set_managed_user_status(
        &self,
        user_id: Uuid,
        status: UserStatus,
        expected_version: i64,
    ) -> Result<ManagedUser, AppError>;
    async fn replace_managed_user_roles(
        &self,
        user_id: Uuid,
        role_codes: Vec<String>,
        expected_version: i64,
    ) -> Result<ManagedUser, AppError>;
    async fn list_managed_user_sessions(&self, user_id: Uuid)
        -> Result<Vec<SessionInfo>, AppError>;
    async fn revoke_managed_user_session(
        &self,
        user_id: Uuid,
        session_id: Uuid,
    ) -> Result<SessionInfo, AppError>;
    async fn managed_user_audit(&self, user_id: Uuid) -> Result<Vec<AuditEvent>, AppError>;

    async fn create_mobile_pairing(&self) -> Result<MobilePairingInfo, AppError>;
    async fn list_mobile_devices(&self) -> Result<Vec<SessionInfo>, AppError>;
    async fn revoke_mobile_device(&self, session_id: Uuid) -> Result<SessionInfo, AppError>;

    // ---------- 销售出库履约 ----------

    /// 当前操作人的用户 ID：Solo 为本机操作员/复核员，Business 为登录用户。
    async fn current_user_id(&self) -> Result<Uuid, AppError>;

    async fn ai_tools(&self) -> Result<Vec<AiTool>, AppError>;
    async fn invoke_ai_tool(
        &self,
        tool_name: &str,
        params: serde_json::Value,
    ) -> Result<AiToolResult, AppError>;

    async fn prepare_print(&self, request: PreparePrintCommand) -> Result<PrintJob, AppError>;
    async fn get_print_job(&self, job_id: Uuid) -> Result<PrintJob, AppError>;
    async fn list_print_jobs(
        &self,
        source_type: Option<PrintSourceType>,
        source_id: Option<Uuid>,
    ) -> Result<Vec<PrintJob>, AppError>;
    async fn begin_print_job(
        &self,
        job_id: Uuid,
        expected_version: i64,
        printer: PrintPrinter,
    ) -> Result<PrintJob, AppError>;
    async fn spool_print_job(
        &self,
        job_id: Uuid,
        expected_version: i64,
        pages: u32,
        output_sha256: String,
    ) -> Result<PrintJob, AppError>;
    async fn fail_print_job(
        &self,
        job_id: Uuid,
        expected_version: i64,
        error: PrintFailure,
    ) -> Result<PrintJob, AppError>;
    async fn retry_print_job(
        &self,
        job_id: Uuid,
        expected_version: i64,
        printer: PrintPrinter,
    ) -> Result<PrintJob, AppError>;
    async fn cancel_print_job(
        &self,
        job_id: Uuid,
        expected_version: i64,
    ) -> Result<PrintJob, AppError>;

    async fn record_print_export(
        &self,
        job_id: Uuid,
        expected_version: i64,
        output_sha256: String,
    ) -> Result<PrintJob, AppError>;

    /// Solo 模式才有本机操作人切换；Business 由服务端会话决定身份。
    fn is_solo(&self) -> bool {
        false
    }

    async fn list_fulfillment_plans(&self) -> Result<Vec<FulfillmentPlanState>, AppError>;
    async fn get_fulfillment_plan(&self, plan_id: Uuid) -> Result<FulfillmentPlanState, AppError>;
    async fn create_fulfillment_plan(
        &self,
        input: CreateFulfillmentPlanInput,
    ) -> Result<FulfillmentPlanState, AppError>;
    async fn allocate_fulfillment_plan(
        &self,
        input: AllocateFulfillmentPlanInput,
    ) -> Result<FulfillmentPlanState, AppError>;
    async fn revise_fulfillment_plan_line(
        &self,
        input: ReviseFulfillmentPlanLineInput,
    ) -> Result<FulfillmentPlanState, AppError>;
    async fn cancel_fulfillment_plan(
        &self,
        input: CancelFulfillmentPlanInput,
    ) -> Result<FulfillmentPlanState, AppError>;

    /// 开始拣货 / 完成拣货 / 修正实测值 / 提交复核 / 批准 / 驳回。
    async fn apply_fulfillment_task_action(
        &self,
        input: FulfillmentTaskActionInput,
    ) -> Result<FulfillmentPlanState, AppError>;
    async fn post_fulfillment_task(
        &self,
        input: FulfillmentPostInput,
    ) -> Result<FulfillmentPostingResult, AppError>;

    async fn list_fulfillment_scans(&self, task_id: Uuid) -> Result<Vec<PickScanEvent>, AppError>;
    async fn record_fulfillment_scan(
        &self,
        input: RecordFulfillmentScanInput,
    ) -> Result<PickScanEvent, AppError>;

    // ---------- 安全库存与补货规划 ----------

    async fn list_stock_policies(&self) -> Result<Vec<StockPolicy>, AppError>;
    async fn list_stock_alerts(
        &self,
        status: Option<StockAlertStatus>,
    ) -> Result<Vec<StockAlert>, AppError>;
    async fn list_purchase_suggestions(&self) -> Result<Vec<PurchaseSuggestion>, AppError>;
    async fn save_stock_policy(&self, input: SaveStockPolicyInput)
        -> Result<StockPolicy, AppError>;
    async fn refresh_stock_planning(
        &self,
        input: RefreshStockPlanningInput,
    ) -> Result<StockRefreshResult, AppError>;
    async fn acknowledge_stock_alert(
        &self,
        input: AcknowledgeStockAlertInput,
    ) -> Result<StockAlert, AppError>;
    async fn convert_purchase_suggestion(
        &self,
        input: ConvertPurchaseSuggestionInput,
    ) -> Result<PurchaseRequestDraft, AppError>;
    async fn get_purchase_request_draft(
        &self,
        draft_id: Uuid,
    ) -> Result<PurchaseRequestDraft, AppError>;
}

// ---------- Solo：本机 SQLite ----------

pub struct SoloBackend {
    setup: SetupService,
    inventory: InventoryService,
    partners: PartnerService,
    purchase: PurchaseService,
    sales: SalesService,
    quotes: QuoteService,
    finance: FinanceService,
    quality: QualityService,
    fulfillment: FulfillmentService,
    shipments: ShipmentService,
    invoices: InvoiceService,
    attachments: AttachmentService,
    imports: ImportService,
    opening_stock: OpeningStockService,
    reel_assets: ReelAssetService,
    stock_planning: StockPlanningService,
    background: BackgroundService,
    worker_shutdown: Arc<std::sync::atomic::AtomicBool>,
    db: Arc<cablepilot_storage::SqliteDatabase>,
    warehouse: Warehouse,
    operator: crate::config::SoloOperator,
}

impl Drop for SoloBackend {
    fn drop(&mut self) {
        self.worker_shutdown
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

impl SoloBackend {
    /// 打开本机数据库并创建（或读取）账套，返回后端和首次加载的数据。
    pub async fn open(
        database_path: &std::path::Path,
    ) -> Result<(Arc<SoloBackend>, WorkspaceData), AppError> {
        let db = Arc::new(SqliteDatabase::open(database_path).await?);
        let attachment_store =
            FileSystemAttachmentStore::new(database_path.with_extension("attachments")).await?;
        let setup = SetupService::new(db.clone());
        let company = setup.create_company("我的企业").await?;
        let warehouses = setup.warehouses(company.tenant_id).await?;
        let warehouse = match warehouses.first().cloned() {
            Some(warehouse) => warehouse,
            None => {
                return Err(AppError::Validation(
                    "账套里没有仓库，无法打开工作台".into(),
                ));
            }
        };
        let inventory = InventoryService::new(db.clone());
        let sales = SalesService::new(db.clone(), inventory.clone());
        let background = BackgroundService::new(db.clone());
        let recovery_worker =
            cablepilot_core::services::BackgroundWorker::new(background.clone(), 30);
        let outbox_worker = cablepilot_core::services::OutboxWorker::new(db.clone(), 30, 50);
        let outbox_handler: Arc<dyn cablepilot_core::services::OutboxHandler> = Arc::new(
            cablepilot_core::services::AuditOutboxHandler::new(db.clone()),
        );
        let worker_shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let shutdown = worker_shutdown.clone();
        let worker_tenant = company.tenant_id;
        tokio::spawn(async move {
            while !shutdown.load(std::sync::atomic::Ordering::Relaxed) {
                if let Err(error) = recovery_worker.recover(worker_tenant, 100).await {
                    tracing::error!(%error, "本机后台任务恢复失败");
                }
                if let Err(error) = outbox_worker
                    .run_once(worker_tenant, outbox_handler.clone())
                    .await
                {
                    tracing::error!(%error, "本机 Outbox 消费失败");
                }
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
        });
        let backend = Arc::new(SoloBackend {
            setup: setup.clone(),
            inventory: inventory.clone(),
            partners: PartnerService::new(db.clone()),
            purchase: PurchaseService::new(db.clone(), inventory.clone()),
            quotes: QuoteService::new(db.clone(), sales.clone()),
            sales,
            finance: FinanceService::new(db.clone()),
            quality: QualityService::new(db.clone()),
            fulfillment: FulfillmentService::new(db.clone(), inventory.clone()),
            shipments: ShipmentService::new(db.clone()),
            invoices: InvoiceService::new(db.clone()),
            attachments: AttachmentService::new(db.clone(), Arc::new(attachment_store)),
            imports: ImportService::new(db.clone()),
            opening_stock: OpeningStockService::new(db.clone()),
            reel_assets: ReelAssetService::new(db.clone()),
            stock_planning: StockPlanningService::new(db.clone()),
            background,
            worker_shutdown,
            db: db.clone(),
            warehouse: warehouse.clone(),
            operator: crate::config::current_solo_operator(),
        });
        let data = backend.load().await?;
        Ok((backend, data))
    }

    fn local_user_id(&self) -> UserId {
        self.operator.user_id()
    }

    async fn attachment_context(
        &self,
    ) -> Result<(cablepilot_core::domain::master::Company, AuthContext), AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        let actor = AuthContext {
            tenant_id: company.tenant_id,
            user_id: self.local_user_id(),
            display_name: self.operator.display_name().into(),
            permissions: permission::ALL
                .iter()
                .map(|item| item.to_string())
                .collect(),
            authorization: cablepilot_core::domain::identity::AuthorizationPolicy::unrestricted(),
            team_ids: Vec::new(),
        };
        Ok((company, actor))
    }

    async fn invoice_scope(
        &self,
        write: bool,
        amount: bool,
    ) -> Result<(cablepilot_core::domain::master::Company, AuthContext), AppError> {
        let (company, actor) = self.attachment_context().await?;
        actor.require(if write {
            permission::FINANCE_MANAGE
        } else {
            permission::FINANCE_VIEW
        })?;
        if !actor.allows_organization("invoice_request", company.organization_id) {
            return Err(AppError::Forbidden("invoice_request".into()));
        }
        if amount && !actor.allows_field("finance.amount") {
            return Err(AppError::Forbidden("finance.amount".into()));
        }
        Ok((company, actor))
    }

    async fn location_scope(
        &self,
        write: bool,
        warehouse_id: Uuid,
    ) -> Result<(cablepilot_core::domain::master::Company, AuthContext), AppError> {
        let (company, actor) = self.attachment_context().await?;
        actor.require(if write {
            permission::INVENTORY_ADJUST
        } else {
            permission::INVENTORY_VIEW
        })?;
        let warehouse = self
            .setup
            .warehouses(company.tenant_id)
            .await?
            .into_iter()
            .find(|warehouse| warehouse.id == warehouse_id)
            .ok_or_else(|| AppError::NotFound(format!("仓库 {warehouse_id}")))?;
        if warehouse.organization_id != company.organization_id
            || !actor.allows_warehouse("warehouse", company.organization_id, warehouse_id)
        {
            return Err(AppError::Forbidden(format!(
                "当前授权范围不含仓库 {warehouse_id} 的货架/库位数据"
            )));
        }
        Ok((company, actor))
    }

    async fn reel_asset_scope(
        &self,
        write: bool,
    ) -> Result<(cablepilot_core::domain::master::Company, AuthContext), AppError> {
        let (company, actor) = self.attachment_context().await?;
        actor.require(if write {
            permission::INVENTORY_ADJUST
        } else {
            permission::INVENTORY_VIEW
        })?;
        if !actor.allows_organization("reel_asset", company.organization_id) {
            return Err(AppError::Forbidden("reel_asset".into()));
        }
        Ok((company, actor))
    }

    fn require_reel_asset_object(
        company: &cablepilot_core::domain::master::Company,
        actor: &AuthContext,
        asset_id: Uuid,
        write: bool,
    ) -> Result<(), AppError> {
        let allowed = if write {
            actor.allows_write_object("reel_asset", company.organization_id, None, None, asset_id)
        } else {
            actor.allows_object(
                "reel_asset",
                company.organization_id,
                None,
                None,
                &[],
                asset_id,
            )
        };
        if allowed {
            Ok(())
        } else {
            Err(AppError::Forbidden(format!(
                "当前授权范围不含盘具资产 {asset_id}"
            )))
        }
    }

    async fn stock_read_scope(
        &self,
    ) -> Result<
        (
            cablepilot_core::domain::master::Company,
            AuthContext,
            Vec<cablepilot_core::domain::master::Warehouse>,
            Vec<Sku>,
            Vec<CableReel>,
        ),
        AppError,
    > {
        let (company, actor) = self.attachment_context().await?;
        actor.require(permission::INVENTORY_VIEW)?;
        let warehouses = self.setup.warehouses(company.tenant_id).await?;
        let skus = self.setup.skus(company.tenant_id).await?;
        let reels = self.inventory.list_reels(company.tenant_id).await?;
        Ok((company, actor, warehouses, skus, reels))
    }

    async fn stock_dimension_scope(
        &self,
        company: &cablepilot_core::domain::master::Company,
        actor: &AuthContext,
        warehouse_id: Uuid,
        sku_id: Uuid,
        required_permission: Option<&str>,
    ) -> Result<(), AppError> {
        if let Some(required) = required_permission {
            actor.require(required)?;
        } else if !actor.can(permission::INVENTORY_ADJUST)
            && !actor.can(permission::PURCHASE_MANAGE)
        {
            return Err(AppError::Forbidden(
                "库存规划需要 inventory.adjust 或 purchase.order.manage".into(),
            ));
        }
        let warehouse = self
            .setup
            .warehouses(company.tenant_id)
            .await?
            .into_iter()
            .find(|warehouse| warehouse.id == warehouse_id)
            .ok_or_else(|| AppError::NotFound(format!("仓库 {warehouse_id}")))?;
        if warehouse.organization_id != company.organization_id
            || !actor.allows_warehouse("warehouse", company.organization_id, warehouse_id)
            || !actor.allows_object(
                "warehouse",
                company.organization_id,
                Some(warehouse_id),
                None,
                &[],
                warehouse_id,
            )
        {
            return Err(AppError::Forbidden(format!(
                "当前授权范围不含仓库 {warehouse_id}"
            )));
        }
        let sku = self.setup.get_sku(company.tenant_id, sku_id).await?;
        if !actor.allows_object("sku", company.organization_id, None, None, &[], sku.id) {
            return Err(AppError::Forbidden(format!(
                "当前授权范围不含商品 {sku_id}"
            )));
        }
        if sku.reel_tracked {
            let reels = self.inventory.list_reels(company.tenant_id).await?;
            if !actor.allows_warehouse("reel", company.organization_id, warehouse_id)
                || reels
                    .iter()
                    .filter(|reel| reel.warehouse_id == warehouse_id && reel.sku_id == sku.id)
                    .any(|reel| {
                        !actor.allows_object(
                            "reel",
                            company.organization_id,
                            Some(warehouse_id),
                            None,
                            &[],
                            reel.id,
                        )
                    })
            {
                return Err(AppError::Forbidden(format!(
                    "当前授权范围不含仓库 {warehouse_id} 的盘号库存证据"
                )));
            }
        }
        Ok(())
    }

    async fn scoped_zone(
        &self,
        company: &cablepilot_core::domain::master::Company,
        actor: &AuthContext,
        warehouse_id: Uuid,
        zone_id: WarehouseZoneId,
    ) -> Result<WarehouseZone, AppError> {
        let zone = self
            .db
            .list_warehouse_zones(company.tenant_id, company.organization_id, warehouse_id)
            .await?
            .into_iter()
            .find(|zone| zone.id == zone_id)
            .ok_or_else(|| AppError::NotFound(format!("区域 {zone_id}")))?;
        if !actor.allows_object(
            "warehouse",
            company.organization_id,
            Some(warehouse_id),
            None,
            &[],
            zone.id,
        ) {
            return Err(AppError::Forbidden(format!(
                "当前授权范围不含区域对象 {zone_id}"
            )));
        }
        Ok(zone)
    }

    async fn scoped_rack(
        &self,
        company: &cablepilot_core::domain::master::Company,
        actor: &AuthContext,
        warehouse_id: Uuid,
        rack_id: Uuid,
    ) -> Result<WarehouseRack, AppError> {
        let rack = self
            .db
            .list_warehouse_racks(company.tenant_id, company.organization_id, warehouse_id)
            .await?
            .into_iter()
            .find(|rack| rack.id == rack_id)
            .ok_or_else(|| AppError::NotFound(format!("货架 {rack_id}")))?;
        if !actor.allows_object(
            "warehouse",
            company.organization_id,
            Some(warehouse_id),
            None,
            &[],
            rack.id,
        ) {
            return Err(AppError::Forbidden(format!(
                "当前授权范围不含货架对象 {rack_id}"
            )));
        }
        Ok(rack)
    }

    async fn scoped_location(
        &self,
        company: &cablepilot_core::domain::master::Company,
        actor: &AuthContext,
        warehouse_id: Uuid,
        location_id: WarehouseLocationId,
    ) -> Result<WarehouseLocation, AppError> {
        let location = self
            .db
            .list_warehouse_locations(company.tenant_id, company.organization_id, warehouse_id)
            .await?
            .into_iter()
            .find(|location| location.id == location_id)
            .ok_or_else(|| AppError::NotFound(format!("库位 {location_id}")))?;
        if !actor.allows_object(
            "warehouse",
            company.organization_id,
            Some(warehouse_id),
            None,
            &[],
            location.id,
        ) {
            return Err(AppError::Forbidden(format!(
                "当前授权范围不含库位对象 {location_id}"
            )));
        }
        Ok(location)
    }

    async fn scoped_reel(
        &self,
        company: &cablepilot_core::domain::master::Company,
        actor: &AuthContext,
        reel_id: ReelId,
    ) -> Result<CableReel, AppError> {
        let reel = self
            .inventory
            .list_reels(company.tenant_id)
            .await?
            .into_iter()
            .find(|reel| reel.id == reel_id)
            .ok_or_else(|| AppError::NotFound(format!("盘号 {reel_id}")))?;
        if !actor.allows_warehouse("reel", company.organization_id, reel.warehouse_id)
            || !actor.allows_object(
                "reel",
                company.organization_id,
                Some(reel.warehouse_id),
                None,
                &[],
                reel.id,
            )
        {
            return Err(AppError::Forbidden(format!(
                "当前授权范围不含盘号对象 {reel_id}"
            )));
        }
        Ok(reel)
    }

    async fn scoped_location_move(
        &self,
        move_id: Uuid,
    ) -> Result<
        (
            cablepilot_core::domain::master::Company,
            AuthContext,
            ReelLocationMove,
            CableReel,
        ),
        AppError,
    > {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        let movement = self
            .inventory
            .get_reel_location_move(company.tenant_id, company.organization_id, move_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("移库单 {move_id}")))?;
        let (_, actor) = self.location_scope(false, movement.warehouse_id).await?;
        if !actor.allows_object(
            "warehouse",
            company.organization_id,
            Some(movement.warehouse_id),
            None,
            &[],
            movement.id,
        ) {
            return Err(AppError::Forbidden(format!(
                "当前授权范围不含移库单对象 {move_id}"
            )));
        }
        let reel = self.scoped_reel(&company, &actor, movement.reel_id).await?;
        if reel.warehouse_id != movement.warehouse_id {
            return Err(AppError::NotFound(format!("移库单 {move_id}")));
        }
        Ok((company, actor, movement, reel))
    }
}

fn stock_dimension_visible(
    company: &cablepilot_core::domain::master::Company,
    actor: &AuthContext,
    warehouses: &[cablepilot_core::domain::master::Warehouse],
    skus: &[Sku],
    reels: &[CableReel],
    warehouse_id: Uuid,
    sku_id: Uuid,
) -> bool {
    let Some(warehouse) = warehouses
        .iter()
        .find(|warehouse| warehouse.id == warehouse_id)
    else {
        return false;
    };
    let Some(sku) = skus.iter().find(|sku| sku.id == sku_id) else {
        return false;
    };
    if warehouse.organization_id != company.organization_id
        || !actor.allows_warehouse("warehouse", company.organization_id, warehouse_id)
        || !actor.allows_object(
            "warehouse",
            company.organization_id,
            Some(warehouse_id),
            None,
            &[],
            warehouse_id,
        )
        || !actor.allows_object("sku", company.organization_id, None, None, &[], sku_id)
    {
        return false;
    }
    !sku.reel_tracked
        || (actor.allows_warehouse("reel", company.organization_id, warehouse_id)
            && reels
                .iter()
                .filter(|reel| reel.warehouse_id == warehouse_id && reel.sku_id == sku_id)
                .all(|reel| {
                    actor.allows_object(
                        "reel",
                        company.organization_id,
                        Some(warehouse_id),
                        None,
                        &[],
                        reel.id,
                    )
                }))
}

#[async_trait]
impl WorkspaceBackend for SoloBackend {
    async fn load(&self) -> Result<WorkspaceData, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        let warehouses = self.setup.warehouses(company.tenant_id).await?;
        let skus = self.setup.skus(company.tenant_id).await?;
        let reels = self.inventory.list_reels(company.tenant_id).await?;
        let partners = self.partners.list_partners(company.tenant_id, None).await?;
        let purchase_orders = self.purchase.list_orders(company.tenant_id).await?;
        let goods_receipts = self.purchase.list_receipts(company.tenant_id).await?;
        let sales_quotes = self.quotes.list_quotes(company.tenant_id).await?;
        let quality_inspections = self.list_all_quality_inspections().await?;
        let sales_orders = self.sales.list_orders(company.tenant_id).await?;
        let shipments = self
            .shipments
            .list(company.tenant_id, company.organization_id)
            .await?;
        let order_reservations = self
            .db
            .list_stock_reservations(company.tenant_id, None)
            .await?;
        let finance_documents = self
            .db
            .list_finance_documents_for_organization(company.tenant_id, company.organization_id)
            .await?;
        let finance_payments = self
            .finance
            .list_payments(company.tenant_id, company.organization_id)
            .await?;
        let finance_aging = self
            .finance
            .aging(
                company.tenant_id,
                company.organization_id,
                FinanceAgingQuery {
                    as_of: time::OffsetDateTime::now_utc().date(),
                    direction: None,
                    partner_id: None,
                    due_from: None,
                    due_to: None,
                    bucket: None,
                },
            )
            .await?;
        let transfer_orders = self
            .inventory
            .list_transfer_orders(company.tenant_id, company.organization_id)
            .await?;
        let mut warehouse_zones = Vec::new();
        let mut warehouse_racks = Vec::new();
        let mut warehouse_locations = Vec::new();
        for warehouse in &warehouses {
            warehouse_zones.extend(
                self.inventory
                    .list_warehouse_zone_trees(
                        company.tenant_id,
                        company.organization_id,
                        warehouse.id,
                    )
                    .await?,
            );
            warehouse_racks.extend(
                self.db
                    .list_warehouse_racks(company.tenant_id, company.organization_id, warehouse.id)
                    .await?,
            );
            warehouse_locations.extend(
                self.db
                    .list_warehouse_locations(
                        company.tenant_id,
                        company.organization_id,
                        warehouse.id,
                    )
                    .await?,
            );
        }
        let reel_location_moves = self
            .inventory
            .list_reel_location_moves(company.tenant_id, company.organization_id)
            .await?;
        let reel_asset_settings = self.reel_assets.settings(company.tenant_id).await?;
        let mut reel_assets = self
            .reel_assets
            .list(company.tenant_id, company.organization_id)
            .await?;
        if !reel_asset_settings.reel_asset_lending {
            reel_assets.retain(|state| state.asset.status == ReelAssetStatus::Lent);
        }
        let mut access = WorkspaceAccess::solo();
        access.display_name = self.operator.display_name().to_string();
        if !reel_asset_settings.reel_asset_lending && reel_assets.is_empty() {
            access.mark_unavailable("reel_assets");
        }
        Ok(WorkspaceData {
            access,
            company,
            warehouse: self.warehouse.clone(),
            warehouses,
            skus,
            reels,
            partners,
            purchase_orders,
            goods_receipts,
            sales_quotes,
            quality_inspections,
            sales_orders,
            shipments,
            order_reservations,
            transfer_orders,
            warehouse_zones,
            warehouse_racks,
            warehouse_locations,
            reel_location_moves,
            reel_asset_settings,
            reel_assets,
            reel_asset_partner_options: partners
                .iter()
                .map(|partner| ReelAssetPartnerOption {
                    id: partner.id,
                    partner_code: partner.partner_code.clone(),
                    display_name: partner.display_name.clone(),
                    status: partner.status,
                })
                .collect(),
            finance_documents,
            finance_payments,
            finance_aging,
        })
    }

    async fn create_sku(
        &self,
        code: &str,
        name: &str,
        reel_tracked: bool,
    ) -> Result<Sku, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.setup
            .create_sku(company.tenant_id, code, name, reel_tracked)
            .await
    }

    async fn get_sku(&self, sku_id: Uuid) -> Result<Sku, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.setup.get_sku(company.tenant_id, sku_id).await
    }

    async fn list_sku_barcodes(&self, sku_id: Uuid) -> Result<Vec<String>, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.setup.sku_barcodes(company.tenant_id, sku_id).await
    }

    async fn replace_sku_barcodes(
        &self,
        sku_id: Uuid,
        barcodes: Vec<String>,
    ) -> Result<Vec<String>, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.setup
            .set_sku_barcodes(company.tenant_id, sku_id, barcodes)
            .await
    }

    async fn update_sku(&self, input: UpdateSkuInput) -> Result<Sku, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        let current = self.setup.get_sku(company.tenant_id, input.sku_id).await?;
        self.setup
            .update_sku(
                UpdateSkuCommand {
                    tenant_id: company.tenant_id,
                    sku_id: input.sku_id,
                    name: input.name,
                    specification: input.specification,
                    reel_tracked: current.reel_tracked,
                    expected_version: input.expected_version,
                },
                self.local_user_id(),
                &input.reason,
                &input.idempotency_key,
            )
            .await
    }

    async fn set_sku_status(&self, input: SetSkuStatusInput) -> Result<Sku, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.setup
            .set_sku_status(
                company.tenant_id,
                input.sku_id,
                input.status,
                input.expected_version,
                self.local_user_id(),
                &input.reason,
                &input.idempotency_key,
            )
            .await
    }

    async fn list_attachments(
        &self,
        source_type: AttachmentSourceType,
        source_id: Uuid,
    ) -> Result<Vec<Attachment>, AppError> {
        let (company, actor) = self.attachment_context().await?;
        self.attachments
            .list(
                company.tenant_id,
                company.organization_id,
                source_type,
                source_id,
                &actor,
            )
            .await
    }

    async fn upload_attachment(
        &self,
        input: UploadAttachmentInput,
    ) -> Result<Attachment, AppError> {
        let (company, actor) = self.attachment_context().await?;
        self.attachments
            .upload(UploadAttachmentCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                source_type: input.source_type,
                source_id: input.source_id,
                original_name: input.original_name,
                declared_mime: input.declared_mime,
                visibility: input.visibility,
                idempotency_key: input.idempotency_key,
                actor,
                content: input.content,
            })
            .await
    }

    async fn list_import_jobs(
        &self,
        status: Option<ImportStatus>,
        target_type: Option<ImportTarget>,
    ) -> Result<Vec<ImportJob>, AppError> {
        let (company, actor) = self.attachment_context().await?;
        self.imports
            .list(&actor, company.organization_id, status, target_type, 50)
            .await
    }

    async fn get_import_job(&self, job_id: Uuid) -> Result<ImportJob, AppError> {
        let (company, actor) = self.attachment_context().await?;
        self.imports
            .get(&actor, company.organization_id, job_id)
            .await
    }

    async fn list_import_rows(
        &self,
        job_id: Uuid,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<ImportRow>, AppError> {
        let (company, actor) = self.attachment_context().await?;
        self.imports
            .rows(&actor, company.organization_id, job_id, limit, offset)
            .await
    }

    async fn upload_import(&self, input: UploadImportInput) -> Result<ImportJob, AppError> {
        let (company, actor) = self.attachment_context().await?;
        let job = self
            .imports
            .upload(
                &actor,
                company.organization_id,
                input.target_type,
                input.file_name,
                input.declared_mime,
                input.content,
                &input.idempotency_key,
            )
            .await?;
        let service = self.imports.clone();
        let job_id = job.id;
        let organization_id = company.organization_id;
        tokio::spawn(async move {
            if let Err(error) = service.scan(&actor, organization_id, job_id).await {
                tracing::error!(%error, %job_id, "local import scan failed");
            }
        });
        Ok(job)
    }

    async fn map_import(
        &self,
        job_id: Uuid,
        mapping: ImportMapping,
    ) -> Result<ImportJob, AppError> {
        let (company, actor) = self.attachment_context().await?;
        self.imports
            .map(&actor, company.organization_id, job_id, mapping)
            .await
    }

    async fn validate_import(&self, job_id: Uuid) -> Result<ImportJob, AppError> {
        let (company, actor) = self.attachment_context().await?;
        self.imports
            .validate(&actor, company.organization_id, job_id)
            .await
    }

    async fn commit_import(&self, job_id: Uuid) -> Result<ImportJob, AppError> {
        let (company, actor) = self.attachment_context().await?;
        let service = self.imports.clone();
        let commit_actor = actor.clone();
        let organization_id = company.organization_id;
        tokio::spawn(async move {
            if let Err(error) = service.commit(&commit_actor, organization_id, job_id).await {
                tracing::error!(%error, %job_id, "local import commit failed");
            }
        });
        self.imports.get(&actor, organization_id, job_id).await
    }

    async fn cancel_import(&self, job_id: Uuid) -> Result<ImportJob, AppError> {
        let (company, actor) = self.attachment_context().await?;
        self.imports
            .cancel(&actor, company.organization_id, job_id)
            .await
    }

    async fn retry_import(&self, job_id: Uuid) -> Result<ImportJob, AppError> {
        let (company, actor) = self.attachment_context().await?;
        let service = self.imports.clone();
        let retry_actor = actor.clone();
        let organization_id = company.organization_id;
        tokio::spawn(async move {
            if let Err(error) = service.retry(&retry_actor, organization_id, job_id).await {
                tracing::error!(%error, %job_id, "local import retry failed");
            }
        });
        self.imports.get(&actor, organization_id, job_id).await
    }

    async fn list_opening_stock(&self) -> Result<Vec<OpeningStockBatch>, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.opening_stock
            .list(company.tenant_id, company.organization_id, 100)
            .await
    }

    async fn get_opening_stock(&self, batch_id: Uuid) -> Result<OpeningStockState, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.opening_stock
            .get(company.tenant_id, company.organization_id, batch_id)
            .await
    }

    async fn create_opening_stock(
        &self,
        input: CreateOpeningStockInput,
    ) -> Result<OpeningStockState, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.opening_stock
            .create(CreateOpeningStockCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                actor_user_id: crate::config::SoloOperator::Operator.user_id(),
                file_name: input.file_name,
                declared_mime: input.declared_mime,
                content: input.content,
                idempotency_key: input.idempotency_key,
                reason: input.reason,
            })
            .await
    }

    async fn approve_opening_stock(
        &self,
        batch_id: Uuid,
        expected_version: i64,
    ) -> Result<OpeningStockState, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.opening_stock
            .approve(OpeningStockTransitionCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                actor_user_id: crate::config::SoloOperator::Reviewer.user_id(),
                batch_id,
                expected_version,
            })
            .await
    }

    async fn post_opening_stock(
        &self,
        batch_id: Uuid,
        expected_version: i64,
    ) -> Result<OpeningStockState, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.opening_stock
            .post(OpeningStockTransitionCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                actor_user_id: crate::config::SoloOperator::Reviewer.user_id(),
                batch_id,
                expected_version,
            })
            .await?;
        self.opening_stock
            .get(company.tenant_id, company.organization_id, batch_id)
            .await
    }

    async fn cancel_opening_stock(
        &self,
        batch_id: Uuid,
        expected_version: i64,
    ) -> Result<OpeningStockState, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.opening_stock
            .cancel(OpeningStockTransitionCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                actor_user_id: crate::config::SoloOperator::Operator.user_id(),
                batch_id,
                expected_version,
            })
            .await
    }

    async fn list_background_jobs(&self) -> Result<Vec<BackgroundJob>, AppError> {
        let (company, actor) = self.attachment_context().await?;
        self.background
            .list(&actor, company.organization_id, None, 100)
            .await
    }

    async fn cancel_background_job(&self, job_id: Uuid) -> Result<BackgroundJob, AppError> {
        let (company, actor) = self.attachment_context().await?;
        self.background
            .cancel(&actor, company.organization_id, job_id)
            .await
    }

    async fn retry_background_job(&self, job_id: Uuid) -> Result<BackgroundJob, AppError> {
        let (company, actor) = self.attachment_context().await?;
        self.background
            .retry(&actor, company.organization_id, job_id)
            .await
    }

    async fn download_attachment(
        &self,
        attachment_id: Uuid,
    ) -> Result<AttachmentDownload, AppError> {
        let (company, actor) = self.attachment_context().await?;
        self.attachments
            .download(
                company.tenant_id,
                company.organization_id,
                attachment_id,
                &actor,
            )
            .await
    }

    async fn verify_attachment_hash(
        &self,
        attachment_id: Uuid,
        expected_sha256: Option<&str>,
    ) -> Result<AttachmentHashVerification, AppError> {
        let (company, actor) = self.attachment_context().await?;
        self.attachments
            .verify_hash(
                company.tenant_id,
                company.organization_id,
                attachment_id,
                expected_sha256,
                &actor,
            )
            .await
    }

    async fn receive_reel(&self, input: ReceiveInput) -> Result<PostingResult, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        let cmd = ReceiveReelCommand {
            tenant_id: company.tenant_id,
            organization_id: company.organization_id,
            warehouse_id: self.warehouse.id,
            location_id: None,
            sku_id: input.sku_id,
            reel_code: input.reel_code,
            lot_code: input.lot_code,
            length_m: input.length_m,
            cost_value: input.cost_value,
            quality_status: input.quality_status,
            receipt_id: new_id(),
            line_no: 1,
            idempotency_key: new_id().to_string(),
            actor_user_id: Some(self.local_user_id()),
        };
        self.inventory.receive_reel(cmd).await
    }

    async fn cut_reel(&self, input: CutInput) -> Result<PostingResult, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        let cmd = CutReelCommand {
            tenant_id: company.tenant_id,
            organization_id: company.organization_id,
            reel_id: input.reel_id,
            planned_length_m: input.planned_length_m,
            actual_length_m: input.actual_length_m,
            loss_length_m: input.loss_length_m,
            tolerance_m: input.tolerance_m,
            issue_id: new_id(),
            idempotency_key: new_id().to_string(),
            actor_user_id: None,
        };
        self.inventory.cut_reel(cmd).await
    }

    async fn issue_whole_reel(&self, reel_id: ReelId) -> Result<PostingResult, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        let cmd = IssueWholeReelCommand {
            tenant_id: company.tenant_id,
            organization_id: company.organization_id,
            reel_id,
            issue_id: new_id(),
            idempotency_key: new_id().to_string(),
            actor_user_id: None,
        };
        self.inventory.issue_whole_reel(cmd).await
    }

    async fn transfer_reel(
        &self,
        input: TransferReelInput,
    ) -> Result<TransferReelResult, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.inventory
            .transfer_reel(TransferReelCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                reel_id: input.reel_id,
                from_warehouse_id: input.from_warehouse_id,
                to_warehouse_id: input.to_warehouse_id,
                reason: input.reason,
                transfer_id: input.operation_id,
                expected_version: input.expected_version,
                idempotency_key: input.idempotency_key,
                actor_user_id: Some(self.local_user_id()),
            })
            .await
    }

    async fn list_transfer_orders(&self) -> Result<Vec<TransferOrderResult>, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.inventory
            .list_transfer_orders(company.tenant_id, company.organization_id)
            .await
    }

    async fn get_transfer_order(
        &self,
        transfer_order_id: Uuid,
    ) -> Result<TransferOrderResult, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.inventory
            .get_transfer_order(
                company.tenant_id,
                company.organization_id,
                transfer_order_id,
            )
            .await
    }

    async fn create_transfer_order(
        &self,
        input: CreateTransferInput,
    ) -> Result<TransferOrderResult, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        let lines = input
            .lines
            .into_iter()
            .map(|line| NewTransferOrderLine {
                line_no: line.line_no,
                sku_id: line.sku_id,
                reel_id: line.reel_id,
                lot_code: line.lot_code,
                quality_status: line.quality_status,
                quantity: line.quantity,
                unit_cost_value: line.unit_cost_value,
            })
            .collect();
        self.inventory
            .create_transfer_order(CreateTransferOrderCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                from_warehouse_id: input.from_warehouse_id,
                to_warehouse_id: input.to_warehouse_id,
                note: input.note,
                lines,
                idempotency_key: input.idempotency_key,
                actor_user_id: Some(self.local_user_id()),
            })
            .await
    }

    async fn apply_transfer_order_action(
        &self,
        input: TransferOrderActionInput,
    ) -> Result<TransferOrderResult, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        let command = TransferOrderCommand {
            tenant_id: company.tenant_id,
            organization_id: company.organization_id,
            transfer_order_id: input.transfer_order_id,
            expected_version: input.expected_version,
            idempotency_key: input.idempotency_key,
            actor_user_id: Some(self.local_user_id()),
        };
        match input.operation {
            TransferOrderAction::Submit => self.inventory.submit_transfer_order(command).await,
            TransferOrderAction::Approve => self.inventory.approve_transfer_order(command).await,
            TransferOrderAction::Ship => self.inventory.ship_transfer_order(command).await,
            TransferOrderAction::InTransit => {
                self.inventory.mark_transfer_in_transit(command).await
            }
            TransferOrderAction::Cancel => self.inventory.cancel_transfer_order(command).await,
        }
    }

    async fn receive_transfer_line(
        &self,
        input: ReceiveTransferLineInput,
    ) -> Result<TransferOrderResult, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.inventory
            .receive_transfer_line(ReceiveTransferLineCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                transfer_order_id: input.transfer_order_id,
                line_id: input.line_id,
                received_qty: input.received_qty,
                expected_version: input.expected_version,
                idempotency_key: input.idempotency_key,
                actor_user_id: Some(self.local_user_id()),
            })
            .await
    }

    async fn close_transfer_order(
        &self,
        input: CloseTransferInput,
    ) -> Result<TransferOrderResult, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.inventory
            .close_transfer_order_with_difference(CloseTransferDifferenceCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                transfer_order_id: input.transfer_order_id,
                reason: input.reason,
                approved_by: self.local_user_id(),
                expected_version: input.expected_version,
                idempotency_key: input.idempotency_key,
                actor_user_id: Some(self.local_user_id()),
            })
            .await
    }

    async fn list_warehouse_zones(
        &self,
        warehouse_id: Uuid,
    ) -> Result<Vec<WarehouseZoneTree>, AppError> {
        let (company, actor) = self.location_scope(false, warehouse_id).await?;
        let allows = |id: Uuid| {
            actor.allows_object(
                "warehouse",
                company.organization_id,
                Some(warehouse_id),
                None,
                &[],
                id,
            )
        };
        Ok(self
            .inventory
            .list_warehouse_zone_trees(company.tenant_id, company.organization_id, warehouse_id)
            .await?
            .into_iter()
            .filter(|tree| allows(tree.zone.id))
            .map(|mut tree| {
                tree.racks.retain(|rack| allows(rack.rack.id));
                for rack in &mut tree.racks {
                    rack.locations.retain(|location| allows(location.id));
                }
                tree
            })
            .collect())
    }

    async fn create_warehouse_zone(
        &self,
        input: CreateWarehouseZoneInput,
    ) -> Result<WarehouseZone, AppError> {
        let (company, _) = self.location_scope(true, input.warehouse_id).await?;
        self.inventory
            .create_warehouse_zone(CreateWarehouseZoneCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                warehouse_id: input.warehouse_id,
                code: input.code,
                name: input.name,
                zone_type: input.zone_type,
                idempotency_key: input.idempotency_key,
                actor_user_id: Some(self.local_user_id()),
            })
            .await
    }

    async fn update_warehouse_zone(
        &self,
        input: UpdateWarehouseZoneInput,
    ) -> Result<WarehouseZone, AppError> {
        let (company, actor) = self.location_scope(true, input.warehouse_id).await?;
        self.scoped_zone(&company, &actor, input.warehouse_id, input.zone_id)
            .await?;
        self.inventory
            .update_warehouse_zone(UpdateWarehouseZoneCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                warehouse_id: input.warehouse_id,
                zone_id: input.zone_id,
                name: input.name,
                zone_type: input.zone_type,
                expected_version: input.expected_version,
                idempotency_key: input.idempotency_key,
                actor_user_id: Some(self.local_user_id()),
            })
            .await
    }

    async fn set_warehouse_zone_status(
        &self,
        input: SetWarehouseZoneStatusInput,
    ) -> Result<WarehouseZone, AppError> {
        let (company, actor) = self.location_scope(true, input.warehouse_id).await?;
        self.scoped_zone(&company, &actor, input.warehouse_id, input.zone_id)
            .await?;
        self.inventory
            .set_warehouse_zone_status(SetWarehouseZoneStatusCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                warehouse_id: input.warehouse_id,
                zone_id: input.zone_id,
                is_active: input.is_active,
                expected_version: input.expected_version,
                idempotency_key: input.idempotency_key,
                actor_user_id: Some(self.local_user_id()),
            })
            .await
    }

    async fn list_warehouse_racks(
        &self,
        warehouse_id: Uuid,
    ) -> Result<Vec<WarehouseRack>, AppError> {
        let (company, actor) = self.location_scope(false, warehouse_id).await?;
        Ok(self
            .db
            .list_warehouse_racks(company.tenant_id, company.organization_id, warehouse_id)
            .await?
            .into_iter()
            .filter(|rack| {
                actor.allows_object(
                    "warehouse",
                    company.organization_id,
                    Some(warehouse_id),
                    None,
                    &[],
                    rack.id,
                )
            })
            .collect())
    }

    async fn create_warehouse_rack(
        &self,
        input: CreateWarehouseRackInput,
    ) -> Result<WarehouseRack, AppError> {
        let (company, actor) = self.location_scope(true, input.warehouse_id).await?;
        self.scoped_zone(&company, &actor, input.warehouse_id, input.zone_id)
            .await?;
        self.inventory
            .create_warehouse_rack(CreateWarehouseRackCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                warehouse_id: input.warehouse_id,
                zone_id: input.zone_id,
                code: input.code,
                name: input.name,
                idempotency_key: input.idempotency_key,
                actor_user_id: Some(self.local_user_id()),
            })
            .await
    }

    async fn list_warehouse_locations(
        &self,
        warehouse_id: Uuid,
    ) -> Result<Vec<WarehouseLocation>, AppError> {
        let (company, actor) = self.location_scope(false, warehouse_id).await?;
        Ok(self
            .db
            .list_warehouse_locations(company.tenant_id, company.organization_id, warehouse_id)
            .await?
            .into_iter()
            .filter(|location| {
                actor.allows_object(
                    "warehouse",
                    company.organization_id,
                    Some(warehouse_id),
                    None,
                    &[],
                    location.id,
                )
            })
            .collect())
    }

    async fn create_warehouse_location(
        &self,
        input: CreateWarehouseLocationInput,
    ) -> Result<WarehouseLocation, AppError> {
        let (company, actor) = self.location_scope(true, input.warehouse_id).await?;
        self.scoped_rack(&company, &actor, input.warehouse_id, input.rack_id)
            .await?;
        if let Some(parent_id) = input.parent_id {
            let parent = self
                .scoped_location(&company, &actor, input.warehouse_id, parent_id)
                .await?;
            if parent.rack_id != input.rack_id {
                return Err(AppError::Validation("父级库位必须属于所选货架".into()));
            }
        }
        self.inventory
            .create_warehouse_location(CreateWarehouseLocationCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                warehouse_id: input.warehouse_id,
                rack_id: input.rack_id,
                parent_id: input.parent_id,
                code: input.code,
                name: input.name,
                location_type: input.location_type,
                picking_sequence: input.picking_sequence,
                is_active: input.is_active,
                idempotency_key: input.idempotency_key,
                actor_user_id: Some(self.local_user_id()),
            })
            .await
    }

    async fn list_reel_location_moves(&self) -> Result<Vec<ReelLocationMove>, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        let moves = self
            .inventory
            .list_reel_location_moves(company.tenant_id, company.organization_id)
            .await?;
        let mut visible = Vec::new();
        for movement in moves {
            match self.scoped_location_move(movement.id).await {
                Ok(_) => visible.push(movement),
                Err(AppError::Forbidden(_) | AppError::NotFound(_)) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(visible)
    }

    async fn get_reel_location_move(&self, move_id: Uuid) -> Result<ReelLocationMove, AppError> {
        self.scoped_location_move(move_id)
            .await
            .map(|(_, _, movement, _)| movement)
    }

    async fn create_reel_location_move(
        &self,
        input: CreateReelLocationMoveInput,
    ) -> Result<ReelLocationMove, AppError> {
        let (company, actor) = self.location_scope(true, input.warehouse_id).await?;
        let from = self
            .scoped_location(&company, &actor, input.warehouse_id, input.from_location_id)
            .await?;
        let _to = self
            .scoped_location(&company, &actor, input.warehouse_id, input.to_location_id)
            .await?;
        let reel = self.scoped_reel(&company, &actor, input.reel_id).await?;
        if reel.warehouse_id != input.warehouse_id || reel.location_id != Some(from.id) {
            return Err(AppError::Validation(
                "盘号当前仓库或库位与移库来源不一致".into(),
            ));
        }
        self.inventory
            .create_reel_location_move(CreateReelLocationMoveCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                warehouse_id: input.warehouse_id,
                document_no: input.document_no,
                reel_id: input.reel_id,
                from_location_id: input.from_location_id,
                to_location_id: input.to_location_id,
                reason: input.reason,
                created_by: self.local_user_id(),
                idempotency_key: input.idempotency_key,
            })
            .await
    }

    async fn post_reel_location_move(
        &self,
        input: PostReelLocationMoveInput,
    ) -> Result<ReelLocationMoveResult, AppError> {
        let (company, actor, movement, _) = self.scoped_location_move(input.move_id).await?;
        actor.require(permission::INVENTORY_ADJUST)?;
        self.inventory
            .post_reel_location_move(PostReelLocationMoveCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                warehouse_id: movement.warehouse_id,
                move_id: input.move_id,
                expected_document_version: input.expected_document_version,
                expected_reel_version: input.expected_reel_version,
                posted_by: self.local_user_id(),
                idempotency_key: input.idempotency_key,
            })
            .await
    }

    async fn get_reel_asset_settings(&self) -> Result<CompanySettings, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.reel_asset_scope(false).await?;
        self.reel_assets.settings(company.tenant_id).await
    }

    async fn update_reel_asset_settings(
        &self,
        input: UpdateReelAssetSettingsInput,
    ) -> Result<CompanySettings, AppError> {
        let (company, actor) = self.attachment_context().await?;
        actor.require(permission::ADMIN_MANAGE)?;
        self.reel_assets
            .update_settings(UpdateCompanySettingsCommand {
                tenant_id: company.tenant_id,
                actor_user_id: actor.user_id,
                reel_asset_lending: input.reel_asset_lending,
                expected_version: input.expected_version,
                idempotency_key: input.idempotency_key,
            })
            .await
    }

    async fn list_reel_assets(&self) -> Result<Vec<ReelAssetState>, AppError> {
        let (company, actor) = self.reel_asset_scope(false).await?;
        let mut visible = Vec::new();
        for state in self
            .reel_assets
            .list(company.tenant_id, company.organization_id)
            .await?
        {
            if Self::require_reel_asset_object(&company, &actor, state.asset.id, false).is_ok() {
                visible.push(state);
            }
        }
        Ok(visible)
    }

    async fn get_reel_asset(&self, asset_id: Uuid) -> Result<ReelAssetState, AppError> {
        let (company, actor) = self.reel_asset_scope(false).await?;
        Self::require_reel_asset_object(&company, &actor, asset_id, false)?;
        self.reel_assets
            .get(company.tenant_id, company.organization_id, asset_id)
            .await
    }

    async fn create_reel_asset(
        &self,
        input: CreateReelAssetInput,
    ) -> Result<ReelAssetState, AppError> {
        let (company, actor) = self.reel_asset_scope(true).await?;
        if let Some(partner_id) = input.owner_partner_id {
            if !actor.allows_write_object(
                "partner",
                company.organization_id,
                None,
                None,
                partner_id,
            ) {
                return Err(AppError::Forbidden(format!(
                    "当前授权范围不含往来单位 {partner_id}"
                )));
            }
        }
        self.reel_assets
            .create(CreateReelAssetCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                actor_user_id: actor.user_id,
                asset_code: input.asset_code,
                specification: input.specification,
                owner_partner_id: input.owner_partner_id,
                deposit_amount: input.deposit_amount,
                idempotency_key: input.idempotency_key,
            })
            .await
    }

    async fn transition_reel_asset(
        &self,
        input: TransitionReelAssetInput,
    ) -> Result<ReelAssetState, AppError> {
        let (company, actor) = self.reel_asset_scope(true).await?;
        Self::require_reel_asset_object(&company, &actor, input.asset_id, true)?;
        if let Some(partner_id) = input.partner_id {
            if !actor.allows_write_object(
                "partner",
                company.organization_id,
                None,
                None,
                partner_id,
            ) {
                return Err(AppError::Forbidden(format!(
                    "当前授权范围不含往来单位 {partner_id}"
                )));
            }
        }
        self.reel_assets
            .transition(ReelAssetTransitionCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                actor_user_id: actor.user_id,
                asset_id: input.asset_id,
                action: input.action,
                partner_id: input.partner_id,
                reason: input.reason,
                expected_version: input.expected_version,
                idempotency_key: input.idempotency_key,
            })
            .await
    }

    async fn set_reel_frozen(
        &self,
        input: SetReelFrozenInput,
    ) -> Result<ReelFreezeResult, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        let command = FreezeReelCommand {
            tenant_id: company.tenant_id,
            organization_id: company.organization_id,
            reel_id: input.reel_id,
            reason: input.reason,
            operation_id: input.operation_id,
            expected_version: input.expected_version,
            idempotency_key: input.idempotency_key,
            actor_user_id: Some(self.local_user_id()),
        };
        if input.frozen {
            self.inventory.freeze_reel(command).await
        } else {
            self.inventory
                .unfreeze_reel(UnfreezeReelCommand {
                    tenant_id: command.tenant_id,
                    organization_id: command.organization_id,
                    reel_id: command.reel_id,
                    reason: command.reason,
                    operation_id: command.operation_id,
                    expected_version: command.expected_version,
                    idempotency_key: command.idempotency_key,
                    actor_user_id: command.actor_user_id,
                })
                .await
        }
    }

    async fn list_order_reservations(
        &self,
        order_id: Uuid,
    ) -> Result<Vec<StockReservation>, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.sales
            .list_order_reservations(company.tenant_id, order_id)
            .await
    }

    async fn reserve_order_line(
        &self,
        input: ReserveOrderLineInput,
    ) -> Result<StockReservation, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.sales
            .reserve_order_line_with_actor(
                company.tenant_id,
                input.order_id,
                input.line_id,
                input.reel_id,
                input.quantity,
                input.allocation_rule,
                &format!("desktop-reserve-{}-{}", input.order_id, new_id()),
                Some(self.local_user_id()),
            )
            .await
    }

    async fn release_order_reservation(
        &self,
        input: ReleaseReservationInput,
    ) -> Result<StockReservation, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.sales
            .release_order_reservation_with_actor(
                company.tenant_id,
                input.order_id,
                input.reservation_id,
                input.quantity,
                input.reason,
                &format!("desktop-release-{}-{}", input.reservation_id, new_id()),
                Some(self.local_user_id()),
            )
            .await
    }

    async fn list_legacy_reservations(
        &self,
        reel_id: ReelId,
    ) -> Result<Vec<StockReservation>, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.inventory
            .list_legacy_reservations(company.tenant_id, reel_id)
            .await
    }

    async fn release_legacy_reservation(
        &self,
        input: ReleaseLegacyReservationInput,
    ) -> Result<LegacyReservationReleaseResult, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.inventory
            .release_legacy_reservation(ReleaseLegacyReservationCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                reel_id: input.reel_id,
                reservation_id: input.reservation_id,
                quantity: input.quantity,
                reason: input.reason,
                idempotency_key: input.idempotency_key,
                actor_user_id: self.local_user_id(),
            })
            .await
    }

    async fn list_partners(
        &self,
        partner_type: Option<PartnerType>,
    ) -> Result<Vec<BusinessPartner>, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.partners
            .list_partners(company.tenant_id, partner_type)
            .await
    }

    async fn create_partner(&self, input: CreatePartnerInput) -> Result<BusinessPartner, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.partners
            .create_partner(
                company.tenant_id,
                &input.partner_code,
                input.partner_type,
                &input.legal_name,
                &input.display_name,
                None,
                input.phone,
                input.email,
                input.payment_term_days,
                input.credit_limit,
            )
            .await
    }

    async fn set_partner_status(
        &self,
        partner_id: ReelId,
        blocked: bool,
        expected_version: i64,
    ) -> Result<BusinessPartner, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.partners
            .set_partner_status(company.tenant_id, partner_id, blocked, expected_version)
            .await
    }

    async fn list_contacts(&self, partner_id: ReelId) -> Result<Vec<PartnerContact>, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.partners
            .list_contacts(company.tenant_id, partner_id)
            .await
    }

    async fn add_contact(
        &self,
        partner_id: ReelId,
        input: AddContactInput,
    ) -> Result<PartnerContact, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.partners
            .add_contact(
                company.tenant_id,
                partner_id,
                &input.name,
                input.phone,
                input.email,
                input.role_title,
                input.is_primary,
            )
            .await
    }

    async fn remove_contact(
        &self,
        _partner_id: ReelId,
        contact_id: ReelId,
    ) -> Result<(), AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.partners
            .remove_contact(company.tenant_id, contact_id)
            .await
    }

    async fn list_purchase_orders(
        &self,
    ) -> Result<Vec<(PurchaseOrder, Vec<PurchaseOrderLine>)>, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.purchase.list_orders(company.tenant_id).await
    }

    async fn create_purchase_order(
        &self,
        input: CreateOrderInput,
    ) -> Result<(PurchaseOrder, Vec<PurchaseOrderLine>), AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        let lines = input
            .lines
            .into_iter()
            .map(|line| NewPurchaseOrderLine {
                sku_id: line.sku_id,
                reel_count: line.reel_count,
                expected_length: line.expected_length_m,
                unit_cost: line.unit_cost,
            })
            .collect();
        self.purchase
            .create_order(
                company.tenant_id,
                company.organization_id,
                input.supplier_id,
                self.warehouse.id,
                lines,
                input.note,
            )
            .await
    }

    async fn confirm_purchase_order(
        &self,
        order_id: Uuid,
        expected_version: i64,
    ) -> Result<PurchaseOrder, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.purchase
            .confirm_order(company.tenant_id, order_id, expected_version)
            .await
    }

    async fn cancel_purchase_order(
        &self,
        order_id: Uuid,
        expected_version: i64,
    ) -> Result<PurchaseOrder, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.purchase
            .cancel_order(company.tenant_id, order_id, expected_version)
            .await
    }

    async fn list_goods_receipts(
        &self,
    ) -> Result<Vec<(GoodsReceipt, Vec<GoodsReceiptLine>)>, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.purchase.list_receipts(company.tenant_id).await
    }

    async fn create_goods_receipt(
        &self,
        input: CreateReceiptInput,
    ) -> Result<(GoodsReceipt, Vec<GoodsReceiptLine>), AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        let lines = input
            .lines
            .into_iter()
            .map(|line| NewGoodsReceiptLine {
                purchase_order_line_id: line.purchase_order_line_id,
                sku_id: line.sku_id,
                reel_code: line.reel_code,
                lot_code: line.lot_code,
                received_length: line.received_length_m,
                cost_value: line.cost_value,
                quality_status: line.quality_status,
            })
            .collect();
        self.purchase
            .create_receipt(
                company.tenant_id,
                company.organization_id,
                input.purchase_order_id,
                self.warehouse.id,
                lines,
                input.note,
            )
            .await
    }

    async fn post_goods_receipt(&self, receipt_id: Uuid) -> Result<PostReceiptResult, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        let key = format!("desktop-post-{receipt_id}");
        let (postings, amount) = self
            .purchase
            .post_receipt(company.tenant_id, receipt_id, &key)
            .await?;
        Ok(PostReceiptResult {
            posted_lines: postings.len(),
            total_amount: amount,
        })
    }

    async fn list_purchase_returns(
        &self,
    ) -> Result<Vec<(PurchaseReturn, Vec<PurchaseReturnLine>)>, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.purchase.list_returns(company.tenant_id).await
    }

    async fn create_purchase_return(
        &self,
        input: CreatePurchaseReturnInput,
    ) -> Result<(PurchaseReturn, Vec<PurchaseReturnLine>), AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        let lines = input
            .lines
            .into_iter()
            .map(|line| NewPurchaseReturnLine {
                receipt_line_id: line.receipt_line_id,
                reel_id: line.reel_id,
                return_qty: line.return_qty,
                reason: line.reason,
            })
            .collect();
        self.purchase
            .create_return(
                company.tenant_id,
                company.organization_id,
                input.warehouse_id,
                lines,
                input.note,
            )
            .await
    }

    async fn update_purchase_return(
        &self,
        input: UpdatePurchaseReturnInput,
    ) -> Result<(PurchaseReturn, Vec<PurchaseReturnLine>), AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        let lines = input
            .lines
            .into_iter()
            .map(|line| NewPurchaseReturnLine {
                receipt_line_id: line.receipt_line_id,
                reel_id: line.reel_id,
                return_qty: line.return_qty,
                reason: line.reason,
            })
            .collect();
        self.purchase
            .update_return(
                company.tenant_id,
                input.return_id,
                lines,
                input.note,
                input.expected_version,
            )
            .await
    }

    async fn apply_purchase_return_action(
        &self,
        input: PurchaseReturnActionInput,
    ) -> Result<PurchaseReturn, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        let actor = Some(self.local_user_id());
        match input.action {
            PurchaseReturnAction::Submit => {
                self.purchase
                    .submit_return_for_approval(
                        company.tenant_id,
                        input.return_id,
                        input.expected_version,
                        actor,
                    )
                    .await
            }
            PurchaseReturnAction::Approve => {
                self.purchase
                    .approve_return(
                        company.tenant_id,
                        input.return_id,
                        input.expected_version,
                        actor,
                    )
                    .await
            }
            PurchaseReturnAction::Cancel => {
                self.purchase
                    .cancel_return(
                        company.tenant_id,
                        input.return_id,
                        input.expected_version,
                        actor,
                    )
                    .await
            }
        }
    }

    async fn post_purchase_return(
        &self,
        input: PostPurchaseReturnInput,
    ) -> Result<PurchaseReturnPostResult, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.purchase
            .post_return(
                company.tenant_id,
                input.return_id,
                input.expected_version,
                &input.idempotency_key,
                Some(self.local_user_id()),
            )
            .await
    }

    async fn list_finance_documents(&self) -> Result<Vec<FinanceDocument>, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.db
            .list_finance_documents_for_organization(company.tenant_id, company.organization_id)
            .await
    }

    async fn list_finance_payments(
        &self,
    ) -> Result<Vec<(FinancePayment, Vec<PaymentAllocation>)>, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.finance
            .list_payments(company.tenant_id, company.organization_id)
            .await
    }

    async fn finance_aging(
        &self,
        query: FinanceAgingQuery,
    ) -> Result<FinanceAgingReport, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.finance
            .aging(company.tenant_id, company.organization_id, query)
            .await
    }

    async fn record_allocated_payment(
        &self,
        input: RecordPaymentInput,
    ) -> Result<FinancePaymentResult, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.finance
            .record_allocated_payment_with_key_and_actor(
                company.tenant_id,
                company.organization_id,
                input.allocations,
                &input.method,
                input.note,
                &input.idempotency_key,
                Some(self.local_user_id()),
            )
            .await
    }

    async fn reverse_payment(
        &self,
        input: ReversePaymentInput,
    ) -> Result<FinancePaymentResult, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.finance
            .reverse_payment_with_key_and_actor(
                company.tenant_id,
                company.organization_id,
                input.payment_id,
                input.reason,
                &input.idempotency_key,
                Some(self.local_user_id()),
            )
            .await
    }

    async fn void_finance_document(
        &self,
        input: VoidFinanceDocumentInput,
    ) -> Result<FinanceDocument, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.finance
            .void_document(
                company.tenant_id,
                company.organization_id,
                input.document_id,
                self.local_user_id(),
                input.expected_version,
                &input.reason,
                &input.idempotency_key,
            )
            .await
    }

    async fn list_quotes(&self) -> Result<Vec<(SalesQuote, Vec<SalesQuoteLine>)>, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.quotes.list_quotes(company.tenant_id).await
    }

    async fn create_quote(
        &self,
        input: CreateQuoteInput,
    ) -> Result<(SalesQuote, Vec<SalesQuoteLine>), AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        let lines = input
            .lines
            .into_iter()
            .map(|line| cablepilot_core::domain::quote::NewQuoteLine {
                sku_id: line.sku_id,
                quoted_qty: line.quoted_qty,
                unit_price: line.unit_price,
            })
            .collect();
        self.quotes
            .create_quote_with_actor(
                company.tenant_id,
                company.organization_id,
                input.customer_id,
                self.warehouse.id,
                lines,
                input.valid_until,
                input.note,
                Some(self.local_user_id()),
                input.team_id,
            )
            .await
    }

    async fn submit_quote(
        &self,
        quote_id: Uuid,
        expected_version: i64,
    ) -> Result<SalesQuote, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.quotes
            .transition(company.tenant_id, quote_id, "submit", expected_version)
            .await
    }

    async fn approve_quote(
        &self,
        quote_id: Uuid,
        expected_version: i64,
    ) -> Result<SalesQuote, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.quotes
            .transition(company.tenant_id, quote_id, "approve", expected_version)
            .await
    }

    async fn reject_quote_approval(
        &self,
        quote_id: Uuid,
        expected_version: i64,
    ) -> Result<SalesQuote, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.quotes
            .transition(
                company.tenant_id,
                quote_id,
                "reject-approval",
                expected_version,
            )
            .await
    }

    async fn send_quote(
        &self,
        quote_id: Uuid,
        expected_version: i64,
    ) -> Result<SalesQuote, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.quotes
            .transition(company.tenant_id, quote_id, "send", expected_version)
            .await
    }

    async fn accept_quote(
        &self,
        quote_id: Uuid,
        expected_version: i64,
    ) -> Result<SalesQuote, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.quotes
            .transition(company.tenant_id, quote_id, "accept", expected_version)
            .await
    }

    async fn reject_quote(
        &self,
        quote_id: Uuid,
        expected_version: i64,
    ) -> Result<SalesQuote, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.quotes
            .transition(company.tenant_id, quote_id, "reject", expected_version)
            .await
    }

    async fn convert_quote_to_order(
        &self,
        quote_id: Uuid,
    ) -> Result<(SalesOrder, Vec<SalesOrderLine>), AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.quotes
            .convert_to_order(
                company.tenant_id,
                quote_id,
                &format!("desktop-convert-quote-{quote_id}"),
            )
            .await
    }

    async fn list_sales_orders(&self) -> Result<Vec<(SalesOrder, Vec<SalesOrderLine>)>, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.sales.list_orders(company.tenant_id).await
    }

    async fn create_sales_order(
        &self,
        input: CreateSalesOrderInput,
    ) -> Result<(SalesOrder, Vec<SalesOrderLine>), AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        let lines = input
            .lines
            .into_iter()
            .map(|line| cablepilot_core::domain::sales::NewSalesOrderLine {
                sku_id: line.sku_id,
                ordered_qty: line.ordered_qty,
                unit_price: line.unit_price,
            })
            .collect();
        self.sales
            .create_order_with_actor(
                company.tenant_id,
                company.organization_id,
                input.customer_id,
                self.warehouse.id,
                lines,
                input.note,
                Some(self.local_user_id()),
                input.team_id,
            )
            .await
    }

    async fn approve_sales_order(
        &self,
        order_id: Uuid,
        expected_version: i64,
    ) -> Result<SalesOrder, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.sales
            .approve_order(company.tenant_id, order_id, expected_version)
            .await
    }

    async fn reject_sales_order_approval(
        &self,
        order_id: Uuid,
        expected_version: i64,
    ) -> Result<SalesOrder, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.sales
            .reject_order_approval(company.tenant_id, order_id, expected_version)
            .await
    }

    async fn confirm_sales_order(
        &self,
        order_id: Uuid,
        expected_version: i64,
    ) -> Result<SalesOrder, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.sales
            .confirm_order(company.tenant_id, order_id, expected_version)
            .await
    }

    async fn cancel_sales_order(
        &self,
        order_id: Uuid,
        expected_version: i64,
    ) -> Result<SalesOrder, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.sales
            .cancel_order_with_actor(
                company.tenant_id,
                order_id,
                expected_version,
                None,
                Some(self.local_user_id()),
            )
            .await
    }

    async fn cancel_sales_order_with_reason(
        &self,
        order_id: Uuid,
        expected_version: i64,
        reason: String,
    ) -> Result<SalesOrder, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        let reason = (!reason.trim().is_empty()).then_some(reason);
        self.sales
            .cancel_order_with_actor(
                company.tenant_id,
                order_id,
                expected_version,
                reason,
                Some(self.local_user_id()),
            )
            .await
    }

    async fn close_sales_order_with_reason(
        &self,
        order_id: Uuid,
        expected_version: i64,
        reason: String,
    ) -> Result<SalesOrder, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        let reason = (!reason.trim().is_empty()).then_some(reason);
        self.sales
            .close_order_with_actor(
                company.tenant_id,
                order_id,
                expected_version,
                reason,
                Some(self.local_user_id()),
            )
            .await
    }

    async fn deliver_sales_line(
        &self,
        input: DeliverLineInput,
    ) -> Result<(Decimal, Decimal), AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.sales
            .deliver_line_with_actor(
                company.tenant_id,
                input.order_id,
                input.line_id,
                input.mode,
                &input.idempotency_key,
                Some(self.local_user_id()),
            )
            .await
    }

    async fn list_sales_deliveries(
        &self,
        order_id: Option<Uuid>,
    ) -> Result<Vec<(SalesDelivery, Vec<SalesDeliveryLine>)>, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.sales
            .list_deliveries(company.tenant_id, order_id)
            .await
    }

    async fn list_shipments(&self) -> Result<Vec<ShipmentState>, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.shipments
            .list(company.tenant_id, company.organization_id)
            .await
    }

    async fn get_shipment(&self, shipment_id: Uuid) -> Result<ShipmentState, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.shipments
            .get(company.tenant_id, company.organization_id, shipment_id)
            .await
    }

    async fn create_shipment(&self, input: CreateShipmentInput) -> Result<ShipmentState, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.shipments
            .create_from_delivery(CreateShipmentCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                sales_delivery_id: input.sales_delivery_id,
                document_no: input.document_no,
                carrier: input.carrier,
                tracking_no: input.tracking_no,
                actor_user_id: self.local_user_id(),
                idempotency_key: input.idempotency_key,
            })
            .await
    }

    async fn record_shipment_tracking_event(
        &self,
        input: RecordShipmentTrackingInput,
    ) -> Result<TrackingEvent, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.shipments
            .record_tracking_event(RecordTrackingEventCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                shipment_id: input.shipment_id,
                expected_version: input.expected_version,
                event_type: input.event_type,
                description: input.description,
                location: input.location,
                occurred_at: input.occurred_at,
                new_status: input.new_status,
                actor_user_id: self.local_user_id(),
                idempotency_key: input.idempotency_key,
            })
            .await
    }

    async fn create_shipment_signoff(
        &self,
        input: CreateShipmentSignoffInput,
    ) -> Result<(DeliverySignoff, Vec<SignoffLine>), AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.shipments
            .create_signoff(CreateSignoffCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                shipment_id: input.shipment_id,
                receiver_name: input.receiver_name,
                note: input.note,
                lines: input
                    .lines
                    .into_iter()
                    .map(|line| NewSignoffLine {
                        shipment_line_id: line.shipment_line_id,
                        signed_qty: line.signed_qty,
                        refused_qty: line.refused_qty,
                        unresolved_qty: line.unresolved_qty,
                    })
                    .collect(),
                actor_user_id: self.local_user_id(),
                idempotency_key: input.idempotency_key,
            })
            .await
    }

    async fn confirm_shipment_signoff(
        &self,
        input: ConfirmShipmentSignoffInput,
    ) -> Result<ShipmentState, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.shipments
            .confirm_signoff(ConfirmSignoffCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                shipment_id: input.shipment_id,
                expected_version: input.expected_version,
                signed_at: input.signed_at,
                actor_user_id: self.local_user_id(),
                idempotency_key: input.idempotency_key,
            })
            .await
    }

    async fn open_shipment_exception(
        &self,
        input: OpenShipmentExceptionInput,
    ) -> Result<DeliveryException, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.shipments
            .open_exception(OpenExceptionCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                shipment_id: input.shipment_id,
                signoff_line_id: input.signoff_line_id,
                exception_type: input.exception_type,
                description: input.description,
                actor_user_id: self.local_user_id(),
                idempotency_key: input.idempotency_key,
            })
            .await
    }

    async fn resolve_shipment_exception(
        &self,
        input: ResolveShipmentExceptionInput,
    ) -> Result<DeliveryException, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.shipments
            .resolve_exception(ResolveExceptionCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                shipment_id: input.shipment_id,
                exception_id: input.exception_id,
                expected_version: input.expected_version,
                resolution_note: input.resolution_note,
                actor_user_id: self.local_user_id(),
                idempotency_key: input.idempotency_key,
            })
            .await
    }

    async fn link_shipment_evidence(
        &self,
        input: LinkShipmentEvidenceInput,
    ) -> Result<EvidenceLink, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.shipments
            .link_evidence(LinkEvidenceCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                shipment_id: input.shipment_id,
                attachment_id: input.attachment_id,
                signoff_id: input.signoff_id,
                exception_id: input.exception_id,
                actor_user_id: self.local_user_id(),
                idempotency_key: input.idempotency_key,
            })
            .await
    }

    async fn list_invoice_requests(&self) -> Result<Vec<InvoiceRequestState>, AppError> {
        let (company, _) = self.invoice_scope(false, false).await?;
        self.invoices
            .list_requests(company.tenant_id, company.organization_id)
            .await
    }

    async fn get_invoice_request(
        &self,
        request_id: DocumentId,
    ) -> Result<InvoiceRequestDetail, AppError> {
        let (company, _) = self.invoice_scope(false, false).await?;
        self.invoices
            .get_request_detail(company.tenant_id, company.organization_id, request_id)
            .await
    }

    async fn create_invoice_request(
        &self,
        input: CreateInvoiceRequestInput,
    ) -> Result<InvoiceRequestState, AppError> {
        let (company, actor) = self.invoice_scope(true, true).await?;
        self.invoices
            .create_request(CreateInvoiceRequestCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                document_no: input.document_no,
                kind: input.kind,
                sources: input
                    .sources
                    .into_iter()
                    .map(|source| NewInvoiceRequestSource {
                        source_type: source.source_type,
                        source_document_id: source.source_document_id,
                        amount: source.amount,
                        currency: source.currency,
                    })
                    .collect(),
                amount: input.amount,
                currency: input.currency,
                original_invoice_id: input.original_invoice_id,
                actor_user_id: actor.user_id,
                idempotency_key: input.idempotency_key,
            })
            .await
    }

    async fn submit_invoice_request(
        &self,
        input: InvoiceRequestActionInput,
    ) -> Result<InvoiceRequestState, AppError> {
        let (company, actor) = self.invoice_scope(true, false).await?;
        self.invoices
            .submit_request(SubmitInvoiceRequestCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                request_id: input.request_id,
                expected_version: input.expected_version,
                actor_user_id: actor.user_id,
                idempotency_key: input.idempotency_key,
            })
            .await
    }

    async fn approve_invoice_request(
        &self,
        input: InvoiceRequestActionInput,
    ) -> Result<InvoiceRequestState, AppError> {
        let (company, actor) = self.invoice_scope(true, false).await?;
        self.invoices
            .approve_request(ApproveInvoiceRequestCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                request_id: input.request_id,
                expected_version: input.expected_version,
                actor_user_id: actor.user_id,
                idempotency_key: input.idempotency_key,
            })
            .await
    }

    async fn reject_invoice_request(
        &self,
        input: InvoiceRequestReasonInput,
    ) -> Result<InvoiceRequestState, AppError> {
        let (company, actor) = self.invoice_scope(true, false).await?;
        self.invoices
            .reject_request(RejectInvoiceRequestCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                request_id: input.request_id,
                expected_version: input.expected_version,
                reason: input.reason,
                actor_user_id: actor.user_id,
                idempotency_key: input.idempotency_key,
            })
            .await
    }

    async fn cancel_invoice_request(
        &self,
        input: InvoiceRequestReasonInput,
    ) -> Result<InvoiceRequestState, AppError> {
        let (company, actor) = self.invoice_scope(true, false).await?;
        self.invoices
            .cancel_request(CancelInvoiceRequestCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                request_id: input.request_id,
                expected_version: input.expected_version,
                reason: input.reason,
                actor_user_id: actor.user_id,
                idempotency_key: input.idempotency_key,
            })
            .await
    }

    async fn list_invoice_handoffs(
        &self,
        request_id: DocumentId,
    ) -> Result<Vec<InvoiceHandoffState>, AppError> {
        let (company, _) = self.invoice_scope(false, false).await?;
        self.invoices
            .list_handoffs(company.tenant_id, company.organization_id, request_id)
            .await
    }

    async fn get_invoice_handoff(
        &self,
        handoff_id: DocumentId,
    ) -> Result<InvoiceHandoffState, AppError> {
        let (company, _) = self.invoice_scope(false, false).await?;
        self.invoices
            .get_handoff(company.tenant_id, company.organization_id, handoff_id)
            .await
    }

    async fn queue_invoice_handoff(
        &self,
        input: QueueInvoiceHandoffInput,
    ) -> Result<InvoiceHandoffState, AppError> {
        let (company, actor) = self.invoice_scope(true, true).await?;
        self.invoices
            .queue_handoff(QueueInvoiceHandoffCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                request_id: input.request_id,
                expected_version: input.expected_version,
                provider: input.provider,
                amount: input.amount,
                actor_user_id: actor.user_id,
                idempotency_key: input.idempotency_key,
            })
            .await
    }

    async fn start_invoice_handoff(
        &self,
        input: InvoiceHandoffActionInput,
    ) -> Result<InvoiceHandoffState, AppError> {
        let (company, actor) = self.invoice_scope(true, false).await?;
        self.invoices
            .start_handoff(StartInvoiceHandoffCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                handoff_id: input.handoff_id,
                expected_version: input.expected_version,
                actor_user_id: actor.user_id,
                idempotency_key: input.idempotency_key,
            })
            .await
    }

    async fn complete_invoice_handoff(
        &self,
        input: CompleteInvoiceHandoffInput,
    ) -> Result<InvoiceHandoffState, AppError> {
        let (company, actor) = self.invoice_scope(true, false).await?;
        self.invoices
            .complete_handoff(CompleteInvoiceHandoffCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                handoff_id: input.handoff_id,
                expected_version: input.expected_version,
                attempt_id: input.attempt_id,
                outcome: input.outcome,
                provider_reference: input.provider_reference,
                external_invoice_id: input.external_invoice_id,
                failure_code: input.failure_code,
                actor_user_id: actor.user_id,
                idempotency_key: input.idempotency_key,
            })
            .await
    }

    async fn reconcile_invoice_handoff(
        &self,
        input: ReconcileInvoiceHandoffInput,
    ) -> Result<InvoiceHandoffReconciliation, AppError> {
        let (company, actor) = self.invoice_scope(true, false).await?;
        self.invoices
            .reconcile_handoff(ReconcileInvoiceHandoffCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                handoff_id: input.handoff_id,
                expected_version: input.expected_version,
                outcome: input.outcome,
                evidence: input.evidence,
                actor_user_id: actor.user_id,
                idempotency_key: input.idempotency_key,
            })
            .await
    }

    async fn list_external_invoices(
        &self,
        request_id: Option<DocumentId>,
    ) -> Result<Vec<cablepilot_core::domain::invoice::ExternalInvoice>, AppError> {
        let (company, _) = self.invoice_scope(false, false).await?;
        self.invoices
            .list_external_invoices(company.tenant_id, company.organization_id, request_id)
            .await
    }

    async fn get_external_invoice(
        &self,
        external_invoice_id: DocumentId,
    ) -> Result<cablepilot_core::domain::invoice::ExternalInvoice, AppError> {
        let (company, _) = self.invoice_scope(false, false).await?;
        self.invoices
            .get_external_invoice(
                company.tenant_id,
                company.organization_id,
                external_invoice_id,
            )
            .await
    }

    async fn create_external_invoice(
        &self,
        input: CreateExternalInvoiceInput,
    ) -> Result<cablepilot_core::domain::invoice::ExternalInvoice, AppError> {
        let (company, actor) = self.invoice_scope(true, false).await?;
        self.invoices
            .create_external_invoice(CreateExternalInvoiceCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                handoff_id: input.handoff_id,
                expected_version: input.expected_version,
                external_invoice_id: input.external_invoice_id,
                invoice_no: input.invoice_no,
                actor_user_id: actor.user_id,
                idempotency_key: input.idempotency_key,
            })
            .await
    }

    async fn list_external_invoice_events(
        &self,
        external_invoice_id: DocumentId,
    ) -> Result<Vec<cablepilot_core::domain::invoice::ExternalInvoiceEvent>, AppError> {
        let (company, _) = self.invoice_scope(false, false).await?;
        self.invoices
            .list_external_invoice_events(
                company.tenant_id,
                company.organization_id,
                external_invoice_id,
            )
            .await
    }

    async fn record_external_invoice_event(
        &self,
        input: RecordExternalInvoiceEventInput,
    ) -> Result<InvoiceEventResult, AppError> {
        let (company, actor) = self.invoice_scope(true, true).await?;
        self.invoices
            .record_external_invoice_event(RecordExternalInvoiceEventCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                external_invoice_id: input.external_invoice_id,
                event_id: input.event_id,
                sequence: input.sequence,
                kind: input.kind,
                amount: input.amount,
                currency: input.currency,
                occurred_at: input.occurred_at,
                actor_user_id: actor.user_id,
                idempotency_key: input.idempotency_key,
            })
            .await
    }

    async fn list_sales_returns(
        &self,
    ) -> Result<Vec<(SalesReturn, Vec<SalesReturnLine>)>, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.sales.list_returns(company.tenant_id).await
    }

    async fn create_sales_return(
        &self,
        input: CreateSalesReturnInput,
    ) -> Result<(SalesReturn, Vec<SalesReturnLine>), AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        let lines = input
            .lines
            .into_iter()
            .map(|line| NewSalesReturnLine {
                delivery_line_id: line.delivery_line_id,
                return_qty: line.return_qty,
                reason: line.reason,
            })
            .collect();
        self.sales
            .create_return(
                company.tenant_id,
                company.organization_id,
                input.customer_id,
                input.warehouse_id,
                lines,
                input.note,
            )
            .await
    }

    async fn apply_sales_return_action(
        &self,
        input: SalesReturnActionInput,
    ) -> Result<SalesReturn, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        let actor = Some(self.local_user_id());
        match input.action {
            SalesReturnAction::Approve => {
                self.sales
                    .approve_return_with_actor(
                        company.tenant_id,
                        input.return_id,
                        input.expected_version,
                        actor,
                    )
                    .await
            }
            SalesReturnAction::Reject => {
                self.sales
                    .reject_return_with_actor(
                        company.tenant_id,
                        input.return_id,
                        input.expected_version,
                        input.reason.unwrap_or_default(),
                        actor,
                    )
                    .await
            }
            SalesReturnAction::Cancel => {
                self.sales
                    .cancel_return_with_actor(
                        company.tenant_id,
                        input.return_id,
                        input.expected_version,
                        input.reason,
                        actor,
                    )
                    .await
            }
        }
    }

    async fn post_sales_return(
        &self,
        input: PostSalesReturnInput,
    ) -> Result<SalesReturn, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.sales
            .post_return_with_actor(
                company.tenant_id,
                input.return_id,
                input.expected_version,
                &input.idempotency_key,
                Some(self.local_user_id()),
            )
            .await
    }

    async fn record_payment(
        &self,
        document_id: Uuid,
        amount: Decimal,
        method: String,
    ) -> Result<
        (
            cablepilot_core::domain::purchase::FinancePayment,
            FinanceDocument,
        ),
        AppError,
    > {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.finance
            .record_payment(
                company.tenant_id,
                company.organization_id,
                document_id,
                amount,
                &method,
                None,
            )
            .await
    }

    async fn adjust_reel(
        &self,
        reel_id: Uuid,
        counted_length_m: Decimal,
        reason: String,
    ) -> Result<Decimal, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        let result = self
            .inventory
            .adjust_reel(cablepilot_core::services::inventory::AdjustReelCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                reel_id,
                counted_length_m,
                reason,
                adjustment_id: new_id(),
                idempotency_key: format!("desktop-adjust-{reel_id}-{}", uuid::Uuid::now_v7()),
                actor_user_id: None,
            })
            .await?;
        Ok(result.delta)
    }

    async fn reel_history(&self, reel_id: ReelId) -> Result<Vec<ReelEvent>, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.inventory
            .reel_history(company.tenant_id, reel_id)
            .await
    }

    async fn reconcile_reel(&self, reel_id: ReelId) -> Result<ReelReconciliation, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.inventory
            .reconcile_reel(company.tenant_id, company.organization_id, reel_id)
            .await
    }

    async fn list_all_quality_inspections(&self) -> Result<Vec<QualityInspection>, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.quality
            .list_inspections_for_organization(company.tenant_id, company.organization_id)
            .await
    }

    async fn list_quality_inspections(
        &self,
        reel_id: ReelId,
    ) -> Result<Vec<QualityInspection>, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.quality
            .list_inspections(company.tenant_id, company.organization_id, reel_id)
            .await
    }

    async fn get_quality_inspection(
        &self,
        inspection_id: Uuid,
    ) -> Result<QualityInspection, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.quality
            .get_inspection(company.tenant_id, company.organization_id, inspection_id)
            .await
    }

    async fn submit_quality_inspection(
        &self,
        input: SubmitQualityInput,
    ) -> Result<cablepilot_core::services::quality::QualityInspectionResult, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.quality
            .submit_inspection(
                cablepilot_core::services::quality::SubmitQualityInspectionCommand {
                    tenant_id: company.tenant_id,
                    organization_id: company.organization_id,
                    reel_id: input.reel_id,
                    reason: input.reason,
                    expected_reel_version: input.expected_reel_version,
                    idempotency_key: input.idempotency_key,
                    submitted_by: self.local_user_id(),
                },
            )
            .await
    }

    async fn decide_quality_inspection(
        &self,
        input: DecideQualityInput,
    ) -> Result<cablepilot_core::services::quality::QualityInspectionResult, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.quality
            .approve_inspection(
                cablepilot_core::services::quality::ApproveQualityInspectionCommand {
                    tenant_id: company.tenant_id,
                    organization_id: company.organization_id,
                    inspection_id: input.inspection_id,
                    decision: input.decision,
                    reason: input.reason,
                    scrap_disposition: input.scrap_disposition,
                    expected_inspection_version: input.expected_inspection_version,
                    expected_reel_version: input.expected_reel_version,
                    idempotency_key: input.idempotency_key,
                    approved_by: self.local_user_id(),
                },
            )
            .await
    }

    async fn list_managed_users(&self) -> Result<Vec<ManagedUser>, AppError> {
        Err(solo_identity_unavailable())
    }

    async fn list_roles(&self) -> Result<Vec<Role>, AppError> {
        Err(solo_identity_unavailable())
    }

    async fn authorization_catalog(&self) -> Result<AuthorizationCatalog, AppError> {
        Err(solo_identity_unavailable())
    }

    async fn managed_user_authorization(
        &self,
        _user_id: Uuid,
    ) -> Result<AuthorizationSettings, AppError> {
        Err(solo_identity_unavailable())
    }

    async fn managed_role_authorization(
        &self,
        _role_id: Uuid,
    ) -> Result<AuthorizationSettings, AppError> {
        Err(solo_identity_unavailable())
    }

    async fn replace_managed_user_authorization(
        &self,
        _user_id: Uuid,
        _input: ReplaceAuthorizationInput,
    ) -> Result<AuthorizationSettings, AppError> {
        Err(solo_identity_unavailable())
    }

    async fn replace_managed_role_authorization(
        &self,
        _role_id: Uuid,
        _input: ReplaceAuthorizationInput,
    ) -> Result<AuthorizationSettings, AppError> {
        Err(solo_identity_unavailable())
    }

    async fn create_managed_user(&self, _input: NewUserInput) -> Result<ManagedUser, AppError> {
        Err(solo_identity_unavailable())
    }

    async fn set_managed_user_status(
        &self,
        _user_id: Uuid,
        _status: UserStatus,
        _expected_version: i64,
    ) -> Result<ManagedUser, AppError> {
        Err(solo_identity_unavailable())
    }

    async fn replace_managed_user_roles(
        &self,
        _user_id: Uuid,
        _role_codes: Vec<String>,
        _expected_version: i64,
    ) -> Result<ManagedUser, AppError> {
        Err(solo_identity_unavailable())
    }

    async fn list_managed_user_sessions(
        &self,
        _user_id: Uuid,
    ) -> Result<Vec<SessionInfo>, AppError> {
        Err(solo_identity_unavailable())
    }

    async fn revoke_managed_user_session(
        &self,
        _user_id: Uuid,
        _session_id: Uuid,
    ) -> Result<SessionInfo, AppError> {
        Err(solo_identity_unavailable())
    }

    async fn managed_user_audit(&self, _user_id: Uuid) -> Result<Vec<AuditEvent>, AppError> {
        Err(solo_identity_unavailable())
    }

    async fn create_mobile_pairing(&self) -> Result<MobilePairingInfo, AppError> {
        Err(AppError::Validation("手机入库需要连接企业服务器".into()))
    }

    async fn list_mobile_devices(&self) -> Result<Vec<SessionInfo>, AppError> {
        Err(AppError::Validation("手机入库需要连接企业服务器".into()))
    }

    async fn revoke_mobile_device(&self, _session_id: Uuid) -> Result<SessionInfo, AppError> {
        Err(AppError::Validation("手机入库需要连接企业服务器".into()))
    }

    // ---------- 销售出库履约（本机 core 服务） ----------

    async fn current_user_id(&self) -> Result<Uuid, AppError> {
        Ok(self.local_user_id())
    }

    async fn ai_tools(&self) -> Result<Vec<AiTool>, AppError> {
        Ok(AiToolRegistry::catalog())
    }

    async fn invoke_ai_tool(
        &self,
        tool_name: &str,
        params: serde_json::Value,
    ) -> Result<AiToolResult, AppError> {
        let (company, actor) = self.attachment_context().await?;
        AiToolRegistry::new(self.db.clone())
            .invoke(
                company.tenant_id,
                company.organization_id,
                &actor,
                tool_name,
                &params,
            )
            .await
    }

    async fn prepare_print(&self, request: PreparePrintCommand) -> Result<PrintJob, AppError> {
        let (company, actor) = self.attachment_context().await?;
        PrintService::new(self.db.clone())
            .prepare(company.tenant_id, company.organization_id, &actor, request)
            .await
    }

    async fn get_print_job(&self, job_id: Uuid) -> Result<PrintJob, AppError> {
        let (company, actor) = self.attachment_context().await?;
        PrintService::new(self.db.clone())
            .get(company.tenant_id, company.organization_id, &actor, job_id)
            .await
    }

    async fn list_print_jobs(
        &self,
        source_type: Option<PrintSourceType>,
        source_id: Option<Uuid>,
    ) -> Result<Vec<PrintJob>, AppError> {
        let (company, actor) = self.attachment_context().await?;
        PrintService::new(self.db.clone())
            .list(
                company.tenant_id,
                company.organization_id,
                &actor,
                source_type,
                source_id,
            )
            .await
    }

    async fn begin_print_job(
        &self,
        job_id: Uuid,
        expected_version: i64,
        printer: PrintPrinter,
    ) -> Result<PrintJob, AppError> {
        let (company, actor) = self.attachment_context().await?;
        PrintService::new(self.db.clone())
            .begin_render(
                company.tenant_id,
                company.organization_id,
                &actor,
                job_id,
                expected_version,
                printer,
            )
            .await
    }

    async fn spool_print_job(
        &self,
        job_id: Uuid,
        expected_version: i64,
        pages: u32,
        output_sha256: String,
    ) -> Result<PrintJob, AppError> {
        let (company, actor) = self.attachment_context().await?;
        PrintService::new(self.db.clone())
            .mark_spooled(
                company.tenant_id,
                company.organization_id,
                &actor,
                job_id,
                expected_version,
                pages,
                output_sha256,
            )
            .await
    }

    async fn fail_print_job(
        &self,
        job_id: Uuid,
        expected_version: i64,
        error: PrintFailure,
    ) -> Result<PrintJob, AppError> {
        let (company, actor) = self.attachment_context().await?;
        PrintService::new(self.db.clone())
            .fail(
                company.tenant_id,
                company.organization_id,
                &actor,
                job_id,
                expected_version,
                error,
            )
            .await
    }

    async fn retry_print_job(
        &self,
        job_id: Uuid,
        expected_version: i64,
        printer: PrintPrinter,
    ) -> Result<PrintJob, AppError> {
        let (company, actor) = self.attachment_context().await?;
        PrintService::new(self.db.clone())
            .retry(
                company.tenant_id,
                company.organization_id,
                &actor,
                job_id,
                expected_version,
                printer,
            )
            .await
    }

    async fn record_print_export(
        &self,
        job_id: Uuid,
        expected_version: i64,
        output_sha256: String,
    ) -> Result<PrintJob, AppError> {
        let (company, actor) = self.attachment_context().await?;
        PrintService::new(self.db.clone())
            .record_export(
                company.tenant_id,
                company.organization_id,
                &actor,
                job_id,
                expected_version,
                output_sha256,
            )
            .await
    }

    async fn cancel_print_job(
        &self,
        job_id: Uuid,
        expected_version: i64,
    ) -> Result<PrintJob, AppError> {
        let (company, actor) = self.attachment_context().await?;
        PrintService::new(self.db.clone())
            .cancel(
                company.tenant_id,
                company.organization_id,
                &actor,
                job_id,
                expected_version,
            )
            .await
    }

    fn is_solo(&self) -> bool {
        true
    }

    async fn list_fulfillment_plans(&self) -> Result<Vec<FulfillmentPlanState>, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.fulfillment
            .list_plans(company.tenant_id, company.organization_id)
            .await
    }

    async fn get_fulfillment_plan(&self, plan_id: Uuid) -> Result<FulfillmentPlanState, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.fulfillment
            .get_plan(company.tenant_id, company.organization_id, plan_id)
            .await
    }

    async fn create_fulfillment_plan(
        &self,
        input: CreateFulfillmentPlanInput,
    ) -> Result<FulfillmentPlanState, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.fulfillment
            .create_plan(CreateFulfillmentPlanCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                sales_order_id: input.sales_order_id,
                customer_id: input.customer_id,
                warehouse_id: input.warehouse_id,
                document_no: input.document_no,
                allocation_rule: input.allocation_rule,
                algorithm_version: input.algorithm_version,
                created_by: self.local_user_id(),
                lines: input
                    .lines
                    .into_iter()
                    .map(|line| NewFulfillmentPlanLine {
                        line_no: line.line_no,
                        sales_order_line_id: line.sales_order_line_id,
                        reservation_id: line.reservation_id,
                        sku_id: line.sku_id,
                        reel_id: line.reel_id,
                        lot_code: line.lot_code,
                        location_code: line.location_code,
                        planned_qty: line.planned_qty,
                        tolerance: line.tolerance,
                        assigned_to: line.assigned_to,
                    })
                    .collect(),
                idempotency_key: input.idempotency_key,
            })
            .await
    }

    async fn allocate_fulfillment_plan(
        &self,
        input: AllocateFulfillmentPlanInput,
    ) -> Result<FulfillmentPlanState, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.fulfillment
            .allocate_plan(AllocateFulfillmentPlanCommand {
                plan: FulfillmentPlanCommand {
                    tenant_id: company.tenant_id,
                    organization_id: company.organization_id,
                    plan_id: input.plan_id,
                    expected_plan_version: input.expected_plan_version,
                    actor_user_id: self.local_user_id(),
                    idempotency_key: input.idempotency_key,
                },
                assignments: input
                    .assignments
                    .into_iter()
                    .map(|assignment| FulfillmentTaskAssignment {
                        plan_line_id: assignment.plan_line_id,
                        assigned_to: assignment.assigned_to,
                    })
                    .collect(),
            })
            .await
    }

    async fn revise_fulfillment_plan_line(
        &self,
        input: ReviseFulfillmentPlanLineInput,
    ) -> Result<FulfillmentPlanState, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.fulfillment
            .revise_plan_line(ReviseFulfillmentPlanLineCommand {
                plan: FulfillmentPlanCommand {
                    tenant_id: company.tenant_id,
                    organization_id: company.organization_id,
                    plan_id: input.plan_id,
                    expected_plan_version: input.expected_plan_version,
                    actor_user_id: self.local_user_id(),
                    idempotency_key: input.idempotency_key,
                },
                plan_line_id: input.plan_line_id,
                expected_plan_line_version: input.expected_plan_line_version,
                planned_qty: input.planned_qty,
                tolerance: input.tolerance,
                reason: input.reason,
            })
            .await
    }

    async fn cancel_fulfillment_plan(
        &self,
        input: CancelFulfillmentPlanInput,
    ) -> Result<FulfillmentPlanState, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.fulfillment
            .cancel_plan(CancelFulfillmentPlanCommand {
                plan: FulfillmentPlanCommand {
                    tenant_id: company.tenant_id,
                    organization_id: company.organization_id,
                    plan_id: input.plan_id,
                    expected_plan_version: input.expected_plan_version,
                    actor_user_id: self.local_user_id(),
                    idempotency_key: input.idempotency_key,
                },
                reason: input.reason,
            })
            .await
    }

    async fn apply_fulfillment_task_action(
        &self,
        input: FulfillmentTaskActionInput,
    ) -> Result<FulfillmentPlanState, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        let task = FulfillmentTaskCommand {
            tenant_id: company.tenant_id,
            organization_id: company.organization_id,
            task_id: input.task_id,
            expected_task_version: input.expected_task_version,
            actor_user_id: self.local_user_id(),
            idempotency_key: input.idempotency_key,
        };
        match input.action {
            FulfillmentTaskAction::Start => self.fulfillment.start_task(task).await,
            FulfillmentTaskAction::CompletePick | FulfillmentTaskAction::CorrectActual => {
                let actual_qty = input
                    .actual_qty
                    .ok_or_else(|| AppError::Validation("完成/修正拣货必须填写实测数量".into()))?;
                let cmd = CompleteFulfillmentPickCommand { task, actual_qty };
                if input.action == FulfillmentTaskAction::CompletePick {
                    self.fulfillment.complete_pick(cmd).await
                } else {
                    self.fulfillment.correct_actual(cmd).await
                }
            }
            FulfillmentTaskAction::UpdateLogistics => {
                self.fulfillment
                    .update_logistics(UpdateFulfillmentLogisticsCommand {
                        task,
                        carrier: input.carrier,
                        tracking_no: input.tracking_no,
                    })
                    .await
            }
            FulfillmentTaskAction::SubmitReview => self.fulfillment.submit_review(task).await,
            FulfillmentTaskAction::ApproveReview => self.fulfillment.approve_review(task).await,
            FulfillmentTaskAction::RejectReview => {
                let reason = input
                    .reason
                    .ok_or_else(|| AppError::Validation("驳回复核必须填写原因".into()))?;
                self.fulfillment
                    .reject_review(RejectFulfillmentReviewCommand { task, reason })
                    .await
            }
        }
    }

    async fn post_fulfillment_task(
        &self,
        input: FulfillmentPostInput,
    ) -> Result<FulfillmentPostingResult, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.fulfillment
            .post_task(FulfillmentTaskCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                task_id: input.task_id,
                expected_task_version: input.expected_task_version,
                actor_user_id: self.local_user_id(),
                idempotency_key: input.idempotency_key,
            })
            .await
    }

    async fn list_fulfillment_scans(&self, task_id: Uuid) -> Result<Vec<PickScanEvent>, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.fulfillment
            .list_scans(company.tenant_id, company.organization_id, task_id)
            .await
    }

    async fn record_fulfillment_scan(
        &self,
        input: RecordFulfillmentScanInput,
    ) -> Result<PickScanEvent, AppError> {
        let company = self
            .setup
            .company()
            .await?
            .ok_or_else(|| AppError::NotFound("企业账套".into()))?;
        self.fulfillment
            .record_scan(RecordFulfillmentScanCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                task_id: input.task_id,
                scan: PickScanCommand {
                    scan_key: input.scan_key,
                    content: PickScanContent {
                        sku_id: input.sku_id,
                        warehouse_id: input.warehouse_id,
                        reel_id: input.reel_id,
                        location_code: input.location_code,
                        observed_qty: input.observed_qty,
                    },
                    scanned_by: self.local_user_id(),
                    scanned_at: input.scanned_at,
                },
            })
            .await
    }
    async fn list_stock_policies(&self) -> Result<Vec<StockPolicy>, AppError> {
        let (company, actor, warehouses, skus, reels) = self.stock_read_scope().await?;
        let policies = self
            .stock_planning
            .list_policies(company.tenant_id, company.organization_id)
            .await?;
        Ok(policies
            .into_iter()
            .filter(|policy| {
                stock_dimension_visible(
                    &company,
                    &actor,
                    &warehouses,
                    &skus,
                    &reels,
                    policy.warehouse_id,
                    policy.sku_id,
                )
            })
            .collect())
    }

    async fn list_stock_alerts(
        &self,
        status: Option<StockAlertStatus>,
    ) -> Result<Vec<StockAlert>, AppError> {
        let (company, actor, warehouses, skus, reels) = self.stock_read_scope().await?;
        let alerts = self
            .stock_planning
            .list_alerts(company.tenant_id, company.organization_id, status)
            .await?;
        Ok(alerts
            .into_iter()
            .filter(|alert| {
                stock_dimension_visible(
                    &company,
                    &actor,
                    &warehouses,
                    &skus,
                    &reels,
                    alert.warehouse_id,
                    alert.sku_id,
                )
            })
            .collect())
    }

    async fn list_purchase_suggestions(&self) -> Result<Vec<PurchaseSuggestion>, AppError> {
        let (company, actor, warehouses, skus, reels) = self.stock_read_scope().await?;
        let suggestions = self
            .stock_planning
            .list_suggestions(company.tenant_id, company.organization_id)
            .await?;
        Ok(suggestions
            .into_iter()
            .filter(|suggestion| {
                stock_dimension_visible(
                    &company,
                    &actor,
                    &warehouses,
                    &skus,
                    &reels,
                    suggestion.warehouse_id,
                    suggestion.sku_id,
                )
            })
            .collect())
    }

    async fn save_stock_policy(
        &self,
        input: SaveStockPolicyInput,
    ) -> Result<StockPolicy, AppError> {
        let (company, actor) = self.attachment_context().await?;
        self.stock_dimension_scope(
            &company,
            &actor,
            input.warehouse_id,
            input.sku_id,
            Some(permission::PURCHASE_MANAGE),
        )
        .await?;
        self.stock_planning
            .save_policy(SaveStockPolicyCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                warehouse_id: input.warehouse_id,
                sku_id: input.sku_id,
                target_stock: input.target_stock,
                min_order_qty: input.min_order_qty,
                order_multiple: input.order_multiple,
                lead_time_days: input.lead_time_days,
                enabled: input.enabled,
                expected_version: input.expected_version,
                actor_user_id: self.local_user_id(),
                reason: input.reason,
                idempotency_key: input.idempotency_key,
            })
            .await
    }

    async fn refresh_stock_planning(
        &self,
        input: RefreshStockPlanningInput,
    ) -> Result<StockRefreshResult, AppError> {
        let (company, actor) = self.attachment_context().await?;
        self.stock_dimension_scope(&company, &actor, input.warehouse_id, input.sku_id, None)
            .await?;
        self.stock_planning
            .refresh(RefreshStockPlanningCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                warehouse_id: input.warehouse_id,
                sku_id: input.sku_id,
                as_of: input.as_of,
                actor_user_id: self.local_user_id(),
                idempotency_key: input.idempotency_key,
            })
            .await
    }

    async fn acknowledge_stock_alert(
        &self,
        input: AcknowledgeStockAlertInput,
    ) -> Result<StockAlert, AppError> {
        let (company, actor) = self.attachment_context().await?;
        self.stock_dimension_scope(&company, &actor, input.warehouse_id, input.sku_id, None)
            .await?;
        self.stock_planning
            .acknowledge_alert(AcknowledgeStockAlertCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                warehouse_id: input.warehouse_id,
                sku_id: input.sku_id,
                expected_episode_no: input.expected_episode_no,
                expected_policy_version: input.expected_policy_version,
                acknowledged_at: input.acknowledged_at,
                actor_user_id: self.local_user_id(),
                idempotency_key: input.idempotency_key,
            })
            .await
    }

    async fn convert_purchase_suggestion(
        &self,
        input: ConvertPurchaseSuggestionInput,
    ) -> Result<PurchaseRequestDraft, AppError> {
        let (company, actor) = self.attachment_context().await?;
        self.stock_dimension_scope(
            &company,
            &actor,
            input.warehouse_id,
            input.sku_id,
            Some(permission::PURCHASE_MANAGE),
        )
        .await?;
        if let Some(supplier_id) = input.supplier_id {
            let supplier = self
                .partners
                .get_partner(company.tenant_id, supplier_id)
                .await?;
            if !matches!(
                supplier.partner_type,
                PartnerType::Supplier | PartnerType::Both
            ) {
                return Err(AppError::Validation(
                    "采购申请供应商必须是供应商伙伴".into(),
                ));
            }
            if !actor.allows_object(
                "partner",
                company.organization_id,
                None,
                None,
                &[],
                supplier_id,
            ) {
                return Err(AppError::Forbidden(format!(
                    "当前授权范围不含供应商 {supplier_id}"
                )));
            }
        }
        self.stock_planning
            .convert_to_purchase_request_draft(ConvertPurchaseSuggestionCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                warehouse_id: input.warehouse_id,
                sku_id: input.sku_id,
                suggestion_id: input.suggestion_id,
                supplier_id: input.supplier_id,
                note: input.note,
                converted_at: input.converted_at,
                actor_user_id: self.local_user_id(),
                idempotency_key: input.idempotency_key,
            })
            .await
    }

    async fn get_purchase_request_draft(
        &self,
        draft_id: Uuid,
    ) -> Result<PurchaseRequestDraft, AppError> {
        let (company, actor) = self.attachment_context().await?;
        actor.require(permission::INVENTORY_VIEW)?;
        let draft = self
            .stock_planning
            .get_purchase_request_draft(company.tenant_id, company.organization_id, draft_id)
            .await?;
        self.stock_dimension_scope(
            &company,
            &actor,
            draft.warehouse_id,
            draft.sku_id,
            Some(permission::INVENTORY_VIEW),
        )
        .await?;
        Ok(draft)
    }
}

fn solo_identity_unavailable() -> AppError {
    AppError::Forbidden("用户管理仅在企业服务器模式可用".into())
}

// ---------- Business：CablePilot Server（HTTP） ----------

/// 企业服务器的连接信息（配对成功后保存在本机配置里）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ServerConfig {
    /// 例如 `http://192.168.1.10:8080` 或 `https://cable.example.com`。
    pub server_url: String,
    /// 配对时拿到的访问令牌。
    pub api_token: String,
}

pub struct BusinessBackend {
    http: reqwest::Client,
    config: ServerConfig,
    /// load() 时缓存的默认仓库 id（采购 / 收货单据用）。
    warehouse_id: std::sync::Mutex<Option<Uuid>>,
    /// 登录用户 ID（任务指派默认值）。
    user_id: std::sync::Mutex<Option<Uuid>>,
}

/// 登录成功返回的信息。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct LoginOutcome {
    pub token: String,
    pub display_name: String,
    pub permissions: Vec<String>,
}

#[derive(serde::Deserialize)]
struct CurrentIdentity {
    /// 服务端 `/auth/me` 返回当前用户 ID，用于界面上的任务指派默认值。
    #[serde(default)]
    user_id: Uuid,
    display_name: String,
    permissions: Vec<String>,
    #[serde(default = "reel_asset_amounts_redacted_by_default")]
    reel_asset_amounts_redacted: bool,
}

fn reel_asset_amounts_redacted_by_default() -> bool {
    true
}

impl BusinessBackend {
    /// 用户名密码登录：调 `POST /api/v1/auth/login`，成功后用会话令牌构造连接配置。
    pub async fn login(
        server_url: &str,
        login_name: &str,
        password: &str,
    ) -> Result<LoginOutcome, AppError> {
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(15))
            .build()
            .map_err(|e| AppError::Storage(format!("无法创建 HTTP 客户端：{e}")))?;
        let url = format!("{}/api/v1/auth/login", server_url.trim_end_matches('/'));
        let response = http
            .post(&url)
            .json(&serde_json::json!({ "login_name": login_name, "password": password }))
            .send()
            .await
            .map_err(|e| AppError::Storage(format!("无法连接服务器：{e}")))?;
        let outcome: LoginOutcome = decode_response(response).await?;
        Ok(outcome)
    }

    pub fn new(config: ServerConfig) -> BusinessBackend {
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(15))
            .build()
            .expect("reqwest client");
        BusinessBackend {
            http,
            config,
            warehouse_id: std::sync::Mutex::new(None),
            user_id: std::sync::Mutex::new(None),
        }
    }

    async fn optional_list<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        module: &str,
        access: &mut WorkspaceAccess,
    ) -> Result<Vec<T>, AppError> {
        match self.get_json(path).await {
            Ok(items) => Ok(items),
            Err(AppError::Forbidden(_)) => {
                access.mark_unavailable(module);
                Ok(Vec::new())
            }
            Err(error) => Err(error),
        }
    }

    /// 当前登录用户 ID；load() 已缓存，未缓存时补查一次。
    async fn cached_user_id(&self) -> Result<Uuid, AppError> {
        if let Some(id) = *self.user_id.lock().expect("user_id lock") {
            return Ok(id);
        }
        let identity: CurrentIdentity = self.get_json("/api/v1/auth/me").await?;
        *self.user_id.lock().expect("user_id lock") = Some(identity.user_id);
        Ok(identity.user_id)
    }

    /// load() 缓存的默认仓库 id；没缓存时再查一次。
    async fn default_warehouse_id(&self) -> Result<Uuid, AppError> {
        if let Some(id) = *self.warehouse_id.lock().expect("warehouse_id lock") {
            return Ok(id);
        }
        let warehouses: Vec<Warehouse> = self.get_json("/api/v1/warehouses").await?;
        let id = warehouses
            .into_iter()
            .next()
            .ok_or_else(|| AppError::Validation("服务器上还没有仓库".into()))?
            .id;
        *self.warehouse_id.lock().expect("warehouse_id lock") = Some(id);
        Ok(id)
    }

    fn base_url(&self) -> String {
        self.config.server_url.trim_end_matches('/').to_string()
    }

    /// GET 请求：成功返回 JSON，失败把服务端的 Problem Details 转成 AppError。
    async fn get_json<T: serde::de::DeserializeOwned>(&self, path: &str) -> Result<T, AppError> {
        let url = format!("{}{}", self.base_url(), path);
        let response = self
            .http
            .get(&url)
            .bearer_auth(&self.config.api_token)
            .send()
            .await
            .map_err(|e| AppError::Storage(format!("无法连接服务器：{e}")))?;
        decode_response(response).await
    }

    /// 原始字节 GET：附件下载不能经过 JSON helper，错误仍复用 Problem Details 映射。
    async fn get_bytes(&self, path: &str) -> Result<Vec<u8>, AppError> {
        let url = format!("{}{}", self.base_url(), path);
        let response = self
            .http
            .get(&url)
            .bearer_auth(&self.config.api_token)
            .send()
            .await
            .map_err(|e| AppError::Storage(format!("无法连接服务器：{e}")))?;
        let response = ensure_success(response).await?;
        response
            .bytes()
            .await
            .map(|bytes| bytes.to_vec())
            .map_err(|error| AppError::Storage(format!("附件下载响应无法读取：{error}")))
    }

    /// 写请求：自动带幂等键。
    async fn post_json<B: serde::Serialize, T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T, AppError> {
        self.post_json_with_key(path, body, &new_id().to_string())
            .await
    }

    async fn post_json_with_key<B: serde::Serialize, T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
        idempotency_key: &str,
    ) -> Result<T, AppError> {
        self.request_json_with_key(
            reqwest::Method::POST,
            path,
            Some(body),
            Some(idempotency_key),
        )
        .await
    }

    /// 完整替换请求。
    async fn put_json<B: serde::Serialize, T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T, AppError> {
        self.request_json(reqwest::Method::PUT, path, Some(body))
            .await
    }

    async fn put_json_with_key<B: serde::Serialize, T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
        idempotency_key: &str,
    ) -> Result<T, AppError> {
        self.request_json_with_key(
            reqwest::Method::PUT,
            path,
            Some(body),
            Some(idempotency_key),
        )
        .await
    }

    /// 部分更新请求。
    async fn patch_json<B: serde::Serialize, T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T, AppError> {
        self.request_json(reqwest::Method::PATCH, path, Some(body))
            .await
    }

    async fn patch_json_with_key<B: serde::Serialize, T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
        idempotency_key: &str,
    ) -> Result<T, AppError> {
        self.request_json_with_key(
            reqwest::Method::PATCH,
            path,
            Some(body),
            Some(idempotency_key),
        )
        .await
    }

    /// 删除请求。
    async fn delete_json<T: serde::de::DeserializeOwned>(&self, path: &str) -> Result<T, AppError> {
        self.request_json::<serde_json::Value, T>(reqwest::Method::DELETE, path, None)
            .await
    }

    async fn request_json<B: serde::Serialize, T: serde::de::DeserializeOwned>(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&B>,
    ) -> Result<T, AppError> {
        let idempotency_key = new_id().to_string();
        self.request_json_with_key(method, path, body, Some(&idempotency_key))
            .await
    }

    async fn request_json_with_key<B: serde::Serialize, T: serde::de::DeserializeOwned>(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&B>,
        idempotency_key: Option<&str>,
    ) -> Result<T, AppError> {
        let url = format!("{}{}", self.base_url(), path);
        let mut request = self
            .http
            .request(method, &url)
            .bearer_auth(&self.config.api_token);
        if let Some(idempotency_key) = idempotency_key {
            request = request.header("Idempotency-Key", idempotency_key);
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request
            .send()
            .await
            .map_err(|e| AppError::Storage(format!("无法连接服务器：{e:?}")))?;
        decode_response(response).await
    }
}

/// 服务端按字段权限省略的数值字段。桌面领域 DTO 仍需要完整值，因此在 HTTP
/// 边界把“未返回”安全转换为零占位；已返回的真实值原样保留。
const PERMISSION_REDACTED_NUMERIC_FIELDS: &[&str] = &[
    "unit_cost",
    "unit_cost_value",
    "cost_value",
    "cost_out",
    "remaining_cost_value",
    "shipped_cost_value",
    "received_cost_value",
    "difference_cost_value",
    "transferred_cost_value",
    "original_unit_cost",
    "cost_delta",
    "cost_amount",
    "returned_cost",
    "credit_limit",
    "recorded_remaining_cost",
    "rebuilt_from_ledger_cost",
    "unit_price",
    "purchase_price",
    "recent_purchase_price",
    "supplier_discount",
    "amount",
    "settled_amount",
    "sales_amount",
    "returned_credit",
    "credit_amount",
    "original_unit_price",
    "total_amount",
    "outstanding",
    "allocated_amount",
    "remaining_amount",
    "receivable_total",
    "payable_total",
    "overdue_total",
    "deposit_amount",
    "balance",
    "received_total",
    "refunded_total",
    "forfeited_total",
];

fn restore_permission_redacted_numeric_fields(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(object) => {
            for field in PERMISSION_REDACTED_NUMERIC_FIELDS {
                object
                    .entry((*field).to_owned())
                    .or_insert_with(|| serde_json::Value::String(Decimal::ZERO.to_string()));
            }
            for child in object.values_mut() {
                restore_permission_redacted_numeric_fields(child);
            }
        }
        serde_json::Value::Array(items) => {
            for child in items {
                restore_permission_redacted_numeric_fields(child);
            }
        }
        _ => {}
    }
}

fn decode_business_json<T: serde::de::DeserializeOwned>(
    value: serde_json::Value,
) -> Result<T, serde_json::Error> {
    // 先按原契约解析，确保授权等 deny_unknown_fields 的 DTO 不被补入额外字段。
    // 仅当服务端省略了受权限保护的数值时才启用兼容路径。
    if let Ok(value) = serde_json::from_value::<T>(value.clone()) {
        return Ok(value);
    }
    let mut value = value;
    restore_permission_redacted_numeric_fields(&mut value);
    serde_json::from_value(value)
}

/// 统一处理服务端响应：2xx 解析 JSON，4xx/5xx 读 Problem Details 里的 detail。
async fn decode_response<T: serde::de::DeserializeOwned>(
    response: reqwest::Response,
) -> Result<T, AppError> {
    let response = ensure_success(response).await?;
    let value = response
        .json::<serde_json::Value>()
        .await
        .map_err(|e| AppError::Storage(format!("服务器响应无法解析：{e}")))?;
    decode_business_json(value).map_err(|e| AppError::Storage(format!("服务器响应无法解析：{e}")))
}

/// JSON 与原始字节响应共用同一套认证和 RFC 9457 错误映射。
async fn ensure_success(response: reqwest::Response) -> Result<reqwest::Response, AppError> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let detail = response
        .json::<serde_json::Value>()
        .await
        .ok()
        .and_then(|body| {
            body.get("detail")
                .and_then(|detail| detail.as_str())
                .map(str::to_string)
        })
        .unwrap_or_else(|| format!("服务器返回 {status}"));
    Err(map_http_error(status, detail))
}

/// 4xx（包括 400/413）都是确定结果；只有 5xx 可能已经提交，需由调用方保留请求重试。
fn map_http_error(status: reqwest::StatusCode, detail: String) -> AppError {
    match status.as_u16() {
        404 => AppError::NotFound(detail),
        409 => AppError::Conflict(detail),
        401 => AppError::Validation(format!("登录已失效：{detail}")),
        403 => AppError::Forbidden(detail),
        _ if status.is_server_error() => AppError::Storage(detail),
        422 => AppError::Validation(detail),
        _ => AppError::Validation(detail),
    }
}

/// 规范标准 base64（字母表、padding、pad bit 均与服务端严格解码器一致）。
fn standard_base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut output = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let a = chunk[0];
        let b = chunk.get(1).copied().unwrap_or(0);
        let c = chunk.get(2).copied().unwrap_or(0);
        output.push(char::from(ALPHABET[(a >> 2) as usize]));
        output.push(char::from(
            ALPHABET[(((a & 0x03) << 4) | (b >> 4)) as usize],
        ));
        if chunk.len() > 1 {
            output.push(char::from(
                ALPHABET[(((b & 0x0f) << 2) | (c >> 6)) as usize],
            ));
        } else {
            output.push('=');
        }
        if chunk.len() > 2 {
            output.push(char::from(ALPHABET[(c & 0x3f) as usize]));
        } else {
            output.push('=');
        }
    }
    output
}

/// 服务端的请求体结构（与 server/src/routes 里的 JSON 契约保持一致）。
mod wire {
    use super::{Decimal, Uuid};
    use cablepilot_core::domain::attachment::{AttachmentSourceType, AttachmentVisibility};
    use cablepilot_core::domain::invoice::{
        ExternalInvoiceEventKind, InvoiceHandoffOutcome, InvoiceRequestKind,
        InvoiceRequestSourceType,
    };
    use cablepilot_core::domain::location::{
        WarehouseLocationId, WarehouseZoneId, WarehouseZoneType,
    };
    use cablepilot_core::domain::partner::PartnerStatus;
    use cablepilot_core::domain::quantity::Money;
    use cablepilot_core::domain::reel::QualityStatus;
    use cablepilot_core::domain::reel_asset::ReelAssetAction;
    use cablepilot_core::domain::shipment::{DeliveryExceptionType, ShipmentStatus};
    use serde::{Deserialize, Serialize};
    use time::OffsetDateTime;

    #[derive(Serialize)]
    pub struct UploadAttachment {
        pub source_type: AttachmentSourceType,
        pub source_id: uuid::Uuid,
        pub original_name: String,
        pub declared_mime: String,
        pub visibility: AttachmentVisibility,
        pub content_base64: String,
    }

    #[derive(Serialize)]
    pub struct CreateShipment {
        pub sales_delivery_id: Uuid,
        pub document_no: String,
        pub carrier: Option<String>,
        pub tracking_no: Option<String>,
    }

    #[derive(Serialize)]
    pub struct RecordShipmentTracking {
        pub expected_version: i64,
        pub event_type: String,
        pub description: Option<String>,
        pub location: Option<String>,
        pub occurred_at: String,
        pub new_status: Option<ShipmentStatus>,
    }

    #[derive(Serialize)]
    pub struct ShipmentSignoffLine {
        pub shipment_line_id: Uuid,
        pub signed_qty: Decimal,
        pub refused_qty: Decimal,
        pub unresolved_qty: Decimal,
    }

    #[derive(Serialize)]
    pub struct CreateShipmentSignoff {
        pub receiver_name: String,
        pub note: Option<String>,
        pub lines: Vec<ShipmentSignoffLine>,
    }

    #[derive(Deserialize)]
    pub struct ShipmentSignoffResponse {
        pub signoff: cablepilot_core::domain::shipment::DeliverySignoff,
        pub lines: Vec<cablepilot_core::domain::shipment::SignoffLine>,
    }

    #[derive(Serialize)]
    pub struct ConfirmShipmentSignoff {
        pub expected_version: i64,
        pub signed_at: String,
    }

    #[derive(Serialize)]
    pub struct OpenShipmentException {
        pub signoff_line_id: Option<Uuid>,
        pub exception_type: DeliveryExceptionType,
        pub description: String,
    }

    #[derive(Serialize)]
    pub struct ResolveShipmentException {
        pub expected_version: i64,
        pub resolution_note: String,
    }

    #[derive(Serialize)]
    pub struct LinkShipmentEvidence {
        pub attachment_id: Uuid,
        pub signoff_id: Option<Uuid>,
        pub exception_id: Option<Uuid>,
    }

    // ---------- 开票 API 请求体（身份与幂等键由 HTTP helper 注入） ----------

    #[derive(Serialize)]
    pub struct NewInvoiceRequestSource {
        pub source_type: InvoiceRequestSourceType,
        pub source_document_id: Uuid,
        pub amount: Money,
        pub currency: String,
    }

    #[derive(Serialize)]
    pub struct CreateInvoiceRequest {
        pub document_no: String,
        pub kind: InvoiceRequestKind,
        pub sources: Vec<NewInvoiceRequestSource>,
        pub amount: Money,
        pub currency: String,
        pub original_invoice_id: Option<Uuid>,
    }

    #[derive(Serialize)]
    pub struct InvoiceRequestAction {
        pub expected_version: i64,
    }

    #[derive(Serialize)]
    pub struct InvoiceRequestReasonAction {
        pub expected_version: i64,
        pub reason: String,
    }

    #[derive(Serialize)]
    pub struct QueueInvoiceHandoff {
        pub expected_version: i64,
        pub provider: String,
        pub amount: Money,
    }

    #[derive(Serialize)]
    pub struct CompleteInvoiceHandoff {
        pub expected_version: i64,
        pub attempt_id: Uuid,
        pub outcome: InvoiceHandoffOutcome,
        pub provider_reference: Option<String>,
        pub external_invoice_id: Option<Uuid>,
        pub failure_code: Option<String>,
    }

    #[derive(Serialize)]
    pub struct ReconcileInvoiceHandoff {
        pub expected_version: i64,
        pub outcome: cablepilot_core::services::invoice::InvoiceHandoffReconciliationOutcome,
        pub evidence: String,
    }

    #[derive(Serialize)]
    pub struct CreateExternalInvoice {
        pub handoff_id: Uuid,
        pub expected_version: i64,
        pub external_invoice_id: Uuid,
        pub invoice_no: String,
    }

    #[derive(Serialize)]
    pub struct RecordExternalInvoiceEvent {
        pub event_id: String,
        pub sequence: u64,
        pub kind: ExternalInvoiceEventKind,
        pub amount: Money,
        pub currency: String,
        pub occurred_at: String,
    }

    #[derive(Serialize)]
    pub struct CreateSku {
        pub code: String,
        pub name: String,
        pub reel_tracked: bool,
    }

    #[derive(Serialize)]
    pub struct UpdateSku {
        pub name: String,
        pub specification: Option<String>,
        pub expected_version: i64,
        pub reason: String,
    }

    #[derive(Serialize)]
    pub struct SkuStatusUpdate {
        pub status: cablepilot_core::domain::master::SkuStatus,
        pub expected_version: i64,
        pub reason: String,
    }

    #[derive(Serialize)]
    pub struct Receive {
        pub warehouse_id: Uuid,
        pub sku_id: Uuid,
        pub reel_code: String,
        pub lot_code: Option<String>,
        pub length_m: Decimal,
        pub cost_value: Decimal,
        pub quality_status: String,
        pub receipt_id: Uuid,
    }

    #[derive(Serialize)]
    pub struct Cut {
        pub planned_length_m: Decimal,
        pub actual_length_m: Decimal,
        pub loss_length_m: Decimal,
        pub tolerance_m: Decimal,
        pub issue_id: Uuid,
    }

    #[derive(Serialize)]
    pub struct IssueWhole {
        pub issue_id: Uuid,
    }

    #[derive(Serialize)]
    pub struct TransferReel {
        pub from_warehouse_id: Uuid,
        pub to_warehouse_id: Uuid,
        pub transfer_id: Uuid,
        pub expected_version: i64,
        pub reason: String,
    }

    #[derive(Serialize)]
    pub struct ReelFreeze {
        pub operation_id: Uuid,
        pub expected_version: i64,
        pub reason: String,
    }

    #[derive(Serialize)]
    pub struct CreateTransferLine {
        pub line_no: i32,
        pub sku_id: Uuid,
        pub reel_id: Option<Uuid>,
        pub lot_code: Option<String>,
        pub quality_status: QualityStatus,
        pub quantity: Decimal,
        pub unit_cost_value: Decimal,
    }

    #[derive(Serialize)]
    pub struct CreateTransfer {
        pub from_warehouse_id: Uuid,
        pub to_warehouse_id: Uuid,
        pub note: Option<String>,
        pub lines: Vec<CreateTransferLine>,
    }

    #[derive(Serialize)]
    pub struct TransferAction {
        pub expected_version: i64,
    }

    #[derive(Serialize)]
    pub struct ReceiveTransferLine {
        pub received_qty: Decimal,
        pub expected_version: i64,
    }

    #[derive(Serialize)]
    pub struct CloseTransfer {
        pub reason: String,
        pub expected_version: i64,
    }

    #[derive(Serialize)]
    pub struct CreateWarehouseZone {
        pub code: String,
        pub name: String,
        pub zone_type: WarehouseZoneType,
    }

    #[derive(Serialize)]
    pub struct UpdateWarehouseZone {
        pub name: String,
        pub zone_type: WarehouseZoneType,
        pub expected_version: i64,
    }

    #[derive(Serialize)]
    pub struct SetWarehouseZoneStatus {
        pub is_active: bool,
        pub expected_version: i64,
    }

    #[derive(Serialize)]
    pub struct CreateWarehouseRack {
        pub zone_id: WarehouseZoneId,
        pub code: String,
        pub name: String,
    }

    #[derive(Serialize)]
    pub struct CreateWarehouseLocation {
        pub rack_id: Uuid,
        pub parent_id: Option<WarehouseLocationId>,
        pub code: String,
        pub name: String,
        pub location_type: String,
        pub picking_sequence: i32,
        pub is_active: bool,
    }

    #[derive(Serialize)]
    pub struct CreateReelLocationMove {
        pub warehouse_id: Uuid,
        pub document_no: String,
        pub reel_id: Uuid,
        pub from_location_id: WarehouseLocationId,
        pub to_location_id: WarehouseLocationId,
        pub reason: String,
    }

    #[derive(Serialize)]
    pub struct PostReelLocationMove {
        pub expected_document_version: i64,
        pub expected_reel_version: i64,
    }

    #[derive(Serialize)]
    pub struct UpdateReelAssetSettings {
        pub reel_asset_lending: bool,
        pub expected_version: i64,
    }

    #[derive(Serialize)]
    pub struct CreateReelAsset {
        pub asset_code: String,
        pub specification: Option<String>,
        pub owner_partner_id: Option<Uuid>,
        pub deposit_amount: Decimal,
    }

    #[derive(Serialize)]
    pub struct TransitionReelAsset {
        pub action: ReelAssetAction,
        pub partner_id: Option<Uuid>,
        pub reason: Option<String>,
        pub expected_version: i64,
    }

    // ---------- 安全库存 API 请求体（身份与幂等键由 HTTP helper 注入） ----------

    #[derive(Serialize)]
    pub struct SaveStockPolicy {
        pub target_stock: Decimal,
        pub min_order_qty: Decimal,
        pub order_multiple: Decimal,
        pub lead_time_days: u32,
        pub enabled: bool,
        pub expected_version: Option<i64>,
        pub reason: String,
    }

    #[derive(Serialize)]
    pub struct RefreshStockPlanning {
        #[serde(with = "time::serde::rfc3339")]
        pub as_of: OffsetDateTime,
    }

    #[derive(Serialize)]
    pub struct AcknowledgeStockAlert {
        pub expected_episode_no: i64,
        pub expected_policy_version: i64,
        #[serde(with = "time::serde::rfc3339")]
        pub acknowledged_at: OffsetDateTime,
    }

    #[derive(Serialize)]
    pub struct ConvertPurchaseSuggestion {
        pub warehouse_id: Uuid,
        pub sku_id: Uuid,
        pub supplier_id: Option<Uuid>,
        pub note: Option<String>,
        #[serde(with = "time::serde::rfc3339")]
        pub converted_at: OffsetDateTime,
    }

    #[derive(Serialize)]
    pub struct ReserveOrderLine {
        pub line_id: Uuid,
        pub reel_id: Option<Uuid>,
        pub quantity: Decimal,
        pub allocation_rule: String,
    }

    #[derive(Serialize)]
    pub struct ReleaseOrderReservation {
        pub quantity: Decimal,
        pub reason: String,
    }

    #[derive(Serialize)]
    pub struct ReleaseLegacyReservation {
        pub quantity: Decimal,
        pub reason: String,
    }

    #[derive(Serialize)]
    pub struct OrderActionWithReason {
        pub expected_version: i64,
        pub reason: Option<String>,
    }

    #[derive(Serialize)]
    pub struct CreatePartner {
        pub partner_code: String,
        pub partner_type: String,
        pub legal_name: String,
        pub display_name: String,
        pub phone: Option<String>,
        pub email: Option<String>,
        pub payment_term_days: u32,
        pub credit_limit: Decimal,
    }

    #[derive(Serialize)]
    pub struct PartnerStatusUpdate {
        pub blocked: bool,
        pub expected_version: i64,
    }

    #[derive(Serialize)]
    pub struct AddContact {
        pub name: String,
        pub phone: Option<String>,
        pub email: Option<String>,
        pub role_title: Option<String>,
        pub is_primary: bool,
    }

    #[derive(Serialize)]
    pub struct CreateOrderLine {
        pub sku_id: Uuid,
        pub reel_count: u32,
        pub expected_length_m: Decimal,
        pub unit_cost: Decimal,
    }

    #[derive(Serialize)]
    pub struct CreateOrder {
        pub supplier_id: Uuid,
        pub warehouse_id: Uuid,
        pub note: Option<String>,
        pub lines: Vec<CreateOrderLine>,
    }

    #[derive(Serialize)]
    pub struct OrderAction {
        pub expected_version: i64,
    }

    #[derive(Serialize)]
    pub struct CreateQuoteLine {
        pub sku_id: Uuid,
        pub quoted_qty: Decimal,
        pub unit_price: Decimal,
    }

    #[derive(Serialize)]
    pub struct CreateQuote {
        pub customer_id: Uuid,
        pub warehouse_id: Uuid,
        pub team_id: Option<Uuid>,
        pub valid_until: Option<String>,
        pub note: Option<String>,
        pub lines: Vec<CreateQuoteLine>,
    }

    #[derive(Serialize)]
    pub struct CreateSalesOrderLine {
        pub sku_id: Uuid,
        pub ordered_qty: Decimal,
        pub unit_price: Decimal,
    }

    #[derive(Serialize)]
    pub struct CreateSalesOrder {
        pub customer_id: Uuid,
        pub warehouse_id: Uuid,
        pub team_id: Option<Uuid>,
        pub note: Option<String>,
        pub lines: Vec<CreateSalesOrderLine>,
    }

    #[derive(Serialize)]
    pub struct DeliverLine {
        pub mode: String,
        pub reel_id: Option<Uuid>,
        pub planned_length_m: Option<Decimal>,
        pub actual_length_m: Option<Decimal>,
        pub loss_length_m: Option<Decimal>,
        pub tolerance_m: Option<Decimal>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub quantity: Option<Decimal>,
    }

    #[derive(Serialize)]
    pub struct CreateReceiptLine {
        pub purchase_order_line_id: Option<Uuid>,
        pub sku_id: Uuid,
        pub reel_code: String,
        pub lot_code: Option<String>,
        pub received_length_m: Decimal,
        pub cost_value: Decimal,
        pub quality_status: String,
    }

    #[derive(Serialize)]
    pub struct CreateReceipt {
        pub purchase_order_id: Option<Uuid>,
        pub warehouse_id: Uuid,
        pub note: Option<String>,
        pub lines: Vec<CreateReceiptLine>,
    }

    // ---------- 履约 API 请求体（与 server/routes/fulfillment.rs 一致） ----------

    #[derive(Serialize)]
    pub struct FulfillmentPlanLineRequest {
        pub line_no: i32,
        pub sales_order_line_id: Uuid,
        pub reservation_id: Uuid,
        pub sku_id: Uuid,
        pub reel_id: Option<Uuid>,
        pub lot_code: Option<String>,
        pub location_code: Option<String>,
        pub planned_qty: Decimal,
        pub tolerance: Decimal,
        pub assigned_to: Uuid,
    }

    #[derive(Serialize)]
    pub struct CreateFulfillmentPlan {
        pub sales_order_id: Uuid,
        pub customer_id: Uuid,
        pub warehouse_id: Uuid,
        pub document_no: String,
        pub allocation_rule: String,
        pub algorithm_version: String,
        pub lines: Vec<FulfillmentPlanLineRequest>,
    }

    #[derive(Serialize)]
    pub struct FulfillmentTaskAssignmentRequest {
        pub plan_line_id: Uuid,
        pub assigned_to: Uuid,
    }

    #[derive(Serialize)]
    pub struct AllocateFulfillmentPlan {
        pub expected_plan_version: i64,
        pub assignments: Vec<FulfillmentTaskAssignmentRequest>,
    }

    #[derive(Serialize)]
    pub struct ReviseFulfillmentPlanLine {
        pub expected_plan_version: i64,
        pub plan_line_id: Uuid,
        pub expected_plan_line_version: i64,
        pub planned_qty: Decimal,
        pub tolerance: Decimal,
        pub reason: String,
    }

    #[derive(Serialize)]
    pub struct CancelFulfillmentPlan {
        pub expected_plan_version: i64,
        pub reason: String,
    }

    #[derive(Serialize)]
    pub struct FulfillmentTaskVersion {
        pub expected_task_version: i64,
    }

    #[derive(Serialize)]
    pub struct FulfillmentCompletePick {
        pub expected_task_version: i64,
        pub actual_qty: Decimal,
    }

    #[derive(Serialize)]
    pub struct FulfillmentUpdateLogistics {
        pub expected_task_version: i64,
        pub carrier: Option<String>,
        pub tracking_no: Option<String>,
    }

    #[derive(Serialize)]
    pub struct FulfillmentRejectReview {
        pub expected_task_version: i64,
        pub reason: String,
    }

    #[derive(Serialize)]
    pub struct FulfillmentScanContent {
        pub sku_id: Uuid,
        pub warehouse_id: Uuid,
        pub reel_id: Option<Uuid>,
        pub location_code: Option<String>,
        pub observed_qty: Option<Decimal>,
    }

    #[derive(Serialize)]
    pub struct FulfillmentRecordScan {
        pub scan_key: String,
        pub content: FulfillmentScanContent,
        /// 服务端会用会话身份覆盖此字段；保留是为了与接口契约一致。
        pub scanned_by: Uuid,
        pub scanned_at: String,
    }
}

#[async_trait]
impl WorkspaceBackend for BusinessBackend {
    async fn load(&self) -> Result<WorkspaceData, AppError> {
        let company: Company = self.get_json("/api/v1/company").await?;
        let identity: CurrentIdentity = self.get_json("/api/v1/auth/me").await?;
        *self.user_id.lock().expect("user_id lock") = Some(identity.user_id);
        let mut access = WorkspaceAccess {
            display_name: identity.display_name,
            permissions: identity.permissions,
            unavailable_modules: Vec::new(),
            reel_asset_amounts_redacted: identity.reel_asset_amounts_redacted,
        };
        let warehouses: Vec<Warehouse> = self
            .optional_list("/api/v1/warehouses", "warehouses", &mut access)
            .await?;
        if warehouses.is_empty()
            && !access
                .unavailable_modules
                .iter()
                .any(|module| module == "warehouses")
        {
            return Err(AppError::Validation(
                "服务器上还没有仓库，请先初始化账套".into(),
            ));
        }
        let warehouse = warehouses.first().cloned().unwrap_or_else(|| Warehouse {
            id: new_id(),
            tenant_id: company.tenant_id,
            organization_id: company.organization_id,
            code: "—".into(),
            name: "无可用仓库".into(),
        });
        let skus: Vec<Sku> = self
            .optional_list("/api/v1/skus", "skus", &mut access)
            .await?;
        let reels: Vec<CableReel> = self
            .optional_list("/api/v1/reels", "reels", &mut access)
            .await?;
        let partners: Vec<BusinessPartner> = self
            .optional_list("/api/v1/partners", "partners", &mut access)
            .await?;
        let purchase_orders: Vec<(PurchaseOrder, Vec<PurchaseOrderLine>)> = self
            .optional_list("/api/v1/purchase/orders", "purchase", &mut access)
            .await?;
        let goods_receipts: Vec<(GoodsReceipt, Vec<GoodsReceiptLine>)> = self
            .optional_list("/api/v1/purchase/receipts", "purchase", &mut access)
            .await?;
        let sales_quotes: Vec<(SalesQuote, Vec<SalesQuoteLine>)> = self
            .optional_list("/api/v1/quotes", "quotes", &mut access)
            .await?;
        let quality_inspections: Vec<QualityInspection> = self
            .optional_list("/api/v1/quality/inspections", "reels", &mut access)
            .await?;
        let sales_orders: Vec<(SalesOrder, Vec<SalesOrderLine>)> = self
            .optional_list("/api/v1/sales/orders", "sales", &mut access)
            .await?;
        let shipments: Vec<ShipmentState> = self
            .optional_list("/api/v1/shipments", "shipments", &mut access)
            .await?;
        let finance_documents: Vec<FinanceDocument> = self
            .optional_list("/api/v1/finance/documents", "finance", &mut access)
            .await?;
        let finance_available = !access
            .unavailable_modules
            .iter()
            .any(|module| module == "finance");
        let finance_payments: Vec<(FinancePayment, Vec<PaymentAllocation>)> = if finance_available {
            self.optional_list("/api/v1/finance/payments", "finance", &mut access)
                .await?
        } else {
            Vec::new()
        };
        let finance_aging = if finance_available {
            self.finance_aging(FinanceAgingQuery {
                as_of: time::OffsetDateTime::now_utc().date(),
                direction: None,
                partner_id: None,
                due_from: None,
                due_to: None,
                bucket: None,
            })
            .await?
        } else {
            FinanceAgingReport::empty(time::OffsetDateTime::now_utc().date())
        };
        let transfer_orders: Vec<TransferOrderResult> = self
            .optional_list("/api/v1/transfers", "transfers", &mut access)
            .await?;
        let mut warehouse_zones = Vec::new();
        let mut warehouse_racks = Vec::new();
        let mut warehouse_locations = Vec::new();
        for warehouse in &warehouses {
            match self.list_warehouse_zones(warehouse.id).await {
                Ok(mut zones) => warehouse_zones.append(&mut zones),
                Err(AppError::Forbidden(_)) => access.mark_unavailable("reels"),
                Err(error) => return Err(error),
            }
            match self.list_warehouse_racks(warehouse.id).await {
                Ok(mut racks) => warehouse_racks.append(&mut racks),
                Err(AppError::Forbidden(_)) => access.mark_unavailable("reels"),
                Err(error) => return Err(error),
            }
            match self.list_warehouse_locations(warehouse.id).await {
                Ok(mut locations) => warehouse_locations.append(&mut locations),
                Err(AppError::Forbidden(_)) => access.mark_unavailable("reels"),
                Err(error) => return Err(error),
            }
        }
        let reel_location_moves: Vec<ReelLocationMove> = self
            .optional_list("/api/v1/reel-location-moves", "reels", &mut access)
            .await?;
        let reel_asset_settings = match self.get_reel_asset_settings().await {
            Ok(settings) => settings,
            Err(AppError::Forbidden(_)) => {
                access.mark_unavailable("reel_assets");
                CompanySettings::disabled(company.tenant_id)
            }
            Err(error) => return Err(error),
        };
        let mut reel_assets = match self.list_reel_assets().await {
            Ok(assets) => assets,
            Err(AppError::Forbidden(_)) => {
                access.mark_unavailable("reel_assets");
                Vec::new()
            }
            Err(error) => return Err(error),
        };
        let reel_asset_partner_options = match self
            .get_json::<Vec<ReelAssetPartnerOption>>("/api/v1/reel-assets/partner-options")
            .await
        {
            Ok(partners) => partners,
            Err(AppError::Forbidden(_)) => Vec::new(),
            Err(error) => return Err(error),
        };
        if !reel_asset_settings.reel_asset_lending {
            reel_assets.retain(|state| state.asset.status == ReelAssetStatus::Lent);
            if reel_assets.is_empty() {
                access.mark_unavailable("reel_assets");
            }
        }
        let mut order_reservations = Vec::new();
        for (order, _) in &sales_orders {
            match self.list_order_reservations(order.id).await {
                Ok(mut reservations) => order_reservations.append(&mut reservations),
                Err(AppError::Forbidden(_)) => {
                    access.mark_unavailable("reservations");
                    break;
                }
                Err(error) => return Err(error),
            }
        }
        Ok(WorkspaceData {
            company,
            warehouse,
            warehouses,
            skus,
            reels,
            partners,
            purchase_orders,
            goods_receipts,
            sales_quotes,
            quality_inspections,
            sales_orders,
            shipments,
            order_reservations,
            transfer_orders,
            warehouse_zones,
            warehouse_racks,
            warehouse_locations,
            reel_location_moves,
            reel_asset_settings,
            reel_assets,
            reel_asset_partner_options,
            finance_documents,
            finance_payments,
            finance_aging,
            access,
        })
    }

    async fn create_sku(
        &self,
        code: &str,
        name: &str,
        reel_tracked: bool,
    ) -> Result<Sku, AppError> {
        self.post_json(
            "/api/v1/skus",
            &wire::CreateSku {
                code: code.to_string(),
                name: name.to_string(),
                reel_tracked,
            },
        )
        .await
    }

    async fn get_sku(&self, sku_id: Uuid) -> Result<Sku, AppError> {
        self.get_json(&format!("/api/v1/skus/{sku_id}")).await
    }

    async fn list_sku_barcodes(&self, sku_id: Uuid) -> Result<Vec<String>, AppError> {
        self.get_json(&format!("/api/v1/skus/{sku_id}/barcodes"))
            .await
    }

    async fn replace_sku_barcodes(
        &self,
        sku_id: Uuid,
        barcodes: Vec<String>,
    ) -> Result<Vec<String>, AppError> {
        self.put_json(
            &format!("/api/v1/skus/{sku_id}/barcodes"),
            &serde_json::json!({ "barcodes": barcodes }),
        )
        .await
    }

    async fn update_sku(&self, input: UpdateSkuInput) -> Result<Sku, AppError> {
        self.patch_json_with_key(
            &format!("/api/v1/skus/{}", input.sku_id),
            &wire::UpdateSku {
                name: input.name,
                specification: input.specification,
                expected_version: input.expected_version,
                reason: input.reason,
            },
            &input.idempotency_key,
        )
        .await
    }

    async fn set_sku_status(&self, input: SetSkuStatusInput) -> Result<Sku, AppError> {
        self.post_json_with_key(
            &format!("/api/v1/skus/{}/status", input.sku_id),
            &wire::SkuStatusUpdate {
                status: input.status,
                expected_version: input.expected_version,
                reason: input.reason,
            },
            &input.idempotency_key,
        )
        .await
    }

    async fn list_attachments(
        &self,
        source_type: AttachmentSourceType,
        source_id: Uuid,
    ) -> Result<Vec<Attachment>, AppError> {
        self.get_json(&format!(
            "/api/v1/attachments?source_type={}&source_id={source_id}",
            source_type.as_code()
        ))
        .await
    }

    async fn upload_attachment(
        &self,
        input: UploadAttachmentInput,
    ) -> Result<Attachment, AppError> {
        let body = wire::UploadAttachment {
            source_type: input.source_type,
            source_id: input.source_id,
            original_name: input.original_name,
            declared_mime: input.declared_mime,
            visibility: input.visibility,
            content_base64: standard_base64(&input.content),
        };
        let json = serde_json::to_vec(&body)
            .map_err(|error| AppError::Validation(format!("附件请求无法序列化：{error}")))?;
        let url = format!("{}/api/v1/attachments", self.base_url());
        let response = self
            .http
            .post(&url)
            .bearer_auth(&self.config.api_token)
            .header("Idempotency-Key", input.idempotency_key)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            // 25 MiB 文件编码后约 34 MiB，上传给足 120 秒；失败保留原请求供幂等重试。
            .timeout(std::time::Duration::from_secs(120))
            .body(json)
            .send()
            .await
            .map_err(|error| AppError::Storage(format!("无法连接服务器：{error}")))?;
        let response = ensure_success(response).await?;
        response
            .json::<Attachment>()
            .await
            .map_err(|error| AppError::Storage(format!("附件上传响应无法解析：{error}")))
    }

    async fn list_import_jobs(
        &self,
        status: Option<ImportStatus>,
        target_type: Option<ImportTarget>,
    ) -> Result<Vec<ImportJob>, AppError> {
        let mut query = Vec::new();
        if let Some(status) = status {
            query.push(format!("status={}", status.as_code()));
        }
        if let Some(target_type) = target_type {
            query.push(format!("target_type={}", target_type.as_code()));
        }
        let suffix = if query.is_empty() {
            String::new()
        } else {
            format!("?{}", query.join("&"))
        };
        self.get_json(&format!("/api/v1/imports{suffix}")).await
    }

    async fn get_import_job(&self, job_id: Uuid) -> Result<ImportJob, AppError> {
        self.get_json(&format!("/api/v1/imports/{job_id}")).await
    }

    async fn list_import_rows(
        &self,
        job_id: Uuid,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<ImportRow>, AppError> {
        self.get_json(&format!(
            "/api/v1/imports/{job_id}/rows?limit={limit}&offset={offset}"
        ))
        .await
    }

    async fn upload_import(&self, input: UploadImportInput) -> Result<ImportJob, AppError> {
        let body = serde_json::json!({
            "target_type": input.target_type,
            "file_name": input.file_name,
            "declared_mime": input.declared_mime,
            "content_base64": standard_base64(&input.content),
        });
        let json = serde_json::to_vec(&body)
            .map_err(|error| AppError::Validation(format!("导入请求无法序列化：{error}")))?;
        let url = format!("{}/api/v1/imports", self.base_url());
        let response = self
            .http
            .post(&url)
            .bearer_auth(&self.config.api_token)
            .header("Idempotency-Key", input.idempotency_key)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .timeout(std::time::Duration::from_secs(120))
            .body(json)
            .send()
            .await
            .map_err(|error| AppError::Storage(format!("无法连接服务器：{error}")))?;
        let response = ensure_success(response).await?;
        response
            .json::<ImportJob>()
            .await
            .map_err(|error| AppError::Storage(format!("导入上传响应无法解析：{error}")))
    }

    async fn map_import(
        &self,
        job_id: Uuid,
        mapping: ImportMapping,
    ) -> Result<ImportJob, AppError> {
        self.post_json(
            &format!("/api/v1/imports/{job_id}/mapping"),
            &serde_json::json!({"mapping": mapping}),
        )
        .await
    }

    async fn validate_import(&self, job_id: Uuid) -> Result<ImportJob, AppError> {
        self.post_json::<serde_json::Value, ImportJob>(
            &format!("/api/v1/imports/{job_id}/validate"),
            &serde_json::json!({}),
        )
        .await
    }

    async fn commit_import(&self, job_id: Uuid) -> Result<ImportJob, AppError> {
        self.post_json::<serde_json::Value, ImportJob>(
            &format!("/api/v1/imports/{job_id}/commit"),
            &serde_json::json!({}),
        )
        .await
    }

    async fn cancel_import(&self, job_id: Uuid) -> Result<ImportJob, AppError> {
        self.post_json::<serde_json::Value, ImportJob>(
            &format!("/api/v1/imports/{job_id}/cancel"),
            &serde_json::json!({}),
        )
        .await
    }

    async fn retry_import(&self, job_id: Uuid) -> Result<ImportJob, AppError> {
        self.post_json::<serde_json::Value, ImportJob>(
            &format!("/api/v1/imports/{job_id}/retry"),
            &serde_json::json!({}),
        )
        .await
    }

    async fn list_opening_stock(&self) -> Result<Vec<OpeningStockBatch>, AppError> {
        self.get_json("/api/v1/opening-stock?limit=100").await
    }

    async fn get_opening_stock(&self, batch_id: Uuid) -> Result<OpeningStockState, AppError> {
        self.get_json(&format!("/api/v1/opening-stock/{batch_id}"))
            .await
    }

    async fn create_opening_stock(
        &self,
        input: CreateOpeningStockInput,
    ) -> Result<OpeningStockState, AppError> {
        let body = serde_json::json!({
            "file_name": input.file_name,
            "declared_mime": input.declared_mime,
            "content_base64": standard_base64(&input.content),
            "reason": input.reason,
        });
        let json = serde_json::to_vec(&body)
            .map_err(|error| AppError::Validation(format!("期初请求无法序列化：{error}")))?;
        let url = format!("{}/api/v1/opening-stock", self.base_url());
        let response = self
            .http
            .post(&url)
            .bearer_auth(&self.config.api_token)
            .header("Idempotency-Key", input.idempotency_key)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .timeout(std::time::Duration::from_secs(120))
            .body(json)
            .send()
            .await
            .map_err(|error| AppError::Storage(format!("无法连接服务器：{error}")))?;
        let response = ensure_success(response).await?;
        response
            .json::<OpeningStockState>()
            .await
            .map_err(|error| AppError::Storage(format!("期初上传响应无法解析：{error}")))
    }

    async fn approve_opening_stock(
        &self,
        batch_id: Uuid,
        expected_version: i64,
    ) -> Result<OpeningStockState, AppError> {
        self.post_json(
            &format!("/api/v1/opening-stock/{batch_id}/approve"),
            &serde_json::json!({ "expected_version": expected_version }),
        )
        .await
    }

    async fn post_opening_stock(
        &self,
        batch_id: Uuid,
        expected_version: i64,
    ) -> Result<OpeningStockState, AppError> {
        self.post_json::<serde_json::Value, serde_json::Value>(
            &format!("/api/v1/opening-stock/{batch_id}/post"),
            &serde_json::json!({ "expected_version": expected_version }),
        )
        .await?;
        self.get_opening_stock(batch_id).await
    }

    async fn cancel_opening_stock(
        &self,
        batch_id: Uuid,
        expected_version: i64,
    ) -> Result<OpeningStockState, AppError> {
        self.post_json(
            &format!("/api/v1/opening-stock/{batch_id}/cancel"),
            &serde_json::json!({ "expected_version": expected_version }),
        )
        .await
    }

    async fn list_background_jobs(&self) -> Result<Vec<BackgroundJob>, AppError> {
        self.get_json("/api/v1/jobs?limit=100").await
    }

    async fn cancel_background_job(&self, job_id: Uuid) -> Result<BackgroundJob, AppError> {
        self.post_json(
            &format!("/api/v1/jobs/{job_id}/cancel"),
            &serde_json::json!({}),
        )
        .await
    }

    async fn retry_background_job(&self, job_id: Uuid) -> Result<BackgroundJob, AppError> {
        self.post_json(
            &format!("/api/v1/jobs/{job_id}/retry"),
            &serde_json::json!({}),
        )
        .await
    }

    async fn download_attachment(
        &self,
        attachment_id: Uuid,
    ) -> Result<AttachmentDownload, AppError> {
        let bytes = self
            .get_bytes(&format!("/api/v1/attachments/{attachment_id}/download"))
            .await?;
        let attachment: Attachment = self
            .get_json(&format!("/api/v1/attachments/{attachment_id}"))
            .await?;
        Ok(AttachmentDownload { attachment, bytes })
    }

    async fn verify_attachment_hash(
        &self,
        attachment_id: Uuid,
        expected_sha256: Option<&str>,
    ) -> Result<AttachmentHashVerification, AppError> {
        let query = expected_sha256
            .map(|expected| format!("?expected_sha256={expected}"))
            .unwrap_or_default();
        self.get_json(&format!(
            "/api/v1/attachments/{attachment_id}/verify-hash{query}"
        ))
        .await
    }

    async fn receive_reel(&self, input: ReceiveInput) -> Result<PostingResult, AppError> {
        let warehouse_id = self.default_warehouse_id().await?;
        let body = wire::Receive {
            warehouse_id,
            sku_id: input.sku_id,
            reel_code: input.reel_code,
            lot_code: input.lot_code,
            length_m: input.length_m,
            cost_value: input.cost_value,
            quality_status: input.quality_status.as_code().to_string(),
            receipt_id: new_id(),
        };
        self.post_json("/api/v1/reels/receive", &body).await
    }

    async fn cut_reel(&self, input: CutInput) -> Result<PostingResult, AppError> {
        let body = wire::Cut {
            planned_length_m: input.planned_length_m,
            actual_length_m: input.actual_length_m,
            loss_length_m: input.loss_length_m,
            tolerance_m: input.tolerance_m,
            issue_id: new_id(),
        };
        self.post_json(&format!("/api/v1/reels/{}/cut", input.reel_id), &body)
            .await
    }

    async fn issue_whole_reel(&self, reel_id: ReelId) -> Result<PostingResult, AppError> {
        let body = wire::IssueWhole { issue_id: new_id() };
        self.post_json(&format!("/api/v1/reels/{reel_id}/issue-whole"), &body)
            .await
    }

    async fn transfer_reel(
        &self,
        input: TransferReelInput,
    ) -> Result<TransferReelResult, AppError> {
        let body = wire::TransferReel {
            from_warehouse_id: input.from_warehouse_id,
            to_warehouse_id: input.to_warehouse_id,
            transfer_id: input.operation_id,
            expected_version: input.expected_version,
            reason: input.reason,
        };
        self.post_json_with_key(
            &format!("/api/v1/reels/{}/transfer", input.reel_id),
            &body,
            &input.idempotency_key,
        )
        .await
    }

    async fn list_warehouse_zones(
        &self,
        warehouse_id: Uuid,
    ) -> Result<Vec<WarehouseZoneTree>, AppError> {
        self.get_json(&format!("/api/v1/warehouses/{warehouse_id}/zones"))
            .await
    }

    async fn create_warehouse_zone(
        &self,
        input: CreateWarehouseZoneInput,
    ) -> Result<WarehouseZone, AppError> {
        self.post_json_with_key(
            &format!("/api/v1/warehouses/{}/zones", input.warehouse_id),
            &wire::CreateWarehouseZone {
                code: input.code,
                name: input.name,
                zone_type: input.zone_type,
            },
            &input.idempotency_key,
        )
        .await
    }

    async fn update_warehouse_zone(
        &self,
        input: UpdateWarehouseZoneInput,
    ) -> Result<WarehouseZone, AppError> {
        self.patch_json_with_key(
            &format!(
                "/api/v1/warehouses/{}/zones/{}",
                input.warehouse_id, input.zone_id
            ),
            &wire::UpdateWarehouseZone {
                name: input.name,
                zone_type: input.zone_type,
                expected_version: input.expected_version,
            },
            &input.idempotency_key,
        )
        .await
    }

    async fn set_warehouse_zone_status(
        &self,
        input: SetWarehouseZoneStatusInput,
    ) -> Result<WarehouseZone, AppError> {
        self.post_json_with_key(
            &format!(
                "/api/v1/warehouses/{}/zones/{}/status",
                input.warehouse_id, input.zone_id
            ),
            &wire::SetWarehouseZoneStatus {
                is_active: input.is_active,
                expected_version: input.expected_version,
            },
            &input.idempotency_key,
        )
        .await
    }

    async fn list_warehouse_racks(
        &self,
        warehouse_id: Uuid,
    ) -> Result<Vec<WarehouseRack>, AppError> {
        self.get_json(&format!("/api/v1/warehouses/{warehouse_id}/racks"))
            .await
    }

    async fn create_warehouse_rack(
        &self,
        input: CreateWarehouseRackInput,
    ) -> Result<WarehouseRack, AppError> {
        self.post_json_with_key(
            &format!("/api/v1/warehouses/{}/racks", input.warehouse_id),
            &wire::CreateWarehouseRack {
                zone_id: input.zone_id,
                code: input.code,
                name: input.name,
            },
            &input.idempotency_key,
        )
        .await
    }

    async fn list_warehouse_locations(
        &self,
        warehouse_id: Uuid,
    ) -> Result<Vec<WarehouseLocation>, AppError> {
        self.get_json(&format!("/api/v1/warehouses/{warehouse_id}/locations"))
            .await
    }

    async fn create_warehouse_location(
        &self,
        input: CreateWarehouseLocationInput,
    ) -> Result<WarehouseLocation, AppError> {
        self.post_json_with_key(
            &format!("/api/v1/warehouses/{}/locations", input.warehouse_id),
            &wire::CreateWarehouseLocation {
                rack_id: input.rack_id,
                parent_id: input.parent_id,
                code: input.code,
                name: input.name,
                location_type: input.location_type,
                picking_sequence: input.picking_sequence,
                is_active: input.is_active,
            },
            &input.idempotency_key,
        )
        .await
    }

    async fn list_reel_location_moves(&self) -> Result<Vec<ReelLocationMove>, AppError> {
        self.get_json("/api/v1/reel-location-moves").await
    }

    async fn get_reel_location_move(&self, move_id: Uuid) -> Result<ReelLocationMove, AppError> {
        self.get_json(&format!("/api/v1/reel-location-moves/{move_id}"))
            .await
    }

    async fn create_reel_location_move(
        &self,
        input: CreateReelLocationMoveInput,
    ) -> Result<ReelLocationMove, AppError> {
        self.post_json_with_key(
            "/api/v1/reel-location-moves",
            &wire::CreateReelLocationMove {
                warehouse_id: input.warehouse_id,
                document_no: input.document_no,
                reel_id: input.reel_id,
                from_location_id: input.from_location_id,
                to_location_id: input.to_location_id,
                reason: input.reason,
            },
            &input.idempotency_key,
        )
        .await
    }

    async fn post_reel_location_move(
        &self,
        input: PostReelLocationMoveInput,
    ) -> Result<ReelLocationMoveResult, AppError> {
        self.post_json_with_key(
            &format!("/api/v1/reel-location-moves/{}/post", input.move_id),
            &wire::PostReelLocationMove {
                expected_document_version: input.expected_document_version,
                expected_reel_version: input.expected_reel_version,
            },
            &input.idempotency_key,
        )
        .await
    }

    async fn get_reel_asset_settings(&self) -> Result<CompanySettings, AppError> {
        self.get_json("/api/v1/reel-asset-settings").await
    }

    async fn update_reel_asset_settings(
        &self,
        input: UpdateReelAssetSettingsInput,
    ) -> Result<CompanySettings, AppError> {
        self.put_json_with_key(
            "/api/v1/reel-asset-settings",
            &wire::UpdateReelAssetSettings {
                reel_asset_lending: input.reel_asset_lending,
                expected_version: input.expected_version,
            },
            &input.idempotency_key,
        )
        .await
    }

    async fn list_reel_assets(&self) -> Result<Vec<ReelAssetState>, AppError> {
        self.get_json("/api/v1/reel-assets").await
    }

    async fn get_reel_asset(&self, asset_id: Uuid) -> Result<ReelAssetState, AppError> {
        self.get_json(&format!("/api/v1/reel-assets/{asset_id}"))
            .await
    }

    async fn create_reel_asset(
        &self,
        input: CreateReelAssetInput,
    ) -> Result<ReelAssetState, AppError> {
        self.post_json_with_key(
            "/api/v1/reel-assets",
            &wire::CreateReelAsset {
                asset_code: input.asset_code,
                specification: input.specification,
                owner_partner_id: input.owner_partner_id,
                deposit_amount: input.deposit_amount,
            },
            &input.idempotency_key,
        )
        .await
    }

    async fn transition_reel_asset(
        &self,
        input: TransitionReelAssetInput,
    ) -> Result<ReelAssetState, AppError> {
        self.post_json_with_key(
            &format!("/api/v1/reel-assets/{}/transitions", input.asset_id),
            &wire::TransitionReelAsset {
                action: input.action,
                partner_id: input.partner_id,
                reason: input.reason,
                expected_version: input.expected_version,
            },
            &input.idempotency_key,
        )
        .await
    }

    async fn list_stock_policies(&self) -> Result<Vec<StockPolicy>, AppError> {
        self.get_json("/api/v1/stock-policies").await
    }

    async fn list_stock_alerts(
        &self,
        status: Option<StockAlertStatus>,
    ) -> Result<Vec<StockAlert>, AppError> {
        let path = match status {
            Some(status) => format!("/api/v1/stock-alerts?status={}", status.as_code()),
            None => "/api/v1/stock-alerts".into(),
        };
        self.get_json(&path).await
    }

    async fn list_purchase_suggestions(&self) -> Result<Vec<PurchaseSuggestion>, AppError> {
        self.get_json("/api/v1/purchase-suggestions").await
    }

    async fn save_stock_policy(
        &self,
        input: SaveStockPolicyInput,
    ) -> Result<StockPolicy, AppError> {
        self.request_json_with_key(
            reqwest::Method::PUT,
            &format!(
                "/api/v1/stock-policies/{}/{}",
                input.warehouse_id, input.sku_id
            ),
            Some(&wire::SaveStockPolicy {
                target_stock: input.target_stock,
                min_order_qty: input.min_order_qty,
                order_multiple: input.order_multiple,
                lead_time_days: input.lead_time_days,
                enabled: input.enabled,
                expected_version: input.expected_version,
                reason: input.reason,
            }),
            Some(&input.idempotency_key),
        )
        .await
    }

    async fn refresh_stock_planning(
        &self,
        input: RefreshStockPlanningInput,
    ) -> Result<StockRefreshResult, AppError> {
        self.post_json_with_key(
            &format!(
                "/api/v1/stock-planning/{}/{}/refresh",
                input.warehouse_id, input.sku_id
            ),
            &wire::RefreshStockPlanning { as_of: input.as_of },
            &input.idempotency_key,
        )
        .await
    }

    async fn acknowledge_stock_alert(
        &self,
        input: AcknowledgeStockAlertInput,
    ) -> Result<StockAlert, AppError> {
        self.post_json_with_key(
            &format!(
                "/api/v1/stock-alerts/{}/{}/acknowledge",
                input.warehouse_id, input.sku_id
            ),
            &wire::AcknowledgeStockAlert {
                expected_episode_no: input.expected_episode_no,
                expected_policy_version: input.expected_policy_version,
                acknowledged_at: input.acknowledged_at,
            },
            &input.idempotency_key,
        )
        .await
    }

    async fn convert_purchase_suggestion(
        &self,
        input: ConvertPurchaseSuggestionInput,
    ) -> Result<PurchaseRequestDraft, AppError> {
        self.post_json_with_key(
            &format!(
                "/api/v1/purchase-suggestions/{}/convert",
                input.suggestion_id
            ),
            &wire::ConvertPurchaseSuggestion {
                warehouse_id: input.warehouse_id,
                sku_id: input.sku_id,
                supplier_id: input.supplier_id,
                note: input.note,
                converted_at: input.converted_at,
            },
            &input.idempotency_key,
        )
        .await
    }

    async fn get_purchase_request_draft(
        &self,
        draft_id: Uuid,
    ) -> Result<PurchaseRequestDraft, AppError> {
        self.get_json(&format!("/api/v1/purchase-request-drafts/{draft_id}"))
            .await
    }

    async fn set_reel_frozen(
        &self,
        input: SetReelFrozenInput,
    ) -> Result<ReelFreezeResult, AppError> {
        let body = wire::ReelFreeze {
            operation_id: input.operation_id,
            expected_version: input.expected_version,
            reason: input.reason,
        };
        let action = if input.frozen { "freeze" } else { "unfreeze" };
        self.post_json_with_key(
            &format!("/api/v1/reels/{}/{action}", input.reel_id),
            &body,
            &input.idempotency_key,
        )
        .await
    }

    async fn list_transfer_orders(&self) -> Result<Vec<TransferOrderResult>, AppError> {
        self.get_json("/api/v1/transfers").await
    }

    async fn get_transfer_order(
        &self,
        transfer_order_id: Uuid,
    ) -> Result<TransferOrderResult, AppError> {
        self.get_json(&format!("/api/v1/transfers/{transfer_order_id}"))
            .await
    }

    async fn create_transfer_order(
        &self,
        input: CreateTransferInput,
    ) -> Result<TransferOrderResult, AppError> {
        let body = wire::CreateTransfer {
            from_warehouse_id: input.from_warehouse_id,
            to_warehouse_id: input.to_warehouse_id,
            note: input.note,
            lines: input
                .lines
                .into_iter()
                .map(|line| wire::CreateTransferLine {
                    line_no: line.line_no,
                    sku_id: line.sku_id,
                    reel_id: line.reel_id,
                    lot_code: line.lot_code,
                    quality_status: line.quality_status,
                    quantity: line.quantity,
                    unit_cost_value: line.unit_cost_value,
                })
                .collect(),
        };
        self.post_json_with_key("/api/v1/transfers", &body, &input.idempotency_key)
            .await
    }

    async fn apply_transfer_order_action(
        &self,
        input: TransferOrderActionInput,
    ) -> Result<TransferOrderResult, AppError> {
        let body = wire::TransferAction {
            expected_version: input.expected_version,
        };
        self.post_json_with_key(
            &format!(
                "/api/v1/transfers/{}/{}",
                input.transfer_order_id,
                input.operation.endpoint()
            ),
            &body,
            &input.idempotency_key,
        )
        .await
    }

    async fn receive_transfer_line(
        &self,
        input: ReceiveTransferLineInput,
    ) -> Result<TransferOrderResult, AppError> {
        let body = wire::ReceiveTransferLine {
            received_qty: input.received_qty,
            expected_version: input.expected_version,
        };
        self.post_json_with_key(
            &format!(
                "/api/v1/transfers/{}/lines/{}/receive",
                input.transfer_order_id, input.line_id
            ),
            &body,
            &input.idempotency_key,
        )
        .await
    }

    async fn close_transfer_order(
        &self,
        input: CloseTransferInput,
    ) -> Result<TransferOrderResult, AppError> {
        let body = wire::CloseTransfer {
            reason: input.reason,
            expected_version: input.expected_version,
        };
        self.post_json_with_key(
            &format!(
                "/api/v1/transfers/{}/close-with-difference",
                input.transfer_order_id
            ),
            &body,
            &input.idempotency_key,
        )
        .await
    }

    async fn list_order_reservations(
        &self,
        order_id: Uuid,
    ) -> Result<Vec<StockReservation>, AppError> {
        self.get_json(&format!("/api/v1/sales/orders/{order_id}/reservations"))
            .await
    }

    async fn reserve_order_line(
        &self,
        input: ReserveOrderLineInput,
    ) -> Result<StockReservation, AppError> {
        let body = wire::ReserveOrderLine {
            line_id: input.line_id,
            reel_id: input.reel_id,
            quantity: input.quantity,
            allocation_rule: input.allocation_rule,
        };
        self.post_json(
            &format!("/api/v1/sales/orders/{}/reservations", input.order_id),
            &body,
        )
        .await
    }

    async fn release_order_reservation(
        &self,
        input: ReleaseReservationInput,
    ) -> Result<StockReservation, AppError> {
        let body = wire::ReleaseOrderReservation {
            quantity: input.quantity,
            reason: input.reason,
        };
        self.post_json(
            &format!(
                "/api/v1/sales/orders/{}/reservations/{}/release",
                input.order_id, input.reservation_id
            ),
            &body,
        )
        .await
    }

    async fn list_legacy_reservations(
        &self,
        reel_id: ReelId,
    ) -> Result<Vec<StockReservation>, AppError> {
        self.get_json(&format!("/api/v1/reels/{reel_id}/legacy-reservations"))
            .await
    }

    async fn release_legacy_reservation(
        &self,
        input: ReleaseLegacyReservationInput,
    ) -> Result<LegacyReservationReleaseResult, AppError> {
        let body = wire::ReleaseLegacyReservation {
            quantity: input.quantity,
            reason: input.reason,
        };
        self.post_json_with_key(
            &format!(
                "/api/v1/reels/{}/legacy-reservations/{}/release",
                input.reel_id, input.reservation_id
            ),
            &body,
            &input.idempotency_key,
        )
        .await
    }

    async fn list_partners(
        &self,
        partner_type: Option<PartnerType>,
    ) -> Result<Vec<BusinessPartner>, AppError> {
        match partner_type {
            None => self.get_json("/api/v1/partners").await,
            Some(kind) => {
                self.get_json(&format!("/api/v1/partners?partner_type={}", kind.as_code()))
                    .await
            }
        }
    }

    async fn create_partner(&self, input: CreatePartnerInput) -> Result<BusinessPartner, AppError> {
        let body = wire::CreatePartner {
            partner_code: input.partner_code,
            partner_type: input.partner_type.as_code().to_string(),
            legal_name: input.legal_name,
            display_name: input.display_name,
            phone: input.phone,
            email: input.email,
            payment_term_days: input.payment_term_days,
            credit_limit: input.credit_limit,
        };
        self.post_json("/api/v1/partners", &body).await
    }

    async fn set_partner_status(
        &self,
        partner_id: ReelId,
        blocked: bool,
        expected_version: i64,
    ) -> Result<BusinessPartner, AppError> {
        let body = wire::PartnerStatusUpdate {
            blocked,
            expected_version,
        };
        self.patch_json(&format!("/api/v1/partners/{partner_id}"), &body)
            .await
    }

    async fn list_contacts(&self, partner_id: ReelId) -> Result<Vec<PartnerContact>, AppError> {
        self.get_json(&format!("/api/v1/partners/{partner_id}/contacts"))
            .await
    }

    async fn add_contact(
        &self,
        partner_id: ReelId,
        input: AddContactInput,
    ) -> Result<PartnerContact, AppError> {
        let body = wire::AddContact {
            name: input.name,
            phone: input.phone,
            email: input.email,
            role_title: input.role_title,
            is_primary: input.is_primary,
        };
        self.post_json(&format!("/api/v1/partners/{partner_id}/contacts"), &body)
            .await
    }

    async fn remove_contact(
        &self,
        _partner_id: ReelId,
        contact_id: ReelId,
    ) -> Result<(), AppError> {
        let _: serde_json::Value = self
            .delete_json(&format!(
                "/api/v1/partners/{_partner_id}/contacts/{contact_id}"
            ))
            .await?;
        Ok(())
    }

    async fn list_purchase_orders(
        &self,
    ) -> Result<Vec<(PurchaseOrder, Vec<PurchaseOrderLine>)>, AppError> {
        self.get_json("/api/v1/purchase/orders").await
    }

    async fn create_purchase_order(
        &self,
        input: CreateOrderInput,
    ) -> Result<(PurchaseOrder, Vec<PurchaseOrderLine>), AppError> {
        let warehouse_id = self.default_warehouse_id().await?;
        let body = wire::CreateOrder {
            supplier_id: input.supplier_id,
            warehouse_id,
            note: input.note,
            lines: input
                .lines
                .into_iter()
                .map(|line| wire::CreateOrderLine {
                    sku_id: line.sku_id,
                    reel_count: line.reel_count,
                    expected_length_m: line.expected_length_m,
                    unit_cost: line.unit_cost,
                })
                .collect(),
        };
        self.post_json("/api/v1/purchase/orders", &body).await
    }

    async fn confirm_purchase_order(
        &self,
        order_id: Uuid,
        expected_version: i64,
    ) -> Result<PurchaseOrder, AppError> {
        let body = wire::OrderAction { expected_version };
        self.post_json(
            &format!("/api/v1/purchase/orders/{order_id}/confirm"),
            &body,
        )
        .await
    }

    async fn cancel_purchase_order(
        &self,
        order_id: Uuid,
        expected_version: i64,
    ) -> Result<PurchaseOrder, AppError> {
        let body = wire::OrderAction { expected_version };
        self.post_json(&format!("/api/v1/purchase/orders/{order_id}/cancel"), &body)
            .await
    }

    async fn list_goods_receipts(
        &self,
    ) -> Result<Vec<(GoodsReceipt, Vec<GoodsReceiptLine>)>, AppError> {
        self.get_json("/api/v1/purchase/receipts").await
    }

    async fn create_goods_receipt(
        &self,
        input: CreateReceiptInput,
    ) -> Result<(GoodsReceipt, Vec<GoodsReceiptLine>), AppError> {
        let warehouse_id = self.default_warehouse_id().await?;
        let body = wire::CreateReceipt {
            purchase_order_id: input.purchase_order_id,
            warehouse_id,
            note: input.note,
            lines: input
                .lines
                .into_iter()
                .map(|line| wire::CreateReceiptLine {
                    purchase_order_line_id: line.purchase_order_line_id,
                    sku_id: line.sku_id,
                    reel_code: line.reel_code,
                    lot_code: line.lot_code,
                    received_length_m: line.received_length_m,
                    cost_value: line.cost_value,
                    quality_status: line.quality_status.as_code().to_string(),
                })
                .collect(),
        };
        self.post_json("/api/v1/purchase/receipts", &body).await
    }

    async fn post_goods_receipt(&self, receipt_id: Uuid) -> Result<PostReceiptResult, AppError> {
        let _: serde_json::Value = self
            .post_json(
                &format!("/api/v1/purchase/receipts/{receipt_id}/post"),
                &serde_json::json!({}),
            )
            .await?;
        let receipts = self.list_goods_receipts().await?;
        let (_, lines) = receipts
            .into_iter()
            .find(|(r, _)| r.id == receipt_id)
            .ok_or_else(|| AppError::NotFound(format!("收货单 {receipt_id}")))?;
        let total_amount = lines.iter().map(|l| l.cost_value.value()).sum();
        Ok(PostReceiptResult {
            posted_lines: lines.len(),
            total_amount,
        })
    }

    async fn list_purchase_returns(
        &self,
    ) -> Result<Vec<(PurchaseReturn, Vec<PurchaseReturnLine>)>, AppError> {
        self.get_json("/api/v1/purchase/returns").await
    }

    async fn create_purchase_return(
        &self,
        input: CreatePurchaseReturnInput,
    ) -> Result<(PurchaseReturn, Vec<PurchaseReturnLine>), AppError> {
        let body = serde_json::json!({
            "warehouse_id": input.warehouse_id,
            "note": input.note,
            "lines": input.lines.into_iter().map(|line| serde_json::json!({
                "receipt_line_id": line.receipt_line_id,
                "reel_id": line.reel_id,
                "return_qty": line.return_qty,
                "reason": line.reason,
            })).collect::<Vec<_>>(),
        });
        self.post_json("/api/v1/purchase/returns", &body).await
    }

    async fn update_purchase_return(
        &self,
        input: UpdatePurchaseReturnInput,
    ) -> Result<(PurchaseReturn, Vec<PurchaseReturnLine>), AppError> {
        let body = serde_json::json!({
            "expected_version": input.expected_version,
            "note": input.note,
            "lines": input.lines.into_iter().map(|line| serde_json::json!({
                "receipt_line_id": line.receipt_line_id,
                "reel_id": line.reel_id,
                "return_qty": line.return_qty,
                "reason": line.reason,
            })).collect::<Vec<_>>(),
        });
        self.put_json(
            &format!("/api/v1/purchase/returns/{}", input.return_id),
            &body,
        )
        .await
    }

    async fn apply_purchase_return_action(
        &self,
        input: PurchaseReturnActionInput,
    ) -> Result<PurchaseReturn, AppError> {
        let action = match input.action {
            PurchaseReturnAction::Submit => "submit",
            PurchaseReturnAction::Approve => "approve",
            PurchaseReturnAction::Cancel => "cancel",
        };
        self.post_json(
            &format!("/api/v1/purchase/returns/{}/{action}", input.return_id),
            &serde_json::json!({ "expected_version": input.expected_version }),
        )
        .await
    }

    async fn post_purchase_return(
        &self,
        input: PostPurchaseReturnInput,
    ) -> Result<PurchaseReturnPostResult, AppError> {
        self.post_json_with_key(
            &format!("/api/v1/purchase/returns/{}/post", input.return_id),
            &serde_json::json!({ "expected_version": input.expected_version }),
            &input.idempotency_key,
        )
        .await
    }

    async fn list_finance_documents(&self) -> Result<Vec<FinanceDocument>, AppError> {
        self.get_json("/api/v1/finance/documents").await
    }

    async fn list_finance_payments(
        &self,
    ) -> Result<Vec<(FinancePayment, Vec<PaymentAllocation>)>, AppError> {
        self.get_json("/api/v1/finance/payments").await
    }

    async fn finance_aging(
        &self,
        query: FinanceAgingQuery,
    ) -> Result<FinanceAgingReport, AppError> {
        let mut parts = vec![format!("as_of={}", query.as_of)];
        if let Some(direction) = query.direction {
            parts.push(format!("direction={}", direction.as_code()));
        }
        if let Some(partner_id) = query.partner_id {
            parts.push(format!("partner_id={partner_id}"));
        }
        if let Some(due_from) = query.due_from {
            parts.push(format!("due_from={due_from}"));
        }
        if let Some(due_to) = query.due_to {
            parts.push(format!("due_to={due_to}"));
        }
        if let Some(bucket) = query.bucket {
            parts.push(format!("bucket={}", bucket.as_code()));
        }
        self.get_json(&format!("/api/v1/finance/aging?{}", parts.join("&")))
            .await
    }

    async fn record_allocated_payment(
        &self,
        input: RecordPaymentInput,
    ) -> Result<FinancePaymentResult, AppError> {
        self.post_json_with_key(
            "/api/v1/finance/payments",
            &serde_json::json!({
                "allocations": input.allocations,
                "method": input.method,
                "note": input.note
            }),
            &input.idempotency_key,
        )
        .await
    }

    async fn reverse_payment(
        &self,
        input: ReversePaymentInput,
    ) -> Result<FinancePaymentResult, AppError> {
        self.post_json_with_key(
            &format!("/api/v1/finance/payments/{}/reverse", input.payment_id),
            &serde_json::json!({ "reason": input.reason }),
            &input.idempotency_key,
        )
        .await
    }

    async fn void_finance_document(
        &self,
        input: VoidFinanceDocumentInput,
    ) -> Result<FinanceDocument, AppError> {
        self.post_json_with_key(
            &format!("/api/v1/finance/documents/{}/void", input.document_id),
            &serde_json::json!({
                "expected_version": input.expected_version,
                "reason": input.reason,
            }),
            &input.idempotency_key,
        )
        .await
    }

    async fn record_payment(
        &self,
        document_id: Uuid,
        amount: Decimal,
        method: String,
    ) -> Result<
        (
            cablepilot_core::domain::purchase::FinancePayment,
            FinanceDocument,
        ),
        AppError,
    > {
        let body = serde_json::json!({ "amount": amount, "method": method, "note": null });
        self.post_json(
            &format!("/api/v1/finance/documents/{document_id}/payments"),
            &body,
        )
        .await
    }

    async fn adjust_reel(
        &self,
        reel_id: Uuid,
        counted_length_m: Decimal,
        reason: String,
    ) -> Result<Decimal, AppError> {
        #[derive(serde::Deserialize)]
        struct AdjustResult {
            delta: Decimal,
        }
        let result: AdjustResult = self
            .post_json(
                &format!("/api/v1/reels/{reel_id}/adjust"),
                &serde_json::json!({ "counted_length_m": counted_length_m, "reason": reason }),
            )
            .await?;
        Ok(result.delta)
    }

    async fn list_quotes(&self) -> Result<Vec<(SalesQuote, Vec<SalesQuoteLine>)>, AppError> {
        self.get_json("/api/v1/quotes").await
    }

    async fn create_quote(
        &self,
        input: CreateQuoteInput,
    ) -> Result<(SalesQuote, Vec<SalesQuoteLine>), AppError> {
        let warehouse_id = self.default_warehouse_id().await?;
        let body = wire::CreateQuote {
            customer_id: input.customer_id,
            warehouse_id,
            team_id: input.team_id,
            valid_until: input.valid_until,
            note: input.note,
            lines: input
                .lines
                .into_iter()
                .map(|line| wire::CreateQuoteLine {
                    sku_id: line.sku_id,
                    quoted_qty: line.quoted_qty,
                    unit_price: line.unit_price,
                })
                .collect(),
        };
        self.post_json("/api/v1/quotes", &body).await
    }

    async fn submit_quote(
        &self,
        quote_id: Uuid,
        expected_version: i64,
    ) -> Result<SalesQuote, AppError> {
        let body = wire::OrderAction { expected_version };
        self.post_json(&format!("/api/v1/quotes/{quote_id}/submit"), &body)
            .await
    }

    async fn approve_quote(
        &self,
        quote_id: Uuid,
        expected_version: i64,
    ) -> Result<SalesQuote, AppError> {
        let body = wire::OrderAction { expected_version };
        self.post_json(&format!("/api/v1/quotes/{quote_id}/approve"), &body)
            .await
    }

    async fn reject_quote_approval(
        &self,
        quote_id: Uuid,
        expected_version: i64,
    ) -> Result<SalesQuote, AppError> {
        let body = wire::OrderAction { expected_version };
        self.post_json(&format!("/api/v1/quotes/{quote_id}/reject-approval"), &body)
            .await
    }

    async fn send_quote(
        &self,
        quote_id: Uuid,
        expected_version: i64,
    ) -> Result<SalesQuote, AppError> {
        let body = wire::OrderAction { expected_version };
        self.post_json(&format!("/api/v1/quotes/{quote_id}/send"), &body)
            .await
    }

    async fn accept_quote(
        &self,
        quote_id: Uuid,
        expected_version: i64,
    ) -> Result<SalesQuote, AppError> {
        let body = wire::OrderAction { expected_version };
        self.post_json(&format!("/api/v1/quotes/{quote_id}/accept"), &body)
            .await
    }

    async fn reject_quote(
        &self,
        quote_id: Uuid,
        expected_version: i64,
    ) -> Result<SalesQuote, AppError> {
        let body = wire::OrderAction { expected_version };
        self.post_json(&format!("/api/v1/quotes/{quote_id}/reject"), &body)
            .await
    }

    async fn convert_quote_to_order(
        &self,
        quote_id: Uuid,
    ) -> Result<(SalesOrder, Vec<SalesOrderLine>), AppError> {
        self.post_json(
            &format!("/api/v1/quotes/{quote_id}/convert-to-order"),
            &serde_json::json!({}),
        )
        .await
    }

    async fn list_sales_orders(&self) -> Result<Vec<(SalesOrder, Vec<SalesOrderLine>)>, AppError> {
        self.get_json("/api/v1/sales/orders").await
    }

    async fn create_sales_order(
        &self,
        input: CreateSalesOrderInput,
    ) -> Result<(SalesOrder, Vec<SalesOrderLine>), AppError> {
        let warehouse_id = self.default_warehouse_id().await?;
        let body = wire::CreateSalesOrder {
            customer_id: input.customer_id,
            warehouse_id,
            team_id: input.team_id,
            note: input.note,
            lines: input
                .lines
                .into_iter()
                .map(|line| wire::CreateSalesOrderLine {
                    sku_id: line.sku_id,
                    ordered_qty: line.ordered_qty,
                    unit_price: line.unit_price,
                })
                .collect(),
        };
        self.post_json("/api/v1/sales/orders", &body).await
    }

    async fn approve_sales_order(
        &self,
        order_id: Uuid,
        expected_version: i64,
    ) -> Result<SalesOrder, AppError> {
        let body = wire::OrderAction { expected_version };
        self.post_json(&format!("/api/v1/sales/orders/{order_id}/approve"), &body)
            .await
    }

    async fn reject_sales_order_approval(
        &self,
        order_id: Uuid,
        expected_version: i64,
    ) -> Result<SalesOrder, AppError> {
        let body = wire::OrderAction { expected_version };
        self.post_json(
            &format!("/api/v1/sales/orders/{order_id}/reject-approval"),
            &body,
        )
        .await
    }

    async fn confirm_sales_order(
        &self,
        order_id: Uuid,
        expected_version: i64,
    ) -> Result<SalesOrder, AppError> {
        let body = wire::OrderAction { expected_version };
        self.post_json(&format!("/api/v1/sales/orders/{order_id}/confirm"), &body)
            .await
    }

    async fn cancel_sales_order(
        &self,
        order_id: Uuid,
        expected_version: i64,
    ) -> Result<SalesOrder, AppError> {
        let body = wire::OrderActionWithReason {
            expected_version,
            reason: None,
        };
        self.post_json(&format!("/api/v1/sales/orders/{order_id}/cancel"), &body)
            .await
    }

    async fn cancel_sales_order_with_reason(
        &self,
        order_id: Uuid,
        expected_version: i64,
        reason: String,
    ) -> Result<SalesOrder, AppError> {
        if reason.trim().is_empty() {
            return Err(AppError::Validation(
                "取消已交付销售订单必须填写原因".into(),
            ));
        }
        let body = wire::OrderActionWithReason {
            expected_version,
            reason: Some(reason),
        };
        self.post_json(&format!("/api/v1/sales/orders/{order_id}/cancel"), &body)
            .await
    }

    async fn close_sales_order_with_reason(
        &self,
        order_id: Uuid,
        expected_version: i64,
        reason: String,
    ) -> Result<SalesOrder, AppError> {
        let body = wire::OrderActionWithReason {
            expected_version,
            reason: (!reason.trim().is_empty()).then_some(reason),
        };
        self.post_json(&format!("/api/v1/sales/orders/{order_id}/close"), &body)
            .await
    }

    async fn deliver_sales_line(
        &self,
        input: DeliverLineInput,
    ) -> Result<(Decimal, Decimal), AppError> {
        let (mode, reel_id, planned, actual, loss, tolerance, quantity) = match &input.mode {
            DeliveryMode::Cut {
                reel_id,
                planned,
                actual,
                loss,
                tolerance,
            } => (
                "zero_cut",
                Some(*reel_id),
                Some(*planned),
                Some(*actual),
                Some(*loss),
                Some(*tolerance),
                None,
            ),
            DeliveryMode::WholeReel { reel_id } => {
                ("whole_reel", Some(*reel_id), None, None, None, None, None)
            }
            DeliveryMode::Quantity => ("quantity", None, None, None, None, None, None),
            DeliveryMode::QuantityRequested { requested } => {
                ("quantity", None, None, None, None, None, Some(*requested))
            }
        };
        let body = wire::DeliverLine {
            mode: mode.to_string(),
            reel_id,
            planned_length_m: planned,
            actual_length_m: actual,
            loss_length_m: loss,
            tolerance_m: tolerance,
            quantity,
        };
        let response: serde_json::Value = self
            .post_json_with_key(
                &format!(
                    "/api/v1/sales/orders/{}/lines/{}/deliver",
                    input.order_id, input.line_id
                ),
                &body,
                &input.idempotency_key,
            )
            .await?;
        let delivered = response
            .get("delivered_qty")
            .and_then(|v| v.as_str())
            .and_then(|s| Decimal::from_str(s).ok())
            .unwrap_or_default();
        let amount = response
            .get("amount")
            .and_then(|v| v.as_str())
            .and_then(|s| Decimal::from_str(s).ok())
            .unwrap_or_default();
        Ok((delivered, amount))
    }

    async fn list_sales_deliveries(
        &self,
        order_id: Option<Uuid>,
    ) -> Result<Vec<(SalesDelivery, Vec<SalesDeliveryLine>)>, AppError> {
        let path = match order_id {
            Some(order_id) => format!("/api/v1/sales/deliveries?sales_order_id={order_id}"),
            None => "/api/v1/sales/deliveries".to_string(),
        };
        self.get_json(&path).await
    }

    async fn list_shipments(&self) -> Result<Vec<ShipmentState>, AppError> {
        self.get_json("/api/v1/shipments").await
    }

    async fn get_shipment(&self, shipment_id: Uuid) -> Result<ShipmentState, AppError> {
        self.get_json(&format!("/api/v1/shipments/{shipment_id}"))
            .await
    }

    async fn create_shipment(&self, input: CreateShipmentInput) -> Result<ShipmentState, AppError> {
        self.post_json_with_key(
            "/api/v1/shipments",
            &wire::CreateShipment {
                sales_delivery_id: input.sales_delivery_id,
                document_no: input.document_no,
                carrier: input.carrier,
                tracking_no: input.tracking_no,
            },
            &input.idempotency_key,
        )
        .await
    }

    async fn record_shipment_tracking_event(
        &self,
        input: RecordShipmentTrackingInput,
    ) -> Result<TrackingEvent, AppError> {
        self.post_json_with_key(
            &format!("/api/v1/shipments/{}/tracking-events", input.shipment_id),
            &wire::RecordShipmentTracking {
                expected_version: input.expected_version,
                event_type: input.event_type,
                description: input.description,
                location: input.location,
                occurred_at: input.occurred_at,
                new_status: input.new_status,
            },
            &input.idempotency_key,
        )
        .await
    }

    async fn create_shipment_signoff(
        &self,
        input: CreateShipmentSignoffInput,
    ) -> Result<(DeliverySignoff, Vec<SignoffLine>), AppError> {
        let response: wire::ShipmentSignoffResponse = self
            .post_json_with_key(
                &format!("/api/v1/shipments/{}/signoff", input.shipment_id),
                &wire::CreateShipmentSignoff {
                    receiver_name: input.receiver_name,
                    note: input.note,
                    lines: input
                        .lines
                        .into_iter()
                        .map(|line| wire::ShipmentSignoffLine {
                            shipment_line_id: line.shipment_line_id,
                            signed_qty: line.signed_qty,
                            refused_qty: line.refused_qty,
                            unresolved_qty: line.unresolved_qty,
                        })
                        .collect(),
                },
                &input.idempotency_key,
            )
            .await?;
        Ok((response.signoff, response.lines))
    }

    async fn confirm_shipment_signoff(
        &self,
        input: ConfirmShipmentSignoffInput,
    ) -> Result<ShipmentState, AppError> {
        self.post_json_with_key(
            &format!("/api/v1/shipments/{}/signoff/confirm", input.shipment_id),
            &wire::ConfirmShipmentSignoff {
                expected_version: input.expected_version,
                signed_at: input.signed_at,
            },
            &input.idempotency_key,
        )
        .await
    }

    async fn open_shipment_exception(
        &self,
        input: OpenShipmentExceptionInput,
    ) -> Result<DeliveryException, AppError> {
        self.post_json_with_key(
            &format!("/api/v1/shipments/{}/exceptions", input.shipment_id),
            &wire::OpenShipmentException {
                signoff_line_id: input.signoff_line_id,
                exception_type: input.exception_type,
                description: input.description,
            },
            &input.idempotency_key,
        )
        .await
    }

    async fn resolve_shipment_exception(
        &self,
        input: ResolveShipmentExceptionInput,
    ) -> Result<DeliveryException, AppError> {
        self.post_json_with_key(
            &format!(
                "/api/v1/shipments/{}/exceptions/{}/resolve",
                input.shipment_id, input.exception_id
            ),
            &wire::ResolveShipmentException {
                expected_version: input.expected_version,
                resolution_note: input.resolution_note,
            },
            &input.idempotency_key,
        )
        .await
    }

    async fn link_shipment_evidence(
        &self,
        input: LinkShipmentEvidenceInput,
    ) -> Result<EvidenceLink, AppError> {
        self.post_json_with_key(
            &format!("/api/v1/shipments/{}/evidence", input.shipment_id),
            &wire::LinkShipmentEvidence {
                attachment_id: input.attachment_id,
                signoff_id: input.signoff_id,
                exception_id: input.exception_id,
            },
            &input.idempotency_key,
        )
        .await
    }

    async fn list_invoice_requests(&self) -> Result<Vec<InvoiceRequestState>, AppError> {
        self.get_json("/api/v1/invoices/requests").await
    }

    async fn get_invoice_request(
        &self,
        request_id: DocumentId,
    ) -> Result<InvoiceRequestDetail, AppError> {
        self.get_json(&format!("/api/v1/invoices/requests/{request_id}"))
            .await
    }

    async fn create_invoice_request(
        &self,
        input: CreateInvoiceRequestInput,
    ) -> Result<InvoiceRequestState, AppError> {
        self.post_json_with_key(
            "/api/v1/invoices/requests",
            &wire::CreateInvoiceRequest {
                document_no: input.document_no,
                kind: input.kind,
                sources: input
                    .sources
                    .into_iter()
                    .map(|source| wire::NewInvoiceRequestSource {
                        source_type: source.source_type,
                        source_document_id: source.source_document_id,
                        amount: source.amount,
                        currency: source.currency,
                    })
                    .collect(),
                amount: input.amount,
                currency: input.currency,
                original_invoice_id: input.original_invoice_id,
            },
            &input.idempotency_key,
        )
        .await
    }

    async fn submit_invoice_request(
        &self,
        input: InvoiceRequestActionInput,
    ) -> Result<InvoiceRequestState, AppError> {
        self.post_json_with_key(
            &format!("/api/v1/invoices/requests/{}/submit", input.request_id),
            &wire::InvoiceRequestAction {
                expected_version: input.expected_version,
            },
            &input.idempotency_key,
        )
        .await
    }

    async fn approve_invoice_request(
        &self,
        input: InvoiceRequestActionInput,
    ) -> Result<InvoiceRequestState, AppError> {
        self.post_json_with_key(
            &format!("/api/v1/invoices/requests/{}/approve", input.request_id),
            &wire::InvoiceRequestAction {
                expected_version: input.expected_version,
            },
            &input.idempotency_key,
        )
        .await
    }

    async fn reject_invoice_request(
        &self,
        input: InvoiceRequestReasonInput,
    ) -> Result<InvoiceRequestState, AppError> {
        self.post_json_with_key(
            &format!("/api/v1/invoices/requests/{}/reject", input.request_id),
            &wire::InvoiceRequestReasonAction {
                expected_version: input.expected_version,
                reason: input.reason,
            },
            &input.idempotency_key,
        )
        .await
    }

    async fn cancel_invoice_request(
        &self,
        input: InvoiceRequestReasonInput,
    ) -> Result<InvoiceRequestState, AppError> {
        self.post_json_with_key(
            &format!("/api/v1/invoices/requests/{}/cancel", input.request_id),
            &wire::InvoiceRequestReasonAction {
                expected_version: input.expected_version,
                reason: input.reason,
            },
            &input.idempotency_key,
        )
        .await
    }

    async fn list_invoice_handoffs(
        &self,
        request_id: DocumentId,
    ) -> Result<Vec<InvoiceHandoffState>, AppError> {
        self.get_json(&format!("/api/v1/invoices/requests/{request_id}/handoffs"))
            .await
    }

    async fn get_invoice_handoff(
        &self,
        handoff_id: DocumentId,
    ) -> Result<InvoiceHandoffState, AppError> {
        self.get_json(&format!("/api/v1/invoices/handoffs/{handoff_id}"))
            .await
    }

    async fn queue_invoice_handoff(
        &self,
        input: QueueInvoiceHandoffInput,
    ) -> Result<InvoiceHandoffState, AppError> {
        self.post_json_with_key(
            &format!("/api/v1/invoices/requests/{}/handoffs", input.request_id),
            &wire::QueueInvoiceHandoff {
                expected_version: input.expected_version,
                provider: input.provider,
                amount: input.amount,
            },
            &input.idempotency_key,
        )
        .await
    }

    async fn start_invoice_handoff(
        &self,
        input: InvoiceHandoffActionInput,
    ) -> Result<InvoiceHandoffState, AppError> {
        self.post_json_with_key(
            &format!("/api/v1/invoices/handoffs/{}/start", input.handoff_id),
            &wire::InvoiceRequestAction {
                expected_version: input.expected_version,
            },
            &input.idempotency_key,
        )
        .await
    }

    async fn complete_invoice_handoff(
        &self,
        input: CompleteInvoiceHandoffInput,
    ) -> Result<InvoiceHandoffState, AppError> {
        self.post_json_with_key(
            &format!("/api/v1/invoices/handoffs/{}/complete", input.handoff_id),
            &wire::CompleteInvoiceHandoff {
                expected_version: input.expected_version,
                attempt_id: input.attempt_id,
                outcome: input.outcome,
                provider_reference: input.provider_reference,
                external_invoice_id: input.external_invoice_id,
                failure_code: input.failure_code,
            },
            &input.idempotency_key,
        )
        .await
    }

    async fn reconcile_invoice_handoff(
        &self,
        input: ReconcileInvoiceHandoffInput,
    ) -> Result<InvoiceHandoffReconciliation, AppError> {
        self.post_json_with_key(
            &format!("/api/v1/invoices/handoffs/{}/reconcile", input.handoff_id),
            &wire::ReconcileInvoiceHandoff {
                expected_version: input.expected_version,
                outcome: input.outcome,
                evidence: input.evidence,
            },
            &input.idempotency_key,
        )
        .await
    }

    async fn list_external_invoices(
        &self,
        request_id: Option<DocumentId>,
    ) -> Result<Vec<cablepilot_core::domain::invoice::ExternalInvoice>, AppError> {
        let path = match request_id {
            Some(request_id) => {
                format!("/api/v1/invoices/external-invoices?request_id={request_id}")
            }
            None => "/api/v1/invoices/external-invoices".to_string(),
        };
        self.get_json(&path).await
    }

    async fn get_external_invoice(
        &self,
        external_invoice_id: DocumentId,
    ) -> Result<cablepilot_core::domain::invoice::ExternalInvoice, AppError> {
        self.get_json(&format!(
            "/api/v1/invoices/external-invoices/{external_invoice_id}"
        ))
        .await
    }

    async fn create_external_invoice(
        &self,
        input: CreateExternalInvoiceInput,
    ) -> Result<cablepilot_core::domain::invoice::ExternalInvoice, AppError> {
        self.post_json_with_key(
            "/api/v1/invoices/external-invoices",
            &wire::CreateExternalInvoice {
                handoff_id: input.handoff_id,
                expected_version: input.expected_version,
                external_invoice_id: input.external_invoice_id,
                invoice_no: input.invoice_no,
            },
            &input.idempotency_key,
        )
        .await
    }

    async fn list_external_invoice_events(
        &self,
        external_invoice_id: DocumentId,
    ) -> Result<Vec<cablepilot_core::domain::invoice::ExternalInvoiceEvent>, AppError> {
        self.get_json(&format!(
            "/api/v1/invoices/external-invoices/{external_invoice_id}/events"
        ))
        .await
    }

    async fn record_external_invoice_event(
        &self,
        input: RecordExternalInvoiceEventInput,
    ) -> Result<InvoiceEventResult, AppError> {
        self.post_json_with_key(
            &format!(
                "/api/v1/invoices/external-invoices/{}/events",
                input.external_invoice_id
            ),
            &wire::RecordExternalInvoiceEvent {
                event_id: input.event_id,
                sequence: input.sequence,
                kind: input.kind,
                amount: input.amount,
                currency: input.currency,
                occurred_at: input.occurred_at,
            },
            &input.idempotency_key,
        )
        .await
    }

    async fn list_sales_returns(
        &self,
    ) -> Result<Vec<(SalesReturn, Vec<SalesReturnLine>)>, AppError> {
        self.get_json("/api/v1/sales/returns").await
    }

    async fn create_sales_return(
        &self,
        input: CreateSalesReturnInput,
    ) -> Result<(SalesReturn, Vec<SalesReturnLine>), AppError> {
        let body = serde_json::json!({
            "customer_id": input.customer_id,
            "warehouse_id": input.warehouse_id,
            "note": input.note,
            "lines": input.lines.into_iter().map(|line| serde_json::json!({
                "delivery_line_id": line.delivery_line_id,
                "return_qty": line.return_qty,
                "reason": line.reason,
            })).collect::<Vec<_>>(),
        });
        self.post_json("/api/v1/sales/returns", &body).await
    }

    async fn apply_sales_return_action(
        &self,
        input: SalesReturnActionInput,
    ) -> Result<SalesReturn, AppError> {
        let action = match input.action {
            SalesReturnAction::Approve => "approve",
            SalesReturnAction::Reject => "reject",
            SalesReturnAction::Cancel => "cancel",
        };
        self.post_json(
            &format!("/api/v1/sales/returns/{}/{action}", input.return_id),
            &serde_json::json!({
                "expected_version": input.expected_version,
                "reason": input.reason,
            }),
        )
        .await
    }

    async fn post_sales_return(
        &self,
        input: PostSalesReturnInput,
    ) -> Result<SalesReturn, AppError> {
        self.post_json_with_key(
            &format!("/api/v1/sales/returns/{}/post", input.return_id),
            &serde_json::json!({ "expected_version": input.expected_version }),
            &input.idempotency_key,
        )
        .await
    }

    async fn reel_history(&self, reel_id: ReelId) -> Result<Vec<ReelEvent>, AppError> {
        self.get_json(&format!("/api/v1/reels/{reel_id}/events"))
            .await
    }

    async fn reconcile_reel(&self, reel_id: ReelId) -> Result<ReelReconciliation, AppError> {
        self.get_json(&format!("/api/v1/reels/{reel_id}/reconcile"))
            .await
    }

    async fn list_all_quality_inspections(&self) -> Result<Vec<QualityInspection>, AppError> {
        self.get_json("/api/v1/quality/inspections").await
    }

    async fn list_quality_inspections(
        &self,
        reel_id: ReelId,
    ) -> Result<Vec<QualityInspection>, AppError> {
        self.get_json(&format!("/api/v1/quality/inspections?reel_id={reel_id}"))
            .await
    }

    async fn get_quality_inspection(
        &self,
        inspection_id: Uuid,
    ) -> Result<QualityInspection, AppError> {
        self.get_json(&format!("/api/v1/quality/inspections/{inspection_id}"))
            .await
    }

    async fn submit_quality_inspection(
        &self,
        input: SubmitQualityInput,
    ) -> Result<cablepilot_core::services::quality::QualityInspectionResult, AppError> {
        self.post_json_with_key(
            "/api/v1/quality/inspections",
            &serde_json::json!({
                "reel_id": input.reel_id,
                "reason": input.reason,
                "expected_reel_version": input.expected_reel_version,
            }),
            &input.idempotency_key,
        )
        .await
    }

    async fn decide_quality_inspection(
        &self,
        input: DecideQualityInput,
    ) -> Result<cablepilot_core::services::quality::QualityInspectionResult, AppError> {
        self.post_json_with_key(
            &format!("/api/v1/quality/inspections/{}/decide", input.inspection_id),
            &serde_json::json!({
                "decision": input.decision,
                "reason": input.reason,
                "scrap_disposition": input.scrap_disposition,
                "expected_inspection_version": input.expected_inspection_version,
                "expected_reel_version": input.expected_reel_version,
            }),
            &input.idempotency_key,
        )
        .await
    }

    async fn list_managed_users(&self) -> Result<Vec<ManagedUser>, AppError> {
        self.get_json("/api/v1/users").await
    }

    async fn list_roles(&self) -> Result<Vec<Role>, AppError> {
        self.get_json("/api/v1/roles").await
    }

    async fn authorization_catalog(&self) -> Result<AuthorizationCatalog, AppError> {
        self.get_json("/api/v1/authorization/catalog").await
    }

    async fn managed_user_authorization(
        &self,
        user_id: Uuid,
    ) -> Result<AuthorizationSettings, AppError> {
        self.get_json(&format!("/api/v1/users/{user_id}/authorization"))
            .await
    }

    async fn managed_role_authorization(
        &self,
        role_id: Uuid,
    ) -> Result<AuthorizationSettings, AppError> {
        self.get_json(&format!("/api/v1/roles/{role_id}/authorization"))
            .await
    }

    async fn replace_managed_user_authorization(
        &self,
        user_id: Uuid,
        input: ReplaceAuthorizationInput,
    ) -> Result<AuthorizationSettings, AppError> {
        let body = serde_json::json!({
            "policy": input.policy,
            "expected_version": input.expected_version,
            "reason": input.reason,
        });
        self.request_json_with_key(
            reqwest::Method::PUT,
            &format!("/api/v1/users/{user_id}/authorization"),
            Some(&body),
            Some(&input.idempotency_key),
        )
        .await
    }

    async fn replace_managed_role_authorization(
        &self,
        role_id: Uuid,
        input: ReplaceAuthorizationInput,
    ) -> Result<AuthorizationSettings, AppError> {
        let body = serde_json::json!({
            "policy": input.policy,
            "expected_version": input.expected_version,
            "reason": input.reason,
        });
        self.request_json_with_key(
            reqwest::Method::PUT,
            &format!("/api/v1/roles/{role_id}/authorization"),
            Some(&body),
            Some(&input.idempotency_key),
        )
        .await
    }

    async fn create_managed_user(&self, input: NewUserInput) -> Result<ManagedUser, AppError> {
        self.post_json("/api/v1/users", &input).await
    }

    async fn set_managed_user_status(
        &self,
        user_id: Uuid,
        status: UserStatus,
        expected_version: i64,
    ) -> Result<ManagedUser, AppError> {
        self.patch_json(
            &format!("/api/v1/users/{user_id}/status"),
            &serde_json::json!({ "status": status, "expected_version": expected_version }),
        )
        .await
    }

    async fn replace_managed_user_roles(
        &self,
        user_id: Uuid,
        role_codes: Vec<String>,
        expected_version: i64,
    ) -> Result<ManagedUser, AppError> {
        self.put_json(
            &format!("/api/v1/users/{user_id}/roles"),
            &serde_json::json!({ "role_codes": role_codes, "expected_version": expected_version }),
        )
        .await
    }

    async fn list_managed_user_sessions(
        &self,
        user_id: Uuid,
    ) -> Result<Vec<SessionInfo>, AppError> {
        self.get_json(&format!("/api/v1/users/{user_id}/sessions"))
            .await
    }

    async fn revoke_managed_user_session(
        &self,
        user_id: Uuid,
        session_id: Uuid,
    ) -> Result<SessionInfo, AppError> {
        self.delete_json(&format!("/api/v1/users/{user_id}/sessions/{session_id}"))
            .await
    }

    async fn managed_user_audit(&self, user_id: Uuid) -> Result<Vec<AuditEvent>, AppError> {
        self.get_json(&format!("/api/v1/users/{user_id}/audit"))
            .await
    }

    async fn create_mobile_pairing(&self) -> Result<MobilePairingInfo, AppError> {
        self.post_json("/api/v1/mobile/pairings", &serde_json::json!({}))
            .await
    }

    async fn list_mobile_devices(&self) -> Result<Vec<SessionInfo>, AppError> {
        self.get_json("/api/v1/mobile/devices").await
    }

    async fn revoke_mobile_device(&self, session_id: Uuid) -> Result<SessionInfo, AppError> {
        self.delete_json(&format!("/api/v1/mobile/devices/{session_id}"))
            .await
    }

    // ---------- 销售出库履约（企业服务器 HTTP） ----------

    async fn current_user_id(&self) -> Result<Uuid, AppError> {
        self.cached_user_id().await
    }

    async fn ai_tools(&self) -> Result<Vec<AiTool>, AppError> {
        self.get_json("/api/v1/ai/tools").await
    }

    async fn invoke_ai_tool(
        &self,
        tool_name: &str,
        params: serde_json::Value,
    ) -> Result<AiToolResult, AppError> {
        self.post_json(
            "/api/v1/ai/tools/invoke",
            &serde_json::json!({ "tool": tool_name, "params": params }),
        )
        .await
    }

    async fn prepare_print(&self, request: PreparePrintCommand) -> Result<PrintJob, AppError> {
        self.post_json("/api/v1/print/jobs", &request).await
    }

    async fn get_print_job(&self, job_id: Uuid) -> Result<PrintJob, AppError> {
        self.get_json(&format!("/api/v1/print/jobs/{job_id}")).await
    }

    async fn list_print_jobs(
        &self,
        source_type: Option<PrintSourceType>,
        source_id: Option<Uuid>,
    ) -> Result<Vec<PrintJob>, AppError> {
        let mut path = "/api/v1/print/jobs".to_string();
        let mut query = Vec::new();
        if let Some(source_type) = source_type {
            query.push(format!("source_type={}", source_type.as_code()));
        }
        if let Some(source_id) = source_id {
            query.push(format!("source_id={source_id}"));
        }
        if !query.is_empty() {
            path.push('?');
            path.push_str(&query.join("&"));
        }
        self.get_json(&path).await
    }

    async fn begin_print_job(
        &self,
        job_id: Uuid,
        expected_version: i64,
        printer: PrintPrinter,
    ) -> Result<PrintJob, AppError> {
        self.post_json(
            &format!("/api/v1/print/jobs/{job_id}/begin"),
            &serde_json::json!({ "expected_version": expected_version, "printer": printer }),
        )
        .await
    }

    async fn spool_print_job(
        &self,
        job_id: Uuid,
        expected_version: i64,
        pages: u32,
        output_sha256: String,
    ) -> Result<PrintJob, AppError> {
        self.post_json(
            &format!("/api/v1/print/jobs/{job_id}/spooled"),
            &serde_json::json!({ "expected_version": expected_version, "pages": pages, "output_sha256": output_sha256 }),
        )
        .await
    }

    async fn fail_print_job(
        &self,
        job_id: Uuid,
        expected_version: i64,
        error: PrintFailure,
    ) -> Result<PrintJob, AppError> {
        self.post_json(
            &format!("/api/v1/print/jobs/{job_id}/fail"),
            &serde_json::json!({ "expected_version": expected_version, "error": error }),
        )
        .await
    }

    async fn retry_print_job(
        &self,
        job_id: Uuid,
        expected_version: i64,
        printer: PrintPrinter,
    ) -> Result<PrintJob, AppError> {
        self.post_json(
            &format!("/api/v1/print/jobs/{job_id}/retry"),
            &serde_json::json!({ "expected_version": expected_version, "printer": printer }),
        )
        .await
    }

    async fn record_print_export(
        &self,
        job_id: Uuid,
        expected_version: i64,
        output_sha256: String,
    ) -> Result<PrintJob, AppError> {
        self.post_json(
            &format!("/api/v1/print/jobs/{job_id}/exported"),
            &serde_json::json!({ "expected_version": expected_version, "output_sha256": output_sha256 }),
        )
        .await
    }

    async fn cancel_print_job(
        &self,
        job_id: Uuid,
        expected_version: i64,
    ) -> Result<PrintJob, AppError> {
        self.post_json(
            &format!("/api/v1/print/jobs/{job_id}/cancel"),
            &serde_json::json!({ "expected_version": expected_version }),
        )
        .await
    }

    async fn list_fulfillment_plans(&self) -> Result<Vec<FulfillmentPlanState>, AppError> {
        self.get_json("/api/v1/fulfillment/plans").await
    }

    async fn get_fulfillment_plan(&self, plan_id: Uuid) -> Result<FulfillmentPlanState, AppError> {
        self.get_json(&format!("/api/v1/fulfillment/plans/{plan_id}"))
            .await
    }

    async fn create_fulfillment_plan(
        &self,
        input: CreateFulfillmentPlanInput,
    ) -> Result<FulfillmentPlanState, AppError> {
        let body = wire::CreateFulfillmentPlan {
            sales_order_id: input.sales_order_id,
            customer_id: input.customer_id,
            warehouse_id: input.warehouse_id,
            document_no: input.document_no,
            allocation_rule: input.allocation_rule,
            algorithm_version: input.algorithm_version,
            lines: input
                .lines
                .into_iter()
                .map(|line| wire::FulfillmentPlanLineRequest {
                    line_no: line.line_no,
                    sales_order_line_id: line.sales_order_line_id,
                    reservation_id: line.reservation_id,
                    sku_id: line.sku_id,
                    reel_id: line.reel_id,
                    lot_code: line.lot_code,
                    location_code: line.location_code,
                    planned_qty: line.planned_qty,
                    tolerance: line.tolerance,
                    assigned_to: line.assigned_to,
                })
                .collect(),
        };
        self.post_json_with_key("/api/v1/fulfillment/plans", &body, &input.idempotency_key)
            .await
    }

    async fn allocate_fulfillment_plan(
        &self,
        input: AllocateFulfillmentPlanInput,
    ) -> Result<FulfillmentPlanState, AppError> {
        let body = wire::AllocateFulfillmentPlan {
            expected_plan_version: input.expected_plan_version,
            assignments: input
                .assignments
                .into_iter()
                .map(|assignment| wire::FulfillmentTaskAssignmentRequest {
                    plan_line_id: assignment.plan_line_id,
                    assigned_to: assignment.assigned_to,
                })
                .collect(),
        };
        self.post_json_with_key(
            &format!("/api/v1/fulfillment/plans/{}/allocate", input.plan_id),
            &body,
            &input.idempotency_key,
        )
        .await
    }

    async fn revise_fulfillment_plan_line(
        &self,
        input: ReviseFulfillmentPlanLineInput,
    ) -> Result<FulfillmentPlanState, AppError> {
        let body = wire::ReviseFulfillmentPlanLine {
            expected_plan_version: input.expected_plan_version,
            plan_line_id: input.plan_line_id,
            expected_plan_line_version: input.expected_plan_line_version,
            planned_qty: input.planned_qty,
            tolerance: input.tolerance,
            reason: input.reason,
        };
        self.post_json_with_key(
            &format!("/api/v1/fulfillment/plans/{}/revise", input.plan_id),
            &body,
            &input.idempotency_key,
        )
        .await
    }

    async fn cancel_fulfillment_plan(
        &self,
        input: CancelFulfillmentPlanInput,
    ) -> Result<FulfillmentPlanState, AppError> {
        let body = wire::CancelFulfillmentPlan {
            expected_plan_version: input.expected_plan_version,
            reason: input.reason,
        };
        self.post_json_with_key(
            &format!("/api/v1/fulfillment/plans/{}/cancel", input.plan_id),
            &body,
            &input.idempotency_key,
        )
        .await
    }

    async fn apply_fulfillment_task_action(
        &self,
        input: FulfillmentTaskActionInput,
    ) -> Result<FulfillmentPlanState, AppError> {
        let path = format!(
            "/api/v1/fulfillment/tasks/{}/{}",
            input.task_id,
            input.action.endpoint()
        );
        match input.action {
            FulfillmentTaskAction::Start
            | FulfillmentTaskAction::SubmitReview
            | FulfillmentTaskAction::ApproveReview => {
                let body = wire::FulfillmentTaskVersion {
                    expected_task_version: input.expected_task_version,
                };
                self.post_json_with_key(&path, &body, &input.idempotency_key)
                    .await
            }
            FulfillmentTaskAction::CompletePick | FulfillmentTaskAction::CorrectActual => {
                let actual_qty = input
                    .actual_qty
                    .ok_or_else(|| AppError::Validation("完成/修正拣货必须填写实测数量".into()))?;
                let body = wire::FulfillmentCompletePick {
                    expected_task_version: input.expected_task_version,
                    actual_qty,
                };
                self.post_json_with_key(&path, &body, &input.idempotency_key)
                    .await
            }
            FulfillmentTaskAction::UpdateLogistics => {
                let body = wire::FulfillmentUpdateLogistics {
                    expected_task_version: input.expected_task_version,
                    carrier: input.carrier,
                    tracking_no: input.tracking_no,
                };
                self.post_json_with_key(&path, &body, &input.idempotency_key)
                    .await
            }
            FulfillmentTaskAction::RejectReview => {
                let reason = input
                    .reason
                    .ok_or_else(|| AppError::Validation("驳回复核必须填写原因".into()))?;
                let body = wire::FulfillmentRejectReview {
                    expected_task_version: input.expected_task_version,
                    reason,
                };
                self.post_json_with_key(&path, &body, &input.idempotency_key)
                    .await
            }
        }
    }

    async fn post_fulfillment_task(
        &self,
        input: FulfillmentPostInput,
    ) -> Result<FulfillmentPostingResult, AppError> {
        let body = wire::FulfillmentTaskVersion {
            expected_task_version: input.expected_task_version,
        };
        self.post_json_with_key(
            &format!("/api/v1/fulfillment/tasks/{}/post", input.task_id),
            &body,
            &input.idempotency_key,
        )
        .await
    }

    async fn list_fulfillment_scans(&self, task_id: Uuid) -> Result<Vec<PickScanEvent>, AppError> {
        self.get_json(&format!("/api/v1/fulfillment/tasks/{task_id}/scans"))
            .await
    }

    async fn record_fulfillment_scan(
        &self,
        input: RecordFulfillmentScanInput,
    ) -> Result<PickScanEvent, AppError> {
        let body = wire::FulfillmentRecordScan {
            scan_key: input.scan_key.clone(),
            content: wire::FulfillmentScanContent {
                sku_id: input.sku_id,
                warehouse_id: input.warehouse_id,
                reel_id: input.reel_id,
                location_code: input.location_code,
                observed_qty: input.observed_qty,
            },
            // 服务端以会话身份覆盖，这里仅为契约完整性填充。
            scanned_by: self.cached_user_id().await?,
            scanned_at: input.scanned_at,
        };
        self.post_json_with_key(
            &format!("/api/v1/fulfillment/tasks/{}/scans", input.task_id),
            &body,
            &input.scan_key,
        )
        .await
    }
}

#[cfg(test)]
mod backend_rule_tests {
    use super::*;
    use cablepilot_core::domain::quantity::{Meters, Money};
    use cablepilot_core::domain::reel::NewReel;

    fn test_reel() -> CableReel {
        CableReel::receive(NewReel {
            tenant_id: new_id(),
            sku_id: new_id(),
            warehouse_id: new_id(),
            location_id: None,
            reel_code: "DESKTOP-RULE-TEST".into(),
            lot_code: None,
            length: Meters::new(Decimal::from(80), "length").unwrap(),
            cost_value: Money::rounded(Decimal::from(800)),
            quality_status: QualityStatus::Released,
        })
        .unwrap()
    }

    fn reservation(reel: &CableReel, status: ReservationStatus) -> StockReservation {
        StockReservation {
            id: new_id(),
            tenant_id: reel.tenant_id,
            organization_id: new_id(),
            source_document_id: new_id(),
            source_line_id: new_id(),
            sku_id: reel.sku_id,
            warehouse_id: reel.warehouse_id,
            reel_id: Some(reel.id),
            reserved_qty: Decimal::from(5),
            fulfilled_qty: Decimal::ZERO,
            released_qty: Decimal::ZERO,
            status,
            version: 1,
            allocation_rule: "fifo".into(),
            algorithm_version: "v1".into(),
            expires_at: None,
            created_at: String::new(),
            released_at: None,
        }
    }

    #[test]
    fn permission_redacted_costs_are_safe_and_authorized_values_are_preserved() {
        let reel = test_reel();
        let mut value = serde_json::to_value(&reel).unwrap();
        value
            .as_object_mut()
            .unwrap()
            .remove("remaining_cost_value");
        let decoded: CableReel = decode_business_json(value).unwrap();
        assert_eq!(decoded.id, reel.id);
        assert_eq!(decoded.remaining_cost_value, Money::ZERO);
        let authorized: CableReel =
            decode_business_json(serde_json::to_value(&reel).unwrap()).unwrap();
        assert_eq!(authorized, reel);

        let mut value = serde_json::json!({
            "reel_id": reel.id,
            "recorded_remaining_m": "80",
            "rebuilt_from_events_m": "80",
            "rebuilt_from_ledger_m": "80",
            "balance_on_hand": "0",
            "recorded_reserved_m": "0",
            "rebuilt_from_events_reserved_m": "0",
            "balance_reserved": "0",
            "recorded_blocked_m": "0",
            "rebuilt_from_events_blocked_m": "0",
            "rebuilt_from_ledger_blocked_m": "0",
            "balance_blocked": "0",
            "consistent": true
        });
        let decoded: ReelReconciliation = decode_business_json(value.clone()).unwrap();
        assert_eq!(decoded.recorded_remaining_cost, Decimal::ZERO);
        assert_eq!(decoded.rebuilt_from_ledger_cost, Decimal::ZERO);
        assert!(decoded.consistent);
        value["recorded_remaining_cost"] = serde_json::json!("800");
        value["rebuilt_from_ledger_cost"] = serde_json::json!("800");
        let authorized: ReelReconciliation = decode_business_json(value).unwrap();
        assert_eq!(authorized.recorded_remaining_cost, Decimal::from(800));
        assert_eq!(authorized.rebuilt_from_ledger_cost, Decimal::from(800));
    }

    fn request(reason: &str, version: i64) -> CloseTransferInput {
        CloseTransferInput {
            transfer_order_id: Uuid::from_u128(42),
            reason: reason.into(),
            expected_version: version,
            idempotency_key: String::new(),
        }
    }

    #[test]
    fn identical_unknown_result_retries_keep_the_key() {
        let mut pending = PendingWrite::default();
        let first = pending.prepare(request("运输报损", 3));
        let retry = pending.prepare(request("运输报损", 3));
        let reused_input = pending.prepare(first.clone());

        assert_eq!(first, retry);
        assert_eq!(first, reused_input);
        assert!(!first.idempotency_key.is_empty());
    }

    #[test]
    fn changed_payload_or_success_starts_a_new_request() {
        let mut pending = PendingWrite::default();
        let first = pending.prepare(request("运输报损", 3));
        let changed = pending.prepare(request("运输报损", 4));
        assert_ne!(first.idempotency_key, changed.idempotency_key);

        pending.clear();
        let after_success = pending.prepare(request("运输报损", 4));
        assert_ne!(changed.idempotency_key, after_success.idempotency_key);
    }

    #[test]
    fn finance_unknown_result_retries_keep_allocations_reason_and_key() {
        let document_id = new_id();
        let payment = || RecordPaymentInput {
            allocations: vec![NewPaymentAllocation {
                finance_document_id: document_id,
                amount: Decimal::from(25),
            }],
            method: "bank".into(),
            note: Some("跨单收款".into()),
            idempotency_key: String::new(),
        };
        let mut pending = PendingWrite::default();
        let first = pending.prepare(payment());
        assert_eq!(pending.prepare(payment()), first);
        assert!(!first.idempotency_key.is_empty());
        let mut changed = payment();
        changed.allocations[0].amount = Decimal::from(26);
        assert_ne!(
            pending.prepare(changed).idempotency_key,
            first.idempotency_key
        );

        let mut reversal_pending = PendingWrite::<ReversePaymentInput>::default();
        let payment_id = new_id();
        let reversal = || ReversePaymentInput {
            payment_id,
            reason: "客户退款".into(),
            idempotency_key: String::new(),
        };
        let first_reversal = reversal_pending.prepare(reversal());
        let replay = reversal_pending.prepare(reversal());
        assert_eq!(replay, first_reversal);
        assert_eq!(replay.payment_id, payment_id);
        assert!(!first_reversal.idempotency_key.is_empty());

        let mut void_pending = PendingWrite::<VoidFinanceDocumentInput>::default();
        let void = || VoidFinanceDocumentInput {
            document_id,
            expected_version: 3,
            reason: "重复登记".into(),
            idempotency_key: String::new(),
        };
        let first_void = void_pending.prepare(void());
        assert_eq!(void_pending.prepare(void()), first_void);
        assert!(!first_void.idempotency_key.is_empty());
        let mut changed_void = void();
        changed_void.reason = "客户取消".into();
        assert_ne!(
            void_pending.prepare(changed_void).idempotency_key,
            first_void.idempotency_key
        );
    }

    #[test]
    fn stock_planning_retries_preserve_cas_timestamp_and_key() {
        let at = time::OffsetDateTime::from_unix_timestamp(1_767_225_600).unwrap();
        let request = || AcknowledgeStockAlertInput {
            warehouse_id: Uuid::from_u128(1),
            sku_id: Uuid::from_u128(2),
            expected_episode_no: 3,
            expected_policy_version: 4,
            acknowledged_at: at,
            idempotency_key: String::new(),
        };
        let mut pending = PendingWrite::default();
        let first = pending.prepare(request());
        assert_eq!(pending.prepare(request()), first);
        assert_eq!(pending.request().unwrap().expected_episode_no, 3);
        assert_eq!(pending.request().unwrap().expected_policy_version, 4);
        assert_eq!(pending.request().unwrap().acknowledged_at, at);
        assert!(!first.idempotency_key.is_empty());
    }

    #[test]
    fn stock_policy_wire_bodies_match_server_contract_without_identity_or_key() {
        let at = time::OffsetDateTime::from_unix_timestamp(1_767_225_600).unwrap();
        let refresh = serde_json::to_value(wire::RefreshStockPlanning { as_of: at }).unwrap();
        assert_eq!(refresh.as_object().unwrap().len(), 1);
        assert!(refresh["as_of"].is_string());
        assert!(refresh.get("idempotency_key").is_none());
        assert!(refresh.get("actor_user_id").is_none());

        let convert = serde_json::to_value(wire::ConvertPurchaseSuggestion {
            warehouse_id: Uuid::from_u128(1),
            sku_id: Uuid::from_u128(2),
            supplier_id: None,
            note: Some("补货".into()),
            converted_at: at,
        })
        .unwrap();
        assert_eq!(
            convert["warehouse_id"].as_str().unwrap(),
            Uuid::from_u128(1).to_string()
        );
        assert_eq!(
            convert["sku_id"].as_str().unwrap(),
            Uuid::from_u128(2).to_string()
        );
        assert!(convert["converted_at"].is_string());
        assert!(convert.get("suggestion_id").is_none());
        assert!(convert.get("tenant_id").is_none());
        assert!(convert.get("organization_id").is_none());
        assert!(convert.get("actor_user_id").is_none());
        assert!(convert.get("idempotency_key").is_none());
    }

    #[test]
    fn business_http_client_errors_are_definite_and_server_errors_stay_unknown() {
        for status in [
            reqwest::StatusCode::BAD_REQUEST,
            reqwest::StatusCode::PAYLOAD_TOO_LARGE,
            reqwest::StatusCode::UNPROCESSABLE_ENTITY,
        ] {
            assert!(matches!(
                map_http_error(status, "request rejected".into()),
                AppError::Validation(_)
            ));
        }
        for status in [
            reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            reqwest::StatusCode::BAD_GATEWAY,
            reqwest::StatusCode::SERVICE_UNAVAILABLE,
        ] {
            assert!(matches!(
                map_http_error(status, "result unknown".into()),
                AppError::Storage(_)
            ));
        }
    }

    #[test]
    fn attachment_upload_uses_canonical_standard_base64() {
        assert_eq!(standard_base64(b""), "");
        assert_eq!(standard_base64(b"f"), "Zg==");
        assert_eq!(standard_base64(b"fo"), "Zm8=");
        assert_eq!(standard_base64(b"foo"), "Zm9v");
        assert_eq!(standard_base64(b"foob"), "Zm9vYg==");
        assert_eq!(standard_base64(b"fooba"), "Zm9vYmE=");
        assert_eq!(standard_base64(b"foobar"), "Zm9vYmFy");
        assert_eq!(standard_base64(&[0xff, 0xd8, 0xff]), "/9j/");
    }

    #[test]
    fn unknown_attachment_retry_keeps_bytes_metadata_and_key() {
        let original = UploadAttachmentInput {
            source_type: AttachmentSourceType::ProductSku,
            source_id: Uuid::nil(),
            original_name: "图纸.pdf".into(),
            declared_mime: "application/pdf".into(),
            visibility: AttachmentVisibility::Organization,
            idempotency_key: String::new(),
            content: b"%PDF-1.7\n\x00\x80\xff".to_vec(),
        };
        let mut pending = PendingWrite::default();
        let first = pending.prepare(original.clone());
        let saved = pending.request().unwrap();
        assert_eq!(saved, original);
        assert!(saved.idempotency_key.is_empty());
        assert_eq!(saved.content, original.content);
        assert_eq!(pending.prepare(original), first);
        assert!(pending.has_request());

        let original = request("运输报损", 7);
        let mut pending = PendingWrite::default();
        let first = pending.prepare(original.clone());
        let saved = pending.request().unwrap();
        assert_eq!(saved, original);
        assert_eq!(saved.transfer_order_id, original.transfer_order_id);
        assert_eq!(saved.expected_version, 7);
        assert_eq!(saved.reason, "运输报损");
        assert!(saved.idempotency_key.is_empty());
        assert_eq!(pending.prepare(original), first);
    }

    #[test]
    fn active_order_reservations_are_not_transfer_candidates() {
        let reel = test_reel();
        let warehouse = Some(reel.warehouse_id);
        assert!(reel_can_transfer(&reel, warehouse, &[]));
        assert!(!reel_can_transfer(
            &reel,
            warehouse,
            &[reservation(&reel, ReservationStatus::Active)]
        ));
        assert!(reel_can_transfer(
            &reel,
            warehouse,
            &[reservation(&reel, ReservationStatus::Released)]
        ));

        let mut reserved = reel.clone();
        reserved.reserved_length = Meters::new(Decimal::from(5), "reserved").unwrap();
        assert!(!reel_can_transfer(&reserved, warehouse, &[]));
    }

    #[test]
    fn submission_availability_matches_domain_reel_rules() {
        let reel = test_reel();
        assert!(quality_submission_blocked(&reel).is_none());
        for status in [
            ReelStatus::Empty,
            ReelStatus::InTransit,
            ReelStatus::Picking,
            ReelStatus::Scrapped,
        ] {
            let mut blocked = reel.clone();
            blocked.status = status;
            assert!(quality_submission_blocked(&blocked).is_some());
        }
        let mut ordinarily_frozen = reel.clone();
        ordinarily_frozen.status = ReelStatus::Frozen;
        assert!(quality_submission_blocked(&ordinarily_frozen).is_some());

        let mut quarantined = reel;
        quarantined.status = ReelStatus::Quarantined;
        quarantined.quality_status = QualityStatus::Quarantined;
        assert!(quality_submission_blocked(&quarantined).is_none());
    }

    #[test]
    fn invoice_wire_dtos_match_server_contract_and_exclude_identity() {
        let source_id = Uuid::from_u128(11);
        let invoice_id = Uuid::from_u128(12);
        let attempt_id = Uuid::from_u128(13);
        let amount = Money::rounded(Decimal::from_str("125.50").unwrap());
        let create = wire::CreateInvoiceRequest {
            document_no: "INV-001".into(),
            kind: InvoiceRequestKind::Normal,
            sources: vec![wire::NewInvoiceRequestSource {
                source_type: InvoiceRequestSourceType::SalesOrder,
                source_document_id: source_id,
                amount,
                currency: "CNY".into(),
            }],
            amount,
            currency: "CNY".into(),
            original_invoice_id: None,
        };
        let value = serde_json::to_value(create).unwrap();
        assert_eq!(value["document_no"], "INV-001");
        assert_eq!(value["kind"], "normal");
        assert_eq!(value["sources"][0]["source_type"], "sales_order");
        assert_eq!(
            value["sources"][0]["source_document_id"],
            serde_json::json!(source_id)
        );
        assert_eq!(
            value["sources"][0]["amount"],
            serde_json::to_value(amount).unwrap()
        );
        assert_eq!(value["amount"], serde_json::to_value(amount).unwrap());
        assert_eq!(value["currency"], "CNY");
        for forbidden in [
            "tenant_id",
            "organization_id",
            "actor_user_id",
            "idempotency_key",
        ] {
            assert!(value.get(forbidden).is_none());
            assert!(value["sources"][0].get(forbidden).is_none());
        }

        let complete = serde_json::to_value(wire::CompleteInvoiceHandoff {
            expected_version: 4,
            attempt_id,
            outcome: InvoiceHandoffOutcome::Unknown,
            provider_reference: None,
            external_invoice_id: None,
            failure_code: Some("TIMEOUT".into()),
        })
        .unwrap();
        assert_eq!(complete["outcome"], "unknown");
        assert_eq!(complete["attempt_id"], serde_json::json!(attempt_id));
        assert_eq!(complete["failure_code"], "TIMEOUT");
        assert!(complete.get("tenant_id").is_none());

        let reconcile = serde_json::to_value(wire::ReconcileInvoiceHandoff {
            expected_version: 5,
            outcome: InvoiceHandoffReconciliationOutcome::NotCreated,
            evidence: "provider query confirms not created".into(),
        })
        .unwrap();
        assert_eq!(reconcile["outcome"], "not_created");

        let external = serde_json::to_value(wire::CreateExternalInvoice {
            handoff_id: attempt_id,
            expected_version: 6,
            external_invoice_id: invoice_id,
            invoice_no: "FP-001".into(),
        })
        .unwrap();
        assert_eq!(external["handoff_id"], serde_json::json!(attempt_id));
        assert_eq!(
            external["external_invoice_id"],
            serde_json::json!(invoice_id)
        );
        assert_eq!(external["invoice_no"], "FP-001");
        assert!(external.get("actor_user_id").is_none());

        let event = serde_json::to_value(wire::RecordExternalInvoiceEvent {
            event_id: "evt-1".into(),
            sequence: 1,
            kind: ExternalInvoiceEventKind::Issued,
            amount,
            currency: "CNY".into(),
            occurred_at: "2026-01-01T00:00:00Z".into(),
        })
        .unwrap();
        assert_eq!(event["kind"], "issued");
        assert_eq!(event["sequence"], 1);
        assert_eq!(event["event_id"], "evt-1");
        assert!(event.get("idempotency_key").is_none());
    }

    #[test]
    fn invoice_unknown_result_retries_preserve_version_and_key() {
        let request = || InvoiceRequestActionInput {
            request_id: Uuid::from_u128(21),
            expected_version: 7,
            idempotency_key: String::new(),
        };
        let mut pending = PendingWrite::default();
        let first = pending.prepare(request());
        assert_eq!(pending.prepare(request()), first);
        assert!(!first.idempotency_key.is_empty());
        assert_eq!(first.expected_version, 7);

        let mut changed = request();
        changed.expected_version = 8;
        assert_ne!(
            pending.prepare(changed).idempotency_key,
            first.idempotency_key
        );
    }

    #[test]
    fn different_units_are_never_summed_together() {
        let line = |unit: &str, quantity: Decimal| TransferOrderLine {
            id: new_id(),
            tenant_id: Uuid::nil(),
            transfer_order_id: new_id(),
            line_no: 1,
            sku_id: Uuid::nil(),
            sku_code_snapshot: unit.into(),
            base_unit_code: unit.into(),
            reel_id: None,
            lot_code: None,
            quality_status: QualityStatus::Released,
            planned_qty: quantity,
            unit_cost_value: Money::ZERO,
            shipped_qty: quantity,
            received_qty: Decimal::ZERO,
            shipped_cost_value: Money::ZERO,
            received_cost_value: Money::ZERO,
            difference_qty: Decimal::ZERO,
            difference_cost_value: Money::ZERO,
            blocked_qty: Decimal::ZERO,
            version: 1,
        };
        assert_eq!(
            in_transit_by_unit(&[line("m", Decimal::from(80)), line("pcs", Decimal::from(2))]),
            "80 m + 2 pcs"
        );
    }
}
