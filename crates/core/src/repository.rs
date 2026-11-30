//! 数据库接口。
//!
//! 业务服务只认识这里的 trait；`cablepilot-storage` 分别用 SQLite 和 PostgreSQL 实现。
//! 写操作都在 `Transaction` 里完成，`commit` 之前任何一步出错都会整体回滚（Drop 时回滚）。

use crate::domain::attachment::{Attachment, AttachmentSourceType};
use crate::domain::background::{
    BackgroundJob, BackgroundJobHealth, BackgroundJobLease, BackgroundJobStatus,
};
use crate::domain::finance::{FinancePayment, PaymentAllocation};
use crate::domain::fulfillment::{
    FulfillmentDeliveryLine, FulfillmentPlan, FulfillmentPlanLine, PickScanEvent, PickingTask,
    ReviewSnapshot,
};
use crate::domain::identity::{AuthContext, Role, UserAccount};
use crate::domain::ids::{
    DocumentId, OrganizationId, PartnerId, ReelId, RoleId, TenantId, UserId, WarehouseId,
};
use crate::domain::import::{ImportJob, ImportRow, ImportStatus, ImportTarget};
use crate::domain::inventory::{
    BalanceKey, InventoryBalance, LedgerEntry, TransferOrder, TransferOrderLine,
};
use crate::domain::invoice::{
    ExternalInvoice, ExternalInvoiceEvent, ExternalInvoiceEventDisposition, InvoiceHandoff,
    InvoiceHandoffAttempt, InvoiceRequest, InvoiceRequestSource, InvoiceRequestSourceType,
};
use crate::domain::location::{
    ReelLocationMove, WarehouseLocation, WarehouseLocationId, WarehouseRack, WarehouseZone,
    WarehouseZoneId,
};
use crate::domain::master::{Company, Sku, Warehouse};
use crate::domain::opening_stock::{OpeningStockBatch, OpeningStockLine};
use crate::domain::outbox::{OutboxLease, OutboxMetadata, OutboxStats};
use crate::domain::partner::{BusinessPartner, PartnerContact, PartnerType};
use crate::domain::print::{PrintJob, PrintSourceType};
use crate::domain::purchase::{
    FinanceDocument, GoodsReceipt, GoodsReceiptLine, PurchaseOrder, PurchaseOrderLine,
    PurchaseReturn, PurchaseReturnLine, PurchaseReturnSourceLine, PurchaseReturnStatus,
};
use crate::domain::quality::{QualityInspection, QualityInspectionStatus};
use crate::domain::quantity::Money;
use crate::domain::quote::{SalesQuote, SalesQuoteLine};
use crate::domain::reel::CableReel;
use crate::domain::reel_asset::{
    CompanySettings, ReelAsset, ReelAssetDeposit, ReelAssetEvent, ReelAssetState,
};
use crate::domain::reservation::StockReservation;
use crate::domain::sales::{
    LegacySalesDeliveryAudit, SalesDelivery, SalesDeliveryLine, SalesOrder, SalesOrderLine,
    SalesReturn, SalesReturnCredit, SalesReturnLine,
};
use crate::domain::shipment::{
    DeliveryException, DeliverySignoff, EvidenceLink, Shipment, ShipmentLine, SignoffLine,
    TrackingEvent,
};
use crate::domain::stock_policy::{
    PurchaseRequestDraft, PurchaseSuggestion, StockAlert, StockAlertStatus, StockPlanningInput,
    StockPolicy,
};
use crate::AppError;
use async_trait::async_trait;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use time::OffsetDateTime;
use uuid::Uuid;

/// 盘号生命周期事件（入库、零切、整盘出库……）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReelEvent {
    pub id: Uuid,
    pub tenant_id: TenantId,
    pub reel_id: ReelId,
    pub event_type: String,
    pub source_document_type: String,
    pub source_document_id: DocumentId,
    pub length_delta_m: Decimal,
    pub loss_length_m: Decimal,
    /// 建立、核销或释放该订单预留时关联的预留 ID；历史事件为 NULL。
    pub reservation_id: Option<DocumentId>,
    /// 本次操作对预留长度的变更；实物长度变化仍记录在 length_delta_m。
    pub reservation_delta_m: Decimal,
    /// 本次操作对冻结桶的变更；与预留桶分开，可重算 blocked。
    #[serde(default)]
    pub blocked_delta_m: Decimal,
    /// 移库来源仓；其他事件为 NULL。
    pub from_warehouse_id: Option<WarehouseId>,
    /// 移库目的仓；其他事件为 NULL。
    pub to_warehouse_id: Option<WarehouseId>,
    /// 同仓移库来源库位；其他事件为 NULL。
    #[serde(default)]
    pub from_location_id: Option<crate::domain::location::WarehouseLocationId>,
    /// 同仓移库目的库位；其他事件为 NULL。
    #[serde(default)]
    pub to_location_id: Option<crate::domain::location::WarehouseLocationId>,
    /// 冻结、解冻、移库等原因；历史事件为 NULL。
    pub reason: Option<String>,
    pub actor_user_id: Option<UserId>,
    #[serde(with = "time::serde::rfc3339")]
    pub occurred_at: OffsetDateTime,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEvent {
    pub id: Uuid,
    pub tenant_id: TenantId,
    pub actor_user_id: Option<UserId>,
    pub action: String,
    pub target_type: String,
    pub target_id: Uuid,
    pub detail: serde_json::Value,
    #[serde(with = "time::serde::rfc3339")]
    pub occurred_at: OffsetDateTime,
}

/// 对账单打印行：当前财务单据及其存储创建日，不改变财务领域聚合。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinanceDocumentPrintRow {
    pub document: FinanceDocument,
    pub document_date: String,
}

/// 与业务数据同一事务写入的待发布事件（Transactional Outbox）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboxEvent {
    pub id: Uuid,
    pub tenant_id: TenantId,
    pub event_type: String,
    pub payload: serde_json::Value,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

/// 幂等键检查结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdempotencyClaim {
    /// 第一次见到这个键，继续执行。
    New,
    /// 同一请求已经成功执行过，直接返回当时的结果（JSON）。
    Replay(String),
}

/// 客户当前销售信用敞口（不含正在确认的订单）。
///
/// 调用方必须先通过 [`Transaction::lock_partner_for_update`] 锁定客户，
/// 再在同一个写事务内读取；两个存储实现都只使用该事务连接。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SalesCreditExposure {
    /// 未结清、未作废的应收金额减去已结算金额。
    pub open_receivable: Decimal,
    /// 其他可交付订单各行按未交付数量计算的金额合计。
    pub open_order_total: Decimal,
}

/// 履约计划聚合读模型。快照历史与最终交付行随计划一起读取，避免服务跨连接拼装。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FulfillmentPlanState {
    pub plan: FulfillmentPlan,
    pub lines: Vec<FulfillmentPlanLine>,
    pub tasks: Vec<PickingTask>,
    pub review_snapshots: Vec<ReviewSnapshot>,
    pub delivery_lines: Vec<FulfillmentDeliveryLine>,
}

/// 物流签收聚合；附件证据保存既有 attachment_id，附件正文仍由附件存储读取。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShipmentState {
    pub shipment: Shipment,
    pub lines: Vec<ShipmentLine>,
    pub tracking_events: Vec<TrackingEvent>,
    pub signoff: Option<(DeliverySignoff, Vec<SignoffLine>)>,
    pub exceptions: Vec<DeliveryException>,
    pub evidence_links: Vec<EvidenceLink>,
}

/// 申请及其来源；交接历史按申请独立读取，避免把不同聚合的锁混在一起。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvoiceRequestState {
    pub request: InvoiceRequest,
    pub sources: Vec<InvoiceRequestSource>,
}

/// 交接及只追加的尝试历史。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvoiceHandoffState {
    pub handoff: InvoiceHandoff,
    pub attempts: Vec<InvoiceHandoffAttempt>,
    #[serde(default)]
    pub reconciled: bool,
}

/// 外部事件应用结果；Duplicate 必须携带原始持久化事件。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvoiceEventResult {
    pub disposition: ExternalInvoiceEventDisposition,
    pub event: ExternalInvoiceEvent,
    pub invoice: ExternalInvoice,
    pub request: InvoiceRequestState,
}

/// 开票交接的只读查询。拆成独立 trait，让 PostgreSQL/SQLite 可以在各自模块中实现，
/// 同时仍通过 `Database` supertrait 对业务服务保持单一数据库入口。
#[async_trait]
pub trait InvoiceDatabase: Send + Sync {
    async fn get_invoice_request(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        request_id: DocumentId,
    ) -> Result<Option<InvoiceRequestState>, AppError>;
    async fn list_invoice_requests(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
    ) -> Result<Vec<InvoiceRequestState>, AppError>;
    async fn get_invoice_handoff(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        handoff_id: DocumentId,
    ) -> Result<Option<InvoiceHandoffState>, AppError>;
    async fn list_invoice_handoffs(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        request_id: DocumentId,
    ) -> Result<Vec<InvoiceHandoffState>, AppError>;
    async fn get_external_invoice(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        external_invoice_id: DocumentId,
    ) -> Result<Option<ExternalInvoice>, AppError>;
    async fn list_external_invoices(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        request_id: Option<DocumentId>,
    ) -> Result<Vec<ExternalInvoice>, AppError>;
    async fn list_external_invoice_events(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        external_invoice_id: DocumentId,
    ) -> Result<Vec<ExternalInvoiceEvent>, AppError>;
}

/// 盘具资产、押金台账与企业开关的只读查询。
/// 与开票查询一样独立成 supertrait，两个数据库可以在各自模块中实现。
#[async_trait]
pub trait ReelAssetDatabase: Send + Sync {
    async fn get_company_settings(&self, tenant_id: TenantId) -> Result<CompanySettings, AppError>;
    async fn list_reel_assets(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
    ) -> Result<Vec<ReelAssetState>, AppError>;
    async fn get_reel_asset(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        asset_id: DocumentId,
    ) -> Result<Option<ReelAssetState>, AppError>;
    async fn partner_exists(
        &self,
        tenant_id: TenantId,
        partner_id: PartnerId,
    ) -> Result<bool, AppError>;
}

/// 数据库连接（连接池）。只读查询直接在这里，写操作先 `begin()`。
#[async_trait]
pub trait Database: Send + Sync + InvoiceDatabase + ReelAssetDatabase {
    /// SQLite 实现必须使用 BEGIN IMMEDIATE；PostgreSQL 写事务由本 trait 的
    /// `*_for_update` 契约使用 SELECT ... FOR UPDATE，并按单据→盘号→余额→成本层加锁。
    async fn begin(&self) -> Result<Box<dyn Transaction>, AppError>;

    fn knowledge_store(&self) -> Option<Arc<dyn crate::services::knowledge::KnowledgeStore>> {
        None
    }

    /// AI 租户用量控制的生产存储；未实现时运行时必须拒绝 AI 请求，不能退回进程内计数。
    fn ai_usage_store(&self) -> Option<Arc<dyn crate::ai_control::AiUsageStore>> {
        None
    }

    async fn find_company(&self) -> Result<Option<Company>, AppError>;
    async fn list_warehouses(&self, tenant_id: TenantId) -> Result<Vec<Warehouse>, AppError>;
    async fn list_skus(&self, tenant_id: TenantId) -> Result<Vec<Sku>, AppError>;
    async fn list_sku_barcodes(
        &self,
        tenant_id: TenantId,
        sku_id: crate::domain::ids::SkuId,
    ) -> Result<Vec<String>, AppError>;
    /// 附件始终同时按租户、组织和 ID/来源读取；不存在或越界统一返回空。
    async fn get_attachment(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        attachment_id: Uuid,
    ) -> Result<Option<Attachment>, AppError>;
    async fn list_attachments(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        source_type: AttachmentSourceType,
        source_id: Uuid,
    ) -> Result<Vec<Attachment>, AppError>;
    /// 按租户读取 SKU 详情（含停用状态）；不存在或跨租户返回 None。
    async fn get_sku(&self, tenant_id: TenantId, sku_id: Uuid) -> Result<Option<Sku>, AppError>;
    /// 读取 SKU 维护审计，供调用方核对 actor、原因和前后值。
    async fn list_sku_audit_events(
        &self,
        tenant_id: TenantId,
        sku_id: Uuid,
    ) -> Result<Vec<AuditEvent>, AppError>;
    /// SKU 维护 Outbox，供契约测试核对事件与业务数据同事务写入。
    async fn list_sku_outbox_events(
        &self,
        tenant_id: TenantId,
    ) -> Result<Vec<OutboxEvent>, AppError>;
    /// 当前组织的仓库补货策略；安全库存只从 SKU 读取。
    async fn list_stock_policies(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
    ) -> Result<Vec<StockPolicy>, AppError> {
        let _ = (tenant_id, organization_id);
        Err(AppError::Storage("当前存储未实现补货策略列表".into()))
    }
    /// 告警 episode 列表；不把历史 resolved episode 合并成一个当前状态。
    async fn list_stock_alerts(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        status: Option<StockAlertStatus>,
    ) -> Result<Vec<StockAlert>, AppError> {
        let _ = (tenant_id, organization_id, status);
        Err(AppError::Storage("当前存储未实现库存告警列表".into()))
    }
    /// 采购建议列表；转换后的建议保留，不自动生成采购订单。
    async fn list_purchase_suggestions(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
    ) -> Result<Vec<PurchaseSuggestion>, AppError> {
        let _ = (tenant_id, organization_id);
        Err(AppError::Storage("当前存储未实现采购建议列表".into()))
    }
    /// 采购申请草稿详情；跨租户/组织返回 None。
    async fn get_purchase_request_draft(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        draft_id: DocumentId,
    ) -> Result<Option<PurchaseRequestDraft>, AppError> {
        let _ = (tenant_id, organization_id, draft_id);
        Err(AppError::Storage("当前存储未实现采购申请草稿查询".into()))
    }
    async fn list_reels(&self, tenant_id: TenantId) -> Result<Vec<CableReel>, AppError>;
    async fn get_import_job(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        import_job_id: DocumentId,
    ) -> Result<Option<ImportJob>, AppError>;
    async fn list_import_jobs(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        status: Option<ImportStatus>,
        target_type: Option<ImportTarget>,
        limit: i64,
    ) -> Result<Vec<ImportJob>, AppError>;
    async fn list_import_rows(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        import_job_id: DocumentId,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<ImportRow>, AppError>;
    async fn get_opening_stock_batch(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        batch_id: DocumentId,
    ) -> Result<Option<OpeningStockBatch>, AppError>;
    async fn find_opening_stock_batch_by_idempotency(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        idempotency_key: &str,
    ) -> Result<Option<OpeningStockBatch>, AppError>;
    async fn list_opening_stock_batches(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        limit: i64,
    ) -> Result<Vec<OpeningStockBatch>, AppError>;
    async fn list_opening_stock_lines(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        batch_id: DocumentId,
    ) -> Result<Vec<OpeningStockLine>, AppError>;
    async fn list_reel_codes(&self, tenant_id: TenantId) -> Result<Vec<String>, AppError>;
    async fn list_warehouse_zones(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        warehouse_id: WarehouseId,
    ) -> Result<Vec<WarehouseZone>, AppError>;
    async fn list_warehouse_racks(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        warehouse_id: WarehouseId,
    ) -> Result<Vec<WarehouseRack>, AppError>;
    async fn list_warehouse_locations(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        warehouse_id: WarehouseId,
    ) -> Result<Vec<WarehouseLocation>, AppError>;
    async fn get_reel_location_move(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        move_id: Uuid,
    ) -> Result<Option<ReelLocationMove>, AppError>;
    async fn list_reel_location_moves(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
    ) -> Result<Vec<ReelLocationMove>, AppError>;
    async fn get_reel(
        &self,
        tenant_id: TenantId,
        reel_id: ReelId,
    ) -> Result<Option<CableReel>, AppError>;
    async fn list_quality_inspections(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        reel_id: ReelId,
    ) -> Result<Vec<QualityInspection>, AppError>;
    async fn list_quality_inspections_for_organization(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
    ) -> Result<Vec<QualityInspection>, AppError>;
    async fn get_quality_inspection(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        inspection_id: DocumentId,
    ) -> Result<Option<QualityInspection>, AppError>;
    async fn list_reel_events(
        &self,
        tenant_id: TenantId,
        reel_id: ReelId,
    ) -> Result<Vec<ReelEvent>, AppError>;
    async fn list_ledger_for_reel(
        &self,
        tenant_id: TenantId,
        reel_id: ReelId,
    ) -> Result<Vec<LedgerEntry>, AppError>;
    async fn get_balance(&self, key: &BalanceKey) -> Result<Option<InventoryBalance>, AppError>;
    /// 按租户、组织和调拨单 ID 读取单据及行；跨组织返回 None。
    async fn get_transfer_order(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        transfer_order_id: DocumentId,
    ) -> Result<Option<(TransferOrder, Vec<TransferOrderLine>)>, AppError>;
    /// 当前组织的调拨单列表（含行），按创建时间倒序。
    async fn list_transfer_orders(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
    ) -> Result<Vec<(TransferOrder, Vec<TransferOrderLine>)>, AppError>;
    /// 读取一张单据的不可变库存流水（含来源仓、在途和目的仓投影）。
    async fn list_ledger_for_document(
        &self,
        tenant_id: TenantId,
        source_document_id: DocumentId,
    ) -> Result<Vec<LedgerEntry>, AppError>;
    async fn list_audit_events(
        &self,
        tenant_id: TenantId,
        target_type: &str,
        target_id: Uuid,
    ) -> Result<Vec<AuditEvent>, AppError>;
    async fn find_idempotency_record(
        &self,
        tenant_id: TenantId,
        key: &str,
    ) -> Result<Option<(String, Option<String>)>, AppError>;
    async fn list_outbox_events(
        &self,
        tenant_id: TenantId,
        event_type: &str,
    ) -> Result<Vec<OutboxEvent>, AppError>;
    async fn claim_outbox_events(
        &self,
        tenant_id: TenantId,
        event_types: &[String],
        lease_token: Uuid,
        lease_until: OffsetDateTime,
        now: OffsetDateTime,
        limit: i64,
    ) -> Result<Vec<OutboxLease>, AppError>;
    async fn acknowledge_outbox_event(
        &self,
        event_id: Uuid,
        lease_token: Uuid,
        now: OffsetDateTime,
    ) -> Result<bool, AppError>;
    async fn retry_outbox_event(
        &self,
        event_id: Uuid,
        lease_token: Uuid,
        now: OffsetDateTime,
        next_attempt_at: OffsetDateTime,
        error: &str,
        retryable: bool,
    ) -> Result<bool, AppError>;
    async fn outbox_stats(&self, tenant_id: TenantId) -> Result<OutboxStats, AppError>;
    async fn outbox_health_stats(&self, tenant_id: TenantId) -> Result<OutboxStats, AppError>;
    async fn get_background_job(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        job_id: DocumentId,
    ) -> Result<Option<BackgroundJob>, AppError>;
    async fn list_background_jobs(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        status: Option<BackgroundJobStatus>,
        limit: i64,
    ) -> Result<Vec<BackgroundJob>, AppError>;
    async fn failed_background_jobs_health(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        limit: i64,
    ) -> Result<Vec<BackgroundJobHealth>, AppError>;
    async fn find_background_job_by_idempotency(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        created_by: UserId,
        kind: &str,
        idempotency_key: &str,
    ) -> Result<Option<BackgroundJob>, AppError>;
    async fn list_expired_background_jobs(
        &self,
        tenant_id: TenantId,
        now: OffsetDateTime,
        limit: i64,
    ) -> Result<Vec<BackgroundJob>, AppError>;
    async fn claim_background_jobs(
        &self,
        tenant_id: TenantId,
        kind: &str,
        lease_token: Uuid,
        lease_until: OffsetDateTime,
        now: OffsetDateTime,
        limit: i64,
    ) -> Result<Vec<BackgroundJobLease>, AppError>;
    async fn renew_background_job(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        job_id: DocumentId,
        lease_token: Uuid,
        lease_until: OffsetDateTime,
    ) -> Result<bool, AppError>;
    /// 当前租户的订单预留；传入订单 ID 时只返回该订单的预留。
    async fn list_stock_reservations(
        &self,
        tenant_id: TenantId,
        order_id: Option<DocumentId>,
    ) -> Result<Vec<StockReservation>, AppError>;

    /// 按租户、组织和计划 ID 读取完整履约聚合；越界统一返回 None。
    async fn get_fulfillment_plan(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        plan_id: DocumentId,
    ) -> Result<Option<FulfillmentPlanState>, AppError>;
    /// 当前组织的履约计划列表，按创建时间倒序。
    async fn list_fulfillment_plans(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
    ) -> Result<Vec<FulfillmentPlanState>, AppError>;
    /// 仅解析任务不可变的计划/计划行归属；写操作必须在事务内重新锁定完整聚合。
    async fn find_picking_task_location(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        task_id: DocumentId,
    ) -> Result<Option<(DocumentId, DocumentId)>, AppError>;
    /// 读取任务的追加式扫码事件，按业务时间、事件 ID 排序。
    async fn list_pick_scan_events(
        &self,
        tenant_id: TenantId,
        task_id: DocumentId,
    ) -> Result<Vec<PickScanEvent>, AppError>;

    async fn find_partner(
        &self,
        tenant_id: TenantId,
        partner_id: PartnerId,
    ) -> Result<Option<BusinessPartner>, AppError>;
    async fn list_partners(
        &self,
        tenant_id: TenantId,
        partner_type: Option<PartnerType>,
    ) -> Result<Vec<BusinessPartner>, AppError>;
    async fn list_partner_contacts(
        &self,
        tenant_id: TenantId,
        partner_id: PartnerId,
    ) -> Result<Vec<PartnerContact>, AppError>;
    /// 按租户和联系人 ID 查找联系人，供旧的两参数删除入口解析真实归属。
    async fn find_partner_contact_by_id(
        &self,
        tenant_id: TenantId,
        contact_id: PartnerId,
    ) -> Result<Option<PartnerContact>, AppError>;
    /// 读取伙伴的审计事件，供资料编辑追溯 actor、原因和前后值。
    async fn list_partner_audit_events(
        &self,
        tenant_id: TenantId,
        partner_id: PartnerId,
    ) -> Result<Vec<AuditEvent>, AppError>;

    /// 按登录名找用户（登录用；跨租户）。
    async fn find_user_by_login(&self, login_name: &str) -> Result<Option<UserAccount>, AppError>;
    /// 租户下的角色目录（含权限点）。
    async fn list_roles(&self, tenant_id: TenantId) -> Result<Vec<Role>, AppError>;
    /// 校验会话令牌哈希，返回会话上下文（过期 / 账号停用返回 None）。
    async fn authenticate_session(
        &self,
        token_hash: &str,
        now: OffsetDateTime,
    ) -> Result<Option<AuthContext>, AppError>;

    /// 用户在租户内的全部权限点（来自其所有角色）。
    async fn permissions_for_user(
        &self,
        tenant_id: TenantId,
        user_id: UserId,
    ) -> Result<Vec<String>, AppError>;

    /// 采购订单列表（含行）。
    async fn list_purchase_orders(
        &self,
        tenant_id: TenantId,
    ) -> Result<Vec<(PurchaseOrder, Vec<PurchaseOrderLine>)>, AppError>;
    /// 收货单列表（含行）。
    async fn list_goods_receipts(
        &self,
        tenant_id: TenantId,
    ) -> Result<Vec<(GoodsReceipt, Vec<GoodsReceiptLine>)>, AppError>;
    /// 采购退货列表（含行）。
    async fn list_purchase_returns(
        &self,
        tenant_id: TenantId,
    ) -> Result<Vec<(PurchaseReturn, Vec<PurchaseReturnLine>)>, AppError>;
    /// 财务往来单据列表。
    async fn list_finance_documents(
        &self,
        tenant_id: TenantId,
    ) -> Result<Vec<FinanceDocument>, AppError>;
    /// 当前组织的应收应付，供列表与导出使用。
    async fn list_finance_documents_for_organization(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
    ) -> Result<Vec<FinanceDocument>, AppError>;
    /// 当前组织财务单据及创建日，供不可变对账单打印快照使用。
    async fn list_finance_documents_for_print(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
    ) -> Result<Vec<FinanceDocumentPrintRow>, AppError>;
    /// 快照时点前已存在的组织内单据，以及该时点分配流水净已结金额。
    ///
    /// `snapshot_before` 是不含边界的时间上界；余额只由分配流水汇总，
    /// 不得回退使用 `finance_documents.settled_amount` 当前投影。已知的晚于
    /// 该边界的作废不会影响历史状态；旧数据 `voided_at IS NULL` 时保守保持作废。
    async fn list_finance_document_snapshots_as_of(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        snapshot_before: OffsetDateTime,
    ) -> Result<Vec<(FinanceDocument, Money)>, AppError>;
    /// 收付款头及不可变分配明细，按收付时间倒序。
    async fn list_finance_payments(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
    ) -> Result<Vec<(FinancePayment, Vec<PaymentAllocation>)>, AppError>;
    /// 销售订单列表（含行）。
    async fn list_sales_orders(
        &self,
        tenant_id: TenantId,
    ) -> Result<Vec<(SalesOrder, Vec<SalesOrderLine>)>, AppError>;
    async fn get_print_job(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        job_id: DocumentId,
    ) -> Result<Option<PrintJob>, AppError>;
    async fn list_print_jobs(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        source_type: Option<PrintSourceType>,
        source_id: Option<DocumentId>,
    ) -> Result<Vec<PrintJob>, AppError>;
    async fn list_sales_quotes(
        &self,
        tenant_id: TenantId,
    ) -> Result<Vec<(SalesQuote, Vec<SalesQuoteLine>)>, AppError>;
    /// 真实销售交付列表（含交付明细）；订单 ID 为 None 时读取整个租户。
    async fn list_sales_deliveries(
        &self,
        tenant_id: TenantId,
        sales_order_id: Option<DocumentId>,
    ) -> Result<Vec<(SalesDelivery, Vec<SalesDeliveryLine>)>, AppError>;
    /// 按租户、组织和物流单 ID 读取完整签收聚合；越界返回 None。
    async fn get_shipment(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        shipment_id: DocumentId,
    ) -> Result<Option<ShipmentState>, AppError>;
    /// 当前组织的物流单聚合，按创建时间倒序。
    async fn list_shipments(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
    ) -> Result<Vec<ShipmentState>, AppError>;
    /// 销售退货列表（含行）。
    async fn list_sales_returns(
        &self,
        tenant_id: TenantId,
    ) -> Result<Vec<(SalesReturn, Vec<SalesReturnLine>)>, AppError>;
    /// 退货生成的 AR 贷项。
    async fn list_sales_return_credits(
        &self,
        tenant_id: TenantId,
    ) -> Result<Vec<SalesReturnCredit>, AppError>;
    /// 0011 之前只有累计交付量的旧数据审计；这些数量不能被伪造为可退货明细。
    async fn list_legacy_sales_delivery_audit(
        &self,
        tenant_id: TenantId,
        sales_order_id: Option<DocumentId>,
    ) -> Result<Vec<LegacySalesDeliveryAudit>, AppError>;
}

/// 开票交接的事务性写方法。拆成独立 trait，避免与统一事务 trait 的实现块重复。
#[async_trait]
pub trait InvoiceTransaction: Send {
    /// 开票申请：租户/组织边界、来源和状态均在当前写事务内校验。
    async fn find_invoice_request_for_update(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        request_id: DocumentId,
    ) -> Result<Option<InvoiceRequestState>, AppError>;
    async fn insert_invoice_request(
        &mut self,
        request: &InvoiceRequest,
        sources: &[InvoiceRequestSource],
    ) -> Result<(), AppError>;
    async fn update_invoice_request(
        &mut self,
        request: &InvoiceRequest,
        expected_version: i64,
    ) -> Result<(), AppError>;
    async fn find_invoice_handoff_for_update(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        handoff_id: DocumentId,
    ) -> Result<Option<InvoiceHandoffState>, AppError>;
    async fn list_invoice_handoffs_in_transaction(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        request_id: DocumentId,
    ) -> Result<Vec<InvoiceHandoff>, AppError>;
    async fn insert_invoice_handoff(&mut self, handoff: &InvoiceHandoff) -> Result<(), AppError>;
    async fn update_invoice_handoff(
        &mut self,
        handoff: &InvoiceHandoff,
        expected_version: i64,
    ) -> Result<(), AppError>;
    /// 开始尝试只插入 sending 快照；不可覆盖已有尝试。
    async fn insert_invoice_handoff_attempt(
        &mut self,
        attempt: &InvoiceHandoffAttempt,
    ) -> Result<(), AppError>;
    /// 完成尝试只允许 sending → 终态一次，并写回一次结果字段。
    async fn complete_invoice_handoff_attempt(
        &mut self,
        attempt: &InvoiceHandoffAttempt,
    ) -> Result<(), AppError>;
    async fn find_external_invoice_for_update(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        external_invoice_id: DocumentId,
    ) -> Result<Option<ExternalInvoice>, AppError>;
    /// 不可变定位信息，调用方随后必须按申请 → 交接 → 外部票顺序加锁。
    async fn find_external_invoice_location(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        external_invoice_id: DocumentId,
    ) -> Result<Option<(DocumentId, DocumentId)>, AppError>;
    async fn insert_external_invoice(&mut self, invoice: &ExternalInvoice) -> Result<(), AppError>;
    async fn update_external_invoice(
        &mut self,
        invoice: &ExternalInvoice,
        expected_version: i64,
    ) -> Result<(), AppError>;
    async fn list_external_invoice_events_in_transaction(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        external_invoice_id: DocumentId,
    ) -> Result<Vec<ExternalInvoiceEvent>, AppError>;
    async fn find_external_invoice_event_by_key(
        &mut self,
        tenant_id: TenantId,
        provider: &str,
        event_id: &str,
    ) -> Result<Option<ExternalInvoiceEvent>, AppError>;
    /// 事件只追加；乱序和冲突必须在调用方被拒绝，不能落库。
    async fn insert_external_invoice_event(
        &mut self,
        event: &ExternalInvoiceEvent,
    ) -> Result<(), AppError>;
    /// 多态来源不建 FK；实现必须检查真实业务表并在 PostgreSQL 锁来源头。
    async fn invoice_source_exists(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        source_type: InvoiceRequestSourceType,
        source_id: DocumentId,
    ) -> Result<bool, AppError>;
    /// 来源可用额减去其他未释放申请占用；不存在或状态不合格返回 None。
    async fn invoice_source_available_amount(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        source_type: InvoiceRequestSourceType,
        source_id: DocumentId,
        excluding_request_id: Option<DocumentId>,
    ) -> Result<Option<Money>, AppError>;
    /// 同一原票下其他有效 credit 的未开票承诺；已开具部分由红冲额覆盖。
    async fn committed_credit_amount(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        original_invoice_id: DocumentId,
        excluding_request_id: Option<DocumentId>,
    ) -> Result<Money, AppError>;
}

/// 盘具资产聚合的事务性写方法。资产、内嵌押金投影与只追加事件必须同一事务保存。
#[async_trait]
pub trait ReelAssetTransaction: Send {
    async fn insert_reel_asset(
        &mut self,
        asset: &ReelAsset,
        deposit: &ReelAssetDeposit,
        events: &[ReelAssetEvent],
    ) -> Result<(), AppError>;
    async fn save_reel_asset(
        &mut self,
        state: &ReelAssetState,
        expected_version: i64,
    ) -> Result<(), AppError>;
    async fn lock_reel_asset(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        asset_id: DocumentId,
    ) -> Result<Option<ReelAssetState>, AppError>;
    async fn lock_company_settings(
        &mut self,
        tenant_id: TenantId,
    ) -> Result<Option<CompanySettings>, AppError>;
    async fn update_company_settings(
        &mut self,
        settings: &CompanySettings,
        expected_version: i64,
    ) -> Result<(), AppError>;
    async fn partner_exists(
        &mut self,
        tenant_id: TenantId,
        partner_id: PartnerId,
    ) -> Result<bool, AppError>;
}

/// 一个数据库事务。库存相关写方法由统一库存服务调用。
#[async_trait]
pub trait Transaction: Send + InvoiceTransaction + ReelAssetTransaction {
    /// 登记幂等键；同一个键但请求内容不同时返回 `AppError::Conflict`。
    async fn claim_idempotency(
        &mut self,
        tenant_id: TenantId,
        key: &str,
        request_hash: &str,
    ) -> Result<IdempotencyClaim, AppError>;
    async fn save_idempotency_response(
        &mut self,
        tenant_id: TenantId,
        key: &str,
        response: &str,
    ) -> Result<(), AppError>;

    /// 专用来源存在性检查；各来源使用真实业务表，不建立多态外键。
    async fn attachment_source_exists(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        source_type: AttachmentSourceType,
        source_id: Uuid,
    ) -> Result<bool, AppError>;
    /// 只允许新增附件；实现不得提供覆盖或物理删除。
    async fn insert_attachment(&mut self, attachment: &Attachment) -> Result<(), AppError>;

    async fn insert_company(&mut self, company: &Company) -> Result<(), AppError>;
    async fn insert_import_job(&mut self, job: &ImportJob) -> Result<(), AppError>;
    async fn lock_import_job(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        import_job_id: DocumentId,
    ) -> Result<Option<ImportJob>, AppError>;
    async fn update_import_job(
        &mut self,
        job: &ImportJob,
        expected_version: i64,
    ) -> Result<(), AppError>;
    async fn replace_import_rows(
        &mut self,
        import_job_id: DocumentId,
        rows: &[ImportRow],
    ) -> Result<(), AppError>;
    /// Appends one bounded scan batch without replacing rows from earlier batches.
    async fn insert_import_rows(&mut self, rows: &[ImportRow]) -> Result<(), AppError>;
    async fn update_import_rows(
        &mut self,
        import_job_id: DocumentId,
        rows: &[ImportRow],
    ) -> Result<(), AppError>;
    async fn lock_opening_stock_batch(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        batch_id: DocumentId,
    ) -> Result<Option<OpeningStockBatch>, AppError>;
    async fn insert_opening_stock_batch(
        &mut self,
        batch: &OpeningStockBatch,
    ) -> Result<(), AppError>;
    async fn update_opening_stock_batch(
        &mut self,
        batch: &OpeningStockBatch,
        expected_version: i64,
    ) -> Result<(), AppError>;
    async fn insert_opening_stock_lines(
        &mut self,
        lines: &[OpeningStockLine],
    ) -> Result<(), AppError>;
    async fn update_opening_stock_lines(
        &mut self,
        lines: &[OpeningStockLine],
    ) -> Result<(), AppError>;
    async fn list_opening_stock_lines_in_transaction(
        &mut self,
        batch_id: DocumentId,
    ) -> Result<Vec<OpeningStockLine>, AppError>;
    async fn opening_stock_file_posted(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        file_sha256: &str,
    ) -> Result<bool, AppError>;
    async fn opening_stock_reel_code_exists(
        &mut self,
        tenant_id: TenantId,
        reel_code: &str,
    ) -> Result<bool, AppError>;
    async fn insert_warehouse(&mut self, warehouse: &Warehouse) -> Result<(), AppError>;
    async fn insert_sku(&mut self, sku: &Sku) -> Result<(), AppError>;
    async fn insert_sku_if_absent(&mut self, sku: &Sku) -> Result<bool, AppError>;
    async fn replace_sku_barcodes(
        &mut self,
        tenant_id: TenantId,
        sku_id: crate::domain::ids::SkuId,
        barcodes: &[String],
    ) -> Result<(), AppError>;
    /// 新建采购、销售、报价、预留和库存业务的统一 SKU 守卫。
    ///
    /// 只返回当前租户的活跃 SKU；停用商品返回业务校验错误，避免修改各业务服务。
    /// 维护详情使用 [`Database::get_sku`]，启停编辑使用 [`Transaction::lock_sku_for_update`]。
    async fn get_sku(&mut self, tenant_id: TenantId, sku_id: Uuid)
        -> Result<Option<Sku>, AppError>;
    /// 维护专用行锁：返回含停用状态的真实 SKU。PostgreSQL 使用 FOR UPDATE，
    /// SQLite 由 BEGIN IMMEDIATE 独占写事务。
    async fn lock_sku_for_update(
        &mut self,
        tenant_id: TenantId,
        sku_id: Uuid,
    ) -> Result<Option<Sku>, AppError>;
    /// 按期望版本 CAS 更新可编辑字段和状态；编码、基本单位不在 UPDATE 列表中。
    /// 两个实现都必须映射 SKU 级 min_stock / safety_stock，不能把它们写入仓库策略。
    async fn update_sku(&mut self, sku: &Sku, expected_version: i64) -> Result<(), AppError>;

    /// 在同一事务读取跨库位/盘号/批次/质量的仓 + SKU 规划输入。
    /// 只能返回该维度的非在途余额；incoming 必须按有效调拨/采购状态过滤。
    async fn get_stock_planning_input(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        warehouse_id: WarehouseId,
        sku_id: crate::domain::ids::SkuId,
    ) -> Result<Option<StockPlanningInput>, AppError> {
        let _ = (tenant_id, organization_id, warehouse_id, sku_id);
        Err(AppError::Storage(
            "当前存储未实现事务内库存规划读模型".into(),
        ))
    }
    /// 刷新/转换前先锁仓库补货策略；PostgreSQL FOR UPDATE，SQLite BEGIN IMMEDIATE。
    async fn lock_stock_policy_for_update(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        warehouse_id: WarehouseId,
        sku_id: crate::domain::ids::SkuId,
    ) -> Result<Option<StockPolicy>, AppError> {
        let _ = (tenant_id, organization_id, warehouse_id, sku_id);
        Err(AppError::Storage("当前存储未实现补货策略行锁".into()))
    }
    async fn insert_stock_policy(&mut self, policy: &StockPolicy) -> Result<(), AppError> {
        let _ = policy;
        Err(AppError::Storage("当前存储未实现补货策略写入".into()))
    }
    async fn update_stock_policy(
        &mut self,
        policy: &StockPolicy,
        expected_version: i64,
    ) -> Result<(), AppError> {
        let _ = (policy, expected_version);
        Err(AppError::Storage("当前存储未实现补货策略 CAS 更新".into()))
    }
    /// 锁当前维度最新 episode；传 episode_no 时锁指定历史 episode。
    /// 新增编号由服务在策略行锁内基于 latest.episode_no + 1 分配。
    async fn find_stock_alert_for_update(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        warehouse_id: WarehouseId,
        sku_id: crate::domain::ids::SkuId,
        episode_no: Option<i64>,
    ) -> Result<Option<StockAlert>, AppError> {
        let _ = (tenant_id, organization_id, warehouse_id, sku_id, episode_no);
        Err(AppError::Storage("当前存储未实现库存告警行锁".into()))
    }
    async fn insert_stock_alert(&mut self, alert: &StockAlert) -> Result<(), AppError> {
        let _ = alert;
        Err(AppError::Storage("当前存储未实现库存告警写入".into()))
    }
    /// 确认 CAS 必须同时匹配 episode + policy_version；不得触碰库存表。
    async fn update_stock_alert(
        &mut self,
        alert: &StockAlert,
        expected_episode_no: i64,
        expected_policy_version: i64,
    ) -> Result<(), AppError> {
        let _ = (alert, expected_episode_no, expected_policy_version);
        Err(AppError::Storage("当前存储未实现库存告警 CAS 更新".into()))
    }
    /// 锁当前维度最新采购建议；刷新在同一策略行锁内更新或新建。
    async fn find_purchase_suggestion_for_update(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        warehouse_id: WarehouseId,
        sku_id: crate::domain::ids::SkuId,
    ) -> Result<Option<PurchaseSuggestion>, AppError> {
        let _ = (tenant_id, organization_id, warehouse_id, sku_id);
        Err(AppError::Storage("当前存储未实现采购建议行锁".into()))
    }
    /// 按建议 ID 加锁，转换时再次核对租户、组织、仓库和 SKU。
    async fn find_purchase_suggestion_by_id_for_update(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        suggestion_id: DocumentId,
    ) -> Result<Option<PurchaseSuggestion>, AppError> {
        let _ = (tenant_id, organization_id, suggestion_id);
        Err(AppError::Storage("当前存储未实现采购建议 ID 行锁".into()))
    }
    async fn insert_purchase_suggestion(
        &mut self,
        suggestion: &PurchaseSuggestion,
    ) -> Result<(), AppError> {
        let _ = suggestion;
        Err(AppError::Storage("当前存储未实现采购建议写入".into()))
    }
    async fn update_purchase_suggestion(
        &mut self,
        suggestion: &PurchaseSuggestion,
        expected_version: i64,
    ) -> Result<(), AppError> {
        let _ = (suggestion, expected_version);
        Err(AppError::Storage("当前存储未实现采购建议 CAS 更新".into()))
    }
    /// 只写采购申请草稿；实现不得创建 purchase_order 或触发供应商发送。
    async fn insert_purchase_request_draft(
        &mut self,
        draft: &PurchaseRequestDraft,
    ) -> Result<(), AppError> {
        let _ = draft;
        Err(AppError::Storage("当前存储未实现采购申请草稿写入".into()))
    }
    /// 按租户和组织读取仓库，防止单据使用其他账套/组织的仓库。
    async fn get_warehouse(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        warehouse_id: WarehouseId,
    ) -> Result<Option<Warehouse>, AppError>;

    async fn find_partner(
        &mut self,
        tenant_id: TenantId,
        partner_id: PartnerId,
    ) -> Result<Option<BusinessPartner>, AppError>;

    /// 锁定客户行，供销售确认与形成应收的写入串行化。
    ///
    /// PostgreSQL 必须使用 `SELECT ... FOR UPDATE`；SQLite 的写事务由
    /// `BEGIN IMMEDIATE` 独占，直接在当前事务内读取即可。内置存储的锁不会
    /// 修改客户版本。兼容默认实现通过同状态版本更新取得数据库行锁，供既有
    /// 外部存储实现继续编译；它不是空实现，也不能替代事务内信用查询。
    async fn lock_partner_for_update(
        &mut self,
        tenant_id: TenantId,
        partner_id: PartnerId,
    ) -> Result<Option<BusinessPartner>, AppError> {
        let partner = self.find_partner(tenant_id, partner_id).await?;
        if let Some(partner) = partner.as_ref() {
            self.update_partner(partner, partner.version).await?;
        }
        Ok(partner)
    }

    /// 在已锁定客户的事务内读取销售信用敞口。
    ///
    /// `current_order_id` 对应的订单不计入其他订单金额；草稿、已交付、
    /// 已关闭和已取消订单也不计入。已交付部分只计入剩余未交付金额，
    /// 从而与已形成的应收避免重复计算。
    async fn sales_credit_exposure(
        &mut self,
        tenant_id: TenantId,
        customer_id: PartnerId,
        current_order_id: DocumentId,
    ) -> Result<SalesCreditExposure, AppError> {
        let _ = (tenant_id, customer_id, current_order_id);
        Err(AppError::Storage(
            "当前存储未实现事务内销售信用敞口查询".into(),
        ))
    }

    /// 新建用户账号并加入租户（密码哈希已由服务层完成）。
    async fn insert_user(
        &mut self,
        tenant_id: TenantId,
        user: &UserAccount,
    ) -> Result<(), AppError>;
    /// 种入角色（编码相同则跳过），返回角色 id。
    async fn upsert_role(&mut self, role: &Role) -> Result<RoleId, AppError>;
    /// 给用户分配角色。
    async fn assign_role(
        &mut self,
        tenant_id: TenantId,
        user_id: UserId,
        role_id: RoleId,
    ) -> Result<(), AppError>;
    /// 创建登录会话（令牌哈希由服务层算好）。
    async fn insert_session(
        &mut self,
        tenant_id: TenantId,
        user_id: UserId,
        token_hash: &str,
        expires_at: OffsetDateTime,
        session_kind: crate::domain::identity::SessionKind,
        device_name: Option<&str>,
    ) -> Result<uuid::Uuid, AppError>;

    /// 发下一个单据编号：`<前缀><期间>-<序号>`（序列表原子自增）。
    async fn next_document_number(
        &mut self,
        tenant_id: TenantId,
        document_type: &str,
        prefix: &str,
    ) -> Result<String, AppError>;

    async fn insert_transfer_order(
        &mut self,
        order: &TransferOrder,
        lines: &[TransferOrderLine],
    ) -> Result<(), AppError>;
    async fn insert_warehouse_zone(&mut self, zone: &WarehouseZone) -> Result<(), AppError>;
    async fn get_warehouse_zone(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        warehouse_id: WarehouseId,
        zone_id: WarehouseZoneId,
    ) -> Result<Option<WarehouseZone>, AppError>;
    async fn find_warehouse_zone_for_update(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        warehouse_id: WarehouseId,
        zone_id: WarehouseZoneId,
    ) -> Result<Option<WarehouseZone>, AppError>;
    /// 按区域当前版本 CAS 更新名称、类型和状态。
    async fn update_warehouse_zone(
        &mut self,
        zone: &WarehouseZone,
        expected_version: i64,
    ) -> Result<(), AppError>;
    /// 停用前检查区域内是否仍有盘号，避免把已分配盘号留在停用区域。
    async fn warehouse_zone_has_reels(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        warehouse_id: WarehouseId,
        zone_id: WarehouseZoneId,
    ) -> Result<bool, AppError>;
    async fn insert_warehouse_rack(&mut self, rack: &WarehouseRack) -> Result<(), AppError>;
    async fn get_warehouse_rack(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        warehouse_id: WarehouseId,
        rack_id: crate::domain::location::WarehouseRackId,
    ) -> Result<Option<WarehouseRack>, AppError>;
    async fn insert_warehouse_location(
        &mut self,
        location: &WarehouseLocation,
    ) -> Result<(), AppError>;
    async fn get_warehouse_location(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        warehouse_id: WarehouseId,
        location_id: WarehouseLocationId,
    ) -> Result<Option<WarehouseLocation>, AppError>;
    async fn insert_reel_location_move(
        &mut self,
        movement: &ReelLocationMove,
    ) -> Result<(), AppError>;
    /// 移库过账首先锁定单据头；PostgreSQL 使用 FOR UPDATE，SQLite 由 BEGIN IMMEDIATE 保证。
    async fn find_reel_location_move_for_update(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        move_id: Uuid,
    ) -> Result<Option<ReelLocationMove>, AppError>;
    /// 只允许草稿按版本 CAS 过账；版本、组织或终态不匹配返回 Conflict。
    async fn update_reel_location_move(
        &mut self,
        movement: &ReelLocationMove,
        expected_version: i64,
    ) -> Result<(), AppError>;
    /// 先锁调拨头再读行；同一单的发出、分行收货和差异关闭因此严格串行。
    async fn find_transfer_order_for_update(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        transfer_order_id: DocumentId,
    ) -> Result<Option<(TransferOrder, Vec<TransferOrderLine>)>, AppError>;
    /// 按版本 CAS 更新调拨头；版本或组织不匹配返回 Conflict。
    async fn update_transfer_order(
        &mut self,
        order: &TransferOrder,
        expected_version: i64,
    ) -> Result<(), AppError>;
    /// 按版本 CAS 更新调拨行的发出/收货成本快照，防止并发超收。
    async fn update_transfer_order_line(
        &mut self,
        line: &TransferOrderLine,
        expected_version: i64,
    ) -> Result<(), AppError>;

    async fn insert_purchase_order(
        &mut self,
        order: &PurchaseOrder,
        lines: &[PurchaseOrderLine],
    ) -> Result<(), AppError>;
    /// 按版本号更新订单状态；版本不匹配返回 Conflict。
    async fn update_purchase_order_status(
        &mut self,
        order: &PurchaseOrder,
        expected_version: i64,
    ) -> Result<(), AppError>;
    /// 采购收货专用：锁定订单头并读取订单行，保证同一订单的收货串行化。
    async fn find_purchase_order_for_update(
        &mut self,
        tenant_id: TenantId,
        order_id: DocumentId,
    ) -> Result<Option<(PurchaseOrder, Vec<PurchaseOrderLine>)>, AppError>;
    /// 按已收盘数原值条件更新，并禁止超过订单行订购盘数。
    async fn update_purchase_order_line_received(
        &mut self,
        tenant_id: TenantId,
        line_id: DocumentId,
        received_reels_delta: u32,
        expected_received_reels: u32,
    ) -> Result<(), AppError>;

    async fn insert_goods_receipt(
        &mut self,
        receipt: &GoodsReceipt,
        lines: &[GoodsReceiptLine],
    ) -> Result<(), AppError>;
    /// 锁定收货单头并读取行；额外返回数据库版本，供过账落章做乐观锁校验。
    async fn find_goods_receipt_for_update(
        &mut self,
        tenant_id: TenantId,
        receipt_id: DocumentId,
    ) -> Result<Option<(GoodsReceipt, Vec<GoodsReceiptLine>, i64)>, AppError>;
    /// 收货单过账落章：仅草稿且版本匹配时状态 → posted 并记录时间。
    async fn mark_goods_receipt_posted(
        &mut self,
        tenant_id: TenantId,
        receipt_id: DocumentId,
        expected_version: i64,
    ) -> Result<(), AppError>;

    async fn insert_purchase_return(
        &mut self,
        document: &PurchaseReturn,
        lines: &[PurchaseReturnLine],
    ) -> Result<(), AppError>;
    /// 锁定退货头并读取行；PostgreSQL 使用 FOR UPDATE，SQLite 由 BEGIN IMMEDIATE 保证。
    async fn find_purchase_return_for_update(
        &mut self,
        tenant_id: TenantId,
        return_id: DocumentId,
    ) -> Result<Option<(PurchaseReturn, Vec<PurchaseReturnLine>, i64)>, AppError>;
    /// 只允许编辑草稿：CAS 更新备注/版本并整单替换退货行。
    async fn update_purchase_return(
        &mut self,
        document: &PurchaseReturn,
        lines: &[PurchaseReturnLine],
        expected_version: i64,
    ) -> Result<(), AppError>;
    /// 按来源状态和版本 CAS 推进退货状态。
    async fn transition_purchase_return(
        &mut self,
        document: &PurchaseReturn,
        expected_status: PurchaseReturnStatus,
        expected_version: i64,
    ) -> Result<(), AppError>;
    /// 过账时落章按累计比例计算的成本快照；不改变退货数量或来源引用。
    async fn update_purchase_return_line_cost(
        &mut self,
        tenant_id: TenantId,
        return_line_id: DocumentId,
        cost_value: crate::domain::quantity::Money,
    ) -> Result<(), AppError>;
    /// 锁定原收货行及收货头，返回累计退货量和原成本层快照。
    async fn lock_purchase_return_source_line(
        &mut self,
        tenant_id: TenantId,
        receipt_line_id: DocumentId,
    ) -> Result<Option<PurchaseReturnSourceLine>, AppError>;
    /// 按原累计退货量/成本条件更新，防止并发超退和成本层重复冲减。
    async fn update_goods_receipt_line_returned(
        &mut self,
        tenant_id: TenantId,
        receipt_line_id: DocumentId,
        returned_qty_delta: Decimal,
        returned_cost_delta: Money,
        expected_returned_qty: Decimal,
        expected_returned_cost: Decimal,
    ) -> Result<(), AppError>;

    async fn insert_finance_document(&mut self, document: &FinanceDocument)
        -> Result<(), AppError>;

    async fn insert_sales_order(
        &mut self,
        order: &SalesOrder,
        lines: &[SalesOrderLine],
    ) -> Result<(), AppError>;
    /// 销售交付专用：锁定订单头并读取订单行，保证同一订单的交付串行化。
    async fn find_sales_order_for_update(
        &mut self,
        tenant_id: TenantId,
        order_id: DocumentId,
    ) -> Result<Option<(SalesOrder, Vec<SalesOrderLine>)>, AppError>;
    /// 为同一销售订单的下一笔出库分配流水行号，避免重复交付覆盖唯一键。
    async fn next_sales_issue_line_no(
        &mut self,
        tenant_id: TenantId,
        order_id: DocumentId,
    ) -> Result<i32, AppError>;
    /// 按版本号更新销售订单状态；版本不匹配返回 Conflict。
    async fn update_sales_order_status(
        &mut self,
        order: &SalesOrder,
        expected_version: i64,
    ) -> Result<(), AppError>;
    /// 更新订单行已交付数量。
    async fn update_sales_order_line_delivered(
        &mut self,
        tenant_id: TenantId,
        line_id: DocumentId,
        delivered_qty: rust_decimal::Decimal,
    ) -> Result<(), AppError>;

    /// 与库存/应收同一事务保存真实交付明细。
    async fn insert_sales_delivery(
        &mut self,
        delivery: &SalesDelivery,
        lines: &[SalesDeliveryLine],
    ) -> Result<(), AppError>;
    /// 按租户/组织/仓库锁定原交付明细，PostgreSQL 使用 FOR UPDATE。
    async fn lock_sales_delivery_line(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        warehouse_id: WarehouseId,
        delivery_line_id: DocumentId,
    ) -> Result<Option<SalesDeliveryLine>, AppError>;
    async fn find_sales_delivery_for_update(
        &mut self,
        tenant_id: TenantId,
        delivery_id: DocumentId,
    ) -> Result<Option<SalesDelivery>, AppError>;
    /// 以原 returned_* 值为条件累计退货数量/成本/贷项，防止并发超退。
    async fn update_sales_delivery_line_returned(
        &mut self,
        line: &SalesDeliveryLine,
        expected_returned_qty: rust_decimal::Decimal,
        expected_returned_cost: crate::domain::quantity::Money,
        expected_returned_credit: crate::domain::quantity::Money,
    ) -> Result<(), AppError>;

    /// 以真实销售交付为锚点同时写入物流头及全部冻结行；一个交付最多一份物流单。
    async fn insert_shipment(
        &mut self,
        shipment: &Shipment,
        lines: &[ShipmentLine],
    ) -> Result<(), AppError>;
    /// 按物流单加锁读取完整聚合；PostgreSQL 使用 FOR UPDATE，SQLite 由 BEGIN IMMEDIATE 保证。
    async fn find_shipment_for_update(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        shipment_id: DocumentId,
    ) -> Result<Option<ShipmentState>, AppError>;
    /// 按出库锚点查找并锁定已有物流单，供幂等创建使用。
    async fn find_shipment_by_delivery_for_update(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        sales_delivery_id: DocumentId,
    ) -> Result<Option<ShipmentState>, AppError>;
    /// 只 CAS 更新承运商、 tracking_no、状态、版本和更新时间；关闭终态不可更新。
    async fn update_shipment(
        &mut self,
        shipment: &Shipment,
        expected_version: i64,
    ) -> Result<(), AppError>;
    /// 在已锁定物流单内分配下一个 sequence 并回写事件；只追加，不提供修改/删除。
    async fn append_tracking_event(&mut self, event: &mut TrackingEvent) -> Result<(), AppError>;
    /// 每物流单最多一份草稿签收，签收头与行必须同事务写入。
    async fn insert_delivery_signoff(
        &mut self,
        signoff: &DeliverySignoff,
        lines: &[SignoffLine],
    ) -> Result<(), AppError>;
    /// 仅草稿可按版本 CAS 更新签收正文；保留原行 ID，confirmed 不可更新。
    async fn update_delivery_signoff(
        &mut self,
        signoff: &DeliverySignoff,
        lines: &[SignoffLine],
        expected_version: i64,
    ) -> Result<(), AppError>;
    async fn insert_delivery_exception(
        &mut self,
        exception: &DeliveryException,
    ) -> Result<(), AppError>;
    /// 异常只允许 open → resolved，并按原版本 CAS 写入解决元数据。
    async fn resolve_delivery_exception(
        &mut self,
        exception: &DeliveryException,
        expected_version: i64,
    ) -> Result<(), AppError>;
    /// 关联既有附件证据；只追加，不提供修改/删除。
    async fn insert_evidence_link(&mut self, link: &EvidenceLink) -> Result<(), AppError>;

    async fn insert_sales_return(
        &mut self,
        returned: &SalesReturn,
        lines: &[SalesReturnLine],
    ) -> Result<(), AppError>;
    async fn find_sales_return_for_update(
        &mut self,
        tenant_id: TenantId,
        return_id: DocumentId,
    ) -> Result<Option<(SalesReturn, Vec<SalesReturnLine>)>, AppError>;
    async fn update_sales_return_status(
        &mut self,
        returned: &SalesReturn,
        expected_version: i64,
    ) -> Result<(), AppError>;
    /// 过账时回填成本、贷项、待检子盘和不可变流水 ID；只允许从未过账行写入一次。
    async fn set_sales_return_line_posting(
        &mut self,
        tenant_id: TenantId,
        return_line_id: DocumentId,
        cost_amount: Money,
        credit_amount: Money,
        returned_reel_id: Option<ReelId>,
        ledger_entry_id: DocumentId,
    ) -> Result<(), AppError>;
    async fn insert_sales_return_credit(
        &mut self,
        credit: &SalesReturnCredit,
    ) -> Result<(), AppError>;

    async fn insert_sales_quote(
        &mut self,
        quote: &SalesQuote,
        lines: &[SalesQuoteLine],
    ) -> Result<(), AppError>;
    /// 报价转换专用：锁定报价头并读取行，避免并发基于同一已接受报价重复建单。
    async fn find_sales_quote_for_update(
        &mut self,
        tenant_id: TenantId,
        quote_id: DocumentId,
    ) -> Result<Option<(SalesQuote, Vec<SalesQuoteLine>)>, AppError>;
    /// 按版本号更新报价单状态。
    async fn update_sales_quote_status(
        &mut self,
        quote: &SalesQuote,
        expected_version: i64,
    ) -> Result<(), AppError>;

    /// 锁定并读取财务单据，收付款在同一事务内校验组织和余额。
    async fn find_finance_document_for_update(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        document_id: DocumentId,
    ) -> Result<Option<FinanceDocument>, AppError>;

    /// 财务单据核销推进：更新已结算金额和状态（带乐观锁）。
    async fn update_finance_document_settled(
        &mut self,
        document: &FinanceDocument,
        expected_version: i64,
    ) -> Result<(), AppError>;
    /// 作废财务单据并持久化准确时间；只允许未核销、无分配历史的正向单据按版本转换。
    async fn mark_finance_document_void(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        document_id: DocumentId,
        expected_version: i64,
        voided_at: OffsetDateTime,
    ) -> Result<(), AppError>;
    /// 锁定收付款头并读取全部分配；PostgreSQL 使用 FOR UPDATE。
    async fn find_finance_payment_for_update(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        payment_id: DocumentId,
    ) -> Result<Option<(FinancePayment, Vec<PaymentAllocation>)>, AppError>;
    /// 在同一事务写入收付款头及全部分配，禁止只写头或只写分配。
    async fn insert_payment(
        &mut self,
        payment: &FinancePayment,
        allocations: &[PaymentAllocation],
    ) -> Result<(), AppError>;
    /// 冲销落章：只允许已过账且尚未冲销的流水，更新状态不删除历史。
    async fn mark_finance_payment_reversed(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        payment_id: DocumentId,
        reversed_at: OffsetDateTime,
    ) -> Result<(), AppError>;

    async fn insert_reel(&mut self, reel: &CableReel) -> Result<(), AppError>;
    /// 迁移专用：按原账面插入盘号（保留剩余长度/成本/版本），不写流水（期初）。
    async fn insert_reel_at(
        &mut self,
        reel: &CableReel,
        remaining_length: rust_decimal::Decimal,
        remaining_cost: crate::domain::quantity::Money,
        version: i64,
    ) -> Result<(), AppError>;
    /// 读取并锁定盘号行（PostgreSQL 用 `FOR UPDATE`；SQLite 事务本身已独占写锁）。
    async fn lock_reel(
        &mut self,
        tenant_id: TenantId,
        reel_id: ReelId,
    ) -> Result<Option<CableReel>, AppError>;
    /// 按版本号更新；`expected_version` 不匹配时返回 `AppError::Conflict`。
    async fn update_reel(
        &mut self,
        reel: &CableReel,
        expected_version: i64,
    ) -> Result<(), AppError>;

    async fn lock_balance(
        &mut self,
        key: &BalanceKey,
    ) -> Result<Option<InventoryBalance>, AppError>;
    /// 余额锁之后按成本层 ID 排序加锁；PostgreSQL 使用 FOR UPDATE，SQLite 不额外等待。
    async fn lock_cost_layers(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        reel_id: ReelId,
    ) -> Result<(), AppError>;
    async fn save_balance(&mut self, balance: &InventoryBalance) -> Result<(), AppError>;

    async fn append_ledger(&mut self, entry: &LedgerEntry) -> Result<(), AppError>;

    async fn insert_stock_reservation(
        &mut self,
        reservation: &StockReservation,
    ) -> Result<(), AppError>;
    /// 锁定单条预留；PostgreSQL 使用 FOR UPDATE，SQLite 由 BEGIN IMMEDIATE 保证。
    async fn find_stock_reservation_for_update(
        &mut self,
        tenant_id: TenantId,
        reservation_id: DocumentId,
    ) -> Result<Option<StockReservation>, AppError>;
    async fn list_stock_reservations_in_transaction(
        &mut self,
        tenant_id: TenantId,
        order_id: Option<DocumentId>,
    ) -> Result<Vec<StockReservation>, AppError>;
    /// 按版本更新预留；版本不匹配返回 Conflict。
    async fn update_stock_reservation(
        &mut self,
        reservation: &StockReservation,
        expected_version: i64,
    ) -> Result<(), AppError>;

    /// 事务内解析拣货任务归属，供写操作锁定完整计划前定位。
    async fn find_picking_task_location(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        task_id: DocumentId,
    ) -> Result<Option<(DocumentId, DocumentId)>, AppError>;
    /// 锁定计划头并读取行、任务、快照历史和最终交付；PostgreSQL 使用 FOR UPDATE。
    async fn find_fulfillment_plan_for_update(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        plan_id: DocumentId,
    ) -> Result<Option<FulfillmentPlanState>, AppError>;
    /// 草稿计划及初始行必须同时写入；分配前不创建任务。
    async fn insert_fulfillment_plan(
        &mut self,
        plan: &FulfillmentPlan,
        lines: &[FulfillmentPlanLine],
    ) -> Result<(), AppError>;
    async fn update_fulfillment_plan(
        &mut self,
        plan: &FulfillmentPlan,
        expected_version: i64,
    ) -> Result<(), AppError>;
    async fn update_fulfillment_plan_line(
        &mut self,
        line: &FulfillmentPlanLine,
        expected_version: i64,
    ) -> Result<(), AppError>;
    async fn insert_picking_task(&mut self, task: &PickingTask) -> Result<(), AppError>;
    /// 任务状态、实测值和当前快照指针按版本 CAS；posted 不可再更新。
    async fn update_picking_task(
        &mut self,
        task: &PickingTask,
        expected_version: i64,
    ) -> Result<(), AppError>;
    /// 追加扫码事件；租户内 scan_key 唯一，不提供修改/删除。
    async fn insert_pick_scan_event(&mut self, event: &PickScanEvent) -> Result<(), AppError>;
    async fn list_pick_scan_events_in_transaction(
        &mut self,
        tenant_id: TenantId,
        task_id: DocumentId,
    ) -> Result<Vec<PickScanEvent>, AppError>;
    /// 复核内容只允许新增；结论/失效元数据按快照原状态 CAS。
    async fn insert_review_snapshot(&mut self, snapshot: &ReviewSnapshot) -> Result<(), AppError>;
    async fn transition_review_snapshot(
        &mut self,
        snapshot: &ReviewSnapshot,
        expected_status: crate::domain::fulfillment::ReviewSnapshotStatus,
    ) -> Result<(), AppError>;
    /// 最终交付行引用真实销售交付行，一个计划行/任务只能过账一次。
    async fn insert_fulfillment_delivery_line(
        &mut self,
        line: &FulfillmentDeliveryLine,
    ) -> Result<(), AppError>;

    async fn insert_quality_inspection(
        &mut self,
        inspection: &QualityInspection,
    ) -> Result<(), AppError>;

    /// 锁定检查记录；PostgreSQL 使用 FOR UPDATE，SQLite 由 BEGIN IMMEDIATE 保证。
    async fn find_quality_inspection_for_update(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        inspection_id: DocumentId,
    ) -> Result<Option<QualityInspection>, AppError>;
    /// 在已锁盘号的事务内读取该盘检查历史，供待审批唯一性检查。
    async fn list_quality_inspections_in_transaction(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        reel_id: ReelId,
    ) -> Result<Vec<QualityInspection>, AppError>;
    /// 仅待审批且版本匹配时落审批章；终态不可再变更。
    async fn transition_quality_inspection(
        &mut self,
        inspection: &QualityInspection,
        expected_status: QualityInspectionStatus,
        expected_version: i64,
    ) -> Result<(), AppError>;

    async fn append_reel_event(&mut self, event: &ReelEvent) -> Result<(), AppError>;
    async fn insert_print_job(&mut self, job: &PrintJob) -> Result<(), AppError>;
    async fn find_print_job_for_update(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        job_id: DocumentId,
    ) -> Result<Option<PrintJob>, AppError>;
    async fn update_print_job(
        &mut self,
        job: &PrintJob,
        expected_version: i64,
    ) -> Result<(), AppError>;
    async fn append_audit(&mut self, event: &AuditEvent) -> Result<(), AppError>;
    async fn append_outbox(&mut self, event: &OutboxEvent) -> Result<(), AppError>;
    async fn append_outbox_with_metadata(
        &mut self,
        event: &OutboxEvent,
        metadata: &OutboxMetadata,
    ) -> Result<(), AppError>;
    async fn insert_background_job(&mut self, job: &BackgroundJob) -> Result<(), AppError>;
    async fn lock_background_job(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        job_id: DocumentId,
    ) -> Result<Option<BackgroundJob>, AppError>;
    async fn update_background_job(
        &mut self,
        job: &BackgroundJob,
        expected_version: i64,
        expected_lease_token: Option<Uuid>,
    ) -> Result<(), AppError>;

    async fn insert_partner(&mut self, partner: &BusinessPartner) -> Result<(), AppError>;
    /// 按版本号更新伙伴资料和状态；版本不匹配返回 `AppError::Conflict`。
    async fn update_partner(
        &mut self,
        partner: &BusinessPartner,
        expected_version: i64,
    ) -> Result<(), AppError>;
    async fn insert_partner_contact(&mut self, contact: &PartnerContact) -> Result<(), AppError>;
    /// 删除联系人时必须同时匹配租户、伙伴和联系人；零影响返回 `NotFound`。
    async fn delete_partner_contact(
        &mut self,
        tenant_id: TenantId,
        partner_id: PartnerId,
        contact_id: PartnerId,
    ) -> Result<(), AppError>;

    async fn commit(self: Box<Self>) -> Result<(), AppError>;
}
