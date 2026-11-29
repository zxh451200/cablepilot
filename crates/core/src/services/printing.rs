//! 打印快照与任务生命周期：授权、脱敏、冻结、审计和乐观锁。

use crate::domain::identity::{permission, AuthContext};
use crate::domain::ids::{
    new_id, DocumentId, OrganizationId, PartnerId, ReelId, SkuId, TenantId, WarehouseId,
};
use crate::domain::master::{Company, Sku, Warehouse};
use crate::domain::partner::{BusinessPartner, PartnerType};
use crate::domain::print::{
    prepare, PrintCommand, PrintDocumentRef, PrintError, PrintFailure, PrintJob, PrintPrinter,
    PrintSourceType, PrintTemplateRef,
};
use crate::domain::purchase::FinanceDirection;
use crate::domain::quantity::Money;
use crate::domain::reel::CableReel;
use crate::repository::{AuditEvent, Database, FinanceDocumentPrintRow, IdempotencyClaim};
use crate::AppError;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use time::OffsetDateTime;
use uuid::Uuid;

const SALES_ORDER_TEMPLATE_ID: Uuid = Uuid::from_u128(0x7d8511b4_d9a2_4b32_9d44_3fd7272db610);
pub const PURCHASE_ORDER_TEMPLATE_ID: Uuid =
    Uuid::from_u128(0xb0be1d1c_9a6f_4c86_8d42_b732d54c8c21);
pub const GOODS_RECEIPT_TEMPLATE_ID: Uuid = Uuid::from_u128(0x18b4d7ca_4658_4f6a_9db1_14dcad781201);
pub const SALES_DELIVERY_TEMPLATE_ID: Uuid =
    Uuid::from_u128(0x940d3e62_7c25_4f58_8a1e_bbc19816f502);
pub const TRANSFER_ORDER_TEMPLATE_ID: Uuid =
    Uuid::from_u128(0x6c2e95a0_51f4_4cc7_b641_7f225e730903);
pub const REEL_TEMPLATE_ID: Uuid = Uuid::from_u128(0xc761a935_04d8_4b6f_8a9e_0fe343a51104);
pub const STOCK_COUNT_TEMPLATE_ID: Uuid =
    Uuid::from_u128(0x2af8_b465_03c1_47de_a75d_81c2_c7bb_9105);
pub const PARTNER_STATEMENT_TEMPLATE_ID: Uuid =
    Uuid::from_u128(0xe5a9134d_78d2_4c68_b6f0_12b8547ea906);
pub const SALES_QUOTE_TEMPLATE_ID: Uuid = Uuid::from_u128(0x8ac4e62f_7b19_4d86_a30d_f64b39d7c521);
pub const QUALITY_INSPECTION_TEMPLATE_ID: Uuid =
    Uuid::from_u128(0xf27b8c15_90a6_4f2d_b1a7_5e42c3d986ab);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreparePrintCommand {
    pub source_type: PrintSourceType,
    pub source_id: DocumentId,
    pub source_version: i64,
    pub command: PrintCommand,
    pub terminal_id: String,
}

#[derive(Clone)]
pub struct PrintService {
    db: Arc<dyn Database>,
}

impl PrintService {
    pub fn new(db: Arc<dyn Database>) -> Self {
        Self { db }
    }

    pub async fn prepare(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        actor: &AuthContext,
        request: PreparePrintCommand,
    ) -> Result<PrintJob, AppError> {
        self.prepare_with_key(
            tenant_id,
            organization_id,
            actor,
            request,
            &new_id().to_string(),
        )
        .await
    }

    pub async fn prepare_with_key(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        actor: &AuthContext,
        request: PreparePrintCommand,
        idempotency_key: &str,
    ) -> Result<PrintJob, AppError> {
        actor.require(permission::PRINT_DOCUMENT)?;
        if actor.tenant_id != tenant_id {
            return Err(AppError::Forbidden("不能打印其他租户的单据".into()));
        }
        if idempotency_key.trim().is_empty() || idempotency_key.chars().count() > 200 {
            return Err(AppError::Validation(
                "Idempotency-Key 不能为空且不超过 200 字符".into(),
            ));
        }
        require_source_permission(request.source_type, actor)?;
        let request_hash = hex::encode(Sha256::digest(
            serde_json::to_vec(&(
                tenant_id,
                organization_id,
                actor.user_id,
                &actor.authorization,
                &request,
            ))
            .map_err(|error| AppError::Storage(error.to_string()))?,
        ));
        if let Some(job) = self
            .replay_saved(
                tenant_id,
                idempotency_key,
                &request_hash,
                "幂等打印任务无法解析",
            )
            .await?
        {
            return Ok(job);
        }
        let (dto, template_id) = match request.source_type {
            PrintSourceType::SalesQuote => (
                self.sales_quote_dto(tenant_id, organization_id, actor, &request)
                    .await?,
                SALES_QUOTE_TEMPLATE_ID,
            ),
            PrintSourceType::QualityInspection => (
                self.quality_inspection_dto(tenant_id, organization_id, actor, &request)
                    .await?,
                QUALITY_INSPECTION_TEMPLATE_ID,
            ),
            PrintSourceType::SalesOrder => (
                self.sales_order_dto(tenant_id, organization_id, actor, &request)
                    .await?,
                SALES_ORDER_TEMPLATE_ID,
            ),
            PrintSourceType::PurchaseOrder => (
                self.purchase_order_dto(tenant_id, organization_id, actor, &request)
                    .await?,
                PURCHASE_ORDER_TEMPLATE_ID,
            ),
            PrintSourceType::GoodsReceipt => (
                self.goods_receipt_dto(tenant_id, organization_id, actor, &request)
                    .await?,
                GOODS_RECEIPT_TEMPLATE_ID,
            ),
            PrintSourceType::SalesDelivery => (
                self.sales_delivery_dto(tenant_id, organization_id, actor, &request)
                    .await?,
                SALES_DELIVERY_TEMPLATE_ID,
            ),
            PrintSourceType::TransferOrder => (
                self.transfer_order_dto(tenant_id, organization_id, actor, &request)
                    .await?,
                TRANSFER_ORDER_TEMPLATE_ID,
            ),
            PrintSourceType::Reel => (
                self.reel_dto(tenant_id, organization_id, actor, &request)
                    .await?,
                REEL_TEMPLATE_ID,
            ),
            PrintSourceType::StockCount => (
                self.stock_count_dto(tenant_id, organization_id, actor, &request)
                    .await?,
                STOCK_COUNT_TEMPLATE_ID,
            ),
            PrintSourceType::PartnerStatement => (
                self.partner_statement_dto(tenant_id, organization_id, actor, &request)
                    .await?,
                PARTNER_STATEMENT_TEMPLATE_ID,
            ),
        };
        let job = prepare(
            PrintDocumentRef {
                source_type: request.source_type,
                source_id: request.source_id,
                source_version: request.source_version,
            },
            dto,
            PrintTemplateRef {
                template_id,
                template_version: 1,
            },
            request.command,
            crate::domain::print::PrintContext {
                tenant_id,
                organization_id,
                actor_user_id: actor.user_id,
                terminal_id: request.terminal_id,
                prepared_at: OffsetDateTime::now_utc(),
            },
        )
        .map_err(print_error)?;
        let mut tx = self.db.begin().await?;
        match tx
            .claim_idempotency(tenant_id, idempotency_key, &request_hash)
            .await?
        {
            IdempotencyClaim::Replay(json) => {
                return serde_json::from_str(&json)
                    .map_err(|error| AppError::Storage(format!("幂等打印任务无法解析：{error}")));
            }
            IdempotencyClaim::New => {}
        }
        tx.insert_print_job(&job).await?;
        let detail = serde_json::json!({
            "job_id": job.id,
            "source_type": job.snapshot().document.source_type,
            "source_id": job.snapshot().document.source_id,
            "source_version": job.snapshot().document.source_version,
            "template_id": job.snapshot().template.template_id,
            "template_version": job.snapshot().template.template_version,
            "canonical_sha256": job.snapshot().canonical_sha256,
        });
        tx.append_audit(&audit(
            tenant_id,
            actor,
            "document.print.prepared",
            job.id,
            detail,
        ))
        .await?;
        let response =
            serde_json::to_string(&job).map_err(|error| AppError::Storage(error.to_string()))?;
        tx.save_idempotency_response(tenant_id, idempotency_key, &response)
            .await?;
        tx.commit().await?;
        Ok(job)
    }

    pub async fn get(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        actor: &AuthContext,
        job_id: DocumentId,
    ) -> Result<PrintJob, AppError> {
        actor.require(permission::PRINT_DOCUMENT)?;
        let job = self
            .db
            .get_print_job(tenant_id, organization_id, job_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("打印任务 {job_id}")))?;
        self.require_job_scope(organization_id, actor, &job)?;
        Ok(job)
    }

    pub async fn list(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        actor: &AuthContext,
        source_type: Option<PrintSourceType>,
        source_id: Option<DocumentId>,
    ) -> Result<Vec<PrintJob>, AppError> {
        actor.require(permission::PRINT_DOCUMENT)?;
        let jobs = self
            .db
            .list_print_jobs(tenant_id, organization_id, source_type, source_id)
            .await?;
        jobs.into_iter()
            .filter(|job| self.require_job_scope(organization_id, actor, job).is_ok())
            .map(Ok)
            .collect()
    }

    pub async fn begin_render(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        actor: &AuthContext,
        job_id: DocumentId,
        expected_version: i64,
        printer: PrintPrinter,
    ) -> Result<PrintJob, AppError> {
        let mut job = self.get(tenant_id, organization_id, actor, job_id).await?;
        job.begin_render(printer, OffsetDateTime::now_utc())
            .map_err(print_error)?;
        self.save(
            tenant_id,
            organization_id,
            actor,
            job,
            expected_version,
            "document.print.started",
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn mark_spooled(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        actor: &AuthContext,
        job_id: DocumentId,
        expected_version: i64,
        pages: u32,
        output_sha256: String,
    ) -> Result<PrintJob, AppError> {
        let mut job = self.get(tenant_id, organization_id, actor, job_id).await?;
        job.mark_spooled(pages, output_sha256, OffsetDateTime::now_utc())
            .map_err(print_error)?;
        self.save(
            tenant_id,
            organization_id,
            actor,
            job,
            expected_version,
            "document.print.spooled",
        )
        .await
    }

    pub async fn fail(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        actor: &AuthContext,
        job_id: DocumentId,
        expected_version: i64,
        error: PrintFailure,
    ) -> Result<PrintJob, AppError> {
        let mut job = self.get(tenant_id, organization_id, actor, job_id).await?;
        job.fail(error, OffsetDateTime::now_utc())
            .map_err(print_error)?;
        self.save(
            tenant_id,
            organization_id,
            actor,
            job,
            expected_version,
            "document.print.failed",
        )
        .await
    }

    pub async fn retry(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        actor: &AuthContext,
        job_id: DocumentId,
        expected_version: i64,
        printer: PrintPrinter,
    ) -> Result<PrintJob, AppError> {
        let mut job = self.get(tenant_id, organization_id, actor, job_id).await?;
        job.retry(printer, OffsetDateTime::now_utc())
            .map_err(print_error)?;
        self.save(
            tenant_id,
            organization_id,
            actor,
            job,
            expected_version,
            "document.print.retried",
        )
        .await
    }

    pub async fn cancel(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        actor: &AuthContext,
        job_id: DocumentId,
        expected_version: i64,
    ) -> Result<PrintJob, AppError> {
        let mut job = self.get(tenant_id, organization_id, actor, job_id).await?;
        job.cancel(OffsetDateTime::now_utc()).map_err(print_error)?;
        self.save(
            tenant_id,
            organization_id,
            actor,
            job,
            expected_version,
            "document.print.cancelled",
        )
        .await
    }

    pub async fn record_export(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        actor: &AuthContext,
        job_id: DocumentId,
        expected_version: i64,
        output_sha256: String,
    ) -> Result<PrintJob, AppError> {
        self.record_export_with_key(
            tenant_id,
            organization_id,
            actor,
            job_id,
            expected_version,
            output_sha256,
            &new_id().to_string(),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn record_export_with_key(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        actor: &AuthContext,
        job_id: DocumentId,
        expected_version: i64,
        output_sha256: String,
        idempotency_key: &str,
    ) -> Result<PrintJob, AppError> {
        actor.require(permission::PRINT_DOCUMENT)?;
        if actor.tenant_id != tenant_id {
            return Err(AppError::Forbidden("不能记录其他租户的打印任务".into()));
        }
        if output_sha256.len() != 64 || !output_sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(AppError::Validation("PDF 输出 SHA-256 不合法".into()));
        }
        if idempotency_key.trim().is_empty() || idempotency_key.chars().count() > 200 {
            return Err(AppError::Validation(
                "Idempotency-Key 不能为空且不超过 200 字符".into(),
            ));
        }
        let request_hash = hex::encode(Sha256::digest(
            serde_json::to_vec(&(
                tenant_id,
                organization_id,
                actor.user_id,
                &actor.authorization,
                job_id,
                expected_version,
                &output_sha256,
            ))
            .map_err(|error| AppError::Storage(error.to_string()))?,
        ));
        if let Some(job) = self
            .replay_saved(
                tenant_id,
                idempotency_key,
                &request_hash,
                "幂等 PDF 导出记录无法解析",
            )
            .await?
        {
            self.require_job_scope(organization_id, actor, &job)?;
            return Ok(job);
        }
        let job = self.get(tenant_id, organization_id, actor, job_id).await?;
        if job.version != expected_version {
            return Err(AppError::Conflict(
                "打印任务版本已变化，请刷新后重试".into(),
            ));
        }
        let mut tx = self.db.begin().await?;
        match tx
            .claim_idempotency(tenant_id, idempotency_key, &request_hash)
            .await?
        {
            IdempotencyClaim::Replay(json) => {
                return serde_json::from_str(&json).map_err(|error| {
                    AppError::Storage(format!("幂等 PDF 导出记录无法解析：{error}"))
                });
            }
            IdempotencyClaim::New => {}
        }
        tx.append_audit(&audit(
            tenant_id,
            actor,
            "document.print.exported",
            job.id,
            serde_json::json!({
                "job_id": job.id,
                "canonical_sha256": job.snapshot().canonical_sha256,
                "output_sha256": output_sha256,
                "pages": job.attempts().last().and_then(|attempt| attempt.pages),
            }),
        ))
        .await?;
        let response =
            serde_json::to_string(&job).map_err(|error| AppError::Storage(error.to_string()))?;
        tx.save_idempotency_response(tenant_id, idempotency_key, &response)
            .await?;
        tx.commit().await?;
        Ok(job)
    }

    async fn replay_saved<T: serde::de::DeserializeOwned>(
        &self,
        tenant_id: TenantId,
        key: &str,
        request_hash: &str,
        parse_error: &str,
    ) -> Result<Option<T>, AppError> {
        let Some((saved_hash, response)) = self.db.find_idempotency_record(tenant_id, key).await?
        else {
            return Ok(None);
        };
        if saved_hash != request_hash {
            return Err(AppError::Conflict(format!(
                "幂等键 {key} 已用于另一个不同的请求"
            )));
        }
        let Some(response) = response else {
            return Err(AppError::Conflict(format!(
                "幂等键 {key} 对应的请求仍在处理中"
            )));
        };
        serde_json::from_str(&response)
            .map(Some)
            .map_err(|error| AppError::Storage(format!("{parse_error}：{error}")))
    }

    async fn goods_receipt_dto(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        actor: &AuthContext,
        request: &PreparePrintCommand,
    ) -> Result<serde_json::Value, AppError> {
        let (receipt, lines) = self
            .db
            .list_goods_receipts(tenant_id)
            .await?
            .into_iter()
            .find(|(receipt, _)| receipt.id == request.source_id)
            .ok_or_else(|| AppError::NotFound(format!("收货单 {}", request.source_id)))?;
        if receipt.tenant_id != tenant_id
            || receipt.organization_id != organization_id
            || receipt.version != request.source_version
        {
            return Err(AppError::Conflict(
                "收货单租户、组织或版本已变化，请刷新后重试".into(),
            ));
        }
        require_object(
            actor,
            "goods_receipt",
            organization_id,
            Some(receipt.warehouse_id),
            receipt.id,
        )?;
        if lines.is_empty() {
            return Err(AppError::Validation("收货单至少要有一行".into()));
        }
        if lines
            .iter()
            .any(|line| line.tenant_id != tenant_id || line.goods_receipt_id != receipt.id)
        {
            return Err(AppError::Validation("收货单行归属无效".into()));
        }
        let company = self.company_for_print(tenant_id, organization_id).await?;
        let warehouse = self
            .warehouse_for_print(tenant_id, organization_id, actor, receipt.warehouse_id)
            .await?;
        let supplier = match receipt.supplier_id {
            Some(id) if actor.allows_object("partner", organization_id, None, None, &[], id) => {
                let partner = self
                    .partner_for_print(tenant_id, organization_id, actor, id)
                    .await?;
                if !matches!(
                    partner.partner_type,
                    PartnerType::Supplier | PartnerType::Both
                ) {
                    return Err(AppError::Validation("收货单伙伴不是供应商".into()));
                }
                Some(partner)
            }
            _ => None,
        };
        let show_cost = actor.allows_field("inventory.cost");
        let mut total_cost = rust_decimal::Decimal::ZERO;
        let mut printed_lines = Vec::with_capacity(lines.len());
        for line in lines {
            let sku = self
                .sku_for_print(tenant_id, organization_id, actor, line.sku_id, warehouse.id)
                .await?;
            let mut value = serde_json::json!({
                "line_no": line.line_no,
                "sku_code": sku.code,
                "name": sku.name,
                "unit": sku.base_unit_code,
                "reel_code": line.reel_code,
                "lot_code": line.lot_code,
                "received_length": line.received_length.value().to_string(),
                "quality_status": line.quality_status.as_code(),
            });
            if show_cost {
                let cost = line.cost_value.value();
                let unit_cost = if line.received_length.is_zero() {
                    rust_decimal::Decimal::ZERO
                } else {
                    cost / line.received_length.value()
                };
                total_cost += cost;
                value["unit_cost"] =
                    serde_json::json!(Money::rounded(unit_cost).value().to_string());
                value["cost_value"] = serde_json::json!(cost.to_string());
            }
            printed_lines.push(value);
        }
        let mut dto = serde_json::json!({
            "schema_version": 1,
            "document_type": "goods_receipt",
            "company": { "name": company.name },
            "document": {
                "id": receipt.id,
                "document_no": receipt.document_no,
                "document_date": receipt.document_date,
                "status": receipt.status.as_code(),
                "version": receipt.version,
                "warehouse_id": receipt.warehouse_id,
                "note": receipt.note,
            },
            "warehouse": { "code": warehouse.code, "name": warehouse.name },
            "lines": printed_lines,
        });
        if let Some(supplier) = supplier {
            dto["supplier"] = partner_json(&supplier, actor);
        }
        if show_cost {
            dto["total_amount"] = serde_json::json!(total_cost.to_string());
        }
        Ok(dto)
    }

    async fn sales_delivery_dto(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        actor: &AuthContext,
        request: &PreparePrintCommand,
    ) -> Result<serde_json::Value, AppError> {
        let (delivery, lines) = self
            .db
            .list_sales_deliveries(tenant_id, None)
            .await?
            .into_iter()
            .find(|(delivery, _)| delivery.id == request.source_id)
            .ok_or_else(|| AppError::NotFound(format!("销售出库单 {}", request.source_id)))?;
        if delivery.tenant_id != tenant_id
            || delivery.organization_id != organization_id
            || delivery.version != request.source_version
        {
            return Err(AppError::Conflict(
                "销售出库单租户、组织或版本已变化，请刷新后重试".into(),
            ));
        }
        require_object(
            actor,
            "sales_delivery",
            organization_id,
            Some(delivery.warehouse_id),
            delivery.id,
        )?;
        if lines.is_empty() {
            return Err(AppError::Validation("销售出库单至少要有一行".into()));
        }
        if lines.iter().any(|line| {
            line.tenant_id != tenant_id
                || line.delivery_id != delivery.id
                || line.sales_order_id != delivery.sales_order_id
                || line.warehouse_id != delivery.warehouse_id
        }) {
            return Err(AppError::Validation("销售出库单行归属无效".into()));
        }
        let company = self.company_for_print(tenant_id, organization_id).await?;
        let customer = self
            .partner_for_print(tenant_id, organization_id, actor, delivery.customer_id)
            .await?;
        if !matches!(
            customer.partner_type,
            PartnerType::Customer | PartnerType::Both
        ) {
            return Err(AppError::Validation("销售出库单伙伴不是客户".into()));
        }
        let warehouse = self
            .warehouse_for_print(tenant_id, organization_id, actor, delivery.warehouse_id)
            .await?;
        let show_cost = actor.allows_field("inventory.cost");
        let show_price = actor.allows_field("sales.unit_price");
        let mut total = rust_decimal::Decimal::ZERO;
        let mut printed_lines = Vec::with_capacity(lines.len());
        for line in lines {
            let sku = self
                .sku_for_print(tenant_id, organization_id, actor, line.sku_id, warehouse.id)
                .await?;
            let reel_code = self
                .reel_code_for_print(tenant_id, organization_id, actor, line.reel_id)
                .await?;
            let mut value = serde_json::json!({
                "line_no": line.line_no,
                "sku_code": sku.code,
                "name": sku.name,
                "unit": sku.base_unit_code,
                "reel_code": reel_code,
                "lot_code": line.lot_code,
                "delivered_qty": line.delivered_qty.value().to_string(),
                "quality_status": line.quality_status,
            });
            if show_cost {
                value["unit_cost"] = serde_json::json!(line.unit_cost.value().to_string());
                value["cost_value"] = serde_json::json!(line.cost_amount.value().to_string());
            }
            if show_price {
                let amount = line.sales_amount.value();
                total += amount;
                value["unit_price"] = serde_json::json!(line.unit_price.value().to_string());
                value["line_amount"] = serde_json::json!(amount.to_string());
            }
            printed_lines.push(value);
        }
        let mut dto = serde_json::json!({
            "schema_version": 1,
            "document_type": "sales_delivery",
            "company": { "name": company.name },
            "document": {
                "id": delivery.id,
                "document_no": delivery.document_no,
                "document_date": calendar_date(&delivery.delivered_at)?,
                "status": "posted",
                "version": delivery.version,
                "warehouse_id": delivery.warehouse_id,
                "note": null,
            },
            "customer": partner_json(&customer, actor),
            "warehouse": { "code": warehouse.code, "name": warehouse.name },
            "lines": printed_lines,
        });
        if show_price {
            dto["total_amount"] = serde_json::json!(total.to_string());
        }
        Ok(dto)
    }

    async fn transfer_order_dto(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        actor: &AuthContext,
        request: &PreparePrintCommand,
    ) -> Result<serde_json::Value, AppError> {
        let (order, lines) = self
            .db
            .get_transfer_order(tenant_id, organization_id, request.source_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("调拨单 {}", request.source_id)))?;
        if order.tenant_id != tenant_id || order.version != request.source_version {
            return Err(AppError::Conflict(
                "调拨单租户或版本已变化，请刷新后重试".into(),
            ));
        }
        require_object(
            actor,
            "transfer_order",
            organization_id,
            Some(order.from_warehouse_id),
            order.id,
        )?;
        if lines.is_empty() {
            return Err(AppError::Validation("调拨单至少要有一行".into()));
        }
        if lines
            .iter()
            .any(|line| line.tenant_id != tenant_id || line.transfer_order_id != order.id)
        {
            return Err(AppError::Validation("调拨单行归属无效".into()));
        }
        let company = self.company_for_print(tenant_id, organization_id).await?;
        let from_warehouse = self
            .warehouse_for_print(tenant_id, organization_id, actor, order.from_warehouse_id)
            .await?;
        let to_warehouse = self
            .warehouse_for_print(tenant_id, organization_id, actor, order.to_warehouse_id)
            .await?;
        let show_cost = actor.allows_field("inventory.cost");
        let mut printed_lines = Vec::with_capacity(lines.len());
        for line in lines {
            let sku = self
                .sku_for_print(
                    tenant_id,
                    organization_id,
                    actor,
                    line.sku_id,
                    from_warehouse.id,
                )
                .await?;
            let reel_code = self
                .reel_code_for_print(tenant_id, organization_id, actor, line.reel_id)
                .await?;
            let mut value = serde_json::json!({
                "line_no": line.line_no,
                "sku_code": sku.code,
                "name": sku.name,
                "unit": sku.base_unit_code,
                "reel_code": reel_code,
                "lot_code": line.lot_code,
                "planned_qty": line.planned_qty.to_string(),
                "shipped_qty": line.shipped_qty.to_string(),
                "received_qty": line.received_qty.to_string(),
                "difference": line.difference_qty.to_string(),
                "quality_status": line.quality_status.as_code(),
            });
            if show_cost {
                value["unit_cost"] = serde_json::json!(line.unit_cost_value.value().to_string());
                value["cost_value"] =
                    serde_json::json!(line.shipped_cost_value.value().to_string());
            }
            printed_lines.push(value);
        }
        Ok(serde_json::json!({
            "schema_version": 1,
            "document_type": "transfer_order",
            "company": { "name": company.name },
            "document": {
                "id": order.id,
                "document_no": order.document_no,
                "document_date": calendar_date(&order.created_at)?,
                "status": order.status.as_code(),
                "version": order.version,
                "from_warehouse_id": order.from_warehouse_id,
                "to_warehouse_id": order.to_warehouse_id,
                "note": order.note,
            },
            "from_warehouse": { "code": from_warehouse.code, "name": from_warehouse.name },
            "to_warehouse": { "code": to_warehouse.code, "name": to_warehouse.name },
            "lines": printed_lines,
        }))
    }

    async fn reel_code_for_print(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        actor: &AuthContext,
        reel_id: Option<ReelId>,
    ) -> Result<Option<String>, AppError> {
        let Some(reel_id) = reel_id else {
            return Ok(None);
        };
        let reel = self
            .db
            .get_reel(tenant_id, reel_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("盘号 {reel_id}")))?;
        if reel.tenant_id != tenant_id {
            return Err(AppError::Conflict("盘号租户已变化，请刷新后重试".into()));
        }
        require_object(
            actor,
            "reel",
            organization_id,
            Some(reel.warehouse_id),
            reel.id,
        )?;
        Ok(Some(reel.reel_code))
    }

    async fn reel_dto(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        actor: &AuthContext,
        request: &PreparePrintCommand,
    ) -> Result<serde_json::Value, AppError> {
        let reel = self
            .db
            .get_reel(tenant_id, request.source_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("盘号 {}", request.source_id)))?;
        if reel.tenant_id != tenant_id || reel.version != request.source_version {
            return Err(AppError::Conflict(
                "盘号租户或版本已变化，请刷新后重试".into(),
            ));
        }
        require_object(
            actor,
            "reel",
            organization_id,
            Some(reel.warehouse_id),
            reel.id,
        )?;
        let company = self.company_for_print(tenant_id, organization_id).await?;
        let warehouse = self
            .warehouse_for_print(tenant_id, organization_id, actor, reel.warehouse_id)
            .await?;
        let sku = self
            .sku_for_print(tenant_id, organization_id, actor, reel.sku_id, warehouse.id)
            .await?;
        let now = OffsetDateTime::now_utc();
        let mut dto = serde_json::json!({
            "schema_version": 1,
            "document_type": "reel",
            "company": { "name": company.name },
            "document": {
                "id": reel.id,
                "document_no": reel.reel_code,
                "document_date": now.date().to_string(),
                "status": reel.status.as_code(),
                "version": reel.version,
                "warehouse_id": reel.warehouse_id,
                "note": null,
            },
            "reel": {
                "id": reel.id,
                "reel_code": reel.reel_code,
                "lot_code": reel.lot_code,
                "original_length": reel.original_length.value().to_string(),
                "remaining_length": reel.remaining_length.value().to_string(),
                "reserved_length": reel.reserved_length.value().to_string(),
                "quality_status": reel.quality_status.as_code(),
                "status": reel.status.as_code(),
                "version": reel.version,
            },
            "sku": {
                "code": sku.code,
                "name": sku.name,
                "unit": sku.base_unit_code,
                "specification": sku.specification,
            },
            "warehouse": { "code": warehouse.code, "name": warehouse.name },
            "lines": [{
                "line_no": 1,
                "sku_code": sku.code,
                "name": sku.name,
                "unit": sku.base_unit_code,
                "reel_code": reel.reel_code,
                "lot_code": reel.lot_code,
                "remaining_length": reel.remaining_length.value().to_string(),
                "reserved_length": reel.reserved_length.value().to_string(),
                "quality_status": reel.quality_status.as_code(),
                "status": reel.status.as_code(),
            }],
        });
        if actor.allows_field("inventory.cost") {
            dto["reel"]["cost_value"] =
                serde_json::json!(reel.remaining_cost_value.value().to_string());
            dto["lines"][0]["cost_value"] =
                serde_json::json!(reel.remaining_cost_value.value().to_string());
        }
        Ok(dto)
    }

    async fn stock_count_dto(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        actor: &AuthContext,
        request: &PreparePrintCommand,
    ) -> Result<serde_json::Value, AppError> {
        require_generated_version(request.source_version)?;
        let warehouse = self
            .warehouse_for_print(tenant_id, organization_id, actor, request.source_id)
            .await?;
        require_object(
            actor,
            "stock_count",
            organization_id,
            Some(warehouse.id),
            warehouse.id,
        )?;
        let company = self.company_for_print(tenant_id, organization_id).await?;
        let reels = self
            .db
            .list_reels(tenant_id)
            .await?
            .into_iter()
            .filter(|reel| reel.tenant_id == tenant_id && reel.warehouse_id == warehouse.id)
            .collect::<Vec<CableReel>>();
        let mut lines = Vec::with_capacity(reels.len());
        for reel in reels {
            require_object(actor, "reel", organization_id, Some(warehouse.id), reel.id)?;
            let sku = self
                .sku_for_print(tenant_id, organization_id, actor, reel.sku_id, warehouse.id)
                .await?;
            lines.push(serde_json::json!({
                "line_no": lines.len() + 1,
                "sku_code": sku.code,
                "name": sku.name,
                "unit": sku.base_unit_code,
                "reel_code": reel.reel_code,
                "lot_code": reel.lot_code,
                "book_qty": reel.remaining_length.value().to_string(),
                "counted_qty": null,
                "difference": null,
                "quality_status": reel.quality_status.as_code(),
                "status": reel.status.as_code(),
            }));
        }
        let now = OffsetDateTime::now_utc();
        let date = now.date().to_string();
        Ok(serde_json::json!({
            "schema_version": 1,
            "document_type": "stock_count",
            "company": { "name": company.name },
            "document": {
                "id": warehouse.id,
                "document_no": format!("SC-{}-{}", warehouse.code, date.replace('-', "")),
                "document_date": date,
                "status": "draft",
                "version": 1,
                "warehouse_id": warehouse.id,
                "note": "盘点打印工作表；不计实盘数、不生成差异调整。",
            },
            "warehouse": { "code": warehouse.code, "name": warehouse.name },
            "lines": lines,
        }))
    }

    async fn partner_statement_dto(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        actor: &AuthContext,
        request: &PreparePrintCommand,
    ) -> Result<serde_json::Value, AppError> {
        require_generated_version(request.source_version)?;
        require_object(
            actor,
            "partner_statement",
            organization_id,
            None,
            request.source_id,
        )?;
        let partner = self
            .partner_for_print(tenant_id, organization_id, actor, request.source_id)
            .await?;
        let rows = self
            .db
            .list_finance_documents_for_print(tenant_id, organization_id)
            .await?
            .into_iter()
            .filter(|row| {
                row.document.tenant_id == tenant_id
                    && row.document.organization_id == organization_id
                    && row.document.partner_id == Some(partner.id)
            })
            .collect::<Vec<_>>();
        let direction = statement_direction(&partner, &rows)?;
        let company = self.company_for_print(tenant_id, organization_id).await?;
        let show_amount = actor.allows_field("finance.amount");
        let mut total_amount = rust_decimal::Decimal::ZERO;
        let mut total_settled = rust_decimal::Decimal::ZERO;
        let mut total_outstanding = rust_decimal::Decimal::ZERO;
        let mut lines = Vec::with_capacity(rows.len());
        for row in rows {
            let document = row.document;
            if document.direction != direction {
                return Err(AppError::Validation("对账单财务单据方向不一致".into()));
            }
            require_object(
                actor,
                "finance_document",
                organization_id,
                None,
                document.id,
            )?;
            let outstanding = document.amount.value() - document.settled_amount.value();
            let due_date = document
                .due_date
                .clone()
                .unwrap_or_else(|| row.document_date.clone());
            let mut value = serde_json::json!({
                "line_no": lines.len() + 1,
                "document_id": document.id,
                "document_no": document.document_no,
                "document_date": row.document_date,
                "due_date": due_date,
                "direction": document.direction.as_code(),
                "status": document.status.as_code(),
            });
            if show_amount {
                total_amount += document.amount.value();
                total_settled += document.settled_amount.value();
                total_outstanding += outstanding;
                value["amount"] = serde_json::json!(document.amount.value().to_string());
                value["settled_amount"] =
                    serde_json::json!(document.settled_amount.value().to_string());
                value["outstanding"] = serde_json::json!(outstanding.to_string());
            }
            lines.push(value);
        }
        let now = OffsetDateTime::now_utc();
        let date = now.date().to_string();
        let mut dto = serde_json::json!({
            "schema_version": 1,
            "document_type": "partner_statement",
            "company": { "name": company.name },
            "document": {
                "id": partner.id,
                "document_no": format!("PS-{}-{}", partner.partner_code, date.replace('-', "")),
                "document_date": date,
                "status": "generated",
                "version": 1,
                "direction": direction.as_code(),
                "note": "按当前组织应收应付生成的打印对账单。",
            },
            "partner": partner_json(&partner, actor),
            "lines": lines,
        });
        if show_amount {
            dto["total_amount"] = serde_json::json!(total_amount.to_string());
            dto["totals"] = serde_json::json!({
                "amount": total_amount.to_string(),
                "settled_amount": total_settled.to_string(),
                "outstanding": total_outstanding.to_string(),
            });
        }
        Ok(dto)
    }

    async fn company_for_print(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
    ) -> Result<Company, AppError> {
        self.db
            .find_company()
            .await?
            .filter(|company| {
                company.tenant_id == tenant_id && company.organization_id == organization_id
            })
            .ok_or_else(|| AppError::NotFound("企业账套".into()))
    }

    async fn warehouse_for_print(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        actor: &AuthContext,
        warehouse_id: WarehouseId,
    ) -> Result<Warehouse, AppError> {
        let warehouse = self
            .db
            .list_warehouses(tenant_id)
            .await?
            .into_iter()
            .find(|warehouse| {
                warehouse.id == warehouse_id
                    && warehouse.tenant_id == tenant_id
                    && warehouse.organization_id == organization_id
            })
            .ok_or_else(|| AppError::NotFound(format!("仓库 {warehouse_id}")))?;
        require_object(
            actor,
            "warehouse",
            organization_id,
            Some(warehouse.id),
            warehouse.id,
        )?;
        Ok(warehouse)
    }

    async fn partner_for_print(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        actor: &AuthContext,
        partner_id: PartnerId,
    ) -> Result<BusinessPartner, AppError> {
        let partner = self
            .db
            .find_partner(tenant_id, partner_id)
            .await?
            .filter(|partner| partner.tenant_id == tenant_id)
            .ok_or_else(|| AppError::NotFound(format!("业务伙伴 {partner_id}")))?;
        require_object(actor, "partner", organization_id, None, partner.id)?;
        Ok(partner)
    }

    async fn sku_for_print(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        actor: &AuthContext,
        sku_id: SkuId,
        warehouse_id: WarehouseId,
    ) -> Result<Sku, AppError> {
        let sku = self
            .db
            .get_sku(tenant_id, sku_id)
            .await?
            .filter(|sku| sku.tenant_id == tenant_id)
            .ok_or_else(|| AppError::NotFound(format!("商品 {sku_id}")))?;
        require_object(actor, "sku", organization_id, Some(warehouse_id), sku.id)?;
        Ok(sku)
    }

    async fn purchase_order_dto(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        actor: &AuthContext,
        request: &PreparePrintCommand,
    ) -> Result<serde_json::Value, AppError> {
        // 始终从仓储重读来源，不能冻结界面列表或缓存中的单据内容。
        let (order, lines) = self
            .db
            .list_purchase_orders(tenant_id)
            .await?
            .into_iter()
            .find(|(order, _)| order.id == request.source_id)
            .ok_or_else(|| AppError::NotFound(format!("采购订单 {}", request.source_id)))?;
        if order.tenant_id != tenant_id
            || order.organization_id != organization_id
            || order.version != request.source_version
        {
            return Err(AppError::Conflict(
                "采购订单租户、组织或版本已变化，请刷新后重试".into(),
            ));
        }
        if !actor.allows_object(
            "purchase_order",
            organization_id,
            Some(order.warehouse_id),
            None,
            &[],
            order.id,
        ) {
            return Err(AppError::Forbidden("当前授权范围不含此采购订单".into()));
        }
        if lines.is_empty() {
            return Err(AppError::Validation("采购订单至少要有一行".into()));
        }
        if lines
            .iter()
            .any(|line| line.tenant_id != tenant_id || line.purchase_order_id != order.id)
        {
            return Err(AppError::Validation("采购订单行归属无效".into()));
        }
        let company = self.company_for_print(tenant_id, organization_id).await?;
        let supplier = self
            .partner_for_print(tenant_id, organization_id, actor, order.supplier_id)
            .await?;
        if !matches!(
            supplier.partner_type,
            PartnerType::Supplier | PartnerType::Both
        ) {
            return Err(AppError::NotFound(format!("供应商 {}", order.supplier_id)));
        }
        let warehouse = self
            .warehouse_for_print(tenant_id, organization_id, actor, order.warehouse_id)
            .await?;
        let show_amount =
            actor.allows_field("inventory.cost") && actor.allows_field("purchase_price");
        let show_phone = actor.allows_field("partner.phone");
        let mut total = crate::domain::quantity::Money::ZERO;
        let mut printed_lines = Vec::with_capacity(lines.len());
        for line in lines {
            let mut value = serde_json::json!({
                "line_no": line.line_no,
                "sku_code": line.sku_code_snapshot,
                "name": line.name_snapshot,
                "unit": line.base_unit_code,
                "reel_count": line.reel_count,
                "expected_length": line.expected_length.value().to_string(),
                "received_reels": line.received_reels,
            });
            if show_amount {
                let amount = crate::domain::quantity::Money::rounded(
                    rust_decimal::Decimal::from(line.reel_count) * line.unit_cost.value(),
                );
                total = total + amount;
                value["unit_cost"] = serde_json::json!(line.unit_cost.value().to_string());
                value["line_amount"] = serde_json::json!(amount.value().to_string());
            }
            printed_lines.push(value);
        }
        let mut dto = serde_json::json!({
            "schema_version": 1,
            "document_type": "purchase_order",
            "company": { "name": company.name },
            "document": {
                "id": order.id,
                "document_no": order.document_no,
                "document_date": order.document_date,
                "status": order.status.as_code(),
                "version": order.version,
                "warehouse_id": order.warehouse_id,
                "note": order.note,
            },
            "supplier": {
                "id": supplier.id,
                "code": supplier.partner_code,
                "legal_name": supplier.legal_name,
                "display_name": supplier.display_name,
                "phone": if show_phone { supplier.phone } else { None },
            },
            "warehouse": { "code": warehouse.code, "name": warehouse.name },
            "lines": printed_lines,
        });
        if show_amount {
            dto["total_amount"] = serde_json::json!(total.value().to_string());
        }
        Ok(dto)
    }

    async fn sales_quote_dto(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        actor: &AuthContext,
        request: &PreparePrintCommand,
    ) -> Result<serde_json::Value, AppError> {
        let (quote, lines) = self
            .db
            .list_sales_quotes(tenant_id)
            .await?
            .into_iter()
            .find(|(quote, _)| quote.id == request.source_id)
            .ok_or_else(|| AppError::NotFound(format!("销售报价 {}", request.source_id)))?;
        if quote.organization_id != organization_id || quote.version != request.source_version {
            return Err(AppError::Conflict(
                "销售报价组织或版本已变化，请刷新后重试".into(),
            ));
        }
        require_object(
            actor,
            "sales_quote",
            organization_id,
            Some(quote.warehouse_id),
            quote.id,
        )?;
        if lines.is_empty() {
            return Err(AppError::Validation("销售报价至少要有一行".into()));
        }
        if lines
            .iter()
            .any(|line| line.tenant_id != tenant_id || line.sales_quote_id != quote.id)
        {
            return Err(AppError::Validation("销售报价行归属无效".into()));
        }
        let company = self.company_for_print(tenant_id, organization_id).await?;
        let customer = self
            .partner_for_print(tenant_id, organization_id, actor, quote.customer_id)
            .await?;
        if !matches!(
            customer.partner_type,
            PartnerType::Customer | PartnerType::Both
        ) {
            return Err(AppError::NotFound(format!("客户 {}", quote.customer_id)));
        }
        let warehouse = self
            .warehouse_for_print(tenant_id, organization_id, actor, quote.warehouse_id)
            .await?;
        let show_price = actor.allows_field("sales.unit_price");
        let mut total = rust_decimal::Decimal::ZERO;
        let mut printed_lines = Vec::with_capacity(lines.len());
        for line in lines {
            let amount = line.quoted_qty.value() * line.unit_price.value();
            total += amount;
            let mut value = serde_json::json!({
                "line_no": line.line_no,
                "sku_code": line.sku_code_snapshot,
                "name": line.name_snapshot,
                "unit": line.base_unit_code,
                "quoted_qty": line.quoted_qty.value().to_string(),
            });
            if show_price {
                value["unit_price"] = serde_json::json!(line.unit_price.value().to_string());
                value["amount"] = serde_json::json!(amount.to_string());
            }
            printed_lines.push(value);
        }
        let mut dto = serde_json::json!({
            "schema_version": 1,
            "document_type": "sales_quote",
            "company": { "name": company.name },
            "document": {
                "id": quote.id,
                "document_no": quote.document_no,
                "document_date": quote.document_date,
                "valid_until": quote.valid_until,
                "converted_order_id": quote.converted_order_id,
                "status": quote.status.as_code(),
                "version": quote.version,
                "warehouse_id": quote.warehouse_id,
                "note": quote.note,
            },
            "customer": partner_json(&customer, actor),
            "warehouse": { "code": warehouse.code, "name": warehouse.name },
            "lines": printed_lines,
        });
        if show_price {
            dto["total_amount"] = serde_json::json!(total.to_string());
        }
        Ok(dto)
    }

    async fn quality_inspection_dto(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        actor: &AuthContext,
        request: &PreparePrintCommand,
    ) -> Result<serde_json::Value, AppError> {
        let inspection = self
            .db
            .get_quality_inspection(tenant_id, organization_id, request.source_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("质量检验单 {}", request.source_id)))?;
        if inspection.version != request.source_version {
            return Err(AppError::Conflict(
                "质量检验单版本已变化，请刷新后重试".into(),
            ));
        }
        let reel = self
            .db
            .get_reel(tenant_id, inspection.reel_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("盘号 {}", inspection.reel_id)))?;
        require_object(
            actor,
            "quality_inspection",
            organization_id,
            Some(reel.warehouse_id),
            inspection.id,
        )?;
        require_object(
            actor,
            "reel",
            organization_id,
            Some(reel.warehouse_id),
            reel.id,
        )?;
        let company = self.company_for_print(tenant_id, organization_id).await?;
        let warehouse = self
            .warehouse_for_print(tenant_id, organization_id, actor, reel.warehouse_id)
            .await?;
        let sku = self
            .sku_for_print(tenant_id, organization_id, actor, reel.sku_id, warehouse.id)
            .await?;
        Ok(serde_json::json!({
            "schema_version": 1,
            "document_type": "quality_inspection",
            "company": { "name": company.name },
            "document": {
                "id": inspection.id,
                "document_no": format!("QI-{}", inspection.id),
                "document_date": inspection.submitted_at.date().to_string(),
                "status": inspection.status.as_code(),
                "version": inspection.version,
                "warehouse_id": reel.warehouse_id,
                "note": inspection.reason,
            },
            "inspection": {
                "reason": inspection.reason,
                "submitted_by": inspection.submitted_by,
                "submitted_at": inspection.submitted_at,
                "decision_reason": inspection.decision_reason,
                "scrap_disposition": inspection.scrap_disposition.map(|value| value.as_code()),
                "approved_by": inspection.approved_by,
                "decided_at": inspection.decided_at,
            },
            "reel": {
                "id": reel.id,
                "reel_code": reel.reel_code,
                "lot_code": reel.lot_code,
                "original_length": reel.original_length.value().to_string(),
                "remaining_length": reel.remaining_length.value().to_string(),
                "reserved_length": reel.reserved_length.value().to_string(),
                "quality_status": reel.quality_status.as_code(),
                "status": reel.status.as_code(),
            },
            "sku": {
                "code": sku.code,
                "name": sku.name,
                "unit": sku.base_unit_code,
                "specification": sku.specification,
            },
            "warehouse": { "code": warehouse.code, "name": warehouse.name },
            "lines": [{
                "line_no": 1,
                "sku_code": sku.code,
                "name": sku.name,
                "unit": sku.base_unit_code,
                "reel_code": reel.reel_code,
                "lot_code": reel.lot_code,
                "original_length": reel.original_length.value().to_string(),
                "remaining_length": reel.remaining_length.value().to_string(),
                "reserved_length": reel.reserved_length.value().to_string(),
                "quality_status": reel.quality_status.as_code(),
                "status": reel.status.as_code(),
            }],
        }))
    }

    async fn sales_order_dto(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        actor: &AuthContext,
        request: &PreparePrintCommand,
    ) -> Result<serde_json::Value, AppError> {
        let (order, lines) = self
            .db
            .list_sales_orders(tenant_id)
            .await?
            .into_iter()
            .find(|(order, _)| order.id == request.source_id)
            .ok_or_else(|| AppError::NotFound(format!("销售订单 {}", request.source_id)))?;
        if order.organization_id != organization_id || order.version != request.source_version {
            return Err(AppError::Conflict(
                "销售订单组织或版本已变化，请刷新后重试".into(),
            ));
        }
        if !actor.allows_object(
            "sales_order",
            organization_id,
            Some(order.warehouse_id),
            None,
            &[],
            order.id,
        ) {
            return Err(AppError::Forbidden("当前授权范围不含此销售订单".into()));
        }
        let company = self.company_for_print(tenant_id, organization_id).await?;
        let customer = self
            .partner_for_print(tenant_id, organization_id, actor, order.customer_id)
            .await?;
        if !matches!(
            customer.partner_type,
            PartnerType::Customer | PartnerType::Both
        ) {
            return Err(AppError::NotFound(format!("客户 {}", order.customer_id)));
        }
        let warehouse = self
            .warehouse_for_print(tenant_id, organization_id, actor, order.warehouse_id)
            .await?;
        let show_price = actor.allows_field("sales.unit_price");
        let show_phone = actor.allows_field("partner.phone");
        let mut total = rust_decimal::Decimal::ZERO;
        let mut printed_lines = Vec::with_capacity(lines.len());
        for line in lines {
            let amount = line.ordered_qty.value() * line.unit_price.value();
            total += amount;
            let mut value = serde_json::json!({
                "line_no": line.line_no,
                "sku_code": line.sku_code_snapshot,
                "name": line.name_snapshot,
                "unit": line.base_unit_code,
                "ordered_qty": line.ordered_qty.value().to_string(),
                "delivered_qty": line.delivered_qty.value().to_string(),
            });
            if show_price {
                value["unit_price"] = serde_json::json!(line.unit_price.value().to_string());
                value["amount"] = serde_json::json!(amount.to_string());
            }
            printed_lines.push(value);
        }
        let mut dto = serde_json::json!({
            "schema_version": 1,
            "document_type": "sales_order",
            "company": { "name": company.name },
            "order": {
                "id": order.id,
                "document_no": order.document_no,
                "document_date": order.document_date,
                "status": order.status.as_code(),
                "approval_status": order.approval_status.as_code(),
                "version": order.version,
                "warehouse_id": order.warehouse_id,
                "note": order.note,
            },
            "customer": {
                "id": customer.id,
                "code": customer.partner_code,
                "legal_name": customer.legal_name,
                "display_name": customer.display_name,
                "phone": if show_phone { customer.phone } else { None },
            },
            "warehouse": { "code": warehouse.code, "name": warehouse.name },
            "lines": printed_lines,
        });
        if show_price {
            dto["total_amount"] = serde_json::json!(total.to_string());
        }
        Ok(dto)
    }

    fn require_job_scope(
        &self,
        organization_id: OrganizationId,
        actor: &AuthContext,
        job: &PrintJob,
    ) -> Result<(), AppError> {
        if job.snapshot().organization_id != organization_id
            || actor.tenant_id != job.snapshot().tenant_id
        {
            return Err(AppError::Forbidden("打印任务超出当前授权范围".into()));
        }
        require_source_permission(job.snapshot().document.source_type, actor)?;
        let warehouse_id = match job.snapshot().document.source_type {
            PrintSourceType::SalesOrder => {
                job.snapshot().redacted_dto.pointer("/order/warehouse_id")
            }
            PrintSourceType::TransferOrder => job
                .snapshot()
                .redacted_dto
                .pointer("/document/from_warehouse_id"),
            PrintSourceType::PartnerStatement => None,
            _ => job
                .snapshot()
                .redacted_dto
                .pointer("/document/warehouse_id"),
        }
        .and_then(serde_json::Value::as_str)
        .and_then(|value| value.parse().ok());
        if job.snapshot().document.source_type != PrintSourceType::PartnerStatement
            && warehouse_id.is_none()
        {
            return Err(AppError::Storage("打印快照缺少仓库边界".into()));
        }
        if let Some(warehouse_id) = warehouse_id {
            if !actor.allows_warehouse("warehouse", organization_id, warehouse_id) {
                return Err(AppError::Forbidden("当前授权范围不含打印仓库".into()));
            }
        }
        if !actor.allows_object(
            job.snapshot().document.source_type.as_code(),
            organization_id,
            warehouse_id,
            None,
            &[],
            job.snapshot().document.source_id,
        ) {
            return Err(AppError::Forbidden("当前授权范围不含打印任务来源".into()));
        }
        if matches!(
            job.snapshot().document.source_type,
            PrintSourceType::Reel | PrintSourceType::QualityInspection
        ) {
            let reel_id = job
                .snapshot()
                .redacted_dto
                .pointer("/reel/id")
                .and_then(serde_json::Value::as_str)
                .and_then(|value| value.parse().ok())
                .ok_or_else(|| AppError::Storage("打印快照缺少盘号边界".into()))?;
            if !actor.allows_object("reel", organization_id, warehouse_id, None, &[], reel_id) {
                return Err(AppError::Forbidden("当前授权范围不含打印盘号".into()));
            }
        }
        if job.snapshot().document.source_type == PrintSourceType::TransferOrder {
            let to_warehouse_id = job
                .snapshot()
                .redacted_dto
                .pointer("/document/to_warehouse_id")
                .and_then(serde_json::Value::as_str)
                .and_then(|value| value.parse().ok())
                .ok_or_else(|| AppError::Storage("调拨打印快照缺少目的仓边界".into()))?;
            if !actor.allows_warehouse("warehouse", organization_id, to_warehouse_id) {
                return Err(AppError::Forbidden("当前授权范围不含调拨目的仓".into()));
            }
        }
        let partner_pointer = match job.snapshot().document.source_type {
            PrintSourceType::SalesOrder
            | PrintSourceType::SalesQuote
            | PrintSourceType::SalesDelivery => "/customer/id",
            PrintSourceType::PurchaseOrder => "/supplier/id",
            PrintSourceType::GoodsReceipt => "/supplier/id",
            PrintSourceType::PartnerStatement => "/partner/id",
            _ => "",
        };
        let partner_id = if partner_pointer.is_empty() {
            None
        } else {
            job.snapshot()
                .redacted_dto
                .pointer(partner_pointer)
                .and_then(serde_json::Value::as_str)
                .and_then(|value| value.parse().ok())
        };
        if matches!(
            job.snapshot().document.source_type,
            PrintSourceType::SalesOrder
                | PrintSourceType::SalesQuote
                | PrintSourceType::PurchaseOrder
                | PrintSourceType::SalesDelivery
                | PrintSourceType::PartnerStatement
        ) && partner_id.is_none()
        {
            return Err(AppError::Storage("打印快照缺少伙伴边界".into()));
        }
        if let Some(partner_id) = partner_id {
            if !actor.allows_object("partner", organization_id, None, None, &[], partner_id) {
                return Err(AppError::Forbidden("当前授权范围不含打印伙伴".into()));
            }
        }
        Ok(())
    }

    async fn save(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        actor: &AuthContext,
        job: PrintJob,
        expected_version: i64,
        action: &str,
    ) -> Result<PrintJob, AppError> {
        let job_id = job.id;
        let detail = serde_json::json!({
            "job_id": job_id,
            "status": job.status,
            "version": job.version,
            "canonical_sha256": job.snapshot().canonical_sha256,
            "attempt": job.attempts().last(),
        });
        let mut tx = self.db.begin().await?;
        let current = tx
            .find_print_job_for_update(tenant_id, organization_id, job_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("打印任务 {job_id}")))?;
        if current.version != expected_version || current.snapshot() != job.snapshot() {
            return Err(AppError::Conflict("打印任务已被其他终端修改".into()));
        }
        tx.update_print_job(&job, expected_version).await?;
        tx.append_audit(&audit(tenant_id, actor, action, job_id, detail))
            .await?;
        tx.commit().await?;
        Ok(job)
    }
}

fn require_source_permission(
    source_type: PrintSourceType,
    actor: &AuthContext,
) -> Result<(), AppError> {
    match source_type {
        PrintSourceType::SalesOrder | PrintSourceType::SalesQuote => {
            actor.require(permission::SALES_MANAGE)
        }
        PrintSourceType::PurchaseOrder => actor.require(permission::PURCHASE_MANAGE),
        PrintSourceType::GoodsReceipt => actor.require(permission::INVENTORY_RECEIVE),
        PrintSourceType::SalesDelivery => actor.require(permission::SALES_MANAGE),
        PrintSourceType::TransferOrder => {
            actor.require(permission::INVENTORY_ADJUST)?;
            actor.require(permission::INVENTORY_VIEW)
        }
        PrintSourceType::Reel | PrintSourceType::QualityInspection => {
            actor.require(permission::INVENTORY_VIEW)
        }
        PrintSourceType::StockCount => {
            actor.require(permission::INVENTORY_ADJUST)?;
            actor.require(permission::INVENTORY_VIEW)
        }
        PrintSourceType::PartnerStatement => actor.require(permission::FINANCE_VIEW),
    }
}

fn require_object(
    actor: &AuthContext,
    resource: &str,
    organization_id: OrganizationId,
    warehouse_id: Option<WarehouseId>,
    object_id: DocumentId,
) -> Result<(), AppError> {
    if actor.allows_object(
        resource,
        organization_id,
        warehouse_id,
        None,
        &[],
        object_id,
    ) {
        Ok(())
    } else {
        Err(AppError::Forbidden(format!(
            "当前授权范围不含 {resource} 对象"
        )))
    }
}

fn require_generated_version(source_version: i64) -> Result<(), AppError> {
    if source_version == 1 {
        Ok(())
    } else {
        Err(AppError::Conflict(
            "生成式打印工作表没有持久化版本，source_version 必须为 1".into(),
        ))
    }
}

fn calendar_date(value: &str) -> Result<String, AppError> {
    let timestamp = OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339)
        .map_err(|error| AppError::Validation(format!("单据时间不合法：{error}")))?;
    Ok(timestamp.date().to_string())
}

fn partner_json(partner: &BusinessPartner, actor: &AuthContext) -> serde_json::Value {
    serde_json::json!({
        "id": partner.id,
        "code": partner.partner_code,
        "legal_name": partner.legal_name,
        "display_name": partner.display_name,
        "phone": if actor.allows_field("partner.phone") {
            partner.phone.clone()
        } else {
            None
        },
    })
}

fn statement_direction(
    partner: &BusinessPartner,
    rows: &[FinanceDocumentPrintRow],
) -> Result<FinanceDirection, AppError> {
    let mut direction = None;
    for row in rows {
        if direction.is_some_and(|current| current != row.document.direction) {
            return Err(AppError::Validation(
                "同一伙伴同时存在应收和应付，不能生成方向不明的对账单".into(),
            ));
        }
        direction = Some(row.document.direction);
    }
    let direction = direction.unwrap_or(match partner.partner_type {
        PartnerType::Customer => FinanceDirection::Receivable,
        PartnerType::Supplier => FinanceDirection::Payable,
        PartnerType::Both => {
            // 没有往来单据的双向伙伴没有可推断的对账方向。
            FinanceDirection::Receivable
        }
    });
    if partner.partner_type == PartnerType::Both && rows.is_empty() {
        return Err(AppError::Validation(
            "双向伙伴没有往来单据，无法确定应收或应付对账方向".into(),
        ));
    }
    let matches = matches!(
        (partner.partner_type, direction),
        (
            PartnerType::Customer | PartnerType::Both,
            FinanceDirection::Receivable
        ) | (
            PartnerType::Supplier | PartnerType::Both,
            FinanceDirection::Payable
        )
    );
    if !matches {
        return Err(AppError::Validation(
            "伙伴类型与财务单据收付方向不一致".into(),
        ));
    }
    Ok(direction)
}

fn audit(
    tenant_id: TenantId,
    actor: &AuthContext,
    action: &str,
    job_id: DocumentId,
    detail: serde_json::Value,
) -> AuditEvent {
    AuditEvent {
        id: new_id(),
        tenant_id,
        actor_user_id: Some(actor.user_id),
        action: action.into(),
        target_type: "print_job".into(),
        target_id: job_id,
        detail,
        occurred_at: OffsetDateTime::now_utc(),
    }
}

fn print_error(error: PrintError) -> AppError {
    match error {
        PrintError::InvalidTransition { .. } => AppError::Conflict(error.to_string()),
        PrintError::SnapshotHashMismatch => AppError::Storage(error.to_string()),
        _ => AppError::Validation(format!("{}：{error}", error.code())),
    }
}
