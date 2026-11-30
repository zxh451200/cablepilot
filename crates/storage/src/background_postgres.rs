use super::{db_err, invalid_data, PostgresDatabase, PostgresTransaction};
use cablepilot_core::domain::background::{BackgroundJob, BackgroundJobLease, BackgroundJobStatus};
use cablepilot_core::domain::ids::{DocumentId, OrganizationId, TenantId, UserId};
use cablepilot_core::domain::outbox::{
    OutboxLease, OutboxMetadata, OutboxStats, MAX_OUTBOX_ATTEMPTS,
};
use cablepilot_core::repository::OutboxEvent;
use cablepilot_core::AppError;
use serde_json::Value;
use sqlx::FromRow;
use time::OffsetDateTime;
use uuid::Uuid;

const BACKGROUND_JOB_COLUMNS: &str = "id, tenant_id, organization_id, kind, status, input_json, progress_json, result_json, error_code, error_message, created_by, version, attempts, max_attempts, next_run_at, timeout_seconds, timeout_at, cancel_requested, lease_token, lease_until, created_at, updated_at, started_at, finished_at";

#[derive(FromRow)]
struct BackgroundJobRow {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    kind: String,
    status: String,
    input_json: Value,
    progress_json: Value,
    result_json: Value,
    error_code: Option<String>,
    error_message: Option<String>,
    created_by: Uuid,
    version: i64,
    attempts: i64,
    max_attempts: i64,
    next_run_at: Option<OffsetDateTime>,
    timeout_seconds: i64,
    timeout_at: Option<OffsetDateTime>,
    cancel_requested: bool,
    lease_token: Option<Uuid>,
    lease_until: Option<OffsetDateTime>,
    created_at: OffsetDateTime,
    updated_at: OffsetDateTime,
    started_at: Option<OffsetDateTime>,
    finished_at: Option<OffsetDateTime>,
}

impl BackgroundJobRow {
    fn into_job(self) -> Result<BackgroundJob, AppError> {
        Ok(BackgroundJob {
            id: self.id,
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            kind: self.kind,
            status: BackgroundJobStatus::parse(&self.status)
                .ok_or_else(|| invalid_data("background_job_status"))?,
            input: self.input_json,
            progress: self.progress_json,
            result: self.result_json,
            error_code: self.error_code,
            error_message: self.error_message,
            created_by: self.created_by,
            version: self.version,
            attempts: self.attempts,
            max_attempts: self.max_attempts,
            next_run_at: self.next_run_at,
            timeout_seconds: self.timeout_seconds,
            timeout_at: self.timeout_at,
            cancel_requested: self.cancel_requested,
            lease_token: self.lease_token,
            lease_until: self.lease_until,
            created_at: self.created_at,
            updated_at: self.updated_at,
            started_at: self.started_at,
            finished_at: self.finished_at,
        })
    }
}

#[derive(FromRow)]
struct OutboxLeaseRow {
    id: Uuid,
    tenant_id: Uuid,
    event_type: String,
    payload_json: String,
    created_at: OffsetDateTime,
    attempt_count: i64,
}

impl OutboxLeaseRow {
    fn into_lease(
        self,
        lease_token: Uuid,
        lease_until: OffsetDateTime,
    ) -> Result<OutboxLease, AppError> {
        Ok(OutboxLease {
            event: OutboxEvent {
                id: self.id,
                tenant_id: self.tenant_id,
                event_type: self.event_type,
                payload: serde_json::from_str(&self.payload_json).map_err(invalid_data)?,
                created_at: self.created_at,
            },
            lease_token,
            attempt_count: self.attempt_count,
            lease_until,
        })
    }
}

#[derive(FromRow)]
struct OutboxStatsRow {
    pending: i64,
    retrying: i64,
    published: i64,
    dead_lettered: i64,
}

impl PostgresDatabase {
    pub(crate) async fn get_background_job(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        job_id: DocumentId,
    ) -> Result<Option<BackgroundJob>, AppError> {
        let sql = format!(
            "SELECT {BACKGROUND_JOB_COLUMNS} FROM background_jobs WHERE tenant_id = $1 AND organization_id = $2 AND id = $3"
        );
        let row: Option<BackgroundJobRow> = sqlx::query_as(&sql)
            .bind(tenant_id)
            .bind(organization_id)
            .bind(job_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)?;
        row.map(BackgroundJobRow::into_job).transpose()
    }

    pub(crate) async fn find_background_job_by_idempotency(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        created_by: UserId,
        kind: &str,
        idempotency_key: &str,
    ) -> Result<Option<BackgroundJob>, AppError> {
        let row: Option<BackgroundJobRow> = sqlx::query_as(&format!(
            "SELECT {BACKGROUND_JOB_COLUMNS} FROM background_jobs \
             WHERE tenant_id = $1 AND organization_id = $2 AND created_by = $3 AND kind = $4 \
             AND input_json->>'idempotency_key' = $5"
        ))
        .bind(tenant_id)
        .bind(organization_id)
        .bind(created_by)
        .bind(kind)
        .bind(idempotency_key)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        row.map(BackgroundJobRow::into_job).transpose()
    }

    pub(crate) async fn list_background_jobs(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        status: Option<BackgroundJobStatus>,
        limit: i64,
    ) -> Result<Vec<BackgroundJob>, AppError> {
        if limit <= 0 {
            return Ok(Vec::new());
        }
        let mut sql = format!(
            "SELECT {BACKGROUND_JOB_COLUMNS} FROM background_jobs WHERE tenant_id = $1 AND organization_id = $2"
        );
        let mut index = 3;
        if status.is_some() {
            sql.push_str(&format!(" AND status = ${index}"));
            index += 1;
        }
        sql.push_str(&format!(
            " ORDER BY created_at DESC, id DESC LIMIT ${index}"
        ));
        let mut query = sqlx::query_as::<_, BackgroundJobRow>(&sql)
            .bind(tenant_id)
            .bind(organization_id);
        if let Some(status) = status {
            query = query.bind(status.as_code());
        }
        let rows: Vec<BackgroundJobRow> = query
            .bind(limit)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;
        rows.into_iter().map(BackgroundJobRow::into_job).collect()
    }

    pub(crate) async fn failed_background_jobs_health(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        limit: i64,
    ) -> Result<Vec<cablepilot_core::domain::background::BackgroundJobHealth>, AppError> {
        if limit <= 0 {
            return Ok(Vec::new());
        }
        let rows: Vec<(Uuid, String, Option<String>, i64, Option<OffsetDateTime>)> =
            sqlx::query_as(
                "SELECT id, kind, error_code, attempts, finished_at FROM background_jobs \
             WHERE tenant_id = $1 AND organization_id = $2 AND status = 'failed' \
             ORDER BY finished_at DESC NULLS LAST, id DESC LIMIT $3",
            )
            .bind(tenant_id)
            .bind(organization_id)
            .bind(limit)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .map(|(id, kind, error_code, attempts, finished_at)| {
                cablepilot_core::domain::background::BackgroundJobHealth {
                    id: id.into(),
                    kind,
                    error_code,
                    attempts,
                    finished_at,
                }
            })
            .collect())
    }

    pub(crate) async fn list_expired_background_jobs(
        &self,
        tenant_id: TenantId,
        now: OffsetDateTime,
        limit: i64,
    ) -> Result<Vec<BackgroundJob>, AppError> {
        if limit <= 0 {
            return Ok(Vec::new());
        }
        let sql = format!(
            "SELECT {BACKGROUND_JOB_COLUMNS} FROM background_jobs \
             WHERE tenant_id = $1 AND status IN ('running', 'cancel_requested') \
             AND lease_token IS NOT NULL AND lease_until IS NOT NULL AND lease_until <= $2 \
             ORDER BY created_at, id LIMIT $3"
        );
        let rows: Vec<BackgroundJobRow> = sqlx::query_as(&sql)
            .bind(tenant_id)
            .bind(now)
            .bind(limit)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;
        rows.into_iter().map(BackgroundJobRow::into_job).collect()
    }

    pub(crate) async fn claim_background_jobs(
        &self,
        tenant_id: TenantId,
        kind: &str,
        lease_token: Uuid,
        lease_until: OffsetDateTime,
        now: OffsetDateTime,
        limit: i64,
    ) -> Result<Vec<BackgroundJobLease>, AppError> {
        if limit <= 0 {
            return Ok(Vec::new());
        }
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let sql = format!(
            "WITH claimed AS ( \
                 SELECT id AS claimed_job_id FROM background_jobs \
                 WHERE tenant_id = $1 AND kind = $2 AND attempts < max_attempts \
                 AND status IN ('queued', 'failed') \
                 AND (next_run_at IS NULL OR next_run_at <= $3) \
                 ORDER BY created_at, id LIMIT $4 \
                 FOR UPDATE SKIP LOCKED \
             ) \
             UPDATE background_jobs SET status = 'running', attempts = attempts + 1, \
                 started_at = COALESCE(started_at, $3), version = version + 1, \
                 updated_at = $3, timeout_at = $3 + timeout_seconds * INTERVAL '1 second', \
                 lease_token = $5, lease_until = $6 \
             FROM claimed WHERE background_jobs.id = claimed.claimed_job_id \
             RETURNING {BACKGROUND_JOB_COLUMNS} \
             ORDER BY created_at, id"
        );
        let rows: Vec<BackgroundJobRow> = sqlx::query_as(&sql)
            .bind(tenant_id)
            .bind(kind)
            .bind(now)
            .bind(limit)
            .bind(lease_token)
            .bind(lease_until)
            .fetch_all(&mut *tx)
            .await
            .map_err(db_err)?;
        let leases: Vec<BackgroundJobLease> = rows
            .into_iter()
            .map(|row| {
                Ok(BackgroundJobLease {
                    job: row.into_job()?,
                    lease_token,
                    lease_until,
                })
            })
            .collect::<Result<_, AppError>>()?;
        tx.commit().await.map_err(db_err)?;
        Ok(leases)
    }

    pub(crate) async fn renew_background_job(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        job_id: DocumentId,
        lease_token: Uuid,
        lease_until: OffsetDateTime,
    ) -> Result<bool, AppError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let result = sqlx::query(
            "UPDATE background_jobs SET lease_until = $1 \
             WHERE tenant_id = $2 AND organization_id = $3 AND id = $4 AND lease_token = $5 \
             AND status IN ('running', 'cancel_requested')",
        )
        .bind(lease_until)
        .bind(tenant_id)
        .bind(organization_id)
        .bind(job_id)
        .bind(lease_token)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        let renewed = result.rows_affected() == 1;
        tx.commit().await.map_err(db_err)?;
        Ok(renewed)
    }

    pub(crate) async fn claim_outbox_events(
        &self,
        tenant_id: TenantId,
        event_types: &[String],
        lease_token: Uuid,
        lease_until: OffsetDateTime,
        now: OffsetDateTime,
        limit: i64,
    ) -> Result<Vec<OutboxLease>, AppError> {
        if limit <= 0 {
            return Ok(Vec::new());
        }
        let event_filter = " AND ($6::text[] IS NULL OR event_type = ANY($6))";
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        sqlx::query(
            "UPDATE outbox_events SET dead_lettered_at = $1, next_attempt_at = NULL, \
             last_error = COALESCE(last_error, 'Outbox 事件租约过期且已达到最大尝试次数'), \
             lease_token = NULL, lease_until = NULL \
             WHERE tenant_id = $2 AND published_at IS NULL AND dead_lettered_at IS NULL \
             AND attempt_count >= $3 AND lease_token IS NOT NULL AND lease_until <= $1",
        )
        .bind(now)
        .bind(tenant_id)
        .bind(MAX_OUTBOX_ATTEMPTS)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        let rows: Vec<OutboxLeaseRow> = sqlx::query_as(&format!(
            "WITH claimed AS ( \
                 SELECT id AS claimed_event_id FROM outbox_events \
                 WHERE tenant_id = $1 AND published_at IS NULL AND dead_lettered_at IS NULL \
                 AND (next_attempt_at IS NULL OR next_attempt_at <= $2) \
                 AND (lease_token IS NULL OR lease_until <= $2){event_filter} \
                 ORDER BY created_at, id LIMIT $3 \
                 FOR UPDATE SKIP LOCKED \
             ) \
             UPDATE outbox_events SET attempt_count = attempt_count + 1, \
                 lease_token = $4, lease_until = $5 \
             FROM claimed WHERE outbox_events.id = claimed.claimed_event_id \
             RETURNING id, tenant_id, event_type, payload_json, created_at, attempt_count \
             ORDER BY created_at, id"
        ))
        .bind(tenant_id)
        .bind(now)
        .bind(limit)
        .bind(lease_token)
        .bind(lease_until)
        .bind((!event_types.is_empty()).then_some(event_types))
        .fetch_all(&mut *tx)
        .await
        .map_err(db_err)?;
        let leases: Vec<OutboxLease> = rows
            .into_iter()
            .map(|row| row.into_lease(lease_token, lease_until))
            .collect::<Result<_, AppError>>()?;
        tx.commit().await.map_err(db_err)?;
        Ok(leases)
    }

    pub(crate) async fn acknowledge_outbox_event(
        &self,
        event_id: Uuid,
        lease_token: Uuid,
        now: OffsetDateTime,
    ) -> Result<bool, AppError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let result = sqlx::query(
            "UPDATE outbox_events SET published_at = $1, lease_token = NULL, lease_until = NULL \
             WHERE id = $2 AND published_at IS NULL AND lease_token = $3",
        )
        .bind(now)
        .bind(event_id)
        .bind(lease_token)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        let acknowledged = result.rows_affected() == 1;
        tx.commit().await.map_err(db_err)?;
        Ok(acknowledged)
    }

    pub(crate) async fn retry_outbox_event(
        &self,
        event_id: Uuid,
        lease_token: Uuid,
        now: OffsetDateTime,
        next_attempt_at: OffsetDateTime,
        error: &str,
        retryable: bool,
    ) -> Result<bool, AppError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let result = sqlx::query(
            "UPDATE outbox_events SET \
             dead_lettered_at = CASE WHEN $6 = FALSE OR attempt_count >= 20 THEN $3 ELSE NULL END, \
             next_attempt_at = CASE WHEN $6 = FALSE OR attempt_count >= 20 THEN NULL ELSE $1 END, \
             last_error = $2, lease_token = NULL, lease_until = NULL \
             WHERE id = $4 AND published_at IS NULL AND lease_token = $5",
        )
        .bind(next_attempt_at)
        .bind(error)
        .bind(now)
        .bind(event_id)
        .bind(lease_token)
        .bind(retryable)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        let retried = result.rows_affected() == 1;
        tx.commit().await.map_err(db_err)?;
        Ok(retried)
    }

    pub(crate) async fn outbox_health_stats(
        &self,
        tenant_id: TenantId,
    ) -> Result<OutboxStats, AppError> {
        let row: OutboxStatsRow = sqlx::query_as(
            "SELECT \
                 COUNT(*) FILTER (WHERE dead_lettered_at IS NULL AND attempt_count = 0) AS pending, \
                 COUNT(*) FILTER (WHERE dead_lettered_at IS NULL AND attempt_count > 0) AS retrying, \
                 0 AS published, \
                 COUNT(*) FILTER (WHERE dead_lettered_at IS NOT NULL) AS dead_lettered \
             FROM outbox_events WHERE tenant_id = $1 AND published_at IS NULL",
        )
        .bind(tenant_id)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(OutboxStats {
            pending: row.pending,
            published: 0,
            retrying: row.retrying,
            dead_lettered: row.dead_lettered,
        })
    }

    pub(crate) async fn outbox_stats(&self, tenant_id: TenantId) -> Result<OutboxStats, AppError> {
        let row: OutboxStatsRow = sqlx::query_as(
            "SELECT \
                 COUNT(*) FILTER (WHERE published_at IS NULL AND dead_lettered_at IS NULL AND attempt_count = 0) AS pending, \
                 COUNT(*) FILTER (WHERE published_at IS NULL AND dead_lettered_at IS NULL AND attempt_count > 0) AS retrying, \
                 COUNT(*) FILTER (WHERE published_at IS NOT NULL) AS published, \
                 COUNT(*) FILTER (WHERE dead_lettered_at IS NOT NULL) AS dead_lettered \
             FROM outbox_events WHERE tenant_id = $1",
        )
        .bind(tenant_id)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(OutboxStats {
            pending: row.pending,
            published: row.published,
            retrying: row.retrying,
            dead_lettered: row.dead_lettered,
        })
    }
}

impl PostgresTransaction {
    pub(crate) async fn insert_background_job(
        &mut self,
        job: &BackgroundJob,
    ) -> Result<(), AppError> {
        sqlx::query(
            "INSERT INTO background_jobs \
                 (id, tenant_id, organization_id, kind, status, input_json, progress_json, \
                  result_json, error_code, error_message, created_by, version, attempts, \
                  max_attempts, next_run_at, timeout_seconds, timeout_at, cancel_requested, \
                  lease_token, lease_until, created_at, updated_at, started_at, finished_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, \
                      $14, $15, $16, $17, $18, $19, $20, $21, $22, $23, $24)",
        )
        .bind(job.id)
        .bind(job.tenant_id)
        .bind(job.organization_id)
        .bind(&job.kind)
        .bind(job.status.as_code())
        .bind(sqlx::types::Json(&job.input))
        .bind(sqlx::types::Json(&job.progress))
        .bind(sqlx::types::Json(&job.result))
        .bind(&job.error_code)
        .bind(&job.error_message)
        .bind(job.created_by)
        .bind(job.version)
        .bind(job.attempts)
        .bind(job.max_attempts)
        .bind(job.next_run_at)
        .bind(job.timeout_seconds)
        .bind(job.timeout_at)
        .bind(job.cancel_requested)
        .bind(job.lease_token)
        .bind(job.lease_until)
        .bind(job.created_at)
        .bind(job.updated_at)
        .bind(job.started_at)
        .bind(job.finished_at)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub(crate) async fn lock_background_job(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        job_id: DocumentId,
    ) -> Result<Option<BackgroundJob>, AppError> {
        let sql = format!(
            "SELECT {BACKGROUND_JOB_COLUMNS} FROM background_jobs WHERE tenant_id = $1 AND organization_id = $2 AND id = $3 FOR UPDATE"
        );
        let row: Option<BackgroundJobRow> = sqlx::query_as(&sql)
            .bind(tenant_id)
            .bind(organization_id)
            .bind(job_id)
            .fetch_optional(&mut *self.tx)
            .await
            .map_err(db_err)?;
        row.map(BackgroundJobRow::into_job).transpose()
    }

    pub(crate) async fn update_background_job(
        &mut self,
        job: &BackgroundJob,
        expected_version: i64,
        expected_lease_token: Option<Uuid>,
    ) -> Result<(), AppError> {
        let result = sqlx::query(
            "UPDATE background_jobs SET status = $1, input_json = $2, progress_json = $3, \
                 result_json = $4, error_code = $5, error_message = $6, version = $7, \
                 attempts = $8, max_attempts = $9, next_run_at = $10, timeout_seconds = $11, \
                 timeout_at = $12, cancel_requested = $13, updated_at = $14, \
                 started_at = $15, finished_at = $16, \
                 lease_token = CASE WHEN $22 IN ('queued', 'succeeded', 'failed', 'cancelled') THEN NULL ELSE lease_token END, \
                 lease_until = CASE WHEN $22 IN ('queued', 'succeeded', 'failed', 'cancelled') THEN NULL ELSE lease_until END \
             WHERE id = $17 AND tenant_id = $18 AND organization_id = $19 AND version = $20 \
             AND lease_token IS NOT DISTINCT FROM $21",
        )
        .bind(job.status.as_code())
        .bind(sqlx::types::Json(&job.input))
        .bind(sqlx::types::Json(&job.progress))
        .bind(sqlx::types::Json(&job.result))
        .bind(&job.error_code)
        .bind(&job.error_message)
        .bind(job.version)
        .bind(job.attempts)
        .bind(job.max_attempts)
        .bind(job.next_run_at)
        .bind(job.timeout_seconds)
        .bind(job.timeout_at)
        .bind(job.cancel_requested)
        .bind(job.updated_at)
        .bind(job.started_at)
        .bind(job.finished_at)
        .bind(job.status.as_code())
        .bind(job.id)
        .bind(job.tenant_id)
        .bind(job.organization_id)
        .bind(expected_version)
        .bind(expected_lease_token)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() != 1 {
            return Err(AppError::Conflict("后台任务已被其他执行器修改".into()));
        }
        Ok(())
    }

    pub(crate) async fn append_outbox_with_metadata(
        &mut self,
        event: &OutboxEvent,
        metadata: &OutboxMetadata,
    ) -> Result<(), AppError> {
        sqlx::query(
            "INSERT INTO outbox_events \
                 (id, tenant_id, event_type, payload_json, created_at, aggregate_type, \
                  aggregate_id, event_version, occurred_at, next_attempt_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
        )
        .bind(event.id)
        .bind(event.tenant_id)
        .bind(&event.event_type)
        .bind(event.payload.to_string())
        .bind(event.created_at)
        .bind(&metadata.aggregate_type)
        .bind(metadata.aggregate_id)
        .bind(metadata.event_version)
        .bind(metadata.occurred_at.unwrap_or(event.created_at))
        .bind(event.created_at)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(())
    }
}
