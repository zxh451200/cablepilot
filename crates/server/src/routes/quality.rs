//! 盘号质量检查与审批。提交和审批使用独立接口与权限点。

use crate::auth::{idempotency_key, Auth};
use crate::error::ApiError;
use crate::routes::{
    redact_inventory_cost, require_object, require_organization, require_reel_scope, to_json,
};
use crate::state::AppState;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::Json;
use cablepilot_core::domain::identity::{permission, AuthContext};
use cablepilot_core::domain::ids::DocumentId;
use cablepilot_core::domain::quality::{QualityDecision, QualityInspection, ScrapDisposition};
use cablepilot_core::services::quality::{
    ApproveQualityInspectionCommand, SubmitQualityInspectionCommand,
};
use serde::Deserialize;
use uuid::Uuid;

async fn require_inspection_scope(
    s: &AppState,
    auth: &AuthContext,
    inspection_id: DocumentId,
) -> Result<QualityInspection, ApiError> {
    let inspection = s
        .quality
        .get_inspection(
            s.company.tenant_id,
            s.company.organization_id,
            inspection_id,
        )
        .await?;
    require_reel_scope(s, auth, inspection.reel_id).await?;
    require_object(
        auth,
        "quality_inspection",
        s.company.organization_id,
        None,
        inspection.id,
    )?;
    Ok(inspection)
}

#[derive(Deserialize)]
pub struct ListInspectionsQuery {
    pub reel_id: Uuid,
}

pub async fn list(
    State(s): State<AppState>,
    auth: Auth,
    Query(query): Query<ListInspectionsQuery>,
) -> Result<Json<Vec<QualityInspection>>, ApiError> {
    auth.require(permission::INVENTORY_VIEW)?;
    require_reel_scope(&s, &auth.0, query.reel_id).await?;
    let mut inspections = s
        .quality
        .list_inspections(
            s.company.tenant_id,
            s.company.organization_id,
            query.reel_id,
        )
        .await?;
    inspections.retain(|inspection| {
        auth.0.allows_object(
            "quality_inspection",
            s.company.organization_id,
            None,
            None,
            &[],
            inspection.id,
        )
    });
    Ok(Json(inspections))
}

pub async fn get(
    State(s): State<AppState>,
    auth: Auth,
    Path(inspection_id): Path<DocumentId>,
) -> Result<Json<QualityInspection>, ApiError> {
    auth.require(permission::INVENTORY_VIEW)?;
    require_inspection_scope(&s, &auth.0, inspection_id).await?;
    Ok(Json(
        s.quality
            .get_inspection(
                s.company.tenant_id,
                s.company.organization_id,
                inspection_id,
            )
            .await?,
    ))
}

#[derive(Deserialize)]
pub struct SubmitInspectionRequest {
    pub reel_id: Uuid,
    pub reason: String,
    pub expected_reel_version: i64,
}

pub async fn submit(
    State(s): State<AppState>,
    auth: Auth,
    headers: HeaderMap,
    Json(req): Json<SubmitInspectionRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::INVENTORY_RECEIVE)?;
    require_reel_scope(&s, &auth.0, req.reel_id).await?;
    require_organization(&auth.0, "quality_inspection", s.company.organization_id)?;
    let command = SubmitQualityInspectionCommand {
        tenant_id: s.company.tenant_id,
        organization_id: s.company.organization_id,
        reel_id: req.reel_id,
        reason: req.reason,
        expected_reel_version: req.expected_reel_version,
        idempotency_key: idempotency_key(&headers)?,
        submitted_by: auth.user_id,
    };
    let result = s.quality.submit_inspection(command).await?;
    Ok(Json(redact_inventory_cost(to_json(result)?, &auth.0)))
}

#[derive(Deserialize)]
pub struct DecideInspectionRequest {
    pub decision: QualityDecision,
    pub reason: String,
    pub scrap_disposition: Option<ScrapDisposition>,
    pub expected_inspection_version: i64,
    pub expected_reel_version: i64,
}

pub async fn decide(
    State(s): State<AppState>,
    auth: Auth,
    Path(inspection_id): Path<DocumentId>,
    headers: HeaderMap,
    Json(req): Json<DecideInspectionRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::QUALITY_APPROVE)?;
    require_inspection_scope(&s, &auth.0, inspection_id).await?;
    let command = ApproveQualityInspectionCommand {
        tenant_id: s.company.tenant_id,
        organization_id: s.company.organization_id,
        inspection_id,
        decision: req.decision,
        reason: req.reason,
        scrap_disposition: req.scrap_disposition,
        expected_inspection_version: req.expected_inspection_version,
        expected_reel_version: req.expected_reel_version,
        idempotency_key: idempotency_key(&headers)?,
        approved_by: auth.user_id,
    };
    let result = s.quality.approve_inspection(command).await?;
    Ok(Json(redact_inventory_cost(to_json(result)?, &auth.0)))
}
