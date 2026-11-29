use crate::auth::{idempotency_key, Auth};
use crate::error::ApiError;
use crate::state::AppState;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::Json;
use cablepilot_core::domain::identity::permission;
use cablepilot_core::domain::ids::DocumentId;
use cablepilot_core::domain::print::{PrintFailure, PrintPrinter, PrintSourceType};
use cablepilot_core::services::printing::PreparePrintCommand;
use serde::Deserialize;
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrepareRequest {
    pub source_type: PrintSourceType,
    pub source_id: DocumentId,
    pub source_version: i64,
    pub command: cablepilot_core::domain::print::PrintCommand,
    pub terminal_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VersionRequest {
    pub expected_version: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BeginRequest {
    pub expected_version: i64,
    pub printer: PrintPrinter,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpooledRequest {
    pub expected_version: i64,
    pub pages: u32,
    pub output_sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FailRequest {
    pub expected_version: i64,
    pub error: PrintFailure,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExportedRequest {
    pub expected_version: i64,
    pub output_sha256: String,
}

#[derive(Default, Deserialize)]
pub struct ListQuery {
    pub source_type: Option<PrintSourceType>,
    pub source_id: Option<DocumentId>,
}

pub async fn list(
    State(s): State<AppState>,
    auth: Auth,
    Query(query): Query<ListQuery>,
) -> Result<Json<Vec<cablepilot_core::domain::print::PrintJob>>, ApiError> {
    auth.require(permission::PRINT_DOCUMENT)?;
    Ok(Json(
        s.sales
            .printing_service()
            .list(
                s.company.tenant_id,
                s.company.organization_id,
                &auth.0,
                query.source_type,
                query.source_id,
            )
            .await?,
    ))
}

pub async fn prepare(
    State(s): State<AppState>,
    auth: Auth,
    headers: HeaderMap,
    Json(request): Json<PrepareRequest>,
) -> Result<Json<cablepilot_core::domain::print::PrintJob>, ApiError> {
    auth.require(permission::PRINT_DOCUMENT)?;
    let key = idempotency_key(&headers)?;
    let job = s
        .sales
        .printing_service()
        .prepare_with_key(
            s.company.tenant_id,
            s.company.organization_id,
            &auth.0,
            PreparePrintCommand {
                source_type: request.source_type,
                source_id: request.source_id,
                source_version: request.source_version,
                command: request.command,
                terminal_id: request.terminal_id,
            },
            &key,
        )
        .await?;
    Ok(Json(job))
}

pub async fn get(
    State(s): State<AppState>,
    auth: Auth,
    Path(job_id): Path<Uuid>,
) -> Result<Json<cablepilot_core::domain::print::PrintJob>, ApiError> {
    auth.require(permission::PRINT_DOCUMENT)?;
    let job = s
        .sales
        .printing_service()
        .get(
            s.company.tenant_id,
            s.company.organization_id,
            &auth.0,
            job_id,
        )
        .await?;
    Ok(Json(job))
}

pub async fn begin(
    State(s): State<AppState>,
    auth: Auth,
    Path(job_id): Path<Uuid>,
    Json(request): Json<BeginRequest>,
) -> Result<Json<cablepilot_core::domain::print::PrintJob>, ApiError> {
    auth.require(permission::PRINT_DOCUMENT)?;
    let job = s
        .sales
        .printing_service()
        .begin_render(
            s.company.tenant_id,
            s.company.organization_id,
            &auth.0,
            job_id,
            request.expected_version,
            request.printer,
        )
        .await?;
    Ok(Json(job))
}

pub async fn spooled(
    State(s): State<AppState>,
    auth: Auth,
    Path(job_id): Path<Uuid>,
    Json(request): Json<SpooledRequest>,
) -> Result<Json<cablepilot_core::domain::print::PrintJob>, ApiError> {
    auth.require(permission::PRINT_DOCUMENT)?;
    let job = s
        .sales
        .printing_service()
        .mark_spooled(
            s.company.tenant_id,
            s.company.organization_id,
            &auth.0,
            job_id,
            request.expected_version,
            request.pages,
            request.output_sha256,
        )
        .await?;
    Ok(Json(job))
}

pub async fn fail(
    State(s): State<AppState>,
    auth: Auth,
    Path(job_id): Path<Uuid>,
    Json(request): Json<FailRequest>,
) -> Result<Json<cablepilot_core::domain::print::PrintJob>, ApiError> {
    auth.require(permission::PRINT_DOCUMENT)?;
    let job = s
        .sales
        .printing_service()
        .fail(
            s.company.tenant_id,
            s.company.organization_id,
            &auth.0,
            job_id,
            request.expected_version,
            request.error,
        )
        .await?;
    Ok(Json(job))
}

pub async fn exported(
    State(s): State<AppState>,
    auth: Auth,
    Path(job_id): Path<Uuid>,
    headers: HeaderMap,
    Json(request): Json<ExportedRequest>,
) -> Result<Json<cablepilot_core::domain::print::PrintJob>, ApiError> {
    auth.require(permission::PRINT_DOCUMENT)?;
    let key = idempotency_key(&headers)?;
    let job = s
        .sales
        .printing_service()
        .record_export_with_key(
            s.company.tenant_id,
            s.company.organization_id,
            &auth.0,
            job_id,
            request.expected_version,
            request.output_sha256,
            &key,
        )
        .await?;
    Ok(Json(job))
}

pub async fn retry(
    State(s): State<AppState>,
    auth: Auth,
    Path(job_id): Path<Uuid>,
    Json(request): Json<BeginRequest>,
) -> Result<Json<cablepilot_core::domain::print::PrintJob>, ApiError> {
    auth.require(permission::PRINT_DOCUMENT)?;
    let job = s
        .sales
        .printing_service()
        .retry(
            s.company.tenant_id,
            s.company.organization_id,
            &auth.0,
            job_id,
            request.expected_version,
            request.printer,
        )
        .await?;
    Ok(Json(job))
}

pub async fn cancel(
    State(s): State<AppState>,
    auth: Auth,
    Path(job_id): Path<Uuid>,
    Json(request): Json<VersionRequest>,
) -> Result<Json<cablepilot_core::domain::print::PrintJob>, ApiError> {
    auth.require(permission::PRINT_DOCUMENT)?;
    let job = s
        .sales
        .printing_service()
        .cancel(
            s.company.tenant_id,
            s.company.organization_id,
            &auth.0,
            job_id,
            request.expected_version,
        )
        .await?;
    Ok(Json(job))
}
