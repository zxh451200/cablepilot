//! 认证与授权（规格 11.1、25.1、26）。
//!
//! 每个请求的 `Authorization: Bearer <令牌>` 有两种来源：
//! 1. 登录会话令牌（`POST /auth/login` 签发，存 user_sessions）；
//! 2. 部署时配置的引导令牌（`CABLEPILOT_API_TOKEN`，等同 admin，用于首次配对和建用户）。
//!
//! 中间件把令牌解析成 `AuthContext` 放进请求扩展；每个路由用
//! `auth.require(permission::…)` 声明自己的权限点。

use crate::error::ApiError;
use crate::state::AppState;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::HeaderMap;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Extension;
use cablepilot_core::domain::identity::AuthContext;
use cablepilot_core::AppError;

/// 从请求头取 `Bearer <令牌>` 里的令牌。
fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let value = headers
        .get(axum::http::header::AUTHORIZATION)?
        .to_str()
        .ok()?;
    let (scheme, token) = value.split_once(' ')?;
    if scheme.eq_ignore_ascii_case("bearer") && !token.trim().is_empty() {
        Some(token.trim())
    } else {
        None
    }
}

/// 常数时间比较，避免逐字节早退泄露令牌前缀。
fn constant_time_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter()
        .zip(b.iter())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

/// 认证中间件：解析会话 / 引导令牌，成功后把 AuthContext 放进请求扩展。
pub async fn auth_middleware(
    State(state): State<AppState>,
    headers: HeaderMap,
    mut request: Request<Body>,
    next: Next,
) -> Response {
    let Some(token) = bearer_token(&headers) else {
        return ApiError::unauthorized().into_response();
    };

    // 1. 登录会话。仅用户会话携带可撤销的会话凭据；bootstrap token 不进入用户会话表。
    match state.identity.authenticate(token).await {
        Ok(Some(context)) => {
            if let Err(error) = require_current_tenant(&context, &state) {
                return error.into_response();
            }
            request.extensions_mut().insert(context);
            request
                .extensions_mut()
                .insert(SessionToken(token.to_string()));
            return next.run(request).await;
        }
        Ok(None) => {}
        Err(error) => return ApiError::from(error).into_response(),
    }

    // 2. 引导令牌：等同 admin（用于首次配对、创建第一个用户）。
    let is_bootstrap = state
        .bootstrap_token
        .as_ref()
        .map(|expected| constant_time_eq(token, expected))
        .unwrap_or(false);
    if is_bootstrap {
        let context = state.bootstrap_context.clone();
        if let Err(error) = require_current_tenant(&context, &state) {
            return error.into_response();
        }
        request.extensions_mut().insert(context);
        return next.run(request).await;
    }

    ApiError::unauthorized().into_response()
}

fn require_current_tenant(context: &AuthContext, state: &AppState) -> Result<(), ApiError> {
    if context.tenant_id != state.company.tenant_id {
        return Err(AppError::Forbidden("会话租户与当前企业不匹配".into()).into());
    }
    Ok(())
}

/// 写请求必须带 `Idempotency-Key`，重复提交返回第一次的结果。
pub fn idempotency_key(headers: &HeaderMap) -> Result<String, ApiError> {
    let value = headers.get("idempotency-key");
    if value.is_none() {
        return Err(ApiError::bad_request(
            "写请求必须带 Idempotency-Key 请求头（不超过 200 字符）",
        ));
    }
    let text = match value.unwrap().to_str() {
        Ok(text) => text.trim().to_string(),
        Err(_) => return Err(ApiError::bad_request("Idempotency-Key 不是合法文本")),
    };
    if text.is_empty() || text.chars().count() > 200 {
        return Err(ApiError::bad_request(
            "Idempotency-Key 不能为空且不超过 200 字符",
        ));
    }
    Ok(text)
}

/// 给路由用的认证扩展提取器（中间件已把上下文放进请求扩展）。
pub type Auth = Extension<AuthContext>;

/// 已通过验证的用户会话原始令牌，仅存在于请求扩展中，用于当前会话撤销。
/// bootstrap token 不会插入此扩展，因而不会被误当成用户会话。
#[derive(Clone)]
pub(crate) struct SessionToken(pub String);

impl SessionToken {
    pub(crate) fn value(&self) -> &str {
        &self.0
    }
}

pub(crate) type CurrentSession = Extension<SessionToken>;
