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
use cablepilot_core::domain::reel::QualityStatus;
use cablepilot_core::domain::reservation::StockReservation;
use cablepilot_core::repository::ReelEvent;
use cablepilot_core::services::inventory::{
    CutReelCommand, FreezeReelCommand, IssueWholeReelCommand, ReceiveReelCommand,
    ReleaseLegacyReservationCommand, TransferReelCommand, UnfreezeReelCommand,
};
use cablepilot_core::AppError;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// GET /api/v1/reels
pub async fn list(
    State(s): State<AppState>,
    auth: Auth,
) -> Result<Json<Vec<serde_json::Value>>, ApiError> {
    auth.require(permission::INVENTORY_VIEW)?;
    let warehouses = s.setup.warehouses(s.company.tenant_id).await?;
    let reels = s
        .inventory
        .list_reels(s.company.tenant_id)
        .await?
        .into_iter()
        .filter(|reel| {
            warehouses
                .iter()
                .find(|warehouse| warehouse.id == reel.warehouse_id)
                .is_some_and(|warehouse| {
                    warehouse.tenant_id == s.company.tenant_id
                        && warehouse.organization_id == s.company.organization_id
                        && auth.allows_object(
                            "reel",
                            warehouse.organization_id,
                            Some(reel.warehouse_id),
                            None,
                            &[],
                            reel.id,
                        )
                })
        })
        .map(|reel| reel_json(reel, &auth.0))
        .collect::<Result<Vec<_>, ApiError>>()?;
    Ok(Json(reels))
}

fn reel_json<T: Serialize>(value: T, auth: &AuthContext) -> Result<serde_json::Value, ApiError> {
    let mut value = redact_inventory_cost(to_json(value)?, auth);
    if !auth.allows_field("inventory.cost") {
        redact_reconcile_cost(&mut value);
    }
    Ok(value)
}

fn redact_reconcile_cost(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(object) => {
            object.remove("recorded_remaining_cost");
            object.remove("rebuilt_from_ledger_cost");
            for child in object.values_mut() {
                redact_reconcile_cost(child);
            }
        }
        serde_json::Value::Array(items) => {
            for child in items {
                redact_reconcile_cost(child);
            }
        }
        _ => {}
    }
}

#[derive(Deserialize)]
pub struct ReceiveRequest {
    warehouse_id: Uuid,
    #[serde(default)]
    location_id: Option<cablepilot_core::domain::location::WarehouseLocationId>,
    sku_id: Uuid,
    reel_code: String,
    lot_code: Option<String>,
    length_m: Decimal,
    cost_value: Decimal,
    quality_status: QualityStatus,
    receipt_id: Uuid,
}

/// POST /api/v1/reels/receive —— 采购入库一整盘。
pub async fn receive(
    State(s): State<AppState>,
    auth: Auth,
    headers: HeaderMap,
    Json(req): Json<ReceiveRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::INVENTORY_RECEIVE)?;
    require_company_warehouse(&s, &auth.0, "reel", req.warehouse_id).await?;
    let sku = s.setup.get_sku(s.company.tenant_id, req.sku_id).await?;
    require_object(&auth.0, "sku", s.company.organization_id, None, sku.id)?;
    let cmd = ReceiveReelCommand {
        tenant_id: s.company.tenant_id,
        organization_id: s.company.organization_id,
        warehouse_id: req.warehouse_id,
        location_id: req.location_id,
        sku_id: req.sku_id,
        reel_code: req.reel_code,
        lot_code: req.lot_code,
        length_m: req.length_m,
        cost_value: req.cost_value,
        quality_status: req.quality_status,
        receipt_id: req.receipt_id,
        line_no: 1,
        idempotency_key: idempotency_key(&headers)?,
        actor_user_id: Some(auth.user_id),
    };
    Ok(Json(reel_json(
        s.inventory.receive_reel(cmd).await?,
        &auth.0,
    )?))
}

#[derive(Deserialize)]
pub struct CutRequest {
    planned_length_m: Decimal,
    actual_length_m: Decimal,
    loss_length_m: Decimal,
    tolerance_m: Decimal,
    issue_id: Uuid,
}

/// POST /api/v1/reels/{id}/cut —— 零切出库。
pub async fn cut(
    State(s): State<AppState>,
    auth: Auth,
    Path(reel_id): Path<Uuid>,
    headers: HeaderMap,
    Json(req): Json<CutRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::INVENTORY_ISSUE)?;
    require_reel_scope(&s, &auth.0, reel_id).await?;
    let cmd = CutReelCommand {
        tenant_id: s.company.tenant_id,
        organization_id: s.company.organization_id,
        reel_id,
        planned_length_m: req.planned_length_m,
        actual_length_m: req.actual_length_m,
        loss_length_m: req.loss_length_m,
        tolerance_m: req.tolerance_m,
        issue_id: req.issue_id,
        idempotency_key: idempotency_key(&headers)?,
        actor_user_id: None,
    };
    Ok(Json(reel_json(s.inventory.cut_reel(cmd).await?, &auth.0)?))
}

#[derive(Deserialize)]
pub struct IssueWholeRequest {
    issue_id: Uuid,
}

/// POST /api/v1/reels/{id}/issue-whole —— 整盘出库。
pub async fn issue_whole(
    State(s): State<AppState>,
    auth: Auth,
    Path(reel_id): Path<Uuid>,
    headers: HeaderMap,
    Json(req): Json<IssueWholeRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::INVENTORY_ISSUE)?;
    require_reel_scope(&s, &auth.0, reel_id).await?;
    let cmd = IssueWholeReelCommand {
        tenant_id: s.company.tenant_id,
        organization_id: s.company.organization_id,
        reel_id,
        issue_id: req.issue_id,
        idempotency_key: idempotency_key(&headers)?,
        actor_user_id: None,
    };
    Ok(Json(reel_json(
        s.inventory.issue_whole_reel(cmd).await?,
        &auth.0,
    )?))
}

#[derive(Deserialize)]
pub struct ReserveRequest {
    #[serde(rename = "length_m")]
    _length_m: Decimal,
    #[serde(rename = "order_id")]
    _order_id: Uuid,
}

/// POST /api/v1/reels/{id}/reserve —— 已停用，预留必须关联真实订单行。
pub async fn reserve(
    State(_s): State<AppState>,
    auth: Auth,
    Path(_reel_id): Path<Uuid>,
    _headers: HeaderMap,
    Json(_req): Json<ReserveRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::INVENTORY_RESERVE)?;
    Err(AppError::Validation("盘号级预留已停用，请通过销售订单行建立预留".into()).into())
}

#[derive(Deserialize)]
pub struct ReleaseReservationRequest {
    #[serde(rename = "length_m")]
    _length_m: Decimal,
    #[serde(rename = "order_id")]
    _order_id: Uuid,
}

/// POST /api/v1/reels/{id}/release-reservation —— 已停用，释放必须校验预留归属。
pub async fn release_reservation(
    State(_s): State<AppState>,
    auth: Auth,
    Path(_reel_id): Path<Uuid>,
    _headers: HeaderMap,
    Json(_req): Json<ReleaseReservationRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::INVENTORY_RESERVE)?;
    Err(AppError::Validation("盘号级释放已停用，请通过订单预留记录释放".into()).into())
}

#[derive(Deserialize)]
pub struct ReleaseLegacyReservationRequest {
    quantity: Decimal,
    reason: String,
}

/// GET /api/v1/reels/{id}/legacy-reservations —— 仅管理员查看历史无主预留。
pub async fn list_legacy_reservations(
    State(s): State<AppState>,
    auth: Auth,
    Path(reel_id): Path<Uuid>,
) -> Result<Json<Vec<StockReservation>>, ApiError> {
    auth.require(permission::ADMIN_MANAGE)?;
    require_reel_scope(&s, &auth.0, reel_id).await?;
    Ok(Json(
        s.inventory
            .list_legacy_reservations(s.company.tenant_id, reel_id)
            .await?,
    ))
}

/// POST /api/v1/reels/{id}/legacy-reservations/{reservation_id}/release
/// —— 管理员填写原因后，显式释放指定盘号上的历史无主预留。
pub async fn release_legacy_reservation(
    State(s): State<AppState>,
    auth: Auth,
    Path((reel_id, reservation_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    Json(req): Json<ReleaseLegacyReservationRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::ADMIN_MANAGE)?;
    require_reel_scope(&s, &auth.0, reel_id).await?;
    let cmd = ReleaseLegacyReservationCommand {
        tenant_id: s.company.tenant_id,
        organization_id: s.company.organization_id,
        reel_id,
        reservation_id,
        quantity: req.quantity,
        reason: req.reason,
        idempotency_key: idempotency_key(&headers)?,
        actor_user_id: auth.user_id,
    };
    Ok(Json(reel_json(
        s.inventory.release_legacy_reservation(cmd).await?,
        &auth.0,
    )?))
}

#[derive(Deserialize)]
pub struct TransferReelRequest {
    from_warehouse_id: Uuid,
    to_warehouse_id: Uuid,
    transfer_id: Uuid,
    expected_version: i64,
    reason: String,
}

/// POST /api/v1/reels/{id}/transfer —— 同组织即时移库。
pub async fn transfer(
    State(s): State<AppState>,
    auth: Auth,
    Path(reel_id): Path<Uuid>,
    headers: HeaderMap,
    Json(req): Json<TransferReelRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::INVENTORY_ADJUST)?;
    require_reel_scope(&s, &auth.0, reel_id).await?;
    require_company_warehouse(&s, &auth.0, "reel", req.from_warehouse_id).await?;
    require_company_warehouse(&s, &auth.0, "reel", req.to_warehouse_id).await?;
    let cmd = TransferReelCommand {
        tenant_id: s.company.tenant_id,
        organization_id: s.company.organization_id,
        reel_id,
        from_warehouse_id: req.from_warehouse_id,
        to_warehouse_id: req.to_warehouse_id,
        reason: req.reason,
        transfer_id: req.transfer_id,
        expected_version: req.expected_version,
        idempotency_key: idempotency_key(&headers)?,
        actor_user_id: Some(auth.user_id),
    };
    Ok(Json(reel_json(
        s.inventory.transfer_reel(cmd).await?,
        &auth.0,
    )?))
}

#[derive(Deserialize)]
pub struct FreezeReelRequest {
    operation_id: Uuid,
    expected_version: i64,
    reason: String,
}

/// POST /api/v1/reels/{id}/freeze —— 冻结不可用长度，保留订单预留。
pub async fn freeze(
    State(s): State<AppState>,
    auth: Auth,
    Path(reel_id): Path<Uuid>,
    headers: HeaderMap,
    Json(req): Json<FreezeReelRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::INVENTORY_ADJUST)?;
    require_reel_scope(&s, &auth.0, reel_id).await?;
    let cmd = FreezeReelCommand {
        tenant_id: s.company.tenant_id,
        organization_id: s.company.organization_id,
        reel_id,
        reason: req.reason,
        operation_id: req.operation_id,
        expected_version: req.expected_version,
        idempotency_key: idempotency_key(&headers)?,
        actor_user_id: Some(auth.user_id),
    };
    Ok(Json(reel_json(
        s.inventory.freeze_reel(cmd).await?,
        &auth.0,
    )?))
}

/// POST /api/v1/reels/{id}/unfreeze —— 解冻并恢复可用长度。
pub async fn unfreeze(
    State(s): State<AppState>,
    auth: Auth,
    Path(reel_id): Path<Uuid>,
    headers: HeaderMap,
    Json(req): Json<FreezeReelRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::INVENTORY_ADJUST)?;
    require_reel_scope(&s, &auth.0, reel_id).await?;
    let cmd = UnfreezeReelCommand {
        tenant_id: s.company.tenant_id,
        organization_id: s.company.organization_id,
        reel_id,
        reason: req.reason,
        operation_id: req.operation_id,
        expected_version: req.expected_version,
        idempotency_key: idempotency_key(&headers)?,
        actor_user_id: Some(auth.user_id),
    };
    Ok(Json(reel_json(
        s.inventory.unfreeze_reel(cmd).await?,
        &auth.0,
    )?))
}

/// GET /api/v1/reels/{id}/events —— 盘号追溯。
pub async fn events(
    State(s): State<AppState>,
    auth: Auth,
    Path(reel_id): Path<Uuid>,
) -> Result<Json<Vec<ReelEvent>>, ApiError> {
    auth.require(permission::INVENTORY_VIEW)?;
    require_reel_scope(&s, &auth.0, reel_id).await?;
    Ok(Json(
        s.inventory
            .reel_history(s.company.tenant_id, reel_id)
            .await?,
    ))
}

/// GET /api/v1/reels/{id}/reconcile —— 只读对账。
pub async fn reconcile(
    State(s): State<AppState>,
    auth: Auth,
    Path(reel_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::INVENTORY_VIEW)?;
    require_reel_scope(&s, &auth.0, reel_id).await?;
    Ok(Json(reel_json(
        s.inventory
            .reconcile_reel(s.company.tenant_id, s.company.organization_id, reel_id)
            .await?,
        &auth.0,
    )?))
}
