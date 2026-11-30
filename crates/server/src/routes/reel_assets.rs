//! 盘具资产、借还与押金。租户、组织和操作人只从认证上下文注入。

use crate::auth::{idempotency_key, Auth};
use crate::error::ApiError;
use crate::routes::{require_organization, to_json};
use crate::state::AppState;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::Extension;
use axum::Json;
use cablepilot_core::domain::identity::{permission, AuthContext};
use cablepilot_core::domain::ids::{DocumentId, PartnerId};
use cablepilot_core::domain::partner::PartnerStatus;
use cablepilot_core::domain::reel_asset::ReelAssetAction;
use cablepilot_core::services::reel_asset::{
    CreateReelAssetCommand, ReelAssetService, ReelAssetTransitionCommand,
    UpdateCompanySettingsCommand,
};
use cablepilot_core::AppError;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::Value;

const RESOURCE: &str = "reel_asset";

fn response(value: impl serde::Serialize, auth: &AuthContext) -> Result<Json<Value>, ApiError> {
    let mut value = to_json(value)?;
    if !auth.allows_field("finance.amount") {
        redact(
            &mut value,
            &[
                "deposit_amount",
                "balance",
                "received_total",
                "refunded_total",
                "forfeited_total",
                "amount",
            ],
        );
    }
    Ok(Json(value))
}

fn redact(value: &mut Value, fields: &[&str]) {
    match value {
        Value::Object(object) => {
            for field in fields {
                object.remove(*field);
            }
            for child in object.values_mut() {
                redact(child, fields);
            }
        }
        Value::Array(items) => {
            for child in items {
                redact(child, fields);
            }
        }
        _ => {}
    }
}

#[derive(Serialize)]
pub struct ReelAssetPartnerOption {
    pub id: PartnerId,
    pub partner_code: String,
    pub display_name: String,
    pub status: PartnerStatus,
}

pub async fn list_partner_options(
    State(state): State<AppState>,
    auth: Auth,
) -> Result<Json<Vec<ReelAssetPartnerOption>>, ApiError> {
    auth.require(permission::INVENTORY_VIEW)?;
    let partners = state
        .partners
        .list_partners(state.company.tenant_id, None)
        .await?
        .into_iter()
        .filter(|partner| {
            auth.0.allows_object(
                "partner",
                state.company.organization_id,
                None,
                None,
                &[],
                partner.id,
            )
        })
        .map(|partner| ReelAssetPartnerOption {
            id: partner.id,
            partner_code: partner.partner_code,
            display_name: partner.display_name,
            status: partner.status,
        })
        .collect();
    Ok(Json(partners))
}

async fn require_partner_scope(
    state: &AppState,
    auth: &AuthContext,
    partner_id: PartnerId,
) -> Result<(), ApiError> {
    let partner = state
        .partners
        .get_partner(state.company.tenant_id, partner_id)
        .await?;
    if !auth.allows_write_object(
        "partner",
        state.company.organization_id,
        None,
        None,
        partner.id,
    ) {
        return Err(AppError::Forbidden(format!("当前授权范围不含往来单位 {}", partner.id)).into());
    }
    Ok(())
}

pub async fn get_settings(
    State(state): State<AppState>,
    auth: Auth,
    Extension(service): Extension<ReelAssetService>,
) -> Result<Json<Value>, ApiError> {
    auth.require(permission::INVENTORY_VIEW)?;
    response(service.settings(state.company.tenant_id).await?, &auth.0)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingsRequest {
    pub reel_asset_lending: bool,
    pub expected_version: i64,
}

pub async fn update_settings(
    State(state): State<AppState>,
    auth: Auth,
    Extension(service): Extension<ReelAssetService>,
    headers: HeaderMap,
    Json(request): Json<SettingsRequest>,
) -> Result<Json<Value>, ApiError> {
    auth.require(permission::ADMIN_MANAGE)?;
    let settings = service
        .update_settings(UpdateCompanySettingsCommand {
            tenant_id: state.company.tenant_id,
            actor_user_id: auth.user_id,
            reel_asset_lending: request.reel_asset_lending,
            expected_version: request.expected_version,
            idempotency_key: idempotency_key(&headers)?,
        })
        .await?;
    response(settings, &auth.0)
}

pub async fn list(
    State(state): State<AppState>,
    auth: Auth,
    Extension(service): Extension<ReelAssetService>,
) -> Result<Json<Vec<Value>>, ApiError> {
    auth.require(permission::INVENTORY_VIEW)?;
    require_organization(&auth.0, RESOURCE, state.company.organization_id)?;
    let mut values = Vec::new();
    for state_value in service
        .list(state.company.tenant_id, state.company.organization_id)
        .await?
    {
        if !auth.0.allows_object(
            RESOURCE,
            state.company.organization_id,
            None,
            None,
            &[],
            state_value.asset.id,
        ) {
            continue;
        }
        values.push(response(state_value, &auth.0)?.0);
    }
    Ok(Json(values))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateRequest {
    pub asset_code: String,
    pub specification: Option<String>,
    pub owner_partner_id: Option<PartnerId>,
    pub deposit_amount: Decimal,
}

pub async fn create(
    State(state): State<AppState>,
    auth: Auth,
    Extension(service): Extension<ReelAssetService>,
    headers: HeaderMap,
    Json(request): Json<CreateRequest>,
) -> Result<Json<Value>, ApiError> {
    auth.require(permission::INVENTORY_ADJUST)?;
    require_organization(&auth.0, RESOURCE, state.company.organization_id)?;
    if !auth.0.allows_write_object(
        RESOURCE,
        state.company.organization_id,
        None,
        None,
        uuid::Uuid::new_v4(),
    ) {
        return Err(AppError::Forbidden("当前授权范围不允许创建盘具资产".into()).into());
    }
    if !auth.0.allows_field("finance.amount") {
        return Err(AppError::Forbidden("当前授权范围不含押金金额字段".into()).into());
    }
    if let Some(partner_id) = request.owner_partner_id {
        require_partner_scope(&state, &auth.0, partner_id).await?;
    }
    let state_value = service
        .create(CreateReelAssetCommand {
            tenant_id: state.company.tenant_id,
            organization_id: state.company.organization_id,
            actor_user_id: auth.user_id,
            asset_code: request.asset_code,
            specification: request.specification,
            owner_partner_id: request.owner_partner_id,
            deposit_amount: request.deposit_amount,
            idempotency_key: idempotency_key(&headers)?,
        })
        .await?;
    response(state_value, &auth.0)
}

pub async fn get(
    State(state): State<AppState>,
    auth: Auth,
    Extension(service): Extension<ReelAssetService>,
    Path(asset_id): Path<DocumentId>,
) -> Result<Json<Value>, ApiError> {
    auth.require(permission::INVENTORY_VIEW)?;
    require_organization(&auth.0, RESOURCE, state.company.organization_id)?;
    if !auth.0.allows_object(
        RESOURCE,
        state.company.organization_id,
        None,
        None,
        &[],
        asset_id,
    ) {
        return Err(AppError::NotFound(format!("盘具资产 {asset_id}")).into());
    }
    let state_value = service
        .get(
            state.company.tenant_id,
            state.company.organization_id,
            asset_id,
        )
        .await?;
    response(state_value, &auth.0)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TransitionRequest {
    pub action: ReelAssetAction,
    pub partner_id: Option<PartnerId>,
    pub reason: Option<String>,
    pub expected_version: i64,
}

pub async fn transition(
    State(state): State<AppState>,
    auth: Auth,
    Extension(service): Extension<ReelAssetService>,
    Path(asset_id): Path<DocumentId>,
    headers: HeaderMap,
    Json(request): Json<TransitionRequest>,
) -> Result<Json<Value>, ApiError> {
    auth.require(permission::INVENTORY_ADJUST)?;
    if !auth.0.allows_field("finance.amount") {
        return Err(AppError::Forbidden("当前授权范围不含押金金额字段".into()).into());
    }
    if !auth.0.allows_write_object(
        RESOURCE,
        state.company.organization_id,
        None,
        None,
        asset_id,
    ) {
        return Err(AppError::Forbidden(format!("当前授权范围不含盘具资产 {asset_id}")).into());
    }
    if let Some(partner_id) = request.partner_id {
        require_partner_scope(&state, &auth.0, partner_id).await?;
    }
    let state_value = service
        .transition(ReelAssetTransitionCommand {
            tenant_id: state.company.tenant_id,
            organization_id: state.company.organization_id,
            actor_user_id: auth.user_id,
            asset_id,
            action: request.action,
            partner_id: request.partner_id,
            reason: request.reason,
            expected_version: request.expected_version,
            idempotency_key: idempotency_key(&headers)?,
        })
        .await?;
    response(state_value, &auth.0)
}
