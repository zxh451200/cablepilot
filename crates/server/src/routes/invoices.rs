//! 开票申请、供应商交接与外部票事件。租户、组织、操作人和授权上下文均由服务端注入。

use crate::auth::{idempotency_key, Auth};
use crate::error::ApiError;
use crate::routes::{
    redact_sensitive, require_company_warehouse, require_object_owned, require_organization,
    to_json,
};
use crate::state::AppState;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::Json;
use cablepilot_core::domain::identity::{permission, AuthContext};
use cablepilot_core::domain::ids::DocumentId;
use cablepilot_core::domain::invoice::{
    ExternalInvoice, ExternalInvoiceEventKind, InvoiceHandoffOutcome, InvoiceRequest,
    InvoiceRequestKind, InvoiceRequestSourceType,
};
use cablepilot_core::domain::quantity::Money;
use cablepilot_core::repository::InvoiceHandoffState;
use cablepilot_core::services::invoice::{
    ApproveInvoiceRequestCommand, CancelInvoiceRequestCommand, CompleteInvoiceHandoffCommand,
    CreateExternalInvoiceCommand, CreateInvoiceRequestCommand, InvoiceHandoffReconciliationOutcome,
    NewInvoiceRequestSource, QueueInvoiceHandoffCommand, ReconcileInvoiceHandoffCommand,
    RecordExternalInvoiceEventCommand, RejectInvoiceRequestCommand, StartInvoiceHandoffCommand,
    SubmitInvoiceRequestCommand,
};
use cablepilot_core::AppError;
use serde::Deserialize;

async fn require_request_scope(
    state: &AppState,
    auth: &AuthContext,
    request_id: DocumentId,
) -> Result<InvoiceRequest, ApiError> {
    let request = state
        .invoices()
        .get_request(
            state.company.tenant_id,
            state.company.organization_id,
            request_id,
        )
        .await?
        .request;
    require_object_owned(
        auth,
        "invoice_request",
        state.company.organization_id,
        None,
        Some(request.created_by),
        &[],
        request.id,
    )?;
    Ok(request)
}

async fn require_handoff_scope(
    state: &AppState,
    auth: &AuthContext,
    handoff_id: DocumentId,
) -> Result<InvoiceHandoffState, ApiError> {
    let handoff = state
        .invoices()
        .get_handoff(
            state.company.tenant_id,
            state.company.organization_id,
            handoff_id,
        )
        .await?;
    let request = require_request_scope(state, auth, handoff.handoff.request_id).await?;
    require_object_owned(
        auth,
        "invoice_handoff",
        state.company.organization_id,
        None,
        Some(request.created_by),
        &[],
        handoff.handoff.id,
    )?;
    Ok(handoff)
}

async fn require_external_invoice_scope(
    state: &AppState,
    auth: &AuthContext,
    external_invoice_id: DocumentId,
) -> Result<ExternalInvoice, ApiError> {
    let invoice = state
        .invoices()
        .get_external_invoice(
            state.company.tenant_id,
            state.company.organization_id,
            external_invoice_id,
        )
        .await?;
    let request = require_request_scope(state, auth, invoice.request_id).await?;
    require_object_owned(
        auth,
        "external_invoice",
        state.company.organization_id,
        None,
        Some(request.created_by),
        &[],
        invoice.id,
    )?;
    Ok(invoice)
}

fn require_manage(auth: &AuthContext) -> Result<(), ApiError> {
    auth.require(permission::FINANCE_MANAGE)?;
    Ok(())
}

fn require_amount(auth: &AuthContext) -> Result<(), ApiError> {
    if auth.allows_field("finance.amount") {
        Ok(())
    } else {
        Err(AppError::Forbidden("finance.amount".into()).into())
    }
}

fn response<T: serde::Serialize>(
    value: T,
    auth: &AuthContext,
) -> Result<Json<serde_json::Value>, ApiError> {
    Ok(Json(redact_sensitive(to_json(value)?, auth)))
}

async fn require_source_scope(
    state: &AppState,
    auth: &AuthContext,
    source_type: InvoiceRequestSourceType,
    source_id: DocumentId,
) -> Result<(), ApiError> {
    let tenant_id = state.company.tenant_id;
    let organization_id = state.company.organization_id;
    match source_type {
        InvoiceRequestSourceType::SalesOrder => {
            let order = state
                .sales
                .list_orders(tenant_id)
                .await?
                .into_iter()
                .map(|(order, _)| order)
                .find(|order| order.id == source_id)
                .ok_or_else(|| AppError::NotFound(format!("销售订单 {source_id}")))?;
            ensure_source_organization(order.organization_id, organization_id, source_id)?;
            require_company_warehouse(state, auth, "sales_order", order.warehouse_id).await?;
            require_object_owned(
                auth,
                "sales_order",
                organization_id,
                Some(order.warehouse_id),
                None,
                &[],
                order.id,
            )?;
        }
        InvoiceRequestSourceType::SalesDelivery => {
            let delivery = state
                .sales
                .list_deliveries(tenant_id, None)
                .await?
                .into_iter()
                .map(|(delivery, _)| delivery)
                .find(|delivery| delivery.id == source_id)
                .ok_or_else(|| AppError::NotFound(format!("销售交付 {source_id}")))?;
            ensure_source_organization(delivery.organization_id, organization_id, source_id)?;
            require_company_warehouse(state, auth, "sales_delivery", delivery.warehouse_id).await?;
            require_object_owned(
                auth,
                "sales_delivery",
                organization_id,
                Some(delivery.warehouse_id),
                None,
                &[],
                delivery.id,
            )?;
        }
        InvoiceRequestSourceType::SalesReturn => {
            let sales_return = state
                .sales
                .list_returns(tenant_id)
                .await?
                .into_iter()
                .map(|(sales_return, _)| sales_return)
                .find(|sales_return| sales_return.id == source_id)
                .ok_or_else(|| AppError::NotFound(format!("销售退货 {source_id}")))?;
            ensure_source_organization(sales_return.organization_id, organization_id, source_id)?;
            require_company_warehouse(state, auth, "sales_return", sales_return.warehouse_id)
                .await?;
            require_object_owned(
                auth,
                "sales_return",
                organization_id,
                Some(sales_return.warehouse_id),
                None,
                &[],
                sales_return.id,
            )?;
        }
        InvoiceRequestSourceType::GoodsReceipt => {
            let receipt = state
                .purchase
                .list_receipts(tenant_id)
                .await?
                .into_iter()
                .map(|(receipt, _)| receipt)
                .find(|receipt| receipt.id == source_id)
                .ok_or_else(|| AppError::NotFound(format!("收货单 {source_id}")))?;
            ensure_source_organization(receipt.organization_id, organization_id, source_id)?;
            require_company_warehouse(state, auth, "goods_receipt", receipt.warehouse_id).await?;
            require_object_owned(
                auth,
                "goods_receipt",
                organization_id,
                Some(receipt.warehouse_id),
                None,
                &[],
                receipt.id,
            )?;
        }
        InvoiceRequestSourceType::PurchaseReturn => {
            let purchase_return = state
                .purchase
                .list_returns(tenant_id)
                .await?
                .into_iter()
                .map(|(purchase_return, _)| purchase_return)
                .find(|purchase_return| purchase_return.id == source_id)
                .ok_or_else(|| AppError::NotFound(format!("采购退货 {source_id}")))?;
            ensure_source_organization(
                purchase_return.organization_id,
                organization_id,
                source_id,
            )?;
            require_company_warehouse(state, auth, "purchase_return", purchase_return.warehouse_id)
                .await?;
            require_object_owned(
                auth,
                "purchase_return",
                organization_id,
                Some(purchase_return.warehouse_id),
                None,
                &[],
                purchase_return.id,
            )?;
        }
        InvoiceRequestSourceType::FinanceDocument => {
            let document = state
                .finance
                .list_documents(tenant_id, organization_id)
                .await?
                .into_iter()
                .find(|document| document.id == source_id)
                .ok_or_else(|| AppError::NotFound(format!("财务单据 {source_id}")))?;
            require_object_owned(
                auth,
                "finance_document",
                organization_id,
                None,
                None,
                &[],
                document.id,
            )?;
        }
        InvoiceRequestSourceType::ExternalInvoice => {
            require_external_invoice_scope(state, auth, source_id).await?;
        }
    }
    Ok(())
}

fn ensure_source_organization(
    actual: cablepilot_core::domain::ids::OrganizationId,
    expected: cablepilot_core::domain::ids::OrganizationId,
    source_id: DocumentId,
) -> Result<(), ApiError> {
    if actual == expected {
        Ok(())
    } else {
        Err(AppError::NotFound(format!("来源单据 {source_id}")).into())
    }
}

pub async fn list_requests(
    State(state): State<AppState>,
    auth: Auth,
) -> Result<Json<Vec<serde_json::Value>>, ApiError> {
    auth.require(permission::FINANCE_VIEW)?;
    let requests = state
        .invoices()
        .list_requests(state.company.tenant_id, state.company.organization_id)
        .await?
        .into_iter()
        .filter(|request| {
            auth.0.allows_object(
                "invoice_request",
                state.company.organization_id,
                None,
                Some(request.request.created_by),
                &[],
                request.request.id,
            )
        })
        .map(|request| to_json(request).map(|value| redact_sensitive(value, &auth.0)))
        .collect::<Result<Vec<_>, ApiError>>()?;
    Ok(Json(requests))
}

pub async fn get_request(
    State(state): State<AppState>,
    auth: Auth,
    Path(request_id): Path<DocumentId>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::FINANCE_VIEW)?;
    require_request_scope(&state, &auth.0, request_id).await?;
    let mut detail = state
        .invoices()
        .get_request_detail(
            state.company.tenant_id,
            state.company.organization_id,
            request_id,
        )
        .await?;
    let owner = detail.request.request.created_by;
    detail.handoffs.retain(|handoff| {
        auth.0.allows_object(
            "invoice_handoff",
            handoff.handoff.organization_id,
            None,
            Some(owner),
            &[],
            handoff.handoff.id,
        )
    });
    detail.external_invoices.retain(|invoice| {
        auth.0.allows_object(
            "external_invoice",
            state.company.organization_id,
            None,
            Some(owner),
            &[],
            invoice.id,
        )
    });
    response(detail, &auth.0)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateRequest {
    pub document_no: String,
    pub kind: InvoiceRequestKind,
    pub sources: Vec<NewInvoiceRequestSource>,
    pub amount: Money,
    pub currency: String,
    pub original_invoice_id: Option<DocumentId>,
}

pub async fn create_request(
    State(state): State<AppState>,
    auth: Auth,
    headers: HeaderMap,
    Json(request): Json<CreateRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_manage(&auth.0)?;
    require_amount(&auth.0)?;
    require_organization(&auth.0, "invoice_request", state.company.organization_id)?;
    for source in &request.sources {
        require_source_scope(
            &state,
            &auth.0,
            source.source_type,
            source.source_document_id,
        )
        .await?;
    }
    if let Some(original_invoice_id) = request.original_invoice_id {
        require_external_invoice_scope(&state, &auth.0, original_invoice_id).await?;
    }
    let request = state
        .invoices()
        .create_request(CreateInvoiceRequestCommand {
            tenant_id: state.company.tenant_id,
            organization_id: state.company.organization_id,
            document_no: request.document_no,
            kind: request.kind,
            sources: request.sources,
            amount: request.amount,
            currency: request.currency,
            original_invoice_id: request.original_invoice_id,
            actor_user_id: auth.user_id,
            idempotency_key: idempotency_key(&headers)?,
        })
        .await?;
    response(request, &auth.0)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestAction {
    pub expected_version: i64,
}

pub async fn submit_request(
    State(state): State<AppState>,
    auth: Auth,
    Path(request_id): Path<DocumentId>,
    headers: HeaderMap,
    Json(request): Json<RequestAction>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_manage(&auth.0)?;
    require_request_scope(&state, &auth.0, request_id).await?;
    let result = state
        .invoices()
        .submit_request(SubmitInvoiceRequestCommand {
            tenant_id: state.company.tenant_id,
            organization_id: state.company.organization_id,
            request_id,
            expected_version: request.expected_version,
            actor_user_id: auth.user_id,
            idempotency_key: idempotency_key(&headers)?,
        })
        .await?;
    response(result, &auth.0)
}

pub async fn approve_request(
    State(state): State<AppState>,
    auth: Auth,
    Path(request_id): Path<DocumentId>,
    headers: HeaderMap,
    Json(request): Json<RequestAction>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_manage(&auth.0)?;
    require_request_scope(&state, &auth.0, request_id).await?;
    let result = state
        .invoices()
        .approve_request(ApproveInvoiceRequestCommand {
            tenant_id: state.company.tenant_id,
            organization_id: state.company.organization_id,
            request_id,
            expected_version: request.expected_version,
            actor_user_id: auth.user_id,
            idempotency_key: idempotency_key(&headers)?,
        })
        .await?;
    response(result, &auth.0)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReasonAction {
    pub expected_version: i64,
    pub reason: String,
}

pub async fn reject_request(
    State(state): State<AppState>,
    auth: Auth,
    Path(request_id): Path<DocumentId>,
    headers: HeaderMap,
    Json(request): Json<ReasonAction>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_manage(&auth.0)?;
    require_request_scope(&state, &auth.0, request_id).await?;
    let result = state
        .invoices()
        .reject_request(RejectInvoiceRequestCommand {
            tenant_id: state.company.tenant_id,
            organization_id: state.company.organization_id,
            request_id,
            expected_version: request.expected_version,
            reason: request.reason,
            actor_user_id: auth.user_id,
            idempotency_key: idempotency_key(&headers)?,
        })
        .await?;
    response(result, &auth.0)
}

pub async fn cancel_request(
    State(state): State<AppState>,
    auth: Auth,
    Path(request_id): Path<DocumentId>,
    headers: HeaderMap,
    Json(request): Json<ReasonAction>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_manage(&auth.0)?;
    require_request_scope(&state, &auth.0, request_id).await?;
    let result = state
        .invoices()
        .cancel_request(CancelInvoiceRequestCommand {
            tenant_id: state.company.tenant_id,
            organization_id: state.company.organization_id,
            request_id,
            expected_version: request.expected_version,
            reason: request.reason,
            actor_user_id: auth.user_id,
            idempotency_key: idempotency_key(&headers)?,
        })
        .await?;
    response(result, &auth.0)
}

pub async fn list_handoffs(
    State(state): State<AppState>,
    auth: Auth,
    Path(request_id): Path<DocumentId>,
) -> Result<Json<Vec<serde_json::Value>>, ApiError> {
    auth.require(permission::FINANCE_VIEW)?;
    let request = require_request_scope(&state, &auth.0, request_id).await?;
    let handoffs = state
        .invoices()
        .list_handoffs(
            state.company.tenant_id,
            state.company.organization_id,
            request_id,
        )
        .await?
        .into_iter()
        .filter(|handoff| {
            auth.0.allows_object(
                "invoice_handoff",
                state.company.organization_id,
                None,
                Some(request.created_by),
                &[],
                handoff.handoff.id,
            )
        })
        .map(|handoff| to_json(handoff).map(|value| redact_sensitive(value, &auth.0)))
        .collect::<Result<Vec<_>, ApiError>>()?;
    Ok(Json(handoffs))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueHandoffRequest {
    pub expected_version: i64,
    pub provider: String,
    pub amount: Money,
}

pub async fn queue_handoff(
    State(state): State<AppState>,
    auth: Auth,
    Path(request_id): Path<DocumentId>,
    headers: HeaderMap,
    Json(request): Json<QueueHandoffRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_manage(&auth.0)?;
    require_amount(&auth.0)?;
    require_request_scope(&state, &auth.0, request_id).await?;
    require_organization(&auth.0, "invoice_handoff", state.company.organization_id)?;
    let result = state
        .invoices()
        .queue_handoff(QueueInvoiceHandoffCommand {
            tenant_id: state.company.tenant_id,
            organization_id: state.company.organization_id,
            request_id,
            expected_version: request.expected_version,
            provider: request.provider,
            amount: request.amount,
            actor_user_id: auth.user_id,
            idempotency_key: idempotency_key(&headers)?,
        })
        .await?;
    response(result, &auth.0)
}

pub async fn get_handoff(
    State(state): State<AppState>,
    auth: Auth,
    Path(handoff_id): Path<DocumentId>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::FINANCE_VIEW)?;
    let handoff = require_handoff_scope(&state, &auth.0, handoff_id).await?;
    response(handoff, &auth.0)
}

pub async fn start_handoff(
    State(state): State<AppState>,
    auth: Auth,
    Path(handoff_id): Path<DocumentId>,
    headers: HeaderMap,
    Json(request): Json<RequestAction>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_manage(&auth.0)?;
    require_handoff_scope(&state, &auth.0, handoff_id).await?;
    let result = state
        .invoices()
        .start_handoff(StartInvoiceHandoffCommand {
            tenant_id: state.company.tenant_id,
            organization_id: state.company.organization_id,
            handoff_id,
            expected_version: request.expected_version,
            actor_user_id: auth.user_id,
            idempotency_key: idempotency_key(&headers)?,
        })
        .await?;
    response(result, &auth.0)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompleteHandoffRequest {
    pub expected_version: i64,
    pub attempt_id: DocumentId,
    pub outcome: InvoiceHandoffOutcome,
    pub provider_reference: Option<String>,
    pub external_invoice_id: Option<DocumentId>,
    pub failure_code: Option<String>,
}

pub async fn complete_handoff(
    State(state): State<AppState>,
    auth: Auth,
    Path(handoff_id): Path<DocumentId>,
    headers: HeaderMap,
    Json(request): Json<CompleteHandoffRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_manage(&auth.0)?;
    require_handoff_scope(&state, &auth.0, handoff_id).await?;
    let result = state
        .invoices()
        .complete_handoff(CompleteInvoiceHandoffCommand {
            tenant_id: state.company.tenant_id,
            organization_id: state.company.organization_id,
            handoff_id,
            expected_version: request.expected_version,
            attempt_id: request.attempt_id,
            outcome: request.outcome,
            provider_reference: request.provider_reference,
            external_invoice_id: request.external_invoice_id,
            failure_code: request.failure_code,
            actor_user_id: auth.user_id,
            idempotency_key: idempotency_key(&headers)?,
        })
        .await?;
    response(result, &auth.0)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReconcileHandoffRequest {
    pub expected_version: i64,
    pub outcome: InvoiceHandoffReconciliationOutcome,
    pub evidence: String,
}

pub async fn reconcile_handoff(
    State(state): State<AppState>,
    auth: Auth,
    Path(handoff_id): Path<DocumentId>,
    headers: HeaderMap,
    Json(request): Json<ReconcileHandoffRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_manage(&auth.0)?;
    require_handoff_scope(&state, &auth.0, handoff_id).await?;
    let result = state
        .invoices()
        .reconcile_handoff(ReconcileInvoiceHandoffCommand {
            tenant_id: state.company.tenant_id,
            organization_id: state.company.organization_id,
            handoff_id,
            expected_version: request.expected_version,
            outcome: request.outcome,
            evidence: request.evidence,
            actor_user_id: auth.user_id,
            idempotency_key: idempotency_key(&headers)?,
        })
        .await?;
    response(result, &auth.0)
}

#[derive(Deserialize)]
pub struct ExternalInvoiceListQuery {
    pub request_id: Option<DocumentId>,
}

pub async fn list_external_invoices(
    State(state): State<AppState>,
    auth: Auth,
    Query(query): Query<ExternalInvoiceListQuery>,
) -> Result<Json<Vec<serde_json::Value>>, ApiError> {
    auth.require(permission::FINANCE_VIEW)?;
    let request_scope = if let Some(request_id) = query.request_id {
        let request = require_request_scope(&state, &auth.0, request_id).await?;
        Some((request.created_by, request.id))
    } else {
        None
    };
    let mut visible = Vec::new();
    for invoice in state
        .invoices()
        .list_external_invoices(
            state.company.tenant_id,
            state.company.organization_id,
            query.request_id,
        )
        .await?
    {
        let (request_owner, invoice_request_id) = if let Some(scope) = request_scope {
            scope
        } else {
            match state
                .invoices()
                .get_request(
                    state.company.tenant_id,
                    state.company.organization_id,
                    invoice.request_id,
                )
                .await
            {
                Ok(request) => (request.request.created_by, request.request.id),
                Err(AppError::NotFound(_)) => continue,
                Err(error) => return Err(error.into()),
            }
        };
        if auth.0.allows_object(
            "invoice_request",
            state.company.organization_id,
            None,
            Some(request_owner),
            &[],
            invoice_request_id,
        ) && auth.0.allows_object(
            "external_invoice",
            state.company.organization_id,
            None,
            Some(request_owner),
            &[],
            invoice.id,
        ) {
            visible.push(to_json(invoice).map(|value| redact_sensitive(value, &auth.0))?);
        }
    }
    Ok(Json(visible))
}

pub async fn get_external_invoice(
    State(state): State<AppState>,
    auth: Auth,
    Path(external_invoice_id): Path<DocumentId>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::FINANCE_VIEW)?;
    let invoice = require_external_invoice_scope(&state, &auth.0, external_invoice_id).await?;
    response(invoice, &auth.0)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateExternalInvoiceRequest {
    pub handoff_id: DocumentId,
    pub expected_version: i64,
    pub external_invoice_id: DocumentId,
    pub invoice_no: String,
}

pub async fn create_external_invoice(
    State(state): State<AppState>,
    auth: Auth,
    headers: HeaderMap,
    Json(request): Json<CreateExternalInvoiceRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_manage(&auth.0)?;
    require_handoff_scope(&state, &auth.0, request.handoff_id).await?;
    require_organization(&auth.0, "external_invoice", state.company.organization_id)?;
    let invoice = state
        .invoices()
        .create_external_invoice(CreateExternalInvoiceCommand {
            tenant_id: state.company.tenant_id,
            organization_id: state.company.organization_id,
            handoff_id: request.handoff_id,
            expected_version: request.expected_version,
            external_invoice_id: request.external_invoice_id,
            invoice_no: request.invoice_no,
            actor_user_id: auth.user_id,
            idempotency_key: idempotency_key(&headers)?,
        })
        .await?;
    response(invoice, &auth.0)
}

pub async fn list_external_invoice_events(
    State(state): State<AppState>,
    auth: Auth,
    Path(external_invoice_id): Path<DocumentId>,
) -> Result<Json<Vec<serde_json::Value>>, ApiError> {
    auth.require(permission::FINANCE_VIEW)?;
    require_external_invoice_scope(&state, &auth.0, external_invoice_id).await?;
    let events = state
        .invoices()
        .list_external_invoice_events(
            state.company.tenant_id,
            state.company.organization_id,
            external_invoice_id,
        )
        .await?
        .into_iter()
        .map(|event| to_json(event).map(|value| redact_sensitive(value, &auth.0)))
        .collect::<Result<Vec<_>, ApiError>>()?;
    Ok(Json(events))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordExternalInvoiceEventRequest {
    pub event_id: String,
    pub sequence: u64,
    pub kind: ExternalInvoiceEventKind,
    pub amount: Money,
    pub currency: String,
    pub occurred_at: String,
}

pub async fn record_external_invoice_event(
    State(state): State<AppState>,
    auth: Auth,
    Path(external_invoice_id): Path<DocumentId>,
    headers: HeaderMap,
    Json(request): Json<RecordExternalInvoiceEventRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_manage(&auth.0)?;
    require_amount(&auth.0)?;
    require_external_invoice_scope(&state, &auth.0, external_invoice_id).await?;
    let result = state
        .invoices()
        .record_external_invoice_event(RecordExternalInvoiceEventCommand {
            tenant_id: state.company.tenant_id,
            organization_id: state.company.organization_id,
            external_invoice_id,
            event_id: request.event_id,
            sequence: request.sequence,
            kind: request.kind,
            amount: request.amount,
            currency: request.currency,
            occurred_at: request.occurred_at,
            actor_user_id: auth.user_id,
            idempotency_key: idempotency_key(&headers)?,
        })
        .await?;
    response(result, &auth.0)
}
