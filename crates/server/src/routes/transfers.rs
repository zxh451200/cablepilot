//! 仓库调拨单：建单、状态流转、按行收货与差异关闭。

use crate::auth::{idempotency_key, Auth};
use crate::error::ApiError;
use crate::routes::{
    redact_inventory_cost, require_company_warehouse, require_object, require_reel_scope, to_json,
};
use crate::state::AppState;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::Json;
use cablepilot_core::domain::identity::{permission, AuthContext};
use cablepilot_core::domain::ids::DocumentId;
use cablepilot_core::domain::inventory::NewTransferOrderLine;
use cablepilot_core::domain::reel::QualityStatus;
use cablepilot_core::services::inventory::{
    CloseTransferDifferenceCommand, CreateTransferOrderCommand, ReceiveTransferLineCommand,
    TransferOrderCommand, TransferOrderResult,
};
use cablepilot_core::AppError;
use rust_decimal::Decimal;
use serde::Deserialize;
use uuid::Uuid;

async fn require_transfer_scope(
    s: &AppState,
    auth: &AuthContext,
    transfer_order_id: DocumentId,
) -> Result<TransferOrderResult, ApiError> {
    let result = s
        .inventory
        .get_transfer_order(
            s.company.tenant_id,
            s.company.organization_id,
            transfer_order_id,
        )
        .await?;
    require_object(
        auth,
        "transfer_order",
        s.company.organization_id,
        Some(result.order.from_warehouse_id),
        result.order.id,
    )?;
    require_company_warehouse(s, auth, "transfer_order", result.order.to_warehouse_id).await?;
    Ok(result)
}

fn transfer_response(
    result: TransferOrderResult,
    auth: &AuthContext,
) -> Result<Json<serde_json::Value>, ApiError> {
    Ok(Json(redact_inventory_cost(to_json(result)?, auth)))
}

/// GET /api/v1/transfers
pub async fn list(
    State(s): State<AppState>,
    auth: Auth,
) -> Result<Json<Vec<serde_json::Value>>, ApiError> {
    auth.require(permission::INVENTORY_RECEIVE)?;
    let mut orders = Vec::new();
    for result in s
        .inventory
        .list_transfer_orders(s.company.tenant_id, s.company.organization_id)
        .await?
    {
        if auth.allows_object(
            "transfer_order",
            s.company.organization_id,
            Some(result.order.from_warehouse_id),
            None,
            &[],
            result.order.id,
        ) && auth.allows_warehouse(
            "transfer_order",
            s.company.organization_id,
            result.order.to_warehouse_id,
        ) {
            orders.push(redact_inventory_cost(to_json(result)?, &auth.0));
        }
    }
    Ok(Json(orders))
}

#[derive(Deserialize)]
pub struct CreateTransferRequest {
    from_warehouse_id: Uuid,
    to_warehouse_id: Uuid,
    note: Option<String>,
    lines: Vec<CreateTransferLineRequest>,
}

#[derive(Deserialize)]
pub struct CreateTransferLineRequest {
    line_no: i32,
    sku_id: Uuid,
    reel_id: Option<Uuid>,
    lot_code: Option<String>,
    quality_status: QualityStatus,
    quantity: Decimal,
    unit_cost_value: Decimal,
}

/// POST /api/v1/transfers
pub async fn create(
    State(s): State<AppState>,
    auth: Auth,
    headers: HeaderMap,
    Json(req): Json<CreateTransferRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::INVENTORY_RECEIVE)?;
    require_company_warehouse(&s, &auth.0, "transfer_order", req.from_warehouse_id).await?;
    require_company_warehouse(&s, &auth.0, "transfer_order", req.to_warehouse_id).await?;
    for line in &req.lines {
        if let Some(reel_id) = line.reel_id {
            let reel = require_reel_scope(&s, &auth.0, reel_id).await?;
            if reel.warehouse_id != req.from_warehouse_id {
                return Err(AppError::Validation("调拨盘号必须属于发出仓库".into()).into());
            }
        }
    }
    let lines = req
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
    let command = CreateTransferOrderCommand {
        tenant_id: s.company.tenant_id,
        organization_id: s.company.organization_id,
        from_warehouse_id: req.from_warehouse_id,
        to_warehouse_id: req.to_warehouse_id,
        note: req.note,
        lines,
        idempotency_key: idempotency_key(&headers)?,
        actor_user_id: Some(auth.user_id),
    };
    transfer_response(s.inventory.create_transfer_order(command).await?, &auth.0)
}

/// GET /api/v1/transfers/{id}
pub async fn get(
    State(s): State<AppState>,
    auth: Auth,
    Path(transfer_order_id): Path<DocumentId>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::INVENTORY_RECEIVE)?;
    let result = require_transfer_scope(&s, &auth.0, transfer_order_id).await?;
    transfer_response(result, &auth.0)
}

#[derive(Deserialize)]
pub struct TransferActionRequest {
    expected_version: i64,
}

fn action_command(
    tenant_id: cablepilot_core::domain::ids::TenantId,
    organization_id: cablepilot_core::domain::ids::OrganizationId,
    transfer_order_id: DocumentId,
    expected_version: i64,
    idempotency_key: String,
    actor_user_id: cablepilot_core::domain::ids::UserId,
) -> TransferOrderCommand {
    TransferOrderCommand {
        tenant_id,
        organization_id,
        transfer_order_id,
        expected_version,
        idempotency_key,
        actor_user_id: Some(actor_user_id),
    }
}

/// POST /api/v1/transfers/{id}/submit
pub async fn submit(
    State(s): State<AppState>,
    auth: Auth,
    Path(transfer_order_id): Path<DocumentId>,
    headers: HeaderMap,
    Json(req): Json<TransferActionRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::INVENTORY_RECEIVE)?;
    require_transfer_scope(&s, &auth.0, transfer_order_id).await?;
    let command = action_command(
        s.company.tenant_id,
        s.company.organization_id,
        transfer_order_id,
        req.expected_version,
        idempotency_key(&headers)?,
        auth.user_id,
    );
    transfer_response(s.inventory.submit_transfer_order(command).await?, &auth.0)
}

/// POST /api/v1/transfers/{id}/approve
pub async fn approve(
    State(s): State<AppState>,
    auth: Auth,
    Path(transfer_order_id): Path<DocumentId>,
    headers: HeaderMap,
    Json(req): Json<TransferActionRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::INVENTORY_RECEIVE)?;
    require_transfer_scope(&s, &auth.0, transfer_order_id).await?;
    let command = action_command(
        s.company.tenant_id,
        s.company.organization_id,
        transfer_order_id,
        req.expected_version,
        idempotency_key(&headers)?,
        auth.user_id,
    );
    transfer_response(s.inventory.approve_transfer_order(command).await?, &auth.0)
}

/// POST /api/v1/transfers/{id}/ship
pub async fn ship(
    State(s): State<AppState>,
    auth: Auth,
    Path(transfer_order_id): Path<DocumentId>,
    headers: HeaderMap,
    Json(req): Json<TransferActionRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::INVENTORY_RECEIVE)?;
    require_transfer_scope(&s, &auth.0, transfer_order_id).await?;
    let command = action_command(
        s.company.tenant_id,
        s.company.organization_id,
        transfer_order_id,
        req.expected_version,
        idempotency_key(&headers)?,
        auth.user_id,
    );
    transfer_response(s.inventory.ship_transfer_order(command).await?, &auth.0)
}

/// POST /api/v1/transfers/{id}/in-transit
pub async fn mark_in_transit(
    State(s): State<AppState>,
    auth: Auth,
    Path(transfer_order_id): Path<DocumentId>,
    headers: HeaderMap,
    Json(req): Json<TransferActionRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::INVENTORY_RECEIVE)?;
    require_transfer_scope(&s, &auth.0, transfer_order_id).await?;
    let command = action_command(
        s.company.tenant_id,
        s.company.organization_id,
        transfer_order_id,
        req.expected_version,
        idempotency_key(&headers)?,
        auth.user_id,
    );
    transfer_response(
        s.inventory.mark_transfer_in_transit(command).await?,
        &auth.0,
    )
}

/// POST /api/v1/transfers/{id}/cancel —— 仅草稿可取消。
pub async fn cancel(
    State(s): State<AppState>,
    auth: Auth,
    Path(transfer_order_id): Path<DocumentId>,
    headers: HeaderMap,
    Json(req): Json<TransferActionRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::INVENTORY_RECEIVE)?;
    require_transfer_scope(&s, &auth.0, transfer_order_id).await?;
    let command = action_command(
        s.company.tenant_id,
        s.company.organization_id,
        transfer_order_id,
        req.expected_version,
        idempotency_key(&headers)?,
        auth.user_id,
    );
    transfer_response(s.inventory.cancel_transfer_order(command).await?, &auth.0)
}

#[derive(Deserialize)]
pub struct ReceiveTransferLineRequest {
    received_qty: Decimal,
    expected_version: i64,
}

/// POST /api/v1/transfers/{id}/lines/{line_id}/receive
pub async fn receive_line(
    State(s): State<AppState>,
    auth: Auth,
    Path((transfer_order_id, line_id)): Path<(DocumentId, DocumentId)>,
    headers: HeaderMap,
    Json(req): Json<ReceiveTransferLineRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::INVENTORY_RECEIVE)?;
    require_transfer_scope(&s, &auth.0, transfer_order_id).await?;
    let command = ReceiveTransferLineCommand {
        tenant_id: s.company.tenant_id,
        organization_id: s.company.organization_id,
        transfer_order_id,
        line_id,
        received_qty: req.received_qty,
        expected_version: req.expected_version,
        idempotency_key: idempotency_key(&headers)?,
        actor_user_id: Some(auth.user_id),
    };
    transfer_response(s.inventory.receive_transfer_line(command).await?, &auth.0)
}

#[derive(Deserialize)]
pub struct CloseTransferRequest {
    reason: String,
    expected_version: i64,
}

/// POST /api/v1/transfers/{id}/close-with-difference
pub async fn close(
    State(s): State<AppState>,
    auth: Auth,
    Path(transfer_order_id): Path<DocumentId>,
    headers: HeaderMap,
    Json(req): Json<CloseTransferRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::INVENTORY_RECEIVE)?;
    require_transfer_scope(&s, &auth.0, transfer_order_id).await?;
    let command = CloseTransferDifferenceCommand {
        tenant_id: s.company.tenant_id,
        organization_id: s.company.organization_id,
        transfer_order_id,
        reason: req.reason,
        approved_by: auth.user_id,
        expected_version: req.expected_version,
        idempotency_key: idempotency_key(&headers)?,
        actor_user_id: Some(auth.user_id),
    };
    transfer_response(
        s.inventory
            .close_transfer_order_with_difference(command)
            .await?,
        &auth.0,
    )
}
