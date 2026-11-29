use crate::auth::{idempotency_key, Auth};
use crate::error::ApiError;
use crate::routes::require_object;
use crate::state::AppState;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::Json;
use cablepilot_core::domain::identity::permission;
use cablepilot_core::domain::ids::SkuId;
use cablepilot_core::domain::master::{
    Company, Sku, SkuStatus, UpdateSkuCommand, UpdateSkuStockCommand, Warehouse,
};
use serde::Deserialize;

/// GET /api/v1/company
pub async fn get_company(State(s): State<AppState>) -> Json<Company> {
    Json(s.company)
}

/// GET /api/v1/warehouses —— 客户端配对后取默认仓库。
pub async fn list_warehouses(
    State(s): State<AppState>,
    auth: Auth,
) -> Result<Json<Vec<Warehouse>>, ApiError> {
    if !auth.can(permission::INVENTORY_VIEW) && !auth.can(permission::INVENTORY_RECEIVE) {
        return Err(cablepilot_core::AppError::Forbidden("缺少库存查看或入库权限".into()).into());
    }
    let warehouses = s
        .setup
        .warehouses(s.company.tenant_id)
        .await?
        .into_iter()
        .filter(|warehouse| {
            warehouse.tenant_id == s.company.tenant_id
                && warehouse.organization_id == s.company.organization_id
                && auth.allows_object(
                    "warehouse",
                    warehouse.organization_id,
                    Some(warehouse.id),
                    None,
                    &[],
                    warehouse.id,
                )
        })
        .collect();
    Ok(Json(warehouses))
}

/// GET /api/v1/skus
pub async fn list(State(s): State<AppState>, auth: Auth) -> Result<Json<Vec<Sku>>, ApiError> {
    auth.require(permission::INVENTORY_VIEW)?;
    let skus = s
        .setup
        .skus(s.company.tenant_id)
        .await?
        .into_iter()
        .filter(|sku| auth.allows_object("sku", s.company.organization_id, None, None, &[], sku.id))
        .collect();
    Ok(Json(skus))
}

#[derive(Deserialize)]
pub struct CreateSkuRequest {
    code: String,
    name: String,
    reel_tracked: bool,
}

/// POST /api/v1/skus
pub async fn create(
    State(s): State<AppState>,
    auth: Auth,
    Json(req): Json<CreateSkuRequest>,
) -> Result<Json<Sku>, ApiError> {
    auth.require(permission::SKU_MANAGE)?;
    if !auth.0.allows_organization("sku", s.company.organization_id) {
        return Err(
            cablepilot_core::AppError::Forbidden("当前授权范围不允许维护商品".into()).into(),
        );
    }
    Ok(Json(
        s.setup
            .create_sku(s.company.tenant_id, &req.code, &req.name, req.reel_tracked)
            .await?,
    ))
}

/// GET /api/v1/skus/{id} —— 停用商品仍可读取。
pub async fn get(
    State(s): State<AppState>,
    auth: Auth,
    Path(sku_id): Path<SkuId>,
) -> Result<Json<Sku>, ApiError> {
    auth.require(permission::INVENTORY_VIEW)?;
    let sku = s.setup.get_sku(s.company.tenant_id, sku_id).await?;
    require_object(&auth.0, "sku", s.company.organization_id, None, sku.id)?;
    Ok(Json(sku))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplaceBarcodesRequest {
    barcodes: Vec<String>,
}

pub async fn list_barcodes(
    State(s): State<AppState>,
    auth: Auth,
    Path(sku_id): Path<SkuId>,
) -> Result<Json<Vec<String>>, ApiError> {
    auth.require(permission::SKU_MANAGE)?;
    let sku = s.setup.get_sku(s.company.tenant_id, sku_id).await?;
    require_object(&auth.0, "sku", s.company.organization_id, None, sku.id)?;
    Ok(Json(
        s.setup.sku_barcodes(s.company.tenant_id, sku_id).await?,
    ))
}

pub async fn replace_barcodes(
    State(s): State<AppState>,
    auth: Auth,
    Path(sku_id): Path<SkuId>,
    Json(req): Json<ReplaceBarcodesRequest>,
) -> Result<Json<Vec<String>>, ApiError> {
    auth.require(permission::SKU_MANAGE)?;
    let sku = s.setup.get_sku(s.company.tenant_id, sku_id).await?;
    require_object(&auth.0, "sku", s.company.organization_id, None, sku.id)?;
    Ok(Json(
        s.setup
            .set_sku_barcodes(s.company.tenant_id, sku_id, req.barcodes)
            .await?,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateSkuRequest {
    name: String,
    specification: Option<String>,
    expected_version: i64,
    reason: String,
}

/// PATCH /api/v1/skus/{id} —— 只改名称和规格；编码、单位与盘号管理属性保持不变。
pub async fn update(
    State(s): State<AppState>,
    auth: Auth,
    Path(sku_id): Path<SkuId>,
    headers: HeaderMap,
    Json(req): Json<UpdateSkuRequest>,
) -> Result<Json<Sku>, ApiError> {
    auth.require(permission::SKU_MANAGE)?;
    let key = idempotency_key(&headers)?;
    // UpdateSkuCommand 还携带盘号管理属性；这里沿用服务端当前值，避免 PATCH 越权修改它。
    let current = s.setup.get_sku(s.company.tenant_id, sku_id).await?;
    require_object(&auth.0, "sku", s.company.organization_id, None, current.id)?;
    let sku = s
        .setup
        .update_sku(
            UpdateSkuCommand {
                tenant_id: s.company.tenant_id,
                sku_id,
                name: req.name,
                specification: req.specification,
                reel_tracked: current.reel_tracked,
                expected_version: req.expected_version,
            },
            auth.user_id,
            &req.reason,
            &key,
        )
        .await?;
    Ok(Json(sku))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateSkuStockLevelsRequest {
    min_stock: rust_decimal::Decimal,
    safety_stock: rust_decimal::Decimal,
    expected_version: i64,
    reason: String,
}

/// PATCH /api/v1/skus/{id}/stock-levels —— 商品阈值的独立 CAS 维护入口。
///
/// 普通资料 PATCH 不接收这两个字段，仓储策略也不保存它们，避免补货阈值被意外覆盖。
pub async fn update_stock_levels(
    State(s): State<AppState>,
    auth: Auth,
    Path(sku_id): Path<SkuId>,
    headers: HeaderMap,
    Json(req): Json<UpdateSkuStockLevelsRequest>,
) -> Result<Json<Sku>, ApiError> {
    auth.require(permission::SKU_MANAGE)?;
    let current = s.setup.get_sku(s.company.tenant_id, sku_id).await?;
    require_object(&auth.0, "sku", s.company.organization_id, None, current.id)?;
    let sku = s
        .setup
        .update_sku_stock_levels(
            UpdateSkuStockCommand {
                tenant_id: s.company.tenant_id,
                sku_id,
                min_stock: req.min_stock,
                safety_stock: req.safety_stock,
                expected_version: req.expected_version,
            },
            auth.user_id,
            &req.reason,
            &idempotency_key(&headers)?,
        )
        .await?;
    Ok(Json(sku))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateSkuStatusRequest {
    status: SkuStatus,
    expected_version: i64,
    reason: String,
}

/// POST /api/v1/skus/{id}/status —— 逻辑启停；版本冲突或幂等键复用为 409。
pub async fn update_status(
    State(s): State<AppState>,
    auth: Auth,
    Path(sku_id): Path<SkuId>,
    headers: HeaderMap,
    Json(req): Json<UpdateSkuStatusRequest>,
) -> Result<Json<Sku>, ApiError> {
    auth.require(permission::SKU_MANAGE)?;
    let current = s.setup.get_sku(s.company.tenant_id, sku_id).await?;
    require_object(&auth.0, "sku", s.company.organization_id, None, current.id)?;
    Ok(Json(
        s.setup
            .set_sku_status(
                s.company.tenant_id,
                sku_id,
                req.status,
                req.expected_version,
                auth.user_id,
                &req.reason,
                &idempotency_key(&headers)?,
            )
            .await?,
    ))
}
