use crate::state::AppState;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::Json;
use cablepilot_core::domain::background::BackgroundJobHealth;
use cablepilot_core::domain::outbox::OutboxStats;
use cablepilot_core::repository::Database;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

const FAILED_JOB_SAMPLE: i64 = 20;
/// A backlog of this many unpublished events is degraded, but still serving traffic.
/// Retries and dead letters degrade at any positive count because they need attention.
const OUTBOX_PENDING_WARN: i64 = 1_000;

pub async fn health(
    State(state): State<AppState>,
    database: Option<Extension<Arc<dyn Database>>>,
) -> (StatusCode, Json<Value>) {
    let Some(Extension(database)) = database else {
        return (
            StatusCode::OK,
            Json(json!({
                "status": "ok",
                "version": env!("CARGO_PKG_VERSION"),
                "checks": { "database": { "status": "not_configured" } }
            })),
        );
    };

    let (company, outbox, failed_jobs) = match tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(
            state.setup.company(),
            database.outbox_health_stats(state.company.tenant_id),
            database.failed_background_jobs_health(
                state.company.tenant_id,
                state.company.organization_id,
                FAILED_JOB_SAMPLE,
            ),
        )
    })
    .await
    {
        Ok(results) => results,
        Err(_) => return unavailable_payload("timeout"),
    };
    let company = match company {
        Ok(Some(_)) => None,
        Ok(None) => Some("company_missing".to_string()),
        Err(error) => {
            tracing::warn!(%error, "health database check failed");
            Some("database_unavailable".to_string())
        }
    };
    let outbox = outbox.map_err(|error| {
        tracing::warn!(%error, "health outbox check failed");
        "outbox_unavailable".to_string()
    });
    let failed_jobs = failed_jobs.map_err(|error| {
        tracing::warn!(%error, "health background job check failed");
        "background_jobs_unavailable".to_string()
    });
    let outbox = if company.is_some() {
        Err(company.clone().unwrap_or_default())
    } else {
        outbox
    };
    let failed_jobs = if company.is_some() {
        Err(company.clone().unwrap_or_default())
    } else {
        failed_jobs
    };

    let (status_code, mut payload) = match (&company, &outbox, &failed_jobs) {
        (None, Ok(_), Ok(_)) => (StatusCode::OK, json!({ "status": "ok" })),
        (_, _, _) => (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({ "status": "unavailable" }),
        ),
    };
    payload["version"] = json!(env!("CARGO_PKG_VERSION"));
    payload["checks"]["database"] = match company {
        None => json!({ "status": "ok" }),
        Some(error) => json!({ "status": "failed", "error": error }),
    };
    payload["checks"]["outbox"] = match outbox {
        Ok(stats) => outbox_check(stats),
        Err(error) => json!({ "status": "failed", "error": error }),
    };
    payload["checks"]["background_jobs"] = match failed_jobs {
        Ok(jobs) => background_jobs_check(jobs),
        Err(error) => json!({ "status": "failed", "error": error }),
    };
    let status = payload["status"].as_str().unwrap_or("unavailable");
    if status == "ok"
        && (payload["checks"]["outbox"]["status"] == "degraded"
            || payload["checks"]["background_jobs"]["status"] == "degraded")
    {
        payload["status"] = json!("degraded");
    }
    (status_code, Json(payload))
}

fn unavailable_payload(error: &str) -> (StatusCode, Json<Value>) {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({
            "status": "unavailable",
            "version": env!("CARGO_PKG_VERSION"),
            "checks": { "database": { "status": "failed", "error": error } }
        })),
    )
}

fn outbox_check(stats: OutboxStats) -> Value {
    let degraded =
        stats.pending >= OUTBOX_PENDING_WARN || stats.retrying > 0 || stats.dead_lettered > 0;
    json!({
        "status": if degraded { "degraded" } else { "ok" },
        "pending": stats.pending,
        "pending_warn_threshold": OUTBOX_PENDING_WARN,
        "retrying": stats.retrying,
        "dead_lettered": stats.dead_lettered,
    })
}

fn background_jobs_check(jobs: Vec<BackgroundJobHealth>) -> Value {
    json!({
        "status": if jobs.is_empty() { "ok" } else { "degraded" },
        "failed_sample_limit": FAILED_JOB_SAMPLE,
        "failed": jobs.iter().map(|job| json!({
            "id": job.id,
            "kind": job.kind,
            "error_code": job.error_code,
            "attempts": job.attempts,
            "finished_at": job.finished_at,
        })).collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use cablepilot_core::domain::background::BackgroundJobHealth;

    #[test]
    fn outbox_health_distinguishes_pending_backlog_from_retry_and_dead_letters() {
        assert_eq!(outbox_check(OutboxStats::default())["status"], "ok");
        let below_threshold = outbox_check(OutboxStats {
            pending: OUTBOX_PENDING_WARN - 1,
            ..OutboxStats::default()
        });
        assert_eq!(below_threshold["status"], "ok");
        assert_eq!(
            below_threshold["pending_warn_threshold"],
            OUTBOX_PENDING_WARN
        );
        let at_threshold = outbox_check(OutboxStats {
            pending: OUTBOX_PENDING_WARN,
            ..OutboxStats::default()
        });
        assert_eq!(at_threshold["status"], "degraded");
        assert_eq!(
            outbox_check(OutboxStats {
                retrying: 1,
                ..OutboxStats::default()
            })["status"],
            "degraded"
        );
        assert_eq!(
            outbox_check(OutboxStats {
                dead_lettered: 1,
                ..OutboxStats::default()
            })["status"],
            "degraded"
        );
    }

    #[test]
    fn failed_job_health_omits_inputs_results_and_error_messages() {
        let job = BackgroundJobHealth {
            id: uuid::Uuid::new_v4().into(),
            kind: "export.csv".into(),
            error_code: Some("EXPORT_FAILED".into()),
            attempts: 3,
            finished_at: Some(time::OffsetDateTime::now_utc()),
        };
        let value = background_jobs_check(vec![job]);
        let text = serde_json::to_string(&value).unwrap();
        assert_eq!(value["status"], "degraded");
        assert!(text.contains("EXPORT_FAILED"));
        assert!(!text.contains("sensitive"));
    }
}
