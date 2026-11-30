//! 货架、库位与同仓盘号移库。租户、组织和操作人由服务端注入，写请求强制幂等。

use crate::auth::{idempotency_key, Auth};
use crate::error::ApiError;
use crate::routes::{
    redact_inventory_cost, require_company_warehouse, require_object, require_reel_scope, to_json,
};
use crate::state::AppState;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::Extension;
use axum::Json;
use cablepilot_core::domain::identity::{permission, AuthContext};
use cablepilot_core::domain::ids::WarehouseId;
use cablepilot_core::domain::location::{
    ReelLocationMove, WarehouseLocation, WarehouseLocationId, WarehouseRack, WarehouseZone,
    WarehouseZoneId, WarehouseZoneType,
};
use cablepilot_core::domain::DomainError;
use cablepilot_core::repository::Database;
use cablepilot_core::services::location::{
    CreateReelLocationMoveCommand, CreateWarehouseLocationCommand, CreateWarehouseRackCommand,
    CreateWarehouseZoneCommand, PostReelLocationMoveCommand, ReelLocationMoveResult,
    SetWarehouseZoneStatusCommand, UpdateWarehouseZoneCommand,
};
use cablepilot_core::AppError;
use serde::Deserialize;
use std::sync::Arc;
use uuid::Uuid;

/// 货架、库位和移库单复用已存在的 warehouse 数据范围，避免引入核心授权目录之外的新资源。
const WAREHOUSE_RESOURCE: &str = "warehouse";
type SharedDatabase = Arc<dyn Database>;

async fn require_zone_scope(
    state: &AppState,
    auth: &AuthContext,
    database: &dyn Database,
    warehouse_id: WarehouseId,
    zone_id: WarehouseZoneId,
) -> Result<WarehouseZone, ApiError> {
    require_company_warehouse(state, auth, WAREHOUSE_RESOURCE, warehouse_id).await?;
    let zone = database
        .list_warehouse_zones(
            state.company.tenant_id,
            state.company.organization_id,
            warehouse_id,
        )
        .await?
        .into_iter()
        .find(|zone| zone.id == zone_id)
        .ok_or_else(|| AppError::NotFound(format!("区域 {zone_id}")))?;
    require_object(
        auth,
        WAREHOUSE_RESOURCE,
        state.company.organization_id,
        Some(warehouse_id),
        zone.id,
    )?;
    Ok(zone)
}

async fn require_rack_scope(
    state: &AppState,
    auth: &AuthContext,
    database: &dyn Database,
    warehouse_id: WarehouseId,
    rack_id: Uuid,
) -> Result<WarehouseRack, ApiError> {
    require_company_warehouse(state, auth, WAREHOUSE_RESOURCE, warehouse_id).await?;
    let rack = database
        .list_warehouse_racks(
            state.company.tenant_id,
            state.company.organization_id,
            warehouse_id,
        )
        .await?
        .into_iter()
        .find(|rack| rack.id == rack_id)
        .ok_or_else(|| AppError::NotFound(format!("货架 {rack_id}")))?;
    require_object(
        auth,
        WAREHOUSE_RESOURCE,
        state.company.organization_id,
        Some(warehouse_id),
        rack.id,
    )?;
    Ok(rack)
}

async fn require_location_scope(
    state: &AppState,
    auth: &AuthContext,
    database: &dyn Database,
    warehouse_id: WarehouseId,
    location_id: WarehouseLocationId,
) -> Result<WarehouseLocation, ApiError> {
    require_company_warehouse(state, auth, WAREHOUSE_RESOURCE, warehouse_id).await?;
    let location = database
        .list_warehouse_locations(
            state.company.tenant_id,
            state.company.organization_id,
            warehouse_id,
        )
        .await?
        .into_iter()
        .find(|location| location.id == location_id)
        .ok_or_else(|| AppError::NotFound(format!("库位 {location_id}")))?;
    require_object(
        auth,
        WAREHOUSE_RESOURCE,
        state.company.organization_id,
        Some(warehouse_id),
        location.id,
    )?;
    Ok(location)
}

fn require_active_location(location: &WarehouseLocation) -> Result<(), ApiError> {
    location
        .ensure_active()
        .map_err(|error| AppError::Validation(error.to_string()))?;
    Ok(())
}

async fn require_move_scope(
    state: &AppState,
    auth: &AuthContext,
    move_id: Uuid,
) -> Result<(ReelLocationMove, cablepilot_core::domain::reel::CableReel), ApiError> {
    let movement = state
        .inventory
        .get_reel_location_move(
            state.company.tenant_id,
            state.company.organization_id,
            move_id,
        )
        .await?
        .ok_or_else(|| AppError::NotFound(format!("移库单 {move_id}")))?;
    require_company_warehouse(state, auth, WAREHOUSE_RESOURCE, movement.warehouse_id).await?;
    require_object(
        auth,
        WAREHOUSE_RESOURCE,
        state.company.organization_id,
        Some(movement.warehouse_id),
        movement.id,
    )?;
    let reel = require_reel_scope(state, auth, movement.reel_id).await?;
    if reel.warehouse_id != movement.warehouse_id {
        return Err(AppError::NotFound(format!("移库单 {move_id}")).into());
    }
    Ok((movement, reel))
}

fn move_response(
    result: ReelLocationMoveResult,
    auth: &AuthContext,
) -> Result<Json<serde_json::Value>, ApiError> {
    Ok(Json(redact_inventory_cost(to_json(result)?, auth)))
}

/// 核心领域把货架、库位和移库的输入不变量封装为 BalanceInvariant；在 HTTP 边界转换为客户端错误。
fn move_error(error: AppError, posting: bool) -> ApiError {
    match error {
        AppError::Domain(DomainError::BalanceInvariant(detail)) if detail.contains("已存在") => {
            AppError::Conflict(detail).into()
        }
        AppError::Domain(DomainError::BalanceInvariant(detail)) => {
            if posting || detail.contains("版本") {
                AppError::Conflict(detail).into()
            } else {
                AppError::Validation(detail).into()
            }
        }
        other => other.into(),
    }
}

/// GET /api/v1/warehouses/{warehouse_id}/zones
pub async fn list_zones(
    State(state): State<AppState>,
    auth: Auth,
    Path(warehouse_id): Path<WarehouseId>,
) -> Result<Json<Vec<serde_json::Value>>, ApiError> {
    auth.require(permission::INVENTORY_VIEW)?;
    require_company_warehouse(&state, &auth.0, WAREHOUSE_RESOURCE, warehouse_id).await?;
    let allows = |id: Uuid| {
        auth.allows_object(
            WAREHOUSE_RESOURCE,
            state.company.organization_id,
            Some(warehouse_id),
            None,
            &[],
            id,
        )
    };
    let trees = state
        .inventory
        .list_warehouse_zone_trees(
            state.company.tenant_id,
            state.company.organization_id,
            warehouse_id,
        )
        .await?
        .into_iter()
        .filter(|tree| allows(tree.zone.id))
        .map(|mut tree| {
            tree.racks.retain(|rack| allows(rack.rack.id));
            for rack in &mut tree.racks {
                rack.locations.retain(|location| allows(location.id));
            }
            to_json(tree)
        })
        .collect::<Result<Vec<_>, ApiError>>()?;
    Ok(Json(trees))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateZoneRequest {
    code: String,
    name: String,
    zone_type: WarehouseZoneType,
}

/// POST /api/v1/warehouses/{warehouse_id}/zones
pub async fn create_zone(
    State(state): State<AppState>,
    auth: Auth,
    Path(warehouse_id): Path<WarehouseId>,
    headers: HeaderMap,
    Json(request): Json<CreateZoneRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::INVENTORY_ADJUST)?;
    require_company_warehouse(&state, &auth.0, WAREHOUSE_RESOURCE, warehouse_id).await?;
    let zone = state
        .inventory
        .create_warehouse_zone(CreateWarehouseZoneCommand {
            tenant_id: state.company.tenant_id,
            organization_id: state.company.organization_id,
            warehouse_id,
            code: request.code,
            name: request.name,
            zone_type: request.zone_type,
            idempotency_key: idempotency_key(&headers)?,
            actor_user_id: Some(auth.user_id),
        })
        .await
        .map_err(|error| move_error(error, false))?;
    Ok(Json(to_json(zone)?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateZoneRequest {
    name: String,
    zone_type: WarehouseZoneType,
    expected_version: i64,
}

/// PATCH /api/v1/warehouses/{warehouse_id}/zones/{zone_id}
pub async fn update_zone(
    State(state): State<AppState>,
    auth: Auth,
    Extension(database): Extension<SharedDatabase>,
    Path((warehouse_id, zone_id)): Path<(WarehouseId, WarehouseZoneId)>,
    headers: HeaderMap,
    Json(request): Json<UpdateZoneRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::INVENTORY_ADJUST)?;
    require_zone_scope(&state, &auth.0, database.as_ref(), warehouse_id, zone_id).await?;
    let zone = state
        .inventory
        .update_warehouse_zone(UpdateWarehouseZoneCommand {
            tenant_id: state.company.tenant_id,
            organization_id: state.company.organization_id,
            warehouse_id,
            zone_id,
            name: request.name,
            zone_type: request.zone_type,
            expected_version: request.expected_version,
            idempotency_key: idempotency_key(&headers)?,
            actor_user_id: Some(auth.user_id),
        })
        .await
        .map_err(|error| move_error(error, false))?;
    Ok(Json(to_json(zone)?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ZoneStatusRequest {
    is_active: bool,
    expected_version: i64,
}

/// POST /api/v1/warehouses/{warehouse_id}/zones/{zone_id}/status
pub async fn set_zone_status(
    State(state): State<AppState>,
    auth: Auth,
    Extension(database): Extension<SharedDatabase>,
    Path((warehouse_id, zone_id)): Path<(WarehouseId, WarehouseZoneId)>,
    headers: HeaderMap,
    Json(request): Json<ZoneStatusRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::INVENTORY_ADJUST)?;
    require_zone_scope(&state, &auth.0, database.as_ref(), warehouse_id, zone_id).await?;
    let zone = state
        .inventory
        .set_warehouse_zone_status(SetWarehouseZoneStatusCommand {
            tenant_id: state.company.tenant_id,
            organization_id: state.company.organization_id,
            warehouse_id,
            zone_id,
            is_active: request.is_active,
            expected_version: request.expected_version,
            idempotency_key: idempotency_key(&headers)?,
            actor_user_id: Some(auth.user_id),
        })
        .await
        .map_err(|error| move_error(error, false))?;
    Ok(Json(to_json(zone)?))
}

/// GET /api/v1/warehouses/{warehouse_id}/racks
pub async fn list_racks(
    State(state): State<AppState>,
    auth: Auth,
    Extension(database): Extension<SharedDatabase>,
    Path(warehouse_id): Path<WarehouseId>,
) -> Result<Json<Vec<serde_json::Value>>, ApiError> {
    auth.require(permission::INVENTORY_VIEW)?;
    require_company_warehouse(&state, &auth.0, WAREHOUSE_RESOURCE, warehouse_id).await?;
    let racks = database
        .list_warehouse_racks(
            state.company.tenant_id,
            state.company.organization_id,
            warehouse_id,
        )
        .await?
        .into_iter()
        .filter(|rack| {
            auth.allows_object(
                WAREHOUSE_RESOURCE,
                state.company.organization_id,
                Some(warehouse_id),
                None,
                &[],
                rack.id,
            )
        })
        .map(to_json)
        .collect::<Result<Vec<_>, ApiError>>()?;
    Ok(Json(racks))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateRackRequest {
    zone_id: WarehouseZoneId,
    code: String,
    name: String,
}

/// POST /api/v1/warehouses/{warehouse_id}/racks
pub async fn create_rack(
    State(state): State<AppState>,
    auth: Auth,
    Extension(database): Extension<SharedDatabase>,
    Path(warehouse_id): Path<WarehouseId>,
    headers: HeaderMap,
    Json(request): Json<CreateRackRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::INVENTORY_ADJUST)?;
    require_company_warehouse(&state, &auth.0, WAREHOUSE_RESOURCE, warehouse_id).await?;
    require_zone_scope(
        &state,
        &auth.0,
        database.as_ref(),
        warehouse_id,
        request.zone_id,
    )
    .await?;
    let rack = state
        .inventory
        .create_warehouse_rack(CreateWarehouseRackCommand {
            tenant_id: state.company.tenant_id,
            organization_id: state.company.organization_id,
            warehouse_id,
            zone_id: request.zone_id,
            code: request.code,
            name: request.name,
            idempotency_key: idempotency_key(&headers)?,
            actor_user_id: Some(auth.user_id),
        })
        .await
        .map_err(|error| move_error(error, false))?;
    Ok(Json(to_json(rack)?))
}

/// GET /api/v1/warehouses/{warehouse_id}/locations
pub async fn list_locations(
    State(state): State<AppState>,
    auth: Auth,
    Extension(database): Extension<SharedDatabase>,
    Path(warehouse_id): Path<WarehouseId>,
) -> Result<Json<Vec<serde_json::Value>>, ApiError> {
    auth.require(permission::INVENTORY_VIEW)?;
    require_company_warehouse(&state, &auth.0, WAREHOUSE_RESOURCE, warehouse_id).await?;
    let locations = database
        .list_warehouse_locations(
            state.company.tenant_id,
            state.company.organization_id,
            warehouse_id,
        )
        .await?
        .into_iter()
        .filter(|location| {
            auth.allows_object(
                WAREHOUSE_RESOURCE,
                state.company.organization_id,
                Some(warehouse_id),
                None,
                &[],
                location.id,
            )
        })
        .map(to_json)
        .collect::<Result<Vec<_>, ApiError>>()?;
    Ok(Json(locations))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateLocationRequest {
    rack_id: Uuid,
    #[serde(default)]
    parent_id: Option<WarehouseLocationId>,
    code: String,
    name: String,
    #[serde(default = "default_location_type")]
    location_type: String,
    #[serde(default = "default_picking_sequence")]
    picking_sequence: i32,
    #[serde(default = "default_active")]
    is_active: bool,
}

fn default_location_type() -> String {
    "storage".into()
}

fn default_picking_sequence() -> i32 {
    100
}

fn default_active() -> bool {
    true
}

/// POST /api/v1/warehouses/{warehouse_id}/locations
pub async fn create_location(
    State(state): State<AppState>,
    auth: Auth,
    Extension(database): Extension<SharedDatabase>,
    Path(warehouse_id): Path<WarehouseId>,
    headers: HeaderMap,
    Json(request): Json<CreateLocationRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::INVENTORY_ADJUST)?;
    require_company_warehouse(&state, &auth.0, WAREHOUSE_RESOURCE, warehouse_id).await?;
    require_rack_scope(
        &state,
        &auth.0,
        database.as_ref(),
        warehouse_id,
        request.rack_id,
    )
    .await?;
    if let Some(parent_id) = request.parent_id {
        require_location_scope(&state, &auth.0, database.as_ref(), warehouse_id, parent_id).await?;
    }
    let location = state
        .inventory
        .create_warehouse_location(CreateWarehouseLocationCommand {
            tenant_id: state.company.tenant_id,
            organization_id: state.company.organization_id,
            warehouse_id,
            rack_id: request.rack_id,
            parent_id: request.parent_id,
            code: request.code,
            name: request.name,
            location_type: request.location_type,
            picking_sequence: request.picking_sequence,
            is_active: request.is_active,
            idempotency_key: idempotency_key(&headers)?,
            actor_user_id: Some(auth.user_id),
        })
        .await
        .map_err(|error| move_error(error, false))?;
    Ok(Json(to_json(location)?))
}

/// GET /api/v1/reel-location-moves
pub async fn list_moves(
    State(state): State<AppState>,
    auth: Auth,
) -> Result<Json<Vec<serde_json::Value>>, ApiError> {
    auth.require(permission::INVENTORY_VIEW)?;
    let reels = state.inventory.list_reels(state.company.tenant_id).await?;
    let mut moves = Vec::new();
    for movement in state
        .inventory
        .list_reel_location_moves(state.company.tenant_id, state.company.organization_id)
        .await?
    {
        if !auth.allows_warehouse(
            WAREHOUSE_RESOURCE,
            state.company.organization_id,
            movement.warehouse_id,
        ) || !auth.allows_object(
            WAREHOUSE_RESOURCE,
            state.company.organization_id,
            Some(movement.warehouse_id),
            None,
            &[],
            movement.id,
        ) {
            continue;
        }
        let visible_reel = reels.iter().any(|reel| {
            reel.id == movement.reel_id
                && reel.warehouse_id == movement.warehouse_id
                && auth.allows_object(
                    "reel",
                    state.company.organization_id,
                    Some(reel.warehouse_id),
                    None,
                    &[],
                    reel.id,
                )
        });
        if visible_reel {
            moves.push(to_json(movement)?);
        }
    }
    Ok(Json(moves))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateMoveRequest {
    warehouse_id: WarehouseId,
    document_no: String,
    reel_id: Uuid,
    from_location_id: WarehouseLocationId,
    to_location_id: WarehouseLocationId,
    reason: String,
}

/// POST /api/v1/reel-location-moves
pub async fn create_move(
    State(state): State<AppState>,
    auth: Auth,
    Extension(database): Extension<SharedDatabase>,
    headers: HeaderMap,
    Json(request): Json<CreateMoveRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::INVENTORY_ADJUST)?;
    require_company_warehouse(&state, &auth.0, WAREHOUSE_RESOURCE, request.warehouse_id).await?;
    if request.from_location_id == request.to_location_id {
        return Err(AppError::Validation("移库来源库位与目的库位不能相同".into()).into());
    }
    let from = require_location_scope(
        &state,
        &auth.0,
        database.as_ref(),
        request.warehouse_id,
        request.from_location_id,
    )
    .await?;
    require_active_location(&from)?;
    let to = require_location_scope(
        &state,
        &auth.0,
        database.as_ref(),
        request.warehouse_id,
        request.to_location_id,
    )
    .await?;
    require_active_location(&to)?;
    require_reel_scope(&state, &auth.0, request.reel_id).await?;
    let movement = state
        .inventory
        .create_reel_location_move(CreateReelLocationMoveCommand {
            tenant_id: state.company.tenant_id,
            organization_id: state.company.organization_id,
            warehouse_id: request.warehouse_id,
            document_no: request.document_no,
            reel_id: request.reel_id,
            from_location_id: request.from_location_id,
            to_location_id: request.to_location_id,
            reason: request.reason,
            created_by: auth.user_id,
            idempotency_key: idempotency_key(&headers)?,
        })
        .await
        .map_err(|error| move_error(error, false))?;
    Ok(Json(to_json(movement)?))
}

/// GET /api/v1/reel-location-moves/{id}
pub async fn get_move(
    State(state): State<AppState>,
    auth: Auth,
    Path(move_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::INVENTORY_VIEW)?;
    let (movement, _) = require_move_scope(&state, &auth.0, move_id).await?;
    Ok(Json(to_json(movement)?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PostMoveRequest {
    expected_document_version: i64,
    expected_reel_version: i64,
}

/// POST /api/v1/reel-location-moves/{id}/post
pub async fn post_move(
    State(state): State<AppState>,
    auth: Auth,
    Path(move_id): Path<Uuid>,
    headers: HeaderMap,
    Json(request): Json<PostMoveRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::INVENTORY_ADJUST)?;
    let (movement, _) = require_move_scope(&state, &auth.0, move_id).await?;
    let result = state
        .inventory
        .post_reel_location_move(PostReelLocationMoveCommand {
            tenant_id: state.company.tenant_id,
            organization_id: state.company.organization_id,
            warehouse_id: movement.warehouse_id,
            move_id,
            expected_document_version: request.expected_document_version,
            expected_reel_version: request.expected_reel_version,
            posted_by: auth.user_id,
            idempotency_key: idempotency_key(&headers)?,
        })
        .await
        .map_err(|error| move_error(error, true))?;
    move_response(result, &auth.0)
}
