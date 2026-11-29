//! #55 开票交接的 PostgreSQL 持久化。
//!
//! 所有写查询都在调用方事务连接上执行。定位信息查询不加锁，随后严格按
//! invoice request -> handoff -> external invoice 的顺序使用 `FOR UPDATE`。

use super::postgres::{to_money, PostgresDatabase, PostgresTransaction};
use super::{db_err, invalid_data};
use async_trait::async_trait;
use cablepilot_core::domain::ids::{DocumentId, OrganizationId, TenantId};
use cablepilot_core::domain::invoice::{
    ExternalInvoice, ExternalInvoiceEvent, ExternalInvoiceEventKind, ExternalInvoiceStatus,
    InvoiceHandoff, InvoiceHandoffAttempt, InvoiceHandoffAttemptStatus, InvoiceHandoffStatus,
    InvoiceRequest, InvoiceRequestKind, InvoiceRequestSource, InvoiceRequestSourceType,
    InvoiceRequestStatus,
};
use cablepilot_core::domain::purchase::{FinanceStatus, GoodsReceiptStatus, PurchaseReturnStatus};
use cablepilot_core::domain::quantity::Money;
use cablepilot_core::domain::sales::{SalesOrderStatus, SalesReturnStatus};
use cablepilot_core::repository::{
    InvoiceDatabase, InvoiceHandoffState, InvoiceRequestState, InvoiceTransaction,
};
use cablepilot_core::AppError;
use rust_decimal::Decimal;
use sqlx::postgres::PgConnection;
use time::OffsetDateTime;
use uuid::Uuid;

const SELECT_INVOICE_REQUEST: &str = "SELECT id, tenant_id, organization_id, document_no, kind, \
    amount, currency, original_invoice_id, status, issued_amount, released_amount, \
    issued_invoice_ids, created_by, created_at, submitted_by, submitted_at, approved_by, approved_at, \
    rejected_by, rejected_at, cancelled_by, cancelled_at, decision_reason, cancellation_reason, \
    last_issued_at, version FROM invoice_requests";
const SELECT_INVOICE_SOURCE: &str =
    "SELECT id, tenant_id, organization_id, request_id, source_type, \
    source_document_id, amount, currency FROM invoice_request_sources";
const SELECT_INVOICE_HANDOFF: &str =
    "SELECT id, tenant_id, organization_id, request_id, request_kind, \
    provider, amount, currency, status, current_attempt_id, created_by, created_at, updated_at, \
    version FROM invoice_handoffs";
const SELECT_INVOICE_ATTEMPT: &str = "SELECT id, tenant_id, organization_id, handoff_id, attempt_no, \
    status, started_by, started_at, completed_at, provider_reference, external_invoice_id, failure_code \
    FROM invoice_handoff_attempts";
const SELECT_EXTERNAL_INVOICE: &str =
    "SELECT id, tenant_id, organization_id, provider, invoice_no, \
    request_id, handoff_id, kind, amount, currency, red_invoiced_amount, status, last_sequence, \
    issued_at, voided_at, red_invoiced_at, version FROM external_invoices";
const SELECT_EXTERNAL_INVOICE_EVENT: &str =
    "SELECT id, tenant_id, organization_id, provider, event_id, \
    sequence, external_invoice_id, kind, amount, currency, occurred_at, recorded_at \
    FROM external_invoice_events";

fn parse_timestamp(value: String) -> Result<OffsetDateTime, AppError> {
    OffsetDateTime::parse(&value, &time::format_description::well_known::Rfc3339)
        .map_err(|e| invalid_data(e.to_string()))
}

fn optional_timestamp(value: Option<String>) -> Result<Option<OffsetDateTime>, AppError> {
    value.map(parse_timestamp).transpose()
}

fn timestamp_text(value: OffsetDateTime) -> Result<String, AppError> {
    value
        .format(&time::format_description::well_known::Rfc3339)
        .map_err(|e| invalid_data(e.to_string()))
}

fn optional_timestamp_text(value: Option<OffsetDateTime>) -> Result<Option<String>, AppError> {
    value.map(timestamp_text).transpose()
}

fn sequence_to_i64(value: u64) -> Result<i64, AppError> {
    i64::try_from(value).map_err(|_| AppError::Validation("外部发票事件序号超出可存储范围".into()))
}

fn sequence_from_i64(value: i64) -> Result<u64, AppError> {
    u64::try_from(value).map_err(|e| invalid_data(e.to_string()))
}

#[derive(sqlx::FromRow)]
struct InvoiceRequestRow {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    document_no: String,
    kind: String,
    amount: Decimal,
    currency: String,
    original_invoice_id: Option<Uuid>,
    status: String,
    issued_amount: Decimal,
    released_amount: Decimal,
    issued_invoice_ids: sqlx::types::Json<Vec<Uuid>>,
    created_by: Uuid,
    created_at: String,
    submitted_by: Option<Uuid>,
    submitted_at: Option<String>,
    approved_by: Option<Uuid>,
    approved_at: Option<String>,
    rejected_by: Option<Uuid>,
    rejected_at: Option<String>,
    cancelled_by: Option<Uuid>,
    cancelled_at: Option<String>,
    decision_reason: Option<String>,
    cancellation_reason: Option<String>,
    last_issued_at: Option<String>,
    version: i64,
}

impl InvoiceRequestRow {
    fn into_request(self, sources: Vec<InvoiceRequestSource>) -> Result<InvoiceRequest, AppError> {
        let kind = InvoiceRequestKind::from_code(&self.kind)
            .ok_or_else(|| invalid_data(self.kind.as_str()))?;
        let status = InvoiceRequestStatus::from_code(&self.status)
            .ok_or_else(|| invalid_data(self.status.as_str()))?;
        let request = InvoiceRequest {
            id: self.id,
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            document_no: self.document_no,
            kind,
            sources,
            amount: to_money(self.amount)?,
            currency: self.currency,
            original_invoice_id: self.original_invoice_id,
            status,
            issued_amount: to_money(self.issued_amount)?,
            released_amount: to_money(self.released_amount)?,
            issued_invoice_ids: self.issued_invoice_ids.0,
            created_by: self.created_by,
            created_at: parse_timestamp(self.created_at)?,
            submitted_by: self.submitted_by,
            submitted_at: optional_timestamp(self.submitted_at)?,
            approved_by: self.approved_by,
            approved_at: optional_timestamp(self.approved_at)?,
            rejected_by: self.rejected_by,
            rejected_at: optional_timestamp(self.rejected_at)?,
            cancelled_by: self.cancelled_by,
            cancelled_at: optional_timestamp(self.cancelled_at)?,
            decision_reason: self.decision_reason,
            cancellation_reason: self.cancellation_reason,
            last_issued_at: optional_timestamp(self.last_issued_at)?,
            version: self.version,
        };
        request.validate()?;
        Ok(request)
    }
}

#[derive(sqlx::FromRow)]
struct InvoiceSourceRow {
    id: Uuid,
    request_id: Uuid,
    source_type: String,
    source_document_id: Uuid,
    amount: Decimal,
    currency: String,
}

impl InvoiceSourceRow {
    fn into_source(self, request_id: DocumentId) -> Result<InvoiceRequestSource, AppError> {
        if self.request_id != request_id {
            return Err(invalid_data("开票来源请求归属不一致"));
        }
        Ok(InvoiceRequestSource {
            id: self.id,
            source_type: InvoiceRequestSourceType::from_code(&self.source_type)
                .ok_or_else(|| invalid_data(self.source_type.as_str()))?,
            source_document_id: self.source_document_id,
            amount: to_money(self.amount)?,
            currency: self.currency,
        })
    }
}

#[derive(sqlx::FromRow)]
struct InvoiceHandoffRow {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    request_id: Uuid,
    request_kind: String,
    provider: String,
    amount: Decimal,
    currency: String,
    status: String,
    current_attempt_id: Option<Uuid>,
    created_by: Uuid,
    created_at: String,
    updated_at: Option<String>,
    version: i64,
}

impl InvoiceHandoffRow {
    fn into_handoff(
        self,
        attempts: Vec<InvoiceHandoffAttempt>,
    ) -> Result<InvoiceHandoff, AppError> {
        Ok(InvoiceHandoff {
            id: self.id,
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            request_id: self.request_id,
            request_kind: InvoiceRequestKind::from_code(&self.request_kind)
                .ok_or_else(|| invalid_data(self.request_kind.as_str()))?,
            provider: self.provider,
            amount: to_money(self.amount)?,
            currency: self.currency,
            status: InvoiceHandoffStatus::from_code(&self.status)
                .ok_or_else(|| invalid_data(self.status.as_str()))?,
            current_attempt_id: self.current_attempt_id,
            attempts,
            created_by: self.created_by,
            created_at: parse_timestamp(self.created_at)?,
            updated_at: optional_timestamp(self.updated_at)?,
            version: self.version,
        })
    }
}

#[derive(sqlx::FromRow)]
struct InvoiceAttemptRow {
    id: Uuid,
    handoff_id: Uuid,
    attempt_no: i32,
    status: String,
    started_by: Uuid,
    started_at: String,
    completed_at: Option<String>,
    provider_reference: Option<String>,
    external_invoice_id: Option<Uuid>,
    failure_code: Option<String>,
}

impl InvoiceAttemptRow {
    fn into_attempt(self, handoff_id: DocumentId) -> Result<InvoiceHandoffAttempt, AppError> {
        if self.handoff_id != handoff_id {
            return Err(invalid_data("开票尝试交接归属不一致"));
        }
        let attempt_no = u32::try_from(self.attempt_no).map_err(|e| invalid_data(e.to_string()))?;
        Ok(InvoiceHandoffAttempt {
            id: self.id,
            handoff_id: self.handoff_id,
            attempt_no,
            status: InvoiceHandoffAttemptStatus::from_code(&self.status)
                .ok_or_else(|| invalid_data(self.status.as_str()))?,
            started_by: self.started_by,
            started_at: parse_timestamp(self.started_at)?,
            completed_at: optional_timestamp(self.completed_at)?,
            provider_reference: self.provider_reference,
            external_invoice_id: self.external_invoice_id,
            failure_code: self.failure_code,
        })
    }
}

#[derive(sqlx::FromRow)]
struct ExternalInvoiceRow {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    provider: String,
    invoice_no: String,
    request_id: Uuid,
    handoff_id: Uuid,
    kind: String,
    amount: Decimal,
    currency: String,
    red_invoiced_amount: Decimal,
    status: String,
    last_sequence: i64,
    issued_at: Option<String>,
    voided_at: Option<String>,
    red_invoiced_at: Option<String>,
    version: i64,
}

impl ExternalInvoiceRow {
    fn into_invoice(self) -> Result<ExternalInvoice, AppError> {
        Ok(ExternalInvoice {
            id: self.id,
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            provider: self.provider,
            invoice_no: self.invoice_no,
            request_id: self.request_id,
            handoff_id: self.handoff_id,
            kind: InvoiceRequestKind::from_code(&self.kind)
                .ok_or_else(|| invalid_data(self.kind.as_str()))?,
            amount: to_money(self.amount)?,
            currency: self.currency,
            red_invoiced_amount: to_money(self.red_invoiced_amount)?,
            status: ExternalInvoiceStatus::from_code(&self.status)
                .ok_or_else(|| invalid_data(self.status.as_str()))?,
            last_sequence: sequence_from_i64(self.last_sequence)?,
            issued_at: optional_timestamp(self.issued_at)?,
            voided_at: optional_timestamp(self.voided_at)?,
            red_invoiced_at: optional_timestamp(self.red_invoiced_at)?,
            version: self.version,
        })
    }
}

#[derive(sqlx::FromRow)]
struct ExternalInvoiceEventRow {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    provider: String,
    event_id: String,
    sequence: i64,
    external_invoice_id: Uuid,
    kind: String,
    amount: Decimal,
    currency: String,
    occurred_at: String,
    recorded_at: String,
}

impl ExternalInvoiceEventRow {
    fn into_event(self) -> Result<ExternalInvoiceEvent, AppError> {
        Ok(ExternalInvoiceEvent {
            id: self.id,
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            provider: self.provider,
            event_id: self.event_id,
            sequence: sequence_from_i64(self.sequence)?,
            external_invoice_id: self.external_invoice_id,
            kind: ExternalInvoiceEventKind::from_code(&self.kind)
                .ok_or_else(|| invalid_data(self.kind.as_str()))?,
            amount: to_money(self.amount)?,
            currency: self.currency,
            occurred_at: parse_timestamp(self.occurred_at)?,
            recorded_at: parse_timestamp(self.recorded_at)?,
        })
    }
}

async fn load_invoice_sources(
    conn: &mut PgConnection,
    tenant_id: TenantId,
    organization_id: OrganizationId,
    request_id: DocumentId,
) -> Result<Vec<InvoiceRequestSource>, AppError> {
    let rows: Vec<InvoiceSourceRow> = sqlx::query_as(&format!(
        "{SELECT_INVOICE_SOURCE} WHERE tenant_id = $1 AND organization_id = $2 AND request_id = $3 \
         ORDER BY source_type, source_document_id, id"
    ))
    .bind(tenant_id)
    .bind(organization_id)
    .bind(request_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(db_err)?;
    rows.into_iter()
        .map(|row| row.into_source(request_id))
        .collect()
}

async fn load_invoice_request_on(
    conn: &mut PgConnection,
    tenant_id: TenantId,
    organization_id: OrganizationId,
    request_id: DocumentId,
    for_update: bool,
) -> Result<Option<InvoiceRequestState>, AppError> {
    let lock = if for_update { " FOR UPDATE" } else { "" };
    let row: Option<InvoiceRequestRow> = sqlx::query_as(&format!(
        "{SELECT_INVOICE_REQUEST} WHERE tenant_id = $1 AND organization_id = $2 AND id = $3{lock}"
    ))
    .bind(tenant_id)
    .bind(organization_id)
    .bind(request_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_err)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let sources = load_invoice_sources(conn, tenant_id, organization_id, request_id).await?;
    Ok(Some(InvoiceRequestState {
        request: row.into_request(sources.clone())?,
        sources,
    }))
}

async fn load_invoice_handoff_by_id_for_update(
    conn: &mut PgConnection,
    handoff_id: DocumentId,
) -> Result<Option<InvoiceHandoffState>, AppError> {
    // 尝试快照没有范围字段，先由不可变交接头解析范围，再按父申请 -> 交接头加锁。
    let location: Option<(Uuid, Uuid, Uuid)> = sqlx::query_as(
        "SELECT tenant_id, organization_id, request_id FROM invoice_handoffs WHERE id = $1",
    )
    .bind(handoff_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_err)?;
    let Some((tenant_id, organization_id, request_id)) = location else {
        return Ok(None);
    };
    let request: Option<(Uuid,)> = sqlx::query_as(
        "SELECT id FROM invoice_requests \
         WHERE tenant_id = $1 AND organization_id = $2 AND id = $3 FOR UPDATE",
    )
    .bind(tenant_id)
    .bind(organization_id)
    .bind(request_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_err)?;
    if request.is_none() {
        return Err(invalid_data("交接父申请缺失或越界"));
    }
    load_invoice_handoff_on(conn, tenant_id, organization_id, handoff_id, true).await
}

async fn load_invoice_attempts(
    conn: &mut PgConnection,
    tenant_id: TenantId,
    organization_id: OrganizationId,
    handoff_id: DocumentId,
) -> Result<Vec<InvoiceHandoffAttempt>, AppError> {
    let rows: Vec<InvoiceAttemptRow> = sqlx::query_as(&format!(
        "{SELECT_INVOICE_ATTEMPT} WHERE tenant_id = $1 AND organization_id = $2 AND handoff_id = $3 \
         ORDER BY attempt_no, id"
    ))
    .bind(tenant_id)
    .bind(organization_id)
    .bind(handoff_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(db_err)?;
    rows.into_iter()
        .map(|row| row.into_attempt(handoff_id))
        .collect()
}

async fn load_invoice_handoff_on(
    conn: &mut PgConnection,
    tenant_id: TenantId,
    organization_id: OrganizationId,
    handoff_id: DocumentId,
    for_update: bool,
) -> Result<Option<InvoiceHandoffState>, AppError> {
    if for_update {
        let request_id: Option<(Uuid,)> = sqlx::query_as(
            "SELECT request_id FROM invoice_handoffs \
             WHERE tenant_id = $1 AND organization_id = $2 AND id = $3",
        )
        .bind(tenant_id)
        .bind(organization_id)
        .bind(handoff_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(db_err)?;
        if let Some((request_id,)) = request_id {
            sqlx::query_scalar::<_, Uuid>(
                "SELECT id FROM invoice_requests \
                 WHERE tenant_id = $1 AND organization_id = $2 AND id = $3 FOR UPDATE",
            )
            .bind(tenant_id)
            .bind(organization_id)
            .bind(request_id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(db_err)?;
        }
    }
    let lock = if for_update { " FOR UPDATE" } else { "" };
    let row: Option<InvoiceHandoffRow> = sqlx::query_as(&format!(
        "{SELECT_INVOICE_HANDOFF} WHERE tenant_id = $1 AND organization_id = $2 AND id = $3{lock}"
    ))
    .bind(tenant_id)
    .bind(organization_id)
    .bind(handoff_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_err)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let attempts = load_invoice_attempts(conn, tenant_id, organization_id, handoff_id).await?;
    Ok(Some(InvoiceHandoffState {
        handoff: row.into_handoff(attempts.clone())?,
        attempts,
        reconciled: false,
    }))
}

async fn load_external_invoice_on(
    conn: &mut PgConnection,
    tenant_id: TenantId,
    organization_id: OrganizationId,
    external_invoice_id: DocumentId,
    for_update: bool,
) -> Result<Option<ExternalInvoice>, AppError> {
    if for_update {
        let location: Option<(Uuid, Uuid)> = sqlx::query_as(
            "SELECT request_id, handoff_id FROM external_invoices \
             WHERE tenant_id = $1 AND organization_id = $2 AND id = $3",
        )
        .bind(tenant_id)
        .bind(organization_id)
        .bind(external_invoice_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(db_err)?;
        if let Some((request_id, handoff_id)) = location {
            sqlx::query_scalar::<_, Uuid>(
                "SELECT id FROM invoice_requests \
                 WHERE tenant_id = $1 AND organization_id = $2 AND id = $3 FOR UPDATE",
            )
            .bind(tenant_id)
            .bind(organization_id)
            .bind(request_id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(db_err)?;
            sqlx::query_scalar::<_, Uuid>(
                "SELECT id FROM invoice_handoffs \
                 WHERE tenant_id = $1 AND organization_id = $2 AND id = $3 FOR UPDATE",
            )
            .bind(tenant_id)
            .bind(organization_id)
            .bind(handoff_id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(db_err)?;
        }
    }
    let lock = if for_update { " FOR UPDATE" } else { "" };
    let row: Option<ExternalInvoiceRow> = sqlx::query_as(&format!(
        "{SELECT_EXTERNAL_INVOICE} WHERE tenant_id = $1 AND organization_id = $2 AND id = $3{lock}"
    ))
    .bind(tenant_id)
    .bind(organization_id)
    .bind(external_invoice_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_err)?;
    row.map(ExternalInvoiceRow::into_invoice).transpose()
}

async fn load_external_invoice_events(
    conn: &mut PgConnection,
    tenant_id: TenantId,
    organization_id: OrganizationId,
    external_invoice_id: DocumentId,
) -> Result<Vec<ExternalInvoiceEvent>, AppError> {
    let rows: Vec<ExternalInvoiceEventRow> = sqlx::query_as(&format!(
        "{SELECT_EXTERNAL_INVOICE_EVENT} WHERE tenant_id = $1 AND organization_id = $2 \
         AND external_invoice_id = $3 ORDER BY sequence, id"
    ))
    .bind(tenant_id)
    .bind(organization_id)
    .bind(external_invoice_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(db_err)?;
    rows.into_iter()
        .map(ExternalInvoiceEventRow::into_event)
        .collect()
}

fn same_sources(left: &[InvoiceRequestSource], right: &[InvoiceRequestSource]) -> bool {
    let mut left = left.to_vec();
    let mut right = right.to_vec();
    left.sort_by_key(|source| (source.source_type, source.source_document_id, source.id));
    right.sort_by_key(|source| (source.source_type, source.source_document_id, source.id));
    left == right
}

fn same_request_identity(current: &InvoiceRequest, next: &InvoiceRequest) -> bool {
    current.id == next.id
        && current.tenant_id == next.tenant_id
        && current.organization_id == next.organization_id
        && current.document_no == next.document_no
        && current.kind == next.kind
        && current.amount == next.amount
        && current.currency == next.currency
        && current.original_invoice_id == next.original_invoice_id
        && current.created_by == next.created_by
        && current.created_at == next.created_at
        && same_sources(&current.sources, &next.sources)
}

fn same_handoff_identity(current: &InvoiceHandoff, next: &InvoiceHandoff) -> bool {
    current.id == next.id
        && current.tenant_id == next.tenant_id
        && current.organization_id == next.organization_id
        && current.request_id == next.request_id
        && current.request_kind == next.request_kind
        && current.provider == next.provider
        && current.amount == next.amount
        && current.currency == next.currency
        && current.created_by == next.created_by
        && current.created_at == next.created_at
}

fn same_external_identity(current: &ExternalInvoice, next: &ExternalInvoice) -> bool {
    current.id == next.id
        && current.tenant_id == next.tenant_id
        && current.organization_id == next.organization_id
        && current.provider == next.provider
        && current.invoice_no == next.invoice_no
        && current.request_id == next.request_id
        && current.handoff_id == next.handoff_id
        && current.kind == next.kind
        && current.amount == next.amount
        && current.currency == next.currency
}

fn require_next_version(expected: i64, next: i64, entity: &str) -> Result<(), AppError> {
    if expected.checked_add(1) != Some(next) {
        return Err(AppError::Conflict(format!(
            "{entity} 版本必须从 {expected} 递增到 {}",
            expected.saturating_add(1)
        )));
    }
    Ok(())
}

fn validate_event_against_invoice(
    invoice: &ExternalInvoice,
    event: &ExternalInvoiceEvent,
) -> Result<(), AppError> {
    if event.tenant_id != invoice.tenant_id
        || event.organization_id != invoice.organization_id
        || event.external_invoice_id != invoice.id
        || event.provider != invoice.provider
    {
        return Err(AppError::Validation(
            "外部发票事件归属或供应商不匹配".into(),
        ));
    }
    if event.currency != invoice.currency {
        return Err(AppError::Validation("外部发票事件币种不匹配".into()));
    }
    if event.recorded_at < event.occurred_at {
        return Err(AppError::Validation("事件记录时间不能早于发生时间".into()));
    }
    let expected = invoice
        .last_sequence
        .checked_add(1)
        .ok_or_else(|| AppError::Validation("外部发票事件序号已耗尽".into()))?;
    if event.sequence != expected {
        return Err(AppError::Conflict(format!(
            "外部发票事件序号乱序：期望 {expected}，实际 {}",
            event.sequence
        )));
    }
    match (invoice.status, event.kind) {
        (ExternalInvoiceStatus::Pending, ExternalInvoiceEventKind::Issued) => {
            if event.amount != invoice.amount {
                return Err(AppError::Validation("开具事件金额必须等于票面额".into()));
            }
        }
        (ExternalInvoiceStatus::Issued, ExternalInvoiceEventKind::Voided) => {
            if !event.amount.is_zero() || !invoice.red_invoiced_amount.is_zero() {
                return Err(AppError::Validation(
                    "已红冲发票不能作废，作废金额必须为零".into(),
                ));
            }
        }
        (ExternalInvoiceStatus::Issued, ExternalInvoiceEventKind::RedInvoiced) => {
            if event.amount.value() <= Decimal::ZERO
                || event.amount.value() + invoice.red_invoiced_amount.value()
                    > invoice.amount.value()
            {
                return Err(AppError::Validation("红冲金额超出原票未红冲额".into()));
            }
        }
        (status, _) => {
            return Err(AppError::Conflict(format!(
                "外部发票状态 {} 不接受该事件",
                status.as_code()
            )))
        }
    }
    Ok(())
}

fn validate_external_projection(
    current: &ExternalInvoice,
    next: &ExternalInvoice,
    event: &ExternalInvoiceEvent,
) -> Result<(), AppError> {
    let expected_sequence = current
        .last_sequence
        .checked_add(1)
        .ok_or_else(|| AppError::Validation("外部发票事件序号已耗尽".into()))?;
    if next.last_sequence != expected_sequence || event.sequence != expected_sequence {
        return Err(AppError::Conflict(format!(
            "外部发票更新必须对应下一连续事件 {expected_sequence}"
        )));
    }
    match event.kind {
        ExternalInvoiceEventKind::Issued => {
            if next.status != ExternalInvoiceStatus::Issued
                || next.issued_at != Some(event.occurred_at)
                || next.voided_at != current.voided_at
                || next.red_invoiced_amount != current.red_invoiced_amount
                || next.red_invoiced_at != current.red_invoiced_at
            {
                return Err(AppError::Conflict("开具事件与外部票投影不一致".into()));
            }
        }
        ExternalInvoiceEventKind::Voided => {
            if next.status != ExternalInvoiceStatus::Voided
                || next.voided_at != Some(event.occurred_at)
                || next.issued_at != current.issued_at
                || next.red_invoiced_amount != current.red_invoiced_amount
                || next.red_invoiced_at != current.red_invoiced_at
            {
                return Err(AppError::Conflict("作废事件与外部票投影不一致".into()));
            }
        }
        ExternalInvoiceEventKind::RedInvoiced => {
            let red_total = current
                .red_invoiced_amount
                .value()
                .checked_add(event.amount.value())
                .ok_or_else(|| AppError::Validation("累计红冲金额超出可存储范围".into()))?;
            let expected_status = if red_total == next.amount.value() {
                ExternalInvoiceStatus::RedInvoiced
            } else {
                ExternalInvoiceStatus::Issued
            };
            let expected_red_at = if expected_status == ExternalInvoiceStatus::RedInvoiced {
                Some(event.occurred_at)
            } else {
                current.red_invoiced_at
            };
            if next.red_invoiced_amount.value() != red_total
                || next.status != expected_status
                || next.red_invoiced_at != expected_red_at
                || next.issued_at != current.issued_at
                || next.voided_at != current.voided_at
            {
                return Err(AppError::Conflict("红冲事件与外部票投影不一致".into()));
            }
        }
    }
    Ok(())
}

#[async_trait]
impl InvoiceDatabase for PostgresDatabase {
    async fn get_invoice_request(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        request_id: DocumentId,
    ) -> Result<Option<InvoiceRequestState>, AppError> {
        let mut conn = self.pool.acquire().await.map_err(db_err)?;
        load_invoice_request_on(&mut conn, tenant_id, organization_id, request_id, false).await
    }

    async fn list_invoice_requests(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
    ) -> Result<Vec<InvoiceRequestState>, AppError> {
        let mut conn = self.pool.acquire().await.map_err(db_err)?;
        let rows: Vec<InvoiceRequestRow> = sqlx::query_as(&format!(
            "{SELECT_INVOICE_REQUEST} WHERE tenant_id = $1 AND organization_id = $2 \
             ORDER BY created_at DESC, id"
        ))
        .bind(tenant_id)
        .bind(organization_id)
        .fetch_all(&mut *conn)
        .await
        .map_err(db_err)?;
        let mut states = Vec::with_capacity(rows.len());
        for row in rows {
            let sources =
                load_invoice_sources(&mut conn, tenant_id, organization_id, row.id).await?;
            states.push(InvoiceRequestState {
                request: row.into_request(sources.clone())?,
                sources,
            });
        }
        Ok(states)
    }

    async fn get_invoice_handoff(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        handoff_id: DocumentId,
    ) -> Result<Option<InvoiceHandoffState>, AppError> {
        let mut conn = self.pool.acquire().await.map_err(db_err)?;
        load_invoice_handoff_on(&mut conn, tenant_id, organization_id, handoff_id, false).await
    }

    async fn list_invoice_handoffs(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        request_id: DocumentId,
    ) -> Result<Vec<InvoiceHandoffState>, AppError> {
        let mut conn = self.pool.acquire().await.map_err(db_err)?;
        let rows: Vec<InvoiceHandoffRow> = sqlx::query_as(&format!(
            "{SELECT_INVOICE_HANDOFF} WHERE tenant_id = $1 AND organization_id = $2 \
             AND request_id = $3 ORDER BY created_at, id"
        ))
        .bind(tenant_id)
        .bind(organization_id)
        .bind(request_id)
        .fetch_all(&mut *conn)
        .await
        .map_err(db_err)?;
        let mut states = Vec::with_capacity(rows.len());
        for row in rows {
            let attempts =
                load_invoice_attempts(&mut conn, tenant_id, organization_id, row.id).await?;
            states.push(InvoiceHandoffState {
                handoff: row.into_handoff(attempts.clone())?,
                attempts,
                reconciled: false,
            });
        }
        Ok(states)
    }

    async fn get_external_invoice(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        external_invoice_id: DocumentId,
    ) -> Result<Option<ExternalInvoice>, AppError> {
        let mut conn = self.pool.acquire().await.map_err(db_err)?;
        load_external_invoice_on(
            &mut conn,
            tenant_id,
            organization_id,
            external_invoice_id,
            false,
        )
        .await
    }

    async fn list_external_invoices(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        request_id: Option<DocumentId>,
    ) -> Result<Vec<ExternalInvoice>, AppError> {
        let mut conn = self.pool.acquire().await.map_err(db_err)?;
        let rows: Vec<ExternalInvoiceRow> = match request_id {
            Some(request_id) => sqlx::query_as(&format!(
                "{SELECT_EXTERNAL_INVOICE} WHERE tenant_id = $1 AND organization_id = $2 \
                 AND request_id = $3 ORDER BY id"
            ))
            .bind(tenant_id)
            .bind(organization_id)
            .bind(request_id)
            .fetch_all(&mut *conn)
            .await
            .map_err(db_err)?,
            None => sqlx::query_as(&format!(
                "{SELECT_EXTERNAL_INVOICE} WHERE tenant_id = $1 AND organization_id = $2 ORDER BY id"
            ))
            .bind(tenant_id)
            .bind(organization_id)
            .fetch_all(&mut *conn)
            .await
            .map_err(db_err)?,
        };
        rows.into_iter()
            .map(ExternalInvoiceRow::into_invoice)
            .collect()
    }

    async fn list_external_invoice_events(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        external_invoice_id: DocumentId,
    ) -> Result<Vec<ExternalInvoiceEvent>, AppError> {
        let mut conn = self.pool.acquire().await.map_err(db_err)?;
        load_external_invoice_events(&mut conn, tenant_id, organization_id, external_invoice_id)
            .await
    }
}

#[async_trait]
impl InvoiceTransaction for PostgresTransaction {
    async fn find_invoice_request_for_update(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        request_id: DocumentId,
    ) -> Result<Option<InvoiceRequestState>, AppError> {
        load_invoice_request_on(&mut self.tx, tenant_id, organization_id, request_id, true).await
    }

    async fn insert_invoice_request(
        &mut self,
        request: &InvoiceRequest,
        sources: &[InvoiceRequestSource],
    ) -> Result<(), AppError> {
        request.validate()?;
        if !same_sources(&request.sources, sources) {
            return Err(AppError::Validation("开票申请与来源列表不一致".into()));
        }
        let mut checked_sources = sources.to_vec();
        checked_sources
            .sort_by_key(|source| (source.source_type, source.source_document_id, source.id));
        for source in checked_sources {
            let available = self
                .invoice_source_available_amount(
                    request.tenant_id,
                    request.organization_id,
                    source.source_type,
                    source.source_document_id,
                    Some(request.id),
                )
                .await?
                .ok_or_else(|| {
                    AppError::Validation(format!(
                        "开票来源 {} 不存在或状态不可用",
                        source.source_document_id
                    ))
                })?;
            if source.amount.value() > available.value() {
                return Err(AppError::Validation(format!(
                    "开票来源 {} 申请金额 {} 超过可用额 {available}",
                    source.source_document_id, source.amount
                )));
            }
        }
        sqlx::query(
            "INSERT INTO invoice_requests (id, tenant_id, organization_id, document_no, kind, amount, \
             currency, original_invoice_id, status, issued_amount, released_amount, \
             issued_invoice_ids, created_by, created_at, submitted_by, submitted_at, approved_by, \
             approved_at, rejected_by, rejected_at, cancelled_by, cancelled_at, decision_reason, \
             cancellation_reason, last_issued_at, version) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, \
             $18, $19, $20, $21, $22, $23, $24, $25, $26)",
        )
        .bind(request.id)
        .bind(request.tenant_id)
        .bind(request.organization_id)
        .bind(&request.document_no)
        .bind(request.kind.as_code())
        .bind(request.amount.value())
        .bind(&request.currency)
        .bind(request.original_invoice_id)
        .bind(request.status.as_code())
        .bind(request.issued_amount.value())
        .bind(request.released_amount.value())
        .bind(sqlx::types::Json(request.issued_invoice_ids.clone()))
        .bind(request.created_by)
        .bind(timestamp_text(request.created_at)?)
        .bind(request.submitted_by)
        .bind(optional_timestamp_text(request.submitted_at)?)
        .bind(request.approved_by)
        .bind(optional_timestamp_text(request.approved_at)?)
        .bind(request.rejected_by)
        .bind(optional_timestamp_text(request.rejected_at)?)
        .bind(request.cancelled_by)
        .bind(optional_timestamp_text(request.cancelled_at)?)
        .bind(&request.decision_reason)
        .bind(&request.cancellation_reason)
        .bind(optional_timestamp_text(request.last_issued_at)?)
        .bind(request.version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        for source in sources {
            sqlx::query(
                "INSERT INTO invoice_request_sources (id, tenant_id, organization_id, request_id, \
                 source_type, source_document_id, amount, currency) VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
            )
            .bind(source.id)
            .bind(request.tenant_id)
            .bind(request.organization_id)
            .bind(request.id)
            .bind(source.source_type.as_code())
            .bind(source.source_document_id)
            .bind(source.amount.value())
            .bind(&source.currency)
            .execute(&mut *self.tx)
            .await
            .map_err(db_err)?;
        }
        Ok(())
    }

    async fn update_invoice_request(
        &mut self,
        request: &InvoiceRequest,
        expected_version: i64,
    ) -> Result<(), AppError> {
        request.validate()?;
        let current = self
            .find_invoice_request_for_update(request.tenant_id, request.organization_id, request.id)
            .await?
            .ok_or_else(|| AppError::Conflict("开票申请不存在或已越界".into()))?;
        if !same_request_identity(&current.request, request) {
            return Err(AppError::Conflict(
                "开票申请身份、金额或来源不可修改".into(),
            ));
        }
        require_next_version(expected_version, request.version, "开票申请")?;
        let result = sqlx::query(
            "UPDATE invoice_requests SET status = $1, issued_amount = $2, released_amount = $3, \
             issued_invoice_ids = $4, submitted_by = $5, submitted_at = $6, approved_by = $7, \
             approved_at = $8, rejected_by = $9, rejected_at = $10, cancelled_by = $11, cancelled_at = $12, \
             decision_reason = $13, cancellation_reason = $14, last_issued_at = $15, version = $16 \
             WHERE tenant_id = $17 AND organization_id = $18 AND id = $19 AND version = $20",
        )
        .bind(request.status.as_code())
        .bind(request.issued_amount.value())
        .bind(request.released_amount.value())
        .bind(sqlx::types::Json(request.issued_invoice_ids.clone()))
        .bind(request.submitted_by)
        .bind(optional_timestamp_text(request.submitted_at)?)
        .bind(request.approved_by)
        .bind(optional_timestamp_text(request.approved_at)?)
        .bind(request.rejected_by)
        .bind(optional_timestamp_text(request.rejected_at)?)
        .bind(request.cancelled_by)
        .bind(optional_timestamp_text(request.cancelled_at)?)
        .bind(&request.decision_reason)
        .bind(&request.cancellation_reason)
        .bind(optional_timestamp_text(request.last_issued_at)?)
        .bind(request.version)
        .bind(request.tenant_id)
        .bind(request.organization_id)
        .bind(request.id)
        .bind(expected_version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() != 1 {
            return Err(AppError::Conflict(format!(
                "开票申请 {} 已被其他操作修改（期望版本 {expected_version}）",
                request.id
            )));
        }
        Ok(())
    }

    async fn find_invoice_handoff_for_update(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        handoff_id: DocumentId,
    ) -> Result<Option<InvoiceHandoffState>, AppError> {
        load_invoice_handoff_on(&mut self.tx, tenant_id, organization_id, handoff_id, true).await
    }

    async fn list_invoice_handoffs_in_transaction(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        request_id: DocumentId,
    ) -> Result<Vec<InvoiceHandoff>, AppError> {
        let request: Option<(Uuid,)> = sqlx::query_as(
            "SELECT id FROM invoice_requests \
             WHERE tenant_id = $1 AND organization_id = $2 AND id = $3 FOR UPDATE",
        )
        .bind(tenant_id)
        .bind(organization_id)
        .bind(request_id)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if request.is_none() {
            return Ok(Vec::new());
        }
        let rows: Vec<InvoiceHandoffRow> = sqlx::query_as(&format!(
            "{SELECT_INVOICE_HANDOFF} WHERE tenant_id = $1 AND organization_id = $2 \
             AND request_id = $3 ORDER BY created_at, id FOR UPDATE"
        ))
        .bind(tenant_id)
        .bind(organization_id)
        .bind(request_id)
        .fetch_all(&mut *self.tx)
        .await
        .map_err(db_err)?;
        let mut handoffs = Vec::with_capacity(rows.len());
        for row in rows {
            let attempts =
                load_invoice_attempts(&mut self.tx, tenant_id, organization_id, row.id).await?;
            handoffs.push(row.into_handoff(attempts)?);
        }
        Ok(handoffs)
    }

    async fn insert_invoice_handoff(&mut self, handoff: &InvoiceHandoff) -> Result<(), AppError> {
        if handoff.status != InvoiceHandoffStatus::Queued
            || handoff.current_attempt_id.is_some()
            || !handoff.attempts.is_empty()
            || handoff.version != 1
            || handoff.updated_at.is_some()
            || handoff.amount.value() <= Decimal::ZERO
        {
            return Err(AppError::Validation("新交接必须是未尝试的排队快照".into()));
        }
        let request = self
            .find_invoice_request_for_update(
                handoff.tenant_id,
                handoff.organization_id,
                handoff.request_id,
            )
            .await?
            .ok_or_else(|| AppError::Validation("交接所属开票申请不存在".into()))?
            .request;
        if request.kind != handoff.request_kind || request.currency != handoff.currency {
            return Err(AppError::Validation("交接类型或币种与申请不一致".into()));
        }
        if handoff.amount > request.remaining_amount()? {
            return Err(AppError::Validation("交接金额超过申请未开票额".into()));
        }
        sqlx::query(
            "INSERT INTO invoice_handoffs (id, tenant_id, organization_id, request_id, request_kind, \
             provider, amount, currency, status, current_attempt_id, created_by, created_at, \
             updated_at, version) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)",
        )
        .bind(handoff.id)
        .bind(handoff.tenant_id)
        .bind(handoff.organization_id)
        .bind(handoff.request_id)
        .bind(handoff.request_kind.as_code())
        .bind(&handoff.provider)
        .bind(handoff.amount.value())
        .bind(&handoff.currency)
        .bind(handoff.status.as_code())
        .bind(handoff.current_attempt_id)
        .bind(handoff.created_by)
        .bind(timestamp_text(handoff.created_at)?)
        .bind(optional_timestamp_text(handoff.updated_at)?)
        .bind(handoff.version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn update_invoice_handoff(
        &mut self,
        handoff: &InvoiceHandoff,
        expected_version: i64,
    ) -> Result<(), AppError> {
        let current = self
            .find_invoice_handoff_for_update(handoff.tenant_id, handoff.organization_id, handoff.id)
            .await?
            .ok_or_else(|| AppError::Conflict("开票交接不存在或已越界".into()))?
            .handoff;
        if !same_handoff_identity(&current, handoff) {
            return Err(AppError::Conflict("开票交接身份或金额快照不可修改".into()));
        }
        require_next_version(expected_version, handoff.version, "开票交接")?;
        let result = sqlx::query(
            "UPDATE invoice_handoffs SET status = $1, current_attempt_id = $2, updated_at = $3, version = $4 \
             WHERE tenant_id = $5 AND organization_id = $6 AND id = $7 AND version = $8",
        )
        .bind(handoff.status.as_code())
        .bind(handoff.current_attempt_id)
        .bind(optional_timestamp_text(handoff.updated_at)?)
        .bind(handoff.version)
        .bind(handoff.tenant_id)
        .bind(handoff.organization_id)
        .bind(handoff.id)
        .bind(expected_version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() != 1 {
            return Err(AppError::Conflict(format!(
                "开票交接 {} 已被其他操作修改（期望版本 {expected_version}）",
                handoff.id
            )));
        }
        Ok(())
    }

    async fn insert_invoice_handoff_attempt(
        &mut self,
        attempt: &InvoiceHandoffAttempt,
    ) -> Result<(), AppError> {
        if attempt.status != InvoiceHandoffAttemptStatus::Sending
            || attempt.completed_at.is_some()
            || attempt.provider_reference.is_some()
            || attempt.external_invoice_id.is_some()
            || attempt.failure_code.is_some()
        {
            return Err(AppError::Validation("新尝试只能保存 sending 快照".into()));
        }
        let current = load_invoice_handoff_by_id_for_update(&mut self.tx, attempt.handoff_id)
            .await?
            .ok_or_else(|| AppError::Validation("尝试所属交接不存在".into()))?
            .handoff;
        if current.status != InvoiceHandoffStatus::Sending
            || current.current_attempt_id != Some(attempt.id)
            || current.attempts.len() >= u32::MAX as usize
            || attempt.attempt_no != current.attempts.len() as u32 + 1
            || attempt.started_at < current.created_at
            || current.updated_at.is_some_and(|at| attempt.started_at < at)
        {
            return Err(AppError::Conflict("尝试不是当前交接的下一发送快照".into()));
        }
        sqlx::query(
            "INSERT INTO invoice_handoff_attempts (id, tenant_id, organization_id, handoff_id, \
             attempt_no, status, started_by, started_at, completed_at, provider_reference, \
             external_invoice_id, failure_code) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
        )
        .bind(attempt.id)
        .bind(current.tenant_id)
        .bind(current.organization_id)
        .bind(attempt.handoff_id)
        .bind(i32::try_from(attempt.attempt_no)
            .map_err(|_| AppError::Validation("尝试序号超出可存储范围".into()))?)
        .bind(attempt.status.as_code())
        .bind(attempt.started_by)
        .bind(timestamp_text(attempt.started_at)?)
        .bind(optional_timestamp_text(attempt.completed_at)?)
        .bind(&attempt.provider_reference)
        .bind(attempt.external_invoice_id)
        .bind(&attempt.failure_code)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn complete_invoice_handoff_attempt(
        &mut self,
        attempt: &InvoiceHandoffAttempt,
    ) -> Result<(), AppError> {
        let current = load_invoice_handoff_by_id_for_update(&mut self.tx, attempt.handoff_id)
            .await?
            .ok_or_else(|| AppError::Conflict("尝试所属交接不存在".into()))?
            .handoff;
        if current.status != InvoiceHandoffStatus::Sending
            || current.current_attempt_id != Some(attempt.id)
        {
            return Err(AppError::Conflict("只能完成当前发送中的尝试".into()));
        }
        let sending = current
            .attempts
            .iter()
            .find(|item| item.id == attempt.id)
            .ok_or_else(|| AppError::Conflict("发送尝试不存在".into()))?;
        if sending.status != InvoiceHandoffAttemptStatus::Sending
            || sending.handoff_id != attempt.handoff_id
            || sending.attempt_no != attempt.attempt_no
            || sending.started_by != attempt.started_by
            || sending.started_at != attempt.started_at
        {
            return Err(AppError::Conflict("尝试身份或状态已变化".into()));
        }
        let completed_at = attempt
            .completed_at
            .ok_or_else(|| AppError::Validation("完成尝试缺少完成时间".into()))?;
        if completed_at < attempt.started_at {
            return Err(AppError::Validation("完成时间不能早于开始时间".into()));
        }
        match attempt.status {
            InvoiceHandoffAttemptStatus::Sending => {
                return Err(AppError::Validation("完成尝试必须进入终态".into()))
            }
            InvoiceHandoffAttemptStatus::Accepted => {
                if attempt.external_invoice_id.is_none() || attempt.failure_code.is_some() {
                    return Err(AppError::Validation("受理结果字段不完整".into()));
                }
            }
            InvoiceHandoffAttemptStatus::Rejected | InvoiceHandoffAttemptStatus::Unknown => {
                if attempt.external_invoice_id.is_some() || attempt.failure_code.is_none() {
                    return Err(AppError::Validation("拒绝或未知结果字段不完整".into()));
                }
            }
        }
        let result = sqlx::query(
            "UPDATE invoice_handoff_attempts SET status = $1, completed_at = $2, provider_reference = $3, \
             external_invoice_id = $4, failure_code = $5 \
             WHERE tenant_id = $6 AND organization_id = $7 AND handoff_id = $8 AND id = $9 AND status = 'sending'",
        )
        .bind(attempt.status.as_code())
        .bind(timestamp_text(completed_at)?)
        .bind(&attempt.provider_reference)
        .bind(attempt.external_invoice_id)
        .bind(&attempt.failure_code)
        .bind(current.tenant_id)
        .bind(current.organization_id)
        .bind(attempt.handoff_id)
        .bind(attempt.id)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() != 1 {
            return Err(AppError::Conflict("发送尝试已被完成".into()));
        }
        Ok(())
    }

    async fn find_external_invoice_for_update(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        external_invoice_id: DocumentId,
    ) -> Result<Option<ExternalInvoice>, AppError> {
        load_external_invoice_on(
            &mut self.tx,
            tenant_id,
            organization_id,
            external_invoice_id,
            true,
        )
        .await
    }

    async fn find_external_invoice_location(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        external_invoice_id: DocumentId,
    ) -> Result<Option<(DocumentId, DocumentId)>, AppError> {
        let location: Option<(Uuid, Uuid)> = sqlx::query_as(
            "SELECT request_id, handoff_id FROM external_invoices \
             WHERE tenant_id = $1 AND organization_id = $2 AND id = $3",
        )
        .bind(tenant_id)
        .bind(organization_id)
        .bind(external_invoice_id)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(location)
    }

    async fn insert_external_invoice(&mut self, invoice: &ExternalInvoice) -> Result<(), AppError> {
        if invoice.status != ExternalInvoiceStatus::Pending
            || invoice.last_sequence != 0
            || !invoice.red_invoiced_amount.is_zero()
            || invoice.issued_at.is_some()
            || invoice.voided_at.is_some()
            || invoice.red_invoiced_at.is_some()
            || invoice.version != 1
            || invoice.amount.value() <= Decimal::ZERO
        {
            return Err(AppError::Validation(
                "新外部票必须是未开具的 pending 快照".into(),
            ));
        }
        let handoff = self
            .find_invoice_handoff_for_update(
                invoice.tenant_id,
                invoice.organization_id,
                invoice.handoff_id,
            )
            .await?
            .ok_or_else(|| AppError::Validation("外部票所属交接不存在".into()))?
            .handoff;
        let accepted = handoff
            .attempts
            .last()
            .filter(|attempt| attempt.status == InvoiceHandoffAttemptStatus::Accepted)
            .ok_or_else(|| AppError::Validation("交接没有已受理尝试".into()))?;
        if handoff.status != InvoiceHandoffStatus::Accepted
            || handoff.request_id != invoice.request_id
            || handoff.request_kind != invoice.kind
            || handoff.provider != invoice.provider
            || handoff.amount != invoice.amount
            || handoff.currency != invoice.currency
            || accepted.external_invoice_id != Some(invoice.id)
        {
            return Err(AppError::Validation("外部票与已受理交接快照不一致".into()));
        }
        sqlx::query(
            "INSERT INTO external_invoices (id, tenant_id, organization_id, provider, invoice_no, \
             request_id, handoff_id, kind, amount, currency, red_invoiced_amount, status, \
             last_sequence, issued_at, voided_at, red_invoiced_at, version) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17)",
        )
        .bind(invoice.id)
        .bind(invoice.tenant_id)
        .bind(invoice.organization_id)
        .bind(&invoice.provider)
        .bind(&invoice.invoice_no)
        .bind(invoice.request_id)
        .bind(invoice.handoff_id)
        .bind(invoice.kind.as_code())
        .bind(invoice.amount.value())
        .bind(&invoice.currency)
        .bind(invoice.red_invoiced_amount.value())
        .bind(invoice.status.as_code())
        .bind(sequence_to_i64(invoice.last_sequence)?)
        .bind(optional_timestamp_text(invoice.issued_at)?)
        .bind(optional_timestamp_text(invoice.voided_at)?)
        .bind(optional_timestamp_text(invoice.red_invoiced_at)?)
        .bind(invoice.version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn update_external_invoice(
        &mut self,
        invoice: &ExternalInvoice,
        expected_version: i64,
    ) -> Result<(), AppError> {
        let current = self
            .find_external_invoice_for_update(
                invoice.tenant_id,
                invoice.organization_id,
                invoice.id,
            )
            .await?
            .ok_or_else(|| AppError::Conflict("外部发票不存在或已越界".into()))?;
        if !same_external_identity(&current, invoice) {
            return Err(AppError::Conflict("外部发票身份或金额快照不可修改".into()));
        }
        require_next_version(expected_version, invoice.version, "外部发票")?;
        let event: Option<ExternalInvoiceEventRow> = sqlx::query_as(&format!(
            "{SELECT_EXTERNAL_INVOICE_EVENT} WHERE tenant_id = $1 AND organization_id = $2 \
             AND external_invoice_id = $3 AND sequence = $4"
        ))
        .bind(invoice.tenant_id)
        .bind(invoice.organization_id)
        .bind(invoice.id)
        .bind(sequence_to_i64(invoice.last_sequence)?)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        let event = event
            .ok_or_else(|| AppError::Conflict("外部票更新缺少对应连续事件".into()))?
            .into_event()?;
        validate_event_against_invoice(&current, &event)?;
        validate_external_projection(&current, invoice, &event)?;
        let result = sqlx::query(
            "UPDATE external_invoices SET red_invoiced_amount = $1, status = $2, last_sequence = $3, \
             issued_at = $4, voided_at = $5, red_invoiced_at = $6, version = $7 \
             WHERE tenant_id = $8 AND organization_id = $9 AND id = $10 AND version = $11",
        )
        .bind(invoice.red_invoiced_amount.value())
        .bind(invoice.status.as_code())
        .bind(sequence_to_i64(invoice.last_sequence)?)
        .bind(optional_timestamp_text(invoice.issued_at)?)
        .bind(optional_timestamp_text(invoice.voided_at)?)
        .bind(optional_timestamp_text(invoice.red_invoiced_at)?)
        .bind(invoice.version)
        .bind(invoice.tenant_id)
        .bind(invoice.organization_id)
        .bind(invoice.id)
        .bind(expected_version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() != 1 {
            return Err(AppError::Conflict(format!(
                "外部发票 {} 已被其他操作修改（期望版本 {expected_version}）",
                invoice.id
            )));
        }
        Ok(())
    }

    async fn list_external_invoice_events_in_transaction(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        external_invoice_id: DocumentId,
    ) -> Result<Vec<ExternalInvoiceEvent>, AppError> {
        load_external_invoice_events(
            &mut self.tx,
            tenant_id,
            organization_id,
            external_invoice_id,
        )
        .await
    }

    async fn find_external_invoice_event_by_key(
        &mut self,
        tenant_id: TenantId,
        provider: &str,
        event_id: &str,
    ) -> Result<Option<ExternalInvoiceEvent>, AppError> {
        let row: Option<ExternalInvoiceEventRow> = sqlx::query_as(&format!(
            "{SELECT_EXTERNAL_INVOICE_EVENT} WHERE tenant_id = $1 AND provider = $2 AND event_id = $3"
        ))
        .bind(tenant_id)
        .bind(provider)
        .bind(event_id)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        row.map(ExternalInvoiceEventRow::into_event).transpose()
    }

    async fn insert_external_invoice_event(
        &mut self,
        event: &ExternalInvoiceEvent,
    ) -> Result<(), AppError> {
        let invoice = self
            .find_external_invoice_for_update(
                event.tenant_id,
                event.organization_id,
                event.external_invoice_id,
            )
            .await?
            .ok_or_else(|| AppError::Validation("事件所属外部发票不存在".into()))?;
        validate_event_against_invoice(&invoice, event)?;
        sqlx::query(
            "INSERT INTO external_invoice_events (id, tenant_id, organization_id, provider, event_id, \
             sequence, external_invoice_id, kind, amount, currency, occurred_at, recorded_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
        )
        .bind(event.id)
        .bind(event.tenant_id)
        .bind(event.organization_id)
        .bind(&event.provider)
        .bind(&event.event_id)
        .bind(sequence_to_i64(event.sequence)?)
        .bind(event.external_invoice_id)
        .bind(event.kind.as_code())
        .bind(event.amount.value())
        .bind(&event.currency)
        .bind(timestamp_text(event.occurred_at)?)
        .bind(timestamp_text(event.recorded_at)?)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn invoice_source_exists(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        source_type: InvoiceRequestSourceType,
        source_id: DocumentId,
    ) -> Result<bool, AppError> {
        let sql = match source_type {
            InvoiceRequestSourceType::SalesOrder => {
                "SELECT id FROM sales_orders WHERE tenant_id = $1 AND organization_id = $2 AND id = $3 FOR UPDATE"
            }
            InvoiceRequestSourceType::SalesDelivery => {
                "SELECT id FROM sales_deliveries WHERE tenant_id = $1 AND organization_id = $2 AND id = $3 FOR UPDATE"
            }
            InvoiceRequestSourceType::SalesReturn => {
                "SELECT id FROM sales_returns WHERE tenant_id = $1 AND organization_id = $2 AND id = $3 FOR UPDATE"
            }
            InvoiceRequestSourceType::FinanceDocument => {
                "SELECT id FROM finance_documents WHERE tenant_id = $1 AND organization_id = $2 AND id = $3 FOR UPDATE"
            }
            InvoiceRequestSourceType::GoodsReceipt => {
                "SELECT id FROM goods_receipts WHERE tenant_id = $1 AND organization_id = $2 AND id = $3 FOR UPDATE"
            }
            InvoiceRequestSourceType::PurchaseReturn => {
                "SELECT id FROM purchase_returns WHERE tenant_id = $1 AND organization_id = $2 AND id = $3 FOR UPDATE"
            }
            InvoiceRequestSourceType::ExternalInvoice => {
                return Ok(load_external_invoice_on(
                    &mut self.tx,
                    tenant_id,
                    organization_id,
                    source_id,
                    true,
                )
                .await?
                .is_some());
            }
        };
        let row: Option<(Uuid,)> = sqlx::query_as(sql)
            .bind(tenant_id)
            .bind(organization_id)
            .bind(source_id)
            .fetch_optional(&mut *self.tx)
            .await
            .map_err(db_err)?;
        Ok(row.is_some())
    }

    async fn invoice_source_available_amount(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        source_type: InvoiceRequestSourceType,
        source_id: DocumentId,
        excluding_request_id: Option<DocumentId>,
    ) -> Result<Option<Money>, AppError> {
        let base = match source_type {
            InvoiceRequestSourceType::SalesOrder => {
                let head: Option<(String, String)> = sqlx::query_as(
                    "SELECT status, approval_status FROM sales_orders \
                     WHERE tenant_id = $1 AND organization_id = $2 AND id = $3 FOR UPDATE",
                )
                .bind(tenant_id)
                .bind(organization_id)
                .bind(source_id)
                .fetch_optional(&mut *self.tx)
                .await
                .map_err(db_err)?;
                let Some((status, approval)) = head else {
                    return Ok(None);
                };
                let status = SalesOrderStatus::from_code(&status)
                    .ok_or_else(|| invalid_data(status.as_str()))?;
                if !matches!(
                    status,
                    SalesOrderStatus::Confirmed
                        | SalesOrderStatus::PartiallyAllocated
                        | SalesOrderStatus::Allocated
                        | SalesOrderStatus::PartiallyDelivered
                        | SalesOrderStatus::Delivered
                        | SalesOrderStatus::Closed
                ) || !matches!(approval.as_str(), "not_required" | "approved")
                {
                    return Ok(None);
                }
                let lines: Vec<(Decimal, Decimal)> = sqlx::query_as(
                    "SELECT ordered_qty, unit_price FROM sales_order_lines \
                     WHERE tenant_id = $1 AND sales_order_id = $2 ORDER BY line_no, id",
                )
                .bind(tenant_id)
                .bind(source_id)
                .fetch_all(&mut *self.tx)
                .await
                .map_err(db_err)?;
                let mut total = Decimal::ZERO;
                for (quantity, price) in lines {
                    total += Money::rounded(quantity * price).value();
                }
                total
            }
            InvoiceRequestSourceType::SalesDelivery => {
                let exists: Option<(Uuid,)> = sqlx::query_as(
                    "SELECT id FROM sales_deliveries \
                     WHERE tenant_id = $1 AND organization_id = $2 AND id = $3 FOR UPDATE",
                )
                .bind(tenant_id)
                .bind(organization_id)
                .bind(source_id)
                .fetch_optional(&mut *self.tx)
                .await
                .map_err(db_err)?;
                if exists.is_none() {
                    return Ok(None);
                }
                let amount: Decimal = sqlx::query_scalar(
                    "SELECT COALESCE(SUM(sales_amount - returned_credit), 0) \
                     FROM sales_delivery_lines WHERE tenant_id = $1 AND delivery_id = $2",
                )
                .bind(tenant_id)
                .bind(source_id)
                .fetch_one(&mut *self.tx)
                .await
                .map_err(db_err)?;
                amount
            }
            InvoiceRequestSourceType::SalesReturn => {
                let head: Option<(String,)> = sqlx::query_as(
                    "SELECT status FROM sales_returns \
                     WHERE tenant_id = $1 AND organization_id = $2 AND id = $3 FOR UPDATE",
                )
                .bind(tenant_id)
                .bind(organization_id)
                .bind(source_id)
                .fetch_optional(&mut *self.tx)
                .await
                .map_err(db_err)?;
                let Some((status,)) = head else {
                    return Ok(None);
                };
                let status = SalesReturnStatus::from_code(&status)
                    .ok_or_else(|| invalid_data(status.as_str()))?;
                if !matches!(
                    status,
                    SalesReturnStatus::Posted
                        | SalesReturnStatus::Released
                        | SalesReturnStatus::Restocked
                        | SalesReturnStatus::Scrapped
                        | SalesReturnStatus::ReturnedToCustomer
                ) {
                    return Ok(None);
                }
                let amount: Decimal = sqlx::query_scalar(
                    "SELECT COALESCE(SUM(credit_amount), 0) FROM sales_return_lines \
                     WHERE tenant_id = $1 AND sales_return_id = $2",
                )
                .bind(tenant_id)
                .bind(source_id)
                .fetch_one(&mut *self.tx)
                .await
                .map_err(db_err)?;
                amount
            }
            InvoiceRequestSourceType::FinanceDocument => {
                let head: Option<(String,)> = sqlx::query_as(
                    "SELECT status FROM finance_documents \
                     WHERE tenant_id = $1 AND organization_id = $2 AND id = $3 FOR UPDATE",
                )
                .bind(tenant_id)
                .bind(organization_id)
                .bind(source_id)
                .fetch_optional(&mut *self.tx)
                .await
                .map_err(db_err)?;
                let Some((status,)) = head else {
                    return Ok(None);
                };
                let status = FinanceStatus::from_code(&status)
                    .ok_or_else(|| invalid_data(status.as_str()))?;
                if status == FinanceStatus::Void {
                    return Ok(None);
                }
                let amount: Decimal = sqlx::query_scalar(
                    "SELECT ABS(amount) FROM finance_documents \
                     WHERE tenant_id = $1 AND organization_id = $2 AND id = $3",
                )
                .bind(tenant_id)
                .bind(organization_id)
                .bind(source_id)
                .fetch_one(&mut *self.tx)
                .await
                .map_err(db_err)?;
                amount
            }
            InvoiceRequestSourceType::GoodsReceipt => {
                let head: Option<(String,)> = sqlx::query_as(
                    "SELECT status FROM goods_receipts \
                     WHERE tenant_id = $1 AND organization_id = $2 AND id = $3 FOR UPDATE",
                )
                .bind(tenant_id)
                .bind(organization_id)
                .bind(source_id)
                .fetch_optional(&mut *self.tx)
                .await
                .map_err(db_err)?;
                let Some((status,)) = head else {
                    return Ok(None);
                };
                if GoodsReceiptStatus::from_code(&status)
                    .ok_or_else(|| invalid_data(status.as_str()))?
                    != GoodsReceiptStatus::Posted
                {
                    return Ok(None);
                }
                let amount: Decimal = sqlx::query_scalar(
                    "SELECT COALESCE(SUM(cost_value), 0) FROM goods_receipt_lines \
                     WHERE tenant_id = $1 AND goods_receipt_id = $2",
                )
                .bind(tenant_id)
                .bind(source_id)
                .fetch_one(&mut *self.tx)
                .await
                .map_err(db_err)?;
                amount
            }
            InvoiceRequestSourceType::PurchaseReturn => {
                let head: Option<(String,)> = sqlx::query_as(
                    "SELECT status FROM purchase_returns \
                     WHERE tenant_id = $1 AND organization_id = $2 AND id = $3 FOR UPDATE",
                )
                .bind(tenant_id)
                .bind(organization_id)
                .bind(source_id)
                .fetch_optional(&mut *self.tx)
                .await
                .map_err(db_err)?;
                let Some((status,)) = head else {
                    return Ok(None);
                };
                if PurchaseReturnStatus::from_code(&status)
                    .ok_or_else(|| invalid_data(status.as_str()))?
                    != PurchaseReturnStatus::Posted
                {
                    return Ok(None);
                }
                let amount: Decimal = sqlx::query_scalar(
                    "SELECT COALESCE(SUM(cost_value), 0) FROM purchase_return_lines \
                     WHERE tenant_id = $1 AND purchase_return_id = $2",
                )
                .bind(tenant_id)
                .bind(source_id)
                .fetch_one(&mut *self.tx)
                .await
                .map_err(db_err)?;
                amount
            }
            InvoiceRequestSourceType::ExternalInvoice => {
                let Some(invoice) = load_external_invoice_on(
                    &mut self.tx,
                    tenant_id,
                    organization_id,
                    source_id,
                    true,
                )
                .await?
                else {
                    return Ok(None);
                };
                if invoice.status != ExternalInvoiceStatus::Issued {
                    return Ok(None);
                }
                (invoice.amount - invoice.red_invoiced_amount).value()
            }
        };
        let source_type = source_type.as_code();
        let occupied: Decimal = match excluding_request_id {
            Some(request_id) => sqlx::query_scalar(
                "SELECT COALESCE(SUM(CASE WHEN r.submitted_at IS NOT NULL \
                 THEN CASE WHEN s.source_type = 'external_invoice' \
                 THEN r.amount - r.issued_amount - r.released_amount \
                 ELSE r.amount - r.released_amount END ELSE 0 END), 0) \
                 FROM invoice_request_sources s JOIN invoice_requests r \
                 ON r.tenant_id = s.tenant_id AND r.organization_id = s.organization_id AND r.id = s.request_id \
                 WHERE s.tenant_id = $1 AND s.organization_id = $2 AND s.source_type = $3 \
                 AND s.source_document_id = $4 AND r.id <> $5",
            )
            .bind(tenant_id)
            .bind(organization_id)
            .bind(source_type)
            .bind(source_id)
            .bind(request_id)
            .fetch_one(&mut *self.tx)
            .await
            .map_err(db_err)?,
            None => sqlx::query_scalar(
                "SELECT COALESCE(SUM(CASE WHEN r.submitted_at IS NOT NULL \
                 THEN CASE WHEN s.source_type = 'external_invoice' \
                 THEN r.amount - r.issued_amount - r.released_amount \
                 ELSE r.amount - r.released_amount END ELSE 0 END), 0) \
                 FROM invoice_request_sources s JOIN invoice_requests r \
                 ON r.tenant_id = s.tenant_id AND r.organization_id = s.organization_id AND r.id = s.request_id \
                 WHERE s.tenant_id = $1 AND s.organization_id = $2 AND s.source_type = $3 \
                 AND s.source_document_id = $4",
            )
            .bind(tenant_id)
            .bind(organization_id)
            .bind(source_type)
            .bind(source_id)
            .fetch_one(&mut *self.tx)
            .await
            .map_err(db_err)?,
        };
        let available = base - occupied;
        if available < Decimal::ZERO {
            return Err(invalid_data(format!(
                "开票来源 {source_id} 的未释放占用超过来源可用额"
            )));
        }
        Ok(Some(to_money(available)?))
    }

    async fn committed_credit_amount(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        original_invoice_id: DocumentId,
        excluding_request_id: Option<DocumentId>,
    ) -> Result<Money, AppError> {
        let source_type = InvoiceRequestSourceType::ExternalInvoice.as_code();
        let amount: Decimal = match excluding_request_id {
            Some(request_id) => sqlx::query_scalar(
                "SELECT COALESCE(SUM(r.amount - r.issued_amount), 0) \
                 FROM invoice_requests r JOIN invoice_request_sources s \
                 ON s.tenant_id = r.tenant_id AND s.organization_id = r.organization_id AND s.request_id = r.id \
                 WHERE r.tenant_id = $1 AND r.organization_id = $2 AND r.kind = 'credit' \
                 AND r.original_invoice_id = $3 AND r.status NOT IN ('rejected','cancelled') \
                 AND s.source_type = $4 AND s.source_document_id = $5 AND r.id <> $6",
            )
            .bind(tenant_id)
            .bind(organization_id)
            .bind(original_invoice_id)
            .bind(source_type)
            .bind(original_invoice_id)
            .bind(request_id)
            .fetch_one(&mut *self.tx)
            .await
            .map_err(db_err)?,
            None => sqlx::query_scalar(
                "SELECT COALESCE(SUM(r.amount - r.issued_amount), 0) \
                 FROM invoice_requests r JOIN invoice_request_sources s \
                 ON s.tenant_id = r.tenant_id AND s.organization_id = r.organization_id AND s.request_id = r.id \
                 WHERE r.tenant_id = $1 AND r.organization_id = $2 AND r.kind = 'credit' \
                 AND r.original_invoice_id = $3 AND r.status NOT IN ('rejected','cancelled') \
                 AND s.source_type = $4 AND s.source_document_id = $5",
            )
            .bind(tenant_id)
            .bind(organization_id)
            .bind(original_invoice_id)
            .bind(source_type)
            .bind(original_invoice_id)
            .fetch_one(&mut *self.tx)
            .await
            .map_err(db_err)?,
        };
        to_money(amount)
    }
}
