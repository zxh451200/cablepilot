use crate::auth::{idempotency_key, Auth};
use crate::error::ApiError;
use crate::routes::attachments::decode_base64;
use crate::state::AppState;
use axum::extract::{DefaultBodyLimit, Extension, Path, Query, State};
use axum::http::HeaderMap;
use axum::Json;
use cablepilot_core::domain::ids::DocumentId;
use cablepilot_core::domain::import::{
    ImportJob, ImportMapping, ImportRow, ImportStatus, ImportTarget, MAX_IMPORT_BYTES,
};
use cablepilot_core::services::ImportService;
use serde::Deserialize;

const MAX_BASE64_BYTES: usize = MAX_IMPORT_BYTES.div_ceil(3) * 4;
const MAX_HTTP_BODY_BYTES: usize = MAX_BASE64_BYTES + 8 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UploadImportRequest {
    pub target_type: ImportTarget,
    pub file_name: String,
    pub declared_mime: String,
    pub content_base64: String,
}

#[derive(Deserialize)]
pub struct ListImportsQuery {
    pub status: Option<ImportStatus>,
    pub target_type: Option<ImportTarget>,
    pub limit: Option<i64>,
}

#[derive(Deserialize)]
pub struct RowsQuery {
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MapImportRequest {
    pub mapping: ImportMapping,
}

pub async fn upload(
    State(state): State<AppState>,
    Extension(imports): Extension<ImportService>,
    auth: Auth,
    headers: HeaderMap,
    Json(request): Json<UploadImportRequest>,
) -> Result<Json<ImportJob>, ApiError> {
    if request.content_base64.len() > MAX_BASE64_BYTES {
        return Err(ApiError::payload_too_large("导入文件超过 10 MiB 上限"));
    }
    let content = decode_base64(&request.content_base64)?;
    let job = imports
        .upload(
            &auth.0,
            state.company.organization_id,
            request.target_type,
            request.file_name,
            request.declared_mime,
            content,
            &idempotency_key(&headers)?,
        )
        .await?;
    let service = imports.clone();
    let actor = auth.0.clone();
    let organization_id = state.company.organization_id;
    let job_id = job.id;
    tokio::spawn(async move {
        if let Err(error) = service.scan(&actor, organization_id, job_id).await {
            tracing::error!(%error, %job_id, "background import scan failed");
        }
    });
    Ok(Json(job))
}

pub async fn list(
    State(state): State<AppState>,
    Extension(imports): Extension<ImportService>,
    auth: Auth,
    Query(query): Query<ListImportsQuery>,
) -> Result<Json<Vec<ImportJob>>, ApiError> {
    Ok(Json(
        imports
            .list(
                &auth.0,
                state.company.organization_id,
                query.status,
                query.target_type,
                query.limit.unwrap_or(50),
            )
            .await?,
    ))
}

pub async fn get(
    State(state): State<AppState>,
    Extension(imports): Extension<ImportService>,
    auth: Auth,
    Path(job_id): Path<DocumentId>,
) -> Result<Json<ImportJob>, ApiError> {
    Ok(Json(
        imports
            .get(&auth.0, state.company.organization_id, job_id)
            .await?,
    ))
}

pub async fn rows(
    State(state): State<AppState>,
    Extension(imports): Extension<ImportService>,
    auth: Auth,
    Path(job_id): Path<DocumentId>,
    Query(query): Query<RowsQuery>,
) -> Result<Json<Vec<ImportRow>>, ApiError> {
    Ok(Json(
        imports
            .rows(
                &auth.0,
                state.company.organization_id,
                job_id,
                query.limit.unwrap_or(100),
                query.offset.unwrap_or(0),
            )
            .await?,
    ))
}

pub async fn map(
    State(state): State<AppState>,
    Extension(imports): Extension<ImportService>,
    auth: Auth,
    Path(job_id): Path<DocumentId>,
    Json(request): Json<MapImportRequest>,
) -> Result<Json<ImportJob>, ApiError> {
    Ok(Json(
        imports
            .map(
                &auth.0,
                state.company.organization_id,
                job_id,
                request.mapping,
            )
            .await?,
    ))
}

pub async fn validate(
    State(state): State<AppState>,
    Extension(imports): Extension<ImportService>,
    auth: Auth,
    Path(job_id): Path<DocumentId>,
) -> Result<Json<ImportJob>, ApiError> {
    Ok(Json(
        imports
            .validate(&auth.0, state.company.organization_id, job_id)
            .await?,
    ))
}

pub async fn commit(
    State(state): State<AppState>,
    Extension(imports): Extension<ImportService>,
    auth: Auth,
    Path(job_id): Path<DocumentId>,
) -> Result<Json<ImportJob>, ApiError> {
    let job = imports
        .get(&auth.0, state.company.organization_id, job_id)
        .await?;
    if job.status != ImportStatus::ReadyToCommit
        && !(job.status == ImportStatus::Failed && job.retryable)
    {
        return Err(cablepilot_core::AppError::Conflict("导入作业当前不能提交".into()).into());
    }
    let service = imports.clone();
    let actor = auth.0.clone();
    let organization_id = state.company.organization_id;
    tokio::spawn(async move {
        if let Err(error) = service.commit(&actor, organization_id, job_id).await {
            tracing::error!(%error, %job_id, "background import commit failed");
        }
    });
    Ok(Json(job))
}

pub async fn cancel(
    State(state): State<AppState>,
    Extension(imports): Extension<ImportService>,
    auth: Auth,
    Path(job_id): Path<DocumentId>,
) -> Result<Json<ImportJob>, ApiError> {
    Ok(Json(
        imports
            .cancel(&auth.0, state.company.organization_id, job_id)
            .await?,
    ))
}

pub async fn retry(
    State(state): State<AppState>,
    Extension(imports): Extension<ImportService>,
    auth: Auth,
    Path(job_id): Path<DocumentId>,
) -> Result<Json<ImportJob>, ApiError> {
    let job = imports
        .get(&auth.0, state.company.organization_id, job_id)
        .await?;
    if job.status != ImportStatus::Failed || !job.retryable {
        return Err(cablepilot_core::AppError::Conflict("该导入作业不能重试".into()).into());
    }
    let service = imports.clone();
    let actor = auth.0.clone();
    let organization_id = state.company.organization_id;
    tokio::spawn(async move {
        if let Err(error) = service.retry(&actor, organization_id, job_id).await {
            tracing::error!(%error, %job_id, "background import retry failed");
        }
    });
    Ok(Json(imports.get(&auth.0, organization_id, job_id).await?))
}

pub(crate) fn body_limit() -> DefaultBodyLimit {
    DefaultBodyLimit::max(MAX_HTTP_BODY_BYTES)
}
