use crate::auth::{idempotency_key, Auth};
use crate::error::ApiError;
use crate::state::AppState;
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::Json;
use cablepilot_core::domain::background::BackgroundJob;
use cablepilot_core::domain::identity::{permission, AuthContext};
use cablepilot_core::export::ExportService;
use cablepilot_core::services::background::{JobControl, JobFailure};
use cablepilot_core::services::{BackgroundJobHandler, BackgroundService};
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::PathBuf;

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

#[derive(Deserialize)]
pub struct ExportJobRequest {
    pub dataset: String,
}

pub async fn create_job(
    State(state): State<AppState>,
    Extension(jobs): Extension<BackgroundService>,
    auth: Auth,
    headers: HeaderMap,
    Json(request): Json<ExportJobRequest>,
) -> Result<(StatusCode, Json<BackgroundJob>), ApiError> {
    let idempotency_key = idempotency_key(&headers)?;
    match request.dataset.as_str() {
        "skus" | "reels" => auth.require(permission::INVENTORY_VIEW)?,
        "finance" => require_finance_view(&auth)?,
        _ => return Err(ApiError::bad_request("不支持的导出数据集")),
    }
    let job = jobs
        .enqueue_idempotent(
            &auth.0,
            state.company.organization_id,
            "export.csv".into(),
            json!({ "dataset": request.dataset, "actor": auth.0 }),
            3,
            300,
            &idempotency_key,
        )
        .await?;
    Ok((StatusCode::ACCEPTED, Json(job)))
}

#[derive(Clone)]
pub struct ExportJobHandler {
    export: ExportService,
    export_dir: PathBuf,
}

impl ExportJobHandler {
    pub fn new(export: ExportService, export_dir: PathBuf) -> Self {
        Self { export, export_dir }
    }
}

#[async_trait::async_trait]
impl BackgroundJobHandler for ExportJobHandler {
    async fn execute(
        &self,
        job: &cablepilot_core::domain::background::BackgroundJob,
        control: JobControl,
    ) -> Result<Value, JobFailure> {
        let dataset = job.input["dataset"]
            .as_str()
            .ok_or_else(|| JobFailure {
                code: "INVALID_INPUT".into(),
                message: "导出任务缺少数据集".into(),
                retryable: false,
            })?
            .to_string();
        let actor: AuthContext =
            serde_json::from_value(job.input["actor"].clone()).map_err(|error| JobFailure {
                code: "INVALID_INPUT".into(),
                message: error.to_string(),
                retryable: false,
            })?;
        if actor.tenant_id != job.tenant_id {
            return Err(JobFailure {
                code: "FORBIDDEN".into(),
                message: "导出任务归属已变化".into(),
                retryable: false,
            });
        }
        let path = self.export_dir.join(format!("{dataset}-{}.csv", job.id));
        control
            .progress(json!({ "stage": "running", "dataset": dataset }))
            .await?;
        if control.cancellation_requested().await? {
            return Err(JobFailure {
                code: "CANCELLED".into(),
                message: "导出已取消".into(),
                retryable: false,
            });
        }
        let rows = match dataset.as_str() {
            "skus" => {
                self.export
                    .export_skus(job.tenant_id, job.organization_id, &actor, &path)
                    .await?
            }
            "reels" => {
                self.export
                    .export_reels(job.tenant_id, job.organization_id, &actor, &path)
                    .await?
            }
            "finance" => {
                self.export
                    .export_finance(job.tenant_id, job.organization_id, &actor, &path)
                    .await?
            }
            _ => {
                return Err(JobFailure {
                    code: "INVALID_INPUT".into(),
                    message: "不支持的导出数据集".into(),
                    retryable: false,
                })
            }
        };
        control
            .progress(json!({ "stage": "finalizing", "rows": rows }))
            .await?;
        Ok(json!({ "path": path.display().to_string(), "rows": rows }))
    }
}
