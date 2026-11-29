use crate::auth::{idempotency_key, Auth};
use crate::error::ApiError;
use crate::routes::attachments::decode_base64;
use crate::routes::{redact_inventory_cost, require_organization};
use crate::state::AppState;
use axum::extract::{DefaultBodyLimit, Extension, Path, Query, State};
use axum::http::HeaderMap;
use axum::Json;
use cablepilot_core::domain::identity::permission;
use cablepilot_core::domain::ids::DocumentId;
use cablepilot_core::domain::import::MAX_IMPORT_BYTES;
use cablepilot_core::services::opening_stock::{
    CreateOpeningStockCommand, OpeningStockService, OpeningStockState,
    OpeningStockTransitionCommand,
};
use cablepilot_core::AppError;
use serde::Deserialize;
use serde_json::Value;

const MAX_BASE64_BYTES: usize = MAX_IMPORT_BYTES.div_ceil(3) * 4;
const MAX_HTTP_BODY_BYTES: usize = MAX_BASE64_BYTES + 8 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateOpeningStockRequest {
    pub file_name: String,
    pub declared_mime: String,
    pub content_base64: String,
    pub reason: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpeningStockTransitionRequest {
    pub expected_version: i64,
}

#[derive(Deserialize)]
pub struct ListOpeningStockQuery {
    pub limit: Option<i64>,
}

pub async fn create(
    State(state): State<AppState>,
    Extension(service): Extension<OpeningStockService>,
    auth: Auth,
    headers: HeaderMap,
    Json(request): Json<CreateOpeningStockRequest>,
) -> Result<Json<Value>, ApiError> {
    authorize(&auth, &state, permission::SKU_MANAGE)?;
    if request.content_base64.len() > MAX_BASE64_BYTES {
        return Err(ApiError::payload_too_large("期初文件超过 10 MiB 上限"));
    }
    let result = service
        .create(CreateOpeningStockCommand {
            tenant_id: state.company.tenant_id,
            organization_id: state.company.organization_id,
            actor_user_id: auth.user_id,
            file_name: request.file_name,
            declared_mime: request.declared_mime,
            content: decode_base64(&request.content_base64)?,
            idempotency_key: idempotency_key(&headers)?,
            reason: request.reason,
        })
        .await?;
    Ok(Json(redact_inventory_cost(
        serde_json::to_value(result).map_err(|error| {
            cablepilot_core::AppError::Storage(format!("期初响应序列化失败：{error}"))
        })?,
        &auth.0,
    )))
}

pub async fn list(
    State(state): State<AppState>,
    Extension(service): Extension<OpeningStockService>,
    auth: Auth,
    Query(query): Query<ListOpeningStockQuery>,
) -> Result<Json<Value>, ApiError> {
    authorize(&auth, &state, permission::SKU_MANAGE)?;
    let batches = service
        .list(
            state.company.tenant_id,
            state.company.organization_id,
            query.limit.unwrap_or(50).clamp(1, 200),
        )
        .await?;
    Ok(Json(redact_inventory_cost(
        serde_json::to_value(batches).map_err(|error| {
            cablepilot_core::AppError::Storage(format!("响应序列化失败：{error}"))
        })?,
        &auth.0,
    )))
}

pub async fn get(
    State(state): State<AppState>,
    Extension(service): Extension<OpeningStockService>,
    auth: Auth,
    Path(batch_id): Path<DocumentId>,
) -> Result<Json<Value>, ApiError> {
    authorize(&auth, &state, permission::SKU_MANAGE)?;
    let state = service
        .get(
            state.company.tenant_id,
            state.company.organization_id,
            batch_id,
        )
        .await?;
    Ok(Json(redact_inventory_cost(
        serde_json::to_value(state).map_err(|error| {
            cablepilot_core::AppError::Storage(format!("响应序列化失败：{error}"))
        })?,
        &auth.0,
    )))
}

pub async fn approve(
    State(state): State<AppState>,
    Extension(service): Extension<OpeningStockService>,
    auth: Auth,
    Path(batch_id): Path<DocumentId>,
    Json(request): Json<OpeningStockTransitionRequest>,
) -> Result<Json<Value>, ApiError> {
    authorize(&auth, &state, permission::INVENTORY_ADJUST)?;
    let state = service
        .approve(transition(
            &state,
            &auth,
            batch_id,
            request.expected_version,
        ))
        .await?;
    Ok(Json(redact_state(state, &auth)?))
}

pub async fn post(
    State(state): State<AppState>,
    Extension(service): Extension<OpeningStockService>,
    auth: Auth,
    Path(batch_id): Path<DocumentId>,
    Json(request): Json<OpeningStockTransitionRequest>,
) -> Result<Json<Value>, ApiError> {
    authorize(&auth, &state, permission::INVENTORY_ADJUST)?;
    let report = service
        .post(transition(
            &state,
            &auth,
            batch_id,
            request.expected_version,
        ))
        .await?;
    Ok(Json(redact_inventory_cost(
        serde_json::to_value(report).map_err(|error| {
            cablepilot_core::AppError::Storage(format!("响应序列化失败：{error}"))
        })?,
        &auth.0,
    )))
}

pub async fn cancel(
    State(state): State<AppState>,
    Extension(service): Extension<OpeningStockService>,
    auth: Auth,
    Path(batch_id): Path<DocumentId>,
    Json(request): Json<OpeningStockTransitionRequest>,
) -> Result<Json<Value>, ApiError> {
    authorize(&auth, &state, permission::SKU_MANAGE)?;
    let state = service
        .cancel(transition(
            &state,
            &auth,
            batch_id,
            request.expected_version,
        ))
        .await?;
    Ok(Json(redact_state(state, &auth)?))
}

fn authorize(auth: &Auth, state: &AppState, required: &str) -> Result<(), ApiError> {
    auth.0.require(required)?;
    require_organization(&auth.0, "adjustment", state.company.organization_id)?;
    if auth.0.allows_field("inventory.cost") {
        Ok(())
    } else {
        Err(AppError::Forbidden("期初库存包含成本数据，需要 inventory.cost 字段权限".into()).into())
    }
}

fn transition(
    state: &AppState,
    auth: &Auth,
    batch_id: DocumentId,
    expected_version: i64,
) -> OpeningStockTransitionCommand {
    OpeningStockTransitionCommand {
        tenant_id: state.company.tenant_id,
        organization_id: state.company.organization_id,
        actor_user_id: auth.user_id,
        batch_id,
        expected_version,
    }
}

fn redact_state(state: OpeningStockState, auth: &crate::auth::Auth) -> Result<Value, ApiError> {
    let value = serde_json::to_value(state)
        .map_err(|error| cablepilot_core::AppError::Storage(format!("响应序列化失败：{error}")))?;
    Ok(redact_inventory_cost(value, &auth.0))
}

pub(crate) fn body_limit() -> DefaultBodyLimit {
    DefaultBodyLimit::max(MAX_HTTP_BODY_BYTES)
}
