//! 登录、当前会话与用户管理（规格 11.1、26）。
//!
//! `POST /auth/login` 是唯一免认证路由；其余路由由 auth_middleware 保护。
//! 管理写接口带 expected_version，服务层在锁内校验并原子写审计。

use crate::auth::{idempotency_key, Auth, CurrentSession};
use crate::error::ApiError;
use crate::state::AppState;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::Json;
use cablepilot_core::domain::identity::{
    permission, AuthorizationPolicy, AuthorizationSettings, ManagedUser, NewRole, NewUser, Role,
    RoleUpdate, SessionInfo, UserStatus, AUTHORIZATION_RESOURCES, SENSITIVE_FIELDS,
};
use cablepilot_core::domain::ids::{RoleId, UserId};
use serde::Deserialize;
use uuid::Uuid;

#[derive(Deserialize)]
pub struct LoginRequest {
    login_name: String,
    password: String,
}

#[derive(serde::Serialize)]
pub struct LoginResponse {
    pub token: String,
    pub display_name: String,
    pub permissions: Vec<String>,
}

/// POST /api/v1/auth/login —— 用户名密码登录，返回会话令牌。
pub async fn login(
    State(s): State<AppState>,
    Json(req): Json<LoginRequest>,
) -> Result<Json<LoginResponse>, ApiError> {
    let (token, context) = s
        .identity
        .login(s.company.tenant_id, &req.login_name, &req.password)
        .await?;
    Ok(Json(LoginResponse {
        token,
        display_name: context.display_name,
        permissions: context.permissions,
    }))
}

/// GET /api/v1/auth/me —— 当前登录者与权限（桌面端启动时校验会话用）。
/// 中间件每请求从数据库重算用户状态和角色权限；bootstrap 保持无状态语义。
pub async fn me(auth: Auth) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "tenant_id": auth.tenant_id,
        "user_id": auth.user_id,
        "display_name": auth.display_name,
        "permissions": auth.permissions,
        "reel_asset_amounts_redacted": !auth.allows_field("finance.amount"),
    }))
}

/// POST /api/v1/auth/logout —— 撤销当前用户会话。
pub async fn logout(
    State(s): State<AppState>,
    auth: Auth,
    session: Option<CurrentSession>,
) -> Result<Json<SessionInfo>, ApiError> {
    let session = session
        .ok_or_else(|| ApiError::bad_request("引导令牌不是用户会话，不能通过用户会话接口撤销"))?;
    let session = s
        .identity
        .revoke_current_session(auth.tenant_id, session.0.value())
        .await?;
    Ok(Json(session))
}

/// GET /api/v1/roles —— 角色目录（建用户时选择角色）。
pub async fn list_roles(
    State(s): State<AppState>,
    auth: Auth,
) -> Result<Json<Vec<Role>>, ApiError> {
    auth.require(permission::ADMIN_MANAGE)?;
    Ok(Json(s.identity.roles(s.company.tenant_id).await?))
}

/// GET /api/v1/roles/{id} —— 角色资料、权限和乐观锁版本。
pub async fn get_role(
    State(s): State<AppState>,
    auth: Auth,
    Path(role_id): Path<RoleId>,
) -> Result<Json<Role>, ApiError> {
    auth.require(permission::ADMIN_MANAGE)?;
    Ok(Json(
        s.identity.get_role(s.company.tenant_id, role_id).await?,
    ))
}

#[derive(Deserialize)]
pub struct CreateRoleRequest {
    role_code: String,
    role_name: String,
    permissions: Vec<String>,
}

/// POST /api/v1/roles —— 新建自定义角色。
pub async fn create_role(
    State(s): State<AppState>,
    auth: Auth,
    headers: HeaderMap,
    Json(req): Json<CreateRoleRequest>,
) -> Result<Json<Role>, ApiError> {
    auth.require(permission::ADMIN_MANAGE)?;
    let role = s
        .identity
        .create_role(
            s.company.tenant_id,
            auth.user_id,
            NewRole {
                role_code: req.role_code,
                role_name: req.role_name,
                permissions: req.permissions,
            },
            &idempotency_key(&headers)?,
        )
        .await?;
    Ok(Json(role))
}

#[derive(Deserialize)]
pub struct UpdateRoleRequest {
    role_name: String,
    permissions: Vec<String>,
    expected_version: i64,
}

/// PUT /api/v1/roles/{id} —— 修改自定义角色；权限变化原子撤销受影响用户旧会话。
pub async fn update_role(
    State(s): State<AppState>,
    auth: Auth,
    Path(role_id): Path<RoleId>,
    headers: HeaderMap,
    Json(req): Json<UpdateRoleRequest>,
) -> Result<Json<Role>, ApiError> {
    auth.require(permission::ADMIN_MANAGE)?;
    let role = s
        .identity
        .update_role(
            s.company.tenant_id,
            auth.user_id,
            role_id,
            RoleUpdate {
                role_name: req.role_name,
                permissions: req.permissions,
            },
            req.expected_version,
            &idempotency_key(&headers)?,
        )
        .await?;
    Ok(Json(role))
}

#[derive(Deserialize)]
pub struct DeleteRoleRequest {
    expected_version: i64,
}

/// DELETE /api/v1/roles/{id} —— 软删除未分配的自定义角色，保留审计引用。
pub async fn delete_role(
    State(s): State<AppState>,
    auth: Auth,
    Path(role_id): Path<RoleId>,
    headers: HeaderMap,
    Json(req): Json<DeleteRoleRequest>,
) -> Result<Json<Role>, ApiError> {
    auth.require(permission::ADMIN_MANAGE)?;
    let role = s
        .identity
        .delete_role(
            s.company.tenant_id,
            auth.user_id,
            role_id,
            req.expected_version,
            &idempotency_key(&headers)?,
        )
        .await?;
    Ok(Json(role))
}

/// GET /api/v1/roles/{id}/audit —— 角色生命周期审计（含软删除）。
pub async fn role_audit(
    State(s): State<AppState>,
    auth: Auth,
    Path(role_id): Path<RoleId>,
) -> Result<Json<Vec<cablepilot_core::repository::AuditEvent>>, ApiError> {
    auth.require(permission::ADMIN_MANAGE)?;
    Ok(Json(
        s.identity.role_audit(s.company.tenant_id, role_id).await?,
    ))
}

#[derive(serde::Serialize)]
pub struct AuthorizationCatalog {
    pub resources: &'static [&'static str],
    pub fields: &'static [&'static str],
    pub scope_types: &'static [&'static str],
}

/// GET /api/v1/authorization/catalog —— 管理端固定授权目录，禁止页面自造权限标识。
pub async fn authorization_catalog(auth: Auth) -> Result<Json<AuthorizationCatalog>, ApiError> {
    auth.require(permission::ADMIN_MANAGE)?;
    Ok(Json(AuthorizationCatalog {
        resources: AUTHORIZATION_RESOURCES,
        fields: SENSITIVE_FIELDS,
        scope_types: &[
            "tenant",
            "organization",
            "warehouse",
            "owner",
            "team",
            "explicit",
        ],
    }))
}

/// GET /api/v1/roles/{id}/authorization
pub async fn role_authorization(
    State(s): State<AppState>,
    auth: Auth,
    Path(role_id): Path<RoleId>,
) -> Result<Json<AuthorizationSettings>, ApiError> {
    auth.require(permission::ADMIN_MANAGE)?;
    Ok(Json(
        s.identity
            .role_authorization(s.company.tenant_id, role_id)
            .await?,
    ))
}

/// GET /api/v1/users/{id}/authorization
pub async fn user_authorization(
    State(s): State<AppState>,
    auth: Auth,
    Path(user_id): Path<UserId>,
) -> Result<Json<AuthorizationSettings>, ApiError> {
    auth.require(permission::ADMIN_MANAGE)?;
    Ok(Json(
        s.identity
            .user_authorization(s.company.tenant_id, user_id)
            .await?,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplaceAuthorizationRequest {
    policy: AuthorizationPolicy,
    expected_version: i64,
    reason: String,
}

/// PUT /api/v1/roles/{id}/authorization
pub async fn replace_role_authorization(
    State(s): State<AppState>,
    auth: Auth,
    Path(role_id): Path<RoleId>,
    headers: HeaderMap,
    Json(req): Json<ReplaceAuthorizationRequest>,
) -> Result<Json<AuthorizationSettings>, ApiError> {
    auth.require(permission::ADMIN_MANAGE)?;
    Ok(Json(
        s.identity
            .replace_role_authorization(
                s.company.tenant_id,
                auth.user_id,
                role_id,
                req.policy,
                req.expected_version,
                &req.reason,
                &idempotency_key(&headers)?,
            )
            .await?,
    ))
}

/// PUT /api/v1/users/{id}/authorization
pub async fn replace_user_authorization(
    State(s): State<AppState>,
    auth: Auth,
    Path(user_id): Path<UserId>,
    headers: HeaderMap,
    Json(req): Json<ReplaceAuthorizationRequest>,
) -> Result<Json<AuthorizationSettings>, ApiError> {
    auth.require(permission::ADMIN_MANAGE)?;
    Ok(Json(
        s.identity
            .replace_user_authorization(
                s.company.tenant_id,
                auth.user_id,
                user_id,
                req.policy,
                req.expected_version,
                &req.reason,
                &idempotency_key(&headers)?,
            )
            .await?,
    ))
}

#[derive(Deserialize)]
pub struct CreateUserRequest {
    login_name: String,
    display_name: String,
    password: String,
    #[serde(default)]
    role_codes: Vec<String>,
}

/// POST /api/v1/users —— 新建用户并分配角色。
pub async fn create_user(
    State(s): State<AppState>,
    auth: Auth,
    Json(req): Json<CreateUserRequest>,
) -> Result<Json<ManagedUser>, ApiError> {
    auth.require(permission::ADMIN_MANAGE)?;
    let role_codes: Vec<&str> = req.role_codes.iter().map(|c| c.as_str()).collect();
    let user = s
        .identity
        .create_user_with_actor(
            s.company.tenant_id,
            NewUser {
                login_name: req.login_name,
                display_name: req.display_name,
                password: Some(req.password),
            },
            &role_codes,
            Some(auth.user_id),
        )
        .await?;
    Ok(Json(
        s.identity.get_user(s.company.tenant_id, user.id).await?,
    ))
}

/// GET /api/v1/users —— 用户管理列表。
pub async fn list_users(
    State(s): State<AppState>,
    auth: Auth,
) -> Result<Json<Vec<ManagedUser>>, ApiError> {
    auth.require(permission::ADMIN_MANAGE)?;
    Ok(Json(s.identity.list_users(s.company.tenant_id).await?))
}

/// GET /api/v1/users/{id} —— 用户资料、角色、权限与管理版本。
pub async fn get_user(
    State(s): State<AppState>,
    auth: Auth,
    Path(user_id): Path<UserId>,
) -> Result<Json<ManagedUser>, ApiError> {
    auth.require(permission::ADMIN_MANAGE)?;
    Ok(Json(
        s.identity.get_user(s.company.tenant_id, user_id).await?,
    ))
}

#[derive(Deserialize)]
pub struct UpdateUserStatusRequest {
    pub status: UserStatus,
    pub expected_version: i64,
}

/// PATCH /api/v1/users/{id}/status —— 停用、锁定或启用用户。
pub async fn update_user_status(
    State(s): State<AppState>,
    auth: Auth,
    Path(user_id): Path<UserId>,
    Json(req): Json<UpdateUserStatusRequest>,
) -> Result<Json<ManagedUser>, ApiError> {
    auth.require(permission::ADMIN_MANAGE)?;
    let user = s
        .identity
        .update_user_status(
            s.company.tenant_id,
            auth.user_id,
            user_id,
            req.status,
            req.expected_version,
        )
        .await?;
    Ok(Json(user))
}

#[derive(Deserialize)]
pub struct ReplaceRolesRequest {
    pub role_codes: Vec<String>,
    pub expected_version: i64,
}

/// PUT /api/v1/users/{id}/roles —— 替换角色并撤销该用户全部旧会话。
pub async fn replace_roles(
    State(s): State<AppState>,
    auth: Auth,
    Path(user_id): Path<UserId>,
    Json(req): Json<ReplaceRolesRequest>,
) -> Result<Json<ManagedUser>, ApiError> {
    auth.require(permission::ADMIN_MANAGE)?;
    let role_codes: Vec<&str> = req.role_codes.iter().map(|c| c.as_str()).collect();
    let user = s
        .identity
        .replace_roles(
            s.company.tenant_id,
            auth.user_id,
            user_id,
            &role_codes,
            req.expected_version,
        )
        .await?;
    Ok(Json(user))
}

/// GET /api/v1/users/{id}/sessions —— 有效会话元数据。
pub async fn list_user_sessions(
    State(s): State<AppState>,
    auth: Auth,
    Path(user_id): Path<UserId>,
) -> Result<Json<Vec<SessionInfo>>, ApiError> {
    auth.require(permission::ADMIN_MANAGE)?;
    Ok(Json(
        s.identity
            .list_user_sessions(s.company.tenant_id, user_id)
            .await?,
    ))
}

/// DELETE /api/v1/users/{id}/sessions/{session_id} —— 撤销指定会话。
pub async fn revoke_session(
    State(s): State<AppState>,
    auth: Auth,
    Path((user_id, session_id)): Path<(UserId, Uuid)>,
) -> Result<Json<SessionInfo>, ApiError> {
    auth.require(permission::ADMIN_MANAGE)?;
    let session = s
        .identity
        .revoke_session(s.company.tenant_id, auth.user_id, user_id, session_id)
        .await?;
    Ok(Json(session))
}

/// GET /api/v1/users/{id}/audit —— 用户生命周期审计。
pub async fn user_audit(
    State(s): State<AppState>,
    auth: Auth,
    Path(user_id): Path<UserId>,
) -> Result<Json<Vec<cablepilot_core::repository::AuditEvent>>, ApiError> {
    auth.require(permission::ADMIN_MANAGE)?;
    Ok(Json(
        s.identity.user_audit(s.company.tenant_id, user_id).await?,
    ))
}
