use crate::domain::ids::{new_id, DocumentId, OrganizationId, TenantId, UserId};
use crate::AppError;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundJobStatus {
    Queued,
    Running,
    CancelRequested,
    WaitingInput,
    Succeeded,
    Failed,
    Cancelled,
}

impl BackgroundJobStatus {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::CancelRequested => "cancel_requested",
            Self::WaitingInput => "waiting_input",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "queued" => Some(Self::Queued),
            "running" => Some(Self::Running),
            "cancel_requested" => Some(Self::CancelRequested),
            "waiting_input" => Some(Self::WaitingInput),
            "succeeded" => Some(Self::Succeeded),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Cancelled)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackgroundJob {
    pub id: DocumentId,
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub kind: String,
    pub status: BackgroundJobStatus,
    pub input: serde_json::Value,
    pub progress: serde_json::Value,
    pub result: serde_json::Value,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    pub created_by: UserId,
    pub version: i64,
    pub attempts: i64,
    pub max_attempts: i64,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub next_run_at: Option<OffsetDateTime>,
    pub timeout_seconds: i64,
    #[serde(skip)]
    pub timeout_at: Option<OffsetDateTime>,
    pub cancel_requested: bool,
    #[serde(skip)]
    pub lease_token: Option<uuid::Uuid>,
    #[serde(skip)]
    pub lease_until: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub started_at: Option<OffsetDateTime>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub finished_at: Option<OffsetDateTime>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BackgroundJobHealth {
    pub id: DocumentId,
    pub kind: String,
    pub error_code: Option<String>,
    pub attempts: i64,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub finished_at: Option<OffsetDateTime>,
}

#[derive(Debug, Clone)]
pub struct BackgroundJobLease {
    pub job: BackgroundJob,
    pub lease_token: uuid::Uuid,
    pub lease_until: OffsetDateTime,
}

impl BackgroundJob {
    pub fn queued(
        tenant_id: TenantId,
        organization_id: OrganizationId,
        created_by: UserId,
        kind: String,
        input: serde_json::Value,
        max_attempts: i64,
        timeout_seconds: i64,
        next_run_at: Option<OffsetDateTime>,
    ) -> Result<Self, AppError> {
        if kind.trim().is_empty() || kind.chars().count() > 80 {
            return Err(AppError::Validation("任务类型需为 1–80 个字符".into()));
        }
        if !(1..=20).contains(&max_attempts) {
            return Err(AppError::Validation("任务最大尝试次数需为 1–20".into()));
        }
        if !(1..=86_400).contains(&timeout_seconds) {
            return Err(AppError::Validation("任务超时需为 1–86400 秒".into()));
        }
        let now = OffsetDateTime::now_utc();
        Ok(Self {
            id: new_id(),
            tenant_id,
            organization_id,
            kind: kind.trim().to_string(),
            status: BackgroundJobStatus::Queued,
            input,
            progress: serde_json::json!({}),
            result: serde_json::json!({}),
            error_code: None,
            error_message: None,
            created_by,
            version: 1,
            attempts: 0,
            max_attempts,
            next_run_at,
            timeout_seconds,
            timeout_at: None,
            cancel_requested: false,
            lease_token: None,
            lease_until: None,
            created_at: now,
            updated_at: now,
            started_at: None,
            finished_at: None,
        })
    }

    pub fn begin(&mut self) -> Result<(), AppError> {
        if self.status != BackgroundJobStatus::Queued || self.attempts >= self.max_attempts {
            return Err(AppError::Conflict("任务当前不能开始".into()));
        }
        self.status = BackgroundJobStatus::Running;
        self.attempts += 1;
        self.started_at.get_or_insert_with(OffsetDateTime::now_utc);
        self.error_code = None;
        self.error_message = None;
        self.bump()
    }

    pub fn wait_for_input(&mut self) -> Result<(), AppError> {
        if !matches!(
            self.status,
            BackgroundJobStatus::Running | BackgroundJobStatus::Queued
        ) {
            return Err(AppError::Conflict("任务当前不能等待输入".into()));
        }
        self.status = BackgroundJobStatus::WaitingInput;
        self.bump()
    }

    pub fn request_cancel(&mut self) -> Result<(), AppError> {
        if self.status.is_terminal() {
            return Err(AppError::Conflict("任务已经结束，不能取消".into()));
        }
        if self.status == BackgroundJobStatus::CancelRequested {
            return Ok(());
        }
        self.status = BackgroundJobStatus::CancelRequested;
        self.cancel_requested = true;
        self.bump()
    }

    pub fn finish_cancel(&mut self) -> Result<(), AppError> {
        if self.status != BackgroundJobStatus::CancelRequested {
            return Err(AppError::Conflict("任务未请求取消".into()));
        }
        self.status = BackgroundJobStatus::Cancelled;
        self.finished_at = Some(OffsetDateTime::now_utc());
        self.bump()
    }

    pub fn succeed(&mut self, result: serde_json::Value) -> Result<(), AppError> {
        if self.status != BackgroundJobStatus::Running {
            return Err(AppError::Conflict("任务当前不能完成".into()));
        }
        self.status = BackgroundJobStatus::Succeeded;
        self.result = result;
        self.finished_at = Some(OffsetDateTime::now_utc());
        self.bump()
    }

    pub fn fail(&mut self, code: &str, message: &str, retryable: bool) -> Result<(), AppError> {
        if self.status.is_terminal() {
            return Err(AppError::Conflict("任务已经结束".into()));
        }
        self.status = BackgroundJobStatus::Failed;
        self.error_code = Some(code.to_string());
        self.error_message = Some(message.to_string());
        self.finished_at = Some(OffsetDateTime::now_utc());
        self.next_run_at =
            (retryable && self.attempts < self.max_attempts).then(OffsetDateTime::now_utc);
        self.bump()
    }

    pub fn retry(&mut self) -> Result<(), AppError> {
        if self.status != BackgroundJobStatus::Failed
            || self.next_run_at.is_none()
            || self.attempts >= self.max_attempts
        {
            return Err(AppError::Conflict("该任务不能重试".into()));
        }
        self.status = BackgroundJobStatus::Queued;
        self.error_code = None;
        self.error_message = None;
        self.finished_at = None;
        self.cancel_requested = false;
        self.bump()
    }

    pub fn recover(
        &mut self,
        now: OffsetDateTime,
        retry_at: OffsetDateTime,
    ) -> Result<(), AppError> {
        if !matches!(
            self.status,
            BackgroundJobStatus::Running | BackgroundJobStatus::CancelRequested
        ) {
            return Err(AppError::Conflict("任务当前不需要恢复".into()));
        }
        if self.cancel_requested {
            return self.finish_cancel();
        }
        if self.attempts >= self.max_attempts {
            self.fail("ATTEMPTS_EXHAUSTED", "后台任务已达到最大尝试次数", false)?;
            self.next_run_at = None;
        } else if self.timeout_at.is_some_and(|deadline| deadline <= now) {
            self.fail("TIMEOUT", "任务执行超时", true)?;
            self.next_run_at = (self.attempts < self.max_attempts).then_some(retry_at);
        } else {
            self.status = BackgroundJobStatus::Queued;
            self.next_run_at = Some(now);
            self.finished_at = None;
        }
        self.bump()
    }

    pub fn set_progress(&mut self, progress: serde_json::Value) -> Result<(), AppError> {
        if self.status.is_terminal() {
            return Err(AppError::Conflict("任务已经结束，不能更新进度".into()));
        }
        self.progress = progress;
        self.bump()
    }

    fn bump(&mut self) -> Result<(), AppError> {
        self.version += 1;
        self.updated_at = OffsetDateTime::now_utc();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job() -> BackgroundJob {
        BackgroundJob::queued(
            TenantId::new_v4(),
            OrganizationId::new_v4(),
            UserId::new_v4(),
            "report.export".into(),
            serde_json::json!({"format": "csv"}),
            3,
            60,
            None,
        )
        .unwrap()
    }

    #[test]
    fn cancellation_is_cooperative_and_terminal() {
        let mut job = job();
        job.begin().unwrap();
        job.request_cancel().unwrap();
        job.request_cancel().unwrap();
        job.finish_cancel().unwrap();
        assert!(job.status.is_terminal());
        assert!(job.finish_cancel().is_err());
        assert!(job.succeed(serde_json::json!({})).is_err());
    }

    #[test]
    fn recovery_stops_when_attempt_budget_is_exhausted() {
        let mut job = job();
        job.max_attempts = 1;
        job.begin().unwrap();
        let now = OffsetDateTime::now_utc();
        job.recover(now, now).unwrap();
        assert_eq!(job.status, BackgroundJobStatus::Failed);
        assert_eq!(job.error_code.as_deref(), Some("ATTEMPTS_EXHAUSTED"));
        assert!(job.next_run_at.is_none());
        assert!(job.retry().is_err());
    }

    #[test]
    fn retries_are_bounded() {
        let mut job = job();
        for _ in 0..3 {
            job.begin().unwrap();
            job.fail("TIMEOUT", "timeout", true).unwrap();
            if job.attempts < job.max_attempts {
                job.retry().unwrap();
            }
        }
        assert!(job.next_run_at.is_none());
        assert!(job.retry().is_err());
    }
}
