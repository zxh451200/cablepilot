use crate::domain::background::{BackgroundJob, BackgroundJobLease, BackgroundJobStatus};
use crate::domain::identity::{permission, AuthContext};
use crate::domain::ids::{new_id, DocumentId, OrganizationId, TenantId};
use crate::repository::{AuditEvent, Database, Transaction};
use crate::AppError;
use rand::Rng;
use std::sync::Arc;
use std::time::Duration;
use time::OffsetDateTime;
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct JobFailure {
    pub code: String,
    pub message: String,
    pub retryable: bool,
}

impl From<AppError> for JobFailure {
    fn from(error: AppError) -> Self {
        let retryable = matches!(error, AppError::Storage(_));
        let code = error.code().to_string();
        Self {
            code,
            message: error.to_string(),
            retryable,
        }
    }
}

#[derive(Clone)]
pub struct BackgroundService {
    db: Arc<dyn Database>,
}

impl BackgroundService {
    pub fn new(db: Arc<dyn Database>) -> Self {
        Self { db }
    }

    pub async fn enqueue(
        &self,
        actor: &AuthContext,
        organization_id: OrganizationId,
        kind: String,
        input: serde_json::Value,
        max_attempts: i64,
        timeout_seconds: i64,
    ) -> Result<BackgroundJob, AppError> {
        authorize(actor, organization_id)?;
        if !(1..=86_400).contains(&timeout_seconds) {
            return Err(AppError::Validation("任务超时需为 1–86400 秒".into()));
        }
        let job = BackgroundJob::queued(
            actor.tenant_id,
            organization_id,
            actor.user_id,
            kind,
            input,
            max_attempts,
            timeout_seconds,
            None,
        )?;
        let mut tx = self.db.begin().await?;
        tx.insert_background_job(&job).await?;
        audit(
            &mut tx,
            actor,
            &job,
            "background_job.queued",
            serde_json::json!({}),
        )
        .await?;
        tx.commit().await?;
        Ok(job)
    }

    pub async fn enqueue_idempotent(
        &self,
        actor: &AuthContext,
        organization_id: OrganizationId,
        kind: String,
        mut input: serde_json::Value,
        max_attempts: i64,
        timeout_seconds: i64,
        idempotency_key: &str,
    ) -> Result<BackgroundJob, AppError> {
        authorize(actor, organization_id)?;
        if idempotency_key.trim().is_empty() || idempotency_key.chars().count() > 200 {
            return Err(AppError::Validation("任务幂等键需为 1–200 个字符".into()));
        }
        let requested_input = input.clone();
        let object = input
            .as_object_mut()
            .ok_or_else(|| AppError::Validation("后台任务输入必须是 JSON 对象".into()))?;
        object.insert("idempotency_key".into(), serde_json::json!(idempotency_key));
        match self
            .enqueue(
                actor,
                organization_id,
                kind.clone(),
                input.clone(),
                max_attempts,
                timeout_seconds,
            )
            .await
        {
            Ok(job) => Ok(job),
            Err(original) => {
                let Some(existing) = self
                    .db
                    .find_background_job_by_idempotency(
                        actor.tenant_id,
                        organization_id,
                        actor.user_id,
                        &kind,
                        idempotency_key,
                    )
                    .await?
                else {
                    return Err(original);
                };
                let mut existing_input = existing.input.clone();
                existing_input
                    .as_object_mut()
                    .map(|object| object.remove("idempotency_key"));
                if existing_input != requested_input {
                    return Err(AppError::Conflict("同一幂等键对应了不同任务内容".into()));
                }
                Ok(existing)
            }
        }
    }

    pub async fn list(
        &self,
        actor: &AuthContext,
        organization_id: OrganizationId,
        status: Option<BackgroundJobStatus>,
        limit: i64,
    ) -> Result<Vec<BackgroundJob>, AppError> {
        authorize(actor, organization_id)?;
        Ok(self
            .db
            .list_background_jobs(
                actor.tenant_id,
                organization_id,
                status,
                limit.clamp(1, 100),
            )
            .await?
            .into_iter()
            .filter(|job| can_view(actor, organization_id, job))
            .collect())
    }

    pub async fn get(
        &self,
        actor: &AuthContext,
        organization_id: OrganizationId,
        job_id: DocumentId,
    ) -> Result<BackgroundJob, AppError> {
        authorize(actor, organization_id)?;
        let job = self
            .db
            .get_background_job(actor.tenant_id, organization_id, job_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("后台任务 {job_id}")))?;
        if !can_view(actor, organization_id, &job) {
            return Err(AppError::Forbidden("当前账号不能访问该后台任务".into()));
        }
        Ok(job)
    }

    pub async fn cancel(
        &self,
        actor: &AuthContext,
        organization_id: OrganizationId,
        job_id: DocumentId,
    ) -> Result<BackgroundJob, AppError> {
        authorize(actor, organization_id)?;
        let mut tx = self.db.begin().await?;
        let mut job = lock_job(&mut tx, actor.tenant_id, organization_id, job_id).await?;
        if !can_control(actor, &job) {
            return Err(AppError::Forbidden("当前账号不能取消该后台任务".into()));
        }
        let expected_version = job.version;
        let lease = job.lease_token;
        job.request_cancel()?;
        if job.status == BackgroundJobStatus::CancelRequested && lease.is_none() {
            job.finish_cancel()?;
        }
        tx.update_background_job(&job, expected_version, lease)
            .await?;
        audit(
            &mut tx,
            actor,
            &job,
            "background_job.cancel_requested",
            serde_json::json!({}),
        )
        .await?;
        tx.commit().await?;
        Ok(job)
    }

    pub async fn retry(
        &self,
        actor: &AuthContext,
        organization_id: OrganizationId,
        job_id: DocumentId,
    ) -> Result<BackgroundJob, AppError> {
        authorize(actor, organization_id)?;
        let mut tx = self.db.begin().await?;
        let mut job = lock_job(&mut tx, actor.tenant_id, organization_id, job_id).await?;
        if !can_control(actor, &job) {
            return Err(AppError::Forbidden("当前账号不能重试该后台任务".into()));
        }
        let expected_version = job.version;
        let lease = job.lease_token;
        job.retry()?;
        tx.update_background_job(&job, expected_version, lease)
            .await?;
        audit(
            &mut tx,
            actor,
            &job,
            "background_job.retried",
            serde_json::json!({}),
        )
        .await?;
        tx.commit().await?;
        Ok(job)
    }

    pub async fn recover_expired(
        &self,
        tenant_id: TenantId,
        limit: i64,
    ) -> Result<usize, AppError> {
        let now = OffsetDateTime::now_utc();
        let candidates = self
            .db
            .list_expired_background_jobs(tenant_id, now, limit.clamp(1, 100))
            .await?;
        let mut recovered = 0;
        for candidate in candidates {
            let now = OffsetDateTime::now_utc();
            let retry_at = now + retry_delay(candidate.attempts);
            let mut tx = self.db.begin().await?;
            let Some(mut job) = tx
                .lock_background_job(tenant_id, candidate.organization_id, candidate.id)
                .await?
            else {
                continue;
            };
            if job.version != candidate.version
                || job.lease_until.is_none_or(|until| until > now)
                || !matches!(
                    job.status,
                    BackgroundJobStatus::Running | BackgroundJobStatus::CancelRequested
                )
            {
                continue;
            }
            let expected_version = job.version;
            let lease = job.lease_token;
            job.recover(now, retry_at)?;
            tx.update_background_job(&job, expected_version, lease)
                .await?;
            tx.commit().await?;
            recovered += 1;
        }
        Ok(recovered)
    }

    pub async fn claim(
        &self,
        tenant_id: TenantId,
        kind: &str,
        lease_seconds: i64,
        limit: i64,
    ) -> Result<Vec<BackgroundJobLease>, AppError> {
        let now = OffsetDateTime::now_utc();
        let lease_until = now + Duration::from_secs(lease_seconds.max(1) as u64);
        self.db
            .claim_background_jobs(
                tenant_id,
                kind,
                Uuid::new_v4(),
                lease_until,
                now,
                limit.clamp(1, 100),
            )
            .await
    }

    pub async fn renew(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        job_id: DocumentId,
        lease_token: Uuid,
        lease_seconds: i64,
    ) -> Result<bool, AppError> {
        self.db
            .renew_background_job(
                tenant_id,
                organization_id,
                job_id,
                lease_token,
                OffsetDateTime::now_utc() + Duration::from_secs(lease_seconds.max(1) as u64),
            )
            .await
    }

    pub async fn progress(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        job_id: DocumentId,
        lease_token: Uuid,
        progress: serde_json::Value,
    ) -> Result<(), AppError> {
        let mut tx = self.db.begin().await?;
        let mut job = lock_job(&mut tx, tenant_id, organization_id, job_id).await?;
        if job.lease_token != Some(lease_token) {
            return Err(AppError::Conflict("后台任务租约已失效".into()));
        }
        let expected_version = job.version;
        job.set_progress(progress)?;
        tx.update_background_job(&job, expected_version, Some(lease_token))
            .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn cancellation_requested(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        job_id: DocumentId,
        lease_token: Uuid,
    ) -> Result<bool, AppError> {
        let job = self
            .db
            .get_background_job(tenant_id, organization_id, job_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("后台任务 {job_id}")))?;
        if job.lease_token != Some(lease_token) {
            return Err(AppError::Conflict("后台任务租约已失效".into()));
        }
        Ok(job.cancel_requested)
    }

    pub async fn finish(
        &self,
        lease: &BackgroundJobLease,
        result: Result<serde_json::Value, JobFailure>,
    ) -> Result<BackgroundJob, AppError> {
        let now = OffsetDateTime::now_utc();
        let mut tx = self.db.begin().await?;
        let mut job = lock_job(
            &mut tx,
            lease.job.tenant_id,
            lease.job.organization_id,
            lease.job.id,
        )
        .await?;
        if job.lease_token != Some(lease.lease_token) {
            return Err(AppError::Conflict("后台任务租约已失效".into()));
        }
        let expected_version = job.version;
        if job.status == BackgroundJobStatus::CancelRequested {
            job.finish_cancel()?;
        } else {
            match result {
                Ok(value) => job.succeed(value)?,
                Err(failure) => {
                    let retry_at = now + retry_delay(job.attempts);
                    job.fail(&failure.code, &failure.message, failure.retryable)?;
                    if failure.retryable {
                        job.next_run_at = (job.attempts < job.max_attempts).then_some(retry_at);
                    }
                }
            }
        }
        tx.update_background_job(&job, expected_version, Some(lease.lease_token))
            .await?;
        tx.commit().await?;
        Ok(job)
    }
}

#[derive(Clone)]
pub struct JobControl {
    pub(crate) service: BackgroundService,
    pub(crate) tenant_id: TenantId,
    pub(crate) organization_id: OrganizationId,
    pub(crate) job_id: DocumentId,
    pub(crate) lease_token: Uuid,
    pub(crate) write_gate: Arc<tokio::sync::Mutex<()>>,
}

impl JobControl {
    pub async fn progress(&self, progress: serde_json::Value) -> Result<(), AppError> {
        let _write_guard = self.write_gate.lock().await;
        self.service
            .progress(
                self.tenant_id,
                self.organization_id,
                self.job_id,
                self.lease_token,
                progress,
            )
            .await
    }

    pub async fn cancellation_requested(&self) -> Result<bool, AppError> {
        self.service
            .cancellation_requested(
                self.tenant_id,
                self.organization_id,
                self.job_id,
                self.lease_token,
            )
            .await
    }
}

fn retry_delay(attempts: i64) -> Duration {
    let exponent = attempts.clamp(0, 8) as u32;
    let base = 2_u64.pow(exponent).min(300);
    let jittered = base * 3 / 4 + rand::thread_rng().gen_range(0..=base / 2 + 1);
    Duration::from_secs(i64::try_from(jittered).unwrap_or(300) as u64)
}

fn authorize(actor: &AuthContext, organization_id: OrganizationId) -> Result<(), AppError> {
    actor.require(permission::REPORT_VIEW)?;
    actor
        .allows_organization("audit_event", organization_id)
        .then_some(())
        .ok_or_else(|| AppError::Forbidden("当前账号不能访问该组织的任务".into()))
}

fn can_view(actor: &AuthContext, organization_id: OrganizationId, job: &BackgroundJob) -> bool {
    actor.can(permission::ADMIN_MANAGE)
        || actor.allows_object(
            "audit_event",
            organization_id,
            None,
            Some(job.created_by),
            &[],
            job.id,
        )
}

fn can_control(actor: &AuthContext, job: &BackgroundJob) -> bool {
    actor.can(permission::ADMIN_MANAGE) || actor.user_id == job.created_by
}

async fn lock_job(
    tx: &mut Box<dyn Transaction>,
    tenant_id: TenantId,
    organization_id: OrganizationId,
    job_id: DocumentId,
) -> Result<BackgroundJob, AppError> {
    tx.lock_background_job(tenant_id, organization_id, job_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("后台任务 {job_id}")))
}

async fn audit(
    tx: &mut Box<dyn Transaction>,
    actor: &AuthContext,
    job: &BackgroundJob,
    action: &str,
    detail: serde_json::Value,
) -> Result<(), AppError> {
    tx.append_audit(&AuditEvent {
        id: new_id(),
        tenant_id: job.tenant_id,
        actor_user_id: Some(actor.user_id),
        action: action.into(),
        target_type: "background_job".into(),
        target_id: job.id,
        detail,
        occurred_at: OffsetDateTime::now_utc(),
    })
    .await
}
