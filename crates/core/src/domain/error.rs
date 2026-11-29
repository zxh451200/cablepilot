use thiserror::Error;

/// 领域规则失败。`code()` 对应 API 错误结构中的业务 code。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DomainError {
    #[error("数值必须大于 0：{field}")]
    NotPositive { field: &'static str },
    #[error("数值不能为负：{field}")]
    Negative { field: &'static str },
    #[error("精度超出允许的 {scale} 位小数：{field}")]
    PrecisionExceeded { field: &'static str, scale: u32 },
    #[error("盘号 {reel_code} 可用长度不足：需要 {required} m，可用 {available} m")]
    ReelLengthInsufficient {
        reel_code: String,
        required: String,
        available: String,
    },
    #[error("盘号 {reel_code} 当前状态 {status} 不允许此操作")]
    ReelNotUsable { reel_code: String, status: String },
    #[error("盘号 {reel_code} 质量状态 {quality} 不允许出库")]
    ReelQualityBlocked { reel_code: String, quality: String },
    #[error("库存不足：可用 {available}，需要 {required}")]
    StockInsufficient { available: String, required: String },
    #[error("实切长度与计划长度偏差 {deviation} m，超出公差 {tolerance} m，需复核")]
    ToleranceExceeded {
        deviation: String,
        tolerance: String,
    },
    #[error("余额投影违反不变量：{0}")]
    BalanceInvariant(String),
    #[error("附件校验失败：{0}")]
    AttachmentValidation(String),
}

impl DomainError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotPositive { .. } | Self::Negative { .. } => "VALUE_OUT_OF_RANGE",
            Self::PrecisionExceeded { .. } => "PRECISION_EXCEEDED",
            Self::ReelLengthInsufficient { .. } | Self::StockInsufficient { .. } => {
                "STOCK_INSUFFICIENT"
            }
            Self::ReelNotUsable { .. } => "REEL_NOT_USABLE",
            Self::ReelQualityBlocked { .. } => "REEL_QUALITY_BLOCKED",
            Self::ToleranceExceeded { .. } => "CUT_TOLERANCE_EXCEEDED",
            Self::BalanceInvariant(_) => "BALANCE_INVARIANT",
            Self::AttachmentValidation(_) => "ATTACHMENT_VALIDATION_FAILED",
        }
    }
}
