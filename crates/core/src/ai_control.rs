//! AI 租户用量控制与部署层密钥存储抽象。
//!
//! 限额检查和计数必须由同一个存储实现原子完成；生产存储使用数据库，避免进程内
//! 计数在企业多实例部署中失效。密钥只通过引用解析，不进入本模块的配置或审计 DTO。

use crate::domain::ids::TenantId;
use crate::AppError;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use time::format_description::well_known::Rfc3339;
use time::Duration;
use time::OffsetDateTime;

pub const DEFAULT_AI_REQUESTS_PER_WINDOW: u32 = 120;
pub const DEFAULT_AI_WINDOW_SECONDS: u32 = 60;
pub const DEFAULT_AI_MAX_CONCURRENT: u32 = 4;

/// 租户级公开控制配置。金额使用微货币单位整数；价格为每 1,000 tokens 的微货币单位。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AiTenantControls {
    pub requests_per_window: u32,
    pub window_seconds: u32,
    pub max_concurrent_requests: u32,
    /// None 表示不设预算上限；Some(0) 表示禁止产生 token 费用。
    pub budget_micros: Option<u64>,
    pub input_price_micros_per_1k_tokens: u64,
    pub output_price_micros_per_1k_tokens: u64,
    pub version: i64,
}

impl Default for AiTenantControls {
    fn default() -> Self {
        Self {
            requests_per_window: DEFAULT_AI_REQUESTS_PER_WINDOW,
            window_seconds: DEFAULT_AI_WINDOW_SECONDS,
            max_concurrent_requests: DEFAULT_AI_MAX_CONCURRENT,
            budget_micros: None,
            input_price_micros_per_1k_tokens: 0,
            output_price_micros_per_1k_tokens: 0,
            version: 1,
        }
    }
}

impl AiTenantControls {
    pub fn validate(&self) -> Result<(), AppError> {
        if !(1..=1_000_000).contains(&self.requests_per_window)
            || !(1..=86_400).contains(&self.window_seconds)
            || !(1..=1_024).contains(&self.max_concurrent_requests)
            || self.input_price_micros_per_1k_tokens > 1_000_000_000
            || self.output_price_micros_per_1k_tokens > 1_000_000_000
            || self
                .budget_micros
                .is_some_and(|budget| budget > i64::MAX as u64)
        {
            return Err(AppError::Validation(
                "AI 速率、并发或预算配置超出范围".into(),
            ));
        }
        Ok(())
    }

    pub fn estimated_cost_micros(&self, input_chars: usize, max_output_tokens: u32) -> u64 {
        // 字符数除以四是保守的粗估；实际结算以 Provider 返回的 token 用量为准。
        let input_tokens = (input_chars as u64).saturating_add(3) / 4;
        token_cost(input_tokens, self.input_price_micros_per_1k_tokens).saturating_add(token_cost(
            u64::from(max_output_tokens),
            self.output_price_micros_per_1k_tokens,
        ))
    }
}

fn token_cost(tokens: u64, price_micros_per_1k: u64) -> u64 {
    tokens
        .saturating_mul(price_micros_per_1k)
        .saturating_add(999)
        / 1_000
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AiControlsUpdate {
    pub expected_version: i64,
    #[serde(flatten)]
    pub limits: AiTenantLimits,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AiTenantLimits {
    pub requests_per_window: u32,
    pub window_seconds: u32,
    pub max_concurrent_requests: u32,
    pub budget_micros: Option<u64>,
    pub input_price_micros_per_1k_tokens: u64,
    pub output_price_micros_per_1k_tokens: u64,
}

impl AiTenantLimits {
    pub fn validate(&self) -> Result<(), AppError> {
        AiTenantControls {
            requests_per_window: self.requests_per_window,
            window_seconds: self.window_seconds,
            max_concurrent_requests: self.max_concurrent_requests,
            budget_micros: self.budget_micros,
            input_price_micros_per_1k_tokens: self.input_price_micros_per_1k_tokens,
            output_price_micros_per_1k_tokens: self.output_price_micros_per_1k_tokens,
            version: 1,
        }
        .validate()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AiUsageSnapshot {
    pub window_started_at: OffsetDateTime,
    pub reset_at: OffsetDateTime,
    pub requests: u64,
    pub active_requests: u64,
    pub spent_micros: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AiControlError {
    RateLimited { retry_after_seconds: u64 },
    ConcurrencyLimited { retry_after_seconds: u64 },
    BudgetExceeded,
    Unavailable,
}

impl AiControlError {
    pub fn code(self) -> &'static str {
        match self {
            Self::RateLimited { .. } => "AI_RATE_LIMITED",
            Self::ConcurrencyLimited { .. } => "AI_CONCURRENCY_LIMITED",
            Self::BudgetExceeded => "AI_BUDGET_EXCEEDED",
            Self::Unavailable => "AI_CONTROL_UNAVAILABLE",
        }
    }

    pub fn retry_after_seconds(self) -> Option<u64> {
        match self {
            Self::RateLimited {
                retry_after_seconds,
            }
            | Self::ConcurrencyLimited {
                retry_after_seconds,
            } => Some(retry_after_seconds),
            Self::BudgetExceeded | Self::Unavailable => None,
        }
    }
}

impl std::fmt::Display for AiControlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RateLimited {
                retry_after_seconds,
            } => {
                write!(f, "AI 租户速率超限，请在 {retry_after_seconds} 秒后重试")
            }
            Self::ConcurrencyLimited {
                retry_after_seconds,
            } => {
                write!(f, "AI 租户并发超限，请在 {retry_after_seconds} 秒后重试")
            }
            Self::BudgetExceeded => write!(f, "AI 租户预算已用完"),
            Self::Unavailable => write!(f, "AI 用量控制暂不可用，请稍后重试"),
        }
    }
}

impl std::error::Error for AiControlError {}

/// 部署层安全密钥存储。实现不得记录密钥或把密钥写入普通配置文件/业务数据库。
#[async_trait]
pub trait SecretStore: Send + Sync {
    /// reference 是配置中的环境变量名或部署层密钥标识，不是密钥本身。
    async fn get(&self, reference: &str) -> Result<Option<String>, AppError>;
    fn backend(&self) -> &'static str;
}

/// 默认部署存储：沿用现有进程环境注入，不虚构平台密钥链，也不落盘。
#[derive(Debug, Default)]
pub struct EnvironmentSecretStore;

#[async_trait]
impl SecretStore for EnvironmentSecretStore {
    async fn get(&self, reference: &str) -> Result<Option<String>, AppError> {
        if reference.is_empty()
            || reference.len() > 128
            || !reference
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        {
            return Err(AppError::Validation("AI 密钥存储引用不合法".into()));
        }
        std::env::var(reference)
            .map(Some)
            .or_else(|error| match error {
                std::env::VarError::NotPresent => Ok(None),
                std::env::VarError::NotUnicode(_) => Err(AppError::Validation(
                    "AI 密钥存储引用不是有效 Unicode 环境变量名".into(),
                )),
            })
    }

    fn backend(&self) -> &'static str {
        "environment"
    }
}

#[async_trait]
pub trait AiUsageStore: Send + Sync {
    async fn controls(&self, tenant_id: TenantId) -> Result<AiTenantControls, AppError>;
    async fn update_controls(
        &self,
        tenant_id: TenantId,
        update: AiControlsUpdate,
    ) -> Result<AiTenantControls, AppError>;
    /// 单条原子操作完成周期重置、限额检查、请求/并发/预算预留。
    async fn acquire(
        &self,
        tenant_id: TenantId,
        reserved_micros: u64,
    ) -> Result<AiUsagePermit, AiControlError>;
    async fn usage(&self, tenant_id: TenantId) -> Result<AiUsageSnapshot, AppError>;
    /// 释放并发位并按实际费用结算；失败请求可保守地保留全部预留。
    async fn settle(
        &self,
        tenant_id: TenantId,
        window_started_at: OffsetDateTime,
        reserved_micros: u64,
        charged_micros: u64,
    ) -> Result<(), AppError>;
}

/// 未显式结算时保守释放：不泄露并发槽位，也不把未知 Provider 费用当成零。
pub struct AiUsagePermit {
    store: Arc<dyn AiUsageStore>,
    tenant_id: TenantId,
    window_started_at: OffsetDateTime,
    reserved_micros: u64,
    finished: bool,
}

impl AiUsagePermit {
    pub fn new(
        store: Arc<dyn AiUsageStore>,
        tenant_id: TenantId,
        window_started_at: OffsetDateTime,
        reserved_micros: u64,
    ) -> Self {
        Self {
            store,
            tenant_id,
            window_started_at,
            reserved_micros,
            finished: false,
        }
    }

    pub async fn settle(mut self, charged_micros: u64) -> Result<(), AppError> {
        let result = self
            .store
            .settle(
                self.tenant_id,
                self.window_started_at,
                self.reserved_micros,
                charged_micros,
            )
            .await;
        self.finished = true;
        result
    }
}

impl Drop for AiUsagePermit {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let store = self.store.clone();
        let tenant_id = self.tenant_id;
        let window_started_at = self.window_started_at;
        let reserved = self.reserved_micros;
        tokio::spawn(async move {
            if let Err(error) = store
                .settle(tenant_id, window_started_at, reserved, reserved)
                .await
            {
                tracing::error!(error = %error, "AI usage permit settlement failed");
            }
        });
    }
}

pub fn retry_after(now: OffsetDateTime, reset_at: OffsetDateTime) -> u64 {
    (reset_at - now).whole_seconds().clamp(0, 86_400) as u64
}

pub fn parse_timestamp(value: &str) -> Result<OffsetDateTime, AppError> {
    OffsetDateTime::parse(value, &Rfc3339)
        .map_err(|error| AppError::Storage(format!("AI 用量时间戳不合法：{error}")))
}

pub fn window_reset(
    started_at: OffsetDateTime,
    window_seconds: u32,
) -> Result<OffsetDateTime, AppError> {
    started_at
        .checked_add(Duration::seconds(i64::from(window_seconds)))
        .ok_or_else(|| AppError::Storage("AI 用量重置时间溢出".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cost_estimate_rounds_up_and_does_not_overflow() {
        let controls = AiTenantControls {
            input_price_micros_per_1k_tokens: 3,
            output_price_micros_per_1k_tokens: 7,
            ..AiTenantControls::default()
        };
        assert_eq!(controls.estimated_cost_micros(1, 1), 2);
        let input_tokens = (usize::MAX as u64).saturating_add(3) / 4;
        let expected = ((u128::from(input_tokens) * 3 + 999) / 1_000
            + (u128::from(u32::MAX) * 7 + 999) / 1_000) as u64;
        assert_eq!(
            controls.estimated_cost_micros(usize::MAX, u32::MAX),
            expected
        );
    }

    #[test]
    fn invalid_limits_are_rejected() {
        let mut limits = AiTenantLimits {
            requests_per_window: 1,
            window_seconds: 60,
            max_concurrent_requests: 1,
            budget_micros: Some(0),
            input_price_micros_per_1k_tokens: 0,
            output_price_micros_per_1k_tokens: 0,
        };
        assert!(limits.validate().is_ok());
        limits.window_seconds = 0;
        assert!(limits.validate().is_err());
    }
}
