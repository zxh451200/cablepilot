use super::{db_err, invalid_data, optional_timestamp, SqliteDatabase, SqliteTransaction};
use cablepilot_core::domain::background::{BackgroundJob, BackgroundJobLease, BackgroundJobStatus};
use cablepilot_core::domain::ids::{DocumentId, OrganizationId, TenantId, UserId};
use cablepilot_core::domain::outbox::{
    OutboxLease, OutboxMetadata, OutboxStats, MAX_OUTBOX_ATTEMPTS,
};
use cablepilot_core::repository::OutboxEvent;
use cablepilot_core::AppError;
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
    input_json: String,
    progress_json: String,
    result_json: String,
    error_code: Option<String>,
    error_message: Option<String>,
    created_by: Uuid,
    version: i64,
    attempts: i64,
    max_attempts: i64,
    next_run_at: Option<String>,
    timeout_seconds: i64,
    timeout_at: Option<String>,
    cancel_requested: bool,
    lease_token: Option<Uuid>,
    lease_until: Option<String>,
    created_at: String,
    updated_at: String,
    started_at: Option<String>,
    finished_at: Option<String>,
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
            input: serde_json::from_str(&self.input_json).map_err(invalid_data)?,
            progress: serde_json::from_str(&self.progress_json).map_err(invalid_data)?,
            result: serde_json::from_str(&self.result_json).map_err(invalid_data)?,
            error_code: self.error_code,
            error_message: self.error_message,
            created_by: self.created_by,
            version: self.version,
            attempts: self.attempts,
            max_attempts: self.max_attempts,
            next_run_at: optional_timestamp(self.next_run_at)?,
            timeout_seconds: self.timeout_seconds,
            timeout_at: optional_timestamp(self.timeout_at)?,
            cancel_requested: self.cancel_requested,
            lease_token: self.lease_token,
            lease_until: optional_timestamp(self.lease_until)?,
            created_at: optional_timestamp(Some(self.created_at))?
                .ok_or_else(|| invalid_data("background_job_created_at"))?,
            updated_at: optional_timestamp(Some(self.updated_at))?
                .ok_or_else(|| invalid_data("background_job_updated_at"))?,
            started_at: optional_timestamp(self.started_at)?,
            finished_at: optional_timestamp(self.finished_at)?,
        })
    }
}

#[derive(FromRow)]
struct OutboxLeaseRow {
    id: Uuid,
    tenant_id: Uuid,
    event_type: String,
    payload_json: String,
    created_at: String,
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
                created_at: optional_timestamp(Some(self.created_at))?
                    .ok_or_else(|| invalid_data("outbox_created_at"))?,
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

impl SqliteDatabase {
    pub(crate) async fn get_background_job(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        job_id: DocumentId,
    ) -> Result<Option<BackgroundJob>, AppError> {
        let sql = format!(
            "SELECT {BACKGROUND_JOB_COLUMNS} FROM background_jobs WHERE tenant_id = ? AND organization_id = ? AND id = ?"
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
             WHERE tenant_id = ? AND organization_id = ? AND created_by = ? AND kind = ? \
             AND json_extract(input_json, '$.idempotency_key') = ?"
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
            "SELECT {BACKGROUND_JOB_COLUMNS} FROM background_jobs WHERE tenant_id = ? AND organization_id = ?"
        );
        if status.is_some() {
            sql.push_str(" AND status = ?");
        }
        sql.push_str(" ORDER BY created_at DESC, id DESC LIMIT ?");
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
             WHERE tenant_id = ? AND organization_id = ? AND status = 'failed' \
             ORDER BY finished_at DESC, id DESC LIMIT ?",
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
             WHERE tenant_id = ? AND status IN ('running', 'cancel_requested') \
             AND lease_token IS NOT NULL AND lease_until IS NOT NULL AND lease_until <= ? \
             ORDER BY created_at, id LIMIT ?"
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
        // Selection and leasing share one BEGIN IMMEDIATE transaction.
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(db_err)?;
        let sql = format!(
            "UPDATE background_jobs SET status = 'running', attempts = attempts + 1, \
             started_at = COALESCE(started_at, ?), version = version + 1, updated_at = ?, \
             timeout_at = strftime('%Y-%m-%dT%H:%M:%fZ', ?, printf('+%d seconds', timeout_seconds)), \
             lease_token = ?, lease_until = ? \
             WHERE id IN ( \
                 SELECT id FROM background_jobs \
                 WHERE tenant_id = ? AND kind = ? AND attempts < max_attempts \
                 AND status IN ('queued', 'failed') \
                 AND (next_run_at IS NULL OR next_run_at <= ?) \
                 ORDER BY created_at, id LIMIT ? \
             ) RETURNING {BACKGROUND_JOB_COLUMNS}"
        );
        let rows: Vec<BackgroundJobRow> = sqlx::query_as(&sql)
            .bind(now)
            .bind(now)
            .bind(now)
            .bind(lease_token)
            .bind(lease_until)
            .bind(tenant_id)
            .bind(kind)
            .bind(now)
            .bind(limit)
            .fetch_all(&mut *tx)
            .await
            .map_err(db_err)?;
        let mut leases: Vec<BackgroundJobLease> = rows
            .into_iter()
            .map(|row| {
                Ok(BackgroundJobLease {
                    job: row.into_job()?,
                    lease_token,
                    lease_until,
                })
            })
            .collect::<Result<_, AppError>>()?;
        leases.sort_by(|left, right| {
            left.job
                .created_at
                .cmp(&right.job.created_at)
                .then_with(|| left.job.id.cmp(&right.job.id))
        });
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
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(db_err)?;
        let result = sqlx::query(
            "UPDATE background_jobs SET lease_until = ? \
             WHERE tenant_id = ? AND organization_id = ? AND id = ? AND lease_token = ? \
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
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(db_err)?;
        sqlx::query(
            "UPDATE outbox_events SET dead_lettered_at = ?, next_attempt_at = NULL, \
             last_error = COALESCE(last_error, 'Outbox 事件租约过期且已达到最大尝试次数'), \
             lease_token = NULL, lease_until = NULL \
             WHERE tenant_id = ? AND published_at IS NULL AND dead_lettered_at IS NULL \
             AND attempt_count >= ? AND lease_token IS NOT NULL AND lease_until <= ?",
        )
        .bind(now)
        .bind(tenant_id)
        .bind(MAX_OUTBOX_ATTEMPTS)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        let event_filter = if event_types.is_empty() {
            String::new()
        } else {
            let placeholders = std::iter::repeat_n("?", event_types.len())
                .collect::<Vec<_>>()
                .join(", ");
            format!(" AND event_type IN ({placeholders})")
        };
        let sql = format!(
            "UPDATE outbox_events SET attempt_count = attempt_count + 1, \
             lease_token = ?, lease_until = ? \
             WHERE id IN ( \
                 SELECT id FROM outbox_events \
                 WHERE tenant_id = ? AND published_at IS NULL AND dead_lettered_at IS NULL{event_filter} \
                 AND (next_attempt_at IS NULL OR next_attempt_at <= ?) \
                 AND (lease_token IS NULL OR (lease_until IS NOT NULL AND lease_until <= ?)) \
                 ORDER BY created_at, id LIMIT ? \
             ) RETURNING id, tenant_id, event_type, payload_json, created_at, attempt_count"
        );
        let mut query = sqlx::query_as::<_, OutboxLeaseRow>(&sql)
            .bind(lease_token)
            .bind(lease_until)
            .bind(tenant_id);
        for event_type in event_types {
            query = query.bind(event_type);
        }
        let rows: Vec<OutboxLeaseRow> = query
            .bind(now)
            .bind(now)
            .bind(limit)
            .fetch_all(&mut *tx)
            .await
            .map_err(db_err)?;
        let mut leases: Vec<OutboxLease> = rows
            .into_iter()
            .map(|row| row.into_lease(lease_token, lease_until))
            .collect::<Result<_, AppError>>()?;
        leases.sort_by(|left, right| {
            left.event
                .created_at
                .cmp(&right.event.created_at)
                .then_with(|| left.event.id.cmp(&right.event.id))
        });
        tx.commit().await.map_err(db_err)?;
        Ok(leases)
    }

    pub(crate) async fn acknowledge_outbox_event(
        &self,
        event_id: Uuid,
        lease_token: Uuid,
        now: OffsetDateTime,
    ) -> Result<bool, AppError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(db_err)?;
        let result = sqlx::query(
            "UPDATE outbox_events SET published_at = ?, lease_token = NULL, lease_until = NULL \
             WHERE id = ? AND published_at IS NULL AND lease_token = ?",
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
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(db_err)?;
        let result = sqlx::query(
            "UPDATE outbox_events SET \
             dead_lettered_at = CASE WHEN ? = 0 OR attempt_count >= 20 THEN ? ELSE NULL END, \
             next_attempt_at = CASE WHEN ? = 0 OR attempt_count >= 20 THEN NULL ELSE ? END, \
             last_error = ?, lease_token = NULL, lease_until = NULL \
             WHERE id = ? AND published_at IS NULL AND lease_token = ?",
        )
        .bind(retryable)
        .bind(now)
        .bind(retryable)
        .bind(next_attempt_at)
        .bind(error)
        .bind(event_id)
        .bind(lease_token)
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
                 COUNT(CASE WHEN published_at IS NULL AND dead_lettered_at IS NULL AND attempt_count = 0 THEN 1 END) AS pending, \
                 COUNT(CASE WHEN published_at IS NULL AND dead_lettered_at IS NULL AND attempt_count > 0 THEN 1 END) AS retrying, \
                 0 AS published, \
                 COUNT(CASE WHEN dead_lettered_at IS NOT NULL THEN 1 END) AS dead_lettered \
             FROM outbox_events WHERE tenant_id = ? AND published_at IS NULL",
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
                 COUNT(CASE WHEN published_at IS NULL AND dead_lettered_at IS NULL AND attempt_count = 0 THEN 1 END) AS pending, \
                 COUNT(CASE WHEN published_at IS NULL AND dead_lettered_at IS NULL AND attempt_count > 0 THEN 1 END) AS retrying, \
                 COUNT(CASE WHEN published_at IS NOT NULL THEN 1 END) AS published, \
                 COUNT(CASE WHEN dead_lettered_at IS NOT NULL THEN 1 END) AS dead_lettered \
             FROM outbox_events WHERE tenant_id = ?",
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

impl SqliteTransaction {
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
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(job.id)
        .bind(job.tenant_id)
        .bind(job.organization_id)
        .bind(&job.kind)
        .bind(job.status.as_code())
        .bind(serde_json::to_string(&job.input).map_err(invalid_data)?)
        .bind(serde_json::to_string(&job.progress).map_err(invalid_data)?)
        .bind(serde_json::to_string(&job.result).map_err(invalid_data)?)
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
            "SELECT {BACKGROUND_JOB_COLUMNS} FROM background_jobs WHERE tenant_id = ? AND organization_id = ? AND id = ?"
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
            "UPDATE background_jobs SET status = ?, input_json = ?, progress_json = ?, \
                 result_json = ?, error_code = ?, error_message = ?, version = ?, \
                 attempts = ?, max_attempts = ?, next_run_at = ?, timeout_seconds = ?, \
                 timeout_at = ?, cancel_requested = ?, updated_at = ?, started_at = ?, finished_at = ?, \
                 lease_token = CASE WHEN ? IN ('queued', 'succeeded', 'failed', 'cancelled') THEN NULL ELSE lease_token END, \
                 lease_until = CASE WHEN ? IN ('queued', 'succeeded', 'failed', 'cancelled') THEN NULL ELSE lease_until END \
             WHERE id = ? AND tenant_id = ? AND organization_id = ? AND version = ? \
             AND lease_token IS ?",
        )
        .bind(job.status.as_code())
        .bind(serde_json::to_string(&job.input).map_err(invalid_data)?)
        .bind(serde_json::to_string(&job.progress).map_err(invalid_data)?)
        .bind(serde_json::to_string(&job.result).map_err(invalid_data)?)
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
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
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
