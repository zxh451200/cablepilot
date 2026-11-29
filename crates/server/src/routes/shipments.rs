//! 物流、签收、异常与凭证。业务命令的租户、组织和操作人均由服务端注入。

use crate::auth::{idempotency_key, Auth};
use crate::error::ApiError;
use crate::routes::{
    redact_sensitive, require_company_warehouse, require_object, require_organization, to_json,
};
use crate::state::AppState;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::Json;
use cablepilot_core::domain::identity::{permission, AuthContext};
use cablepilot_core::domain::ids::DocumentId;
use cablepilot_core::domain::shipment::{DeliveryExceptionType, ShipmentStatus};
use cablepilot_core::repository::ShipmentState;
use cablepilot_core::services::shipment::{
    ConfirmSignoffCommand, CreateShipmentCommand, CreateSignoffCommand, LinkEvidenceCommand,
    NewSignoffLine, OpenExceptionCommand, RecordTrackingEventCommand, ResolveExceptionCommand,
};
use cablepilot_core::AppError;
use rust_decimal::Decimal;
use serde::Deserialize;

async fn require_shipment_scope(
    state: &AppState,
    auth: &AuthContext,
    shipment_id: DocumentId,
) -> Result<ShipmentState, ApiError> {
    let shipment = state
        .shipments
        .get(
            state.company.tenant_id,
            state.company.organization_id,
            shipment_id,
        )
        .await?;
    require_company_warehouse(state, auth, "shipment", shipment.shipment.warehouse_id).await?;
    require_object(
        auth,
        "shipment",
        state.company.organization_id,
        Some(shipment.shipment.warehouse_id),
        shipment_id,
    )?;
    Ok(shipment)
}

async fn require_delivery_scope(
    state: &AppState,
    auth: &AuthContext,
    delivery_id: DocumentId,
) -> Result<(), ApiError> {
    let delivery = state
        .sales
        .list_deliveries(state.company.tenant_id, None)
        .await?
        .into_iter()
        .map(|(delivery, _)| delivery)
        .find(|delivery| delivery.id == delivery_id)
        .ok_or_else(|| AppError::NotFound(format!("销售交付 {delivery_id}")))?;
    if delivery.organization_id != state.company.organization_id {
        return Err(AppError::NotFound(format!("销售交付 {delivery_id}")).into());
    }
    require_company_warehouse(state, auth, "sales_delivery", delivery.warehouse_id).await?;
    require_object(
        auth,
        "sales_delivery",
        state.company.organization_id,
        Some(delivery.warehouse_id),
        delivery_id,
    )
}

fn shipment_response(
    shipment: ShipmentState,
    auth: &AuthContext,
) -> Result<Json<serde_json::Value>, ApiError> {
    Ok(Json(redact_sensitive(to_json(shipment)?, auth)))
}

pub async fn list(
    State(state): State<AppState>,
    auth: Auth,
) -> Result<Json<Vec<serde_json::Value>>, ApiError> {
    auth.require(permission::INVENTORY_VIEW)?;
    let shipments = state
        .shipments
        .list(state.company.tenant_id, state.company.organization_id)
        .await?
        .into_iter()
        .filter(|shipment| {
            auth.0.allows_object(
                "shipment",
                state.company.organization_id,
                Some(shipment.shipment.warehouse_id),
                None,
                &[],
                shipment.shipment.id,
            )
        })
        .map(|shipment| to_json(shipment).map(|value| redact_sensitive(value, &auth.0)))
        .collect::<Result<Vec<_>, ApiError>>()?;
    Ok(Json(shipments))
}

pub async fn get(
    State(state): State<AppState>,
    auth: Auth,
    Path(shipment_id): Path<DocumentId>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::INVENTORY_VIEW)?;
    let shipment = require_shipment_scope(&state, &auth.0, shipment_id).await?;
    shipment_response(shipment, &auth.0)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateShipmentRequest {
    pub sales_delivery_id: DocumentId,
    pub document_no: String,
    pub carrier: Option<String>,
    pub tracking_no: Option<String>,
}

pub async fn create(
    State(state): State<AppState>,
    auth: Auth,
    headers: HeaderMap,
    Json(request): Json<CreateShipmentRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::INVENTORY_ISSUE)?;
    require_delivery_scope(&state, &auth.0, request.sales_delivery_id).await?;
    let delivery = state
        .sales
        .list_deliveries(state.company.tenant_id, None)
        .await?
        .into_iter()
        .map(|(delivery, _)| delivery)
        .find(|delivery| delivery.id == request.sales_delivery_id)
        .ok_or_else(|| AppError::NotFound(format!("销售交付 {}", request.sales_delivery_id)))?;
    require_company_warehouse(&state, &auth.0, "shipment", delivery.warehouse_id).await?;
    let shipment = state
        .shipments
        .create_from_delivery(CreateShipmentCommand {
            tenant_id: state.company.tenant_id,
            organization_id: state.company.organization_id,
            sales_delivery_id: request.sales_delivery_id,
            document_no: request.document_no,
            carrier: request.carrier,
            tracking_no: request.tracking_no,
            actor_user_id: auth.user_id,
            idempotency_key: idempotency_key(&headers)?,
        })
        .await?;
    shipment_response(shipment, &auth.0)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrackingEventRequest {
    pub expected_version: i64,
    pub event_type: String,
    pub description: Option<String>,
    pub location: Option<String>,
    pub occurred_at: String,
    pub new_status: Option<ShipmentStatus>,
}

pub async fn record_tracking_event(
    State(state): State<AppState>,
    auth: Auth,
    Path(shipment_id): Path<DocumentId>,
    headers: HeaderMap,
    Json(request): Json<TrackingEventRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::INVENTORY_ISSUE)?;
    require_shipment_scope(&state, &auth.0, shipment_id).await?;
    let event = state
        .shipments
        .record_tracking_event(RecordTrackingEventCommand {
            tenant_id: state.company.tenant_id,
            organization_id: state.company.organization_id,
            shipment_id,
            expected_version: request.expected_version,
            event_type: request.event_type,
            description: request.description,
            location: request.location,
            occurred_at: request.occurred_at,
            new_status: request.new_status,
            actor_user_id: auth.user_id,
            idempotency_key: idempotency_key(&headers)?,
        })
        .await?;
    Ok(Json(redact_sensitive(to_json(event)?, &auth.0)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewSignoffLineRequest {
    pub shipment_line_id: DocumentId,
    pub signed_qty: Decimal,
    pub refused_qty: Decimal,
    pub unresolved_qty: Decimal,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateSignoffRequest {
    pub receiver_name: String,
    pub note: Option<String>,
    pub lines: Vec<NewSignoffLineRequest>,
}

pub async fn create_signoff(
    State(state): State<AppState>,
    auth: Auth,
    Path(shipment_id): Path<DocumentId>,
    headers: HeaderMap,
    Json(request): Json<CreateSignoffRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::INVENTORY_ISSUE)?;
    let shipment = require_shipment_scope(&state, &auth.0, shipment_id).await?;
    require_organization(&auth.0, "delivery_signoff", state.company.organization_id)?;
    require_company_warehouse(
        &state,
        &auth.0,
        "delivery_signoff",
        shipment.shipment.warehouse_id,
    )
    .await?;
    let (signoff, lines) = state
        .shipments
        .create_signoff(CreateSignoffCommand {
            tenant_id: state.company.tenant_id,
            organization_id: state.company.organization_id,
            shipment_id,
            receiver_name: request.receiver_name,
            note: request.note,
            lines: request
                .lines
                .into_iter()
                .map(|line| NewSignoffLine {
                    shipment_line_id: line.shipment_line_id,
                    signed_qty: line.signed_qty,
                    refused_qty: line.refused_qty,
                    unresolved_qty: line.unresolved_qty,
                })
                .collect(),
            actor_user_id: auth.user_id,
            idempotency_key: idempotency_key(&headers)?,
        })
        .await?;
    Ok(Json(redact_sensitive(
        to_json(serde_json::json!({ "signoff": signoff, "lines": lines }))?,
        &auth.0,
    )))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfirmSignoffRequest {
    pub expected_version: i64,
    pub signed_at: String,
}

pub async fn confirm_signoff(
    State(state): State<AppState>,
    auth: Auth,
    Path(shipment_id): Path<DocumentId>,
    headers: HeaderMap,
    Json(request): Json<ConfirmSignoffRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::INVENTORY_ISSUE)?;
    let shipment = require_shipment_scope(&state, &auth.0, shipment_id).await?;
    let signoff_id = shipment
        .signoff
        .as_ref()
        .map(|(signoff, _)| signoff.id)
        .ok_or_else(|| AppError::NotFound("该物流单尚未创建签收".into()))?;
    require_company_warehouse(
        &state,
        &auth.0,
        "delivery_signoff",
        shipment.shipment.warehouse_id,
    )
    .await?;
    require_object(
        &auth.0,
        "delivery_signoff",
        state.company.organization_id,
        Some(shipment.shipment.warehouse_id),
        signoff_id,
    )?;
    let shipment = state
        .shipments
        .confirm_signoff(ConfirmSignoffCommand {
            tenant_id: state.company.tenant_id,
            organization_id: state.company.organization_id,
            shipment_id,
            expected_version: request.expected_version,
            signed_at: request.signed_at,
            actor_user_id: auth.user_id,
            idempotency_key: idempotency_key(&headers)?,
        })
        .await?;
    shipment_response(shipment, &auth.0)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenExceptionRequest {
    pub signoff_line_id: Option<DocumentId>,
    pub exception_type: DeliveryExceptionType,
    pub description: String,
}

pub async fn open_exception(
    State(state): State<AppState>,
    auth: Auth,
    Path(shipment_id): Path<DocumentId>,
    headers: HeaderMap,
    Json(request): Json<OpenExceptionRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::INVENTORY_ISSUE)?;
    let shipment = require_shipment_scope(&state, &auth.0, shipment_id).await?;
    require_company_warehouse(
        &state,
        &auth.0,
        "delivery_exception",
        shipment.shipment.warehouse_id,
    )
    .await?;
    require_organization(&auth.0, "delivery_exception", state.company.organization_id)?;
    let exception = state
        .shipments
        .open_exception(OpenExceptionCommand {
            tenant_id: state.company.tenant_id,
            organization_id: state.company.organization_id,
            shipment_id,
            signoff_line_id: request.signoff_line_id,
            exception_type: request.exception_type,
            description: request.description,
            actor_user_id: auth.user_id,
            idempotency_key: idempotency_key(&headers)?,
        })
        .await?;
    Ok(Json(redact_sensitive(to_json(exception)?, &auth.0)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolveExceptionRequest {
    pub expected_version: i64,
    pub resolution_note: String,
}

pub async fn resolve_exception(
    State(state): State<AppState>,
    auth: Auth,
    Path((shipment_id, exception_id)): Path<(DocumentId, DocumentId)>,
    headers: HeaderMap,
    Json(request): Json<ResolveExceptionRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::INVENTORY_ISSUE)?;
    let shipment = require_shipment_scope(&state, &auth.0, shipment_id).await?;
    if !shipment
        .exceptions
        .iter()
        .any(|item| item.id == exception_id)
    {
        return Err(AppError::NotFound(format!("异常 {exception_id}")).into());
    }
    require_company_warehouse(
        &state,
        &auth.0,
        "delivery_exception",
        shipment.shipment.warehouse_id,
    )
    .await?;
    require_object(
        &auth.0,
        "delivery_exception",
        state.company.organization_id,
        Some(shipment.shipment.warehouse_id),
        exception_id,
    )?;
    let exception = state
        .shipments
        .resolve_exception(ResolveExceptionCommand {
            tenant_id: state.company.tenant_id,
            organization_id: state.company.organization_id,
            shipment_id,
            exception_id,
            expected_version: request.expected_version,
            resolution_note: request.resolution_note,
            actor_user_id: auth.user_id,
            idempotency_key: idempotency_key(&headers)?,
        })
        .await?;
    Ok(Json(redact_sensitive(to_json(exception)?, &auth.0)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LinkEvidenceRequest {
    pub attachment_id: DocumentId,
    pub signoff_id: Option<DocumentId>,
    pub exception_id: Option<DocumentId>,
}

pub async fn link_evidence(
    State(state): State<AppState>,
    auth: Auth,
    Path(shipment_id): Path<DocumentId>,
    headers: HeaderMap,
    Json(request): Json<LinkEvidenceRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::INVENTORY_ISSUE)?;
    let shipment = require_shipment_scope(&state, &auth.0, shipment_id).await?;
    let attachment = state
        .attachments
        .get(
            state.company.tenant_id,
            state.company.organization_id,
            request.attachment_id,
            &auth.0,
        )
        .await?;
    if attachment.source_type
        != cablepilot_core::domain::attachment::AttachmentSourceType::SalesDelivery
        || attachment.source_id != shipment.shipment.sales_delivery_id
    {
        return Err(AppError::Validation("附件必须来源于本物流单的销售交付".into()).into());
    }
    require_delivery_scope(&state, &auth.0, attachment.source_id).await?;
    require_company_warehouse(
        &state,
        &auth.0,
        "attachment",
        shipment.shipment.warehouse_id,
    )
    .await?;
    require_object(
        &auth.0,
        "attachment",
        state.company.organization_id,
        Some(shipment.shipment.warehouse_id),
        attachment.id,
    )?;
    if let Some(signoff_id) = request.signoff_id {
        require_company_warehouse(
            &state,
            &auth.0,
            "delivery_signoff",
            shipment.shipment.warehouse_id,
        )
        .await?;
        require_object(
            &auth.0,
            "delivery_signoff",
            state.company.organization_id,
            Some(shipment.shipment.warehouse_id),
            signoff_id,
        )?;
    }
    if let Some(exception_id) = request.exception_id {
        require_company_warehouse(
            &state,
            &auth.0,
            "delivery_exception",
            shipment.shipment.warehouse_id,
        )
        .await?;
        require_object(
            &auth.0,
            "delivery_exception",
            state.company.organization_id,
            Some(shipment.shipment.warehouse_id),
            exception_id,
        )?;
    }
    let link = state
        .shipments
        .link_evidence(LinkEvidenceCommand {
            tenant_id: state.company.tenant_id,
            organization_id: state.company.organization_id,
            shipment_id,
            attachment_id: request.attachment_id,
            signoff_id: request.signoff_id,
            exception_id: request.exception_id,
            actor_user_id: auth.user_id,
            idempotency_key: idempotency_key(&headers)?,
        })
        .await?;
    Ok(Json(redact_sensitive(to_json(link)?, &auth.0)))
}
