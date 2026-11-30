use async_trait::async_trait;
use cablepilot_core::ai_control::{
    retry_after, window_reset, AiControlError, AiControlsUpdate, AiTenantControls, AiUsagePermit,
    AiUsageSnapshot, AiUsageStore,
};
use cablepilot_core::domain::ids::TenantId;
use cablepilot_core::AppError;
use sqlx::{PgPool, SqlitePool};
use std::sync::Arc;
use time::OffsetDateTime;

#[derive(Clone)]
pub struct PostgresAiUsageStore {
    pool: PgPool,
}

impl PostgresAiUsageStore {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[derive(Clone)]
pub struct SqliteAiUsageStore {
    pool: SqlitePool,
}

impl SqliteAiUsageStore {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }
}

fn money_to_db(value: Option<u64>) -> Result<Option<i64>, AppError> {
    value
        .map(|value| {
            i64::try_from(value).map_err(|_| AppError::Validation("AI 预算超出数据库范围".into()))
        })
        .transpose()
}

fn money_from_db(value: Option<i64>) -> Option<u64> {
    value.map(|value| value as u64)
}

fn denial(
    controls: &AiTenantControls,
    snapshot: &AiUsageSnapshot,
    now: OffsetDateTime,
) -> AiControlError {
    let retry = retry_after(now, snapshot.reset_at);
    if snapshot.active_requests >= u64::from(controls.max_concurrent_requests) {
        AiControlError::ConcurrencyLimited {
            retry_after_seconds: retry,
        }
    } else if snapshot.requests >= u64::from(controls.requests_per_window) {
        AiControlError::RateLimited {
            retry_after_seconds: retry,
        }
    } else {
        AiControlError::BudgetExceeded
    }
}

#[async_trait]
impl AiUsageStore for PostgresAiUsageStore {
    async fn controls(&self, tenant_id: TenantId) -> Result<AiTenantControls, AppError> {
        sqlx::query(
            "INSERT INTO ai_tenant_controls (tenant_id) VALUES ($1) ON CONFLICT (tenant_id) DO NOTHING",
        )
        .bind(tenant_id)
        .execute(&self.pool)
        .await
        .map_err(crate::db_err)?;
        let row = sqlx::query_as::<_, (i32, i32, i32, Option<i64>, i64, i64, i64)>(
            "SELECT requests_per_window, window_seconds, max_concurrent_requests, budget_micros, input_price_micros_per_1k_tokens, output_price_micros_per_1k_tokens, version FROM ai_tenant_controls WHERE tenant_id = $1",
        )
        .bind(tenant_id)
        .fetch_one(&self.pool)
        .await
        .map_err(crate::db_err)?;
        Ok(AiTenantControls {
            requests_per_window: row.0 as u32,
            window_seconds: row.1 as u32,
            max_concurrent_requests: row.2 as u32,
            budget_micros: money_from_db(row.3),
            input_price_micros_per_1k_tokens: row.4 as u64,
            output_price_micros_per_1k_tokens: row.5 as u64,
            version: row.6,
        })
    }

    async fn update_controls(
        &self,
        tenant_id: TenantId,
        update: AiControlsUpdate,
    ) -> Result<AiTenantControls, AppError> {
        update.limits.validate()?;
        let budget = money_to_db(update.limits.budget_micros)?;
        let row = sqlx::query_as::<_, (i32, i32, i32, Option<i64>, i64, i64, i64)>(
            "UPDATE ai_tenant_controls SET requests_per_window = $2, window_seconds = $3, max_concurrent_requests = $4, budget_micros = $5, input_price_micros_per_1k_tokens = $6, output_price_micros_per_1k_tokens = $7, version = version + 1 WHERE tenant_id = $1 AND version = $8 RETURNING requests_per_window, window_seconds, max_concurrent_requests, budget_micros, input_price_micros_per_1k_tokens, output_price_micros_per_1k_tokens, version",
        )
        .bind(tenant_id)
        .bind(update.limits.requests_per_window as i32)
        .bind(update.limits.window_seconds as i32)
        .bind(update.limits.max_concurrent_requests as i32)
        .bind(budget)
        .bind(update.limits.input_price_micros_per_1k_tokens as i64)
        .bind(update.limits.output_price_micros_per_1k_tokens as i64)
        .bind(update.expected_version)
        .fetch_optional(&self.pool)
        .await
        .map_err(crate::db_err)?
        .ok_or_else(|| AppError::Conflict("AI 控制配置版本已变化，请刷新后重试".into()))?;
        Ok(AiTenantControls {
            requests_per_window: row.0 as u32,
            window_seconds: row.1 as u32,
            max_concurrent_requests: row.2 as u32,
            budget_micros: money_from_db(row.3),
            input_price_micros_per_1k_tokens: row.4 as u64,
            output_price_micros_per_1k_tokens: row.5 as u64,
            version: row.6,
        })
    }

    async fn acquire(
        &self,
        tenant_id: TenantId,
        reserved_micros: u64,
    ) -> Result<AiUsagePermit, AiControlError> {
        let controls = self
            .controls(tenant_id)
            .await
            .map_err(|_| AiControlError::Unavailable)?;
        let now = OffsetDateTime::now_utc();
        let reserved = i64::try_from(reserved_micros).map_err(|_| AiControlError::Unavailable)?;
        let row = sqlx::query_as::<_, (i32, Option<OffsetDateTime>, i64, i64, i64)>(
            r#"WITH candidate AS (
                SELECT c.*, $2::timestamptz AS stamp FROM ai_tenant_controls c WHERE c.tenant_id = $1
            ), changed AS (
                INSERT INTO ai_usage_counters (tenant_id, window_started_at, request_count, active_requests, reserved_budget_micros)
                SELECT tenant_id, stamp, 1, 1, $3::bigint FROM candidate
                ON CONFLICT (tenant_id) DO UPDATE SET
                    window_started_at = CASE WHEN ai_usage_counters.window_started_at + candidate.window_seconds * INTERVAL '1 second' <= candidate.stamp THEN candidate.stamp ELSE ai_usage_counters.window_started_at END,
                    request_count = CASE WHEN ai_usage_counters.window_started_at + candidate.window_seconds * INTERVAL '1 second' <= candidate.stamp THEN 1 ELSE ai_usage_counters.request_count + 1 END,
                    active_requests = CASE WHEN ai_usage_counters.window_started_at + candidate.window_seconds * INTERVAL '1 second' <= candidate.stamp THEN 1 ELSE ai_usage_counters.active_requests + 1 END,
                    reserved_budget_micros = CASE WHEN ai_usage_counters.window_started_at + candidate.window_seconds * INTERVAL '1 second' <= candidate.stamp THEN $3 ELSE ai_usage_counters.reserved_budget_micros + $3 END
                FROM candidate
                WHERE
                    (CASE WHEN ai_usage_counters.window_started_at + candidate.window_seconds * INTERVAL '1 second' <= candidate.stamp THEN 1 ELSE ai_usage_counters.request_count + 1 END) <= candidate.requests_per_window
                    AND (CASE WHEN ai_usage_counters.window_started_at + candidate.window_seconds * INTERVAL '1 second' <= candidate.stamp THEN 1 ELSE ai_usage_counters.active_requests + 1 END) <= candidate.max_concurrent_requests
                    AND (candidate.budget_micros IS NULL OR (CASE WHEN ai_usage_counters.window_started_at + candidate.window_seconds * INTERVAL '1 second' <= candidate.stamp THEN $3 ELSE ai_usage_counters.reserved_budget_micros + $3 END) <= candidate.budget_micros)
                RETURNING ai_usage_counters.window_started_at, ai_usage_counters.request_count, ai_usage_counters.active_requests, ai_usage_counters.reserved_budget_micros
            )
            SELECT candidate.window_seconds, changed.window_started_at, changed.request_count, changed.active_requests, changed.reserved_budget_micros
            FROM candidate LEFT JOIN changed ON TRUE"#,
        )
        .bind(tenant_id)
        .bind(now)
        .bind(reserved)
        .fetch_one(&self.pool)
        .await
        .map_err(|_| AiControlError::Unavailable)?;
        let Some(granted_at) = row.1 else {
            let snapshot = self
                .usage(tenant_id)
                .await
                .map_err(|_| AiControlError::Unavailable)?;
            return Err(denial(&controls, &snapshot, now));
        };
        Ok(AiUsagePermit::new(
            Arc::new(self.clone()),
            tenant_id,
            granted_at,
            reserved_micros,
        ))
    }

    async fn usage(&self, tenant_id: TenantId) -> Result<AiUsageSnapshot, AppError> {
        let controls = self.controls(tenant_id).await?;
        let now = OffsetDateTime::now_utc();
        let row = sqlx::query_as::<_, (OffsetDateTime, i64, i64, i64)>(
            "SELECT window_started_at, request_count, active_requests, reserved_budget_micros FROM ai_usage_counters WHERE tenant_id = $1",
        )
        .bind(tenant_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(crate::db_err)?;
        let started_at = row.as_ref().map_or(now, |row| row.0);
        let expired = row.as_ref().is_some_and(|row| {
            window_reset(row.0, controls.window_seconds).is_ok_and(|reset| reset <= now)
        });
        Ok(AiUsageSnapshot {
            window_started_at: if expired { now } else { started_at },
            reset_at: window_reset(
                if expired { now } else { started_at },
                controls.window_seconds,
            )?,
            requests: if expired {
                0
            } else {
                row.as_ref().map_or(0, |row| row.1 as u64)
            },
            active_requests: if expired {
                0
            } else {
                row.as_ref().map_or(0, |row| row.2 as u64)
            },
            spent_micros: if expired {
                0
            } else {
                row.as_ref().map_or(0, |row| row.3 as u64)
            },
        })
    }

    async fn settle(
        &self,
        tenant_id: TenantId,
        window_started_at: OffsetDateTime,
        reserved_micros: u64,
        charged_micros: u64,
    ) -> Result<(), AppError> {
        let reserved = money_to_db(Some(reserved_micros))?.unwrap_or_default();
        let charged = money_to_db(Some(charged_micros))?.unwrap_or_default();
        sqlx::query(
            "UPDATE ai_usage_counters SET active_requests = active_requests - 1, reserved_budget_micros = (reserved_budget_micros - $2) + GREATEST(0, $3 - $2) WHERE tenant_id = $1 AND window_started_at = $4 AND active_requests > 0",
        )
        .bind(tenant_id)
        .bind(reserved)
        .bind(charged)
        .bind(window_started_at)
        .execute(&self.pool)
        .await
        .map_err(crate::db_err)?;
        Ok(())
    }
}

#[async_trait]
impl AiUsageStore for SqliteAiUsageStore {
    async fn controls(&self, tenant_id: TenantId) -> Result<AiTenantControls, AppError> {
        sqlx::query(
            "INSERT INTO ai_tenant_controls (tenant_id) VALUES (?) ON CONFLICT (tenant_id) DO NOTHING",
        )
        .bind(tenant_id.to_string())
        .execute(&self.pool)
        .await
        .map_err(crate::db_err)?;
        let row = sqlx::query_as::<_, (i64, i64, i64, Option<i64>, i64, i64, i64)>(
            "SELECT requests_per_window, window_seconds, max_concurrent_requests, budget_micros, input_price_micros_per_1k_tokens, output_price_micros_per_1k_tokens, version FROM ai_tenant_controls WHERE tenant_id = ?",
        )
        .bind(tenant_id.to_string())
        .fetch_one(&self.pool)
        .await
        .map_err(crate::db_err)?;
        Ok(AiTenantControls {
            requests_per_window: row.0 as u32,
            window_seconds: row.1 as u32,
            max_concurrent_requests: row.2 as u32,
            budget_micros: money_from_db(row.3),
            input_price_micros_per_1k_tokens: row.4 as u64,
            output_price_micros_per_1k_tokens: row.5 as u64,
            version: row.6,
        })
    }

    async fn update_controls(
        &self,
        tenant_id: TenantId,
        update: AiControlsUpdate,
    ) -> Result<AiTenantControls, AppError> {
        update.limits.validate()?;
        let budget = money_to_db(update.limits.budget_micros)?;
        let row = sqlx::query_as::<_, (i64, i64, i64, Option<i64>, i64, i64, i64)>(
            "UPDATE ai_tenant_controls SET requests_per_window = ?, window_seconds = ?, max_concurrent_requests = ?, budget_micros = ?, input_price_micros_per_1k_tokens = ?, output_price_micros_per_1k_tokens = ?, version = version + 1 WHERE tenant_id = ? AND version = ? RETURNING requests_per_window, window_seconds, max_concurrent_requests, budget_micros, input_price_micros_per_1k_tokens, output_price_micros_per_1k_tokens, version",
        )
        .bind(update.limits.requests_per_window as i64)
        .bind(update.limits.window_seconds as i64)
        .bind(update.limits.max_concurrent_requests as i64)
        .bind(budget)
        .bind(update.limits.input_price_micros_per_1k_tokens as i64)
        .bind(update.limits.output_price_micros_per_1k_tokens as i64)
        .bind(tenant_id.to_string())
        .bind(update.expected_version)
        .fetch_optional(&self.pool)
        .await
        .map_err(crate::db_err)?
        .ok_or_else(|| AppError::Conflict("AI 控制配置版本已变化，请刷新后重试".into()))?;
        Ok(AiTenantControls {
            requests_per_window: row.0 as u32,
            window_seconds: row.1 as u32,
            max_concurrent_requests: row.2 as u32,
            budget_micros: money_from_db(row.3),
            input_price_micros_per_1k_tokens: row.4 as u64,
            output_price_micros_per_1k_tokens: row.5 as u64,
            version: row.6,
        })
    }

    async fn acquire(
        &self,
        tenant_id: TenantId,
        reserved_micros: u64,
    ) -> Result<AiUsagePermit, AiControlError> {
        let controls = self
            .controls(tenant_id)
            .await
            .map_err(|_| AiControlError::Unavailable)?;
        let now = OffsetDateTime::now_utc();
        let reserved = i64::try_from(reserved_micros).map_err(|_| AiControlError::Unavailable)?;
        let row = sqlx::query_as::<_, (i64, Option<String>, i64, i64, i64)>(
            r#"WITH candidate AS (
                SELECT c.*, ? AS stamp FROM ai_tenant_controls c WHERE c.tenant_id = ?
            ), changed AS (
                INSERT INTO ai_usage_counters (tenant_id, window_started_at, request_count, active_requests, reserved_budget_micros)
                SELECT tenant_id, stamp, 1, 1, ? FROM candidate
                ON CONFLICT (tenant_id) DO UPDATE SET
                    window_started_at = CASE WHEN julianday(ai_usage_counters.window_started_at) + candidate.window_seconds / 86400.0 <= julianday(candidate.stamp) THEN candidate.stamp ELSE ai_usage_counters.window_started_at END,
                    request_count = CASE WHEN julianday(ai_usage_counters.window_started_at) + candidate.window_seconds / 86400.0 <= julianday(candidate.stamp) THEN 1 ELSE ai_usage_counters.request_count + 1 END,
                    active_requests = CASE WHEN julianday(ai_usage_counters.window_started_at) + candidate.window_seconds / 86400.0 <= julianday(candidate.stamp) THEN 1 ELSE ai_usage_counters.active_requests + 1 END,
                    reserved_budget_micros = CASE WHEN julianday(ai_usage_counters.window_started_at) + candidate.window_seconds / 86400.0 <= julianday(candidate.stamp) THEN ? ELSE ai_usage_counters.reserved_budget_micros + ? END
                FROM candidate
                WHERE
                    (CASE WHEN julianday(ai_usage_counters.window_started_at) + candidate.window_seconds / 86400.0 <= julianday(candidate.stamp) THEN 1 ELSE ai_usage_counters.request_count + 1 END) <= candidate.requests_per_window
                    AND (CASE WHEN julianday(ai_usage_counters.window_started_at) + candidate.window_seconds / 86400.0 <= julianday(candidate.stamp) THEN 1 ELSE ai_usage_counters.active_requests + 1 END) <= candidate.max_concurrent_requests
                    AND (candidate.budget_micros IS NULL OR (CASE WHEN julianday(ai_usage_counters.window_started_at) + candidate.window_seconds / 86400.0 <= julianday(candidate.stamp) THEN ? ELSE ai_usage_counters.reserved_budget_micros + ? END) <= candidate.budget_micros)
                RETURNING ai_usage_counters.window_started_at, ai_usage_counters.request_count, ai_usage_counters.active_requests, ai_usage_counters.reserved_budget_micros
            )
            SELECT candidate.window_seconds, changed.window_started_at, changed.request_count, changed.active_requests, changed.reserved_budget_micros
            FROM candidate LEFT JOIN changed ON TRUE"#,
        )
        .bind(now)
        .bind(tenant_id.to_string())
        .bind(reserved)
        .bind(reserved)
        .bind(reserved)
        .bind(reserved)
        .bind(reserved)
        .fetch_one(&self.pool)
        .await
        .map_err(|_| AiControlError::Unavailable)?;
        let Some(granted_at) = row.1.as_deref() else {
            let snapshot = self
                .usage(tenant_id)
                .await
                .map_err(|_| AiControlError::Unavailable)?;
            return Err(denial(&controls, &snapshot, now));
        };
        let granted_at = cablepilot_core::ai_control::parse_timestamp(granted_at)
            .map_err(|_| AiControlError::Unavailable)?;
        Ok(AiUsagePermit::new(
            Arc::new(self.clone()),
            tenant_id,
            granted_at,
            reserved_micros,
        ))
    }

    async fn usage(&self, tenant_id: TenantId) -> Result<AiUsageSnapshot, AppError> {
        let controls = self.controls(tenant_id).await?;
        let now = OffsetDateTime::now_utc();
        let row = sqlx::query_as::<_, (String, i64, i64, i64)>(
            "SELECT window_started_at, request_count, active_requests, reserved_budget_micros FROM ai_usage_counters WHERE tenant_id = ?",
        )
        .bind(tenant_id.to_string())
        .fetch_optional(&self.pool)
        .await
        .map_err(crate::db_err)?;
        let stored_start = row
            .as_ref()
            .map(|row| cablepilot_core::ai_control::parse_timestamp(&row.0))
            .transpose()?;
        let started_at = stored_start.unwrap_or(now);
        let expired = stored_start.is_some_and(|start| {
            window_reset(start, controls.window_seconds).is_ok_and(|reset| reset <= now)
        });
        Ok(AiUsageSnapshot {
            window_started_at: if expired { now } else { started_at },
            reset_at: window_reset(
                if expired { now } else { started_at },
                controls.window_seconds,
            )?,
            requests: if expired {
                0
            } else {
                row.as_ref().map_or(0, |row| row.1 as u64)
            },
            active_requests: if expired {
                0
            } else {
                row.as_ref().map_or(0, |row| row.2 as u64)
            },
            spent_micros: if expired {
                0
            } else {
                row.as_ref().map_or(0, |row| row.3 as u64)
            },
        })
    }

    async fn settle(
        &self,
        tenant_id: TenantId,
        window_started_at: OffsetDateTime,
        reserved_micros: u64,
        charged_micros: u64,
    ) -> Result<(), AppError> {
        let reserved = money_to_db(Some(reserved_micros))?.unwrap_or_default();
        let charged = money_to_db(Some(charged_micros))?.unwrap_or_default();
        sqlx::query(
            "UPDATE ai_usage_counters SET active_requests = active_requests - 1, reserved_budget_micros = (reserved_budget_micros - ?) + MAX(0, ? - ?) WHERE tenant_id = ? AND window_started_at = ? AND active_requests > 0",
        )
        .bind(reserved)
        .bind(charged)
        .bind(reserved)
        .bind(tenant_id.to_string())
        .bind(window_started_at)
        .execute(&self.pool)
        .await
        .map_err(crate::db_err)?;
        Ok(())
    }
}
