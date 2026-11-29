use crate::auth::Auth;
use crate::error::ApiError;
use crate::state::AppState;
use axum::extract::{Extension, Path, Query, State};
use axum::Json;
use cablepilot_core::domain::background::{BackgroundJob, BackgroundJobStatus};
use cablepilot_core::domain::identity::permission;
use cablepilot_core::domain::ids::DocumentId;
use cablepilot_core::services::{BackgroundService, OutboxWorker};
use serde::Deserialize;

#[derive(Deserialize)]
pub struct ListJobsQuery {
    pub status: Option<BackgroundJobStatus>,
    pub limit: Option<i64>,
}

pub async fn list(
    State(state): State<AppState>,
    Extension(jobs): Extension<BackgroundService>,
    auth: Auth,
    Query(query): Query<ListJobsQuery>,
) -> Result<Json<Vec<BackgroundJob>>, ApiError> {
    Ok(Json(
        jobs.list(
            &auth.0,
            state.company.organization_id,
            query.status,
            query.limit.unwrap_or(50),
        )
        .await?,
    ))
}

pub async fn get(
    State(state): State<AppState>,
    Extension(jobs): Extension<BackgroundService>,
    auth: Auth,
    Path(job_id): Path<DocumentId>,
) -> Result<Json<BackgroundJob>, ApiError> {
    Ok(Json(
        jobs.get(&auth.0, state.company.organization_id, job_id)
            .await?,
    ))
}

pub async fn cancel(
    State(state): State<AppState>,
    Extension(jobs): Extension<BackgroundService>,
    auth: Auth,
    Path(job_id): Path<DocumentId>,
) -> Result<Json<BackgroundJob>, ApiError> {
    Ok(Json(
        jobs.cancel(&auth.0, state.company.organization_id, job_id)
            .await?,
    ))
}

pub async fn retry(
    State(state): State<AppState>,
    Extension(jobs): Extension<BackgroundService>,
    auth: Auth,
    Path(job_id): Path<DocumentId>,
) -> Result<Json<BackgroundJob>, ApiError> {
    Ok(Json(
        jobs.retry(&auth.0, state.company.organization_id, job_id)
            .await?,
    ))
}

pub async fn outbox_stats(
    Extension(outbox): Extension<OutboxWorker>,
    auth: Auth,
) -> Result<Json<cablepilot_core::domain::outbox::OutboxStats>, ApiError> {
    auth.0.require(permission::ADMIN_MANAGE)?;
    Ok(Json(outbox.stats(auth.0.tenant_id).await?))
}
