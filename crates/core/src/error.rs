use crate::ai_control::AiControlError;
use crate::domain::invoice::InvoiceError;
use crate::domain::DomainError;
use thiserror::Error;

/// 业务服务返回的统一错误。服务端把它转换成 HTTP 错误，桌面端直接显示 `to_string()`。
#[derive(Debug, Error)]
pub enum AppError {
    #[error(transparent)]
    Domain(#[from] DomainError),
    #[error(transparent)]
    Invoice(#[from] InvoiceError),
    #[error("找不到：{0}")]
    NotFound(String),
    #[error("数据已被修改或请求重复：{0}")]
    Conflict(String),
    #[error("输入不正确：{0}")]
    Validation(String),
    #[error("没有权限：{0}")]
    Forbidden(String),
    #[error(transparent)]
    AiControl(#[from] AiControlError),
    #[error("数据库错误：{0}")]
    Storage(String),
}

impl AppError {
    /// 稳定的业务错误码，API 与日志使用。
    pub fn code(&self) -> &'static str {
        match self {
            Self::Domain(e) => e.code(),
            Self::Invoice(e) => e.code(),
            Self::NotFound(_) => "NOT_FOUND",
            Self::Conflict(_) => "CONFLICT",
            Self::Validation(_) => "VALIDATION_FAILED",
            Self::Forbidden(_) => "FORBIDDEN",
            Self::AiControl(error) => error.code(),
            Self::Storage(_) => "STORAGE_ERROR",
        }
    }
}
