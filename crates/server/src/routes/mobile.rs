use crate::auth::Auth;
use crate::error::ApiError;
use crate::routes::require_object;
use crate::state::AppState;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use cablepilot_core::domain::identity::permission;
use cablepilot_core::domain::identity::{IssuedMobileSession, SessionInfo};
use cablepilot_core::services::setup::ScanProduct;
use serde::Deserialize;
use uuid::Uuid;

#[derive(serde::Serialize)]
struct PairingResponse {
    code: String,
    mobile_path: String,
    expires_at: time::OffsetDateTime,
}

#[derive(Deserialize)]
pub struct RedeemRequest {
    code: String,
    device_name: String,
}

#[derive(Deserialize)]
pub struct ResolveRequest {
    barcode: String,
}

pub async fn create_pairing(
    State(state): State<AppState>,
    auth: Auth,
) -> Result<Response, ApiError> {
    auth.require(permission::INVENTORY_RECEIVE)?;
    let pairing = state
        .identity
        .create_mobile_pairing(state.company.tenant_id, auth.user_id)
        .await?;
    let mut response = Json(PairingResponse {
        mobile_path: format!("/mobile?pair={}", pairing.code),
        code: pairing.code,
        expires_at: pairing.expires_at,
    })
    .into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

pub async fn redeem_pairing(
    State(state): State<AppState>,
    Json(request): Json<RedeemRequest>,
) -> Result<Response, ApiError> {
    let session: IssuedMobileSession = state
        .identity
        .redeem_mobile_pairing(&request.code, &request.device_name)
        .await?;
    let mut response = Json(session).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

pub async fn list_devices(
    State(state): State<AppState>,
    auth: Auth,
) -> Result<Json<Vec<SessionInfo>>, ApiError> {
    Ok(Json(
        state
            .identity
            .list_mobile_sessions(state.company.tenant_id, auth.user_id)
            .await?,
    ))
}

pub async fn revoke_device(
    State(state): State<AppState>,
    auth: Auth,
    Path(session_id): Path<Uuid>,
) -> Result<Json<SessionInfo>, ApiError> {
    Ok(Json(
        state
            .identity
            .revoke_mobile_session(state.company.tenant_id, auth.user_id, session_id)
            .await?,
    ))
}

pub async fn resolve_product(
    State(state): State<AppState>,
    auth: Auth,
    Query(request): Query<ResolveRequest>,
) -> Result<Json<Option<ScanProduct>>, ApiError> {
    auth.require(permission::INVENTORY_RECEIVE)?;
    let product = state
        .setup
        .resolve_scan_product(state.company.tenant_id, &request.barcode)
        .await?;
    if let Some(product) = &product {
        require_object(
            &auth.0,
            "sku",
            state.company.organization_id,
            None,
            product.sku.id,
        )?;
    }
    Ok(Json(product))
}

pub async fn mobile_page() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        include_str!("../mobile/index.html"),
    )
        .into_response()
}

pub async fn mobile_script() -> Response {
    (
        [
            (header::CONTENT_TYPE, "application/javascript"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        include_str!("../mobile/app.js"),
    )
        .into_response()
}

pub async fn mobile_manifest() -> Response {
    (
        [
            (header::CONTENT_TYPE, "application/manifest+json"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        include_str!("../mobile/manifest.webmanifest"),
    )
        .into_response()
}

pub async fn mobile_worker() -> Response {
    (
        [
            (header::CONTENT_TYPE, "application/javascript"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        include_str!("../mobile/sw.js"),
    )
        .into_response()
}

pub async fn mobile_icon() -> Response {
    (
        [
            (header::CONTENT_TYPE, "image/svg+xml"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        include_str!("../mobile/icon.svg"),
    )
        .into_response()
}

pub async fn not_found() -> Response {
    (StatusCode::NOT_FOUND, "页面不存在").into_response()
}
