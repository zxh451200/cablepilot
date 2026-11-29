use crate::domain::ids::{new_id, TenantId};
use crate::domain::outbox::MAX_OUTBOX_ATTEMPTS;
use crate::repository::{AuditEvent, Database, IdempotencyClaim, OutboxEvent};
use crate::AppError;
use async_trait::async_trait;
use rand::Rng;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::time::Duration;
use time::OffsetDateTime;
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct OutboxFailure {
    pub message: String,
    pub retryable: bool,
}

impl From<AppError> for OutboxFailure {
    fn from(error: AppError) -> Self {
        Self {
            retryable: matches!(error, AppError::Storage(_)),
            message: error.to_string(),
        }
    }
}

#[async_trait]
pub trait OutboxHandler: Send + Sync {
    /// 空列表表示订阅全部事件类型。
    fn event_types(&self) -> Vec<String> {
        Vec::new()
    }

    async fn handle(&self, event: &OutboxEvent) -> Result<(), OutboxFailure>;
}

#[derive(Clone)]
pub struct OutboxWorker {
    db: Arc<dyn Database>,
    lease_seconds: i64,
    batch_size: i64,
}

impl OutboxWorker {
    pub fn new(db: Arc<dyn Database>, lease_seconds: i64, batch_size: i64) -> Self {
        Self {
            db,
            lease_seconds: lease_seconds.clamp(5, 300),
            batch_size: batch_size.clamp(1, 100),
        }
    }

    pub async fn run_once(
        &self,
        tenant_id: TenantId,
        handler: Arc<dyn OutboxHandler>,
    ) -> Result<usize, AppError> {
        let mut delivered = 0;
        let event_types = handler.event_types();
        for _ in 0..self.batch_size {
            let now = OffsetDateTime::now_utc();
            let leases = self
                .db
                .claim_outbox_events(
                    tenant_id,
                    &event_types,
                    Uuid::new_v4(),
                    now + Duration::from_secs(self.lease_seconds as u64),
                    now,
                    1,
                )
                .await?;
            let Some(lease) = leases.into_iter().next() else {
                break;
            };
            let result = handler.handle(&lease.event).await;
            match result {
                Ok(()) => {
                    if !self
                        .db
                        .acknowledge_outbox_event(
                            lease.event.id,
                            lease.lease_token,
                            OffsetDateTime::now_utc(),
                        )
                        .await?
                    {
                        return Err(AppError::Conflict("Outbox 事件租约已失效".into()));
                    }
                    delivered += 1;
                }
                Err(failure) => {
                    let exponent = lease.attempt_count.clamp(0, 8) as u32;
                    let base = 2_u64.pow(exponent).min(300);
                    let delay = base * 3 / 4 + rand::thread_rng().gen_range(0..=base / 2 + 1);
                    let now = OffsetDateTime::now_utc();
                    let next_attempt =
                        now + Duration::from_secs(i64::try_from(delay).unwrap_or(300) as u64);
                    if !self
                        .db
                        .retry_outbox_event(
                            lease.event.id,
                            lease.lease_token,
                            now,
                            next_attempt,
                            &failure.message,
                            failure.retryable,
                        )
                        .await?
                    {
                        return Err(AppError::Conflict("Outbox 事件租约已失效".into()));
                    }
                    if !failure.retryable || lease.attempt_count >= MAX_OUTBOX_ATTEMPTS {
                        tracing::error!(event_id = %lease.event.id, attempt_count = lease.attempt_count, "Outbox 事件进入死信");
                    }
                }
            }
        }
        Ok(delivered)
    }

    pub async fn stats(
        &self,
        tenant_id: TenantId,
    ) -> Result<crate::domain::outbox::OutboxStats, AppError> {
        self.db.outbox_stats(tenant_id).await
    }
}

#[derive(Clone)]
pub struct AuditOutboxHandler {
    db: Arc<dyn Database>,
}

impl AuditOutboxHandler {
    pub fn new(db: Arc<dyn Database>) -> Self {
        Self { db }
    }
}

#[async_trait]
impl OutboxHandler for AuditOutboxHandler {
    async fn handle(&self, event: &OutboxEvent) -> Result<(), OutboxFailure> {
        let key = format!("outbox:{}", event.id);
        let hash = hex::encode(Sha256::digest(
            serde_json::to_vec(&(event.id, &event.event_type))
                .map_err(|error| OutboxFailure::from(AppError::Storage(error.to_string())))?,
        ));
        let mut tx = self.db.begin().await?;
        match tx.claim_idempotency(event.tenant_id, &key, &hash).await? {
            IdempotencyClaim::Replay(_) => return Ok(()),
            IdempotencyClaim::New => {}
        }
        tx.append_audit(&AuditEvent {
            id: new_id(),
            tenant_id: event.tenant_id,
            actor_user_id: None,
            action: "outbox.delivered".into(),
            target_type: "outbox".into(),
            target_id: event.id,
            detail: serde_json::json!({
                "event_type": event.event_type,
                "payload": event.payload,
            }),
            occurred_at: OffsetDateTime::now_utc(),
        })
        .await?;
        tx.save_idempotency_response(event.tenant_id, &key, "{}")
            .await?;
        tx.commit().await?;
        Ok(())
    }
}
