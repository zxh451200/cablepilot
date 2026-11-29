use crate::auth::{idempotency_key, Auth};
use crate::error::ApiError;
use crate::routes::require_reel_scope;
use crate::state::AppState;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::Json;
use cablepilot_core::domain::identity::permission;
use rust_decimal::Decimal;
use serde::Deserialize;
use uuid::Uuid;

#[derive(Deserialize)]
pub struct AdjustRequest {
    counted_length_m: Decimal,
    reason: String,
}

/// POST /api/v1/reels/{id}/adjust —— 盘点差异调整过账。
pub async fn adjust(
    State(s): State<AppState>,
    auth: Auth,
    Path(reel_id): Path<Uuid>,
    headers: HeaderMap,
    Json(req): Json<AdjustRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::INVENTORY_ADJUST)?;
    require_reel_scope(&s, &auth.0, reel_id).await?;
    let key = idempotency_key(&headers)?;
    let result = s
        .inventory
        .adjust_reel(cablepilot_core::services::inventory::AdjustReelCommand {
            tenant_id: s.company.tenant_id,
            organization_id: s.company.organization_id,
            reel_id,
            counted_length_m: req.counted_length_m,
            reason: req.reason,
            adjustment_id: Uuid::now_v7(),
            idempotency_key: key,
            actor_user_id: Some(auth.user_id),
        })
        .await?;
    Ok(Json(
        serde_json::json!({ "delta": result.delta, "remaining": result.reel.remaining_length.to_string() }),
    ))
}
