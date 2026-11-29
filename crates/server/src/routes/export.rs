use crate::auth::Auth;
use crate::error::ApiError;
use crate::state::AppState;
use axum::extract::State;
use axum::response::IntoResponse;
use axum::Json;
use cablepilot_core::domain::identity::permission;

use super::finance::require_finance_view;

/// GET /api/v1/export/skus —— CSV 导出商品（Content-Disposition: attachment）。
pub async fn export_skus(
    State(s): State<AppState>,
    auth: Auth,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(permission::INVENTORY_VIEW)?;
    let dir = std::path::Path::new(&s.export_dir);
    let path = dir.join(format!(
        "skus-{}-{}.csv",
        auth.0.user_id,
        uuid::Uuid::now_v7()
    ));
    let count = s
        .export
        .export_skus(
            s.company.tenant_id,
            s.company.organization_id,
            &auth.0,
            &path,
        )
        .await?;
    Ok(Json(
        serde_json::json!({ "path": path.display().to_string(), "rows": count }),
    ))
}

/// GET /api/v1/export/reels —— CSV 导出盘号。
pub async fn export_reels(
    State(s): State<AppState>,
    auth: Auth,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(permission::INVENTORY_VIEW)?;
    let dir = std::path::Path::new(&s.export_dir);
    let path = dir.join(format!(
        "reels-{}-{}.csv",
        auth.0.user_id,
        uuid::Uuid::now_v7()
    ));
    let count = s
        .export
        .export_reels(
            s.company.tenant_id,
            s.company.organization_id,
            &auth.0,
            &path,
        )
        .await?;
    Ok(Json(
        serde_json::json!({ "path": path.display().to_string(), "rows": count }),
    ))
}

/// GET /api/v1/export/finance —— CSV 导出应收应付。
pub async fn export_finance(
    State(s): State<AppState>,
    auth: Auth,
) -> Result<impl IntoResponse, ApiError> {
    require_finance_view(&auth)?;
    let dir = std::path::Path::new(&s.export_dir);
    let path = dir.join(format!(
        "finance-{}-{}.csv",
        auth.0.user_id,
        uuid::Uuid::now_v7()
    ));
    let count = s
        .export
        .export_finance(
            s.company.tenant_id,
            s.company.organization_id,
            &auth.0,
            &path,
        )
        .await?;
    Ok(Json(
        serde_json::json!({ "path": path.display().to_string(), "rows": count }),
    ))
}
