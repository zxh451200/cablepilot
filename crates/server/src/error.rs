//! 统一错误响应（RFC 9457 Problem Details 风格，规格 25.2）。

use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use cablepilot_core::ai_control::AiControlError;
use cablepilot_core::domain::invoice::InvoiceError;
use cablepilot_core::domain::DomainError;
use cablepilot_core::AppError;
use serde_json::json;

#[derive(Debug)]
pub struct ApiError {
    pub(crate) status: StatusCode,
    code: &'static str,
    detail: String,
    retry_after_seconds: Option<u64>,
}

impl ApiError {
    pub fn unauthorized() -> Self {
        Self {
            status: StatusCode::UNAUTHORIZED,
            code: "UNAUTHORIZED",
            detail: "缺少或错误的访问令牌".into(),
            retry_after_seconds: None,
        }
    }

    pub fn bad_request(detail: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            code: "BAD_REQUEST",
            detail: detail.into(),
            retry_after_seconds: None,
        }
    }

    pub fn payload_too_large(detail: impl Into<String>) -> Self {
        Self {
            status: StatusCode::PAYLOAD_TOO_LARGE,
            code: "PAYLOAD_TOO_LARGE",
            detail: detail.into(),
            retry_after_seconds: None,
        }
    }
}

/// 领域规则错误按业务错误返回（一般是 409）。
impl From<DomainError> for ApiError {
    fn from(e: DomainError) -> ApiError {
        ApiError::from(AppError::Domain(e))
    }
}

impl From<AppError> for ApiError {
    fn from(e: AppError) -> Self {
        // core 的 AuthContext::require 用 Validation 承载授权失败；在 HTTP 边界按
        // 权限不足返回 403，普通业务输入校验仍保持 422。
        if let AppError::Validation(detail) = &e {
            if detail.starts_with("没有权限：") {
                return Self {
                    status: StatusCode::FORBIDDEN,
                    code: "FORBIDDEN",
                    detail: detail.clone(),
                    retry_after_seconds: None,
                };
            }
        }

        let status = match &e {
            AppError::NotFound(_) => StatusCode::NOT_FOUND,
            AppError::Conflict(_) => StatusCode::CONFLICT,
            AppError::Validation(_) => StatusCode::UNPROCESSABLE_ENTITY,
            AppError::Forbidden(_) => StatusCode::FORBIDDEN,
            AppError::Domain(
                DomainError::NotPositive { .. }
                | DomainError::Negative { .. }
                | DomainError::PrecisionExceeded { .. },
            ) => StatusCode::UNPROCESSABLE_ENTITY,
            AppError::Domain(DomainError::BalanceInvariant(_)) => StatusCode::INTERNAL_SERVER_ERROR,
            AppError::Domain(_) => StatusCode::CONFLICT,
            AppError::Invoice(
                InvoiceError::Validation { .. }
                | InvoiceError::AmountMismatch { .. }
                | InvoiceError::CurrencyMismatch { .. }
                | InvoiceError::AmountOutOfRange { .. }
                | InvoiceError::CreditLimitExceeded { .. }
                | InvoiceError::ScopeMismatch { .. },
            ) => StatusCode::UNPROCESSABLE_ENTITY,
            AppError::Invoice(_) => StatusCode::CONFLICT,
            AppError::AiControl(
                AiControlError::RateLimited { .. }
                | AiControlError::ConcurrencyLimited { .. }
                | AiControlError::BudgetExceeded,
            ) => StatusCode::TOO_MANY_REQUESTS,
            AppError::AiControl(AiControlError::Unavailable) => StatusCode::SERVICE_UNAVAILABLE,
            AppError::Storage(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        let retry_after_seconds = match &e {
            AppError::AiControl(error) => error.retry_after_seconds(),
            _ => None,
        };
        // 数据库错误的细节只写日志，不返回给客户端。
        let detail = if status == StatusCode::INTERNAL_SERVER_ERROR {
            tracing::error!(error = %e, "storage error");
            "服务器内部错误".to_string()
        } else {
            e.to_string()
        };
        Self {
            status,
            code: e.code(),
            detail,
            retry_after_seconds,
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let title = self.status.canonical_reason().unwrap_or("Error");
        let body = json!({
            "type": format!("https://cablepilot.example/problems/{}", self.code.to_lowercase().replace('_', "-")),
            "title": title,
            "status": self.status.as_u16(),
            "detail": self.detail,
            "code": self.code,
        });
        let mut response = (
            self.status,
            [("content-type", "application/problem+json")],
            Json(body),
        )
            .into_response();
        if let Some(seconds) = self.retry_after_seconds {
            response.headers_mut().insert(
                header::RETRY_AFTER,
                HeaderValue::from_str(&seconds.to_string())
                    .expect("numeric Retry-After value is valid"),
            );
        }
        response
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_denial_maps_to_forbidden() {
        let error: ApiError =
            AppError::Validation("没有权限：finance.view（需要管理员分配角色）".into()).into();

        assert_eq!(error.status, StatusCode::FORBIDDEN);
        assert_eq!(error.code, "FORBIDDEN");
    }

    #[test]
    fn typed_permission_error_maps_to_forbidden() {
        let error: ApiError = AppError::Forbidden("sales.order.manage".into()).into();
        assert_eq!(error.status, StatusCode::FORBIDDEN);
        assert_eq!(error.code, "FORBIDDEN");
    }

    #[test]
    fn ordinary_validation_still_maps_to_unprocessable_entity() {
        let error: ApiError = AppError::Validation("收付款金额必须大于 0".into()).into();

        assert_eq!(error.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(error.code, "VALIDATION_FAILED");
    }

    #[test]
    fn numeric_domain_validation_maps_to_unprocessable_entity() {
        for error in [
            DomainError::NotPositive { field: "quantity" },
            DomainError::Negative { field: "quantity" },
            DomainError::PrecisionExceeded {
                field: "quantity",
                scale: 6,
            },
        ] {
            let response: ApiError = error.into();
            assert_eq!(response.status, StatusCode::UNPROCESSABLE_ENTITY);
        }
    }

    #[test]
    fn stock_and_invariant_domain_errors_keep_conflict_or_server_status() {
        let stock: ApiError = DomainError::StockInsufficient {
            available: "1".into(),
            required: "2".into(),
        }
        .into();
        assert_eq!(stock.status, StatusCode::CONFLICT);

        let invariant: ApiError = DomainError::BalanceInvariant("mismatch".into()).into();
        assert_eq!(invariant.status, StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[test]
    fn ai_control_errors_keep_codes_and_retry_headers() {
        let limited: ApiError = AppError::AiControl(AiControlError::RateLimited {
            retry_after_seconds: 12,
        })
        .into();
        assert_eq!(limited.status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(limited.code, "AI_RATE_LIMITED");
        assert_eq!(limited.retry_after_seconds, Some(12));

        let unavailable: ApiError = AppError::AiControl(AiControlError::Unavailable).into();
        assert_eq!(unavailable.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(unavailable.retry_after_seconds, None);
    }
}
