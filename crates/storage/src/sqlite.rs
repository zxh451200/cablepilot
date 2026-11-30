//! SQLite 实现（Solo 单机模式）。
//!
//! - 开启 WAL 和 busy_timeout；写事务用 `BEGIN IMMEDIATE`，同一时间只有一个写者。
//! - 长度/数量/金额存成“乘以 1,000,000 的整数”（列名以 `_e6` 结尾），读写时用 `to_e6` / `from_e6` 转换。
//! - 查询结果用 `#[derive(sqlx::FromRow)]` 的结构体接收，再转换成业务对象。

use crate::{builtin_field_defaults, builtin_scope_defaults, db_err, document_date, invalid_data};
use async_trait::async_trait;
use cablepilot_core::domain::attachment::{
    Attachment, AttachmentAcl, AttachmentObjectKey, AttachmentSourceType, AttachmentVisibility,
};
use cablepilot_core::domain::background::{BackgroundJob, BackgroundJobLease, BackgroundJobStatus};
use cablepilot_core::domain::finance::{FinancePayment, FinancePaymentStatus, PaymentAllocation};
use cablepilot_core::domain::fulfillment::{
    FulfillmentDeliveryLine, FulfillmentPlan, FulfillmentPlanLine, FulfillmentPlanStatus,
    PickScanContent, PickScanEvent, PickingTask, PickingTaskStatus, ReviewSnapshot,
    ReviewSnapshotStatus, ScanMismatch, ScanResult,
};
use cablepilot_core::domain::identity::{
    permission, AccessEffect, AuthContext, AuthorizationPolicy, DataScopeRule, FieldPermissionRule,
    ManagedUser, Role, ScopeType, SessionInfo, SessionKind, Team, TeamStatus, UserAccount,
    UserStatus,
};
use cablepilot_core::domain::ids::{DocumentId, OrganizationId, TenantId, UserId};
use cablepilot_core::domain::import::{ImportJob, ImportRow, ImportStatus, ImportTarget};
use cablepilot_core::domain::inventory::{
    BalanceKey, InventoryBalance, LedgerEntry, MovementKind, SourceDocumentType, SourceRef,
    TransferOrder, TransferOrderLine, TransferOrderStatus,
};
use cablepilot_core::domain::location::{
    ReelLocationMove, ReelLocationMoveStatus, WarehouseLocation, WarehouseLocationId,
    WarehouseRack, WarehouseZone, WarehouseZoneId, WarehouseZoneType,
};
use cablepilot_core::domain::master::{Company, Sku, SkuStatus, Warehouse};
use cablepilot_core::domain::opening_stock::{OpeningStockBatch, OpeningStockLine};
use cablepilot_core::domain::outbox::{OutboxLease, OutboxMetadata, OutboxStats};
use cablepilot_core::domain::partner::{
    BusinessPartner, PartnerContact, PartnerStatus, PartnerType,
};
use cablepilot_core::domain::print::{PrintJob, PrintJobStatus, PrintSourceType};
use cablepilot_core::domain::purchase::{
    FinanceDirection, FinanceDocument, FinanceStatus, GoodsReceipt, GoodsReceiptLine,
    GoodsReceiptStatus, PurchaseOrder, PurchaseOrderLine, PurchaseOrderStatus, PurchaseReturn,
    PurchaseReturnLine, PurchaseReturnSourceLine, PurchaseReturnStatus,
};
use cablepilot_core::domain::quality::{
    QualityInspection, QualityInspectionStatus, ScrapDisposition,
};
use cablepilot_core::domain::quantity::{Meters, Money};
use cablepilot_core::domain::quote::{QuoteStatus, SalesQuote, SalesQuoteLine};
use cablepilot_core::domain::reel::{CableReel, QualityStatus, ReelStatus};
use cablepilot_core::domain::reservation::{ReservationStatus, StockReservation};
use cablepilot_core::domain::sales::{
    ApprovalStatus, LegacySalesDeliveryAudit, SalesDelivery, SalesDeliveryLine, SalesOrder,
    SalesOrderLine, SalesOrderStatus, SalesReturn, SalesReturnCredit, SalesReturnLine,
    SalesReturnStatus,
};
use cablepilot_core::domain::shipment::{
    validate_signoff_lines, DeliveryException, DeliveryExceptionStatus, DeliveryExceptionType,
    DeliverySignoff, EvidenceLink, Shipment, ShipmentLine, ShipmentStatus, SignoffLine,
    SignoffStatus, TrackingEvent,
};
use cablepilot_core::domain::stock_policy::{
    PurchaseRequestDraft, PurchaseSuggestion, StockAlert, StockAlertStatus, StockPlanningInput,
    StockPolicy,
};
use cablepilot_core::repository::{
    AuditEvent, Database, FinanceDocumentPrintRow, FulfillmentPlanState, IdempotencyClaim,
    OutboxEvent, ReelEvent, SalesCreditExposure, ShipmentState, Transaction,
};
use cablepilot_core::services::identity::{IdentityStore, IdentityTransaction};
use cablepilot_core::AppError;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::SqlitePool;
use std::path::Path;
use std::time::Duration;
use time::OffsetDateTime;
use uuid::Uuid;

#[path = "background_sqlite.rs"]
mod background_sqlite;
#[path = "import_sqlite.rs"]
mod import_sqlite;
#[path = "opening_stock_sqlite.rs"]
mod opening_stock_sqlite;
#[path = "stock_policy_sqlite.rs"]
mod stock_policy_sqlite;

// ---------- 数值转换 ----------

/// Decimal → 乘以 1,000,000 的整数。超过 6 位小数时报错，绝不悄悄截断。
pub(crate) fn to_e6(value: Decimal) -> Result<i64, AppError> {
    let scaled = value * Decimal::from(1_000_000);
    if scaled.fract() != Decimal::ZERO {
        return Err(AppError::Validation(format!("{value} 超过 6 位小数")));
    }
    match scaled.to_i64() {
        Some(number) => Ok(number),
        None => Err(AppError::Validation(format!("{value} 超出可存储范围"))),
    }
}

/// 乘以 1,000,000 的整数 → Decimal。
pub(crate) fn from_e6(value: i64) -> Decimal {
    Decimal::new(value, 6).normalize()
}

fn meters_from_e6(value: i64) -> Result<Meters, AppError> {
    match Meters::new(from_e6(value), "length") {
        Ok(meters) => Ok(meters),
        Err(e) => Err(invalid_data(e)),
    }
}

fn quality_status_from(code: &str) -> Option<cablepilot_core::domain::reel::QualityStatus> {
    cablepilot_core::domain::reel::QualityStatus::from_code(code)
}

fn user_status_from(code: &str) -> Option<cablepilot_core::domain::identity::UserStatus> {
    cablepilot_core::domain::identity::UserStatus::from_code(code)
}

pub(crate) fn money_from_e6(value: i64) -> Result<Money, AppError> {
    match Money::new(from_e6(value), "money") {
        Ok(money) => Ok(money),
        Err(e) => Err(invalid_data(e)),
    }
}

// ---------- 查询结果的行结构 ----------

#[derive(sqlx::FromRow)]
struct CompanyRow {
    tenant_id: Uuid,
    organization_id: Uuid,
    name: String,
}

#[derive(sqlx::FromRow)]
struct WarehouseRow {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    code: String,
    name: String,
}

#[derive(sqlx::FromRow)]
struct AttachmentRow {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    source_type: String,
    source_id: Uuid,
    original_name: String,
    object_key: String,
    sha256: String,
    size_bytes: i64,
    mime_type: String,
    acl_visibility: String,
    acl_read_permission: String,
    created_by: Uuid,
    created_at: OffsetDateTime,
}

impl AttachmentRow {
    fn into_attachment(self) -> Result<Attachment, AppError> {
        Ok(Attachment {
            id: self.id,
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            source_type: AttachmentSourceType::from_code(&self.source_type)
                .ok_or_else(|| invalid_data(self.source_type))?,
            source_id: self.source_id,
            original_name: self.original_name,
            object_key: AttachmentObjectKey::from_stored(&self.object_key).map_err(invalid_data)?,
            sha256: self.sha256,
            size_bytes: u64::try_from(self.size_bytes)
                .map_err(|_| invalid_data("附件大小为负数"))?,
            mime_type: self.mime_type,
            acl: AttachmentAcl {
                visibility: AttachmentVisibility::from_code(&self.acl_visibility)
                    .ok_or_else(|| invalid_data(self.acl_visibility))?,
                read_permission: self.acl_read_permission,
            },
            created_by: self.created_by,
            created_at: self.created_at,
        })
    }
}

#[derive(sqlx::FromRow)]
struct PrintJobRow {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    source_type: String,
    source_id: Uuid,
    source_version: i64,
    status: String,
    version: i64,
    updated_at: OffsetDateTime,
    job_json: String,
}

impl PrintJobRow {
    fn into_print_job(
        self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        job_id: DocumentId,
        source_type: Option<PrintSourceType>,
        source_id: Option<DocumentId>,
    ) -> Result<PrintJob, AppError> {
        let job: PrintJob = serde_json::from_str(&self.job_json).map_err(invalid_data)?;
        let stored_source_type = PrintSourceType::from_code(&self.source_type)
            .ok_or_else(|| invalid_data(&self.source_type))?;
        let stored_status =
            PrintJobStatus::from_code(&self.status).ok_or_else(|| invalid_data(&self.status))?;
        let document = &job.snapshot().document;
        if self.id != job_id
            || self.tenant_id != tenant_id
            || self.organization_id != organization_id
            || job.id != job_id
            || job.snapshot().tenant_id != tenant_id
            || job.snapshot().organization_id != organization_id
            || document.source_type != stored_source_type
            || document.source_id != self.source_id
            || document.source_version != self.source_version
            || source_type.is_some_and(|expected| expected != document.source_type)
            || source_id.is_some_and(|expected| expected != document.source_id)
            || job.status != stored_status
            || job.version != self.version
            || job.updated_at.to_offset(time::UtcOffset::UTC) != self.updated_at
        {
            return Err(invalid_data("打印任务投影或租户/组织/来源边界不一致"));
        }
        job.snapshot().verify_hash().map_err(invalid_data)?;
        Ok(job)
    }
}

const SELECT_PRINT_JOB: &str = "SELECT id, tenant_id, organization_id, source_type, source_id, \
    source_version, status, version, updated_at, job_json FROM print_jobs";

fn encode_print_job(job: &PrintJob) -> Result<String, AppError> {
    job.snapshot()
        .verify_hash()
        .map_err(|error| AppError::Storage(format!("打印快照校验失败：{error}")))?;
    serde_json::to_string(job)
        .map_err(|error| AppError::Storage(format!("打印任务序列化失败：{error}")))
}

#[derive(sqlx::FromRow)]
struct SkuRow {
    id: Uuid,
    tenant_id: Uuid,
    code: String,
    name: String,
    base_unit_code: String,
    reel_tracked: bool,
    specification: Option<String>,
    status: String,
    min_stock_e6: i64,
    safety_stock_e6: i64,
    version: i64,
}

impl SkuRow {
    fn into_sku(self) -> Result<Sku, AppError> {
        let status =
            SkuStatus::from_code(&self.status).ok_or_else(|| invalid_data(self.status.as_str()))?;
        Ok(Sku {
            id: self.id,
            tenant_id: self.tenant_id,
            code: self.code,
            name: self.name,
            base_unit_code: self.base_unit_code,
            reel_tracked: self.reel_tracked,
            specification: self.specification,
            status,
            min_stock: from_e6(self.min_stock_e6),
            safety_stock: from_e6(self.safety_stock_e6),
            version: self.version,
        })
    }
}

fn apply_quote_conversion(quote: &mut SalesQuote, source_orders: &[(Uuid, Option<String>)]) {
    if quote.status != QuoteStatus::Accepted {
        return;
    }
    if let Some((order_id, _)) = source_orders
        .iter()
        .find(|(_, note)| SalesQuote::order_source_id(note.as_deref()) == Some(quote.id))
    {
        quote.status = QuoteStatus::Converted;
        quote.converted_order_id = Some(*order_id);
    }
}

#[derive(sqlx::FromRow, Clone)]
struct SalesOrderRow {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    document_no: String,
    customer_id: Uuid,
    warehouse_id: Uuid,
    owner_user_id: Option<Uuid>,
    team_id: Option<Uuid>,
    document_date: String,
    status: String,
    approval_status: String,
    note: Option<String>,
    version: i64,
}

impl SalesOrderRow {
    fn into_order(self) -> Result<SalesOrder, AppError> {
        let status = match SalesOrderStatus::from_code(&self.status) {
            Some(value) => value,
            None => return Err(invalid_data(&self.status)),
        };
        let approval_status = match ApprovalStatus::from_code(&self.approval_status) {
            Some(value) => value,
            None => return Err(invalid_data(&self.approval_status)),
        };
        Ok(SalesOrder {
            id: self.id,
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            document_no: self.document_no,
            customer_id: self.customer_id,
            warehouse_id: self.warehouse_id,
            owner_user_id: self.owner_user_id,
            team_id: self.team_id,
            document_date: self.document_date,
            status,
            approval_status,
            note: self.note,
            version: self.version,
        })
    }
}

#[derive(sqlx::FromRow, Clone)]
struct SalesOrderLineRow {
    id: Uuid,
    tenant_id: Uuid,
    sales_order_id: Uuid,
    line_no: i32,
    sku_id: Uuid,
    sku_code_snapshot: String,
    name_snapshot: String,
    base_unit_code: String,
    ordered_qty_e6: i64,
    unit_price_e6: i64,
    delivered_qty_e6: i64,
}

impl SalesOrderLineRow {
    fn into_line(self) -> Result<SalesOrderLine, AppError> {
        Ok(SalesOrderLine {
            id: self.id,
            tenant_id: self.tenant_id,
            sales_order_id: self.sales_order_id,
            line_no: self.line_no,
            sku_id: self.sku_id,
            sku_code_snapshot: self.sku_code_snapshot,
            name_snapshot: self.name_snapshot,
            base_unit_code: self.base_unit_code,
            ordered_qty: meters_from_e6(self.ordered_qty_e6)?,
            unit_price: money_from_e6(self.unit_price_e6)?,
            delivered_qty: meters_from_e6(self.delivered_qty_e6)?,
        })
    }
}

#[derive(sqlx::FromRow, Clone)]
struct SalesDeliveryRow {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    sales_order_id: Uuid,
    document_no: String,
    customer_id: Uuid,
    warehouse_id: Uuid,
    delivered_at: String,
    idempotency_key: String,
    version: i64,
}

impl SalesDeliveryRow {
    fn into_delivery(self) -> Result<SalesDelivery, AppError> {
        Ok(SalesDelivery {
            id: self.id,
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            sales_order_id: self.sales_order_id,
            document_no: self.document_no,
            customer_id: self.customer_id,
            warehouse_id: self.warehouse_id,
            delivered_at: self.delivered_at,
            idempotency_key: self.idempotency_key,
            version: self.version,
        })
    }
}

#[derive(sqlx::FromRow, Clone)]
struct SalesDeliveryLineRow {
    id: Uuid,
    tenant_id: Uuid,
    delivery_id: Uuid,
    sales_order_id: Uuid,
    sales_order_line_id: Uuid,
    line_no: i32,
    sku_id: Uuid,
    warehouse_id: Uuid,
    reel_id: Option<Uuid>,
    lot_code: Option<String>,
    delivered_qty_e6: i64,
    loss_qty_e6: i64,
    unit_cost_e6: i64,
    cost_amount_e6: i64,
    unit_price_e6: i64,
    sales_amount_e6: i64,
    quality_status: String,
    source_ledger_line_no: i32,
    receivable_document_id: Option<Uuid>,
    returned_qty_e6: i64,
    returned_cost_e6: i64,
    returned_credit_e6: i64,
}

impl SalesDeliveryLineRow {
    fn into_line(self) -> Result<SalesDeliveryLine, AppError> {
        Ok(SalesDeliveryLine {
            id: self.id,
            tenant_id: self.tenant_id,
            delivery_id: self.delivery_id,
            sales_order_id: self.sales_order_id,
            sales_order_line_id: self.sales_order_line_id,
            line_no: self.line_no,
            sku_id: self.sku_id,
            warehouse_id: self.warehouse_id,
            reel_id: self.reel_id,
            lot_code: self.lot_code,
            delivered_qty: meters_from_e6(self.delivered_qty_e6)?,
            loss_qty: meters_from_e6(self.loss_qty_e6)?,
            unit_cost: money_from_e6(self.unit_cost_e6)?,
            cost_amount: money_from_e6(self.cost_amount_e6)?,
            unit_price: money_from_e6(self.unit_price_e6)?,
            sales_amount: money_from_e6(self.sales_amount_e6)?,
            quality_status: self.quality_status,
            source_ledger_line_no: self.source_ledger_line_no,
            receivable_document_id: self.receivable_document_id,
            returned_qty: meters_from_e6(self.returned_qty_e6)?,
            returned_cost: money_from_e6(self.returned_cost_e6)?,
            returned_credit: money_from_e6(self.returned_credit_e6)?,
        })
    }
}

#[derive(sqlx::FromRow)]
struct ShipmentRow {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    sales_delivery_id: Uuid,
    warehouse_id: Uuid,
    document_no: String,
    carrier: Option<String>,
    tracking_no: Option<String>,
    status: String,
    version: i64,
    created_by: Uuid,
    created_at: String,
    updated_at: String,
}

impl ShipmentRow {
    fn into_shipment(self) -> Result<Shipment, AppError> {
        Ok(Shipment {
            id: self.id,
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            sales_delivery_id: self.sales_delivery_id,
            warehouse_id: self.warehouse_id,
            document_no: self.document_no,
            carrier: self.carrier,
            tracking_no: self.tracking_no,
            status: ShipmentStatus::from_code(&self.status)
                .ok_or_else(|| invalid_data(self.status))?,
            version: self.version,
            created_by: self.created_by,
            created_at: self.created_at,
            updated_at: self.updated_at,
        })
    }
}

#[derive(sqlx::FromRow)]
struct ShipmentLineRow {
    id: Uuid,
    shipment_id: Uuid,
    sales_delivery_line_id: Uuid,
    line_no: i32,
    sku_id: Uuid,
    reel_id: Option<Uuid>,
    lot_code: Option<String>,
    shipped_qty_e6: i64,
    unit_code: String,
    version: i64,
}

impl ShipmentLineRow {
    fn into_line(self) -> Result<ShipmentLine, AppError> {
        Ok(ShipmentLine {
            id: self.id,
            shipment_id: self.shipment_id,
            sales_delivery_line_id: self.sales_delivery_line_id,
            line_no: self.line_no,
            sku_id: self.sku_id,
            reel_id: self.reel_id,
            lot_code: self.lot_code,
            shipped_qty: from_e6(self.shipped_qty_e6),
            unit_code: self.unit_code,
            version: self.version,
        })
    }
}

#[derive(sqlx::FromRow)]
struct TrackingEventRow {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    shipment_id: Uuid,
    sequence: i64,
    event_type: String,
    status: String,
    description: Option<String>,
    location: Option<String>,
    occurred_at: String,
    recorded_by: Uuid,
    recorded_at: String,
}

impl TrackingEventRow {
    fn into_event(self) -> Result<TrackingEvent, AppError> {
        Ok(TrackingEvent {
            id: self.id,
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            shipment_id: self.shipment_id,
            sequence: self.sequence,
            event_type: self.event_type,
            status: ShipmentStatus::from_code(&self.status)
                .ok_or_else(|| invalid_data(self.status))?,
            description: self.description,
            location: self.location,
            occurred_at: self.occurred_at,
            recorded_by: self.recorded_by,
            recorded_at: self.recorded_at,
        })
    }
}

#[derive(sqlx::FromRow)]
struct DeliverySignoffRow {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    shipment_id: Uuid,
    receiver_name: String,
    signed_at: Option<String>,
    note: Option<String>,
    status: String,
    version: i64,
}

impl DeliverySignoffRow {
    fn into_signoff(self) -> Result<DeliverySignoff, AppError> {
        Ok(DeliverySignoff {
            id: self.id,
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            shipment_id: self.shipment_id,
            receiver_name: self.receiver_name,
            signed_at: self.signed_at,
            note: self.note,
            status: SignoffStatus::from_code(&self.status)
                .ok_or_else(|| invalid_data(self.status))?,
            version: self.version,
        })
    }
}

#[derive(sqlx::FromRow)]
struct SignoffLineRow {
    id: Uuid,
    signoff_id: Uuid,
    shipment_line_id: Uuid,
    signed_qty_e6: i64,
    refused_qty_e6: i64,
    unresolved_qty_e6: i64,
    version: i64,
}

impl SignoffLineRow {
    fn into_line(self) -> Result<SignoffLine, AppError> {
        Ok(SignoffLine {
            id: self.id,
            signoff_id: self.signoff_id,
            shipment_line_id: self.shipment_line_id,
            signed_qty: from_e6(self.signed_qty_e6),
            refused_qty: from_e6(self.refused_qty_e6),
            unresolved_qty: from_e6(self.unresolved_qty_e6),
            version: self.version,
        })
    }
}

#[derive(sqlx::FromRow)]
struct DeliveryExceptionRow {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    shipment_id: Uuid,
    signoff_line_id: Option<Uuid>,
    exception_type: String,
    description: String,
    status: String,
    resolution_note: Option<String>,
    version: i64,
    created_by: Uuid,
    created_at: String,
    resolved_by: Option<Uuid>,
    resolved_at: Option<String>,
}

impl DeliveryExceptionRow {
    fn into_exception(self) -> Result<DeliveryException, AppError> {
        Ok(DeliveryException {
            id: self.id,
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            shipment_id: self.shipment_id,
            signoff_line_id: self.signoff_line_id,
            exception_type: DeliveryExceptionType::from_code(&self.exception_type)
                .ok_or_else(|| invalid_data(self.exception_type))?,
            description: self.description,
            status: DeliveryExceptionStatus::from_code(&self.status)
                .ok_or_else(|| invalid_data(self.status))?,
            resolution_note: self.resolution_note,
            version: self.version,
            created_by: self.created_by,
            created_at: self.created_at,
            resolved_by: self.resolved_by,
            resolved_at: self.resolved_at,
        })
    }
}

#[derive(sqlx::FromRow)]
struct EvidenceLinkRow {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    shipment_id: Uuid,
    signoff_id: Option<Uuid>,
    exception_id: Option<Uuid>,
    attachment_id: Uuid,
    created_by: Uuid,
    created_at: String,
}

impl EvidenceLinkRow {
    fn into_link(self) -> Result<EvidenceLink, AppError> {
        Ok(EvidenceLink {
            id: self.id,
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            shipment_id: self.shipment_id,
            signoff_id: self.signoff_id,
            exception_id: self.exception_id,
            attachment_id: self.attachment_id,
            created_by: self.created_by,
            created_at: self.created_at,
        })
    }
}

const SELECT_SHIPMENT: &str = "SELECT id, tenant_id, organization_id, sales_delivery_id, warehouse_id, document_no, carrier, tracking_no, status, version, created_by, created_at, updated_at FROM shipments";
const SELECT_SHIPMENT_LINE: &str = "SELECT id, shipment_id, sales_delivery_line_id, line_no, sku_id, reel_id, lot_code, shipped_qty_e6, unit_code, version FROM shipment_lines";
const SELECT_TRACKING_EVENT: &str = "SELECT id, tenant_id, organization_id, shipment_id, sequence, event_type, status, description, location, occurred_at, recorded_by, recorded_at FROM tracking_events";
const SELECT_SIGNOFF: &str = "SELECT id, tenant_id, organization_id, shipment_id, receiver_name, signed_at, note, status, version FROM delivery_signoffs";
const SELECT_SIGNOFF_LINE: &str = "SELECT id, signoff_id, shipment_line_id, signed_qty_e6, refused_qty_e6, unresolved_qty_e6, version FROM signoff_lines";
const SELECT_EXCEPTION: &str = "SELECT id, tenant_id, organization_id, shipment_id, signoff_line_id, exception_type, description, status, resolution_note, version, created_by, created_at, resolved_by, resolved_at FROM delivery_exceptions";
const SELECT_EVIDENCE_LINK: &str = "SELECT id, tenant_id, organization_id, shipment_id, signoff_id, exception_id, attachment_id, created_by, created_at FROM evidence_links";

async fn load_shipment_on(
    conn: &mut sqlx::SqliteConnection,
    tenant_id: Uuid,
    organization_id: Uuid,
    shipment_id: Uuid,
    _for_update: bool,
) -> Result<Option<ShipmentState>, AppError> {
    let sql = format!("{SELECT_SHIPMENT} WHERE tenant_id = ? AND organization_id = ? AND id = ?");
    let row: Option<ShipmentRow> = sqlx::query_as(&sql)
        .bind(tenant_id)
        .bind(organization_id)
        .bind(shipment_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(db_err)?;
    let Some(row) = row else { return Ok(None) };
    let shipment = row.into_shipment()?;
    let line_rows: Vec<ShipmentLineRow> = sqlx::query_as(&format!(
        "{SELECT_SHIPMENT_LINE} WHERE shipment_id = ? ORDER BY line_no, id"
    ))
    .bind(shipment_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(db_err)?;
    let event_rows: Vec<TrackingEventRow> = sqlx::query_as(&format!(
        "{SELECT_TRACKING_EVENT} WHERE tenant_id = ? AND organization_id = ? AND shipment_id = ? ORDER BY sequence"
    ))
    .bind(tenant_id)
    .bind(organization_id)
    .bind(shipment_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(db_err)?;
    let signoff_row: Option<DeliverySignoffRow> = sqlx::query_as(&format!(
        "{SELECT_SIGNOFF} WHERE tenant_id = ? AND organization_id = ? AND shipment_id = ?"
    ))
    .bind(tenant_id)
    .bind(organization_id)
    .bind(shipment_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_err)?;
    let signoff = match signoff_row {
        Some(row) => {
            let signoff = row.into_signoff()?;
            let rows: Vec<SignoffLineRow> = sqlx::query_as(&format!(
                "{SELECT_SIGNOFF_LINE} WHERE signoff_id = ? ORDER BY shipment_line_id"
            ))
            .bind(signoff.id)
            .fetch_all(&mut *conn)
            .await
            .map_err(db_err)?;
            Some((
                signoff,
                rows.into_iter()
                    .map(SignoffLineRow::into_line)
                    .collect::<Result<_, _>>()?,
            ))
        }
        None => None,
    };
    let exception_rows: Vec<DeliveryExceptionRow> = sqlx::query_as(&format!(
        "{SELECT_EXCEPTION} WHERE tenant_id = ? AND organization_id = ? AND shipment_id = ? ORDER BY created_at, id"
    ))
    .bind(tenant_id)
    .bind(organization_id)
    .bind(shipment_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(db_err)?;
    let evidence_rows: Vec<EvidenceLinkRow> = sqlx::query_as(&format!(
        "{SELECT_EVIDENCE_LINK} WHERE tenant_id = ? AND organization_id = ? AND shipment_id = ? ORDER BY created_at, id"
    ))
    .bind(tenant_id)
    .bind(organization_id)
    .bind(shipment_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(db_err)?;
    Ok(Some(ShipmentState {
        shipment,
        lines: line_rows
            .into_iter()
            .map(ShipmentLineRow::into_line)
            .collect::<Result<_, _>>()?,
        tracking_events: event_rows
            .into_iter()
            .map(TrackingEventRow::into_event)
            .collect::<Result<_, _>>()?,
        signoff,
        exceptions: exception_rows
            .into_iter()
            .map(DeliveryExceptionRow::into_exception)
            .collect::<Result<_, _>>()?,
        evidence_links: evidence_rows
            .into_iter()
            .map(EvidenceLinkRow::into_link)
            .collect::<Result<_, _>>()?,
    }))
}

#[derive(sqlx::FromRow, Clone)]
struct SalesReturnRow {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    document_no: String,
    customer_id: Uuid,
    warehouse_id: Uuid,
    document_date: String,
    status: String,
    note: Option<String>,
    version: i64,
    posted_at: Option<String>,
    rejected_at: Option<String>,
    cancelled_at: Option<String>,
}

impl SalesReturnRow {
    fn into_returned(self) -> Result<SalesReturn, AppError> {
        let status = SalesReturnStatus::from_code(&self.status)
            .ok_or_else(|| invalid_data(self.status.as_str()))?;
        Ok(SalesReturn {
            id: self.id,
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            document_no: self.document_no,
            customer_id: self.customer_id,
            warehouse_id: self.warehouse_id,
            document_date: self.document_date,
            status,
            note: self.note,
            version: self.version,
            posted_at: self.posted_at,
            rejected_at: self.rejected_at,
            cancelled_at: self.cancelled_at,
        })
    }
}

#[derive(sqlx::FromRow, Clone)]
struct SalesReturnLineRow {
    id: Uuid,
    tenant_id: Uuid,
    sales_return_id: Uuid,
    line_no: i32,
    delivery_line_id: Uuid,
    sales_order_id: Uuid,
    sales_order_line_id: Uuid,
    sku_id: Uuid,
    warehouse_id: Uuid,
    reel_id: Option<Uuid>,
    return_qty_e6: i64,
    original_unit_cost_e6: i64,
    cost_amount_e6: i64,
    original_unit_price_e6: i64,
    credit_amount_e6: i64,
    reason: String,
    returned_reel_id: Option<Uuid>,
    ledger_entry_id: Option<Uuid>,
}

impl SalesReturnLineRow {
    fn into_line(self) -> Result<SalesReturnLine, AppError> {
        Ok(SalesReturnLine {
            id: self.id,
            tenant_id: self.tenant_id,
            sales_return_id: self.sales_return_id,
            line_no: self.line_no,
            delivery_line_id: self.delivery_line_id,
            sales_order_id: self.sales_order_id,
            sales_order_line_id: self.sales_order_line_id,
            sku_id: self.sku_id,
            warehouse_id: self.warehouse_id,
            reel_id: self.reel_id,
            return_qty: meters_from_e6(self.return_qty_e6)?,
            original_unit_cost: money_from_e6(self.original_unit_cost_e6)?,
            cost_amount: money_from_e6(self.cost_amount_e6)?,
            original_unit_price: money_from_e6(self.original_unit_price_e6)?,
            credit_amount: money_from_e6(self.credit_amount_e6)?,
            reason: self.reason,
            returned_reel_id: self.returned_reel_id,
            ledger_entry_id: self.ledger_entry_id,
        })
    }
}

#[derive(sqlx::FromRow, Clone)]
struct SalesReturnCreditRow {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    sales_return_id: Uuid,
    sales_return_line_id: Uuid,
    original_receivable_id: Uuid,
    customer_id: Uuid,
    document_no: String,
    amount_e6: i64,
    original_unit_price_e6: i64,
    status: String,
    created_at: String,
}

impl SalesReturnCreditRow {
    fn into_credit(self) -> Result<SalesReturnCredit, AppError> {
        Ok(SalesReturnCredit {
            id: self.id,
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            sales_return_id: self.sales_return_id,
            sales_return_line_id: self.sales_return_line_id,
            original_receivable_id: self.original_receivable_id,
            customer_id: self.customer_id,
            document_no: self.document_no,
            amount: money_from_e6(self.amount_e6)?,
            original_unit_price: money_from_e6(self.original_unit_price_e6)?,
            status: self.status,
            created_at: self.created_at,
        })
    }
}

#[derive(sqlx::FromRow, Clone)]
struct LegacySalesDeliveryAuditRow {
    id: Uuid,
    tenant_id: Uuid,
    sales_order_id: Uuid,
    sales_order_line_id: Uuid,
    delivered_qty_e6: i64,
    reason: String,
    migrated_at: String,
}

impl LegacySalesDeliveryAuditRow {
    fn into_audit(self) -> Result<LegacySalesDeliveryAudit, AppError> {
        Ok(LegacySalesDeliveryAudit {
            id: self.id,
            tenant_id: self.tenant_id,
            sales_order_id: self.sales_order_id,
            sales_order_line_id: self.sales_order_line_id,
            delivered_qty: meters_from_e6(self.delivered_qty_e6)?,
            reason: self.reason,
            migrated_at: self.migrated_at,
        })
    }
}

#[derive(sqlx::FromRow, Clone)]
struct SalesQuoteRow {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    document_no: String,
    customer_id: Uuid,
    warehouse_id: Uuid,
    owner_user_id: Option<Uuid>,
    team_id: Option<Uuid>,
    document_date: String,
    valid_until: Option<String>,
    status: String,
    note: Option<String>,
    version: i64,
}

impl SalesQuoteRow {
    fn into_quote(self) -> Result<SalesQuote, AppError> {
        let status = match QuoteStatus::from_code(&self.status) {
            Some(value) => value,
            None => return Err(invalid_data(&self.status)),
        };
        Ok(SalesQuote {
            id: self.id,
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            document_no: self.document_no,
            customer_id: self.customer_id,
            warehouse_id: self.warehouse_id,
            owner_user_id: self.owner_user_id,
            team_id: self.team_id,
            document_date: self.document_date,
            valid_until: self.valid_until,
            status,
            converted_order_id: None,
            note: self.note,
            version: self.version,
        })
    }
}

#[derive(sqlx::FromRow, Clone)]
struct SalesQuoteLineRow {
    id: Uuid,
    tenant_id: Uuid,
    sales_quote_id: Uuid,
    line_no: i32,
    sku_id: Uuid,
    sku_code_snapshot: String,
    name_snapshot: String,
    base_unit_code: String,
    quoted_qty_e6: i64,
    unit_price_e6: i64,
}

impl SalesQuoteLineRow {
    fn into_line(self) -> Result<SalesQuoteLine, AppError> {
        Ok(SalesQuoteLine {
            id: self.id,
            tenant_id: self.tenant_id,
            sales_quote_id: self.sales_quote_id,
            line_no: self.line_no,
            sku_id: self.sku_id,
            sku_code_snapshot: self.sku_code_snapshot,
            name_snapshot: self.name_snapshot,
            base_unit_code: self.base_unit_code,
            quoted_qty: meters_from_e6(self.quoted_qty_e6)?,
            unit_price: money_from_e6(self.unit_price_e6)?,
        })
    }
}

#[derive(sqlx::FromRow)]
struct PurchaseOrderRow {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    document_no: String,
    supplier_id: Uuid,
    warehouse_id: Uuid,
    document_date: String,
    status: String,
    note: Option<String>,
    version: i64,
}

impl PurchaseOrderRow {
    fn into_order(self) -> Result<PurchaseOrder, AppError> {
        let status = match PurchaseOrderStatus::from_code(&self.status) {
            Some(value) => value,
            None => return Err(invalid_data(&self.status)),
        };
        Ok(PurchaseOrder {
            id: self.id,
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            document_no: self.document_no,
            supplier_id: self.supplier_id,
            warehouse_id: self.warehouse_id,
            document_date: self.document_date,
            status,
            note: self.note,
            version: self.version,
        })
    }
}

#[derive(sqlx::FromRow, Clone)]
struct PurchaseOrderLineRow {
    id: Uuid,
    tenant_id: Uuid,
    purchase_order_id: Uuid,
    line_no: i32,
    sku_id: Uuid,
    sku_code_snapshot: String,
    name_snapshot: String,
    base_unit_code: String,
    reel_count: i64,
    expected_length_m_e6: i64,
    unit_cost_e6: i64,
    received_reels: i64,
}

impl PurchaseOrderLineRow {
    fn into_line(self) -> Result<PurchaseOrderLine, AppError> {
        Ok(PurchaseOrderLine {
            id: self.id,
            tenant_id: self.tenant_id,
            purchase_order_id: self.purchase_order_id,
            line_no: self.line_no,
            sku_id: self.sku_id,
            sku_code_snapshot: self.sku_code_snapshot,
            name_snapshot: self.name_snapshot,
            base_unit_code: self.base_unit_code,
            reel_count: self.reel_count.max(0) as u32,
            expected_length: meters_from_e6(self.expected_length_m_e6)?,
            unit_cost: money_from_e6(self.unit_cost_e6)?,
            received_reels: self.received_reels.max(0) as u32,
        })
    }
}

#[derive(sqlx::FromRow)]
struct GoodsReceiptRow {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    document_no: String,
    purchase_order_id: Option<Uuid>,
    supplier_id: Option<Uuid>,
    warehouse_id: Uuid,
    status: String,
    note: Option<String>,
    version: i64,
    created_at: String,
}

impl GoodsReceiptRow {
    fn into_receipt(self) -> Result<GoodsReceipt, AppError> {
        let status = match GoodsReceiptStatus::from_code(&self.status) {
            Some(value) => value,
            None => return Err(invalid_data(&self.status)),
        };
        Ok(GoodsReceipt {
            id: self.id,
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            document_no: self.document_no,
            purchase_order_id: self.purchase_order_id,
            supplier_id: self.supplier_id,
            warehouse_id: self.warehouse_id,
            status,
            note: self.note,
            document_date: document_date(&self.created_at)?,
            version: self.version,
        })
    }
}

#[derive(sqlx::FromRow, Clone)]
struct GoodsReceiptLineRow {
    id: Uuid,
    tenant_id: Uuid,
    goods_receipt_id: Uuid,
    line_no: i32,
    purchase_order_line_id: Option<Uuid>,
    sku_id: Uuid,
    reel_code: String,
    lot_code: Option<String>,
    received_length_m_e6: i64,
    cost_value_e6: i64,
    quality_status: String,
}

impl GoodsReceiptLineRow {
    fn into_line(self) -> Result<GoodsReceiptLine, AppError> {
        let quality_status = match quality_status_from(&self.quality_status) {
            Some(value) => value,
            None => return Err(invalid_data(&self.quality_status)),
        };
        Ok(GoodsReceiptLine {
            id: self.id,
            tenant_id: self.tenant_id,
            goods_receipt_id: self.goods_receipt_id,
            line_no: self.line_no,
            purchase_order_line_id: self.purchase_order_line_id,
            sku_id: self.sku_id,
            reel_code: self.reel_code,
            lot_code: self.lot_code,
            received_length: meters_from_e6(self.received_length_m_e6)?,
            cost_value: money_from_e6(self.cost_value_e6)?,
            quality_status,
        })
    }
}

#[derive(sqlx::FromRow)]
struct QualityInspectionRow {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    reel_id: Uuid,
    status: String,
    reason: String,
    submitted_by: Uuid,
    submitted_at: String,
    decision_reason: Option<String>,
    scrap_disposition: Option<String>,
    approved_by: Option<Uuid>,
    decided_at: Option<String>,
    version: i64,
}

impl QualityInspectionRow {
    fn into_inspection(self) -> Result<QualityInspection, AppError> {
        let status = QualityInspectionStatus::from_code(&self.status)
            .ok_or_else(|| invalid_data(self.status.as_str()))?;
        let scrap_disposition = self
            .scrap_disposition
            .as_deref()
            .map(|code| {
                ScrapDisposition::from_code(code).ok_or_else(|| invalid_data("scrap_disposition"))
            })
            .transpose()?;
        let submitted_at = OffsetDateTime::parse(
            &self.submitted_at,
            &time::format_description::well_known::Rfc3339,
        )
        .map_err(invalid_data)?;
        Ok(QualityInspection {
            id: self.id,
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            reel_id: self.reel_id,
            status,
            reason: self.reason,
            submitted_by: self.submitted_by,
            submitted_at,
            decision_reason: self.decision_reason,
            scrap_disposition,
            approved_by: self.approved_by,
            decided_at: optional_timestamp(self.decided_at)?,
            version: self.version,
        })
    }
}

#[derive(sqlx::FromRow)]
struct PurchaseReturnRow {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    document_no: String,
    supplier_id: Option<Uuid>,
    warehouse_id: Uuid,
    document_date: String,
    status: String,
    note: Option<String>,
    version: i64,
    approved_at: Option<String>,
    posted_at: Option<String>,
    cancelled_at: Option<String>,
}

fn timestamp_text(value: OffsetDateTime) -> Result<String, AppError> {
    value
        .format(&time::format_description::well_known::Rfc3339)
        .map_err(|error| invalid_data(error.to_string()))
}

pub(crate) fn optional_timestamp(
    value: Option<String>,
) -> Result<Option<OffsetDateTime>, AppError> {
    value
        .map(|text| {
            OffsetDateTime::parse(&text, &time::format_description::well_known::Rfc3339)
                .map_err(invalid_data)
        })
        .transpose()
}

impl PurchaseReturnRow {
    fn into_document(self) -> Result<PurchaseReturn, AppError> {
        let status = PurchaseReturnStatus::from_code(&self.status)
            .ok_or_else(|| invalid_data(self.status.as_str()))?;
        Ok(PurchaseReturn {
            id: self.id,
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            document_no: self.document_no,
            supplier_id: self.supplier_id,
            warehouse_id: self.warehouse_id,
            document_date: self.document_date,
            status,
            note: self.note,
            version: self.version,
            approved_at: optional_timestamp(self.approved_at)?,
            posted_at: optional_timestamp(self.posted_at)?,
            cancelled_at: optional_timestamp(self.cancelled_at)?,
        })
    }
}

#[derive(sqlx::FromRow, Clone)]
struct PurchaseReturnLineRow {
    id: Uuid,
    tenant_id: Uuid,
    purchase_return_id: Uuid,
    line_no: i32,
    receipt_line_id: Uuid,
    sku_id: Uuid,
    warehouse_id: Uuid,
    reel_id: Option<Uuid>,
    reel_code_snapshot: Option<String>,
    lot_code: Option<String>,
    return_qty_e6: i64,
    unit_cost_e6: i64,
    cost_value_e6: i64,
    quality_status: String,
    reason: String,
}

impl PurchaseReturnLineRow {
    fn into_line(self) -> Result<PurchaseReturnLine, AppError> {
        let quality_status = QualityStatus::from_code(&self.quality_status)
            .ok_or_else(|| invalid_data(self.quality_status.as_str()))?;
        Ok(PurchaseReturnLine {
            id: self.id,
            tenant_id: self.tenant_id,
            purchase_return_id: self.purchase_return_id,
            line_no: self.line_no,
            receipt_line_id: self.receipt_line_id,
            sku_id: self.sku_id,
            warehouse_id: self.warehouse_id,
            reel_id: self.reel_id,
            reel_code_snapshot: self.reel_code_snapshot,
            lot_code: self.lot_code,
            return_qty: meters_from_e6(self.return_qty_e6)?,
            unit_cost: money_from_e6(self.unit_cost_e6)?,
            cost_value: money_from_e6(self.cost_value_e6)?,
            quality_status,
            reason: self.reason,
        })
    }
}

#[derive(sqlx::FromRow)]
struct PurchaseReturnSourceRow {
    receipt_id: Uuid,
    receipt_line_id: Uuid,
    receipt_line_no: i32,
    tenant_id: Uuid,
    organization_id: Uuid,
    warehouse_id: Uuid,
    supplier_id: Option<Uuid>,
    sku_id: Uuid,
    base_unit_code: String,
    reel_tracked: bool,
    reel_code: String,
    lot_code: Option<String>,
    received_length_m_e6: i64,
    returned_qty_e6: i64,
    cost_value_e6: i64,
    returned_cost_e6: i64,
    quality_status: String,
}

impl PurchaseReturnSourceRow {
    fn into_source(self) -> Result<PurchaseReturnSourceLine, AppError> {
        let received_qty = meters_from_e6(self.received_length_m_e6)?;
        let received_cost = money_from_e6(self.cost_value_e6)?;
        let quality_status = QualityStatus::from_code(&self.quality_status)
            .ok_or_else(|| invalid_data(self.quality_status.as_str()))?;
        Ok(PurchaseReturnSourceLine {
            receipt_id: self.receipt_id,
            receipt_line_id: self.receipt_line_id,
            receipt_line_no: self.receipt_line_no,
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            warehouse_id: self.warehouse_id,
            supplier_id: self.supplier_id,
            sku_id: self.sku_id,
            base_unit_code: self.base_unit_code,
            reel_tracked: self.reel_tracked,
            reel_code: self.reel_code,
            lot_code: self.lot_code,
            received_qty,
            returned_qty: meters_from_e6(self.returned_qty_e6)?,
            received_cost,
            returned_cost: money_from_e6(self.returned_cost_e6)?,
            unit_cost: Money::rounded(received_cost.value() / received_qty.value()),
            quality_status,
        })
    }
}

#[derive(sqlx::FromRow, Clone)]
struct FinanceDocumentRow {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    document_no: String,
    direction: String,
    partner_id: Option<Uuid>,
    source_document_type: String,
    source_document_id: Uuid,
    amount_e6: i64,
    settled_amount_e6: i64,
    status: String,
    due_date: Option<String>,
    version: i64,
}

impl FinanceDocumentRow {
    fn into_document(self) -> Result<FinanceDocument, AppError> {
        let direction = match FinanceDirection::from_code(&self.direction) {
            Some(value) => value,
            None => return Err(invalid_data(&self.direction)),
        };
        let status = match FinanceStatus::from_code(&self.status) {
            Some(value) => value,
            None => return Err(invalid_data(&self.status)),
        };
        Ok(FinanceDocument {
            id: self.id,
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            document_no: self.document_no,
            direction,
            partner_id: self.partner_id,
            source_document_type: self.source_document_type,
            source_document_id: self.source_document_id,
            amount: money_from_e6(self.amount_e6)?,
            settled_amount: money_from_e6(self.settled_amount_e6)?,
            status,
            due_date: self.due_date,
            version: self.version,
        })
    }
}

#[derive(sqlx::FromRow)]
struct FinanceDocumentSnapshotRow {
    #[sqlx(flatten)]
    document: FinanceDocumentRow,
    settled_amount_e6: i64,
    voided_at: Option<String>,
}

impl FinanceDocumentSnapshotRow {
    fn into_snapshot(
        self,
        snapshot_before: OffsetDateTime,
    ) -> Result<(FinanceDocument, Money), AppError> {
        let mut document = self.document.into_document()?;
        let voided_at = optional_timestamp(self.voided_at)?;
        // A known later void must not leak into history. NULL legacy void times
        // stay Void at every boundary because their actual status is unknown.
        if document.status == FinanceStatus::Void
            && voided_at.is_some_and(|at| at >= snapshot_before)
        {
            document.status = FinanceStatus::Open;
        }
        Ok((document, money_from_e6(self.settled_amount_e6)?))
    }
}

#[derive(sqlx::FromRow)]
struct FinanceDocumentPrintStorageRow {
    #[sqlx(flatten)]
    document: FinanceDocumentRow,
    created_at: String,
}

#[derive(sqlx::FromRow)]
struct FinancePaymentRow {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    finance_document_id: Option<Uuid>,
    direction: String,
    partner_id: Option<Uuid>,
    amount_e6: i64,
    method: String,
    note: Option<String>,
    paid_at: OffsetDateTime,
    correlation_id: Uuid,
    status: String,
    reversal_of_id: Option<Uuid>,
    reversed_at: Option<OffsetDateTime>,
}

impl FinancePaymentRow {
    fn into_payment(self) -> Result<FinancePayment, AppError> {
        let direction = FinanceDirection::from_code(&self.direction)
            .ok_or_else(|| invalid_data(self.direction.as_str()))?;
        let status = FinancePaymentStatus::from_code(&self.status)
            .ok_or_else(|| invalid_data(self.status.as_str()))?;
        Ok(FinancePayment {
            id: self.id,
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            finance_document_id: self.finance_document_id,
            direction,
            partner_id: self.partner_id,
            amount: money_from_e6(self.amount_e6)?,
            method: self.method,
            note: self.note,
            paid_at: self.paid_at,
            correlation_id: self.correlation_id,
            status,
            reversal_of_id: self.reversal_of_id,
            reversed_at: self.reversed_at,
        })
    }
}

#[derive(sqlx::FromRow)]
struct PaymentAllocationRow {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    payment_id: Uuid,
    finance_document_id: Uuid,
    amount_e6: i64,
    created_at: OffsetDateTime,
}

impl PaymentAllocationRow {
    fn into_allocation(self) -> Result<PaymentAllocation, AppError> {
        Ok(PaymentAllocation {
            id: self.id,
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            payment_id: self.payment_id,
            finance_document_id: self.finance_document_id,
            amount: money_from_e6(self.amount_e6)?,
            created_at: self.created_at,
        })
    }
}

#[derive(sqlx::FromRow)]
struct UserRow {
    id: Uuid,
    login_name: String,
    display_name: String,
    password_hash: Option<String>,
    status: String,
}

impl UserRow {
    fn into_user(self) -> Result<UserAccount, AppError> {
        let status = match user_status_from(&self.status) {
            Some(value) => value,
            None => return Err(invalid_data(&self.status)),
        };
        Ok(UserAccount {
            id: self.id,
            login_name: self.login_name,
            display_name: self.display_name,
            password_hash: self.password_hash,
            status,
        })
    }
}

#[derive(sqlx::FromRow)]
struct ManagedUserRow {
    id: Uuid,
    login_name: String,
    display_name: String,
    status: String,
    role_codes: String,
    permissions: String,
    version: i64,
    authz_version: i64,
}

impl ManagedUserRow {
    fn into_user(self) -> Result<ManagedUser, AppError> {
        let status = UserStatus::from_code(&self.status)
            .ok_or_else(|| invalid_data(format!("用户状态 {}", self.status)))?;
        let role_codes: serde_json::Value =
            serde_json::from_str(&self.role_codes).map_err(invalid_data)?;
        let permissions: serde_json::Value =
            serde_json::from_str(&self.permissions).map_err(invalid_data)?;
        let role_codes = role_codes
            .as_array()
            .ok_or_else(|| invalid_data("用户角色不是数组"))?
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .map(str::to_string)
                    .ok_or_else(|| invalid_data("用户角色编码不是字符串"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let permissions = permissions
            .as_array()
            .ok_or_else(|| invalid_data("用户权限不是数组"))?
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .map(str::to_string)
                    .ok_or_else(|| invalid_data("用户权限不是字符串"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ManagedUser {
            id: self.id,
            login_name: self.login_name,
            display_name: self.display_name,
            status,
            role_codes,
            permissions,
            version: self.version,
            authz_version: self.authz_version,
        })
    }
}

#[derive(sqlx::FromRow)]
struct SessionInfoRow {
    id: Uuid,
    user_id: Uuid,
    login_name: String,
    display_name: String,
    created_at: OffsetDateTime,
    expires_at: OffsetDateTime,
    authz_version: i64,
    session_kind: String,
    device_name: Option<String>,
}

impl SessionInfoRow {
    fn into_session(self) -> Result<SessionInfo, AppError> {
        Ok(SessionInfo {
            id: self.id,
            user_id: self.user_id,
            login_name: self.login_name,
            display_name: self.display_name,
            created_at: self.created_at,
            expires_at: self.expires_at,
            authz_version: self.authz_version,
            session_kind: SessionKind::from_code(&self.session_kind)
                .ok_or_else(|| invalid_data("未知会话类型"))?,
            device_name: self.device_name,
        })
    }
}

#[derive(sqlx::FromRow)]
struct RoleRow {
    id: Uuid,
    tenant_id: Uuid,
    role_code: String,
    role_name: String,
    version: i64,
    deleted_at: Option<OffsetDateTime>,
}

impl RoleRow {
    fn into_role(self, permissions: Vec<String>) -> Role {
        Role {
            id: self.id,
            tenant_id: self.tenant_id,
            role_code: self.role_code,
            role_name: self.role_name,
            permissions,
            version: self.version,
            deleted_at: self.deleted_at,
        }
    }
}

#[derive(sqlx::FromRow)]
struct TeamRow {
    id: Uuid,
    tenant_id: Uuid,
    team_code: String,
    team_name: String,
    status: String,
    version: i64,
}

impl TeamRow {
    fn into_team(self, member_user_ids: Vec<UserId>) -> Result<Team, AppError> {
        let status = TeamStatus::from_code(&self.status)
            .ok_or_else(|| invalid_data(format!("未知团队状态 {}", self.status)))?;
        Ok(Team {
            id: self.id,
            tenant_id: self.tenant_id,
            team_code: self.team_code,
            team_name: self.team_name,
            status,
            member_user_ids,
            version: self.version,
        })
    }
}

#[derive(sqlx::FromRow)]
struct SessionRow {
    tenant_id: Uuid,
    user_id: Uuid,
    display_name: String,
    permission: String,
    session_authz_version: i64,
}

#[derive(sqlx::FromRow)]
struct AuthorizationScopeRow {
    resource_code: String,
    scope_type: String,
    scope_key: String,
    effect: String,
}

impl AuthorizationScopeRow {
    fn into_rule(self) -> Result<DataScopeRule, AppError> {
        let scope_type = ScopeType::from_code(&self.scope_type)
            .ok_or_else(|| invalid_data(format!("未知数据范围类型 {}", self.scope_type)))?;
        let effect = AccessEffect::from_code(&self.effect)
            .ok_or_else(|| invalid_data(format!("未知数据范围效果 {}", self.effect)))?;
        Ok(DataScopeRule {
            resource: self.resource_code,
            scope_type,
            scope_key: (!self.scope_key.is_empty()).then(|| self.scope_key.clone()),
            effect,
        })
    }
}

#[derive(sqlx::FromRow)]
struct AuthorizationFieldRow {
    field_code: String,
    effect: String,
}

impl AuthorizationFieldRow {
    fn into_rule(self) -> Result<FieldPermissionRule, AppError> {
        let effect = AccessEffect::from_code(&self.effect)
            .ok_or_else(|| invalid_data(format!("未知字段授权效果 {}", self.effect)))?;
        Ok(FieldPermissionRule {
            field: self.field_code,
            effect,
        })
    }
}

async fn load_authorization_policy(
    connection: &mut sqlx::sqlite::SqliteConnection,
    tenant_id: Uuid,
    user_id: Uuid,
) -> Result<AuthorizationPolicy, AppError> {
    let scope_rows: Vec<AuthorizationScopeRow> = sqlx::query_as(
        "SELECT resource_code, scope_type, scope_key, effect FROM authorization_scopes \
         WHERE tenant_id = ? AND ( \
           (subject_type = 'user' AND subject_id = ?) OR \
           (subject_type = 'role' AND subject_id IN ( \
             SELECT ur.role_id FROM user_roles ur \
             JOIN roles r ON r.id = ur.role_id AND r.tenant_id = ur.tenant_id \
             WHERE ur.tenant_id = ? AND ur.user_id = ? AND r.deleted_at IS NULL \
           )) \
         ) ORDER BY subject_type, resource_code, scope_type, scope_key, effect",
    )
    .bind(tenant_id)
    .bind(user_id)
    .bind(tenant_id)
    .bind(user_id)
    .fetch_all(&mut *connection)
    .await
    .map_err(db_err)?;
    let field_rows: Vec<AuthorizationFieldRow> = sqlx::query_as(
        "SELECT field_code, effect FROM authorization_fields \
         WHERE tenant_id = ? AND ( \
           (subject_type = 'user' AND subject_id = ?) OR \
           (subject_type = 'role' AND subject_id IN ( \
             SELECT ur.role_id FROM user_roles ur \
             JOIN roles r ON r.id = ur.role_id AND r.tenant_id = ur.tenant_id \
             WHERE ur.tenant_id = ? AND ur.user_id = ? AND r.deleted_at IS NULL \
           )) \
         ) ORDER BY subject_type, field_code, effect",
    )
    .bind(tenant_id)
    .bind(user_id)
    .bind(tenant_id)
    .bind(user_id)
    .fetch_all(&mut *connection)
    .await
    .map_err(db_err)?;

    authorization_policy_from_rows(scope_rows, field_rows)
}

fn authorization_policy_from_rows(
    scope_rows: Vec<AuthorizationScopeRow>,
    field_rows: Vec<AuthorizationFieldRow>,
) -> Result<AuthorizationPolicy, AppError> {
    let mut policy = AuthorizationPolicy::default();
    for row in scope_rows {
        let rule = row.into_rule()?;
        if !policy.data_scopes.contains(&rule) {
            policy.data_scopes.push(rule);
        }
    }
    for row in field_rows {
        let rule = row.into_rule()?;
        if !policy.field_permissions.contains(&rule) {
            policy.field_permissions.push(rule);
        }
    }
    Ok(policy)
}

async fn load_subject_authorization(
    connection: &mut sqlx::sqlite::SqliteConnection,
    tenant_id: Uuid,
    subject_type: &str,
    subject_id: Uuid,
) -> Result<AuthorizationPolicy, AppError> {
    let scope_rows: Vec<AuthorizationScopeRow> = sqlx::query_as(
        "SELECT resource_code, scope_type, scope_key, effect FROM authorization_scopes \
         WHERE tenant_id = ? AND subject_type = ? AND subject_id = ? \
         ORDER BY resource_code, scope_type, scope_key, effect",
    )
    .bind(tenant_id)
    .bind(subject_type)
    .bind(subject_id)
    .fetch_all(&mut *connection)
    .await
    .map_err(db_err)?;
    let field_rows: Vec<AuthorizationFieldRow> = sqlx::query_as(
        "SELECT field_code, effect FROM authorization_fields \
         WHERE tenant_id = ? AND subject_type = ? AND subject_id = ? \
         ORDER BY field_code, effect",
    )
    .bind(tenant_id)
    .bind(subject_type)
    .bind(subject_id)
    .fetch_all(&mut *connection)
    .await
    .map_err(db_err)?;
    authorization_policy_from_rows(scope_rows, field_rows)
}

async fn sync_builtin_role_authorization(
    connection: &mut sqlx::sqlite::SqliteConnection,
    role: &Role,
    role_id: Uuid,
) -> Result<(), AppError> {
    for &(resource_code, scope_type, scope_key) in builtin_scope_defaults(&role.role_code) {
        sqlx::query(
            "INSERT INTO authorization_scopes \
             (tenant_id, subject_type, subject_id, resource_code, scope_type, scope_key, effect) \
             VALUES (?, 'role', ?, ?, ?, ?, 'allow') \
             ON CONFLICT (tenant_id, subject_type, subject_id, resource_code, scope_type, scope_key) \
             DO NOTHING",
        )
        .bind(role.tenant_id)
        .bind(role_id)
        .bind(resource_code)
        .bind(scope_type)
        .bind(scope_key)
        .execute(&mut *connection)
        .await
        .map_err(db_err)?;
    }
    for field_code in builtin_field_defaults(&role.role_code) {
        sqlx::query(
            "INSERT INTO authorization_fields \
             (tenant_id, subject_type, subject_id, field_code, effect) \
             VALUES (?, 'role', ?, ?, 'allow') \
             ON CONFLICT (tenant_id, subject_type, subject_id, field_code) \
             DO NOTHING",
        )
        .bind(role.tenant_id)
        .bind(role_id)
        .bind(field_code)
        .execute(&mut *connection)
        .await
        .map_err(db_err)?;
    }
    Ok(())
}

#[derive(sqlx::FromRow)]
struct PartnerRow {
    id: Uuid,
    tenant_id: Uuid,
    partner_code: String,
    partner_type: String,
    legal_name: String,
    display_name: String,
    tax_identifier: Option<String>,
    phone: Option<String>,
    email: Option<String>,
    payment_term_days: i64,
    credit_limit_e6: i64,
    status: String,
    version: i64,
}

impl PartnerRow {
    fn into_partner(self) -> Result<BusinessPartner, AppError> {
        let partner_type = match PartnerType::from_code(&self.partner_type) {
            Some(value) => value,
            None => return Err(invalid_data(&self.partner_type)),
        };
        let status = match PartnerStatus::from_code(&self.status) {
            Some(value) => value,
            None => return Err(invalid_data(&self.status)),
        };
        Ok(BusinessPartner {
            id: self.id,
            tenant_id: self.tenant_id,
            partner_code: self.partner_code,
            partner_type,
            legal_name: self.legal_name,
            display_name: self.display_name,
            tax_identifier: self.tax_identifier,
            phone: self.phone,
            email: self.email,
            payment_term_days: self.payment_term_days.max(0) as u32,
            credit_limit: money_from_e6(self.credit_limit_e6)?,
            status,
            version: self.version,
        })
    }
}

#[derive(sqlx::FromRow)]
struct ContactRow {
    id: Uuid,
    tenant_id: Uuid,
    partner_id: Uuid,
    name: String,
    phone: Option<String>,
    email: Option<String>,
    role_title: Option<String>,
    is_primary: bool,
}

impl ContactRow {
    fn into_contact(self) -> PartnerContact {
        PartnerContact {
            id: self.id,
            tenant_id: self.tenant_id,
            partner_id: self.partner_id,
            name: self.name,
            phone: self.phone,
            email: self.email,
            role_title: self.role_title,
            is_primary: self.is_primary,
        }
    }
}

#[derive(sqlx::FromRow)]
struct WarehouseZoneRow {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    warehouse_id: Uuid,
    code: String,
    name: String,
    zone_type: String,
    is_active: bool,
    created_at: OffsetDateTime,
    updated_at: OffsetDateTime,
    version: i64,
}

impl WarehouseZoneRow {
    fn into_zone(self) -> Result<WarehouseZone, AppError> {
        let zone = WarehouseZone {
            id: self.id,
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            warehouse_id: self.warehouse_id,
            code: self.code,
            name: self.name,
            zone_type: WarehouseZoneType::from_code(&self.zone_type)
                .ok_or_else(|| invalid_data("unknown warehouse zone type"))?,
            is_active: self.is_active,
            created_at: self.created_at,
            updated_at: self.updated_at,
            version: self.version,
        };
        zone.validate().map_err(invalid_data)?;
        Ok(zone)
    }
}

#[derive(sqlx::FromRow)]
struct WarehouseRackRow {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    warehouse_id: Uuid,
    zone_id: Option<Uuid>,
    code: String,
    name: String,
    is_active: bool,
}

impl WarehouseRackRow {
    fn into_rack(self) -> Result<WarehouseRack, AppError> {
        let rack = WarehouseRack {
            id: self.id,
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            warehouse_id: self.warehouse_id,
            zone_id: self.zone_id,
            code: self.code,
            name: self.name,
            is_active: self.is_active,
        };
        rack.validate().map_err(invalid_data)?;
        Ok(rack)
    }
}

#[derive(sqlx::FromRow)]
struct WarehouseLocationRow {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    warehouse_id: Uuid,
    rack_id: Uuid,
    zone_id: Option<Uuid>,
    parent_id: Option<Uuid>,
    code: String,
    name: String,
    location_type: String,
    picking_sequence: i32,
    is_active: bool,
}

impl WarehouseLocationRow {
    fn into_location(self) -> Result<WarehouseLocation, AppError> {
        let location = WarehouseLocation {
            id: self.id,
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            warehouse_id: self.warehouse_id,
            rack_id: self.rack_id,
            zone_id: self.zone_id,
            parent_id: self.parent_id,
            code: self.code,
            name: self.name,
            location_type: self.location_type,
            picking_sequence: self.picking_sequence,
            is_active: self.is_active,
        };
        location.validate().map_err(invalid_data)?;
        Ok(location)
    }
}

#[derive(sqlx::FromRow)]
struct ReelLocationMoveRow {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    warehouse_id: Uuid,
    document_no: String,
    reel_id: Uuid,
    from_location_id: Uuid,
    to_location_id: Uuid,
    reason: String,
    created_by: Uuid,
    created_at: OffsetDateTime,
    updated_at: OffsetDateTime,
    status: String,
    posted_by: Option<Uuid>,
    posted_at: Option<OffsetDateTime>,
    version: i64,
}

impl ReelLocationMoveRow {
    fn into_move(self) -> Result<ReelLocationMove, AppError> {
        let status = ReelLocationMoveStatus::from_code(&self.status)
            .ok_or_else(|| invalid_data(self.status))?;
        let movement = ReelLocationMove {
            id: self.id,
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            warehouse_id: self.warehouse_id,
            document_no: self.document_no,
            reel_id: self.reel_id,
            from_location_id: self.from_location_id,
            to_location_id: self.to_location_id,
            reason: self.reason,
            created_by: self.created_by,
            created_at: self.created_at,
            updated_at: self.updated_at,
            status,
            posted_by: self.posted_by,
            posted_at: self.posted_at,
            version: self.version,
        };
        movement.validate().map_err(invalid_data)?;
        Ok(movement)
    }
}

#[derive(sqlx::FromRow)]
struct ReelRow {
    id: Uuid,
    tenant_id: Uuid,
    sku_id: Uuid,
    warehouse_id: Uuid,
    location_id: Option<Uuid>,
    reel_code: String,
    lot_code: Option<String>,
    parent_reel_id: Option<Uuid>,
    original_length_e6: i64,
    remaining_length_e6: i64,
    reserved_length_e6: i64,
    remaining_cost_value_e6: i64,
    quality_status: String,
    reel_status: String,
    version: i64,
}

impl ReelRow {
    fn into_reel(self) -> Result<CableReel, AppError> {
        let quality_status = match QualityStatus::from_code(&self.quality_status) {
            Some(value) => value,
            None => return Err(invalid_data(&self.quality_status)),
        };
        let status = match ReelStatus::from_code(&self.reel_status) {
            Some(value) => value,
            None => return Err(invalid_data(&self.reel_status)),
        };
        Ok(CableReel {
            id: self.id,
            tenant_id: self.tenant_id,
            sku_id: self.sku_id,
            warehouse_id: self.warehouse_id,
            location_id: self.location_id,
            reel_code: self.reel_code,
            lot_code: self.lot_code,
            parent_reel_id: self.parent_reel_id,
            original_length: meters_from_e6(self.original_length_e6)?,
            remaining_length: meters_from_e6(self.remaining_length_e6)?,
            reserved_length: meters_from_e6(self.reserved_length_e6)?,
            remaining_cost_value: money_from_e6(self.remaining_cost_value_e6)?,
            quality_status,
            status,
            version: self.version,
        })
    }
}

#[derive(sqlx::FromRow)]
struct ReelEventRow {
    id: Uuid,
    tenant_id: Uuid,
    reel_id: Uuid,
    event_type: String,
    source_document_type: String,
    source_document_id: Uuid,
    length_delta_e6: i64,
    loss_length_e6: i64,
    reservation_id: Option<Uuid>,
    reservation_delta_e6: i64,
    blocked_delta_e6: i64,
    from_warehouse_id: Option<Uuid>,
    to_warehouse_id: Option<Uuid>,
    from_location_id: Option<Uuid>,
    to_location_id: Option<Uuid>,
    reason: Option<String>,
    actor_user_id: Option<Uuid>,
    occurred_at: OffsetDateTime,
}

impl ReelEventRow {
    fn into_event(self) -> ReelEvent {
        ReelEvent {
            id: self.id,
            tenant_id: self.tenant_id,
            reel_id: self.reel_id,
            event_type: self.event_type,
            source_document_type: self.source_document_type,
            source_document_id: self.source_document_id,
            length_delta_m: from_e6(self.length_delta_e6),
            loss_length_m: from_e6(self.loss_length_e6),
            reservation_id: self.reservation_id,
            reservation_delta_m: from_e6(self.reservation_delta_e6),
            blocked_delta_m: from_e6(self.blocked_delta_e6),
            from_warehouse_id: self.from_warehouse_id,
            to_warehouse_id: self.to_warehouse_id,
            from_location_id: self.from_location_id,
            to_location_id: self.to_location_id,
            reason: self.reason,
            actor_user_id: self.actor_user_id,
            occurred_at: self.occurred_at,
        }
    }
}

#[derive(sqlx::FromRow)]
struct StockReservationRow {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    source_document_id: Uuid,
    source_line_id: Uuid,
    sku_id: Uuid,
    warehouse_id: Uuid,
    reel_id: Option<Uuid>,
    reserved_qty_e6: i64,
    fulfilled_qty_e6: i64,
    released_qty_e6: i64,
    status: String,
    version: i64,
    allocation_rule: String,
    algorithm_version: String,
    expires_at: Option<String>,
    created_at: String,
    released_at: Option<String>,
}

impl StockReservationRow {
    fn into_reservation(self) -> Result<StockReservation, AppError> {
        let status =
            ReservationStatus::from_code(&self.status).ok_or_else(|| invalid_data(&self.status))?;
        let reservation = StockReservation {
            id: self.id,
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            source_document_id: self.source_document_id,
            source_line_id: self.source_line_id,
            sku_id: self.sku_id,
            warehouse_id: self.warehouse_id,
            reel_id: self.reel_id,
            reserved_qty: from_e6(self.reserved_qty_e6),
            fulfilled_qty: from_e6(self.fulfilled_qty_e6),
            released_qty: from_e6(self.released_qty_e6),
            status,
            version: self.version,
            allocation_rule: self.allocation_rule,
            algorithm_version: self.algorithm_version,
            expires_at: self.expires_at,
            created_at: self.created_at,
            released_at: self.released_at,
        };
        reservation.validate().map_err(invalid_data)?;
        Ok(reservation)
    }
}

#[derive(sqlx::FromRow)]
struct LedgerRow {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    warehouse_id: Option<Uuid>,
    location_id: Option<Uuid>,
    in_transit: bool,
    sku_id: Uuid,
    reel_id: Option<Uuid>,
    lot_code: Option<String>,
    quality_status: String,
    source_document_type: String,
    source_document_id: Uuid,
    line_no: i32,
    event_type: String,
    quantity_delta_e6: i64,
    base_unit_code: String,
    cost_delta_e6: i64,
    blocked_delta_e6: i64,
    correlation_id: Uuid,
    effective_at: OffsetDateTime,
}

impl LedgerRow {
    fn into_entry(self) -> Result<LedgerEntry, AppError> {
        let doc_type = match SourceDocumentType::from_code(&self.source_document_type) {
            Some(value) => value,
            None => return Err(invalid_data(&self.source_document_type)),
        };
        let kind = match MovementKind::from_code(&self.event_type) {
            Some(value) => value,
            None => return Err(invalid_data(&self.event_type)),
        };
        if self.in_transit != self.warehouse_id.is_none() {
            return Err(invalid_data("stock_ledger in_transit/warehouse_id"));
        }
        let key = BalanceKey {
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            warehouse_id: self.warehouse_id.unwrap_or_else(Uuid::nil),
            location_id: self.location_id,
            sku_id: self.sku_id,
            reel_id: self.reel_id,
            lot_code: self.lot_code,
            quality_status: self.quality_status,
        };
        Ok(LedgerEntry {
            id: self.id,
            key,
            source: SourceRef {
                doc_type,
                doc_id: self.source_document_id,
            },
            line_no: self.line_no,
            kind,
            quantity_delta: from_e6(self.quantity_delta_e6),
            base_unit_code: self.base_unit_code,
            cost_delta: money_from_e6(self.cost_delta_e6)?,
            blocked_delta: from_e6(self.blocked_delta_e6),
            correlation_id: self.correlation_id,
            effective_at: self.effective_at,
        })
    }
}

#[derive(sqlx::FromRow)]
struct BalanceRow {
    location_id: Option<Uuid>,
    in_transit: bool,
    on_hand_e6: i64,
    reserved_e6: i64,
    blocked_e6: i64,
    version: i64,
}

impl BalanceRow {
    fn into_balance(self, key: &BalanceKey) -> Result<InventoryBalance, AppError> {
        if self.location_id != key.location_id || self.in_transit != key.is_in_transit() {
            return Err(invalid_data("inventory_balances 库位或在途维度不一致"));
        }
        Ok(InventoryBalance {
            key: key.clone(),
            on_hand: from_e6(self.on_hand_e6),
            reserved: from_e6(self.reserved_e6),
            blocked: from_e6(self.blocked_e6),
            version: self.version,
        })
    }
}

#[derive(sqlx::FromRow)]
struct TransferOrderRow {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    document_no: String,
    from_warehouse_id: Uuid,
    to_warehouse_id: Uuid,
    status: String,
    note: Option<String>,
    version: i64,
    created_at: String,
    updated_at: String,
    shipped_at: Option<String>,
    received_at: Option<String>,
    closed_at: Option<String>,
    cancelled_at: Option<String>,
    difference_reason: Option<String>,
    difference_approved_by: Option<Uuid>,
}

impl TransferOrderRow {
    fn into_order(self) -> Result<TransferOrder, AppError> {
        let status = TransferOrderStatus::from_code(&self.status)
            .ok_or_else(|| invalid_data(self.status.as_str()))?;
        Ok(TransferOrder {
            id: self.id,
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            document_no: self.document_no,
            from_warehouse_id: self.from_warehouse_id,
            to_warehouse_id: self.to_warehouse_id,
            status,
            note: self.note,
            version: self.version,
            created_at: self.created_at,
            updated_at: self.updated_at,
            shipped_at: self.shipped_at,
            received_at: self.received_at,
            closed_at: self.closed_at,
            cancelled_at: self.cancelled_at,
            difference_reason: self.difference_reason,
            difference_approved_by: self.difference_approved_by,
        })
    }
}

#[derive(sqlx::FromRow)]
struct TransferOrderLineRow {
    id: Uuid,
    tenant_id: Uuid,
    transfer_order_id: Uuid,
    line_no: i32,
    sku_id: Uuid,
    sku_code_snapshot: String,
    base_unit_code: String,
    reel_id: Option<Uuid>,
    lot_code: Option<String>,
    quality_status: String,
    planned_qty_e6: i64,
    unit_cost_value_e6: i64,
    shipped_qty_e6: i64,
    received_qty_e6: i64,
    difference_qty_e6: i64,
    shipped_cost_value_e6: i64,
    received_cost_value_e6: i64,
    difference_cost_value_e6: i64,
    blocked_qty_e6: i64,
    version: i64,
}

impl TransferOrderLineRow {
    fn into_line(self) -> Result<TransferOrderLine, AppError> {
        let quality_status = QualityStatus::from_code(&self.quality_status)
            .ok_or_else(|| invalid_data(self.quality_status.as_str()))?;
        Ok(TransferOrderLine {
            id: self.id,
            tenant_id: self.tenant_id,
            transfer_order_id: self.transfer_order_id,
            line_no: self.line_no,
            sku_id: self.sku_id,
            sku_code_snapshot: self.sku_code_snapshot,
            base_unit_code: self.base_unit_code,
            reel_id: self.reel_id,
            lot_code: self.lot_code,
            quality_status,
            planned_qty: from_e6(self.planned_qty_e6),
            unit_cost_value: money_from_e6(self.unit_cost_value_e6)?,
            shipped_qty: from_e6(self.shipped_qty_e6),
            received_qty: from_e6(self.received_qty_e6),
            difference_qty: from_e6(self.difference_qty_e6),
            shipped_cost_value: money_from_e6(self.shipped_cost_value_e6)?,
            received_cost_value: money_from_e6(self.received_cost_value_e6)?,
            difference_cost_value: money_from_e6(self.difference_cost_value_e6)?,
            blocked_qty: from_e6(self.blocked_qty_e6),
            version: self.version,
        })
    }
}

#[derive(sqlx::FromRow)]
struct FulfillmentPlanRow {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    sales_order_id: Uuid,
    customer_id: Uuid,
    warehouse_id: Uuid,
    document_no: String,
    status: String,
    allocation_rule: String,
    algorithm_version: String,
    created_by: Uuid,
    created_at: String,
    updated_at: String,
    allocated_at: Option<String>,
    completed_at: Option<String>,
    cancelled_at: Option<String>,
    cancellation_reason: Option<String>,
    version: i64,
}

impl FulfillmentPlanRow {
    fn into_plan(self) -> Result<FulfillmentPlan, AppError> {
        Ok(FulfillmentPlan {
            id: self.id,
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            sales_order_id: self.sales_order_id,
            customer_id: self.customer_id,
            warehouse_id: self.warehouse_id,
            document_no: self.document_no,
            status: FulfillmentPlanStatus::from_code(&self.status)
                .ok_or_else(|| invalid_data(&self.status))?,
            allocation_rule: self.allocation_rule,
            algorithm_version: self.algorithm_version,
            created_by: self.created_by,
            created_at: self.created_at,
            updated_at: self.updated_at,
            allocated_at: self.allocated_at,
            completed_at: self.completed_at,
            cancelled_at: self.cancelled_at,
            cancellation_reason: self.cancellation_reason,
            version: self.version,
        })
    }
}

#[derive(sqlx::FromRow)]
struct FulfillmentPlanLineRow {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    plan_id: Uuid,
    line_no: i32,
    sales_order_line_id: Uuid,
    reservation_id: Uuid,
    sku_id: Uuid,
    warehouse_id: Uuid,
    reel_id: Option<Uuid>,
    lot_code: Option<String>,
    location_code: Option<String>,
    sku_code_snapshot: String,
    unit_code: String,
    planned_qty_e6: i64,
    tolerance_e6: i64,
    version: i64,
}

impl FulfillmentPlanLineRow {
    fn into_line(self) -> Result<FulfillmentPlanLine, AppError> {
        Ok(FulfillmentPlanLine {
            id: self.id,
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            plan_id: self.plan_id,
            line_no: self.line_no,
            sales_order_line_id: self.sales_order_line_id,
            reservation_id: self.reservation_id,
            sku_id: self.sku_id,
            warehouse_id: self.warehouse_id,
            reel_id: self.reel_id,
            lot_code: self.lot_code,
            location_code: self.location_code,
            sku_code_snapshot: self.sku_code_snapshot,
            unit_code: self.unit_code,
            planned_qty: from_e6(self.planned_qty_e6),
            tolerance: from_e6(self.tolerance_e6),
            version: self.version,
        })
    }
}

#[derive(sqlx::FromRow)]
struct PickingTaskRow {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    plan_id: Uuid,
    plan_line_id: Uuid,
    status: String,
    assigned_to: Uuid,
    picked_by: Option<Uuid>,
    actual_qty_e6: Option<i64>,
    carrier: Option<String>,
    tracking_no: Option<String>,
    /// 仅用于把当前复核快照挂回领域对象，不是 PickingTask 的字段。
    review_snapshot_id: Option<Uuid>,
    reviewed_by: Option<Uuid>,
    reviewed_at: Option<String>,
    review_rejection_reason: Option<String>,
    created_at: String,
    started_at: Option<String>,
    picked_at: Option<String>,
    posted_at: Option<String>,
    version: i64,
}

impl PickingTaskRow {
    fn into_task(self) -> Result<PickingTask, AppError> {
        Ok(PickingTask {
            id: self.id,
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            plan_id: self.plan_id,
            plan_line_id: self.plan_line_id,
            status: PickingTaskStatus::from_code(&self.status)
                .ok_or_else(|| invalid_data(&self.status))?,
            assigned_to: self.assigned_to,
            picked_by: self.picked_by,
            actual_qty: self.actual_qty_e6.map(from_e6),
            carrier: self.carrier,
            tracking_no: self.tracking_no,
            review_snapshot: None,
            reviewed_by: self.reviewed_by,
            reviewed_at: self.reviewed_at,
            review_rejection_reason: self.review_rejection_reason,
            created_at: self.created_at,
            started_at: self.started_at,
            picked_at: self.picked_at,
            posted_at: self.posted_at,
            version: self.version,
        })
    }
}

#[derive(sqlx::FromRow)]
struct ReviewSnapshotRow {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    plan_id: Uuid,
    plan_line_id: Uuid,
    task_id: Uuid,
    revision: i64,
    status: String,
    plan_version: i64,
    plan_line_version: i64,
    task_version: i64,
    actual_qty_e6: i64,
    sales_order_id: Uuid,
    sales_order_line_id: Uuid,
    customer_id: Uuid,
    document_no: String,
    warehouse_id: Uuid,
    sku_id: Uuid,
    reel_id: Option<Uuid>,
    lot_code: Option<String>,
    location_code: Option<String>,
    planned_qty_e6: i64,
    tolerance_e6: i64,
    picked_by: Option<Uuid>,
    carrier: Option<String>,
    tracking_no: Option<String>,
    captured_at: String,
    reviewed_by: Option<Uuid>,
    reviewed_at: Option<String>,
    invalidated_at: Option<String>,
    invalidation_reason: Option<String>,
}

impl ReviewSnapshotRow {
    fn into_snapshot(self) -> Result<ReviewSnapshot, AppError> {
        Ok(ReviewSnapshot {
            id: self.id,
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            plan_id: self.plan_id,
            plan_line_id: self.plan_line_id,
            task_id: self.task_id,
            revision: self.revision,
            status: ReviewSnapshotStatus::from_code(&self.status)
                .ok_or_else(|| invalid_data(&self.status))?,
            plan_version: self.plan_version,
            plan_line_version: self.plan_line_version,
            task_version: self.task_version,
            actual_qty: from_e6(self.actual_qty_e6),
            sales_order_id: self.sales_order_id,
            sales_order_line_id: self.sales_order_line_id,
            customer_id: self.customer_id,
            document_no: self.document_no,
            warehouse_id: self.warehouse_id,
            sku_id: self.sku_id,
            reel_id: self.reel_id,
            lot_code: self.lot_code,
            location_code: self.location_code,
            planned_qty: from_e6(self.planned_qty_e6),
            tolerance: from_e6(self.tolerance_e6),
            picked_by: self.picked_by,
            carrier: self.carrier,
            tracking_no: self.tracking_no,
            captured_at: self.captured_at,
            reviewed_by: self.reviewed_by,
            reviewed_at: self.reviewed_at,
            invalidated_at: self.invalidated_at,
            invalidation_reason: self.invalidation_reason,
        })
    }
}

#[derive(sqlx::FromRow)]
struct PickScanEventRow {
    id: Uuid,
    tenant_id: Uuid,
    task_id: Uuid,
    scan_key: String,
    content_json: String,
    scanned_by: Uuid,
    scanned_at: String,
    result: String,
    mismatch: Option<String>,
}

impl PickScanEventRow {
    fn into_event(self) -> Result<PickScanEvent, AppError> {
        let content: PickScanContent =
            serde_json::from_str(&self.content_json).map_err(invalid_data)?;
        let result = match (self.result.as_str(), self.mismatch.as_deref()) {
            ("matched", None) => ScanResult::Matched,
            ("mismatch", Some(code)) => ScanResult::Mismatch(
                scan_mismatch_from_code(code).ok_or_else(|| invalid_data(code))?,
            ),
            _ => return Err(invalid_data("扫码结果列不合法")),
        };
        Ok(PickScanEvent {
            id: self.id,
            tenant_id: self.tenant_id,
            task_id: self.task_id,
            scan_key: self.scan_key,
            content,
            scanned_by: self.scanned_by,
            scanned_at: self.scanned_at,
            result,
        })
    }
}

#[derive(sqlx::FromRow)]
struct FulfillmentDeliveryLineRow {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    plan_id: Uuid,
    plan_line_id: Uuid,
    task_id: Uuid,
    sales_order_id: Uuid,
    sales_order_line_id: Uuid,
    line_no: i32,
    sku_id: Uuid,
    warehouse_id: Uuid,
    reel_id: Option<Uuid>,
    lot_code: Option<String>,
    unit_code: String,
    delivered_qty_e6: i64,
    posted_at: String,
    sales_delivery_id: Uuid,
    sales_delivery_line_id: Uuid,
    version: i64,
}

impl FulfillmentDeliveryLineRow {
    fn into_line(self) -> Result<FulfillmentDeliveryLine, AppError> {
        Ok(FulfillmentDeliveryLine {
            id: self.id,
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            plan_id: self.plan_id,
            plan_line_id: self.plan_line_id,
            task_id: self.task_id,
            sales_order_id: self.sales_order_id,
            sales_order_line_id: self.sales_order_line_id,
            line_no: self.line_no,
            sku_id: self.sku_id,
            warehouse_id: self.warehouse_id,
            reel_id: self.reel_id,
            lot_code: self.lot_code,
            unit_code: self.unit_code,
            delivered_qty: from_e6(self.delivered_qty_e6),
            posted_at: self.posted_at,
            sales_delivery_id: self.sales_delivery_id,
            sales_delivery_line_id: self.sales_delivery_line_id,
            version: self.version,
        })
    }
}

#[derive(sqlx::FromRow)]
struct IdempotencyRow {
    request_hash: String,
    response_json: Option<String>,
}

// ---------- 常用 SQL ----------

const SELECT_REEL: &str = "SELECT id, tenant_id, sku_id, warehouse_id, location_id, reel_code, lot_code, parent_reel_id, \
    original_length_e6, remaining_length_e6, reserved_length_e6, remaining_cost_value_e6, \
    quality_status, reel_status, version FROM cable_reels";

const SELECT_WAREHOUSE_ZONE: &str = "SELECT id, tenant_id, organization_id, warehouse_id, \
    code, name, zone_type, is_active, created_at, updated_at, version FROM warehouse_zones";
const SELECT_WAREHOUSE_RACK: &str =
    "SELECT id, tenant_id, organization_id, warehouse_id, zone_id, \
    code, name, is_active FROM warehouse_racks";
const SELECT_WAREHOUSE_LOCATION: &str = "SELECT id, tenant_id, organization_id, warehouse_id, \
    rack_id, zone_id, parent_id, code, name, location_type, picking_sequence, is_active FROM warehouse_locations";
const SELECT_REEL_LOCATION_MOVE: &str = "SELECT id, tenant_id, organization_id, warehouse_id, \
    document_no, reel_id, from_location_id, to_location_id, reason, created_by, created_at, updated_at, \
    status, posted_by, posted_at, version FROM reel_location_moves";

const SELECT_SKU: &str = "SELECT id, tenant_id, code, name, base_unit_code, reel_tracked, specification, status, min_stock_e6, safety_stock_e6, version FROM product_skus";

const SELECT_STOCK_RESERVATION: &str = "SELECT id, tenant_id, organization_id, \
    source_document_id, source_line_id, sku_id, warehouse_id, reel_id, reserved_qty_e6, \
    fulfilled_qty_e6, released_qty_e6, status, version, allocation_rule, algorithm_version, \
    expires_at, created_at, released_at FROM stock_reservations";

const SELECT_BALANCE: &str =
    "SELECT location_id, in_transit, on_hand_e6, reserved_e6, blocked_e6, version \
    FROM inventory_balances WHERE tenant_id = ? AND dimension_key = ? AND in_transit = ?";

const SELECT_TRANSFER_ORDER: &str = "SELECT id, tenant_id, organization_id, document_no, from_warehouse_id, to_warehouse_id, status, note, version, created_at, updated_at, shipped_at, received_at, closed_at, cancelled_at, difference_reason, difference_approved_by FROM transfer_orders";
const SELECT_TRANSFER_LINE: &str = "SELECT id, tenant_id, transfer_order_id, line_no, sku_id, sku_code_snapshot, base_unit_code, reel_id, lot_code, quality_status, planned_qty_e6, unit_cost_value_e6, shipped_qty_e6, received_qty_e6, difference_qty_e6, shipped_cost_value_e6, received_cost_value_e6, difference_cost_value_e6, blocked_qty_e6, version FROM transfer_order_lines";

const SELECT_FULFILLMENT_PLAN: &str = "SELECT id, tenant_id, organization_id, sales_order_id, customer_id, warehouse_id, document_no, status, allocation_rule, algorithm_version, created_by, created_at, updated_at, allocated_at, completed_at, cancelled_at, cancellation_reason, version FROM fulfillment_plans";
const SELECT_FULFILLMENT_PLAN_LINE: &str = "SELECT id, tenant_id, organization_id, plan_id, line_no, sales_order_line_id, reservation_id, sku_id, warehouse_id, reel_id, lot_code, location_code, sku_code_snapshot, unit_code, planned_qty_e6, tolerance_e6, version FROM fulfillment_plan_lines";
const SELECT_PICKING_TASK: &str = "SELECT id, tenant_id, organization_id, plan_id, plan_line_id, status, assigned_to, picked_by, actual_qty_e6, carrier, tracking_no, review_snapshot_id, reviewed_by, reviewed_at, review_rejection_reason, created_at, started_at, picked_at, posted_at, version FROM picking_tasks";
const SELECT_REVIEW_SNAPSHOT: &str = "SELECT id, tenant_id, organization_id, plan_id, plan_line_id, task_id, revision, status, plan_version, plan_line_version, task_version, actual_qty_e6, sales_order_id, sales_order_line_id, customer_id, document_no, warehouse_id, sku_id, reel_id, lot_code, location_code, planned_qty_e6, tolerance_e6, picked_by, carrier, tracking_no, captured_at, reviewed_by, reviewed_at, invalidated_at, invalidation_reason FROM fulfillment_review_snapshots";
const SELECT_PICK_SCAN_EVENT: &str = "SELECT id, tenant_id, task_id, scan_key, content_json, scanned_by, scanned_at, result, mismatch FROM pick_scan_events";
const SELECT_FULFILLMENT_DELIVERY_LINE: &str = "SELECT id, tenant_id, organization_id, plan_id, plan_line_id, task_id, sales_order_id, sales_order_line_id, line_no, sku_id, warehouse_id, reel_id, lot_code, unit_code, delivered_qty_e6, posted_at, sales_delivery_id, sales_delivery_line_id, version FROM fulfillment_delivery_lines";

const SELECT_MANAGED_USERS: &str = "SELECT u.id, u.login_name, u.display_name, u.status, \
    COALESCE((SELECT json_group_array(role_code) FROM (SELECT DISTINCT r.role_code AS role_code \
        FROM user_roles ur JOIN roles r ON r.id = ur.role_id AND r.deleted_at IS NULL \
        WHERE ur.tenant_id = tu.tenant_id AND ur.user_id = u.id ORDER BY r.role_code)), '[]') AS role_codes, \
    COALESCE((SELECT json_group_array(permission) FROM (SELECT DISTINCT rp.permission AS permission \
        FROM user_roles ur JOIN roles r ON r.id = ur.role_id AND r.deleted_at IS NULL \
        JOIN role_permissions rp ON rp.role_id = r.id \
        WHERE ur.tenant_id = tu.tenant_id AND ur.user_id = u.id ORDER BY rp.permission)), '[]') AS permissions, \
    (SELECT COUNT(*) FROM audit_events a WHERE a.tenant_id = tu.tenant_id AND a.target_type = 'user' \
        AND a.target_id = u.id AND a.action IN ('user.created','user.status_changed','user.roles_changed','authorization.updated')) AS version, \
    tu.authz_version \
    FROM user_accounts u JOIN tenant_users tu ON tu.user_id = u.id WHERE tu.tenant_id = ?";

// ---------- 履约聚合读取 ----------

fn scan_mismatch_as_code(mismatch: ScanMismatch) -> &'static str {
    match mismatch {
        ScanMismatch::WrongSku => "wrong_sku",
        ScanMismatch::WrongWarehouse => "wrong_warehouse",
        ScanMismatch::WrongReel => "wrong_reel",
        ScanMismatch::WrongLocation => "wrong_location",
        ScanMismatch::QuantityMismatch => "quantity_mismatch",
    }
}

fn scan_mismatch_from_code(code: &str) -> Option<ScanMismatch> {
    match code {
        "wrong_sku" => Some(ScanMismatch::WrongSku),
        "wrong_warehouse" => Some(ScanMismatch::WrongWarehouse),
        "wrong_reel" => Some(ScanMismatch::WrongReel),
        "wrong_location" => Some(ScanMismatch::WrongLocation),
        "quantity_mismatch" => Some(ScanMismatch::QuantityMismatch),
        _ => None,
    }
}

/// 在同一个连接上一次加载完整的履约聚合。
/// 任务通过 `review_snapshot_id` 指向当前快照，同时 `review_snapshots` 保留全部历史。
async fn load_fulfillment_plan_state(
    conn: &mut sqlx::SqliteConnection,
    tenant_id: Uuid,
    organization_id: Uuid,
    plan_id: Uuid,
) -> Result<Option<FulfillmentPlanState>, AppError> {
    let row: Option<FulfillmentPlanRow> = sqlx::query_as(&format!(
        "{SELECT_FULFILLMENT_PLAN} WHERE tenant_id = ? AND organization_id = ? AND id = ?"
    ))
    .bind(tenant_id)
    .bind(organization_id)
    .bind(plan_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_err)?;
    let Some(row) = row else { return Ok(None) };
    let plan = row.into_plan()?;

    let line_rows: Vec<FulfillmentPlanLineRow> = sqlx::query_as(&format!(
        "{SELECT_FULFILLMENT_PLAN_LINE} WHERE tenant_id = ? AND organization_id = ? AND plan_id = ? ORDER BY line_no, id"
    ))
    .bind(tenant_id)
    .bind(organization_id)
    .bind(plan.id)
    .fetch_all(&mut *conn)
    .await
    .map_err(db_err)?;
    let lines = line_rows
        .into_iter()
        .map(FulfillmentPlanLineRow::into_line)
        .collect::<Result<Vec<_>, _>>()?;

    let snapshot_rows: Vec<ReviewSnapshotRow> = sqlx::query_as(&format!(
        "{SELECT_REVIEW_SNAPSHOT} WHERE tenant_id = ? AND organization_id = ? AND plan_id = ? ORDER BY task_id, revision, id"
    ))
    .bind(tenant_id)
    .bind(organization_id)
    .bind(plan.id)
    .fetch_all(&mut *conn)
    .await
    .map_err(db_err)?;
    let review_snapshots = snapshot_rows
        .into_iter()
        .map(ReviewSnapshotRow::into_snapshot)
        .collect::<Result<Vec<_>, _>>()?;

    let task_rows: Vec<PickingTaskRow> = sqlx::query_as(&format!(
        "{SELECT_PICKING_TASK} WHERE tenant_id = ? AND organization_id = ? AND plan_id = ? ORDER BY created_at, id"
    ))
    .bind(tenant_id)
    .bind(organization_id)
    .bind(plan.id)
    .fetch_all(&mut *conn)
    .await
    .map_err(db_err)?;
    let mut tasks = Vec::with_capacity(task_rows.len());
    for row in task_rows {
        let snapshot_id = row.review_snapshot_id;
        let mut task = row.into_task()?;
        if let Some(snapshot_id) = snapshot_id {
            let snapshot = review_snapshots
                .iter()
                .find(|snapshot| snapshot.id == snapshot_id)
                .ok_or_else(|| {
                    invalid_data(format!(
                        "拣货任务 {} 引用了不存在的复核快照 {}",
                        task.id, snapshot_id
                    ))
                })?;
            task.review_snapshot = Some(snapshot.clone());
        }
        tasks.push(task);
    }

    let delivery_rows: Vec<FulfillmentDeliveryLineRow> = sqlx::query_as(&format!(
        "{SELECT_FULFILLMENT_DELIVERY_LINE} WHERE tenant_id = ? AND organization_id = ? AND plan_id = ? ORDER BY line_no, id"
    ))
    .bind(tenant_id)
    .bind(organization_id)
    .bind(plan.id)
    .fetch_all(&mut *conn)
    .await
    .map_err(db_err)?;
    let delivery_lines = delivery_rows
        .into_iter()
        .map(FulfillmentDeliveryLineRow::into_line)
        .collect::<Result<Vec<_>, _>>()?;

    Ok(Some(FulfillmentPlanState {
        plan,
        lines,
        tasks,
        review_snapshots,
        delivery_lines,
    }))
}

async fn load_pick_scan_events(
    conn: &mut sqlx::SqliteConnection,
    tenant_id: Uuid,
    task_id: Uuid,
) -> Result<Vec<PickScanEvent>, AppError> {
    let rows: Vec<PickScanEventRow> = sqlx::query_as(&format!(
        "{SELECT_PICK_SCAN_EVENT} WHERE tenant_id = ? AND task_id = ? ORDER BY scanned_at, id"
    ))
    .bind(tenant_id)
    .bind(task_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(db_err)?;
    rows.into_iter().map(PickScanEventRow::into_event).collect()
}

async fn find_picking_task_location_on(
    conn: &mut sqlx::SqliteConnection,
    tenant_id: Uuid,
    organization_id: Uuid,
    task_id: Uuid,
) -> Result<Option<(Uuid, Uuid)>, AppError> {
    let row: Option<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT plan_id, plan_line_id FROM picking_tasks WHERE tenant_id = ? AND organization_id = ? AND id = ?",
    )
    .bind(tenant_id)
    .bind(organization_id)
    .bind(task_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_err)?;
    Ok(row)
}

// ---------- 连接数据库 ----------

#[derive(Clone)]
pub struct SqliteDatabase {
    pub(crate) pool: SqlitePool,
}

impl SqliteDatabase {
    pub fn knowledge_store(&self) -> crate::SqliteKnowledgeStore {
        crate::SqliteKnowledgeStore::new(self.pool.clone())
    }

    pub fn ai_usage_store(&self) -> crate::SqliteAiUsageStore {
        crate::SqliteAiUsageStore::new(self.pool.clone())
    }

    /// 打开数据库文件（不存在就创建），并执行建表迁移。
    pub async fn open(path: &Path) -> Result<SqliteDatabase, AppError> {
        if let Some(dir) = path.parent() {
            if let Err(e) = std::fs::create_dir_all(dir) {
                return Err(AppError::Storage(e.to_string()));
            }
        }
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Full)
            .busy_timeout(Duration::from_secs(5))
            .foreign_keys(true);
        SqliteDatabase::connect(options, 4).await
    }

    /// 内存数据库，测试用。内存库每个连接都是独立的库，所以只能开 1 个连接。
    pub async fn open_in_memory() -> Result<SqliteDatabase, AppError> {
        let options = SqliteConnectOptions::new()
            .in_memory(true)
            .foreign_keys(true);
        SqliteDatabase::connect(options, 1).await
    }

    async fn connect(
        options: SqliteConnectOptions,
        max_connections: u32,
    ) -> Result<SqliteDatabase, AppError> {
        let pool = SqlitePoolOptions::new()
            .max_connections(max_connections)
            .connect_with(options)
            .await
            .map_err(db_err)?;

        // 0008 需要重建被引用的表。SQLite 的 DROP TABLE 会留下延迟外键违规计数，
        // 即使随后恢复同名父表也无法在提交时自动清零。因此在迁移事务开始前，
        // 仅在专用连接上关闭外键；迁移后检查完整性，再恢复外键。
        // 池中的其他连接及之后获得的业务连接仍然启用外键。
        let mut migration_connection = pool.acquire().await.map_err(db_err)?;
        sqlx::query("PRAGMA foreign_keys = OFF")
            .execute(&mut *migration_connection)
            .await
            .map_err(db_err)?;
        if let Err(e) = sqlx::migrate!("migrations/sqlite")
            .run(&mut *migration_connection)
            .await
        {
            return Err(AppError::Storage(e.to_string()));
        }
        let violations: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pragma_foreign_key_check")
            .fetch_one(&mut *migration_connection)
            .await
            .map_err(db_err)?;
        if violations != 0 {
            return Err(AppError::Storage(format!(
                "迁移后外键完整性检查失败：{violations} 条异常"
            )));
        }
        sqlx::query("PRAGMA foreign_keys = ON")
            .execute(&mut *migration_connection)
            .await
            .map_err(db_err)?;
        drop(migration_connection);
        Ok(SqliteDatabase { pool })
    }

    pub async fn close(self) {
        self.pool.close().await;
    }

    /// 一致性备份。`VACUUM INTO` 会生成一个完整的快照文件；不能直接复制正在使用的数据库文件。
    pub async fn backup_to(&self, target: &Path) -> Result<(), AppError> {
        if target.exists() {
            return Err(AppError::Conflict(format!(
                "备份文件已存在：{}",
                target.display()
            )));
        }
        let target_text = target.to_string_lossy().to_string();
        sqlx::query("VACUUM INTO ?")
            .bind(target_text)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(())
    }

    /// 校验备份并恢复到新路径。目标已存在时拒绝覆盖，源文件始终保持只读。
    pub async fn restore_from(source: &Path, target: &Path) -> Result<(), AppError> {
        if target.exists() {
            return Err(AppError::Conflict(format!(
                "恢复目标已存在：{}",
                target.display()
            )));
        }
        if !source.is_file() {
            return Err(AppError::NotFound(format!(
                "备份文件不存在：{}",
                source.display()
            )));
        }
        let parent = target.parent().ok_or_else(|| {
            AppError::Validation(format!("恢复目标没有父目录：{}", target.display()))
        })?;
        let file_name = target
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| {
                AppError::Validation(format!("恢复目标文件名无效：{}", target.display()))
            })?;
        let temporary = parent.join(format!(".{file_name}.{}.restoring", Uuid::new_v4()));
        let source_pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(source)
                    .create_if_missing(false)
                    .read_only(true)
                    .foreign_keys(true),
            )
            .await
            .map_err(db_err)?;
        let result = async {
            Self::validate_snapshot(&source_pool).await?;
            let temporary_text = temporary.to_string_lossy().to_string();
            sqlx::query("VACUUM INTO ?")
                .bind(temporary_text)
                .execute(&source_pool)
                .await
                .map_err(db_err)?;
            let restored_pool = SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(
                    SqliteConnectOptions::new()
                        .filename(&temporary)
                        .create_if_missing(false)
                        .read_only(true)
                        .foreign_keys(true),
                )
                .await
                .map_err(db_err)?;
            let validation = Self::validate_snapshot(&restored_pool).await;
            restored_pool.close().await;
            validation?;
            std::fs::rename(&temporary, target)
                .map_err(|e| AppError::Storage(format!("保存恢复文件失败：{e}")))?;
            Ok(())
        }
        .await;
        if result.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        result
    }

    async fn validate_snapshot(pool: &SqlitePool) -> Result<(), AppError> {
        let integrity: String = sqlx::query_scalar("PRAGMA integrity_check")
            .fetch_one(pool)
            .await
            .map_err(db_err)?;
        if integrity != "ok" {
            return Err(AppError::Validation(format!(
                "备份完整性检查失败：{integrity}"
            )));
        }
        let violations: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pragma_foreign_key_check")
            .fetch_one(pool)
            .await
            .map_err(db_err)?;
        if violations != 0 {
            return Err(AppError::Validation(format!(
                "备份有 {violations} 条外键异常"
            )));
        }
        let required_tables = [
            "tenants",
            "organizations",
            "warehouses",
            "product_skus",
            "cable_reels",
            "reel_events",
            "stock_ledger",
            "inventory_balances",
            "sales_orders",
            "purchase_orders",
            "finance_documents",
        ];
        for table in required_tables {
            let exists: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?",
            )
            .bind(table)
            .fetch_one(pool)
            .await
            .map_err(db_err)?;
            if exists == 0 {
                return Err(AppError::Validation(format!(
                    "备份缺少 {table} 表，不是有效的 CablePilot 账套"
                )));
            }
        }
        let companies: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tenants")
            .fetch_one(pool)
            .await
            .map_err(db_err)?;
        let warehouses: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM warehouses")
            .fetch_one(pool)
            .await
            .map_err(db_err)?;
        if companies == 0 || warehouses == 0 {
            return Err(AppError::Validation("备份没有可打开的企业或仓库".into()));
        }
        Ok(())
    }
}

// ---------- 只读查询 ----------

#[async_trait]
impl Database for SqliteDatabase {
    fn knowledge_store(
        &self,
    ) -> Option<std::sync::Arc<dyn cablepilot_core::services::knowledge::KnowledgeStore>> {
        Some(std::sync::Arc::new(self.knowledge_store()))
    }

    fn ai_usage_store(
        &self,
    ) -> Option<std::sync::Arc<dyn cablepilot_core::ai_control::AiUsageStore>> {
        Some(std::sync::Arc::new(self.ai_usage_store()))
    }

    async fn begin(&self) -> Result<Box<dyn Transaction>, AppError> {
        // BEGIN IMMEDIATE：事务一开始就拿到写锁，避免两个事务“先读后写”时互相卡住。
        let tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(db_err)?;
        Ok(Box::new(SqliteTransaction { tx }))
    }

    async fn get_import_job(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        import_job_id: DocumentId,
    ) -> Result<Option<ImportJob>, AppError> {
        SqliteDatabase::get_import_job(self, tenant_id, organization_id, import_job_id).await
    }

    async fn list_import_jobs(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        status: Option<ImportStatus>,
        target_type: Option<ImportTarget>,
        limit: i64,
    ) -> Result<Vec<ImportJob>, AppError> {
        SqliteDatabase::list_import_jobs(
            self,
            tenant_id,
            organization_id,
            status,
            target_type,
            limit,
        )
        .await
    }

    async fn list_import_rows(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        import_job_id: DocumentId,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<ImportRow>, AppError> {
        SqliteDatabase::list_import_rows(
            self,
            tenant_id,
            organization_id,
            import_job_id,
            limit,
            offset,
        )
        .await
    }

    async fn get_opening_stock_batch(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        batch_id: DocumentId,
    ) -> Result<Option<OpeningStockBatch>, AppError> {
        SqliteDatabase::get_opening_stock_batch(self, tenant_id, organization_id, batch_id).await
    }

    async fn find_opening_stock_batch_by_idempotency(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        idempotency_key: &str,
    ) -> Result<Option<OpeningStockBatch>, AppError> {
        SqliteDatabase::find_opening_stock_batch_by_idempotency(
            self,
            tenant_id,
            organization_id,
            idempotency_key,
        )
        .await
    }

    async fn list_opening_stock_batches(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        limit: i64,
    ) -> Result<Vec<OpeningStockBatch>, AppError> {
        SqliteDatabase::list_opening_stock_batches(self, tenant_id, organization_id, limit).await
    }

    async fn list_opening_stock_lines(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        batch_id: DocumentId,
    ) -> Result<Vec<OpeningStockLine>, AppError> {
        SqliteDatabase::list_opening_stock_lines(self, tenant_id, organization_id, batch_id).await
    }

    async fn list_reel_codes(&self, tenant_id: TenantId) -> Result<Vec<String>, AppError> {
        SqliteDatabase::list_reel_codes(self, tenant_id).await
    }

    async fn find_idempotency_record(
        &self,
        tenant_id: Uuid,
        key: &str,
    ) -> Result<Option<(String, Option<String>)>, AppError> {
        let row: Option<IdempotencyRow> =
            sqlx::query_as("SELECT request_hash, response_json FROM idempotency_keys WHERE tenant_id = ? AND key = ?")
                .bind(tenant_id)
                .bind(key)
                .fetch_optional(&self.pool)
                .await
                .map_err(db_err)?;
        Ok(row.map(|row| (row.request_hash, row.response_json)))
    }

    async fn find_company(&self) -> Result<Option<Company>, AppError> {
        let sql = "SELECT t.id AS tenant_id, o.id AS organization_id, t.name \
                   FROM tenants t JOIN organizations o ON o.tenant_id = t.id ORDER BY t.created_at LIMIT 1";
        let row: Option<CompanyRow> = sqlx::query_as(sql)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)?;
        match row {
            Some(row) => Ok(Some(Company {
                tenant_id: row.tenant_id,
                organization_id: row.organization_id,
                name: row.name,
            })),
            None => Ok(None),
        }
    }

    async fn list_warehouses(&self, tenant_id: Uuid) -> Result<Vec<Warehouse>, AppError> {
        let sql = "SELECT id, tenant_id, organization_id, code, name FROM warehouses WHERE tenant_id = ? ORDER BY code";
        let rows: Vec<WarehouseRow> = sqlx::query_as(sql)
            .bind(tenant_id)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;
        let mut warehouses = Vec::new();
        for row in rows {
            warehouses.push(Warehouse {
                id: row.id,
                tenant_id: row.tenant_id,
                organization_id: row.organization_id,
                code: row.code,
                name: row.name,
            });
        }
        Ok(warehouses)
    }

    async fn list_skus(&self, tenant_id: Uuid) -> Result<Vec<Sku>, AppError> {
        let sql = format!("{SELECT_SKU} WHERE tenant_id = ? ORDER BY code");
        let rows: Vec<SkuRow> = sqlx::query_as(&sql)
            .bind(tenant_id)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;
        let mut skus = Vec::new();
        for row in rows {
            skus.push(row.into_sku()?);
        }
        Ok(skus)
    }

    async fn list_sku_barcodes(
        &self,
        tenant_id: Uuid,
        sku_id: Uuid,
    ) -> Result<Vec<String>, AppError> {
        let rows: Vec<(String,)> =
            sqlx::query_as("SELECT barcode FROM product_barcodes WHERE tenant_id = ? AND sku_id = ? ORDER BY barcode")
                .bind(tenant_id)
                .bind(sku_id)
                .fetch_all(&self.pool)
                .await
                .map_err(db_err)?;
        Ok(rows.into_iter().map(|row| row.0).collect())
    }

    async fn get_sku(&self, tenant_id: Uuid, sku_id: Uuid) -> Result<Option<Sku>, AppError> {
        let sql = format!("{SELECT_SKU} WHERE tenant_id = ? AND id = ?");
        let row: Option<SkuRow> = sqlx::query_as(&sql)
            .bind(tenant_id)
            .bind(sku_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)?;
        row.map(SkuRow::into_sku).transpose()
    }

    async fn list_stock_policies(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
    ) -> Result<Vec<StockPolicy>, AppError> {
        self.list_stock_policies_impl(tenant_id, organization_id)
            .await
    }

    async fn list_stock_alerts(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        status: Option<StockAlertStatus>,
    ) -> Result<Vec<StockAlert>, AppError> {
        self.list_stock_alerts_impl(tenant_id, organization_id, status)
            .await
    }

    async fn list_purchase_suggestions(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
    ) -> Result<Vec<PurchaseSuggestion>, AppError> {
        self.list_purchase_suggestions_impl(tenant_id, organization_id)
            .await
    }

    async fn get_purchase_request_draft(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        draft_id: DocumentId,
    ) -> Result<Option<PurchaseRequestDraft>, AppError> {
        self.get_purchase_request_draft_impl(tenant_id, organization_id, draft_id)
            .await
    }

    async fn get_attachment(
        &self,
        tenant_id: Uuid,
        organization_id: OrganizationId,
        attachment_id: Uuid,
    ) -> Result<Option<Attachment>, AppError> {
        let row: Option<AttachmentRow> = sqlx::query_as(
            "SELECT * FROM attachments WHERE tenant_id = ? AND organization_id = ? AND id = ?",
        )
        .bind(tenant_id)
        .bind(organization_id)
        .bind(attachment_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        row.map(AttachmentRow::into_attachment).transpose()
    }

    async fn list_attachments(
        &self,
        tenant_id: Uuid,
        organization_id: OrganizationId,
        source_type: AttachmentSourceType,
        source_id: Uuid,
    ) -> Result<Vec<Attachment>, AppError> {
        let rows: Vec<AttachmentRow> = sqlx::query_as(
            "SELECT * FROM attachments WHERE tenant_id = ? AND organization_id = ? \
             AND source_type = ? AND source_id = ? ORDER BY created_at, id",
        )
        .bind(tenant_id)
        .bind(organization_id)
        .bind(source_type.as_code())
        .bind(source_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        rows.into_iter()
            .map(AttachmentRow::into_attachment)
            .collect()
    }

    async fn list_sku_audit_events(
        &self,
        tenant_id: Uuid,
        sku_id: Uuid,
    ) -> Result<Vec<AuditEvent>, AppError> {
        let rows: Vec<(Uuid, Uuid, Option<Uuid>, String, String, Uuid, String, OffsetDateTime)> =
            sqlx::query_as(
                "SELECT id, tenant_id, actor_user_id, action, target_type, target_id, detail_json, occurred_at \
                 FROM audit_events WHERE tenant_id = ? AND target_type = 'product_sku' AND target_id = ? \
                 ORDER BY occurred_at, id",
            )
            .bind(tenant_id)
            .bind(sku_id)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;
        rows.into_iter()
            .map(
                |(
                    id,
                    tenant_id,
                    actor_user_id,
                    action,
                    target_type,
                    target_id,
                    detail,
                    occurred_at,
                )| {
                    Ok(AuditEvent {
                        id,
                        tenant_id,
                        actor_user_id,
                        action,
                        target_type,
                        target_id,
                        detail: serde_json::from_str(&detail).map_err(invalid_data)?,
                        occurred_at,
                    })
                },
            )
            .collect()
    }

    async fn list_sku_outbox_events(&self, tenant_id: Uuid) -> Result<Vec<OutboxEvent>, AppError> {
        let rows: Vec<(Uuid, Uuid, String, String, OffsetDateTime)> = sqlx::query_as(
            "SELECT id, tenant_id, event_type, payload_json, created_at \
             FROM outbox_events WHERE tenant_id = ? AND event_type IN ('sku.updated', 'sku.status_changed') \
             ORDER BY created_at, id",
        )
        .bind(tenant_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        rows.into_iter()
            .map(|(id, tenant_id, event_type, payload, created_at)| {
                Ok(OutboxEvent {
                    id,
                    tenant_id,
                    event_type,
                    payload: serde_json::from_str(&payload).map_err(invalid_data)?,
                    created_at,
                })
            })
            .collect()
    }

    async fn list_reels(&self, tenant_id: Uuid) -> Result<Vec<CableReel>, AppError> {
        let sql = format!("{SELECT_REEL} WHERE tenant_id = ? ORDER BY reel_code");
        let rows: Vec<ReelRow> = sqlx::query_as(&sql)
            .bind(tenant_id)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;
        let mut reels = Vec::new();
        for row in rows {
            reels.push(row.into_reel()?);
        }
        Ok(reels)
    }

    async fn list_warehouse_zones(
        &self,
        tenant_id: Uuid,
        organization_id: OrganizationId,
        warehouse_id: Uuid,
    ) -> Result<Vec<WarehouseZone>, AppError> {
        let rows: Vec<WarehouseZoneRow> = sqlx::query_as(&format!(
            "{SELECT_WAREHOUSE_ZONE} WHERE tenant_id = ? AND organization_id = ? AND warehouse_id = ? ORDER BY code, id"
        ))
        .bind(tenant_id)
        .bind(organization_id)
        .bind(warehouse_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        rows.into_iter().map(WarehouseZoneRow::into_zone).collect()
    }

    async fn list_warehouse_racks(
        &self,
        tenant_id: Uuid,
        organization_id: OrganizationId,
        warehouse_id: Uuid,
    ) -> Result<Vec<WarehouseRack>, AppError> {
        let rows: Vec<WarehouseRackRow> = sqlx::query_as(&format!(
            "{SELECT_WAREHOUSE_RACK} WHERE tenant_id = ? AND organization_id = ? AND warehouse_id = ? ORDER BY code, id"
        ))
        .bind(tenant_id)
        .bind(organization_id)
        .bind(warehouse_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        rows.into_iter().map(WarehouseRackRow::into_rack).collect()
    }

    async fn list_warehouse_locations(
        &self,
        tenant_id: Uuid,
        organization_id: OrganizationId,
        warehouse_id: Uuid,
    ) -> Result<Vec<WarehouseLocation>, AppError> {
        let rows: Vec<WarehouseLocationRow> = sqlx::query_as(&format!(
            "{SELECT_WAREHOUSE_LOCATION} WHERE tenant_id = ? AND organization_id = ? AND warehouse_id = ? ORDER BY picking_sequence, code, id"
        ))
        .bind(tenant_id)
        .bind(organization_id)
        .bind(warehouse_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        rows.into_iter()
            .map(WarehouseLocationRow::into_location)
            .collect()
    }

    async fn get_reel_location_move(
        &self,
        tenant_id: Uuid,
        organization_id: OrganizationId,
        move_id: Uuid,
    ) -> Result<Option<ReelLocationMove>, AppError> {
        let row: Option<ReelLocationMoveRow> = sqlx::query_as(&format!(
            "{SELECT_REEL_LOCATION_MOVE} WHERE tenant_id = ? AND organization_id = ? AND id = ?"
        ))
        .bind(tenant_id)
        .bind(organization_id)
        .bind(move_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        row.map(ReelLocationMoveRow::into_move).transpose()
    }

    async fn list_reel_location_moves(
        &self,
        tenant_id: Uuid,
        organization_id: OrganizationId,
    ) -> Result<Vec<ReelLocationMove>, AppError> {
        let rows: Vec<ReelLocationMoveRow> = sqlx::query_as(&format!(
            "{SELECT_REEL_LOCATION_MOVE} WHERE tenant_id = ? AND organization_id = ? ORDER BY created_at DESC, id DESC"
        ))
        .bind(tenant_id)
        .bind(organization_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        rows.into_iter()
            .map(ReelLocationMoveRow::into_move)
            .collect()
    }

    async fn get_reel(
        &self,
        tenant_id: Uuid,
        reel_id: Uuid,
    ) -> Result<Option<CableReel>, AppError> {
        let sql = format!("{SELECT_REEL} WHERE tenant_id = ? AND id = ?");
        let row: Option<ReelRow> = sqlx::query_as(&sql)
            .bind(tenant_id)
            .bind(reel_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)?;
        match row {
            Some(row) => Ok(Some(row.into_reel()?)),
            None => Ok(None),
        }
    }

    async fn list_quality_inspections(
        &self,
        tenant_id: Uuid,
        organization_id: Uuid,
        reel_id: Uuid,
    ) -> Result<Vec<QualityInspection>, AppError> {
        let rows: Vec<QualityInspectionRow> = sqlx::query_as(
            "SELECT id, tenant_id, organization_id, reel_id, status, reason, submitted_by, submitted_at, \
             decision_reason, scrap_disposition, approved_by, decided_at, version FROM quality_inspections \
             WHERE tenant_id = ? AND organization_id = ? AND reel_id = ? ORDER BY submitted_at, id",
        )
        .bind(tenant_id)
        .bind(organization_id)
        .bind(reel_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        rows.into_iter()
            .map(QualityInspectionRow::into_inspection)
            .collect()
    }

    async fn list_quality_inspections_for_organization(
        &self,
        tenant_id: Uuid,
        organization_id: Uuid,
    ) -> Result<Vec<QualityInspection>, AppError> {
        let rows: Vec<QualityInspectionRow> = sqlx::query_as(
            "SELECT id, tenant_id, organization_id, reel_id, status, reason, submitted_by, submitted_at, \
             decision_reason, scrap_disposition, approved_by, decided_at, version FROM quality_inspections \
             WHERE tenant_id = ? AND organization_id = ? ORDER BY submitted_at DESC, id",
        )
        .bind(tenant_id)
        .bind(organization_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        rows.into_iter()
            .map(QualityInspectionRow::into_inspection)
            .collect()
    }

    async fn get_quality_inspection(
        &self,
        tenant_id: Uuid,
        organization_id: Uuid,
        inspection_id: Uuid,
    ) -> Result<Option<QualityInspection>, AppError> {
        let row: Option<QualityInspectionRow> = sqlx::query_as(
            "SELECT id, tenant_id, organization_id, reel_id, status, reason, submitted_by, submitted_at, \
             decision_reason, scrap_disposition, approved_by, decided_at, version FROM quality_inspections \
             WHERE tenant_id = ? AND organization_id = ? AND id = ?",
        )
        .bind(tenant_id)
        .bind(organization_id)
        .bind(inspection_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        row.map(QualityInspectionRow::into_inspection).transpose()
    }

    async fn list_reel_events(
        &self,
        tenant_id: Uuid,
        reel_id: Uuid,
    ) -> Result<Vec<ReelEvent>, AppError> {
        let sql = "SELECT id, tenant_id, reel_id, event_type, source_document_type, source_document_id, \
                   length_delta_e6, loss_length_e6, reservation_id, reservation_delta_e6, \
                   blocked_delta_e6, from_warehouse_id, to_warehouse_id, from_location_id, to_location_id, reason, actor_user_id, occurred_at \
                   FROM reel_events WHERE tenant_id = ? AND reel_id = ? ORDER BY occurred_at, id";
        let rows: Vec<ReelEventRow> = sqlx::query_as(sql)
            .bind(tenant_id)
            .bind(reel_id)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;
        let mut events = Vec::new();
        for row in rows {
            events.push(row.into_event());
        }
        Ok(events)
    }

    async fn list_ledger_for_reel(
        &self,
        tenant_id: Uuid,
        reel_id: Uuid,
    ) -> Result<Vec<LedgerEntry>, AppError> {
        let sql = "SELECT * FROM stock_ledger WHERE tenant_id = ? AND reel_id = ? ORDER BY effective_at, id";
        let rows: Vec<LedgerRow> = sqlx::query_as(sql)
            .bind(tenant_id)
            .bind(reel_id)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;
        let mut entries = Vec::new();
        for row in rows {
            entries.push(row.into_entry()?);
        }
        Ok(entries)
    }

    async fn get_balance(&self, key: &BalanceKey) -> Result<Option<InventoryBalance>, AppError> {
        let row: Option<BalanceRow> = sqlx::query_as(SELECT_BALANCE)
            .bind(key.tenant_id)
            .bind(key.dimension_key())
            .bind(key.is_in_transit())
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)?;
        match row {
            Some(row) => Ok(Some(row.into_balance(key)?)),
            None => Ok(None),
        }
    }

    async fn get_transfer_order(
        &self,
        tenant_id: Uuid,
        organization_id: Uuid,
        transfer_order_id: Uuid,
    ) -> Result<Option<(TransferOrder, Vec<TransferOrderLine>)>, AppError> {
        let row: Option<TransferOrderRow> = sqlx::query_as(&format!(
            "{SELECT_TRANSFER_ORDER} WHERE tenant_id = ? AND organization_id = ? AND id = ?"
        ))
        .bind(tenant_id)
        .bind(organization_id)
        .bind(transfer_order_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        let Some(row) = row else { return Ok(None) };
        let lines: Vec<TransferOrderLineRow> = sqlx::query_as(&format!(
            "{SELECT_TRANSFER_LINE} WHERE tenant_id = ? AND transfer_order_id = ? ORDER BY line_no"
        ))
        .bind(tenant_id)
        .bind(transfer_order_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(Some((
            row.into_order()?,
            lines
                .into_iter()
                .map(TransferOrderLineRow::into_line)
                .collect::<Result<_, _>>()?,
        )))
    }

    async fn list_transfer_orders(
        &self,
        tenant_id: Uuid,
        organization_id: Uuid,
    ) -> Result<Vec<(TransferOrder, Vec<TransferOrderLine>)>, AppError> {
        let rows: Vec<TransferOrderRow> = sqlx::query_as(&format!(
            "{SELECT_TRANSFER_ORDER} WHERE tenant_id = ? AND organization_id = ? ORDER BY created_at DESC, id DESC"
        ))
        .bind(tenant_id)
        .bind(organization_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        let mut result = Vec::with_capacity(rows.len());
        for row in rows {
            let order = row.into_order()?;
            let lines: Vec<TransferOrderLineRow> =
                sqlx::query_as(&format!("{SELECT_TRANSFER_LINE} WHERE tenant_id = ? AND transfer_order_id = ? ORDER BY line_no"))
                    .bind(tenant_id)
                    .bind(order.id)
                    .fetch_all(&self.pool)
                    .await
                    .map_err(db_err)?;
            result.push((
                order,
                lines
                    .into_iter()
                    .map(TransferOrderLineRow::into_line)
                    .collect::<Result<_, _>>()?,
            ));
        }
        Ok(result)
    }

    async fn list_ledger_for_document(
        &self,
        tenant_id: Uuid,
        source_document_id: Uuid,
    ) -> Result<Vec<LedgerEntry>, AppError> {
        let rows: Vec<LedgerRow> = sqlx::query_as(
            "SELECT * FROM stock_ledger WHERE tenant_id = ? AND source_document_id = ? ORDER BY effective_at, line_no, event_type, id",
        )
        .bind(tenant_id)
        .bind(source_document_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        rows.into_iter().map(LedgerRow::into_entry).collect()
    }

    async fn list_audit_events(
        &self,
        tenant_id: Uuid,
        target_type: &str,
        target_id: Uuid,
    ) -> Result<Vec<AuditEvent>, AppError> {
        let rows: Vec<(Uuid, Option<Uuid>, String, String, Uuid, String, OffsetDateTime)> =
            sqlx::query_as("SELECT id, actor_user_id, action, target_type, target_id, detail_json, occurred_at FROM audit_events WHERE tenant_id = ? AND target_type = ? AND target_id = ? ORDER BY occurred_at, id")
                .bind(tenant_id)
                .bind(target_type)
                .bind(target_id)
                .fetch_all(&self.pool)
                .await
                .map_err(db_err)?;
        rows.into_iter()
            .map(
                |(id, actor_user_id, action, target_type, target_id, detail, occurred_at)| {
                    Ok(AuditEvent {
                        id,
                        tenant_id,
                        actor_user_id,
                        action,
                        target_type,
                        target_id,
                        detail: serde_json::from_str(&detail)
                            .map_err(|e| invalid_data(e.to_string()))?,
                        occurred_at,
                    })
                },
            )
            .collect()
    }

    async fn list_outbox_events(
        &self,
        tenant_id: Uuid,
        event_type: &str,
    ) -> Result<Vec<OutboxEvent>, AppError> {
        let rows: Vec<(Uuid, String, String, OffsetDateTime)> = sqlx::query_as(
            "SELECT id, event_type, payload_json, created_at FROM outbox_events WHERE tenant_id = ? AND event_type = ? ORDER BY created_at, id",
        )
        .bind(tenant_id)
        .bind(event_type)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        rows.into_iter()
            .map(|(id, event_type, payload, created_at)| {
                Ok(OutboxEvent {
                    id,
                    tenant_id,
                    event_type,
                    payload: serde_json::from_str(&payload)
                        .map_err(|e| invalid_data(e.to_string()))?,
                    created_at,
                })
            })
            .collect()
    }

    async fn list_stock_reservations(
        &self,
        tenant_id: Uuid,
        order_id: Option<Uuid>,
    ) -> Result<Vec<StockReservation>, AppError> {
        let mut query = format!("{SELECT_STOCK_RESERVATION} WHERE tenant_id = ?");
        if order_id.is_some() {
            query.push_str(" AND source_document_id = ?");
        }
        query.push_str(" ORDER BY created_at, id");
        let mut query = sqlx::query_as::<_, StockReservationRow>(&query).bind(tenant_id);
        if let Some(order_id) = order_id {
            query = query.bind(order_id);
        }
        let rows = query.fetch_all(&self.pool).await.map_err(db_err)?;
        rows.into_iter()
            .map(StockReservationRow::into_reservation)
            .collect()
    }

    async fn get_fulfillment_plan(
        &self,
        tenant_id: Uuid,
        organization_id: Uuid,
        plan_id: Uuid,
    ) -> Result<Option<FulfillmentPlanState>, AppError> {
        let mut conn = self.pool.acquire().await.map_err(db_err)?;
        load_fulfillment_plan_state(&mut conn, tenant_id, organization_id, plan_id).await
    }

    async fn list_fulfillment_plans(
        &self,
        tenant_id: Uuid,
        organization_id: Uuid,
    ) -> Result<Vec<FulfillmentPlanState>, AppError> {
        let mut conn = self.pool.acquire().await.map_err(db_err)?;
        let rows: Vec<FulfillmentPlanRow> = sqlx::query_as(&format!(
            "{SELECT_FULFILLMENT_PLAN} WHERE tenant_id = ? AND organization_id = ? ORDER BY created_at DESC, id DESC"
        ))
        .bind(tenant_id)
        .bind(organization_id)
        .fetch_all(&mut *conn)
        .await
        .map_err(db_err)?;
        let mut result = Vec::with_capacity(rows.len());
        for row in rows {
            if let Some(state) =
                load_fulfillment_plan_state(&mut conn, tenant_id, organization_id, row.id).await?
            {
                result.push(state);
            }
        }
        Ok(result)
    }

    async fn find_picking_task_location(
        &self,
        tenant_id: Uuid,
        organization_id: Uuid,
        task_id: Uuid,
    ) -> Result<Option<(Uuid, Uuid)>, AppError> {
        let mut conn = self.pool.acquire().await.map_err(db_err)?;
        find_picking_task_location_on(&mut conn, tenant_id, organization_id, task_id).await
    }

    async fn list_pick_scan_events(
        &self,
        tenant_id: Uuid,
        task_id: Uuid,
    ) -> Result<Vec<PickScanEvent>, AppError> {
        let mut conn = self.pool.acquire().await.map_err(db_err)?;
        load_pick_scan_events(&mut conn, tenant_id, task_id).await
    }

    async fn find_partner(
        &self,
        tenant_id: Uuid,
        partner_id: Uuid,
    ) -> Result<Option<BusinessPartner>, AppError> {
        let row: Option<PartnerRow> = sqlx::query_as(
            "SELECT id, tenant_id, partner_code, partner_type, legal_name, display_name, tax_identifier, phone, email, payment_term_days, credit_limit_e6, status, version FROM business_partners WHERE tenant_id = ? AND id = ?",
        )
        .bind(tenant_id)
        .bind(partner_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        match row {
            Some(row) => Ok(Some(row.into_partner()?)),
            None => Ok(None),
        }
    }

    async fn list_partners(
        &self,
        tenant_id: Uuid,
        partner_type: Option<PartnerType>,
    ) -> Result<Vec<BusinessPartner>, AppError> {
        let mut partners = Vec::new();
        let (sql_all, sql_typed) = (
            "SELECT id, tenant_id, partner_code, partner_type, legal_name, display_name, tax_identifier, phone, email, payment_term_days, credit_limit_e6, status, version FROM business_partners WHERE tenant_id = ? ORDER BY partner_code",
            "SELECT id, tenant_id, partner_code, partner_type, legal_name, display_name, tax_identifier, phone, email, payment_term_days, credit_limit_e6, status, version FROM business_partners WHERE tenant_id = ? AND (partner_type = ? OR partner_type = 'both') ORDER BY partner_code",
        );
        match partner_type {
            None => {
                let rows: Vec<PartnerRow> = sqlx::query_as(sql_all)
                    .bind(tenant_id)
                    .fetch_all(&self.pool)
                    .await
                    .map_err(db_err)?;
                for row in rows {
                    partners.push(row.into_partner()?);
                }
            }
            Some(kind) => {
                let rows: Vec<PartnerRow> = sqlx::query_as(sql_typed)
                    .bind(tenant_id)
                    .bind(kind.as_code())
                    .fetch_all(&self.pool)
                    .await
                    .map_err(db_err)?;
                for row in rows {
                    partners.push(row.into_partner()?);
                }
            }
        }
        Ok(partners)
    }

    async fn list_partner_contacts(
        &self,
        tenant_id: Uuid,
        partner_id: Uuid,
    ) -> Result<Vec<PartnerContact>, AppError> {
        let rows: Vec<ContactRow> = sqlx::query_as(
            "SELECT id, tenant_id, partner_id, name, phone, email, role_title, is_primary FROM partner_contacts WHERE tenant_id = ? AND partner_id = ? ORDER BY is_primary DESC, name",
        )
        .bind(tenant_id)
        .bind(partner_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(rows.into_iter().map(|row| row.into_contact()).collect())
    }

    async fn find_partner_contact_by_id(
        &self,
        tenant_id: Uuid,
        contact_id: Uuid,
    ) -> Result<Option<PartnerContact>, AppError> {
        let row: Option<ContactRow> = sqlx::query_as(
            "SELECT id, tenant_id, partner_id, name, phone, email, role_title, is_primary FROM partner_contacts WHERE tenant_id = ? AND id = ?",
        )
        .bind(tenant_id)
        .bind(contact_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.map(ContactRow::into_contact))
    }

    async fn list_partner_audit_events(
        &self,
        tenant_id: Uuid,
        partner_id: Uuid,
    ) -> Result<Vec<AuditEvent>, AppError> {
        let rows: Vec<(Uuid, Uuid, Option<Uuid>, String, String, Uuid, String, OffsetDateTime)> =
            sqlx::query_as(
                "SELECT id, tenant_id, actor_user_id, action, target_type, target_id, detail_json, occurred_at \
                 FROM audit_events WHERE tenant_id = ? AND target_type = 'business_partner' AND target_id = ? \
                 ORDER BY occurred_at, id",
            )
            .bind(tenant_id)
            .bind(partner_id)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;
        rows.into_iter()
            .map(
                |(
                    id,
                    tenant_id,
                    actor_user_id,
                    action,
                    target_type,
                    target_id,
                    detail,
                    occurred_at,
                )| {
                    let detail = serde_json::from_str(&detail).map_err(invalid_data)?;
                    Ok(AuditEvent {
                        id,
                        tenant_id,
                        actor_user_id,
                        action,
                        target_type,
                        target_id,
                        detail,
                        occurred_at,
                    })
                },
            )
            .collect()
    }

    async fn find_user_by_login(&self, login_name: &str) -> Result<Option<UserAccount>, AppError> {
        let row: Option<UserRow> = sqlx::query_as(
            "SELECT id, login_name, display_name, password_hash, status FROM user_accounts WHERE login_name = ?",
        )
        .bind(login_name)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        match row {
            Some(row) => Ok(Some(row.into_user()?)),
            None => Ok(None),
        }
    }

    async fn list_roles(&self, tenant_id: Uuid) -> Result<Vec<Role>, AppError> {
        let role_rows: Vec<RoleRow> = sqlx::query_as(
            "SELECT id, tenant_id, role_code, role_name, version, deleted_at FROM roles WHERE tenant_id = ? AND deleted_at IS NULL ORDER BY role_code",
        )
        .bind(tenant_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        let permission_rows: Vec<(Uuid, String)> = sqlx::query_as(
            "SELECT rp.role_id, rp.permission FROM role_permissions rp JOIN roles r ON r.id = rp.role_id WHERE r.tenant_id = ? AND r.deleted_at IS NULL ORDER BY rp.role_id, rp.permission",
        )
        .bind(tenant_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        let mut roles = Vec::new();
        for role in role_rows {
            let permissions: Vec<String> = permission_rows
                .iter()
                .filter(|(role_id, _)| *role_id == role.id)
                .map(|(_, permission)| permission.clone())
                .collect();
            roles.push(role.into_role(permissions));
        }
        Ok(roles)
    }

    async fn authenticate_session(
        &self,
        token_hash: &str,
        now: OffsetDateTime,
    ) -> Result<Option<AuthContext>, AppError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let rows: Vec<SessionRow> = sqlx::query_as(
            "SELECT s.tenant_id, u.id AS user_id, u.display_name, rp.permission, \
             s.authz_version AS session_authz_version \
             FROM user_sessions s \
             JOIN user_accounts u ON u.id = s.user_id AND u.status = 'active' \
             JOIN tenant_users tu ON tu.tenant_id = s.tenant_id AND tu.user_id = u.id AND tu.status = 'active' \
             JOIN user_roles ur ON ur.tenant_id = s.tenant_id AND ur.user_id = u.id \
             JOIN roles r ON r.id = ur.role_id AND r.tenant_id = ur.tenant_id AND r.deleted_at IS NULL \
             JOIN role_permissions rp ON rp.role_id = r.id \
             WHERE s.token_hash = ? AND s.expires_at > ? AND s.authz_version = tu.authz_version",
        )
        .bind(token_hash)
        .bind(now)
        .fetch_all(&mut *tx)
        .await
        .map_err(db_err)?;
        if rows.is_empty() {
            tx.commit().await.map_err(db_err)?;
            return Ok(None);
        }
        let first = &rows[0];
        let mut permissions = Vec::new();
        for row in &rows {
            if !permissions.contains(&row.permission) {
                permissions.push(row.permission.clone());
            }
        }
        let authorization =
            load_authorization_policy(&mut tx, first.tenant_id, first.user_id).await?;
        let current_version: i64 = sqlx::query_scalar(
            "SELECT authz_version FROM tenant_users WHERE tenant_id = ? AND user_id = ?",
        )
        .bind(first.tenant_id)
        .bind(first.user_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(db_err)?;
        if current_version != first.session_authz_version {
            tx.commit().await.map_err(db_err)?;
            return Ok(None);
        }
        let team_ids: Vec<Uuid> = sqlx::query_scalar(
            "SELECT tm.team_id FROM team_members tm JOIN teams t ON t.id = tm.team_id AND t.tenant_id = tm.tenant_id AND t.status = 'active' WHERE tm.tenant_id = ? AND tm.user_id = ? ORDER BY tm.team_id",
        )
        .bind(first.tenant_id)
        .bind(first.user_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        Ok(Some(AuthContext {
            tenant_id: first.tenant_id,
            user_id: first.user_id,
            display_name: first.display_name.clone(),
            permissions,
            authorization,
            team_ids,
        }))
    }

    async fn permissions_for_user(
        &self,
        tenant_id: Uuid,
        user_id: Uuid,
    ) -> Result<Vec<String>, AppError> {
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT rp.permission FROM user_roles ur JOIN roles r ON r.id = ur.role_id AND r.deleted_at IS NULL JOIN role_permissions rp ON rp.role_id = r.id WHERE ur.tenant_id = ? AND ur.user_id = ?",
        )
        .bind(tenant_id)
        .bind(user_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        let mut permissions = Vec::new();
        for (permission,) in rows {
            if !permissions.contains(&permission) {
                permissions.push(permission);
            }
        }
        Ok(permissions)
    }

    async fn list_purchase_orders(
        &self,
        tenant_id: Uuid,
    ) -> Result<Vec<(PurchaseOrder, Vec<PurchaseOrderLine>)>, AppError> {
        let order_rows: Vec<PurchaseOrderRow> = sqlx::query_as(
            "SELECT id, tenant_id, organization_id, document_no, supplier_id, warehouse_id, document_date, status, note, version FROM purchase_orders WHERE tenant_id = ? ORDER BY created_at DESC",
        )
        .bind(tenant_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        let line_rows: Vec<PurchaseOrderLineRow> = sqlx::query_as(
            "SELECT id, tenant_id, purchase_order_id, line_no, sku_id, sku_code_snapshot, name_snapshot, base_unit_code, reel_count, expected_length_m_e6, unit_cost_e6, received_reels FROM purchase_order_lines WHERE tenant_id = ? ORDER BY purchase_order_id, line_no",
        )
        .bind(tenant_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        let mut orders = Vec::new();
        for order_row in order_rows {
            let order = order_row.into_order()?;
            let mut lines = Vec::new();
            for line_row in &line_rows {
                if line_row.purchase_order_id == order.id {
                    lines.push(line_row.clone().into_line()?);
                }
            }
            orders.push((order, lines));
        }
        Ok(orders)
    }

    async fn list_goods_receipts(
        &self,
        tenant_id: Uuid,
    ) -> Result<Vec<(GoodsReceipt, Vec<GoodsReceiptLine>)>, AppError> {
        let receipt_rows: Vec<GoodsReceiptRow> = sqlx::query_as(
            "SELECT id, tenant_id, organization_id, document_no, purchase_order_id, supplier_id, warehouse_id, status, note, version, created_at FROM goods_receipts WHERE tenant_id = ? ORDER BY created_at DESC",
        )
        .bind(tenant_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        let line_rows: Vec<GoodsReceiptLineRow> = sqlx::query_as(
            "SELECT id, tenant_id, goods_receipt_id, line_no, purchase_order_line_id, sku_id, reel_code, lot_code, received_length_m_e6, cost_value_e6, quality_status FROM goods_receipt_lines WHERE tenant_id = ? ORDER BY goods_receipt_id, line_no",
        )
        .bind(tenant_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        let mut receipts = Vec::new();
        for receipt_row in receipt_rows {
            let receipt = receipt_row.into_receipt()?;
            let mut lines = Vec::new();
            for line_row in &line_rows {
                if line_row.goods_receipt_id == receipt.id {
                    lines.push(line_row.clone().into_line()?);
                }
            }
            receipts.push((receipt, lines));
        }
        Ok(receipts)
    }

    async fn list_purchase_returns(
        &self,
        tenant_id: Uuid,
    ) -> Result<Vec<(PurchaseReturn, Vec<PurchaseReturnLine>)>, AppError> {
        let rows: Vec<PurchaseReturnRow> = sqlx::query_as(
            "SELECT id, tenant_id, organization_id, document_no, supplier_id, warehouse_id, document_date, status, note, version, approved_at, posted_at, cancelled_at FROM purchase_returns WHERE tenant_id = ? ORDER BY created_at DESC",
        )
        .bind(tenant_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        let line_rows: Vec<PurchaseReturnLineRow> = sqlx::query_as(
            "SELECT id, tenant_id, purchase_return_id, line_no, receipt_line_id, sku_id, warehouse_id, reel_id, reel_code_snapshot, lot_code, return_qty_e6, unit_cost_e6, cost_value_e6, quality_status, reason FROM purchase_return_lines WHERE tenant_id = ? ORDER BY purchase_return_id, line_no",
        )
        .bind(tenant_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        let mut documents = Vec::new();
        for row in rows {
            let document = row.into_document()?;
            let lines = line_rows
                .iter()
                .filter(|line| line.purchase_return_id == document.id)
                .cloned()
                .map(PurchaseReturnLineRow::into_line)
                .collect::<Result<_, _>>()?;
            documents.push((document, lines));
        }
        Ok(documents)
    }

    async fn list_finance_documents(
        &self,
        tenant_id: Uuid,
    ) -> Result<Vec<FinanceDocument>, AppError> {
        let rows: Vec<FinanceDocumentRow> = sqlx::query_as(
            "SELECT id, tenant_id, organization_id, document_no, direction, partner_id, source_document_type, source_document_id, amount_e6, settled_amount_e6, status, due_date, version FROM finance_documents WHERE tenant_id = ? ORDER BY created_at DESC",
        )
        .bind(tenant_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        let mut documents = Vec::new();
        for row in rows {
            documents.push(row.into_document()?);
        }
        Ok(documents)
    }

    async fn list_finance_documents_for_organization(
        &self,
        tenant_id: Uuid,
        organization_id: Uuid,
    ) -> Result<Vec<FinanceDocument>, AppError> {
        let rows: Vec<FinanceDocumentRow> = sqlx::query_as(
            "SELECT id, tenant_id, organization_id, document_no, direction, partner_id, source_document_type, source_document_id, amount_e6, settled_amount_e6, status, due_date, version FROM finance_documents WHERE tenant_id = ? AND organization_id = ? ORDER BY due_date IS NULL, due_date, document_no",
        )
        .bind(tenant_id)
        .bind(organization_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        rows.into_iter()
            .map(FinanceDocumentRow::into_document)
            .collect()
    }

    async fn list_finance_documents_for_print(
        &self,
        tenant_id: Uuid,
        organization_id: Uuid,
    ) -> Result<Vec<FinanceDocumentPrintRow>, AppError> {
        let rows: Vec<FinanceDocumentPrintStorageRow> = sqlx::query_as(
            "SELECT id, tenant_id, organization_id, document_no, direction, partner_id, source_document_type, source_document_id, amount_e6, settled_amount_e6, status, due_date, version, created_at FROM finance_documents WHERE tenant_id = ? AND organization_id = ? ORDER BY due_date IS NULL, due_date, document_no",
        )
        .bind(tenant_id)
        .bind(organization_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        rows.into_iter()
            .map(|row| {
                Ok(FinanceDocumentPrintRow {
                    document: row.document.into_document()?,
                    document_date: document_date(&row.created_at)?,
                })
            })
            .collect()
    }

    async fn list_finance_document_snapshots_as_of(
        &self,
        tenant_id: Uuid,
        organization_id: Uuid,
        snapshot_before: OffsetDateTime,
    ) -> Result<Vec<(FinanceDocument, Money)>, AppError> {
        let rows: Vec<FinanceDocumentSnapshotRow> = sqlx::query_as(
            "SELECT d.id, d.tenant_id, d.organization_id, d.document_no, d.direction, \
                    d.partner_id, d.source_document_type, d.source_document_id, d.amount_e6, \
                    COALESCE(SUM(a.amount_e6), 0) AS settled_amount_e6, d.status, d.due_date, d.version, \
                    d.voided_at \
             FROM finance_documents d \
             LEFT JOIN finance_payment_allocations a \
               ON a.tenant_id = d.tenant_id AND a.organization_id = d.organization_id \
              AND a.finance_document_id = d.id AND a.created_at < ? \
             WHERE d.tenant_id = ? AND d.organization_id = ? AND d.created_at < ? \
             GROUP BY d.id \
             ORDER BY d.due_date IS NULL, d.due_date, d.document_no",
        )
        .bind(snapshot_before)
        .bind(tenant_id)
        .bind(organization_id)
        .bind(snapshot_before)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        rows.into_iter()
            .map(|row| row.into_snapshot(snapshot_before))
            .collect()
    }

    async fn list_finance_payments(
        &self,
        tenant_id: Uuid,
        organization_id: Uuid,
    ) -> Result<Vec<(FinancePayment, Vec<PaymentAllocation>)>, AppError> {
        let rows: Vec<FinancePaymentRow> = sqlx::query_as(
            "SELECT id, tenant_id, organization_id, finance_document_id, direction, partner_id, amount_e6, method, note, paid_at, correlation_id, status, reversal_of_id, reversed_at FROM finance_payments WHERE tenant_id = ? AND organization_id = ? ORDER BY paid_at DESC, id",
        )
        .bind(tenant_id)
        .bind(organization_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        let allocation_rows: Vec<PaymentAllocationRow> = sqlx::query_as(
            "SELECT id, tenant_id, organization_id, payment_id, finance_document_id, amount_e6, created_at FROM finance_payment_allocations WHERE tenant_id = ? AND organization_id = ? ORDER BY created_at, id",
        )
        .bind(tenant_id)
        .bind(organization_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        let allocations = allocation_rows
            .into_iter()
            .map(PaymentAllocationRow::into_allocation)
            .collect::<Result<Vec<_>, _>>()?;
        rows.into_iter()
            .map(|row| {
                let payment = row.into_payment()?;
                let lines = allocations
                    .iter()
                    .filter(|line| line.payment_id == payment.id)
                    .cloned()
                    .collect();
                Ok((payment, lines))
            })
            .collect()
    }

    async fn list_sales_deliveries(
        &self,
        tenant_id: Uuid,
        sales_order_id: Option<Uuid>,
    ) -> Result<Vec<(SalesDelivery, Vec<SalesDeliveryLine>)>, AppError> {
        let delivery_rows: Vec<SalesDeliveryRow> = match sales_order_id {
            Some(order_id) => sqlx::query_as(
                "SELECT id, tenant_id, organization_id, sales_order_id, document_no, customer_id, warehouse_id, delivered_at, idempotency_key, version FROM sales_deliveries WHERE tenant_id = ? AND sales_order_id = ? ORDER BY delivered_at, id",
            )
            .bind(tenant_id)
            .bind(order_id)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?,
            None => sqlx::query_as(
                "SELECT id, tenant_id, organization_id, sales_order_id, document_no, customer_id, warehouse_id, delivered_at, idempotency_key, version FROM sales_deliveries WHERE tenant_id = ? ORDER BY delivered_at, id",
            )
            .bind(tenant_id)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?,
        };
        let line_rows: Vec<SalesDeliveryLineRow> = sqlx::query_as(
            "SELECT id, tenant_id, delivery_id, sales_order_id, sales_order_line_id, line_no, sku_id, warehouse_id, reel_id, lot_code, delivered_qty_e6, loss_qty_e6, unit_cost_e6, cost_amount_e6, unit_price_e6, sales_amount_e6, quality_status, source_ledger_line_no, receivable_document_id, returned_qty_e6, returned_cost_e6, returned_credit_e6 FROM sales_delivery_lines WHERE tenant_id = ? ORDER BY delivery_id, line_no",
        )
        .bind(tenant_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        let mut deliveries = Vec::with_capacity(delivery_rows.len());
        for row in delivery_rows {
            let delivery = row.into_delivery()?;
            let mut lines = Vec::new();
            for line in &line_rows {
                if line.delivery_id == delivery.id {
                    lines.push(line.clone().into_line()?);
                }
            }
            deliveries.push((delivery, lines));
        }
        Ok(deliveries)
    }

    async fn get_shipment(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        shipment_id: DocumentId,
    ) -> Result<Option<ShipmentState>, AppError> {
        let mut conn = self.pool.acquire().await.map_err(db_err)?;
        load_shipment_on(&mut conn, tenant_id, organization_id, shipment_id, false).await
    }

    async fn list_shipments(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
    ) -> Result<Vec<ShipmentState>, AppError> {
        let ids: Vec<(Uuid,)> = sqlx::query_as(
            "SELECT id FROM shipments WHERE tenant_id = ? AND organization_id = ? ORDER BY created_at DESC, id",
        )
        .bind(tenant_id)
        .bind(organization_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        let mut conn = self.pool.acquire().await.map_err(db_err)?;
        let mut states = Vec::with_capacity(ids.len());
        for (id,) in ids {
            if let Some(state) =
                load_shipment_on(&mut conn, tenant_id, organization_id, id, false).await?
            {
                states.push(state);
            }
        }
        Ok(states)
    }

    async fn list_sales_returns(
        &self,
        tenant_id: Uuid,
    ) -> Result<Vec<(SalesReturn, Vec<SalesReturnLine>)>, AppError> {
        let return_rows: Vec<SalesReturnRow> = sqlx::query_as(
            "SELECT id, tenant_id, organization_id, document_no, customer_id, warehouse_id, document_date, status, note, version, posted_at, rejected_at, cancelled_at FROM sales_returns WHERE tenant_id = ? ORDER BY created_at DESC",
        )
        .bind(tenant_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        let line_rows: Vec<SalesReturnLineRow> = sqlx::query_as(
            "SELECT id, tenant_id, sales_return_id, line_no, delivery_line_id, sales_order_id, sales_order_line_id, sku_id, warehouse_id, reel_id, return_qty_e6, original_unit_cost_e6, cost_amount_e6, original_unit_price_e6, credit_amount_e6, reason, returned_reel_id, ledger_entry_id FROM sales_return_lines WHERE tenant_id = ? ORDER BY sales_return_id, line_no",
        )
        .bind(tenant_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        let mut returns = Vec::with_capacity(return_rows.len());
        for row in return_rows {
            let returned = row.into_returned()?;
            let mut lines = Vec::new();
            for line in &line_rows {
                if line.sales_return_id == returned.id {
                    lines.push(line.clone().into_line()?);
                }
            }
            returns.push((returned, lines));
        }
        Ok(returns)
    }

    async fn list_sales_return_credits(
        &self,
        tenant_id: Uuid,
    ) -> Result<Vec<SalesReturnCredit>, AppError> {
        let rows: Vec<SalesReturnCreditRow> = sqlx::query_as(
            "SELECT id, tenant_id, organization_id, sales_return_id, sales_return_line_id, original_receivable_id, customer_id, document_no, amount_e6, original_unit_price_e6, status, created_at FROM sales_return_credits WHERE tenant_id = ? ORDER BY created_at, id",
        )
        .bind(tenant_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        rows.into_iter()
            .map(SalesReturnCreditRow::into_credit)
            .collect()
    }

    async fn list_legacy_sales_delivery_audit(
        &self,
        tenant_id: Uuid,
        sales_order_id: Option<Uuid>,
    ) -> Result<Vec<LegacySalesDeliveryAudit>, AppError> {
        let rows: Vec<LegacySalesDeliveryAuditRow> = match sales_order_id {
            Some(order_id) => sqlx::query_as(
                "SELECT id, tenant_id, sales_order_id, sales_order_line_id, delivered_qty_e6, reason, migrated_at FROM legacy_sales_delivery_audit WHERE tenant_id = ? AND sales_order_id = ? ORDER BY sales_order_line_id",
            )
            .bind(tenant_id)
            .bind(order_id)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?,
            None => sqlx::query_as(
                "SELECT id, tenant_id, sales_order_id, sales_order_line_id, delivered_qty_e6, reason, migrated_at FROM legacy_sales_delivery_audit WHERE tenant_id = ? ORDER BY sales_order_line_id",
            )
            .bind(tenant_id)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?,
        };
        rows.into_iter()
            .map(LegacySalesDeliveryAuditRow::into_audit)
            .collect()
    }

    async fn list_sales_orders(
        &self,
        tenant_id: Uuid,
    ) -> Result<Vec<(SalesOrder, Vec<SalesOrderLine>)>, AppError> {
        let order_rows: Vec<SalesOrderRow> = sqlx::query_as(
            "SELECT id, tenant_id, organization_id, document_no, customer_id, warehouse_id, owner_user_id, team_id, document_date, status, approval_status, note, version FROM sales_orders WHERE tenant_id = ? ORDER BY created_at DESC",
        )
        .bind(tenant_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        let line_rows: Vec<SalesOrderLineRow> = sqlx::query_as(
            "SELECT id, tenant_id, sales_order_id, line_no, sku_id, sku_code_snapshot, name_snapshot, base_unit_code, ordered_qty_e6, unit_price_e6, delivered_qty_e6 FROM sales_order_lines WHERE tenant_id = ? ORDER BY sales_order_id, line_no",
        )
        .bind(tenant_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        let mut orders = Vec::new();
        for order_row in order_rows {
            let order = order_row.into_order()?;
            let mut lines = Vec::new();
            for line_row in line_rows.clone() {
                if line_row.sales_order_id == order.id {
                    lines.push(line_row.into_line()?);
                }
            }
            orders.push((order, lines));
        }
        Ok(orders)
    }

    async fn get_print_job(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        job_id: DocumentId,
    ) -> Result<Option<PrintJob>, AppError> {
        let row: Option<PrintJobRow> = sqlx::query_as(&format!(
            "{SELECT_PRINT_JOB} WHERE tenant_id = ? AND organization_id = ? AND id = ?"
        ))
        .bind(tenant_id)
        .bind(organization_id)
        .bind(job_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        row.map(|row| row.into_print_job(tenant_id, organization_id, job_id, None, None))
            .transpose()
    }

    async fn list_print_jobs(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        source_type: Option<PrintSourceType>,
        source_id: Option<DocumentId>,
    ) -> Result<Vec<PrintJob>, AppError> {
        let sql = match (source_type, source_id) {
            (None, None) => format!(
                "{SELECT_PRINT_JOB} WHERE tenant_id = ? AND organization_id = ? ORDER BY updated_at DESC, id DESC"
            ),
            (Some(_), None) => format!(
                "{SELECT_PRINT_JOB} WHERE tenant_id = ? AND organization_id = ? AND source_type = ? ORDER BY updated_at DESC, id DESC"
            ),
            (None, Some(_)) => format!(
                "{SELECT_PRINT_JOB} WHERE tenant_id = ? AND organization_id = ? AND source_id = ? ORDER BY updated_at DESC, id DESC"
            ),
            (Some(_), Some(_)) => format!(
                "{SELECT_PRINT_JOB} WHERE tenant_id = ? AND organization_id = ? AND source_type = ? AND source_id = ? ORDER BY updated_at DESC, id DESC"
            ),
        };
        let mut query = sqlx::query_as::<_, PrintJobRow>(&sql)
            .bind(tenant_id)
            .bind(organization_id);
        if let Some(source_type) = source_type {
            query = query.bind(source_type.as_code());
        }
        if let Some(source_id) = source_id {
            query = query.bind(source_id);
        }
        let rows = query.fetch_all(&self.pool).await.map_err(db_err)?;
        rows.into_iter()
            .map(|row| {
                let job_id = row.id;
                row.into_print_job(tenant_id, organization_id, job_id, source_type, source_id)
            })
            .collect()
    }

    async fn list_sales_quotes(
        &self,
        tenant_id: Uuid,
    ) -> Result<Vec<(SalesQuote, Vec<SalesQuoteLine>)>, AppError> {
        let quote_rows: Vec<SalesQuoteRow> = sqlx::query_as(
            "SELECT id, tenant_id, organization_id, document_no, customer_id, warehouse_id, owner_user_id, team_id, document_date, valid_until, status, note, version FROM sales_quotes WHERE tenant_id = ? ORDER BY created_at DESC",
        )
        .bind(tenant_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        let line_rows: Vec<SalesQuoteLineRow> = sqlx::query_as(
            "SELECT id, tenant_id, sales_quote_id, line_no, sku_id, sku_code_snapshot, name_snapshot, base_unit_code, quoted_qty_e6, unit_price_e6 FROM sales_quote_lines WHERE tenant_id = ? ORDER BY sales_quote_id, line_no",
        )
        .bind(tenant_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        let source_orders: Vec<(Uuid, Option<String>)> =
            sqlx::query_as("SELECT id, note FROM sales_orders WHERE tenant_id = ?")
                .bind(tenant_id)
                .fetch_all(&self.pool)
                .await
                .map_err(db_err)?;
        let mut quotes = Vec::new();
        for quote_row in quote_rows {
            let mut quote = quote_row.into_quote()?;
            apply_quote_conversion(&mut quote, &source_orders);
            let mut lines = Vec::new();
            for line_row in line_rows.clone() {
                if line_row.sales_quote_id == quote.id {
                    lines.push(line_row.into_line()?);
                }
            }
            quotes.push((quote, lines));
        }
        Ok(quotes)
    }

    async fn claim_outbox_events(
        &self,
        tenant_id: TenantId,
        event_types: &[String],
        lease_token: Uuid,
        lease_until: OffsetDateTime,
        now: OffsetDateTime,
        limit: i64,
    ) -> Result<Vec<OutboxLease>, AppError> {
        SqliteDatabase::claim_outbox_events(
            self,
            tenant_id,
            event_types,
            lease_token,
            lease_until,
            now,
            limit,
        )
        .await
    }

    async fn acknowledge_outbox_event(
        &self,
        event_id: Uuid,
        lease_token: Uuid,
        now: OffsetDateTime,
    ) -> Result<bool, AppError> {
        SqliteDatabase::acknowledge_outbox_event(self, event_id, lease_token, now).await
    }

    async fn retry_outbox_event(
        &self,
        event_id: Uuid,
        lease_token: Uuid,
        now: OffsetDateTime,
        next_attempt_at: OffsetDateTime,
        error: &str,
        retryable: bool,
    ) -> Result<bool, AppError> {
        SqliteDatabase::retry_outbox_event(
            self,
            event_id,
            lease_token,
            now,
            next_attempt_at,
            error,
            retryable,
        )
        .await
    }

    async fn outbox_stats(&self, tenant_id: TenantId) -> Result<OutboxStats, AppError> {
        SqliteDatabase::outbox_stats(self, tenant_id).await
    }

    async fn outbox_health_stats(&self, tenant_id: TenantId) -> Result<OutboxStats, AppError> {
        SqliteDatabase::outbox_health_stats(self, tenant_id).await
    }

    async fn get_background_job(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        job_id: DocumentId,
    ) -> Result<Option<BackgroundJob>, AppError> {
        SqliteDatabase::get_background_job(self, tenant_id, organization_id, job_id).await
    }

    async fn list_background_jobs(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        status: Option<BackgroundJobStatus>,
        limit: i64,
    ) -> Result<Vec<BackgroundJob>, AppError> {
        SqliteDatabase::list_background_jobs(self, tenant_id, organization_id, status, limit).await
    }

    async fn failed_background_jobs_health(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        limit: i64,
    ) -> Result<Vec<cablepilot_core::domain::background::BackgroundJobHealth>, AppError> {
        SqliteDatabase::failed_background_jobs_health(self, tenant_id, organization_id, limit).await
    }

    async fn find_background_job_by_idempotency(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        created_by: UserId,
        kind: &str,
        idempotency_key: &str,
    ) -> Result<Option<BackgroundJob>, AppError> {
        SqliteDatabase::find_background_job_by_idempotency(
            self,
            tenant_id,
            organization_id,
            created_by,
            kind,
            idempotency_key,
        )
        .await
    }

    async fn list_expired_background_jobs(
        &self,
        tenant_id: TenantId,
        now: OffsetDateTime,
        limit: i64,
    ) -> Result<Vec<BackgroundJob>, AppError> {
        SqliteDatabase::list_expired_background_jobs(self, tenant_id, now, limit).await
    }

    async fn claim_background_jobs(
        &self,
        tenant_id: TenantId,
        kind: &str,
        lease_token: Uuid,
        lease_until: OffsetDateTime,
        now: OffsetDateTime,
        limit: i64,
    ) -> Result<Vec<BackgroundJobLease>, AppError> {
        SqliteDatabase::claim_background_jobs(
            self,
            tenant_id,
            kind,
            lease_token,
            lease_until,
            now,
            limit,
        )
        .await
    }

    async fn renew_background_job(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        job_id: DocumentId,
        lease_token: Uuid,
        lease_until: OffsetDateTime,
    ) -> Result<bool, AppError> {
        SqliteDatabase::renew_background_job(
            self,
            tenant_id,
            organization_id,
            job_id,
            lease_token,
            lease_until,
        )
        .await
    }
}

// ---------- 身份生命周期存储 ----------

#[async_trait]
impl IdentityStore for SqliteDatabase {
    async fn begin_identity(&self) -> Result<Box<dyn IdentityTransaction>, AppError> {
        let tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(db_err)?;
        Ok(Box::new(SqliteTransaction { tx }))
    }

    async fn list_teams(&self, tenant_id: Uuid) -> Result<Vec<Team>, AppError> {
        let rows: Vec<TeamRow> = sqlx::query_as(
            "SELECT id, tenant_id, team_code, team_name, status, version FROM teams WHERE tenant_id = ? ORDER BY team_code",
        )
        .bind(tenant_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        let members: Vec<(Uuid, Uuid)> = sqlx::query_as(
            "SELECT team_id, user_id FROM team_members WHERE tenant_id = ? ORDER BY team_id, user_id",
        )
        .bind(tenant_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        rows.into_iter()
            .map(|row| {
                let member_user_ids = members
                    .iter()
                    .filter(|(team_id, _)| *team_id == row.id)
                    .map(|(_, user_id)| *user_id)
                    .collect();
                row.into_team(member_user_ids)
            })
            .collect()
    }

    async fn active_team_ids(&self, tenant_id: Uuid, user_id: Uuid) -> Result<Vec<Uuid>, AppError> {
        Ok(sqlx::query_scalar(
            "SELECT tm.team_id FROM team_members tm JOIN teams t ON t.id = tm.team_id AND t.tenant_id = tm.tenant_id AND t.status = 'active' WHERE tm.tenant_id = ? AND tm.user_id = ? ORDER BY tm.team_id",
        )
        .bind(tenant_id)
        .bind(user_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?)
    }

    async fn list_managed_users(&self, tenant_id: Uuid) -> Result<Vec<ManagedUser>, AppError> {
        let sql = format!("{SELECT_MANAGED_USERS} ORDER BY u.login_name");
        let rows: Vec<ManagedUserRow> = sqlx::query_as(&sql)
            .bind(tenant_id)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;
        rows.into_iter().map(ManagedUserRow::into_user).collect()
    }

    async fn find_managed_user(
        &self,
        tenant_id: Uuid,
        user_id: Uuid,
    ) -> Result<Option<ManagedUser>, AppError> {
        let sql = format!("{SELECT_MANAGED_USERS} AND u.id = ?");
        let row: Option<ManagedUserRow> = sqlx::query_as(&sql)
            .bind(tenant_id)
            .bind(user_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)?;
        row.map(ManagedUserRow::into_user).transpose()
    }

    async fn list_sessions(
        &self,
        tenant_id: Uuid,
        user_id: Uuid,
        now: OffsetDateTime,
    ) -> Result<Vec<SessionInfo>, AppError> {
        let rows: Vec<SessionInfoRow> = sqlx::query_as(
            "SELECT s.id, s.user_id, u.login_name, u.display_name, s.created_at, s.expires_at, s.authz_version, s.session_kind, s.device_name \
             FROM user_sessions s JOIN user_accounts u ON u.id = s.user_id \
             WHERE s.tenant_id = ? AND s.user_id = ? AND s.expires_at > ? \
             ORDER BY s.created_at DESC, s.id DESC",
        )
        .bind(tenant_id)
        .bind(user_id)
        .bind(now)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        rows.into_iter().map(SessionInfoRow::into_session).collect()
    }

    async fn find_session_by_token_hash(
        &self,
        tenant_id: Uuid,
        token_hash: &str,
    ) -> Result<Option<SessionInfo>, AppError> {
        let row: Option<SessionInfoRow> = sqlx::query_as(
            "SELECT s.id, s.user_id, u.login_name, u.display_name, s.created_at, s.expires_at, s.authz_version, s.session_kind, s.device_name \
             FROM user_sessions s JOIN user_accounts u ON u.id = s.user_id \
             WHERE s.tenant_id = ? AND s.token_hash = ?",
        )
        .bind(tenant_id)
        .bind(token_hash)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        row.map(SessionInfoRow::into_session).transpose()
    }

    async fn list_user_audit(
        &self,
        tenant_id: Uuid,
        user_id: Uuid,
    ) -> Result<Vec<AuditEvent>, AppError> {
        let rows: Vec<(Uuid, Uuid, Option<Uuid>, String, String, Uuid, String, OffsetDateTime)> =
            sqlx::query_as(
                "SELECT id, tenant_id, actor_user_id, action, target_type, target_id, detail_json, occurred_at \
                 FROM audit_events WHERE tenant_id = ? AND \
                 ((target_type = 'user' AND target_id = ?) OR \
                  (target_type = 'session' AND json_extract(detail_json, '$.user_id') = ?)) \
                 ORDER BY occurred_at, id",
            )
            .bind(tenant_id)
            .bind(user_id)
            .bind(user_id.to_string())
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;
        rows.into_iter()
            .map(
                |(
                    id,
                    tenant_id,
                    actor_user_id,
                    action,
                    target_type,
                    target_id,
                    detail,
                    occurred_at,
                )| {
                    let detail = serde_json::from_str(&detail).map_err(invalid_data)?;
                    Ok(AuditEvent {
                        id,
                        tenant_id,
                        actor_user_id,
                        action,
                        target_type,
                        target_id,
                        detail,
                        occurred_at,
                    })
                },
            )
            .collect()
    }

    async fn get_role(&self, tenant_id: Uuid, role_id: Uuid) -> Result<Option<Role>, AppError> {
        Ok(self
            .list_roles(tenant_id)
            .await?
            .into_iter()
            .find(|role| role.id == role_id))
    }

    async fn list_role_audit(
        &self,
        tenant_id: Uuid,
        role_id: Uuid,
    ) -> Result<Vec<AuditEvent>, AppError> {
        let rows: Vec<(Uuid, Uuid, Option<Uuid>, String, String, Uuid, String, OffsetDateTime)> =
            sqlx::query_as(
                "SELECT id, tenant_id, actor_user_id, action, target_type, target_id, detail_json, occurred_at \
                 FROM audit_events WHERE tenant_id = ? AND target_type = 'role' AND target_id = ? \
                 ORDER BY occurred_at, id",
            )
            .bind(tenant_id)
            .bind(role_id)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;
        rows.into_iter()
            .map(
                |(
                    id,
                    tenant_id,
                    actor_user_id,
                    action,
                    target_type,
                    target_id,
                    detail,
                    occurred_at,
                )| {
                    let detail = serde_json::from_str(&detail).map_err(invalid_data)?;
                    Ok(AuditEvent {
                        id,
                        tenant_id,
                        actor_user_id,
                        action,
                        target_type,
                        target_id,
                        detail,
                        occurred_at,
                    })
                },
            )
            .collect()
    }
}

// ---------- 写事务 ----------
//
// 注：`&mut *self.tx` 是 sqlx 官方文档里在事务上执行 SQL 的标准写法。

pub(crate) struct SqliteTransaction {
    pub(crate) tx: sqlx::Transaction<'static, sqlx::Sqlite>,
}

#[async_trait]
impl IdentityTransaction for SqliteTransaction {
    async fn lock_identity_tenant(&mut self, tenant_id: Uuid) -> Result<bool, AppError> {
        let exists: Option<(Uuid,)> = sqlx::query_as("SELECT id FROM tenants WHERE id = ?")
            .bind(tenant_id)
            .fetch_optional(&mut *self.tx)
            .await
            .map_err(db_err)?;
        Ok(exists.is_some())
    }

    async fn lock_role(
        &mut self,
        tenant_id: Uuid,
        role_id: Uuid,
    ) -> Result<Option<Role>, AppError> {
        let row: Option<RoleRow> = sqlx::query_as(
            "SELECT id, tenant_id, role_code, role_name, version, deleted_at FROM roles \
             WHERE tenant_id = ? AND id = ? AND deleted_at IS NULL",
        )
        .bind(tenant_id)
        .bind(role_id)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        let Some(row) = row else { return Ok(None) };
        let permission_rows: Vec<(String,)> = sqlx::query_as(
            "SELECT permission FROM role_permissions WHERE role_id = ? ORDER BY permission",
        )
        .bind(role_id)
        .fetch_all(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(Some(
            row.into_role(
                permission_rows
                    .into_iter()
                    .map(|(permission,)| permission)
                    .collect(),
            ),
        ))
    }

    async fn role_code_exists(
        &mut self,
        tenant_id: Uuid,
        role_code: &str,
    ) -> Result<bool, AppError> {
        let exists: Option<(Uuid,)> =
            sqlx::query_as("SELECT id FROM roles WHERE tenant_id = ? AND role_code = ?")
                .bind(tenant_id)
                .bind(role_code)
                .fetch_optional(&mut *self.tx)
                .await
                .map_err(db_err)?;
        Ok(exists.is_some())
    }

    async fn insert_role(&mut self, role: &Role) -> Result<(), AppError> {
        sqlx::query(
            "INSERT INTO roles (id, tenant_id, role_code, role_name, version, deleted_at) \
             VALUES (?, ?, ?, ?, ?, NULL)",
        )
        .bind(role.id)
        .bind(role.tenant_id)
        .bind(&role.role_code)
        .bind(&role.role_name)
        .bind(role.version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        for permission in &role.permissions {
            sqlx::query("INSERT INTO role_permissions (role_id, permission) VALUES (?, ?)")
                .bind(role.id)
                .bind(permission)
                .execute(&mut *self.tx)
                .await
                .map_err(db_err)?;
        }
        Ok(())
    }

    async fn update_role(&mut self, role: &Role, expected_version: i64) -> Result<(), AppError> {
        let result = sqlx::query(
            "UPDATE roles SET role_name = ?, version = version + 1 \
             WHERE tenant_id = ? AND id = ? AND version = ? AND deleted_at IS NULL",
        )
        .bind(&role.role_name)
        .bind(role.tenant_id)
        .bind(role.id)
        .bind(expected_version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() != 1 {
            return Err(AppError::Conflict(format!(
                "角色 {} 已被其他操作修改（版本 {}）",
                role.role_code, expected_version
            )));
        }
        sqlx::query("DELETE FROM role_permissions WHERE role_id = ?")
            .bind(role.id)
            .execute(&mut *self.tx)
            .await
            .map_err(db_err)?;
        for permission in &role.permissions {
            sqlx::query("INSERT INTO role_permissions (role_id, permission) VALUES (?, ?)")
                .bind(role.id)
                .bind(permission)
                .execute(&mut *self.tx)
                .await
                .map_err(db_err)?;
        }
        Ok(())
    }

    async fn soft_delete_role(
        &mut self,
        tenant_id: Uuid,
        role_id: Uuid,
        expected_version: i64,
    ) -> Result<(), AppError> {
        let result = sqlx::query(
            "UPDATE roles SET deleted_at = ?, version = version + 1 \
             WHERE tenant_id = ? AND id = ? AND version = ? AND deleted_at IS NULL",
        )
        .bind(OffsetDateTime::now_utc())
        .bind(tenant_id)
        .bind(role_id)
        .bind(expected_version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() != 1 {
            return Err(AppError::Conflict(format!(
                "角色 {role_id} 已被其他操作修改或删除（版本 {expected_version}）"
            )));
        }
        Ok(())
    }

    async fn list_role_user_ids(
        &mut self,
        tenant_id: Uuid,
        role_id: Uuid,
    ) -> Result<Vec<Uuid>, AppError> {
        let rows: Vec<(Uuid,)> = sqlx::query_as(
            "SELECT user_id FROM user_roles WHERE tenant_id = ? AND role_id = ? ORDER BY user_id",
        )
        .bind(tenant_id)
        .bind(role_id)
        .fetch_all(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(rows.into_iter().map(|(user_id,)| user_id).collect())
    }

    async fn lock_team(
        &mut self,
        tenant_id: Uuid,
        team_id: Uuid,
    ) -> Result<Option<Team>, AppError> {
        let row: Option<TeamRow> = sqlx::query_as(
            "SELECT id, tenant_id, team_code, team_name, status, version FROM teams WHERE tenant_id = ? AND id = ?",
        )
        .bind(tenant_id)
        .bind(team_id)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        let Some(row) = row else { return Ok(None) };
        let member_user_ids: Vec<Uuid> = sqlx::query_scalar(
            "SELECT user_id FROM team_members WHERE tenant_id = ? AND team_id = ? ORDER BY user_id",
        )
        .bind(tenant_id)
        .bind(team_id)
        .fetch_all(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(Some(row.into_team(member_user_ids)?))
    }

    async fn team_code_exists(
        &mut self,
        tenant_id: Uuid,
        team_code: &str,
    ) -> Result<bool, AppError> {
        Ok(sqlx::query_scalar::<_, i64>(
            "SELECT EXISTS(SELECT 1 FROM teams WHERE tenant_id = ? AND team_code = ?)",
        )
        .bind(tenant_id)
        .bind(team_code)
        .fetch_one(&mut *self.tx)
        .await
        .map_err(db_err)?
            != 0)
    }

    async fn insert_team(&mut self, team: &Team) -> Result<(), AppError> {
        let now = OffsetDateTime::now_utc();
        sqlx::query(
            "INSERT INTO teams (id, tenant_id, team_code, team_name, status, version, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(team.id)
        .bind(team.tenant_id)
        .bind(&team.team_code)
        .bind(&team.team_name)
        .bind(team.status.as_code())
        .bind(team.version)
        .bind(now)
        .bind(now)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn replace_team_members(
        &mut self,
        tenant_id: Uuid,
        team_id: Uuid,
        expected_version: i64,
        member_user_ids: &[Uuid],
    ) -> Result<Team, AppError> {
        for user_id in member_user_ids {
            let active: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM tenant_users WHERE tenant_id = ? AND user_id = ? AND status = 'active')",
            )
            .bind(tenant_id)
            .bind(user_id)
            .fetch_one(&mut *self.tx)
            .await
            .map_err(db_err)?;
            if !active {
                return Err(AppError::Validation(format!(
                    "用户 {user_id} 不存在或不是当前租户的活跃成员"
                )));
            }
        }
        let now = OffsetDateTime::now_utc();
        let result = sqlx::query(
            "UPDATE teams SET version = version + 1, updated_at = ? WHERE tenant_id = ? AND id = ? AND version = ?",
        )
        .bind(now)
        .bind(tenant_id)
        .bind(team_id)
        .bind(expected_version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() != 1 {
            return Err(AppError::Conflict(format!(
                "团队 {team_id} 已被其他操作修改"
            )));
        }
        sqlx::query("DELETE FROM team_members WHERE tenant_id = ? AND team_id = ?")
            .bind(tenant_id)
            .bind(team_id)
            .execute(&mut *self.tx)
            .await
            .map_err(db_err)?;
        for user_id in member_user_ids {
            sqlx::query(
                "INSERT INTO team_members (tenant_id, team_id, user_id, joined_at) VALUES (?, ?, ?, ?)",
            )
            .bind(tenant_id)
            .bind(team_id)
            .bind(user_id)
            .bind(now)
            .execute(&mut *self.tx)
            .await
            .map_err(db_err)?;
        }
        let mut members = member_user_ids.to_vec();
        members.sort_unstable();
        members.dedup();
        self.lock_team(tenant_id, team_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("团队 {team_id}")))
    }

    async fn list_active_admin_user_ids(&mut self, tenant_id: Uuid) -> Result<Vec<Uuid>, AppError> {
        let rows: Vec<(Uuid,)> = sqlx::query_as(
            "SELECT DISTINCT ur.user_id FROM user_roles ur \
             JOIN tenant_users tu ON tu.tenant_id = ur.tenant_id AND tu.user_id = ur.user_id AND tu.status = 'active' \
             JOIN user_accounts u ON u.id = ur.user_id AND u.status = 'active' \
             JOIN roles r ON r.id = ur.role_id AND r.deleted_at IS NULL \
             JOIN role_permissions rp ON rp.role_id = r.id \
             WHERE ur.tenant_id = ? AND rp.permission = ? ORDER BY ur.user_id",
        )
        .bind(tenant_id)
        .bind(permission::ADMIN_MANAGE)
        .fetch_all(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(rows.into_iter().map(|(user_id,)| user_id).collect())
    }

    async fn bump_user_authz_version(
        &mut self,
        tenant_id: Uuid,
        user_id: Uuid,
    ) -> Result<(), AppError> {
        let result = sqlx::query(
            "UPDATE tenant_users SET authz_version = authz_version + 1 \
             WHERE tenant_id = ? AND user_id = ?",
        )
        .bind(tenant_id)
        .bind(user_id)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() != 1 {
            return Err(AppError::Storage(format!("用户 {user_id} 不属于当前账套")));
        }
        Ok(())
    }

    async fn lock_user(
        &mut self,
        tenant_id: Uuid,
        user_id: Uuid,
    ) -> Result<Option<ManagedUser>, AppError> {
        // SQLite 的 BEGIN IMMEDIATE 已串行化写事务；版本计数在写锁内读取。
        let sql = format!("{SELECT_MANAGED_USERS} AND u.id = ?");
        let row: Option<ManagedUserRow> = sqlx::query_as(&sql)
            .bind(tenant_id)
            .bind(user_id)
            .fetch_optional(&mut *self.tx)
            .await
            .map_err(db_err)?;
        row.map(ManagedUserRow::into_user).transpose()
    }

    async fn authorization_snapshot(
        &mut self,
        tenant_id: Uuid,
        user_id: Uuid,
    ) -> Result<AuthorizationPolicy, AppError> {
        load_authorization_policy(&mut self.tx, tenant_id, user_id).await
    }

    async fn active_team_ids(
        &mut self,
        tenant_id: Uuid,
        user_id: Uuid,
    ) -> Result<Vec<Uuid>, AppError> {
        Ok(sqlx::query_scalar(
            "SELECT tm.team_id FROM team_members tm JOIN teams t ON t.id = tm.team_id AND t.tenant_id = tm.tenant_id AND t.status = 'active' WHERE tm.tenant_id = ? AND tm.user_id = ? ORDER BY tm.team_id",
        )
        .bind(tenant_id)
        .bind(user_id)
        .fetch_all(&mut *self.tx)
        .await
        .map_err(db_err)?)
    }

    async fn authorization_for_subject(
        &mut self,
        tenant_id: Uuid,
        subject_type: &str,
        subject_id: Uuid,
    ) -> Result<AuthorizationPolicy, AppError> {
        load_subject_authorization(&mut self.tx, tenant_id, subject_type, subject_id).await
    }

    async fn replace_authorization(
        &mut self,
        tenant_id: Uuid,
        subject_type: &str,
        subject_id: Uuid,
        policy: &AuthorizationPolicy,
    ) -> Result<i64, AppError> {
        sqlx::query(
            "DELETE FROM authorization_scopes \
             WHERE tenant_id = ? AND subject_type = ? AND subject_id = ?",
        )
        .bind(tenant_id)
        .bind(subject_type)
        .bind(subject_id)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        sqlx::query(
            "DELETE FROM authorization_fields \
             WHERE tenant_id = ? AND subject_type = ? AND subject_id = ?",
        )
        .bind(tenant_id)
        .bind(subject_type)
        .bind(subject_id)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        for rule in &policy.data_scopes {
            sqlx::query(
                "INSERT INTO authorization_scopes \
                 (tenant_id, subject_type, subject_id, resource_code, scope_type, scope_key, effect) \
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(tenant_id)
            .bind(subject_type)
            .bind(subject_id)
            .bind(&rule.resource)
            .bind(rule.scope_type.as_code())
            .bind(rule.scope_key.as_deref().unwrap_or(""))
            .bind(rule.effect.as_code())
            .execute(&mut *self.tx)
            .await
            .map_err(db_err)?;
        }
        for rule in &policy.field_permissions {
            sqlx::query(
                "INSERT INTO authorization_fields \
                 (tenant_id, subject_type, subject_id, field_code, effect) \
                 VALUES (?, ?, ?, ?, ?)",
            )
            .bind(tenant_id)
            .bind(subject_type)
            .bind(subject_id)
            .bind(&rule.field)
            .bind(rule.effect.as_code())
            .execute(&mut *self.tx)
            .await
            .map_err(db_err)?;
        }
        match subject_type {
            "role" => {
                let version: i64 = sqlx::query_scalar(
                    "UPDATE roles SET version = version + 1 \
                     WHERE tenant_id = ? AND id = ? AND deleted_at IS NULL RETURNING version",
                )
                .bind(tenant_id)
                .bind(subject_id)
                .fetch_one(&mut *self.tx)
                .await
                .map_err(db_err)?;
                sqlx::query(
                    "UPDATE tenant_users SET authz_version = authz_version + 1 \
                     WHERE tenant_id = ? AND user_id IN (\
                       SELECT ur.user_id FROM user_roles ur JOIN roles r ON r.id = ur.role_id \
                       WHERE ur.tenant_id = ? AND ur.role_id = ? AND r.tenant_id = ? \
                         AND r.deleted_at IS NULL\
                     )",
                )
                .bind(tenant_id)
                .bind(tenant_id)
                .bind(subject_id)
                .bind(tenant_id)
                .execute(&mut *self.tx)
                .await
                .map_err(db_err)?;
                Ok(version)
            }
            "user" => {
                let result = sqlx::query(
                    "UPDATE tenant_users SET authz_version = authz_version + 1 \
                     WHERE tenant_id = ? AND user_id = ?",
                )
                .bind(tenant_id)
                .bind(subject_id)
                .execute(&mut *self.tx)
                .await
                .map_err(db_err)?;
                if result.rows_affected() == 0 {
                    return Err(AppError::NotFound("用户不存在或不属于当前账套".into()));
                }
                sqlx::query_scalar(
                    "SELECT COUNT(*) + 1 FROM audit_events \
                     WHERE tenant_id = ? AND target_type = 'user' AND target_id = ? \
                       AND action IN ('user.created','user.status_changed','user.roles_changed','authorization.updated')",
                )
                .bind(tenant_id)
                .bind(subject_id)
                .fetch_one(&mut *self.tx)
                .await
                .map_err(db_err)
            }
            _ => Err(AppError::Validation("未知授权主体".into())),
        }
    }

    async fn update_user_status(
        &mut self,
        tenant_id: Uuid,
        user_id: Uuid,
        status: UserStatus,
    ) -> Result<(), AppError> {
        sqlx::query("UPDATE user_accounts SET status = ? WHERE id = ?")
            .bind(status.as_code())
            .bind(user_id)
            .execute(&mut *self.tx)
            .await
            .map_err(db_err)?;
        let membership_status = if status.can_authenticate() {
            "active"
        } else {
            "suspended"
        };
        sqlx::query("UPDATE tenant_users SET status = ? WHERE tenant_id = ? AND user_id = ?")
            .bind(membership_status)
            .bind(tenant_id)
            .bind(user_id)
            .execute(&mut *self.tx)
            .await
            .map_err(db_err)?;
        Ok(())
    }

    async fn replace_roles(
        &mut self,
        tenant_id: Uuid,
        user_id: Uuid,
        role_ids: &[Uuid],
    ) -> Result<(), AppError> {
        sqlx::query("DELETE FROM user_roles WHERE tenant_id = ? AND user_id = ?")
            .bind(tenant_id)
            .bind(user_id)
            .execute(&mut *self.tx)
            .await
            .map_err(db_err)?;
        for role_id in role_ids {
            self.assign_role(tenant_id, user_id, *role_id).await?;
        }
        Ok(())
    }

    async fn revoke_user_sessions(
        &mut self,
        tenant_id: Uuid,
        user_id: Uuid,
    ) -> Result<u64, AppError> {
        let result = sqlx::query("DELETE FROM user_sessions WHERE tenant_id = ? AND user_id = ?")
            .bind(tenant_id)
            .bind(user_id)
            .execute(&mut *self.tx)
            .await
            .map_err(db_err)?;
        Ok(result.rows_affected())
    }

    async fn take_session_by_id(
        &mut self,
        tenant_id: Uuid,
        session_id: Uuid,
    ) -> Result<Option<SessionInfo>, AppError> {
        let row: Option<SessionInfoRow> = sqlx::query_as(
            "SELECT s.id, s.user_id, u.login_name, u.display_name, s.created_at, s.expires_at, s.authz_version, s.session_kind, s.device_name \
             FROM user_sessions s JOIN user_accounts u ON u.id = s.user_id \
             WHERE s.tenant_id = ? AND s.id = ?",
        )
        .bind(tenant_id)
        .bind(session_id)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        let Some(row) = row else { return Ok(None) };
        sqlx::query("DELETE FROM user_sessions WHERE tenant_id = ? AND id = ?")
            .bind(tenant_id)
            .bind(session_id)
            .execute(&mut *self.tx)
            .await
            .map_err(db_err)?;
        Ok(Some(row.into_session()?))
    }

    async fn take_session_by_token_hash(
        &mut self,
        tenant_id: Uuid,
        token_hash: &str,
    ) -> Result<Option<SessionInfo>, AppError> {
        let row: Option<SessionInfoRow> = sqlx::query_as(
            "SELECT s.id, s.user_id, u.login_name, u.display_name, s.created_at, s.expires_at, s.authz_version, s.session_kind, s.device_name \
             FROM user_sessions s JOIN user_accounts u ON u.id = s.user_id \
             WHERE s.tenant_id = ? AND s.token_hash = ?",
        )
        .bind(tenant_id)
        .bind(token_hash)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        let Some(row) = row else { return Ok(None) };
        sqlx::query("DELETE FROM user_sessions WHERE tenant_id = ? AND token_hash = ?")
            .bind(tenant_id)
            .bind(token_hash)
            .execute(&mut *self.tx)
            .await
            .map_err(db_err)?;
        Ok(Some(row.into_session()?))
    }

    async fn delete_mobile_pairings(&mut self, user_id: Uuid) -> Result<u64, AppError> {
        let result = sqlx::query("DELETE FROM mobile_pairings WHERE user_id = ?")
            .bind(user_id)
            .execute(&mut *self.tx)
            .await
            .map_err(db_err)?;
        Ok(result.rows_affected())
    }

    async fn insert_mobile_pairing(
        &mut self,
        tenant_id: Uuid,
        user_id: Uuid,
        code_hash: &str,
        expires_at: OffsetDateTime,
    ) -> Result<Uuid, AppError> {
        let id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO mobile_pairings (id, tenant_id, user_id, code_hash, created_at, expires_at) \
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(id)
        .bind(tenant_id)
        .bind(user_id)
        .bind(code_hash)
        .bind(OffsetDateTime::now_utc())
        .bind(expires_at)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(id)
    }

    async fn find_mobile_pairing(
        &mut self,
        code_hash: &str,
        now: OffsetDateTime,
    ) -> Result<Option<(Uuid, Uuid)>, AppError> {
        let row: Option<(Uuid, Uuid)> = sqlx::query_as(
            "SELECT tenant_id, user_id FROM mobile_pairings WHERE code_hash = ? AND expires_at > ?",
        )
        .bind(code_hash)
        .bind(now)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(row)
    }

    async fn take_mobile_pairing(
        &mut self,
        code_hash: &str,
        now: OffsetDateTime,
    ) -> Result<Option<(Uuid, Uuid)>, AppError> {
        let row: Option<(Uuid, Uuid)> = sqlx::query_as(
            "SELECT tenant_id, user_id FROM mobile_pairings WHERE code_hash = ? AND expires_at > ?",
        )
        .bind(code_hash)
        .bind(now)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        let Some(row) = row else { return Ok(None) };
        let result = sqlx::query("DELETE FROM mobile_pairings WHERE code_hash = ?")
            .bind(code_hash)
            .execute(&mut *self.tx)
            .await
            .map_err(db_err)?;
        if result.rows_affected() == 0 {
            return Ok(None);
        }
        Ok(Some(row))
    }
}

#[async_trait]
impl Transaction for SqliteTransaction {
    async fn append_outbox_with_metadata(
        &mut self,
        event: &OutboxEvent,
        metadata: &OutboxMetadata,
    ) -> Result<(), AppError> {
        SqliteTransaction::append_outbox_with_metadata(self, event, metadata).await
    }

    async fn insert_background_job(&mut self, job: &BackgroundJob) -> Result<(), AppError> {
        SqliteTransaction::insert_background_job(self, job).await
    }

    async fn lock_background_job(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        job_id: DocumentId,
    ) -> Result<Option<BackgroundJob>, AppError> {
        SqliteTransaction::lock_background_job(self, tenant_id, organization_id, job_id).await
    }

    async fn update_background_job(
        &mut self,
        job: &BackgroundJob,
        expected_version: i64,
        expected_lease_token: Option<Uuid>,
    ) -> Result<(), AppError> {
        SqliteTransaction::update_background_job(self, job, expected_version, expected_lease_token)
            .await
    }

    async fn insert_sku_if_absent(&mut self, sku: &Sku) -> Result<bool, AppError> {
        SqliteTransaction::insert_sku_if_absent(self, sku).await
    }

    async fn insert_import_job(&mut self, job: &ImportJob) -> Result<(), AppError> {
        SqliteTransaction::insert_import_job(self, job).await
    }

    async fn lock_import_job(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        import_job_id: DocumentId,
    ) -> Result<Option<ImportJob>, AppError> {
        SqliteTransaction::lock_import_job(self, tenant_id, organization_id, import_job_id).await
    }

    async fn update_import_job(
        &mut self,
        job: &ImportJob,
        expected_version: i64,
    ) -> Result<(), AppError> {
        SqliteTransaction::update_import_job(self, job, expected_version).await
    }

    async fn replace_import_rows(
        &mut self,
        import_job_id: DocumentId,
        rows: &[ImportRow],
    ) -> Result<(), AppError> {
        SqliteTransaction::replace_import_rows(self, import_job_id, rows).await
    }

    async fn insert_import_rows(&mut self, rows: &[ImportRow]) -> Result<(), AppError> {
        SqliteTransaction::insert_import_rows(self, rows).await
    }

    async fn update_import_rows(
        &mut self,
        import_job_id: DocumentId,
        rows: &[ImportRow],
    ) -> Result<(), AppError> {
        SqliteTransaction::update_import_rows(self, import_job_id, rows).await
    }

    async fn lock_opening_stock_batch(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        batch_id: DocumentId,
    ) -> Result<Option<OpeningStockBatch>, AppError> {
        SqliteTransaction::lock_opening_stock_batch(self, tenant_id, organization_id, batch_id)
            .await
    }

    async fn insert_opening_stock_batch(
        &mut self,
        batch: &OpeningStockBatch,
    ) -> Result<(), AppError> {
        SqliteTransaction::insert_opening_stock_batch(self, batch).await
    }

    async fn update_opening_stock_batch(
        &mut self,
        batch: &OpeningStockBatch,
        expected_version: i64,
    ) -> Result<(), AppError> {
        SqliteTransaction::update_opening_stock_batch(self, batch, expected_version).await
    }

    async fn insert_opening_stock_lines(
        &mut self,
        lines: &[OpeningStockLine],
    ) -> Result<(), AppError> {
        SqliteTransaction::insert_opening_stock_lines(self, lines).await
    }

    async fn update_opening_stock_lines(
        &mut self,
        lines: &[OpeningStockLine],
    ) -> Result<(), AppError> {
        SqliteTransaction::update_opening_stock_lines(self, lines).await
    }

    async fn list_opening_stock_lines_in_transaction(
        &mut self,
        batch_id: DocumentId,
    ) -> Result<Vec<OpeningStockLine>, AppError> {
        SqliteTransaction::list_opening_stock_lines_in_transaction(self, batch_id).await
    }

    async fn opening_stock_file_posted(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        file_sha256: &str,
    ) -> Result<bool, AppError> {
        SqliteTransaction::opening_stock_file_posted(self, tenant_id, organization_id, file_sha256)
            .await
    }

    async fn opening_stock_reel_code_exists(
        &mut self,
        tenant_id: TenantId,
        reel_code: &str,
    ) -> Result<bool, AppError> {
        SqliteTransaction::opening_stock_reel_code_exists(self, tenant_id, reel_code).await
    }

    async fn claim_idempotency(
        &mut self,
        tenant_id: Uuid,
        key: &str,
        request_hash: &str,
    ) -> Result<IdempotencyClaim, AppError> {
        let existing: Option<IdempotencyRow> =
            sqlx::query_as("SELECT request_hash, response_json FROM idempotency_keys WHERE tenant_id = ? AND key = ?")
                .bind(tenant_id)
                .bind(key)
                .fetch_optional(&mut *self.tx)
                .await
                .map_err(db_err)?;

        match existing {
            // 第一次见到这个键：登记下来，继续执行。
            None => {
                sqlx::query("INSERT INTO idempotency_keys (tenant_id, key, request_hash, created_at) VALUES (?, ?, ?, ?)")
                    .bind(tenant_id)
                    .bind(key)
                    .bind(request_hash)
                    .bind(OffsetDateTime::now_utc())
                    .execute(&mut *self.tx)
                    .await
                    .map_err(db_err)?;
                Ok(IdempotencyClaim::New)
            }
            // 见过这个键：内容相同就返回上次结果，内容不同就拒绝。
            Some(row) => {
                if row.request_hash != request_hash {
                    return Err(AppError::Conflict(format!(
                        "幂等键 {key} 已用于另一个不同的请求"
                    )));
                }
                match row.response_json {
                    Some(json) => Ok(IdempotencyClaim::Replay(json)),
                    None => Err(AppError::Conflict(format!(
                        "幂等键 {key} 对应的请求仍在处理中"
                    ))),
                }
            }
        }
    }

    async fn save_idempotency_response(
        &mut self,
        tenant_id: Uuid,
        key: &str,
        response: &str,
    ) -> Result<(), AppError> {
        sqlx::query(
            "UPDATE idempotency_keys SET response_json = ? WHERE tenant_id = ? AND key = ?",
        )
        .bind(response)
        .bind(tenant_id)
        .bind(key)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn attachment_source_exists(
        &mut self,
        tenant_id: Uuid,
        organization_id: Uuid,
        source_type: AttachmentSourceType,
        source_id: Uuid,
    ) -> Result<bool, AppError> {
        let organization_exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM organizations WHERE tenant_id = ? AND id = ?)",
        )
        .bind(tenant_id)
        .bind(organization_id)
        .fetch_one(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if !organization_exists {
            return Ok(false);
        }
        let sql = match source_type {
            AttachmentSourceType::ProductSku => {
                "SELECT EXISTS(SELECT 1 FROM product_skus WHERE tenant_id = ? AND id = ?)"
            }
            AttachmentSourceType::BusinessPartner => {
                "SELECT EXISTS(SELECT 1 FROM business_partners WHERE tenant_id = ? AND id = ?)"
            }
            AttachmentSourceType::SalesQuote => {
                "SELECT EXISTS(SELECT 1 FROM sales_quotes WHERE tenant_id = ? AND organization_id = ? AND id = ?)"
            }
            AttachmentSourceType::SalesOrder => {
                "SELECT EXISTS(SELECT 1 FROM sales_orders WHERE tenant_id = ? AND organization_id = ? AND id = ?)"
            }
            AttachmentSourceType::PurchaseOrder => {
                "SELECT EXISTS(SELECT 1 FROM purchase_orders WHERE tenant_id = ? AND organization_id = ? AND id = ?)"
            }
            AttachmentSourceType::GoodsReceipt => {
                "SELECT EXISTS(SELECT 1 FROM goods_receipts WHERE tenant_id = ? AND organization_id = ? AND id = ?)"
            }
            AttachmentSourceType::SalesDelivery => {
                "SELECT EXISTS(SELECT 1 FROM sales_deliveries WHERE tenant_id = ? AND organization_id = ? AND id = ?)"
            }
            AttachmentSourceType::QualityInspection => {
                "SELECT EXISTS(SELECT 1 FROM quality_inspections WHERE tenant_id = ? AND organization_id = ? AND id = ?)"
            }
        };
        let mut query = sqlx::query_scalar::<_, bool>(sql).bind(tenant_id);
        if !matches!(
            source_type,
            AttachmentSourceType::ProductSku | AttachmentSourceType::BusinessPartner
        ) {
            query = query.bind(organization_id);
        }
        query
            .bind(source_id)
            .fetch_one(&mut *self.tx)
            .await
            .map_err(db_err)
    }

    async fn insert_attachment(&mut self, attachment: &Attachment) -> Result<(), AppError> {
        sqlx::query(
            "INSERT INTO attachments (id, tenant_id, organization_id, source_type, source_id, \
             original_name, object_key, sha256, size_bytes, mime_type, acl_visibility, \
             acl_read_permission, created_by, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(attachment.id)
        .bind(attachment.tenant_id)
        .bind(attachment.organization_id)
        .bind(attachment.source_type.as_code())
        .bind(attachment.source_id)
        .bind(&attachment.original_name)
        .bind(attachment.object_key.as_str())
        .bind(&attachment.sha256)
        .bind(i64::try_from(attachment.size_bytes)
            .map_err(|_| AppError::Validation("附件大小超出可存储范围".into()))?)
        .bind(&attachment.mime_type)
        .bind(attachment.acl.visibility.as_code())
        .bind(&attachment.acl.read_permission)
        .bind(attachment.created_by)
        .bind(attachment.created_at)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn insert_company(&mut self, company: &Company) -> Result<(), AppError> {
        sqlx::query("INSERT INTO tenants (id, name, created_at) VALUES (?, ?, ?)")
            .bind(company.tenant_id)
            .bind(&company.name)
            .bind(OffsetDateTime::now_utc())
            .execute(&mut *self.tx)
            .await
            .map_err(db_err)?;
        sqlx::query("INSERT INTO organizations (id, tenant_id, name) VALUES (?, ?, ?)")
            .bind(company.organization_id)
            .bind(company.tenant_id)
            .bind(&company.name)
            .execute(&mut *self.tx)
            .await
            .map_err(db_err)?;
        Ok(())
    }

    async fn insert_warehouse(&mut self, warehouse: &Warehouse) -> Result<(), AppError> {
        sqlx::query("INSERT INTO warehouses (id, tenant_id, organization_id, code, name) VALUES (?, ?, ?, ?, ?)")
            .bind(warehouse.id)
            .bind(warehouse.tenant_id)
            .bind(warehouse.organization_id)
            .bind(&warehouse.code)
            .bind(&warehouse.name)
            .execute(&mut *self.tx)
            .await
            .map_err(db_err)?;
        Ok(())
    }

    async fn insert_sku(&mut self, sku: &Sku) -> Result<(), AppError> {
        sqlx::query("INSERT INTO product_skus (id, tenant_id, code, name, base_unit_code, reel_tracked, specification, status, min_stock_e6, safety_stock_e6, version) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)")
            .bind(sku.id)
            .bind(sku.tenant_id)
            .bind(&sku.code)
            .bind(&sku.name)
            .bind(&sku.base_unit_code)
            .bind(sku.reel_tracked)
            .bind(&sku.specification)
            .bind(sku.status.as_code())
            .bind(to_e6(sku.min_stock)?)
            .bind(to_e6(sku.safety_stock)?)
            .bind(sku.version)
            .execute(&mut *self.tx)
            .await
            .map_err(db_err)?;
        Ok(())
    }

    async fn replace_sku_barcodes(
        &mut self,
        tenant_id: Uuid,
        sku_id: Uuid,
        barcodes: &[String],
    ) -> Result<(), AppError> {
        sqlx::query("DELETE FROM product_barcodes WHERE tenant_id = ? AND sku_id = ?")
            .bind(tenant_id)
            .bind(sku_id)
            .execute(&mut *self.tx)
            .await
            .map_err(db_err)?;
        for barcode in barcodes {
            sqlx::query(
                "INSERT INTO product_barcodes (tenant_id, sku_id, barcode) VALUES (?, ?, ?)",
            )
            .bind(tenant_id)
            .bind(sku_id)
            .bind(barcode)
            .execute(&mut *self.tx)
            .await
            .map_err(db_err)?;
        }
        Ok(())
    }

    async fn find_partner(
        &mut self,
        tenant_id: Uuid,
        partner_id: Uuid,
    ) -> Result<Option<BusinessPartner>, AppError> {
        let row: Option<PartnerRow> = sqlx::query_as(
            "SELECT id, tenant_id, partner_code, partner_type, legal_name, display_name, tax_identifier, phone, email, payment_term_days, credit_limit_e6, status, version FROM business_partners WHERE tenant_id = ? AND id = ?",
        )
        .bind(tenant_id)
        .bind(partner_id)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        match row {
            Some(row) => Ok(Some(row.into_partner()?)),
            None => Ok(None),
        }
    }

    async fn lock_partner_for_update(
        &mut self,
        tenant_id: Uuid,
        partner_id: Uuid,
    ) -> Result<Option<BusinessPartner>, AppError> {
        // 业务写事务由 BEGIN IMMEDIATE 独占；无需再更新版本号来模拟行锁。
        self.find_partner(tenant_id, partner_id).await
    }

    async fn sales_credit_exposure(
        &mut self,
        tenant_id: Uuid,
        customer_id: Uuid,
        current_order_id: Uuid,
    ) -> Result<SalesCreditExposure, AppError> {
        let receivables: Vec<(i64,)> = sqlx::query_as(
            "SELECT amount_e6 - settled_amount_e6 - COALESCE(( \
                SELECT SUM(c.amount_e6) FROM sales_return_credits c \
                WHERE c.tenant_id = finance_documents.tenant_id AND c.original_receivable_id = finance_documents.id \
             ), 0) FROM finance_documents \
             WHERE tenant_id = ? AND partner_id = ? AND direction = 'receivable' \
             AND status NOT IN ('settled', 'void') ORDER BY id",
        )
        .bind(tenant_id)
        .bind(customer_id)
        .fetch_all(&mut *self.tx)
        .await
        .map_err(db_err)?;

        let open_orders: Vec<(i64, i64)> = sqlx::query_as(
            "SELECT l.ordered_qty_e6 - l.delivered_qty_e6, l.unit_price_e6 \
             FROM sales_order_lines l JOIN sales_orders o \
             ON o.id = l.sales_order_id AND o.tenant_id = l.tenant_id \
             WHERE o.tenant_id = ? AND o.customer_id = ? AND o.id <> ? \
             AND o.status IN ('confirmed', 'partially_allocated', 'allocated', 'partially_delivered') \
             ORDER BY o.id, l.line_no",
        )
        .bind(tenant_id)
        .bind(customer_id)
        .bind(current_order_id)
        .fetch_all(&mut *self.tx)
        .await
        .map_err(db_err)?;

        Ok(SalesCreditExposure {
            open_receivable: receivables
                .into_iter()
                .map(|(amount,)| from_e6(amount))
                .sum(),
            open_order_total: open_orders
                .into_iter()
                .map(|(remaining_qty, unit_price)| {
                    Money::rounded(from_e6(remaining_qty) * from_e6(unit_price)).value()
                })
                .sum(),
        })
    }

    async fn insert_partner(&mut self, partner: &BusinessPartner) -> Result<(), AppError> {
        let now = OffsetDateTime::now_utc();
        sqlx::query(
            "INSERT INTO business_partners (id, tenant_id, partner_code, partner_type, legal_name, display_name, tax_identifier, phone, email, payment_term_days, credit_limit_e6, status, version, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(partner.id)
        .bind(partner.tenant_id)
        .bind(&partner.partner_code)
        .bind(partner.partner_type.as_code())
        .bind(&partner.legal_name)
        .bind(&partner.display_name)
        .bind(&partner.tax_identifier)
        .bind(&partner.phone)
        .bind(&partner.email)
        .bind(partner.payment_term_days as i64)
        .bind(to_e6(partner.credit_limit.value())?)
        .bind(partner.status.as_code())
        .bind(partner.version)
        .bind(now)
        .bind(now)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn update_partner(
        &mut self,
        partner: &BusinessPartner,
        expected_version: i64,
    ) -> Result<(), AppError> {
        let result = sqlx::query(
            "UPDATE business_partners SET legal_name = ?, display_name = ?, phone = ?, email = ?, payment_term_days = ?, credit_limit_e6 = ?, status = ?, version = version + 1, updated_at = ? WHERE tenant_id = ? AND id = ? AND version = ?",
        )
        .bind(&partner.legal_name)
        .bind(&partner.display_name)
        .bind(&partner.phone)
        .bind(&partner.email)
        .bind(partner.payment_term_days as i64)
        .bind(to_e6(partner.credit_limit.value())?)
        .bind(partner.status.as_code())
        .bind(OffsetDateTime::now_utc())
        .bind(partner.tenant_id)
        .bind(partner.id)
        .bind(expected_version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() == 0 {
            return Err(AppError::Conflict(format!(
                "业务伙伴 {} 已被其他操作修改（版本 {}）",
                partner.partner_code, expected_version
            )));
        }
        Ok(())
    }

    async fn insert_partner_contact(&mut self, contact: &PartnerContact) -> Result<(), AppError> {
        sqlx::query(
            "INSERT INTO partner_contacts (id, tenant_id, partner_id, name, phone, email, role_title, is_primary) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(contact.id)
        .bind(contact.tenant_id)
        .bind(contact.partner_id)
        .bind(&contact.name)
        .bind(&contact.phone)
        .bind(&contact.email)
        .bind(&contact.role_title)
        .bind(contact.is_primary)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn delete_partner_contact(
        &mut self,
        tenant_id: Uuid,
        partner_id: Uuid,
        contact_id: Uuid,
    ) -> Result<(), AppError> {
        let result = sqlx::query(
            "DELETE FROM partner_contacts WHERE tenant_id = ? AND partner_id = ? AND id = ?",
        )
        .bind(tenant_id)
        .bind(partner_id)
        .bind(contact_id)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() == 0 {
            return Err(AppError::NotFound(format!("联系人 {contact_id}")));
        }
        Ok(())
    }

    async fn insert_user(&mut self, tenant_id: Uuid, user: &UserAccount) -> Result<(), AppError> {
        let now = OffsetDateTime::now_utc();
        sqlx::query("INSERT INTO user_accounts (id, login_name, display_name, password_hash, status, created_at) VALUES (?, ?, ?, ?, ?, ?)")
            .bind(user.id)
            .bind(&user.login_name)
            .bind(&user.display_name)
            .bind(&user.password_hash)
            .bind(user.status.as_code())
            .bind(now)
            .execute(&mut *self.tx)
            .await
            .map_err(db_err)?;
        sqlx::query("INSERT INTO tenant_users (tenant_id, user_id, status, joined_at) VALUES (?, ?, 'active', ?)")
            .bind(tenant_id)
            .bind(user.id)
            .bind(now)
            .execute(&mut *self.tx)
            .await
            .map_err(db_err)?;
        Ok(())
    }

    async fn upsert_role(&mut self, role: &Role) -> Result<Uuid, AppError> {
        let existing: Option<(Uuid,)> =
            sqlx::query_as("SELECT id FROM roles WHERE tenant_id = ? AND role_code = ?")
                .bind(role.tenant_id)
                .bind(&role.role_code)
                .fetch_optional(&mut *self.tx)
                .await
                .map_err(db_err)?;
        let role_id = if let Some((role_id,)) = existing {
            role_id
        } else {
            sqlx::query("INSERT INTO roles (id, tenant_id, role_code, role_name, version) VALUES (?, ?, ?, ?, 1)")
                .bind(role.id)
                .bind(role.tenant_id)
                .bind(&role.role_code)
                .bind(&role.role_name)
                .execute(&mut *self.tx)
                .await
                .map_err(db_err)?;
            for permission in &role.permissions {
                sqlx::query(
                    "INSERT OR IGNORE INTO role_permissions (role_id, permission) VALUES (?, ?)",
                )
                .bind(role.id)
                .bind(permission)
                .execute(&mut *self.tx)
                .await
                .map_err(db_err)?;
            }
            role.id
        };
        sync_builtin_role_authorization(&mut self.tx, role, role_id).await?;
        Ok(role_id)
    }

    async fn assign_role(
        &mut self,
        tenant_id: Uuid,
        user_id: Uuid,
        role_id: Uuid,
    ) -> Result<(), AppError> {
        let result = sqlx::query(
            "INSERT OR IGNORE INTO user_roles (tenant_id, user_id, role_id) \
             SELECT ?, ?, ? WHERE EXISTS (\
               SELECT 1 FROM roles WHERE tenant_id = ? AND id = ? AND deleted_at IS NULL\
             ) AND EXISTS (\
               SELECT 1 FROM tenant_users WHERE tenant_id = ? AND user_id = ?\
             )",
        )
        .bind(tenant_id)
        .bind(user_id)
        .bind(role_id)
        .bind(tenant_id)
        .bind(role_id)
        .bind(tenant_id)
        .bind(user_id)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() == 0 {
            let valid: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM roles WHERE tenant_id = ? AND id = ? AND deleted_at IS NULL) \
                 AND EXISTS(SELECT 1 FROM tenant_users WHERE tenant_id = ? AND user_id = ?)",
            )
            .bind(tenant_id)
            .bind(role_id)
            .bind(tenant_id)
            .bind(user_id)
            .fetch_one(&mut *self.tx)
            .await
            .map_err(db_err)?;
            if !valid {
                return Err(AppError::NotFound(
                    "用户或角色不存在或不属于当前账套".into(),
                ));
            }
        }
        Ok(())
    }

    async fn insert_session(
        &mut self,
        tenant_id: Uuid,
        user_id: Uuid,
        token_hash: &str,
        expires_at: OffsetDateTime,
        session_kind: SessionKind,
        device_name: Option<&str>,
    ) -> Result<Uuid, AppError> {
        let id = Uuid::now_v7();
        let result = sqlx::query(
            "INSERT INTO user_sessions (id, tenant_id, user_id, token_hash, created_at, expires_at, authz_version, session_kind, device_name) \
             SELECT ?, ?, ?, ?, ?, ?, authz_version, ?, ? FROM tenant_users WHERE tenant_id = ? AND user_id = ?",
        )
        .bind(id)
        .bind(tenant_id)
        .bind(user_id)
        .bind(token_hash)
        .bind(OffsetDateTime::now_utc())
        .bind(expires_at)
        .bind(session_kind.as_code())
        .bind(device_name)
        .bind(tenant_id)
        .bind(user_id)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() == 0 {
            return Err(AppError::NotFound("用户不属于当前账套".into()));
        }
        Ok(id)
    }

    async fn next_document_number(
        &mut self,
        tenant_id: Uuid,
        document_type: &str,
        prefix: &str,
    ) -> Result<String, AppError> {
        let now = OffsetDateTime::now_utc();
        let period_key = format!("{:04}{:02}", now.year(), u8::from(now.month()));
        // 原子自增：先插入（序列从 1 开始），再 +1，取自增前的值作为本次单号。
        sqlx::query("INSERT OR IGNORE INTO document_sequences (tenant_id, document_type, period_key, prefix, next_number) VALUES (?, ?, ?, ?, 1)")
            .bind(tenant_id)
            .bind(document_type)
            .bind(&period_key)
            .bind(prefix)
            .execute(&mut *self.tx)
            .await
            .map_err(db_err)?;
        sqlx::query("UPDATE document_sequences SET next_number = next_number + 1 WHERE tenant_id = ? AND document_type = ? AND period_key = ?")
            .bind(tenant_id)
            .bind(document_type)
            .bind(&period_key)
            .execute(&mut *self.tx)
            .await
            .map_err(db_err)?;
        let (next,): (i64,) = sqlx::query_as(
            "SELECT next_number - 1 FROM document_sequences WHERE tenant_id = ? AND document_type = ? AND period_key = ?",
        )
        .bind(tenant_id)
        .bind(document_type)
        .bind(&period_key)
        .fetch_one(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(format!("{prefix}-{period_key}-{next:06}"))
    }

    async fn insert_transfer_order(
        &mut self,
        order: &TransferOrder,
        lines: &[TransferOrderLine],
    ) -> Result<(), AppError> {
        sqlx::query(
            "INSERT INTO transfer_orders (id, tenant_id, organization_id, document_no, from_warehouse_id, to_warehouse_id, status, note, version, created_at, updated_at, shipped_at, received_at, closed_at, cancelled_at, difference_reason, difference_approved_by) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(order.id)
        .bind(order.tenant_id)
        .bind(order.organization_id)
        .bind(&order.document_no)
        .bind(order.from_warehouse_id)
        .bind(order.to_warehouse_id)
        .bind(order.status.as_code())
        .bind(&order.note)
        .bind(order.version)
        .bind(&order.created_at)
        .bind(&order.updated_at)
        .bind(&order.shipped_at)
        .bind(&order.received_at)
        .bind(&order.closed_at)
        .bind(&order.cancelled_at)
        .bind(&order.difference_reason)
        .bind(order.difference_approved_by)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        for line in lines {
            sqlx::query(
                "INSERT INTO transfer_order_lines (id, tenant_id, transfer_order_id, line_no, sku_id, sku_code_snapshot, base_unit_code, reel_id, lot_code, quality_status, planned_qty_e6, unit_cost_value_e6, shipped_qty_e6, received_qty_e6, difference_qty_e6, shipped_cost_value_e6, received_cost_value_e6, difference_cost_value_e6, blocked_qty_e6, version) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(line.id)
            .bind(line.tenant_id)
            .bind(line.transfer_order_id)
            .bind(line.line_no)
            .bind(line.sku_id)
            .bind(&line.sku_code_snapshot)
            .bind(&line.base_unit_code)
            .bind(line.reel_id)
            .bind(&line.lot_code)
            .bind(line.quality_status.as_code())
            .bind(to_e6(line.planned_qty)?)
            .bind(to_e6(line.unit_cost_value.value())?)
            .bind(to_e6(line.shipped_qty)?)
            .bind(to_e6(line.received_qty)?)
            .bind(to_e6(line.difference_qty)?)
            .bind(to_e6(line.shipped_cost_value.value())?)
            .bind(to_e6(line.received_cost_value.value())?)
            .bind(to_e6(line.difference_cost_value.value())?)
            .bind(to_e6(line.blocked_qty)?)
            .bind(line.version)
            .execute(&mut *self.tx)
            .await
            .map_err(db_err)?;
        }
        Ok(())
    }

    async fn insert_warehouse_zone(&mut self, zone: &WarehouseZone) -> Result<(), AppError> {
        zone.validate().map_err(invalid_data)?;
        let warehouse: Option<(Uuid,)> = sqlx::query_as(
            "SELECT id FROM warehouses WHERE tenant_id = ? AND organization_id = ? AND id = ?",
        )
        .bind(zone.tenant_id)
        .bind(zone.organization_id)
        .bind(zone.warehouse_id)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if warehouse.is_none() {
            return Err(AppError::NotFound(format!("仓库 {}", zone.warehouse_id)));
        }
        sqlx::query(
            "INSERT INTO warehouse_zones (id, tenant_id, organization_id, warehouse_id, code, name, \
             zone_type, is_active, created_at, updated_at, version) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(zone.id)
        .bind(zone.tenant_id)
        .bind(zone.organization_id)
        .bind(zone.warehouse_id)
        .bind(&zone.code)
        .bind(&zone.name)
        .bind(zone.zone_type.as_code())
        .bind(zone.is_active)
        .bind(timestamp_text(zone.created_at)?)
        .bind(timestamp_text(zone.updated_at)?)
        .bind(zone.version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn get_warehouse_zone(
        &mut self,
        tenant_id: Uuid,
        organization_id: OrganizationId,
        warehouse_id: Uuid,
        zone_id: WarehouseZoneId,
    ) -> Result<Option<WarehouseZone>, AppError> {
        let row: Option<WarehouseZoneRow> = sqlx::query_as(&format!(
            "{SELECT_WAREHOUSE_ZONE} WHERE tenant_id = ? AND organization_id = ? AND warehouse_id = ? AND id = ?"
        ))
        .bind(tenant_id)
        .bind(organization_id)
        .bind(warehouse_id)
        .bind(zone_id)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        row.map(WarehouseZoneRow::into_zone).transpose()
    }

    async fn find_warehouse_zone_for_update(
        &mut self,
        tenant_id: Uuid,
        organization_id: OrganizationId,
        warehouse_id: Uuid,
        zone_id: WarehouseZoneId,
    ) -> Result<Option<WarehouseZone>, AppError> {
        self.get_warehouse_zone(tenant_id, organization_id, warehouse_id, zone_id)
            .await
    }

    async fn update_warehouse_zone(
        &mut self,
        zone: &WarehouseZone,
        expected_version: i64,
    ) -> Result<(), AppError> {
        zone.validate().map_err(invalid_data)?;
        let result = sqlx::query(
            "UPDATE warehouse_zones SET name = ?, zone_type = ?, is_active = ?, updated_at = ?, \
             version = version + 1 WHERE tenant_id = ? AND organization_id = ? AND warehouse_id = ? \
             AND id = ? AND version = ?",
        )
        .bind(&zone.name)
        .bind(zone.zone_type.as_code())
        .bind(zone.is_active)
        .bind(timestamp_text(zone.updated_at)?)
        .bind(zone.tenant_id)
        .bind(zone.organization_id)
        .bind(zone.warehouse_id)
        .bind(zone.id)
        .bind(expected_version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() == 0 {
            return Err(AppError::Conflict(format!(
                "区域 {} 不存在或已被其他操作修改（版本 {expected_version}）",
                zone.id
            )));
        }
        Ok(())
    }

    async fn warehouse_zone_has_reels(
        &mut self,
        tenant_id: Uuid,
        organization_id: OrganizationId,
        warehouse_id: Uuid,
        zone_id: WarehouseZoneId,
    ) -> Result<bool, AppError> {
        let has_reels: Option<(bool,)> = sqlx::query_as(
            "SELECT EXISTS(SELECT 1 FROM warehouse_locations location JOIN cable_reels reel ON reel.location_id = location.id \
             WHERE location.tenant_id = ? AND location.organization_id = ? AND location.warehouse_id = ? \
             AND location.zone_id = ?)",
        )
        .bind(tenant_id)
        .bind(organization_id)
        .bind(warehouse_id)
        .bind(zone_id)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(has_reels.is_some_and(|(has_reels,)| has_reels))
    }

    async fn insert_warehouse_rack(&mut self, rack: &WarehouseRack) -> Result<(), AppError> {
        rack.validate().map_err(invalid_data)?;
        let warehouse: Option<(Uuid,)> = sqlx::query_as(
            "SELECT id FROM warehouses WHERE tenant_id = ? AND organization_id = ? AND id = ?",
        )
        .bind(rack.tenant_id)
        .bind(rack.organization_id)
        .bind(rack.warehouse_id)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if warehouse.is_none() {
            return Err(AppError::NotFound(format!("仓库 {}", rack.warehouse_id)));
        }
        let zone_id = rack.zone_id.ok_or_else(|| {
            AppError::Validation("新货架必须分配启用区域；无区域记录仅供旧数据读取".into())
        })?;
        let zone = self
            .get_warehouse_zone(
                rack.tenant_id,
                rack.organization_id,
                rack.warehouse_id,
                zone_id,
            )
            .await?
            .ok_or_else(|| AppError::NotFound(format!("区域 {zone_id}")))?;
        zone.validate_rack(rack).map_err(invalid_data)?;
        sqlx::query(
            "INSERT INTO warehouse_racks (id, tenant_id, organization_id, warehouse_id, zone_id, code, name, is_active) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(rack.id)
        .bind(rack.tenant_id)
        .bind(rack.organization_id)
        .bind(rack.warehouse_id)
        .bind(zone_id)
        .bind(&rack.code)
        .bind(&rack.name)
        .bind(rack.is_active)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn get_warehouse_rack(
        &mut self,
        tenant_id: Uuid,
        organization_id: OrganizationId,
        warehouse_id: Uuid,
        rack_id: Uuid,
    ) -> Result<Option<WarehouseRack>, AppError> {
        let row: Option<WarehouseRackRow> = sqlx::query_as(&format!(
            "{SELECT_WAREHOUSE_RACK} WHERE tenant_id = ? AND organization_id = ? AND warehouse_id = ? AND id = ?"
        ))
        .bind(tenant_id)
        .bind(organization_id)
        .bind(warehouse_id)
        .bind(rack_id)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        row.map(WarehouseRackRow::into_rack).transpose()
    }

    async fn insert_warehouse_location(
        &mut self,
        location: &WarehouseLocation,
    ) -> Result<(), AppError> {
        location.validate().map_err(invalid_data)?;
        let rack: Option<WarehouseRackRow> = sqlx::query_as(&format!(
            "{SELECT_WAREHOUSE_RACK} WHERE tenant_id = ? AND organization_id = ? AND warehouse_id = ? AND id = ?"
        ))
        .bind(location.tenant_id)
        .bind(location.organization_id)
        .bind(location.warehouse_id)
        .bind(location.rack_id)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        let rack = rack
            .ok_or_else(|| AppError::NotFound(format!("货架 {}", location.rack_id)))?
            .into_rack()?;
        location.validate_rack(&rack).map_err(invalid_data)?;
        let zone_id = location.zone_id.ok_or_else(|| {
            AppError::Validation("新库位必须分配启用区域；无区域记录仅供旧数据读取".into())
        })?;
        let zone = self
            .get_warehouse_zone(
                location.tenant_id,
                location.organization_id,
                location.warehouse_id,
                zone_id,
            )
            .await?
            .ok_or_else(|| AppError::NotFound(format!("区域 {zone_id}")))?;
        zone.validate_rack(&rack).map_err(invalid_data)?;
        location.validate_zone(&zone).map_err(invalid_data)?;
        if let Some(parent_id) = location.parent_id {
            let parent: Option<WarehouseLocationRow> = sqlx::query_as(&format!(
                "{SELECT_WAREHOUSE_LOCATION} WHERE tenant_id = ? AND organization_id = ? AND warehouse_id = ? AND id = ?"
            ))
            .bind(location.tenant_id)
            .bind(location.organization_id)
            .bind(location.warehouse_id)
            .bind(parent_id)
            .fetch_optional(&mut *self.tx)
            .await
            .map_err(db_err)?;
            let parent = parent
                .ok_or_else(|| AppError::NotFound(format!("父级库位 {parent_id}")))?
                .into_location()?;
            location
                .validate_parent(std::slice::from_ref(&parent))
                .map_err(invalid_data)?;
        }
        sqlx::query(
            "INSERT INTO warehouse_locations (id, tenant_id, organization_id, warehouse_id, rack_id, zone_id, parent_id, \
             code, name, location_type, picking_sequence, is_active) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(location.id)
        .bind(location.tenant_id)
        .bind(location.organization_id)
        .bind(location.warehouse_id)
        .bind(location.rack_id)
        .bind(location.zone_id)
        .bind(location.parent_id)
        .bind(&location.code)
        .bind(&location.name)
        .bind(&location.location_type)
        .bind(location.picking_sequence)
        .bind(location.is_active)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn get_warehouse_location(
        &mut self,
        tenant_id: Uuid,
        organization_id: OrganizationId,
        warehouse_id: Uuid,
        location_id: WarehouseLocationId,
    ) -> Result<Option<WarehouseLocation>, AppError> {
        let row: Option<WarehouseLocationRow> = sqlx::query_as(&format!(
            "{SELECT_WAREHOUSE_LOCATION} WHERE tenant_id = ? AND organization_id = ? AND warehouse_id = ? AND id = ?"
        ))
        .bind(tenant_id)
        .bind(organization_id)
        .bind(warehouse_id)
        .bind(location_id)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        row.map(WarehouseLocationRow::into_location).transpose()
    }

    async fn insert_reel_location_move(
        &mut self,
        movement: &ReelLocationMove,
    ) -> Result<(), AppError> {
        movement.validate().map_err(invalid_data)?;
        for location_id in [movement.from_location_id, movement.to_location_id] {
            let location = self
                .get_warehouse_location(
                    movement.tenant_id,
                    movement.organization_id,
                    movement.warehouse_id,
                    location_id,
                )
                .await?
                .ok_or_else(|| AppError::NotFound(format!("库位 {location_id}")))?;
            location.ensure_active().map_err(invalid_data)?;
            if let Some(zone_id) = location.zone_id {
                let zone = self
                    .get_warehouse_zone(
                        movement.tenant_id,
                        movement.organization_id,
                        movement.warehouse_id,
                        zone_id,
                    )
                    .await?
                    .ok_or_else(|| AppError::NotFound(format!("区域 {zone_id}")))?;
                location
                    .ensure_zone_active(Some(&zone))
                    .map_err(invalid_data)?;
            }
        }
        let source: Option<(Option<Uuid>,)> = sqlx::query_as(
            "SELECT reel.location_id FROM cable_reels reel \
             JOIN warehouses warehouse ON warehouse.id = reel.warehouse_id AND warehouse.tenant_id = reel.tenant_id \
             WHERE reel.tenant_id = ? AND warehouse.organization_id = ? AND reel.warehouse_id = ? AND reel.id = ?",
        )
        .bind(movement.tenant_id)
        .bind(movement.organization_id)
        .bind(movement.warehouse_id)
        .bind(movement.reel_id)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if source.and_then(|row| row.0) != Some(movement.from_location_id) {
            return Err(AppError::Validation("盘号当前库位与移库来源不一致".into()));
        }
        sqlx::query(
            "INSERT INTO reel_location_moves (id, tenant_id, organization_id, warehouse_id, document_no, reel_id, \
             from_location_id, to_location_id, reason, created_by, created_at, updated_at, status, posted_by, posted_at, version) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(movement.id)
        .bind(movement.tenant_id)
        .bind(movement.organization_id)
        .bind(movement.warehouse_id)
        .bind(&movement.document_no)
        .bind(movement.reel_id)
        .bind(movement.from_location_id)
        .bind(movement.to_location_id)
        .bind(&movement.reason)
        .bind(movement.created_by)
        .bind(movement.created_at)
        .bind(movement.updated_at)
        .bind(movement.status.as_code())
        .bind(movement.posted_by)
        .bind(movement.posted_at)
        .bind(movement.version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn find_reel_location_move_for_update(
        &mut self,
        tenant_id: Uuid,
        organization_id: OrganizationId,
        move_id: Uuid,
    ) -> Result<Option<ReelLocationMove>, AppError> {
        // BEGIN IMMEDIATE 已独占写事务；所有读取均使用当前事务连接。
        let row: Option<ReelLocationMoveRow> = sqlx::query_as(&format!(
            "{SELECT_REEL_LOCATION_MOVE} WHERE tenant_id = ? AND organization_id = ? AND id = ?"
        ))
        .bind(tenant_id)
        .bind(organization_id)
        .bind(move_id)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        row.map(ReelLocationMoveRow::into_move).transpose()
    }

    async fn update_reel_location_move(
        &mut self,
        movement: &ReelLocationMove,
        expected_version: i64,
    ) -> Result<(), AppError> {
        movement.validate().map_err(invalid_data)?;
        if movement.status != ReelLocationMoveStatus::Posted
            || expected_version.checked_add(1) != Some(movement.version)
        {
            return Err(AppError::Conflict("移库单只能按版本 CAS 过账".into()));
        }
        let result = sqlx::query(
            "UPDATE reel_location_moves SET status = ?, posted_by = ?, posted_at = ?, updated_at = ?, version = ? \
             WHERE tenant_id = ? AND organization_id = ? AND warehouse_id = ? AND id = ? AND status = 'draft' AND version = ?",
        )
        .bind(movement.status.as_code())
        .bind(movement.posted_by)
        .bind(movement.posted_at)
        .bind(movement.updated_at)
        .bind(movement.version)
        .bind(movement.tenant_id)
        .bind(movement.organization_id)
        .bind(movement.warehouse_id)
        .bind(movement.id)
        .bind(expected_version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() != 1 {
            return Err(AppError::Conflict(format!(
                "移库单 {} 已过账、版本过期或不属于当前组织/仓库",
                movement.document_no
            )));
        }
        Ok(())
    }

    async fn find_transfer_order_for_update(
        &mut self,
        tenant_id: Uuid,
        organization_id: Uuid,
        transfer_order_id: Uuid,
    ) -> Result<Option<(TransferOrder, Vec<TransferOrderLine>)>, AppError> {
        // SQLite BEGIN IMMEDIATE 已取得写锁；订单头查询必须留在当前事务连接。
        let row: Option<TransferOrderRow> = sqlx::query_as(&format!(
            "{SELECT_TRANSFER_ORDER} WHERE tenant_id = ? AND organization_id = ? AND id = ?"
        ))
        .bind(tenant_id)
        .bind(organization_id)
        .bind(transfer_order_id)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        let Some(row) = row else { return Ok(None) };
        let lines: Vec<TransferOrderLineRow> = sqlx::query_as(&format!(
            "{SELECT_TRANSFER_LINE} WHERE tenant_id = ? AND transfer_order_id = ? ORDER BY line_no"
        ))
        .bind(tenant_id)
        .bind(transfer_order_id)
        .fetch_all(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(Some((
            row.into_order()?,
            lines
                .into_iter()
                .map(TransferOrderLineRow::into_line)
                .collect::<Result<_, _>>()?,
        )))
    }

    async fn update_transfer_order(
        &mut self,
        order: &TransferOrder,
        expected_version: i64,
    ) -> Result<(), AppError> {
        let result = sqlx::query(
            "UPDATE transfer_orders SET status = ?, note = ?, version = ?, updated_at = ?, shipped_at = ?, received_at = ?, closed_at = ?, cancelled_at = ?, difference_reason = ?, difference_approved_by = ? \
             WHERE tenant_id = ? AND organization_id = ? AND id = ? AND version = ?",
        )
        .bind(order.status.as_code())
        .bind(&order.note)
        .bind(order.version)
        .bind(&order.updated_at)
        .bind(&order.shipped_at)
        .bind(&order.received_at)
        .bind(&order.closed_at)
        .bind(&order.cancelled_at)
        .bind(&order.difference_reason)
        .bind(order.difference_approved_by)
        .bind(order.tenant_id)
        .bind(order.organization_id)
        .bind(order.id)
        .bind(expected_version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() != 1 {
            return Err(AppError::Conflict(format!(
                "调拨单 {} 已被其他操作修改",
                order.document_no
            )));
        }
        Ok(())
    }

    async fn update_transfer_order_line(
        &mut self,
        line: &TransferOrderLine,
        expected_version: i64,
    ) -> Result<(), AppError> {
        let result = sqlx::query(
            "UPDATE transfer_order_lines SET lot_code = ?, quality_status = ?, shipped_qty_e6 = ?, received_qty_e6 = ?, difference_qty_e6 = ?, shipped_cost_value_e6 = ?, received_cost_value_e6 = ?, difference_cost_value_e6 = ?, blocked_qty_e6 = ?, version = ? \
             WHERE tenant_id = ? AND id = ? AND transfer_order_id = ? AND version = ?",
        )
        .bind(&line.lot_code)
        .bind(line.quality_status.as_code())
        .bind(to_e6(line.shipped_qty)?)
        .bind(to_e6(line.received_qty)?)
        .bind(to_e6(line.difference_qty)?)
        .bind(to_e6(line.shipped_cost_value.value())?)
        .bind(to_e6(line.received_cost_value.value())?)
        .bind(to_e6(line.difference_cost_value.value())?)
        .bind(to_e6(line.blocked_qty)?)
        .bind(line.version)
        .bind(line.tenant_id)
        .bind(line.id)
        .bind(line.transfer_order_id)
        .bind(expected_version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() != 1 {
            return Err(AppError::Conflict(format!(
                "调拨行 {} 已被其他操作修改",
                line.line_no
            )));
        }
        Ok(())
    }

    async fn get_sku(&mut self, tenant_id: Uuid, sku_id: Uuid) -> Result<Option<Sku>, AppError> {
        let row: Option<SkuRow> =
            sqlx::query_as(&format!("{SELECT_SKU} WHERE tenant_id = ? AND id = ?"))
                .bind(tenant_id)
                .bind(sku_id)
                .fetch_optional(&mut *self.tx)
                .await
                .map_err(db_err)?;
        match row {
            Some(row) => {
                let sku = row.into_sku()?;
                sku.ensure_active()
                    .map_err(|error| AppError::Validation(error.to_string()))?;
                Ok(Some(sku))
            }
            None => Ok(None),
        }
    }

    async fn lock_sku_for_update(
        &mut self,
        tenant_id: Uuid,
        sku_id: Uuid,
    ) -> Result<Option<Sku>, AppError> {
        // BEGIN IMMEDIATE 已独占写事务；维护锁必须能读取停用商品以便重新启用。
        let row: Option<SkuRow> =
            sqlx::query_as(&format!("{SELECT_SKU} WHERE tenant_id = ? AND id = ?"))
                .bind(tenant_id)
                .bind(sku_id)
                .fetch_optional(&mut *self.tx)
                .await
                .map_err(db_err)?;
        row.map(SkuRow::into_sku).transpose()
    }

    async fn update_sku(&mut self, sku: &Sku, expected_version: i64) -> Result<(), AppError> {
        if expected_version.checked_add(1) != Some(sku.version) {
            return Err(AppError::Conflict("SKU 更新版本必须推进 1".into()));
        }
        let result = sqlx::query(
            "UPDATE product_skus SET name = ?, specification = ?, reel_tracked = ?, status = ?, \
             min_stock_e6 = ?, safety_stock_e6 = ?, version = version + 1 \
             WHERE tenant_id = ? AND id = ? AND version = ?",
        )
        .bind(&sku.name)
        .bind(&sku.specification)
        .bind(sku.reel_tracked)
        .bind(sku.status.as_code())
        .bind(to_e6(sku.min_stock)?)
        .bind(to_e6(sku.safety_stock)?)
        .bind(sku.tenant_id)
        .bind(sku.id)
        .bind(expected_version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() != 1 {
            return Err(AppError::Conflict(format!(
                "商品 {} 版本冲突或不存在",
                sku.code
            )));
        }
        Ok(())
    }

    async fn get_stock_planning_input(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        warehouse_id: Uuid,
        sku_id: Uuid,
    ) -> Result<Option<StockPlanningInput>, AppError> {
        self.get_stock_planning_input_impl(tenant_id, organization_id, warehouse_id, sku_id)
            .await
    }

    async fn lock_stock_policy_for_update(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        warehouse_id: Uuid,
        sku_id: Uuid,
    ) -> Result<Option<StockPolicy>, AppError> {
        self.lock_stock_policy_for_update_impl(tenant_id, organization_id, warehouse_id, sku_id)
            .await
    }

    async fn insert_stock_policy(&mut self, policy: &StockPolicy) -> Result<(), AppError> {
        self.insert_stock_policy_impl(policy).await
    }

    async fn update_stock_policy(
        &mut self,
        policy: &StockPolicy,
        expected_version: i64,
    ) -> Result<(), AppError> {
        self.update_stock_policy_impl(policy, expected_version)
            .await
    }

    async fn find_stock_alert_for_update(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        warehouse_id: Uuid,
        sku_id: Uuid,
        episode_no: Option<i64>,
    ) -> Result<Option<StockAlert>, AppError> {
        self.find_stock_alert_for_update_impl(
            tenant_id,
            organization_id,
            warehouse_id,
            sku_id,
            episode_no,
        )
        .await
    }

    async fn insert_stock_alert(&mut self, alert: &StockAlert) -> Result<(), AppError> {
        self.insert_stock_alert_impl(alert).await
    }

    async fn update_stock_alert(
        &mut self,
        alert: &StockAlert,
        expected_episode_no: i64,
        expected_policy_version: i64,
    ) -> Result<(), AppError> {
        self.update_stock_alert_impl(alert, expected_episode_no, expected_policy_version)
            .await
    }

    async fn find_purchase_suggestion_for_update(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        warehouse_id: Uuid,
        sku_id: Uuid,
    ) -> Result<Option<PurchaseSuggestion>, AppError> {
        self.find_purchase_suggestion_for_update_impl(
            tenant_id,
            organization_id,
            warehouse_id,
            sku_id,
        )
        .await
    }

    async fn find_purchase_suggestion_by_id_for_update(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        suggestion_id: DocumentId,
    ) -> Result<Option<PurchaseSuggestion>, AppError> {
        self.find_purchase_suggestion_by_id_for_update_impl(
            tenant_id,
            organization_id,
            suggestion_id,
        )
        .await
    }

    async fn insert_purchase_suggestion(
        &mut self,
        suggestion: &PurchaseSuggestion,
    ) -> Result<(), AppError> {
        self.insert_purchase_suggestion_impl(suggestion).await
    }

    async fn update_purchase_suggestion(
        &mut self,
        suggestion: &PurchaseSuggestion,
        expected_version: i64,
    ) -> Result<(), AppError> {
        self.update_purchase_suggestion_impl(suggestion, expected_version)
            .await
    }

    async fn insert_purchase_request_draft(
        &mut self,
        draft: &PurchaseRequestDraft,
    ) -> Result<(), AppError> {
        self.insert_purchase_request_draft_impl(draft).await
    }

    async fn get_warehouse(
        &mut self,
        tenant_id: Uuid,
        organization_id: Uuid,
        warehouse_id: Uuid,
    ) -> Result<Option<Warehouse>, AppError> {
        let row: Option<WarehouseRow> = sqlx::query_as(
            "SELECT id, tenant_id, organization_id, code, name FROM warehouses \
             WHERE tenant_id = ? AND organization_id = ? AND id = ?",
        )
        .bind(tenant_id)
        .bind(organization_id)
        .bind(warehouse_id)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(row.map(|row| Warehouse {
            id: row.id,
            tenant_id: row.tenant_id,
            organization_id: row.organization_id,
            code: row.code,
            name: row.name,
        }))
    }

    async fn insert_reel(&mut self, reel: &CableReel) -> Result<(), AppError> {
        let now = OffsetDateTime::now_utc();
        sqlx::query(
            "INSERT INTO cable_reels (id, tenant_id, sku_id, warehouse_id, location_id, reel_code, lot_code, parent_reel_id, \
             original_length_e6, remaining_length_e6, reserved_length_e6, remaining_cost_value_e6, \
             quality_status, reel_status, version, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(reel.id)
        .bind(reel.tenant_id)
        .bind(reel.sku_id)
        .bind(reel.warehouse_id)
        .bind(reel.location_id)
        .bind(&reel.reel_code)
        .bind(&reel.lot_code)
        .bind(reel.parent_reel_id)
        .bind(to_e6(reel.original_length.value())?)
        .bind(to_e6(reel.remaining_length.value())?)
        .bind(to_e6(reel.reserved_length.value())?)
        .bind(to_e6(reel.remaining_cost_value.value())?)
        .bind(reel.quality_status.as_code())
        .bind(reel.status.as_code())
        .bind(reel.version)
        .bind(now)
        .bind(now)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn lock_reel(
        &mut self,
        tenant_id: Uuid,
        reel_id: Uuid,
    ) -> Result<Option<CableReel>, AppError> {
        // SQLite 的写事务已经锁住整个数据库，这里普通 SELECT 即可。
        let sql = format!("{SELECT_REEL} WHERE tenant_id = ? AND id = ?");
        let row: Option<ReelRow> = sqlx::query_as(&sql)
            .bind(tenant_id)
            .bind(reel_id)
            .fetch_optional(&mut *self.tx)
            .await
            .map_err(db_err)?;
        match row {
            Some(row) => Ok(Some(row.into_reel()?)),
            None => Ok(None),
        }
    }

    async fn update_reel(
        &mut self,
        reel: &CableReel,
        expected_version: i64,
    ) -> Result<(), AppError> {
        let result = sqlx::query(
            "UPDATE cable_reels SET warehouse_id = ?, location_id = ?, remaining_length_e6 = ?, reserved_length_e6 = ?, remaining_cost_value_e6 = ?, \
             quality_status = ?, reel_status = ?, version = ?, updated_at = ? \
             WHERE tenant_id = ? AND id = ? AND version = ?",
        )
        .bind(reel.warehouse_id)
        .bind(reel.location_id)
        .bind(to_e6(reel.remaining_length.value())?)
        .bind(to_e6(reel.reserved_length.value())?)
        .bind(to_e6(reel.remaining_cost_value.value())?)
        .bind(reel.quality_status.as_code())
        .bind(reel.status.as_code())
        .bind(reel.version)
        .bind(OffsetDateTime::now_utc())
        .bind(reel.tenant_id)
        .bind(reel.id)
        .bind(expected_version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;

        // 一行都没改到，说明版本号对不上：别人刚改过这盘。
        if result.rows_affected() != 1 {
            return Err(AppError::Conflict(format!(
                "盘号 {} 已被其他操作修改，请刷新后重试",
                reel.reel_code
            )));
        }
        Ok(())
    }

    async fn lock_balance(
        &mut self,
        key: &BalanceKey,
    ) -> Result<Option<InventoryBalance>, AppError> {
        let row: Option<BalanceRow> = sqlx::query_as(SELECT_BALANCE)
            .bind(key.tenant_id)
            .bind(key.dimension_key())
            .bind(key.is_in_transit())
            .fetch_optional(&mut *self.tx)
            .await
            .map_err(db_err)?;
        match row {
            Some(row) => Ok(Some(row.into_balance(key)?)),
            None => Ok(None),
        }
    }

    async fn lock_cost_layers(
        &mut self,
        tenant_id: Uuid,
        organization_id: Uuid,
        reel_id: Uuid,
    ) -> Result<(), AppError> {
        // 成本层由不可变库存流水构成；BEGIN IMMEDIATE 已锁住写集，按 ID 顺序读取以保持确定性。
        let _: Vec<(Uuid,)> = sqlx::query_as(
            "SELECT id FROM stock_ledger WHERE tenant_id = ? AND organization_id = ? AND reel_id = ? ORDER BY id",
        )
        .bind(tenant_id)
        .bind(organization_id)
        .bind(reel_id)
        .fetch_all(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn save_balance(&mut self, balance: &InventoryBalance) -> Result<(), AppError> {
        let key = &balance.key;
        // 没有这一行就插入，已经有就更新（UPSERT）。
        sqlx::query(
            "INSERT INTO inventory_balances (id, tenant_id, dimension_key, organization_id, warehouse_id, location_id, in_transit, sku_id, reel_id, \
             lot_code, quality_status, on_hand_e6, reserved_e6, blocked_e6, version, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 1, ?) \
             ON CONFLICT (tenant_id, dimension_key, in_transit) DO UPDATE SET \
             on_hand_e6 = excluded.on_hand_e6, reserved_e6 = excluded.reserved_e6, blocked_e6 = excluded.blocked_e6, \
             version = inventory_balances.version + 1, updated_at = excluded.updated_at",
        )
        .bind(Uuid::now_v7())
        .bind(key.tenant_id)
        .bind(key.dimension_key())
        .bind(key.organization_id)
        .bind((!key.is_in_transit()).then_some(key.warehouse_id))
        .bind(key.location_id)
        .bind(key.is_in_transit())
        .bind(key.sku_id)
        .bind(key.reel_id)
        .bind(&key.lot_code)
        .bind(&key.quality_status)
        .bind(to_e6(balance.on_hand)?)
        .bind(to_e6(balance.reserved)?)
        .bind(to_e6(balance.blocked)?)
        .bind(OffsetDateTime::now_utc())
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn append_ledger(&mut self, entry: &LedgerEntry) -> Result<(), AppError> {
        let key = &entry.key;
        sqlx::query(
            "INSERT INTO stock_ledger (id, tenant_id, organization_id, warehouse_id, location_id, in_transit, sku_id, reel_id, lot_code, quality_status, \
             source_document_type, source_document_id, line_no, event_type, quantity_delta_e6, base_unit_code, \
             cost_delta_e6, blocked_delta_e6, correlation_id, effective_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(entry.id)
        .bind(key.tenant_id)
        .bind(key.organization_id)
        .bind((!key.is_in_transit()).then_some(key.warehouse_id))
        .bind(key.location_id)
        .bind(key.is_in_transit())
        .bind(key.sku_id)
        .bind(key.reel_id)
        .bind(&key.lot_code)
        .bind(&key.quality_status)
        .bind(entry.source.doc_type.as_code())
        .bind(entry.source.doc_id)
        .bind(entry.line_no)
        .bind(entry.kind.as_code())
        .bind(to_e6(entry.quantity_delta)?)
        .bind(&entry.base_unit_code)
        .bind(to_e6(entry.cost_delta.value())?)
        .bind(to_e6(entry.blocked_delta)?)
        .bind(entry.correlation_id)
        .bind(entry.effective_at)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn insert_stock_reservation(
        &mut self,
        reservation: &StockReservation,
    ) -> Result<(), AppError> {
        reservation.validate().map_err(invalid_data)?;
        sqlx::query(
            "INSERT INTO stock_reservations (id, tenant_id, organization_id, source_document_id, \
             source_line_id, sku_id, warehouse_id, reel_id, reserved_qty_e6, fulfilled_qty_e6, \
             released_qty_e6, status, version, allocation_rule, algorithm_version, expires_at, \
             created_at, released_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(reservation.id)
        .bind(reservation.tenant_id)
        .bind(reservation.organization_id)
        .bind(reservation.source_document_id)
        .bind(reservation.source_line_id)
        .bind(reservation.sku_id)
        .bind(reservation.warehouse_id)
        .bind(reservation.reel_id)
        .bind(to_e6(reservation.reserved_qty)?)
        .bind(to_e6(reservation.fulfilled_qty)?)
        .bind(to_e6(reservation.released_qty)?)
        .bind(reservation.status.as_code())
        .bind(reservation.version)
        .bind(&reservation.allocation_rule)
        .bind(&reservation.algorithm_version)
        .bind(&reservation.expires_at)
        .bind(&reservation.created_at)
        .bind(&reservation.released_at)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn find_stock_reservation_for_update(
        &mut self,
        tenant_id: Uuid,
        reservation_id: Uuid,
    ) -> Result<Option<StockReservation>, AppError> {
        // BEGIN IMMEDIATE 已持有写锁，事务内读取即是可安全更新的最新版本。
        let sql = format!("{SELECT_STOCK_RESERVATION} WHERE tenant_id = ? AND id = ?");
        let row: Option<StockReservationRow> = sqlx::query_as(&sql)
            .bind(tenant_id)
            .bind(reservation_id)
            .fetch_optional(&mut *self.tx)
            .await
            .map_err(db_err)?;
        row.map(StockReservationRow::into_reservation).transpose()
    }

    async fn list_stock_reservations_in_transaction(
        &mut self,
        tenant_id: Uuid,
        order_id: Option<Uuid>,
    ) -> Result<Vec<StockReservation>, AppError> {
        let mut sql = format!("{SELECT_STOCK_RESERVATION} WHERE tenant_id = ?");
        if order_id.is_some() {
            sql.push_str(" AND source_document_id = ?");
        }
        sql.push_str(" ORDER BY created_at, id");
        let mut query = sqlx::query_as::<_, StockReservationRow>(&sql).bind(tenant_id);
        if let Some(order_id) = order_id {
            query = query.bind(order_id);
        }
        let rows = query.fetch_all(&mut *self.tx).await.map_err(db_err)?;
        rows.into_iter()
            .map(StockReservationRow::into_reservation)
            .collect()
    }

    async fn update_stock_reservation(
        &mut self,
        reservation: &StockReservation,
        expected_version: i64,
    ) -> Result<(), AppError> {
        reservation.validate().map_err(invalid_data)?;
        let result = sqlx::query(
            "UPDATE stock_reservations SET reserved_qty_e6 = ?, fulfilled_qty_e6 = ?, \
             released_qty_e6 = ?, status = ?, version = version + 1, allocation_rule = ?, \
             algorithm_version = ?, expires_at = ?, released_at = ? \
             WHERE tenant_id = ? AND id = ? AND version = ?",
        )
        .bind(to_e6(reservation.reserved_qty)?)
        .bind(to_e6(reservation.fulfilled_qty)?)
        .bind(to_e6(reservation.released_qty)?)
        .bind(reservation.status.as_code())
        .bind(&reservation.allocation_rule)
        .bind(&reservation.algorithm_version)
        .bind(&reservation.expires_at)
        .bind(&reservation.released_at)
        .bind(reservation.tenant_id)
        .bind(reservation.id)
        .bind(expected_version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() == 0 {
            return Err(AppError::Conflict(format!(
                "预留 {} 不存在或已被其他操作修改（版本 {expected_version}）",
                reservation.id
            )));
        }
        Ok(())
    }

    async fn find_picking_task_location(
        &mut self,
        tenant_id: Uuid,
        organization_id: Uuid,
        task_id: Uuid,
    ) -> Result<Option<(Uuid, Uuid)>, AppError> {
        find_picking_task_location_on(&mut self.tx, tenant_id, organization_id, task_id).await
    }

    async fn find_fulfillment_plan_for_update(
        &mut self,
        tenant_id: Uuid,
        organization_id: Uuid,
        plan_id: Uuid,
    ) -> Result<Option<FulfillmentPlanState>, AppError> {
        // BEGIN IMMEDIATE 已取得写锁，事务内读取即为可安全更新的最新版本。
        load_fulfillment_plan_state(&mut self.tx, tenant_id, organization_id, plan_id).await
    }

    async fn insert_fulfillment_plan(
        &mut self,
        plan: &FulfillmentPlan,
        lines: &[FulfillmentPlanLine],
    ) -> Result<(), AppError> {
        sqlx::query(
            "INSERT INTO fulfillment_plans (id, tenant_id, organization_id, sales_order_id, customer_id, \
             warehouse_id, document_no, status, allocation_rule, algorithm_version, created_by, \
             created_at, updated_at, allocated_at, completed_at, cancelled_at, cancellation_reason, version) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(plan.id)
        .bind(plan.tenant_id)
        .bind(plan.organization_id)
        .bind(plan.sales_order_id)
        .bind(plan.customer_id)
        .bind(plan.warehouse_id)
        .bind(&plan.document_no)
        .bind(plan.status.as_code())
        .bind(&plan.allocation_rule)
        .bind(&plan.algorithm_version)
        .bind(plan.created_by)
        .bind(&plan.created_at)
        .bind(&plan.updated_at)
        .bind(&plan.allocated_at)
        .bind(&plan.completed_at)
        .bind(&plan.cancelled_at)
        .bind(&plan.cancellation_reason)
        .bind(plan.version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        for line in lines {
            sqlx::query(
                "INSERT INTO fulfillment_plan_lines (id, tenant_id, organization_id, plan_id, line_no, \
                 sales_order_line_id, reservation_id, sku_id, warehouse_id, reel_id, lot_code, \
                 location_code, sku_code_snapshot, unit_code, planned_qty_e6, tolerance_e6, version) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(line.id)
            .bind(line.tenant_id)
            .bind(line.organization_id)
            .bind(line.plan_id)
            .bind(line.line_no)
            .bind(line.sales_order_line_id)
            .bind(line.reservation_id)
            .bind(line.sku_id)
            .bind(line.warehouse_id)
            .bind(line.reel_id)
            .bind(&line.lot_code)
            .bind(&line.location_code)
            .bind(&line.sku_code_snapshot)
            .bind(&line.unit_code)
            .bind(to_e6(line.planned_qty)?)
            .bind(to_e6(line.tolerance)?)
            .bind(line.version)
            .execute(&mut *self.tx)
            .await
            .map_err(db_err)?;
        }
        Ok(())
    }

    async fn update_fulfillment_plan(
        &mut self,
        plan: &FulfillmentPlan,
        expected_version: i64,
    ) -> Result<(), AppError> {
        let result = sqlx::query(
            "UPDATE fulfillment_plans SET status = ?, updated_at = ?, allocated_at = ?, \
             completed_at = ?, cancelled_at = ?, cancellation_reason = ?, version = ? \
             WHERE tenant_id = ? AND organization_id = ? AND id = ? AND version = ?",
        )
        .bind(plan.status.as_code())
        .bind(&plan.updated_at)
        .bind(&plan.allocated_at)
        .bind(&plan.completed_at)
        .bind(&plan.cancelled_at)
        .bind(&plan.cancellation_reason)
        .bind(plan.version)
        .bind(plan.tenant_id)
        .bind(plan.organization_id)
        .bind(plan.id)
        .bind(expected_version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() != 1 {
            return Err(AppError::Conflict(format!(
                "履约计划 {} 已被其他操作修改（版本 {expected_version}）",
                plan.document_no
            )));
        }
        Ok(())
    }

    async fn update_fulfillment_plan_line(
        &mut self,
        line: &FulfillmentPlanLine,
        expected_version: i64,
    ) -> Result<(), AppError> {
        let result = sqlx::query(
            "UPDATE fulfillment_plan_lines SET planned_qty_e6 = ?, tolerance_e6 = ?, version = ? \
             WHERE tenant_id = ? AND organization_id = ? AND id = ? AND plan_id = ? AND version = ?",
        )
        .bind(to_e6(line.planned_qty)?)
        .bind(to_e6(line.tolerance)?)
        .bind(line.version)
        .bind(line.tenant_id)
        .bind(line.organization_id)
        .bind(line.id)
        .bind(line.plan_id)
        .bind(expected_version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() != 1 {
            return Err(AppError::Conflict(format!(
                "履约计划行 {} 已被其他操作修改（版本 {expected_version}）",
                line.id
            )));
        }
        Ok(())
    }

    async fn insert_picking_task(&mut self, task: &PickingTask) -> Result<(), AppError> {
        sqlx::query(
            "INSERT INTO picking_tasks (id, tenant_id, organization_id, plan_id, plan_line_id, \
             status, assigned_to, picked_by, actual_qty_e6, carrier, tracking_no, review_snapshot_id, \
             reviewed_by, reviewed_at, review_rejection_reason, created_at, started_at, picked_at, \
             posted_at, version) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(task.id)
        .bind(task.tenant_id)
        .bind(task.organization_id)
        .bind(task.plan_id)
        .bind(task.plan_line_id)
        .bind(task.status.as_code())
        .bind(task.assigned_to)
        .bind(task.picked_by)
        .bind(task.actual_qty.map(to_e6).transpose()?)
        .bind(&task.carrier)
        .bind(&task.tracking_no)
        .bind(task.review_snapshot.as_ref().map(|snapshot| snapshot.id))
        .bind(task.reviewed_by)
        .bind(&task.reviewed_at)
        .bind(&task.review_rejection_reason)
        .bind(&task.created_at)
        .bind(&task.started_at)
        .bind(&task.picked_at)
        .bind(&task.posted_at)
        .bind(task.version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn update_picking_task(
        &mut self,
        task: &PickingTask,
        expected_version: i64,
    ) -> Result<(), AppError> {
        let snapshot_id = task.review_snapshot.as_ref().map(|snapshot| snapshot.id);
        let result = sqlx::query(
            "UPDATE picking_tasks SET status = ?, picked_by = ?, actual_qty_e6 = ?, carrier = ?, \
             tracking_no = ?, review_snapshot_id = ?, reviewed_by = ?, reviewed_at = ?, \
             review_rejection_reason = ?, started_at = ?, picked_at = ?, posted_at = ?, version = ? \
             WHERE tenant_id = ? AND organization_id = ? AND id = ? AND plan_id = ? AND plan_line_id = ? \
             AND version = ? AND status <> 'posted'",
        )
        .bind(task.status.as_code())
        .bind(task.picked_by)
        .bind(task.actual_qty.map(to_e6).transpose()?)
        .bind(&task.carrier)
        .bind(&task.tracking_no)
        .bind(snapshot_id)
        .bind(task.reviewed_by)
        .bind(&task.reviewed_at)
        .bind(&task.review_rejection_reason)
        .bind(&task.started_at)
        .bind(&task.picked_at)
        .bind(&task.posted_at)
        .bind(task.version)
        .bind(task.tenant_id)
        .bind(task.organization_id)
        .bind(task.id)
        .bind(task.plan_id)
        .bind(task.plan_line_id)
        .bind(expected_version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() != 1 {
            return Err(AppError::Conflict(format!(
                "拣货任务 {} 已被其他操作修改或已过账（版本 {expected_version}）",
                task.id
            )));
        }
        // 领域层的 invalidate_review 只改任务持有的当前快照；这里顺带把快照的
        // 结论/失效元数据落库，保证重新读取聚合时快照历史与任务指针一致。
        // 只更新可变列，触发器会拒绝任何不可变内容的写入。
        if let Some(snapshot) = task.review_snapshot.as_ref() {
            let result = sqlx::query(
                "UPDATE fulfillment_review_snapshots SET status = ?, reviewed_by = ?, reviewed_at = ?, \
                 invalidated_at = ?, invalidation_reason = ? \
                 WHERE tenant_id = ? AND organization_id = ? AND id = ? AND task_id = ?",
            )
            .bind(snapshot.status.as_code())
            .bind(snapshot.reviewed_by)
            .bind(&snapshot.reviewed_at)
            .bind(&snapshot.invalidated_at)
            .bind(&snapshot.invalidation_reason)
            .bind(snapshot.tenant_id)
            .bind(snapshot.organization_id)
            .bind(snapshot.id)
            .bind(snapshot.task_id)
            .execute(&mut *self.tx)
            .await
            .map_err(db_err)?;
            if result.rows_affected() != 1 {
                return Err(AppError::Storage("拣货任务引用的复核快照不存在".into()));
            }
        }
        Ok(())
    }

    async fn insert_pick_scan_event(&mut self, event: &PickScanEvent) -> Result<(), AppError> {
        let (result, mismatch) = match event.result {
            ScanResult::Matched => ("matched", None),
            ScanResult::Mismatch(mismatch) => ("mismatch", Some(scan_mismatch_as_code(mismatch))),
        };
        let content = serde_json::to_string(&event.content).map_err(invalid_data)?;
        sqlx::query(
            "INSERT INTO pick_scan_events (id, tenant_id, task_id, scan_key, content_json, \
             scanned_by, scanned_at, result, mismatch) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(event.id)
        .bind(event.tenant_id)
        .bind(event.task_id)
        .bind(&event.scan_key)
        .bind(content)
        .bind(event.scanned_by)
        .bind(&event.scanned_at)
        .bind(result)
        .bind(mismatch)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn list_pick_scan_events_in_transaction(
        &mut self,
        tenant_id: Uuid,
        task_id: Uuid,
    ) -> Result<Vec<PickScanEvent>, AppError> {
        load_pick_scan_events(&mut self.tx, tenant_id, task_id).await
    }

    async fn insert_review_snapshot(&mut self, snapshot: &ReviewSnapshot) -> Result<(), AppError> {
        sqlx::query(
            "INSERT INTO fulfillment_review_snapshots (id, tenant_id, organization_id, plan_id, \
             plan_line_id, task_id, revision, status, plan_version, plan_line_version, task_version, \
             actual_qty_e6, sales_order_id, sales_order_line_id, customer_id, document_no, \
             warehouse_id, sku_id, reel_id, lot_code, location_code, planned_qty_e6, tolerance_e6, \
             picked_by, carrier, tracking_no, captured_at, reviewed_by, reviewed_at, invalidated_at, \
             invalidation_reason) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(snapshot.id)
        .bind(snapshot.tenant_id)
        .bind(snapshot.organization_id)
        .bind(snapshot.plan_id)
        .bind(snapshot.plan_line_id)
        .bind(snapshot.task_id)
        .bind(snapshot.revision)
        .bind(snapshot.status.as_code())
        .bind(snapshot.plan_version)
        .bind(snapshot.plan_line_version)
        .bind(snapshot.task_version)
        .bind(to_e6(snapshot.actual_qty)?)
        .bind(snapshot.sales_order_id)
        .bind(snapshot.sales_order_line_id)
        .bind(snapshot.customer_id)
        .bind(&snapshot.document_no)
        .bind(snapshot.warehouse_id)
        .bind(snapshot.sku_id)
        .bind(snapshot.reel_id)
        .bind(&snapshot.lot_code)
        .bind(&snapshot.location_code)
        .bind(to_e6(snapshot.planned_qty)?)
        .bind(to_e6(snapshot.tolerance)?)
        .bind(snapshot.picked_by)
        .bind(&snapshot.carrier)
        .bind(&snapshot.tracking_no)
        .bind(&snapshot.captured_at)
        .bind(snapshot.reviewed_by)
        .bind(&snapshot.reviewed_at)
        .bind(&snapshot.invalidated_at)
        .bind(&snapshot.invalidation_reason)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn transition_review_snapshot(
        &mut self,
        snapshot: &ReviewSnapshot,
        expected_status: ReviewSnapshotStatus,
    ) -> Result<(), AppError> {
        let result = sqlx::query(
            "UPDATE fulfillment_review_snapshots SET status = ?, reviewed_by = ?, reviewed_at = ?, \
             invalidated_at = ?, invalidation_reason = ? \
             WHERE tenant_id = ? AND organization_id = ? AND id = ? AND task_id = ? AND status = ?",
        )
        .bind(snapshot.status.as_code())
        .bind(snapshot.reviewed_by)
        .bind(&snapshot.reviewed_at)
        .bind(&snapshot.invalidated_at)
        .bind(&snapshot.invalidation_reason)
        .bind(snapshot.tenant_id)
        .bind(snapshot.organization_id)
        .bind(snapshot.id)
        .bind(snapshot.task_id)
        .bind(expected_status.as_code())
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() != 1 {
            return Err(AppError::Conflict(format!(
                "复核快照 {} 状态已变化（期望 {}）",
                snapshot.id,
                expected_status.as_code()
            )));
        }
        Ok(())
    }

    async fn insert_fulfillment_delivery_line(
        &mut self,
        line: &FulfillmentDeliveryLine,
    ) -> Result<(), AppError> {
        sqlx::query(
            "INSERT INTO fulfillment_delivery_lines (id, tenant_id, organization_id, plan_id, \
             plan_line_id, task_id, sales_order_id, sales_order_line_id, sales_delivery_id, \
             sales_delivery_line_id, line_no, sku_id, warehouse_id, reel_id, lot_code, unit_code, \
             delivered_qty_e6, posted_at, version) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(line.id)
        .bind(line.tenant_id)
        .bind(line.organization_id)
        .bind(line.plan_id)
        .bind(line.plan_line_id)
        .bind(line.task_id)
        .bind(line.sales_order_id)
        .bind(line.sales_order_line_id)
        .bind(line.sales_delivery_id)
        .bind(line.sales_delivery_line_id)
        .bind(line.line_no)
        .bind(line.sku_id)
        .bind(line.warehouse_id)
        .bind(line.reel_id)
        .bind(&line.lot_code)
        .bind(&line.unit_code)
        .bind(to_e6(line.delivered_qty)?)
        .bind(&line.posted_at)
        .bind(line.version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn insert_quality_inspection(
        &mut self,
        inspection: &QualityInspection,
    ) -> Result<(), AppError> {
        sqlx::query(
            "INSERT INTO quality_inspections (id, tenant_id, organization_id, reel_id, status, reason, \
             submitted_by, submitted_at, decision_reason, scrap_disposition, approved_by, decided_at, version) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(inspection.id)
        .bind(inspection.tenant_id)
        .bind(inspection.organization_id)
        .bind(inspection.reel_id)
        .bind(inspection.status.as_code())
        .bind(&inspection.reason)
        .bind(inspection.submitted_by)
        .bind(inspection.submitted_at)
        .bind(&inspection.decision_reason)
        .bind(inspection.scrap_disposition.map(ScrapDisposition::as_code))
        .bind(inspection.approved_by)
        .bind(inspection.decided_at)
        .bind(inspection.version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn find_quality_inspection_for_update(
        &mut self,
        tenant_id: Uuid,
        organization_id: Uuid,
        inspection_id: Uuid,
    ) -> Result<Option<QualityInspection>, AppError> {
        // BEGIN IMMEDIATE 已持有写锁，事务内读取即为可安全更新的最新版本。
        let row: Option<QualityInspectionRow> = sqlx::query_as(
            "SELECT id, tenant_id, organization_id, reel_id, status, reason, submitted_by, submitted_at, \
             decision_reason, scrap_disposition, approved_by, decided_at, version FROM quality_inspections \
             WHERE tenant_id = ? AND organization_id = ? AND id = ?",
        )
        .bind(tenant_id)
        .bind(organization_id)
        .bind(inspection_id)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        row.map(QualityInspectionRow::into_inspection).transpose()
    }

    async fn list_quality_inspections_in_transaction(
        &mut self,
        tenant_id: Uuid,
        organization_id: Uuid,
        reel_id: Uuid,
    ) -> Result<Vec<QualityInspection>, AppError> {
        let rows: Vec<QualityInspectionRow> = sqlx::query_as(
            "SELECT id, tenant_id, organization_id, reel_id, status, reason, submitted_by, submitted_at, \
             decision_reason, scrap_disposition, approved_by, decided_at, version FROM quality_inspections \
             WHERE tenant_id = ? AND organization_id = ? AND reel_id = ? ORDER BY submitted_at, id",
        )
        .bind(tenant_id)
        .bind(organization_id)
        .bind(reel_id)
        .fetch_all(&mut *self.tx)
        .await
        .map_err(db_err)?;
        rows.into_iter()
            .map(QualityInspectionRow::into_inspection)
            .collect()
    }

    async fn transition_quality_inspection(
        &mut self,
        inspection: &QualityInspection,
        expected_status: QualityInspectionStatus,
        expected_version: i64,
    ) -> Result<(), AppError> {
        let result = sqlx::query(
            "UPDATE quality_inspections SET status = ?, decision_reason = ?, scrap_disposition = ?, approved_by = ?, decided_at = ?, version = ? \
             WHERE tenant_id = ? AND organization_id = ? AND id = ? AND status = ? AND version = ?",
        )
        .bind(inspection.status.as_code())
        .bind(&inspection.decision_reason)
        .bind(inspection.scrap_disposition.map(ScrapDisposition::as_code))
        .bind(inspection.approved_by)
        .bind(inspection.decided_at)
        .bind(inspection.version)
        .bind(inspection.tenant_id)
        .bind(inspection.organization_id)
        .bind(inspection.id)
        .bind(expected_status.as_code())
        .bind(expected_version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() != 1 {
            return Err(AppError::Conflict(format!(
                "质量检查 {} 状态或版本已变化（期望 {} / 版本 {expected_version}）",
                inspection.id,
                expected_status.as_code()
            )));
        }
        Ok(())
    }

    async fn append_reel_event(&mut self, event: &ReelEvent) -> Result<(), AppError> {
        sqlx::query(
            "INSERT INTO reel_events (id, tenant_id, reel_id, event_type, source_document_type, source_document_id, \
             length_delta_e6, loss_length_e6, reservation_id, reservation_delta_e6, blocked_delta_e6, \
             from_warehouse_id, to_warehouse_id, from_location_id, to_location_id, reason, actor_user_id, occurred_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(event.id)
        .bind(event.tenant_id)
        .bind(event.reel_id)
        .bind(&event.event_type)
        .bind(&event.source_document_type)
        .bind(event.source_document_id)
        .bind(to_e6(event.length_delta_m)?)
        .bind(to_e6(event.loss_length_m)?)
        .bind(event.reservation_id)
        .bind(to_e6(event.reservation_delta_m)?)
        .bind(to_e6(event.blocked_delta_m)?)
        .bind(event.from_warehouse_id)
        .bind(event.to_warehouse_id)
        .bind(event.from_location_id)
        .bind(event.to_location_id)
        .bind(&event.reason)
        .bind(event.actor_user_id)
        .bind(event.occurred_at)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn insert_print_job(&mut self, job: &PrintJob) -> Result<(), AppError> {
        let job_json = encode_print_job(job)?;
        sqlx::query(
            "INSERT INTO print_jobs (id, tenant_id, organization_id, source_type, source_id, source_version, \
             status, version, updated_at, job_json) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(job.id)
        .bind(job.snapshot().tenant_id)
        .bind(job.snapshot().organization_id)
        .bind(job.snapshot().document.source_type.as_code())
        .bind(job.snapshot().document.source_id)
        .bind(job.snapshot().document.source_version)
        .bind(job.status.as_code())
        .bind(job.version)
        .bind(job.updated_at.to_offset(time::UtcOffset::UTC))
        .bind(job_json)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn find_print_job_for_update(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        job_id: DocumentId,
    ) -> Result<Option<PrintJob>, AppError> {
        // BEGIN IMMEDIATE 已独占写事务，普通 SELECT 读取的就是可安全更新的当前行。
        let row: Option<PrintJobRow> = sqlx::query_as(&format!(
            "{SELECT_PRINT_JOB} WHERE tenant_id = ? AND organization_id = ? AND id = ?"
        ))
        .bind(tenant_id)
        .bind(organization_id)
        .bind(job_id)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        row.map(|row| row.into_print_job(tenant_id, organization_id, job_id, None, None))
            .transpose()
    }

    async fn update_print_job(
        &mut self,
        job: &PrintJob,
        expected_version: i64,
    ) -> Result<(), AppError> {
        let job_json = encode_print_job(job)?;
        let current = self
            .find_print_job_for_update(
                job.snapshot().tenant_id,
                job.snapshot().organization_id,
                job.id,
            )
            .await?
            .ok_or_else(|| AppError::Conflict(format!("打印任务 {} 不存在或已越界", job.id)))?;
        if job.snapshot() != current.snapshot() {
            return Err(AppError::Conflict(format!(
                "打印任务 {} 的来源和冻结快照不可修改",
                job.id
            )));
        }
        let result = sqlx::query(
            "UPDATE print_jobs SET status = ?, version = ?, updated_at = ?, job_json = ? \
             WHERE tenant_id = ? AND organization_id = ? AND id = ? AND version = ?",
        )
        .bind(job.status.as_code())
        .bind(job.version)
        .bind(job.updated_at.to_offset(time::UtcOffset::UTC))
        .bind(job_json)
        .bind(job.snapshot().tenant_id)
        .bind(job.snapshot().organization_id)
        .bind(job.id)
        .bind(expected_version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() != 1 {
            return Err(AppError::Conflict(format!(
                "打印任务 {} 已被其他操作修改（期望版本 {expected_version}）",
                job.id
            )));
        }
        Ok(())
    }

    async fn append_audit(&mut self, event: &AuditEvent) -> Result<(), AppError> {
        sqlx::query(
            "INSERT INTO audit_events (id, tenant_id, actor_user_id, action, target_type, target_id, detail_json, occurred_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(event.id)
        .bind(event.tenant_id)
        .bind(event.actor_user_id)
        .bind(&event.action)
        .bind(&event.target_type)
        .bind(event.target_id)
        .bind(event.detail.to_string())
        .bind(event.occurred_at)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn append_outbox(&mut self, event: &OutboxEvent) -> Result<(), AppError> {
        sqlx::query("INSERT INTO outbox_events (id, tenant_id, event_type, payload_json, created_at) VALUES (?, ?, ?, ?, ?)")
            .bind(event.id)
            .bind(event.tenant_id)
            .bind(&event.event_type)
            .bind(event.payload.to_string())
            .bind(event.created_at)
            .execute(&mut *self.tx)
            .await
            .map_err(db_err)?;
        Ok(())
    }

    async fn insert_purchase_order(
        &mut self,
        order: &PurchaseOrder,
        lines: &[PurchaseOrderLine],
    ) -> Result<(), AppError> {
        let now = OffsetDateTime::now_utc();
        sqlx::query(
            "INSERT INTO purchase_orders (id, tenant_id, organization_id, document_no, supplier_id, warehouse_id, document_date, status, note, version, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(order.id)
        .bind(order.tenant_id)
        .bind(order.organization_id)
        .bind(&order.document_no)
        .bind(order.supplier_id)
        .bind(order.warehouse_id)
        .bind(&order.document_date)
        .bind(order.status.as_code())
        .bind(&order.note)
        .bind(order.version)
        .bind(now)
        .bind(now)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        for line in lines {
            sqlx::query(
                "INSERT INTO purchase_order_lines (id, tenant_id, purchase_order_id, line_no, sku_id, sku_code_snapshot, name_snapshot, base_unit_code, reel_count, expected_length_m_e6, unit_cost_e6, received_reels) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(line.id)
            .bind(line.tenant_id)
            .bind(line.purchase_order_id)
            .bind(line.line_no)
            .bind(line.sku_id)
            .bind(&line.sku_code_snapshot)
            .bind(&line.name_snapshot)
            .bind(&line.base_unit_code)
            .bind(line.reel_count as i64)
            .bind(to_e6(line.expected_length.value())?)
            .bind(to_e6(line.unit_cost.value())?)
            .bind(line.received_reels as i64)
            .execute(&mut *self.tx)
            .await
            .map_err(db_err)?;
        }
        Ok(())
    }

    async fn find_purchase_order_for_update(
        &mut self,
        tenant_id: Uuid,
        order_id: Uuid,
    ) -> Result<Option<(PurchaseOrder, Vec<PurchaseOrderLine>)>, AppError> {
        // SQLite 写事务使用 BEGIN IMMEDIATE，已持有写锁；订单头与行在事务内读取即可。
        let order_row: Option<PurchaseOrderRow> = sqlx::query_as(
            "SELECT id, tenant_id, organization_id, document_no, supplier_id, warehouse_id, document_date, status, note, version FROM purchase_orders WHERE tenant_id = ? AND id = ?",
        )
        .bind(tenant_id)
        .bind(order_id)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        let Some(order_row) = order_row else {
            return Ok(None);
        };
        let line_rows: Vec<PurchaseOrderLineRow> = sqlx::query_as(
            "SELECT id, tenant_id, purchase_order_id, line_no, sku_id, sku_code_snapshot, name_snapshot, base_unit_code, reel_count, expected_length_m_e6, unit_cost_e6, received_reels FROM purchase_order_lines WHERE tenant_id = ? AND purchase_order_id = ? ORDER BY line_no",
        )
        .bind(tenant_id)
        .bind(order_id)
        .fetch_all(&mut *self.tx)
        .await
        .map_err(db_err)?;
        let lines = line_rows
            .into_iter()
            .map(PurchaseOrderLineRow::into_line)
            .collect::<Result<_, _>>()?;
        Ok(Some((order_row.into_order()?, lines)))
    }

    async fn update_purchase_order_status(
        &mut self,
        order: &PurchaseOrder,
        expected_version: i64,
    ) -> Result<(), AppError> {
        let result = sqlx::query(
            "UPDATE purchase_orders SET status = ?, version = version + 1, updated_at = ? WHERE tenant_id = ? AND id = ? AND version = ?",
        )
        .bind(order.status.as_code())
        .bind(OffsetDateTime::now_utc())
        .bind(order.tenant_id)
        .bind(order.id)
        .bind(expected_version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() == 0 {
            return Err(AppError::Conflict(format!(
                "采购订单 {} 已被其他操作修改（版本 {}）",
                order.document_no, expected_version
            )));
        }
        Ok(())
    }

    async fn update_purchase_order_line_received(
        &mut self,
        tenant_id: Uuid,
        line_id: Uuid,
        received_reels_delta: u32,
        expected_received_reels: u32,
    ) -> Result<(), AppError> {
        let result = sqlx::query(
            "UPDATE purchase_order_lines SET received_reels = received_reels + ? \
             WHERE tenant_id = ? AND id = ? AND received_reels = ? \
             AND received_reels + ? <= reel_count",
        )
        .bind(received_reels_delta as i64)
        .bind(tenant_id)
        .bind(line_id)
        .bind(expected_received_reels as i64)
        .bind(received_reels_delta as i64)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() == 0 {
            return Err(AppError::Conflict(format!(
                "采购订单行 {line_id} 已收盘数变化或本次收货超量"
            )));
        }
        Ok(())
    }

    async fn insert_goods_receipt(
        &mut self,
        receipt: &GoodsReceipt,
        lines: &[GoodsReceiptLine],
    ) -> Result<(), AppError> {
        sqlx::query(
            "INSERT INTO goods_receipts (id, tenant_id, organization_id, document_no, purchase_order_id, supplier_id, warehouse_id, status, note, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(receipt.id)
        .bind(receipt.tenant_id)
        .bind(receipt.organization_id)
        .bind(&receipt.document_no)
        .bind(receipt.purchase_order_id)
        .bind(receipt.supplier_id)
        .bind(receipt.warehouse_id)
        .bind(receipt.status.as_code())
        .bind(&receipt.note)
        .bind(OffsetDateTime::now_utc())
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        for line in lines {
            sqlx::query(
                "INSERT INTO goods_receipt_lines (id, tenant_id, goods_receipt_id, line_no, purchase_order_line_id, sku_id, reel_code, lot_code, received_length_m_e6, cost_value_e6, quality_status) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(line.id)
            .bind(line.tenant_id)
            .bind(line.goods_receipt_id)
            .bind(line.line_no)
            .bind(line.purchase_order_line_id)
            .bind(line.sku_id)
            .bind(&line.reel_code)
            .bind(&line.lot_code)
            .bind(to_e6(line.received_length.value())?)
            .bind(to_e6(line.cost_value.value())?)
            .bind(line.quality_status.as_code())
            .execute(&mut *self.tx)
            .await
            .map_err(db_err)?;
        }
        Ok(())
    }

    async fn find_goods_receipt_for_update(
        &mut self,
        tenant_id: Uuid,
        receipt_id: Uuid,
    ) -> Result<Option<(GoodsReceipt, Vec<GoodsReceiptLine>, i64)>, AppError> {
        // SQLite 的 BEGIN IMMEDIATE 已锁住所有写操作，这里读取的就是事务内最新版本。
        let receipt_row: Option<GoodsReceiptRow> = sqlx::query_as(
            "SELECT id, tenant_id, organization_id, document_no, purchase_order_id, supplier_id, warehouse_id, status, note, version, created_at FROM goods_receipts WHERE tenant_id = ? AND id = ?",
        )
        .bind(tenant_id)
        .bind(receipt_id)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        let Some(receipt_row) = receipt_row else {
            return Ok(None);
        };
        let line_rows: Vec<GoodsReceiptLineRow> = sqlx::query_as(
            "SELECT id, tenant_id, goods_receipt_id, line_no, purchase_order_line_id, sku_id, reel_code, lot_code, received_length_m_e6, cost_value_e6, quality_status FROM goods_receipt_lines WHERE tenant_id = ? AND goods_receipt_id = ? ORDER BY line_no",
        )
        .bind(tenant_id)
        .bind(receipt_id)
        .fetch_all(&mut *self.tx)
        .await
        .map_err(db_err)?;
        let lines = line_rows
            .into_iter()
            .map(GoodsReceiptLineRow::into_line)
            .collect::<Result<_, _>>()?;
        let version = receipt_row.version;
        Ok(Some((receipt_row.into_receipt()?, lines, version)))
    }

    async fn mark_goods_receipt_posted(
        &mut self,
        tenant_id: Uuid,
        receipt_id: Uuid,
        expected_version: i64,
    ) -> Result<(), AppError> {
        let result = sqlx::query("UPDATE goods_receipts SET status = 'posted', posted_at = ?, version = version + 1 WHERE tenant_id = ? AND id = ? AND status = 'draft' AND version = ?")
            .bind(OffsetDateTime::now_utc())
            .bind(tenant_id)
            .bind(receipt_id)
            .bind(expected_version)
            .execute(&mut *self.tx)
            .await
            .map_err(db_err)?;
        if result.rows_affected() == 0 {
            return Err(AppError::Conflict(format!(
                "收货单 {receipt_id} 状态或版本已变化（版本 {expected_version}）"
            )));
        }
        Ok(())
    }

    async fn insert_purchase_return(
        &mut self,
        document: &PurchaseReturn,
        lines: &[PurchaseReturnLine],
    ) -> Result<(), AppError> {
        let now = OffsetDateTime::now_utc();
        sqlx::query(
            "INSERT INTO purchase_returns (id, tenant_id, organization_id, document_no, supplier_id, warehouse_id, document_date, status, note, version, approved_at, posted_at, cancelled_at, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(document.id)
        .bind(document.tenant_id)
        .bind(document.organization_id)
        .bind(&document.document_no)
        .bind(document.supplier_id)
        .bind(document.warehouse_id)
        .bind(&document.document_date)
        .bind(document.status.as_code())
        .bind(&document.note)
        .bind(document.version)
        .bind(document.approved_at)
        .bind(document.posted_at)
        .bind(document.cancelled_at)
        .bind(now)
        .bind(now)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        for line in lines {
            sqlx::query(
                "INSERT INTO purchase_return_lines (id, tenant_id, purchase_return_id, line_no, receipt_line_id, sku_id, warehouse_id, reel_id, reel_code_snapshot, lot_code, return_qty_e6, unit_cost_e6, cost_value_e6, quality_status, reason) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(line.id)
            .bind(line.tenant_id)
            .bind(line.purchase_return_id)
            .bind(line.line_no)
            .bind(line.receipt_line_id)
            .bind(line.sku_id)
            .bind(line.warehouse_id)
            .bind(line.reel_id)
            .bind(&line.reel_code_snapshot)
            .bind(&line.lot_code)
            .bind(to_e6(line.return_qty.value())?)
            .bind(to_e6(line.unit_cost.value())?)
            .bind(to_e6(line.cost_value.value())?)
            .bind(line.quality_status.as_code())
            .bind(&line.reason)
            .execute(&mut *self.tx)
            .await
            .map_err(db_err)?;
        }
        Ok(())
    }

    async fn find_purchase_return_for_update(
        &mut self,
        tenant_id: Uuid,
        return_id: Uuid,
    ) -> Result<Option<(PurchaseReturn, Vec<PurchaseReturnLine>, i64)>, AppError> {
        let row: Option<PurchaseReturnRow> = sqlx::query_as(
            "SELECT id, tenant_id, organization_id, document_no, supplier_id, warehouse_id, document_date, status, note, version, approved_at, posted_at, cancelled_at FROM purchase_returns WHERE tenant_id = ? AND id = ?",
        )
        .bind(tenant_id)
        .bind(return_id)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        let Some(row) = row else {
            return Ok(None);
        };
        let line_rows: Vec<PurchaseReturnLineRow> = sqlx::query_as(
            "SELECT id, tenant_id, purchase_return_id, line_no, receipt_line_id, sku_id, warehouse_id, reel_id, reel_code_snapshot, lot_code, return_qty_e6, unit_cost_e6, cost_value_e6, quality_status, reason FROM purchase_return_lines WHERE tenant_id = ? AND purchase_return_id = ? ORDER BY line_no",
        )
        .bind(tenant_id)
        .bind(return_id)
        .fetch_all(&mut *self.tx)
        .await
        .map_err(db_err)?;
        let version = row.version;
        let lines = line_rows
            .into_iter()
            .map(PurchaseReturnLineRow::into_line)
            .collect::<Result<_, _>>()?;
        Ok(Some((row.into_document()?, lines, version)))
    }

    async fn update_purchase_return(
        &mut self,
        document: &PurchaseReturn,
        lines: &[PurchaseReturnLine],
        expected_version: i64,
    ) -> Result<(), AppError> {
        let result = sqlx::query(
            "UPDATE purchase_returns SET note = ?, version = ?, updated_at = ? WHERE tenant_id = ? AND id = ? AND status = 'draft' AND version = ?",
        )
        .bind(&document.note)
        .bind(document.version)
        .bind(OffsetDateTime::now_utc())
        .bind(document.tenant_id)
        .bind(document.id)
        .bind(expected_version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() != 1 {
            return Err(AppError::Conflict(format!(
                "采购退货单 {} 已不可编辑或版本已变化（版本 {expected_version}）",
                document.id
            )));
        }
        sqlx::query(
            "DELETE FROM purchase_return_lines WHERE tenant_id = ? AND purchase_return_id = ?",
        )
        .bind(document.tenant_id)
        .bind(document.id)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        for line in lines {
            sqlx::query(
                "INSERT INTO purchase_return_lines (id, tenant_id, purchase_return_id, line_no, receipt_line_id, sku_id, warehouse_id, reel_id, reel_code_snapshot, lot_code, return_qty_e6, unit_cost_e6, cost_value_e6, quality_status, reason) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(line.id)
            .bind(line.tenant_id)
            .bind(line.purchase_return_id)
            .bind(line.line_no)
            .bind(line.receipt_line_id)
            .bind(line.sku_id)
            .bind(line.warehouse_id)
            .bind(line.reel_id)
            .bind(&line.reel_code_snapshot)
            .bind(&line.lot_code)
            .bind(to_e6(line.return_qty.value())?)
            .bind(to_e6(line.unit_cost.value())?)
            .bind(to_e6(line.cost_value.value())?)
            .bind(line.quality_status.as_code())
            .bind(&line.reason)
            .execute(&mut *self.tx)
            .await
            .map_err(db_err)?;
        }
        Ok(())
    }

    async fn transition_purchase_return(
        &mut self,
        document: &PurchaseReturn,
        expected_status: PurchaseReturnStatus,
        expected_version: i64,
    ) -> Result<(), AppError> {
        let result = sqlx::query(
            "UPDATE purchase_returns SET status = ?, approved_at = ?, posted_at = ?, cancelled_at = ?, version = ?, updated_at = ? WHERE tenant_id = ? AND id = ? AND status = ? AND version = ?",
        )
        .bind(document.status.as_code())
        .bind(document.approved_at)
        .bind(document.posted_at)
        .bind(document.cancelled_at)
        .bind(document.version)
        .bind(OffsetDateTime::now_utc())
        .bind(document.tenant_id)
        .bind(document.id)
        .bind(expected_status.as_code())
        .bind(expected_version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() != 1 {
            return Err(AppError::Conflict(format!(
                "采购退货单 {} 状态或版本已变化（期望 {} / 版本 {expected_version}）",
                document.id,
                expected_status.as_code()
            )));
        }
        Ok(())
    }

    async fn update_purchase_return_line_cost(
        &mut self,
        tenant_id: Uuid,
        return_line_id: Uuid,
        cost_value: Money,
    ) -> Result<(), AppError> {
        let result = sqlx::query(
            "UPDATE purchase_return_lines SET cost_value_e6 = ? WHERE tenant_id = ? AND id = ?",
        )
        .bind(to_e6(cost_value.value())?)
        .bind(tenant_id)
        .bind(return_line_id)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() != 1 {
            return Err(AppError::Conflict(format!(
                "采购退货行 {return_line_id} 不存在"
            )));
        }
        Ok(())
    }

    async fn lock_purchase_return_source_line(
        &mut self,
        tenant_id: Uuid,
        receipt_line_id: Uuid,
    ) -> Result<Option<PurchaseReturnSourceLine>, AppError> {
        let row: Option<PurchaseReturnSourceRow> = sqlx::query_as(
            "SELECT gr.id AS receipt_id, l.id AS receipt_line_id, l.line_no AS receipt_line_no, l.tenant_id AS tenant_id, gr.organization_id, gr.warehouse_id, gr.supplier_id, l.sku_id, s.base_unit_code, s.reel_tracked, l.reel_code, l.lot_code, l.received_length_m_e6, l.returned_qty_e6, l.cost_value_e6, l.returned_cost_e6, l.quality_status FROM goods_receipt_lines l JOIN goods_receipts gr ON gr.tenant_id = l.tenant_id AND gr.id = l.goods_receipt_id JOIN product_skus s ON s.tenant_id = l.tenant_id AND s.id = l.sku_id WHERE l.tenant_id = ? AND l.id = ? AND gr.status = 'posted'",
        )
        .bind(tenant_id)
        .bind(receipt_line_id)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(row.map(PurchaseReturnSourceRow::into_source).transpose()?)
    }

    async fn update_goods_receipt_line_returned(
        &mut self,
        tenant_id: Uuid,
        receipt_line_id: Uuid,
        returned_qty_delta: Decimal,
        returned_cost_delta: Money,
        expected_returned_qty: Decimal,
        expected_returned_cost: Decimal,
    ) -> Result<(), AppError> {
        let result = sqlx::query(
            "UPDATE goods_receipt_lines SET returned_qty_e6 = returned_qty_e6 + ?, returned_cost_e6 = returned_cost_e6 + ? WHERE tenant_id = ? AND id = ? AND returned_qty_e6 = ? AND returned_cost_e6 = ? AND returned_qty_e6 + ? <= received_length_m_e6 AND returned_cost_e6 + ? <= cost_value_e6",
        )
        .bind(to_e6(returned_qty_delta)?)
        .bind(to_e6(returned_cost_delta.value())?)
        .bind(tenant_id)
        .bind(receipt_line_id)
        .bind(to_e6(expected_returned_qty)?)
        .bind(to_e6(expected_returned_cost)?)
        .bind(to_e6(returned_qty_delta)?)
        .bind(to_e6(returned_cost_delta.value())?)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() != 1 {
            return Err(AppError::Conflict(format!(
                "原收货行 {receipt_line_id} 累计退货量/成本已变化或本次退货超量"
            )));
        }
        Ok(())
    }

    async fn insert_finance_document(
        &mut self,
        document: &FinanceDocument,
    ) -> Result<(), AppError> {
        sqlx::query(
            "INSERT INTO finance_documents (id, tenant_id, organization_id, document_no, direction, partner_id, source_document_type, source_document_id, amount_e6, settled_amount_e6, status, due_date, version, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(document.id)
        .bind(document.tenant_id)
        .bind(document.organization_id)
        .bind(&document.document_no)
        .bind(document.direction.as_code())
        .bind(document.partner_id)
        .bind(&document.source_document_type)
        .bind(document.source_document_id)
        .bind(to_e6(document.amount.value())?)
        .bind(to_e6(document.settled_amount.value())?)
        .bind(document.status.as_code())
        .bind(&document.due_date)
        .bind(document.version)
        .bind(OffsetDateTime::now_utc())
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn insert_sales_delivery(
        &mut self,
        delivery: &SalesDelivery,
        lines: &[SalesDeliveryLine],
    ) -> Result<(), AppError> {
        sqlx::query(
            "INSERT INTO sales_deliveries (id, tenant_id, organization_id, sales_order_id, document_no, customer_id, warehouse_id, delivered_at, idempotency_key) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(delivery.id)
        .bind(delivery.tenant_id)
        .bind(delivery.organization_id)
        .bind(delivery.sales_order_id)
        .bind(&delivery.document_no)
        .bind(delivery.customer_id)
        .bind(delivery.warehouse_id)
        .bind(&delivery.delivered_at)
        .bind(&delivery.idempotency_key)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        for line in lines {
            sqlx::query(
                "INSERT INTO sales_delivery_lines (id, tenant_id, delivery_id, sales_order_id, sales_order_line_id, line_no, sku_id, warehouse_id, reel_id, lot_code, delivered_qty_e6, loss_qty_e6, unit_cost_e6, cost_amount_e6, unit_price_e6, sales_amount_e6, quality_status, source_ledger_line_no, receivable_document_id, returned_qty_e6, returned_cost_e6, returned_credit_e6) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(line.id)
            .bind(line.tenant_id)
            .bind(line.delivery_id)
            .bind(line.sales_order_id)
            .bind(line.sales_order_line_id)
            .bind(line.line_no)
            .bind(line.sku_id)
            .bind(line.warehouse_id)
            .bind(line.reel_id)
            .bind(&line.lot_code)
            .bind(to_e6(line.delivered_qty.value())?)
            .bind(to_e6(line.loss_qty.value())?)
            .bind(to_e6(line.unit_cost.value())?)
            .bind(to_e6(line.cost_amount.value())?)
            .bind(to_e6(line.unit_price.value())?)
            .bind(to_e6(line.sales_amount.value())?)
            .bind(&line.quality_status)
            .bind(line.source_ledger_line_no)
            .bind(line.receivable_document_id)
            .bind(to_e6(line.returned_qty.value())?)
            .bind(to_e6(line.returned_cost.value())?)
            .bind(to_e6(line.returned_credit.value())?)
            .execute(&mut *self.tx)
            .await
            .map_err(db_err)?;
        }
        Ok(())
    }

    async fn lock_sales_delivery_line(
        &mut self,
        tenant_id: Uuid,
        organization_id: Uuid,
        warehouse_id: Uuid,
        delivery_line_id: Uuid,
    ) -> Result<Option<SalesDeliveryLine>, AppError> {
        // BEGIN IMMEDIATE 已独占写事务，这里按租户/组织/仓库读取真实交付快照。
        let row: Option<SalesDeliveryLineRow> = sqlx::query_as(
            "SELECT l.id, l.tenant_id, l.delivery_id, l.sales_order_id, l.sales_order_line_id, l.line_no, l.sku_id, l.warehouse_id, l.reel_id, l.lot_code, l.delivered_qty_e6, l.loss_qty_e6, l.unit_cost_e6, l.cost_amount_e6, l.unit_price_e6, l.sales_amount_e6, l.quality_status, l.source_ledger_line_no, l.receivable_document_id, l.returned_qty_e6, l.returned_cost_e6, l.returned_credit_e6 FROM sales_delivery_lines l JOIN sales_deliveries d ON d.id = l.delivery_id AND d.tenant_id = l.tenant_id WHERE l.tenant_id = ? AND d.organization_id = ? AND l.warehouse_id = ? AND l.id = ?",
        )
        .bind(tenant_id)
        .bind(organization_id)
        .bind(warehouse_id)
        .bind(delivery_line_id)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        row.map(SalesDeliveryLineRow::into_line).transpose()
    }

    async fn find_sales_delivery_for_update(
        &mut self,
        tenant_id: Uuid,
        delivery_id: Uuid,
    ) -> Result<Option<SalesDelivery>, AppError> {
        let row: Option<SalesDeliveryRow> = sqlx::query_as(
            "SELECT id, tenant_id, organization_id, sales_order_id, document_no, customer_id, warehouse_id, delivered_at, idempotency_key, version FROM sales_deliveries WHERE tenant_id = ? AND id = ?",
        )
        .bind(tenant_id)
        .bind(delivery_id)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        row.map(SalesDeliveryRow::into_delivery).transpose()
    }

    async fn update_sales_delivery_line_returned(
        &mut self,
        line: &SalesDeliveryLine,
        expected_returned_qty: Decimal,
        expected_returned_cost: Money,
        expected_returned_credit: Money,
    ) -> Result<(), AppError> {
        let result = sqlx::query(
            "UPDATE sales_delivery_lines SET returned_qty_e6 = ?, returned_cost_e6 = ?, returned_credit_e6 = ? WHERE tenant_id = ? AND id = ? AND returned_qty_e6 = ? AND returned_cost_e6 = ? AND returned_credit_e6 = ?",
        )
        .bind(to_e6(line.returned_qty.value())?)
        .bind(to_e6(line.returned_cost.value())?)
        .bind(to_e6(line.returned_credit.value())?)
        .bind(line.tenant_id)
        .bind(line.id)
        .bind(to_e6(expected_returned_qty)?)
        .bind(to_e6(expected_returned_cost.value())?)
        .bind(to_e6(expected_returned_credit.value())?)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() == 0 {
            return Err(AppError::Conflict(format!(
                "交付行 {} 已被其他退货操作修改",
                line.id
            )));
        }
        sqlx::query(
            "UPDATE sales_deliveries SET version = version + 1 WHERE tenant_id = ? AND id = ?",
        )
        .bind(line.tenant_id)
        .bind(line.delivery_id)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn insert_shipment(
        &mut self,
        shipment: &Shipment,
        lines: &[ShipmentLine],
    ) -> Result<(), AppError> {
        shipment.validate()?;
        if lines.is_empty() {
            return Err(AppError::Validation("物流单至少需要一行".into()));
        }
        let delivery: Option<SalesDeliveryRow> = sqlx::query_as(
            "SELECT id, tenant_id, organization_id, sales_order_id, document_no, customer_id, warehouse_id, delivered_at, idempotency_key, version FROM sales_deliveries WHERE tenant_id = ? AND organization_id = ? AND id = ? AND warehouse_id = ?",
        )
        .bind(shipment.tenant_id)
        .bind(shipment.organization_id)
        .bind(shipment.sales_delivery_id)
        .bind(shipment.warehouse_id)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if delivery.is_none() {
            return Err(AppError::Validation(
                "销售出库锚点不存在或范围不匹配".into(),
            ));
        }
        let source_rows: Vec<SalesDeliveryLineRow> = sqlx::query_as(
            "SELECT id, tenant_id, delivery_id, sales_order_id, sales_order_line_id, line_no, sku_id, warehouse_id, reel_id, lot_code, delivered_qty_e6, loss_qty_e6, unit_cost_e6, cost_amount_e6, unit_price_e6, sales_amount_e6, quality_status, source_ledger_line_no, receivable_document_id, returned_qty_e6, returned_cost_e6, returned_credit_e6 FROM sales_delivery_lines WHERE tenant_id = ? AND delivery_id = ? ORDER BY line_no, id",
        )
        .bind(shipment.tenant_id)
        .bind(shipment.sales_delivery_id)
        .fetch_all(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if source_rows.len() != lines.len() {
            return Err(AppError::Validation("物流行必须完整覆盖实际交付行".into()));
        }
        for line in lines {
            line.validate()?;
            if line.shipment_id != shipment.id {
                return Err(AppError::Validation("物流行归属不一致".into()));
            }
            let source = source_rows
                .iter()
                .find(|source| source.id == line.sales_delivery_line_id)
                .ok_or_else(|| AppError::Validation("物流行不是实际交付行".into()))?;
            if source.line_no != line.line_no
                || source.sku_id != line.sku_id
                || source.reel_id != line.reel_id
                || source.lot_code != line.lot_code
                || source.delivered_qty_e6 != to_e6(line.shipped_qty)?
            {
                return Err(AppError::Validation("物流行未准确冻结交付快照".into()));
            }
        }
        sqlx::query(
            "INSERT INTO shipments (id, tenant_id, organization_id, sales_delivery_id, warehouse_id, document_no, carrier, tracking_no, status, version, created_by, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(shipment.id)
        .bind(shipment.tenant_id)
        .bind(shipment.organization_id)
        .bind(shipment.sales_delivery_id)
        .bind(shipment.warehouse_id)
        .bind(&shipment.document_no)
        .bind(&shipment.carrier)
        .bind(&shipment.tracking_no)
        .bind(shipment.status.as_code())
        .bind(shipment.version)
        .bind(shipment.created_by)
        .bind(&shipment.created_at)
        .bind(&shipment.updated_at)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        for line in lines {
            sqlx::query(
                "INSERT INTO shipment_lines (id, tenant_id, organization_id, shipment_id, sales_delivery_line_id, line_no, sku_id, reel_id, lot_code, shipped_qty_e6, unit_code, version) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(line.id)
            .bind(shipment.tenant_id)
            .bind(shipment.organization_id)
            .bind(line.shipment_id)
            .bind(line.sales_delivery_line_id)
            .bind(line.line_no)
            .bind(line.sku_id)
            .bind(line.reel_id)
            .bind(&line.lot_code)
            .bind(to_e6(line.shipped_qty)?)
            .bind(&line.unit_code)
            .bind(line.version)
            .execute(&mut *self.tx)
            .await
            .map_err(db_err)?;
        }
        Ok(())
    }

    async fn find_shipment_for_update(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        shipment_id: DocumentId,
    ) -> Result<Option<ShipmentState>, AppError> {
        load_shipment_on(&mut self.tx, tenant_id, organization_id, shipment_id, true).await
    }

    async fn find_shipment_by_delivery_for_update(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        sales_delivery_id: DocumentId,
    ) -> Result<Option<ShipmentState>, AppError> {
        let id: Option<(Uuid,)> = sqlx::query_as(
            "SELECT id FROM shipments WHERE tenant_id = ? AND organization_id = ? AND sales_delivery_id = ?",
        )
        .bind(tenant_id)
        .bind(organization_id)
        .bind(sales_delivery_id)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        match id {
            Some((id,)) => {
                load_shipment_on(&mut self.tx, tenant_id, organization_id, id, true).await
            }
            None => Ok(None),
        }
    }

    async fn update_shipment(
        &mut self,
        shipment: &Shipment,
        expected_version: i64,
    ) -> Result<(), AppError> {
        shipment.validate()?;
        let result = sqlx::query(
            "UPDATE shipments SET carrier = ?, tracking_no = ?, status = ?, version = ?, updated_at = ? WHERE tenant_id = ? AND organization_id = ? AND id = ? AND sales_delivery_id = ? AND version = ?",
        )
        .bind(&shipment.carrier)
        .bind(&shipment.tracking_no)
        .bind(shipment.status.as_code())
        .bind(shipment.version)
        .bind(&shipment.updated_at)
        .bind(shipment.tenant_id)
        .bind(shipment.organization_id)
        .bind(shipment.id)
        .bind(shipment.sales_delivery_id)
        .bind(expected_version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() != 1 {
            return Err(AppError::Conflict(format!(
                "物流单 {} 状态或版本已变化",
                shipment.id
            )));
        }
        Ok(())
    }

    async fn append_tracking_event(&mut self, event: &mut TrackingEvent) -> Result<(), AppError> {
        event.validate()?;
        let scope: Option<(Uuid, Uuid)> =
            sqlx::query_as("SELECT tenant_id, organization_id FROM shipments WHERE id = ?")
                .bind(event.shipment_id)
                .fetch_optional(&mut *self.tx)
                .await
                .map_err(db_err)?;
        if scope != Some((event.tenant_id, event.organization_id)) {
            return Err(AppError::Validation("物流事件范围不匹配".into()));
        }
        let next: i64 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(sequence), 0) + 1 FROM tracking_events WHERE tenant_id = ? AND shipment_id = ?",
        )
        .bind(event.tenant_id)
        .bind(event.shipment_id)
        .fetch_one(&mut *self.tx)
        .await
        .map_err(db_err)?;
        event.sequence = next;
        sqlx::query(
            "INSERT INTO tracking_events (id, tenant_id, organization_id, shipment_id, sequence, event_type, status, description, location, occurred_at, recorded_by, recorded_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(event.id)
        .bind(event.tenant_id)
        .bind(event.organization_id)
        .bind(event.shipment_id)
        .bind(event.sequence)
        .bind(&event.event_type)
        .bind(event.status.as_code())
        .bind(&event.description)
        .bind(&event.location)
        .bind(&event.occurred_at)
        .bind(event.recorded_by)
        .bind(&event.recorded_at)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn insert_delivery_signoff(
        &mut self,
        signoff: &DeliverySignoff,
        lines: &[SignoffLine],
    ) -> Result<(), AppError> {
        signoff.validate()?;
        if signoff.status != SignoffStatus::Draft {
            return Err(AppError::Validation("新签收必须为草稿".into()));
        }
        let state = self
            .find_shipment_for_update(
                signoff.tenant_id,
                signoff.organization_id,
                signoff.shipment_id,
            )
            .await?
            .ok_or_else(|| AppError::NotFound(format!("物流单 {}", signoff.shipment_id)))?;
        validate_signoff_lines(&state.lines, lines)?;
        if lines.iter().any(|line| line.signoff_id != signoff.id) {
            return Err(AppError::Validation("签收行归属不一致".into()));
        }
        sqlx::query(
            "INSERT INTO delivery_signoffs (id, tenant_id, organization_id, shipment_id, receiver_name, signed_at, note, status, version) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(signoff.id)
        .bind(signoff.tenant_id)
        .bind(signoff.organization_id)
        .bind(signoff.shipment_id)
        .bind(&signoff.receiver_name)
        .bind(&signoff.signed_at)
        .bind(&signoff.note)
        .bind(signoff.status.as_code())
        .bind(signoff.version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        for line in lines {
            sqlx::query(
                "INSERT INTO signoff_lines (id, tenant_id, organization_id, signoff_id, shipment_line_id, signed_qty_e6, refused_qty_e6, unresolved_qty_e6, version) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(line.id)
            .bind(signoff.tenant_id)
            .bind(signoff.organization_id)
            .bind(line.signoff_id)
            .bind(line.shipment_line_id)
            .bind(to_e6(line.signed_qty)?)
            .bind(to_e6(line.refused_qty)?)
            .bind(to_e6(line.unresolved_qty)?)
            .bind(line.version)
            .execute(&mut *self.tx)
            .await
            .map_err(db_err)?;
        }
        Ok(())
    }

    async fn update_delivery_signoff(
        &mut self,
        signoff: &DeliverySignoff,
        lines: &[SignoffLine],
        expected_version: i64,
    ) -> Result<(), AppError> {
        signoff.validate()?;
        let state = self
            .find_shipment_for_update(
                signoff.tenant_id,
                signoff.organization_id,
                signoff.shipment_id,
            )
            .await?
            .ok_or_else(|| AppError::NotFound(format!("物流单 {}", signoff.shipment_id)))?;
        let (current, current_lines) = state
            .signoff
            .ok_or_else(|| AppError::NotFound(format!("签收 {}", signoff.id)))?;
        if current.id != signoff.id
            || current.version != expected_version
            || current.status != SignoffStatus::Draft
        {
            return Err(AppError::Conflict("签收版本或状态已变化".into()));
        }
        validate_signoff_lines(&state.lines, lines)?;
        if lines.len() != current_lines.len()
            || lines.iter().any(|line| {
                line.signoff_id != signoff.id
                    || !current_lines.iter().any(|old| {
                        old.id == line.id && old.shipment_line_id == line.shipment_line_id
                    })
            })
        {
            return Err(AppError::Validation(
                "签收更新必须保留原行 ID 和一一对应".into(),
            ));
        }
        // 先更新草稿行，最后确认头；否则已确认触发器会正确拒绝同次更新。
        for line in lines {
            let result = sqlx::query(
                "UPDATE signoff_lines SET signed_qty_e6 = ?, refused_qty_e6 = ?, unresolved_qty_e6 = ?, version = ? WHERE tenant_id = ? AND organization_id = ? AND id = ? AND signoff_id = ? AND version = ?",
            )
            .bind(to_e6(line.signed_qty)?)
            .bind(to_e6(line.refused_qty)?)
            .bind(to_e6(line.unresolved_qty)?)
            .bind(line.version)
            .bind(signoff.tenant_id)
            .bind(signoff.organization_id)
            .bind(line.id)
            .bind(signoff.id)
            .bind(line.version - 1)
            .execute(&mut *self.tx)
            .await
            .map_err(db_err)?;
            if result.rows_affected() != 1 {
                return Err(AppError::Conflict(format!("签收行 {} 版本已变化", line.id)));
            }
        }
        let result = sqlx::query(
            "UPDATE delivery_signoffs SET receiver_name = ?, signed_at = ?, note = ?, status = ?, version = ? WHERE tenant_id = ? AND organization_id = ? AND id = ? AND shipment_id = ? AND status = 'draft' AND version = ?",
        )
        .bind(&signoff.receiver_name)
        .bind(&signoff.signed_at)
        .bind(&signoff.note)
        .bind(signoff.status.as_code())
        .bind(signoff.version)
        .bind(signoff.tenant_id)
        .bind(signoff.organization_id)
        .bind(signoff.id)
        .bind(signoff.shipment_id)
        .bind(expected_version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() != 1 {
            return Err(AppError::Conflict("签收版本或状态已变化".into()));
        }
        Ok(())
    }

    async fn insert_delivery_exception(
        &mut self,
        exception: &DeliveryException,
    ) -> Result<(), AppError> {
        exception.validate()?;
        sqlx::query(
            "INSERT INTO delivery_exceptions (id, tenant_id, organization_id, shipment_id, signoff_line_id, exception_type, description, status, resolution_note, version, created_by, created_at, resolved_by, resolved_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(exception.id)
        .bind(exception.tenant_id)
        .bind(exception.organization_id)
        .bind(exception.shipment_id)
        .bind(exception.signoff_line_id)
        .bind(exception.exception_type.as_code())
        .bind(&exception.description)
        .bind(exception.status.as_code())
        .bind(&exception.resolution_note)
        .bind(exception.version)
        .bind(exception.created_by)
        .bind(&exception.created_at)
        .bind(exception.resolved_by)
        .bind(&exception.resolved_at)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn resolve_delivery_exception(
        &mut self,
        exception: &DeliveryException,
        expected_version: i64,
    ) -> Result<(), AppError> {
        exception.validate()?;
        if exception.status != DeliveryExceptionStatus::Resolved {
            return Err(AppError::Validation("异常解决后状态必须为 resolved".into()));
        }
        let result = sqlx::query(
            "UPDATE delivery_exceptions SET status = ?, resolution_note = ?, version = ?, resolved_by = ?, resolved_at = ? WHERE tenant_id = ? AND organization_id = ? AND id = ? AND shipment_id = ? AND status = 'open' AND version = ?",
        )
        .bind(exception.status.as_code())
        .bind(&exception.resolution_note)
        .bind(exception.version)
        .bind(exception.resolved_by)
        .bind(&exception.resolved_at)
        .bind(exception.tenant_id)
        .bind(exception.organization_id)
        .bind(exception.id)
        .bind(exception.shipment_id)
        .bind(expected_version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() != 1 {
            return Err(AppError::Conflict(format!(
                "异常 {} 状态或版本已变化",
                exception.id
            )));
        }
        Ok(())
    }

    async fn insert_evidence_link(&mut self, link: &EvidenceLink) -> Result<(), AppError> {
        link.validate()?;
        let exists: Option<(Uuid,)> = sqlx::query_as(
            "SELECT id FROM attachments WHERE tenant_id = ? AND organization_id = ? AND id = ?",
        )
        .bind(link.tenant_id)
        .bind(link.organization_id)
        .bind(link.attachment_id)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if exists.is_none() {
            return Err(AppError::NotFound(format!("附件 {}", link.attachment_id)));
        }
        sqlx::query(
            "INSERT INTO evidence_links (id, tenant_id, organization_id, shipment_id, signoff_id, exception_id, attachment_id, created_by, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(link.id)
        .bind(link.tenant_id)
        .bind(link.organization_id)
        .bind(link.shipment_id)
        .bind(link.signoff_id)
        .bind(link.exception_id)
        .bind(link.attachment_id)
        .bind(link.created_by)
        .bind(&link.created_at)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn insert_sales_return(
        &mut self,
        returned: &SalesReturn,
        lines: &[SalesReturnLine],
    ) -> Result<(), AppError> {
        let now = OffsetDateTime::now_utc();
        sqlx::query(
            "INSERT INTO sales_returns (id, tenant_id, organization_id, document_no, customer_id, warehouse_id, document_date, status, note, version, posted_at, rejected_at, cancelled_at, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(returned.id)
        .bind(returned.tenant_id)
        .bind(returned.organization_id)
        .bind(&returned.document_no)
        .bind(returned.customer_id)
        .bind(returned.warehouse_id)
        .bind(&returned.document_date)
        .bind(returned.status.as_code())
        .bind(&returned.note)
        .bind(returned.version)
        .bind(&returned.posted_at)
        .bind(&returned.rejected_at)
        .bind(&returned.cancelled_at)
        .bind(now)
        .bind(now)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        for line in lines {
            sqlx::query(
                "INSERT INTO sales_return_lines (id, tenant_id, sales_return_id, line_no, delivery_line_id, sales_order_id, sales_order_line_id, sku_id, warehouse_id, reel_id, return_qty_e6, original_unit_cost_e6, cost_amount_e6, original_unit_price_e6, credit_amount_e6, reason, returned_reel_id, ledger_entry_id) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(line.id)
            .bind(line.tenant_id)
            .bind(line.sales_return_id)
            .bind(line.line_no)
            .bind(line.delivery_line_id)
            .bind(line.sales_order_id)
            .bind(line.sales_order_line_id)
            .bind(line.sku_id)
            .bind(line.warehouse_id)
            .bind(line.reel_id)
            .bind(to_e6(line.return_qty.value())?)
            .bind(to_e6(line.original_unit_cost.value())?)
            .bind(to_e6(line.cost_amount.value())?)
            .bind(to_e6(line.original_unit_price.value())?)
            .bind(to_e6(line.credit_amount.value())?)
            .bind(&line.reason)
            .bind(line.returned_reel_id)
            .bind(line.ledger_entry_id)
            .execute(&mut *self.tx)
            .await
            .map_err(db_err)?;
        }
        Ok(())
    }

    async fn find_sales_return_for_update(
        &mut self,
        tenant_id: Uuid,
        return_id: Uuid,
    ) -> Result<Option<(SalesReturn, Vec<SalesReturnLine>)>, AppError> {
        let row: Option<SalesReturnRow> = sqlx::query_as(
            "SELECT id, tenant_id, organization_id, document_no, customer_id, warehouse_id, document_date, status, note, version, posted_at, rejected_at, cancelled_at FROM sales_returns WHERE tenant_id = ? AND id = ?",
        )
        .bind(tenant_id)
        .bind(return_id)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        let Some(row) = row else { return Ok(None) };
        let returned = row.into_returned()?;
        let line_rows: Vec<SalesReturnLineRow> = sqlx::query_as(
            "SELECT id, tenant_id, sales_return_id, line_no, delivery_line_id, sales_order_id, sales_order_line_id, sku_id, warehouse_id, reel_id, return_qty_e6, original_unit_cost_e6, cost_amount_e6, original_unit_price_e6, credit_amount_e6, reason, returned_reel_id, ledger_entry_id FROM sales_return_lines WHERE tenant_id = ? AND sales_return_id = ? ORDER BY line_no",
        )
        .bind(tenant_id)
        .bind(return_id)
        .fetch_all(&mut *self.tx)
        .await
        .map_err(db_err)?;
        let lines = line_rows
            .into_iter()
            .map(SalesReturnLineRow::into_line)
            .collect::<Result<_, _>>()?;
        Ok(Some((returned, lines)))
    }

    async fn update_sales_return_status(
        &mut self,
        returned: &SalesReturn,
        expected_version: i64,
    ) -> Result<(), AppError> {
        let result = sqlx::query(
            "UPDATE sales_returns SET status = ?, posted_at = ?, rejected_at = ?, cancelled_at = ?, version = version + 1, updated_at = ? WHERE tenant_id = ? AND id = ? AND version = ?",
        )
        .bind(returned.status.as_code())
        .bind(&returned.posted_at)
        .bind(&returned.rejected_at)
        .bind(&returned.cancelled_at)
        .bind(OffsetDateTime::now_utc())
        .bind(returned.tenant_id)
        .bind(returned.id)
        .bind(expected_version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() == 0 {
            return Err(AppError::Conflict(format!(
                "销售退货 {} 已被其他操作修改（版本 {}）",
                returned.document_no, expected_version
            )));
        }
        Ok(())
    }

    async fn set_sales_return_line_posting(
        &mut self,
        tenant_id: Uuid,
        return_line_id: Uuid,
        cost_amount: Money,
        credit_amount: Money,
        returned_reel_id: Option<Uuid>,
        ledger_entry_id: Uuid,
    ) -> Result<(), AppError> {
        let result = sqlx::query(
            "UPDATE sales_return_lines SET cost_amount_e6 = ?, credit_amount_e6 = ?, returned_reel_id = ?, ledger_entry_id = ? WHERE tenant_id = ? AND id = ? AND ledger_entry_id IS NULL",
        )
        .bind(to_e6(cost_amount.value())?)
        .bind(to_e6(credit_amount.value())?)
        .bind(returned_reel_id)
        .bind(ledger_entry_id)
        .bind(tenant_id)
        .bind(return_line_id)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() == 0 {
            return Err(AppError::Conflict("退货行已过账或不存在".into()));
        }
        Ok(())
    }

    async fn insert_sales_return_credit(
        &mut self,
        credit: &SalesReturnCredit,
    ) -> Result<(), AppError> {
        sqlx::query(
            "INSERT INTO sales_return_credits (id, tenant_id, organization_id, sales_return_id, sales_return_line_id, original_receivable_id, customer_id, document_no, amount_e6, original_unit_price_e6, status, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(credit.id)
        .bind(credit.tenant_id)
        .bind(credit.organization_id)
        .bind(credit.sales_return_id)
        .bind(credit.sales_return_line_id)
        .bind(credit.original_receivable_id)
        .bind(credit.customer_id)
        .bind(&credit.document_no)
        .bind(to_e6(credit.amount.value())?)
        .bind(to_e6(credit.original_unit_price.value())?)
        .bind(&credit.status)
        .bind(&credit.created_at)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn insert_sales_order(
        &mut self,
        order: &SalesOrder,
        lines: &[SalesOrderLine],
    ) -> Result<(), AppError> {
        if let Some(owner_user_id) = order.owner_user_id {
            let active: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM tenant_users WHERE tenant_id = ? AND user_id = ? AND status = 'active')",
            )
            .bind(order.tenant_id)
            .bind(owner_user_id)
            .fetch_one(&mut *self.tx)
            .await
            .map_err(db_err)?;
            if !active {
                return Err(AppError::Validation("负责人不是当前租户的活跃成员".into()));
            }
        }
        if let Some(team_id) = order.team_id {
            let valid: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM team_members tm JOIN teams t ON t.id = tm.team_id AND t.tenant_id = tm.tenant_id AND t.status = 'active' WHERE tm.tenant_id = ? AND tm.team_id = ? AND tm.user_id = ?)",
            )
            .bind(order.tenant_id)
            .bind(team_id)
            .bind(order.owner_user_id)
            .fetch_one(&mut *self.tx)
            .await
            .map_err(db_err)?;
            if !valid {
                return Err(AppError::Validation(
                    "团队不存在、未激活或负责人不是该团队成员".into(),
                ));
            }
        }
        let now = OffsetDateTime::now_utc();
        sqlx::query(
            "INSERT INTO sales_orders (id, tenant_id, organization_id, document_no, customer_id, warehouse_id, owner_user_id, team_id, document_date, status, approval_status, note, version, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(order.id)
        .bind(order.tenant_id)
        .bind(order.organization_id)
        .bind(&order.document_no)
        .bind(order.customer_id)
        .bind(order.warehouse_id)
        .bind(order.owner_user_id)
        .bind(order.team_id)
        .bind(&order.document_date)
        .bind(order.status.as_code())
        .bind(order.approval_status.as_code())
        .bind(&order.note)
        .bind(order.version)
        .bind(now)
        .bind(now)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        for line in lines {
            sqlx::query(
                "INSERT INTO sales_order_lines (id, tenant_id, sales_order_id, line_no, sku_id, sku_code_snapshot, name_snapshot, base_unit_code, ordered_qty_e6, unit_price_e6, delivered_qty_e6) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(line.id)
            .bind(line.tenant_id)
            .bind(line.sales_order_id)
            .bind(line.line_no)
            .bind(line.sku_id)
            .bind(&line.sku_code_snapshot)
            .bind(&line.name_snapshot)
            .bind(&line.base_unit_code)
            .bind(to_e6(line.ordered_qty.value())?)
            .bind(to_e6(line.unit_price.value())?)
            .bind(to_e6(line.delivered_qty.value())?)
            .execute(&mut *self.tx)
            .await
            .map_err(db_err)?;
        }
        Ok(())
    }

    async fn find_sales_order_for_update(
        &mut self,
        tenant_id: Uuid,
        order_id: Uuid,
    ) -> Result<Option<(SalesOrder, Vec<SalesOrderLine>)>, AppError> {
        // SQLite 写事务使用 BEGIN IMMEDIATE，已持有写锁；订单头与行在事务内读取即可。
        let order_row: Option<SalesOrderRow> = sqlx::query_as(
            "SELECT id, tenant_id, organization_id, document_no, customer_id, warehouse_id, owner_user_id, team_id, document_date, status, approval_status, note, version FROM sales_orders WHERE tenant_id = ? AND id = ?",
        )
        .bind(tenant_id)
        .bind(order_id)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        let Some(order_row) = order_row else {
            return Ok(None);
        };
        let line_rows: Vec<SalesOrderLineRow> = sqlx::query_as(
            "SELECT id, tenant_id, sales_order_id, line_no, sku_id, sku_code_snapshot, name_snapshot, base_unit_code, ordered_qty_e6, unit_price_e6, delivered_qty_e6 FROM sales_order_lines WHERE tenant_id = ? AND sales_order_id = ? ORDER BY line_no",
        )
        .bind(tenant_id)
        .bind(order_id)
        .fetch_all(&mut *self.tx)
        .await
        .map_err(db_err)?;
        let lines = line_rows
            .into_iter()
            .map(SalesOrderLineRow::into_line)
            .collect::<Result<_, _>>()?;
        Ok(Some((order_row.into_order()?, lines)))
    }

    async fn next_sales_issue_line_no(
        &mut self,
        tenant_id: Uuid,
        order_id: Uuid,
    ) -> Result<i32, AppError> {
        let next: i64 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(line_no), 0) + 1 FROM stock_ledger WHERE tenant_id = ? AND source_document_type = 'sales_issue' AND source_document_id = ?",
        )
        .bind(tenant_id)
        .bind(order_id)
        .fetch_one(&mut *self.tx)
        .await
        .map_err(db_err)?;
        i32::try_from(next).map_err(|_| AppError::Validation("销售订单出库流水行号超出范围".into()))
    }

    async fn update_sales_order_status(
        &mut self,
        order: &SalesOrder,
        expected_version: i64,
    ) -> Result<(), AppError> {
        let result = sqlx::query(
            "UPDATE sales_orders SET status = ?, approval_status = ?, version = version + 1, updated_at = ? WHERE tenant_id = ? AND id = ? AND version = ?",
        )
        .bind(order.status.as_code())
        .bind(order.approval_status.as_code())
        .bind(OffsetDateTime::now_utc())
        .bind(order.tenant_id)
        .bind(order.id)
        .bind(expected_version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() == 0 {
            return Err(AppError::Conflict(format!(
                "销售订单 {} 已被其他操作修改（版本 {}）",
                order.document_no, expected_version
            )));
        }
        Ok(())
    }

    async fn find_sales_quote_for_update(
        &mut self,
        tenant_id: Uuid,
        quote_id: Uuid,
    ) -> Result<Option<(SalesQuote, Vec<SalesQuoteLine>)>, AppError> {
        // BEGIN IMMEDIATE 已持有写锁；读取报价及现有转换关系即可串行化转单。
        let quote_row: Option<SalesQuoteRow> = sqlx::query_as(
            "SELECT id, tenant_id, organization_id, document_no, customer_id, warehouse_id, owner_user_id, team_id, document_date, valid_until, status, note, version FROM sales_quotes WHERE tenant_id = ? AND id = ?",
        )
        .bind(tenant_id)
        .bind(quote_id)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        let Some(quote_row) = quote_row else {
            return Ok(None);
        };
        let line_rows: Vec<SalesQuoteLineRow> = sqlx::query_as(
            "SELECT id, tenant_id, sales_quote_id, line_no, sku_id, sku_code_snapshot, name_snapshot, base_unit_code, quoted_qty_e6, unit_price_e6 FROM sales_quote_lines WHERE tenant_id = ? AND sales_quote_id = ? ORDER BY line_no",
        )
        .bind(tenant_id)
        .bind(quote_id)
        .fetch_all(&mut *self.tx)
        .await
        .map_err(db_err)?;
        let mut quote = quote_row.into_quote()?;
        let source_orders: Vec<(Uuid, Option<String>)> =
            sqlx::query_as("SELECT id, note FROM sales_orders WHERE tenant_id = ? AND note = ?")
                .bind(tenant_id)
                .bind(quote.order_source_note())
                .fetch_all(&mut *self.tx)
                .await
                .map_err(db_err)?;
        apply_quote_conversion(&mut quote, &source_orders);
        let lines = line_rows
            .into_iter()
            .map(SalesQuoteLineRow::into_line)
            .collect::<Result<_, _>>()?;
        Ok(Some((quote, lines)))
    }

    async fn insert_sales_quote(
        &mut self,
        quote: &SalesQuote,
        lines: &[SalesQuoteLine],
    ) -> Result<(), AppError> {
        let status: Option<String> = sqlx::query_scalar(
            "SELECT status FROM business_partners WHERE tenant_id = ? AND id = ?",
        )
        .bind(quote.tenant_id)
        .bind(quote.customer_id)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        let Some(status) = status else {
            return Err(AppError::NotFound(format!("客户 {}", quote.customer_id)));
        };
        if status != PartnerStatus::Active.as_code() {
            return Err(AppError::Validation(format!(
                "客户 {} 已被冻结，不能创建报价",
                quote.customer_id
            )));
        }
        if let Some(owner_user_id) = quote.owner_user_id {
            let active: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM tenant_users WHERE tenant_id = ? AND user_id = ? AND status = 'active')",
            )
            .bind(quote.tenant_id)
            .bind(owner_user_id)
            .fetch_one(&mut *self.tx)
            .await
            .map_err(db_err)?;
            if !active {
                return Err(AppError::Validation("负责人不是当前租户的活跃成员".into()));
            }
        }
        if let Some(team_id) = quote.team_id {
            let valid: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM team_members tm JOIN teams t ON t.id = tm.team_id AND t.tenant_id = tm.tenant_id AND t.status = 'active' WHERE tm.tenant_id = ? AND tm.team_id = ? AND tm.user_id = ?)",
            )
            .bind(quote.tenant_id)
            .bind(team_id)
            .bind(quote.owner_user_id)
            .fetch_one(&mut *self.tx)
            .await
            .map_err(db_err)?;
            if !valid {
                return Err(AppError::Validation(
                    "团队不存在、未激活或负责人不是该团队成员".into(),
                ));
            }
        }
        let now = OffsetDateTime::now_utc();
        sqlx::query(
            "INSERT INTO sales_quotes (id, tenant_id, organization_id, document_no, customer_id, warehouse_id, owner_user_id, team_id, document_date, valid_until, status, note, version, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(quote.id)
        .bind(quote.tenant_id)
        .bind(quote.organization_id)
        .bind(&quote.document_no)
        .bind(quote.customer_id)
        .bind(quote.warehouse_id)
        .bind(quote.owner_user_id)
        .bind(quote.team_id)
        .bind(&quote.document_date)
        .bind(&quote.valid_until)
        .bind(quote.status.as_code())
        .bind(&quote.note)
        .bind(quote.version)
        .bind(now)
        .bind(now)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        for line in lines {
            sqlx::query(
                "INSERT INTO sales_quote_lines (id, tenant_id, sales_quote_id, line_no, sku_id, sku_code_snapshot, name_snapshot, base_unit_code, quoted_qty_e6, unit_price_e6) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(line.id)
            .bind(line.tenant_id)
            .bind(line.sales_quote_id)
            .bind(line.line_no)
            .bind(line.sku_id)
            .bind(&line.sku_code_snapshot)
            .bind(&line.name_snapshot)
            .bind(&line.base_unit_code)
            .bind(to_e6(line.quoted_qty.value())?)
            .bind(to_e6(line.unit_price.value())?)
            .execute(&mut *self.tx)
            .await
            .map_err(db_err)?;
        }
        Ok(())
    }

    async fn update_sales_quote_status(
        &mut self,
        quote: &SalesQuote,
        expected_version: i64,
    ) -> Result<(), AppError> {
        let result = sqlx::query(
            "UPDATE sales_quotes SET status = ?, version = version + 1, updated_at = ? WHERE tenant_id = ? AND id = ? AND version = ?",
        )
        .bind(quote.status.storage_code())
        .bind(OffsetDateTime::now_utc())
        .bind(quote.tenant_id)
        .bind(quote.id)
        .bind(expected_version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() == 0 {
            return Err(AppError::Conflict(format!(
                "报价单 {} 已被其他操作修改（版本 {}）",
                quote.document_no, expected_version
            )));
        }
        Ok(())
    }

    async fn update_sales_order_line_delivered(
        &mut self,
        tenant_id: Uuid,
        line_id: Uuid,
        delivered_qty: rust_decimal::Decimal,
    ) -> Result<(), AppError> {
        let delivered_qty_e6 = to_e6(delivered_qty)?;
        let result = sqlx::query(
            "UPDATE sales_order_lines SET delivered_qty_e6 = ? \
             WHERE tenant_id = ? AND id = ? AND ? <= ordered_qty_e6",
        )
        .bind(delivered_qty_e6)
        .bind(tenant_id)
        .bind(line_id)
        .bind(delivered_qty_e6)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() == 0 {
            return Err(AppError::Conflict(format!(
                "订单行 {line_id} 不存在或已交付数量超过订购数量"
            )));
        }
        Ok(())
    }

    async fn find_finance_document_for_update(
        &mut self,
        tenant_id: Uuid,
        organization_id: Uuid,
        document_id: Uuid,
    ) -> Result<Option<FinanceDocument>, AppError> {
        let row: Option<FinanceDocumentRow> = sqlx::query_as(
            "SELECT id, tenant_id, organization_id, document_no, direction, partner_id, source_document_type, source_document_id, amount_e6, settled_amount_e6, status, due_date, version FROM finance_documents WHERE tenant_id = ? AND organization_id = ? AND id = ?",
        )
        .bind(tenant_id)
        .bind(organization_id)
        .bind(document_id)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        row.map(FinanceDocumentRow::into_document).transpose()
    }

    async fn update_finance_document_settled(
        &mut self,
        document: &FinanceDocument,
        expected_version: i64,
    ) -> Result<(), AppError> {
        let result = sqlx::query(
            "UPDATE finance_documents SET settled_amount_e6 = ?, status = ?, \
             version = version + 1 WHERE tenant_id = ? AND organization_id = ? AND id = ? \
             AND version = ? AND ? <= amount_e6",
        )
        .bind(to_e6(document.settled_amount.value())?)
        .bind(document.status.as_code())
        .bind(document.tenant_id)
        .bind(document.organization_id)
        .bind(document.id)
        .bind(expected_version)
        .bind(to_e6(document.settled_amount.value())?)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() == 0 {
            return Err(AppError::Conflict(format!(
                "财务单据 {} 已被其他操作修改（版本 {}）",
                document.document_no, expected_version
            )));
        }
        Ok(())
    }

    async fn mark_finance_document_void(
        &mut self,
        tenant_id: Uuid,
        organization_id: Uuid,
        document_id: Uuid,
        expected_version: i64,
        voided_at: OffsetDateTime,
    ) -> Result<(), AppError> {
        let result = sqlx::query(
            "UPDATE finance_documents SET status = 'void', voided_at = ?, version = version + 1 \
             WHERE tenant_id = ? AND organization_id = ? AND id = ? AND version = ? \
             AND status = 'open' AND settled_amount_e6 = 0 AND amount_e6 > 0 \
             AND NOT EXISTS ( \
               SELECT 1 FROM finance_payment_allocations a \
               WHERE a.tenant_id = finance_documents.tenant_id \
                 AND a.organization_id = finance_documents.organization_id \
                 AND a.finance_document_id = finance_documents.id \
             )",
        )
        .bind(voided_at)
        .bind(tenant_id)
        .bind(organization_id)
        .bind(document_id)
        .bind(expected_version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() != 1 {
            return Err(AppError::Conflict(format!(
                "财务单据 {document_id} 已作废、已核销/已分配、属于贷项或已被其他操作修改（版本 {expected_version}）"
            )));
        }
        Ok(())
    }

    async fn find_finance_payment_for_update(
        &mut self,
        tenant_id: Uuid,
        organization_id: Uuid,
        payment_id: Uuid,
    ) -> Result<Option<(FinancePayment, Vec<PaymentAllocation>)>, AppError> {
        let row: Option<FinancePaymentRow> = sqlx::query_as(
            "SELECT id, tenant_id, organization_id, finance_document_id, direction, partner_id, amount_e6, method, note, paid_at, correlation_id, status, reversal_of_id, reversed_at FROM finance_payments WHERE tenant_id = ? AND organization_id = ? AND id = ?",
        )
        .bind(tenant_id)
        .bind(organization_id)
        .bind(payment_id)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        let Some(row) = row else { return Ok(None) };
        let payment = row.into_payment()?;
        let allocation_rows: Vec<PaymentAllocationRow> = sqlx::query_as(
            "SELECT id, tenant_id, organization_id, payment_id, finance_document_id, amount_e6, created_at FROM finance_payment_allocations WHERE tenant_id = ? AND organization_id = ? AND payment_id = ? ORDER BY created_at, id",
        )
        .bind(tenant_id)
        .bind(organization_id)
        .bind(payment_id)
        .fetch_all(&mut *self.tx)
        .await
        .map_err(db_err)?;
        let allocations = allocation_rows
            .into_iter()
            .map(PaymentAllocationRow::into_allocation)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Some((payment, allocations)))
    }

    async fn insert_payment(
        &mut self,
        payment: &FinancePayment,
        allocations: &[PaymentAllocation],
    ) -> Result<(), AppError> {
        if allocations.is_empty() {
            return Err(AppError::Validation("收付款必须至少分配一张单据".into()));
        }
        let positive = allocations
            .iter()
            .all(|line| line.amount.value() > Decimal::ZERO);
        let negative = allocations
            .iter()
            .all(|line| line.amount.value() < Decimal::ZERO);
        let allocated_total = allocations
            .iter()
            .fold(Decimal::ZERO, |sum, line| sum + line.amount.value());
        if !((positive && allocated_total == payment.amount.value())
            || (negative && allocated_total == -payment.amount.value()))
        {
            return Err(AppError::Validation("收付款总额与分配金额不一致".into()));
        }
        if allocations.iter().any(|line| {
            line.tenant_id != payment.tenant_id
                || line.organization_id != payment.organization_id
                || line.payment_id != payment.id
        }) {
            return Err(AppError::Validation("分配与收付款头归属不一致".into()));
        }
        sqlx::query(
            "INSERT INTO finance_payments (id, tenant_id, organization_id, finance_document_id, direction, partner_id, amount_e6, method, note, paid_at, correlation_id, status, reversal_of_id, reversed_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(payment.id)
        .bind(payment.tenant_id)
        .bind(payment.organization_id)
        .bind(payment.finance_document_id)
        .bind(payment.direction.as_code())
        .bind(payment.partner_id)
        .bind(to_e6(payment.amount.value())?)
        .bind(&payment.method)
        .bind(&payment.note)
        .bind(payment.paid_at)
        .bind(payment.correlation_id)
        .bind(payment.status.as_code())
        .bind(payment.reversal_of_id)
        .bind(payment.reversed_at)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        for line in allocations {
            sqlx::query(
                "INSERT INTO finance_payment_allocations (id, tenant_id, organization_id, payment_id, finance_document_id, amount_e6, created_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(line.id)
            .bind(line.tenant_id)
            .bind(line.organization_id)
            .bind(line.payment_id)
            .bind(line.finance_document_id)
            .bind(to_e6(line.amount.value())?)
            .bind(line.created_at)
            .execute(&mut *self.tx)
            .await
            .map_err(db_err)?;
        }
        Ok(())
    }

    async fn mark_finance_payment_reversed(
        &mut self,
        tenant_id: Uuid,
        organization_id: Uuid,
        payment_id: Uuid,
        reversed_at: OffsetDateTime,
    ) -> Result<(), AppError> {
        let result = sqlx::query(
            "UPDATE finance_payments SET status = 'reversed', reversed_at = ? WHERE tenant_id = ? AND organization_id = ? AND id = ? AND status = 'posted' AND reversal_of_id IS NULL",
        )
        .bind(reversed_at)
        .bind(tenant_id)
        .bind(organization_id)
        .bind(payment_id)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() != 1 {
            return Err(AppError::Conflict(
                "收付款已冲销或不是可冲销的原流水".into(),
            ));
        }
        Ok(())
    }

    async fn insert_reel_at(
        &mut self,
        reel: &CableReel,
        remaining_length: rust_decimal::Decimal,
        remaining_cost: cablepilot_core::domain::quantity::Money,
        version: i64,
    ) -> Result<(), AppError> {
        let now = OffsetDateTime::now_utc();
        sqlx::query(
            "INSERT INTO cable_reels (id, tenant_id, sku_id, warehouse_id, location_id, reel_code, lot_code, parent_reel_id, original_length_e6, remaining_length_e6, reserved_length_e6, remaining_cost_value_e6, quality_status, reel_status, version, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(reel.id)
        .bind(reel.tenant_id)
        .bind(reel.sku_id)
        .bind(reel.warehouse_id)
        .bind(reel.location_id)
        .bind(&reel.reel_code)
        .bind(&reel.lot_code)
        .bind(reel.parent_reel_id)
        .bind(to_e6(reel.original_length.value())?)
        .bind(to_e6(remaining_length)?)
        .bind(to_e6(reel.reserved_length.value())?)
        .bind(to_e6(remaining_cost.value())?)
        .bind(reel.quality_status.as_code())
        .bind(reel.status.as_code())
        .bind(version)
        .bind(now)
        .bind(now)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn commit(self: Box<Self>) -> Result<(), AppError> {
        self.tx.commit().await.map_err(db_err)
    }
}
