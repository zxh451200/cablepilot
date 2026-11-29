use crate::domain::background::BackgroundJobLease;
use crate::domain::ids::TenantId;
use crate::services::background::{BackgroundService, JobControl, JobFailure};
use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;
use time::OffsetDateTime;

#[async_trait]
pub trait BackgroundJobHandler: Send + Sync {
    async fn execute(
        &self,
        job: &crate::domain::background::BackgroundJob,
        control: JobControl,
    ) -> Result<Value, JobFailure>;
}

#[derive(Clone)]
pub struct BackgroundWorker {
    service: BackgroundService,
    lease_seconds: i64,
}

impl BackgroundWorker {
    pub fn new(service: BackgroundService, lease_seconds: i64) -> Self {
        Self {
            service,
            lease_seconds: lease_seconds.clamp(5, 300),
        }
    }

    pub async fn recover(&self, tenant_id: TenantId, limit: i64) -> Result<usize, crate::AppError> {
        self.service.recover_expired(tenant_id, limit).await
    }

    pub async fn run_once(
        &self,
        tenant_id: TenantId,
        kind: &str,
        limit: i64,
        handler: Arc<dyn BackgroundJobHandler>,
    ) -> Result<usize, crate::AppError> {
        let mut completed = 0;
        for _ in 0..limit.clamp(1, 100) {
            let leases = self
                .service
                .claim(tenant_id, kind, self.lease_seconds, 1)
                .await?;
            let Some(lease) = leases.into_iter().next() else {
                break;
            };
            self.execute(lease, handler.clone()).await?;
            completed += 1;
        }
        Ok(completed)
    }

    async fn execute(
        &self,
        lease: BackgroundJobLease,
        handler: Arc<dyn BackgroundJobHandler>,
    ) -> Result<(), crate::AppError> {
        let job = &lease.job;
        let write_gate = Arc::new(tokio::sync::Mutex::new(()));
        let control = JobControl {
            service: self.service.clone(),
            tenant_id: job.tenant_id,
            organization_id: job.organization_id,
            job_id: job.id,
            lease_token: lease.lease_token,
            write_gate: write_gate.clone(),
        };
        let execution = handler.execute(job, control);
        tokio::pin!(execution);
        let timeout = async move {
            if let Some(deadline) = job.timeout_at {
                let remaining = deadline - OffsetDateTime::now_utc();
                let remaining: Duration = remaining.try_into().unwrap_or_default();
                if !remaining.is_zero() {
                    tokio::time::sleep(remaining).await;
                }
                Err(JobFailure {
                    code: "TIMEOUT".into(),
                    message: "任务执行超时".into(),
                    retryable: true,
                })
            } else {
                std::future::pending::<Result<Value, JobFailure>>().await
            }
        };
        tokio::pin!(timeout);
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
        let heartbeat_service = self.service.clone();
        let heartbeat_lease_seconds = self.lease_seconds;
        let heartbeat_tenant_id = job.tenant_id;
        let heartbeat_organization_id = job.organization_id;
        let heartbeat_job_id = job.id;
        let heartbeat_lease_token = lease.lease_token;
        let heartbeat = tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(
                (heartbeat_lease_seconds / 3).max(1) as u64,
            ));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            interval.tick().await;
            loop {
                tokio::select! {
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            return Ok::<(), crate::AppError>(());
                        }
                    }
                    _ = interval.tick() => {
                        let _write_guard = write_gate.lock().await;
                        if !heartbeat_service
                            .renew(
                                heartbeat_tenant_id,
                                heartbeat_organization_id,
                                heartbeat_job_id,
                                heartbeat_lease_token,
                                heartbeat_lease_seconds,
                            )
                            .await?
                        {
                            return Err(crate::AppError::Conflict("后台任务租约已失效".into()));
                        }
                    }
                }
            }
        });
        let result = tokio::select! {
            result = &mut execution => result,
            result = &mut timeout => result,
        };
        let _ = shutdown_tx.send(true);
        heartbeat
            .await
            .map_err(|error| crate::AppError::Storage(format!("后台任务心跳异常：{error}")))??;
        self.service.finish(&lease, result).await?;
        Ok(())
    }
}
