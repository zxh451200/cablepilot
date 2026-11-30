//! 身份服务：用户、默认角色、登录会话（规格 11.1、26）。
//!
//! 密码用 Argon2id 哈希存储；会话令牌是 32 字节随机数，
//! 数据库只存它的 SHA-256。会话有效期 7 天。角色或账号状态变化会
//! 原子撤销旧会话；每次请求仍从数据库重算权限，不信任令牌内的权限。

use crate::domain::identity::{
    permission, AuthContext, AuthorizationPolicy, AuthorizationSettings, DefaultRole,
    IssuedMobileSession, ManagedUser, MobilePairing, NewRole, NewTeam, NewUser, Role, RoleUpdate,
    SessionInfo, SessionKind, Team, UserAccount, UserStatus, DEFAULT_ROLES,
};
use crate::domain::ids::{new_id, RoleId, TeamId, TenantId, UserId};
use crate::repository::{AuditEvent, Database, Transaction};
use crate::AppError;
use argon2::password_hash::{PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;
use async_trait::async_trait;
use rand::rngs::OsRng;
use rand::RngCore as _;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use time::OffsetDateTime;
use uuid::Uuid;

/// 会话有效期。
const SESSION_TTL_DAYS: i64 = 7;
const MOBILE_SESSION_TTL_DAYS: i64 = 30;
const MOBILE_PAIRING_TTL_MINUTES: i64 = 5;

/// 身份生命周期专用存储端口。独立于通用 `Database/Transaction`，
/// 避免把用户管理细节加入其它业务共用的仓储接口。
#[async_trait]
pub trait IdentityStore: Database + Send + Sync {
    async fn begin_identity(&self) -> Result<Box<dyn IdentityTransaction>, AppError>;

    async fn list_managed_users(&self, tenant_id: TenantId) -> Result<Vec<ManagedUser>, AppError>;
    async fn find_managed_user(
        &self,
        tenant_id: TenantId,
        user_id: UserId,
    ) -> Result<Option<ManagedUser>, AppError>;
    async fn list_sessions(
        &self,
        tenant_id: TenantId,
        user_id: UserId,
        now: OffsetDateTime,
    ) -> Result<Vec<SessionInfo>, AppError>;
    async fn find_session_by_token_hash(
        &self,
        tenant_id: TenantId,
        token_hash: &str,
    ) -> Result<Option<SessionInfo>, AppError>;
    async fn list_user_audit(
        &self,
        tenant_id: TenantId,
        user_id: UserId,
    ) -> Result<Vec<AuditEvent>, AppError>;
    async fn get_role(
        &self,
        tenant_id: TenantId,
        role_id: RoleId,
    ) -> Result<Option<Role>, AppError>;
    async fn list_role_audit(
        &self,
        tenant_id: TenantId,
        role_id: RoleId,
    ) -> Result<Vec<AuditEvent>, AppError>;
    async fn list_teams(&self, tenant_id: TenantId) -> Result<Vec<Team>, AppError>;
    async fn active_team_ids(
        &self,
        tenant_id: TenantId,
        user_id: UserId,
    ) -> Result<Vec<TeamId>, AppError>;
}

/// 身份生命周期写事务。`lock_user` 在 PostgreSQL 锁用户行，SQLite 写事务
/// 本身串行化；服务层在锁内比对审计版本，再执行变更和审计。
#[async_trait]
pub trait IdentityTransaction: Transaction {
    /// 锁定租户身份写串行点；SQLite 由 BEGIN IMMEDIATE 提供全局写锁，
    /// PostgreSQL 使用租户行 FOR UPDATE，保证角色、用户和会话签发按顺序提交。
    async fn lock_identity_tenant(&mut self, tenant_id: TenantId) -> Result<bool, AppError>;
    async fn lock_role(
        &mut self,
        tenant_id: TenantId,
        role_id: RoleId,
    ) -> Result<Option<Role>, AppError>;
    async fn role_code_exists(
        &mut self,
        tenant_id: TenantId,
        role_code: &str,
    ) -> Result<bool, AppError>;
    async fn insert_role(&mut self, role: &Role) -> Result<(), AppError>;
    async fn update_role(&mut self, role: &Role, expected_version: i64) -> Result<(), AppError>;
    async fn soft_delete_role(
        &mut self,
        tenant_id: TenantId,
        role_id: RoleId,
        expected_version: i64,
    ) -> Result<(), AppError>;
    async fn list_role_user_ids(
        &mut self,
        tenant_id: TenantId,
        role_id: RoleId,
    ) -> Result<Vec<UserId>, AppError>;
    async fn lock_team(
        &mut self,
        tenant_id: TenantId,
        team_id: TeamId,
    ) -> Result<Option<Team>, AppError>;
    async fn team_code_exists(
        &mut self,
        tenant_id: TenantId,
        team_code: &str,
    ) -> Result<bool, AppError>;
    async fn insert_team(&mut self, team: &Team) -> Result<(), AppError>;
    async fn replace_team_members(
        &mut self,
        tenant_id: TenantId,
        team_id: TeamId,
        expected_version: i64,
        member_user_ids: &[UserId],
    ) -> Result<Team, AppError>;
    async fn list_active_admin_user_ids(
        &mut self,
        tenant_id: TenantId,
    ) -> Result<Vec<UserId>, AppError>;
    async fn bump_user_authz_version(
        &mut self,
        tenant_id: TenantId,
        user_id: UserId,
    ) -> Result<(), AppError>;
    async fn lock_user(
        &mut self,
        tenant_id: TenantId,
        user_id: UserId,
    ) -> Result<Option<ManagedUser>, AppError>;
    async fn authorization_snapshot(
        &mut self,
        tenant_id: TenantId,
        user_id: UserId,
    ) -> Result<AuthorizationPolicy, AppError>;
    async fn active_team_ids(
        &mut self,
        tenant_id: TenantId,
        user_id: UserId,
    ) -> Result<Vec<TeamId>, AppError>;
    async fn authorization_for_subject(
        &mut self,
        tenant_id: TenantId,
        subject_type: &str,
        subject_id: Uuid,
    ) -> Result<AuthorizationPolicy, AppError>;
    async fn replace_authorization(
        &mut self,
        tenant_id: TenantId,
        subject_type: &str,
        subject_id: Uuid,
        policy: &AuthorizationPolicy,
    ) -> Result<i64, AppError>;
    async fn update_user_status(
        &mut self,
        tenant_id: TenantId,
        user_id: UserId,
        status: UserStatus,
    ) -> Result<(), AppError>;
    async fn replace_roles(
        &mut self,
        tenant_id: TenantId,
        user_id: UserId,
        role_ids: &[RoleId],
    ) -> Result<(), AppError>;
    async fn revoke_user_sessions(
        &mut self,
        tenant_id: TenantId,
        user_id: UserId,
    ) -> Result<u64, AppError>;
    async fn take_session_by_id(
        &mut self,
        tenant_id: TenantId,
        session_id: uuid::Uuid,
    ) -> Result<Option<SessionInfo>, AppError>;
    async fn take_session_by_token_hash(
        &mut self,
        tenant_id: TenantId,
        token_hash: &str,
    ) -> Result<Option<SessionInfo>, AppError>;
    async fn delete_mobile_pairings(&mut self, user_id: UserId) -> Result<u64, AppError>;
    async fn insert_mobile_pairing(
        &mut self,
        tenant_id: TenantId,
        user_id: UserId,
        code_hash: &str,
        expires_at: OffsetDateTime,
    ) -> Result<uuid::Uuid, AppError>;
    async fn find_mobile_pairing(
        &mut self,
        code_hash: &str,
        now: OffsetDateTime,
    ) -> Result<Option<(TenantId, UserId)>, AppError>;
    async fn take_mobile_pairing(
        &mut self,
        code_hash: &str,
        now: OffsetDateTime,
    ) -> Result<Option<(TenantId, UserId)>, AppError>;
}

/// 会话签发结果；兼容旧 `issue_session` 的同时向调用方暴露会话 id。
#[derive(Clone)]
pub struct IssuedSession {
    pub token: String,
    pub session_id: uuid::Uuid,
    pub context: AuthContext,
}

#[derive(Clone)]
pub struct IdentityService {
    db: Arc<dyn IdentityStore>,
}

impl IdentityService {
    pub fn new(db: Arc<dyn IdentityStore>) -> IdentityService {
        IdentityService { db }
    }

    /// 种入默认角色目录（已存在的编码跳过）。首次初始化账套时调用。
    pub async fn seed_default_roles(&self, tenant_id: TenantId) -> Result<Vec<Role>, AppError> {
        let mut tx = self.db.begin_identity().await?;
        self.lock_identity_tenant(&mut tx, tenant_id).await?;
        let mut roles = Vec::new();
        for default in DEFAULT_ROLES {
            let role = default.to_role(tenant_id);
            let role_id = tx.upsert_role(&role).await?;
            roles.push(Role {
                id: role_id,
                ..role
            });
        }
        tx.commit().await?;
        Ok(roles)
    }

    /// 新建用户（密码哈希在这里完成）并加入租户；分配指定角色编码（不传则不分配）。
    /// 兼容内部初始化调用；HTTP 管理入口使用带操作者的审计版本。
    pub async fn create_user(
        &self,
        tenant_id: TenantId,
        input: NewUser,
        role_codes: &[&str],
    ) -> Result<UserAccount, AppError> {
        self.create_user_with_actor(tenant_id, input, role_codes, None)
            .await
    }

    /// 新建用户，并在同一事务记录创建审计。
    pub async fn create_user_with_actor(
        &self,
        tenant_id: TenantId,
        input: NewUser,
        role_codes: &[&str],
        actor_user_id: Option<UserId>,
    ) -> Result<UserAccount, AppError> {
        if input.password.as_ref().is_some_and(|p| p.is_empty()) {
            return Err(AppError::Validation("密码不能为空".into()));
        }
        let password_hash = match &input.password {
            Some(password) => Some(hash_password(password)?),
            None => None,
        };
        let user = UserAccount::create(input, password_hash)?;

        // 角色校验要先于开事务：内存 SQLite 只有一个连接，先 begin 再查会死锁。
        let (role_ids, role_codes) = self.resolve_roles(tenant_id, role_codes).await?;
        let mut tx = self.db.begin_identity().await?;
        self.lock_identity_tenant(&mut tx, tenant_id).await?;
        for role_id in &role_ids {
            self.lock_role(&mut tx, tenant_id, *role_id).await?;
        }
        tx.insert_user(tenant_id, &user).await?;
        for role_id in role_ids {
            tx.assign_role(tenant_id, user.id, role_id).await?;
        }
        tx.append_audit(&audit_event(
            tenant_id,
            actor_user_id,
            "user.created",
            "user",
            user.id,
            serde_json::json!({
                "login_name": user.login_name,
                "role_codes": role_codes,
                "version": 1,
            }),
        ))
        .await?;
        tx.commit().await?;
        Ok(user)
    }

    /// 替换用户角色并撤销全部旧会话；角色权限在下次登录时生效。
    pub async fn replace_roles(
        &self,
        tenant_id: TenantId,
        actor_user_id: UserId,
        user_id: UserId,
        role_codes: &[&str],
        expected_version: i64,
    ) -> Result<ManagedUser, AppError> {
        let (role_ids, role_codes) = self.resolve_roles(tenant_id, role_codes).await?;
        let mut tx = self.db.begin_identity().await?;
        self.lock_identity_tenant(&mut tx, tenant_id).await?;
        let current = self
            .lock_user(&mut tx, tenant_id, user_id, expected_version)
            .await?;
        let mut keeps_admin = false;
        for role_id in &role_ids {
            let role = self.lock_role(&mut tx, tenant_id, *role_id).await?;
            keeps_admin |= role.can(permission::ADMIN_MANAGE);
        }
        if actor_user_id == user_id && !keeps_admin {
            return Err(AppError::Validation("不能移除自己的管理员权限".into()));
        }
        if current.status.can_authenticate()
            && current.can(permission::ADMIN_MANAGE)
            && !keeps_admin
        {
            let admins = tx.list_active_admin_user_ids(tenant_id).await?;
            if admins.as_slice() == [user_id] {
                return Err(AppError::Validation(
                    "不能移除系统最后一个可启用管理员".into(),
                ));
            }
        }

        tx.replace_roles(tenant_id, user_id, &role_ids).await?;
        tx.bump_user_authz_version(tenant_id, user_id).await?;
        let revoked = tx.revoke_user_sessions(tenant_id, user_id).await?;
        tx.append_audit(&audit_event(
            tenant_id,
            Some(actor_user_id),
            "user.roles_changed",
            "user",
            user_id,
            serde_json::json!({
                "role_codes": role_codes,
                "revoked_sessions": revoked,
                "authz_version": current.authz_version + 1,
                "version": current.version + 1,
            }),
        ))
        .await?;
        tx.commit().await?;
        self.require_user(tenant_id, user_id).await
    }

    /// 停用、锁定或启用用户。非 active 状态会撤销全部旧会话；启用不复活旧会话。
    pub async fn update_user_status(
        &self,
        tenant_id: TenantId,
        actor_user_id: UserId,
        user_id: UserId,
        status: UserStatus,
        expected_version: i64,
    ) -> Result<ManagedUser, AppError> {
        if actor_user_id == user_id && !status.can_authenticate() {
            return Err(AppError::Validation("不能停用或锁定当前登录账号".into()));
        }
        let mut tx = self.db.begin_identity().await?;
        self.lock_identity_tenant(&mut tx, tenant_id).await?;
        let current = self
            .lock_user(&mut tx, tenant_id, user_id, expected_version)
            .await?;
        if current.status == status {
            return Err(AppError::Conflict(format!(
                "用户状态已是 {}，无需变更",
                status.as_code()
            )));
        }

        if current.status.can_authenticate()
            && current.can(permission::ADMIN_MANAGE)
            && !status.can_authenticate()
        {
            let admins = tx.list_active_admin_user_ids(tenant_id).await?;
            if admins.as_slice() == [user_id] {
                return Err(AppError::Validation(
                    "不能停用或锁定系统最后一个可启用管理员".into(),
                ));
            }
        }

        tx.update_user_status(tenant_id, user_id, status).await?;
        tx.bump_user_authz_version(tenant_id, user_id).await?;
        let revoked = if status.can_authenticate() {
            0
        } else {
            tx.revoke_user_sessions(tenant_id, user_id).await?
        };
        tx.append_audit(&audit_event(
            tenant_id,
            Some(actor_user_id),
            "user.status_changed",
            "user",
            user_id,
            serde_json::json!({
                "from": current.status.as_code(),
                "to": status.as_code(),
                "revoked_sessions": revoked,
                "authz_version": current.authz_version + 1,
                "version": current.version + 1,
            }),
        ))
        .await?;
        tx.commit().await?;
        self.require_user(tenant_id, user_id).await
    }

    /// 用户名 + 密码登录：成功返回新会话令牌和权限上下文。
    pub async fn login(
        &self,
        tenant_id: TenantId,
        login_name: &str,
        password: &str,
    ) -> Result<(String, AuthContext), AppError> {
        let user = match self.db.find_user_by_login(login_name).await? {
            Some(user) => user,
            None => return Err(AppError::Validation("用户名或密码不正确".into())),
        };
        // 免密账号不允许密码登录（是本地机制账号）。
        let Some(hash) = &user.password_hash else {
            return Err(AppError::Validation("该账号不能使用密码登录".into()));
        };
        if !user.status.can_authenticate() {
            return Err(AppError::Validation("账号已被停用，请联系管理员".into()));
        }
        if !verify_password(password, hash) {
            return Err(AppError::Validation("用户名或密码不正确".into()));
        }
        let issued = self
            .issue_session_with_id(tenant_id, user.id, user.display_name)
            .await?;
        Ok((issued.token, issued.context))
    }

    /// 为用户签发新会话（首次配对、刷新令牌用）。
    /// display_name 参数保留兼容旧调用；实际上下文以数据库中的用户资料为准。
    pub async fn issue_session(
        &self,
        tenant_id: TenantId,
        user_id: UserId,
        display_name: String,
    ) -> Result<(String, AuthContext), AppError> {
        let issued = self
            .issue_session_with_id(tenant_id, user_id, display_name)
            .await?;
        Ok((issued.token, issued.context))
    }

    /// 签发会话并返回会话 id。只有 active 且在当前租户有权限的成员可签发。
    pub async fn issue_session_with_id(
        &self,
        tenant_id: TenantId,
        user_id: UserId,
        _display_name: String,
    ) -> Result<IssuedSession, AppError> {
        let token = random_token();
        let token_hash = hash_token(&token);
        let expires_at = OffsetDateTime::now_utc() + time::Duration::days(SESSION_TTL_DAYS);

        // 与状态/角色变更串行化，避免“变更已提交但新会话仍按旧权限签发”的竞态。
        let mut tx = self.db.begin_identity().await?;
        self.lock_identity_tenant(&mut tx, tenant_id).await?;
        let user = tx
            .lock_user(tenant_id, user_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("用户 {user_id} 不存在或不属于当前账套")))?;
        if !user.status.can_authenticate() {
            return Err(AppError::Validation("账号已被停用，请联系管理员".into()));
        }
        if user.permissions.is_empty() {
            return Err(AppError::Validation(
                "该用户没有分配任何角色，请先在系统管理里分配".into(),
            ));
        }
        let authorization = tx.authorization_snapshot(tenant_id, user_id).await?;
        let team_ids = tx.active_team_ids(tenant_id, user_id).await?;
        tx.insert_session(
            tenant_id,
            user_id,
            &token_hash,
            expires_at,
            SessionKind::Desktop,
            None,
        )
        .await?;
        tx.commit().await?;

        let session = self
            .db
            .find_session_by_token_hash(tenant_id, &token_hash)
            .await?
            .ok_or_else(|| AppError::Storage("会话已写入但无法读取".into()))?;
        let context = AuthContext {
            tenant_id,
            user_id,
            display_name: user.display_name,
            permissions: user.permissions,
            authorization,
            team_ids,
        };
        Ok(IssuedSession {
            token,
            session_id: session.id,
            context,
        })
    }

    pub async fn create_mobile_pairing(
        &self,
        tenant_id: TenantId,
        user_id: UserId,
    ) -> Result<MobilePairing, AppError> {
        let mut tx = self.db.begin_identity().await?;
        self.lock_identity_tenant(&mut tx, tenant_id).await?;
        let user = tx
            .lock_user(tenant_id, user_id)
            .await?
            .ok_or_else(|| AppError::NotFound("用户不存在或不属于当前账套".into()))?;
        if !user.status.can_authenticate() || !user.can(permission::INVENTORY_RECEIVE) {
            return Err(AppError::Forbidden("当前账号没有手机入库权限".into()));
        }
        tx.delete_mobile_pairings(user_id).await?;
        let code = random_pairing_code();
        let expires_at =
            OffsetDateTime::now_utc() + time::Duration::minutes(MOBILE_PAIRING_TTL_MINUTES);
        let id = tx
            .insert_mobile_pairing(tenant_id, user_id, &hash_token(&code), expires_at)
            .await?;
        tx.append_audit(&audit_event(
            tenant_id,
            Some(user_id),
            "mobile_pairing.created",
            "mobile_pairing",
            id,
            serde_json::json!({ "user_id": user_id }),
        ))
        .await?;
        tx.commit().await?;
        Ok(MobilePairing {
            id,
            tenant_id,
            user_id,
            code,
            expires_at,
        })
    }

    pub async fn redeem_mobile_pairing(
        &self,
        code: &str,
        device_name: &str,
    ) -> Result<IssuedMobileSession, AppError> {
        let code = code.trim().to_ascii_uppercase();
        let device_name = device_name.trim();
        if code.len() != 10 {
            return Err(AppError::Validation("配对码无效或已过期".into()));
        }
        if device_name.is_empty() || device_name.chars().count() > 80 {
            return Err(AppError::Validation("设备名称需为 1–80 个字符".into()));
        }
        let token = random_token();
        let token_hash = hash_token(&token);
        let now = OffsetDateTime::now_utc();
        let mut tx = self.db.begin_identity().await?;
        let (tenant_id, _) = tx
            .find_mobile_pairing(&hash_token(&code), now)
            .await?
            .ok_or_else(|| AppError::Validation("配对码无效或已过期".into()))?;
        self.lock_identity_tenant(&mut tx, tenant_id).await?;
        let (tenant_id, user_id) = tx
            .take_mobile_pairing(&hash_token(&code), now)
            .await?
            .ok_or_else(|| AppError::Validation("配对码无效或已过期".into()))?;
        let user = tx
            .lock_user(tenant_id, user_id)
            .await?
            .ok_or_else(|| AppError::Validation("配对账号不可用".into()))?;
        if !user.status.can_authenticate() || !user.can(permission::INVENTORY_RECEIVE) {
            return Err(AppError::Forbidden("该账号当前不能绑定手机入库".into()));
        }
        let session_id = tx
            .insert_session(
                tenant_id,
                user_id,
                &token_hash,
                now + time::Duration::days(MOBILE_SESSION_TTL_DAYS),
                SessionKind::Mobile,
                Some(device_name),
            )
            .await?;
        tx.append_audit(&audit_event(
            tenant_id,
            Some(user_id),
            "mobile_session.created",
            "session",
            session_id,
            serde_json::json!({ "user_id": user_id, "device_name": device_name }),
        ))
        .await?;
        tx.commit().await?;
        Ok(IssuedMobileSession {
            token,
            session_id,
            display_name: user.display_name,
            permissions: user.permissions,
        })
    }

    pub async fn list_mobile_sessions(
        &self,
        tenant_id: TenantId,
        user_id: UserId,
    ) -> Result<Vec<SessionInfo>, AppError> {
        Ok(self
            .list_user_sessions(tenant_id, user_id)
            .await?
            .into_iter()
            .filter(|session| session.session_kind == SessionKind::Mobile)
            .collect())
    }

    pub async fn revoke_mobile_session(
        &self,
        tenant_id: TenantId,
        user_id: UserId,
        session_id: uuid::Uuid,
    ) -> Result<SessionInfo, AppError> {
        self.require_user(tenant_id, user_id).await?;
        let mut tx = self.db.begin_identity().await?;
        self.lock_identity_tenant(&mut tx, tenant_id).await?;
        let session = tx
            .take_session_by_id(tenant_id, session_id)
            .await?
            .filter(|session| {
                session.user_id == user_id && session.session_kind == SessionKind::Mobile
            })
            .ok_or_else(|| AppError::NotFound("手机设备不存在或已撤销".into()))?;
        tx.append_audit(&audit_event(
            tenant_id,
            Some(user_id),
            "mobile_session.revoked",
            "session",
            session.id,
            serde_json::json!({ "user_id": user_id, "revoked_by": user_id }),
        ))
        .await?;
        tx.commit().await?;
        Ok(session)
    }

    /// 校验会话令牌（每个请求都会走）。存储实现每次重算角色权限并检查账号状态。
    pub async fn authenticate(&self, token: &str) -> Result<Option<AuthContext>, AppError> {
        let token_hash = hash_token(token);
        self.db
            .authenticate_session(&token_hash, OffsetDateTime::now_utc())
            .await
    }

    /// 撤销当前用户会话；bootstrap token 不属于用户会话，不能走此入口。
    pub async fn revoke_current_session(
        &self,
        tenant_id: TenantId,
        token: &str,
    ) -> Result<SessionInfo, AppError> {
        let token_hash = hash_token(token);
        let mut tx = self.db.begin_identity().await?;
        self.lock_identity_tenant(&mut tx, tenant_id).await?;
        let session = tx
            .take_session_by_token_hash(tenant_id, &token_hash)
            .await?
            .ok_or_else(|| AppError::NotFound("会话不存在或已撤销".into()))?;
        tx.append_audit(&audit_event(
            tenant_id,
            Some(session.user_id),
            "session.revoked",
            "session",
            session.id,
            serde_json::json!({ "user_id": session.user_id, "reason": "logout" }),
        ))
        .await?;
        tx.commit().await?;
        Ok(session)
    }

    /// 管理员撤销指定用户的指定会话。
    pub async fn revoke_session(
        &self,
        tenant_id: TenantId,
        actor_user_id: UserId,
        user_id: UserId,
        session_id: uuid::Uuid,
    ) -> Result<SessionInfo, AppError> {
        self.require_user(tenant_id, user_id).await?;
        let mut tx = self.db.begin_identity().await?;
        self.lock_identity_tenant(&mut tx, tenant_id).await?;
        let session = tx
            .take_session_by_id(tenant_id, session_id)
            .await?
            .filter(|session| session.user_id == user_id)
            .ok_or_else(|| AppError::NotFound("会话不存在或已撤销".into()))?;
        tx.append_audit(&audit_event(
            tenant_id,
            Some(actor_user_id),
            "session.revoked",
            "session",
            session.id,
            serde_json::json!({ "user_id": user_id, "revoked_by": actor_user_id }),
        ))
        .await?;
        tx.commit().await?;
        Ok(session)
    }

    /// 列出租户用户及管理版本。
    pub async fn list_users(&self, tenant_id: TenantId) -> Result<Vec<ManagedUser>, AppError> {
        self.db.list_managed_users(tenant_id).await
    }

    /// 读取租户内用户；不存在或不属于该租户均返回 NotFound。
    pub async fn get_user(
        &self,
        tenant_id: TenantId,
        user_id: UserId,
    ) -> Result<ManagedUser, AppError> {
        self.require_user(tenant_id, user_id).await
    }

    /// 列出用户尚未过期/撤销的会话，不返回令牌哈希。
    pub async fn list_user_sessions(
        &self,
        tenant_id: TenantId,
        user_id: UserId,
    ) -> Result<Vec<SessionInfo>, AppError> {
        self.require_user(tenant_id, user_id).await?;
        self.db
            .list_sessions(tenant_id, user_id, OffsetDateTime::now_utc())
            .await
    }

    /// 用户管理审计历史（含角色、状态和会话撤销）。
    pub async fn user_audit(
        &self,
        tenant_id: TenantId,
        user_id: UserId,
    ) -> Result<Vec<AuditEvent>, AppError> {
        self.require_user(tenant_id, user_id).await?;
        self.db.list_user_audit(tenant_id, user_id).await
    }

    pub async fn list_teams(&self, tenant_id: TenantId) -> Result<Vec<Team>, AppError> {
        self.db.list_teams(tenant_id).await
    }

    pub async fn create_team(
        &self,
        tenant_id: TenantId,
        actor_user_id: UserId,
        mut input: NewTeam,
        idempotency_key: &str,
    ) -> Result<Team, AppError> {
        validate_role_key(idempotency_key)?;
        input.team_code = input.team_code.trim().to_string();
        input.team_name = input.team_name.trim().to_string();
        input.validate()?;
        let request_hash = hash_role_request("team.create", tenant_id, &input)?;
        let mut tx = self.db.begin_identity().await?;
        match tx
            .claim_idempotency(tenant_id, idempotency_key, &request_hash)
            .await?
        {
            crate::repository::IdempotencyClaim::Replay(json) => {
                return serde_json::from_str(&json)
                    .map_err(|e| AppError::Storage(format!("幂等团队结果无法解析：{e}")));
            }
            crate::repository::IdempotencyClaim::New => {}
        }
        self.lock_identity_tenant(&mut tx, tenant_id).await?;
        if tx.team_code_exists(tenant_id, &input.team_code).await? {
            return Err(AppError::Conflict(format!(
                "团队编码 {} 已存在",
                input.team_code
            )));
        }
        let team = Team {
            id: new_id(),
            tenant_id,
            team_code: input.team_code,
            team_name: input.team_name,
            status: crate::domain::identity::TeamStatus::Active,
            member_user_ids: Vec::new(),
            version: 1,
        };
        tx.insert_team(&team).await?;
        tx.append_audit(&audit_event(
            tenant_id,
            Some(actor_user_id),
            "team.created",
            "team",
            team.id,
            serde_json::json!({ "team_code": team.team_code, "team_name": team.team_name }),
        ))
        .await?;
        save_role_response(&mut tx, tenant_id, idempotency_key, &team).await?;
        tx.commit().await?;
        Ok(team)
    }

    pub async fn replace_team_members(
        &self,
        tenant_id: TenantId,
        actor_user_id: UserId,
        team_id: TeamId,
        member_user_ids: &[UserId],
        expected_version: i64,
        idempotency_key: &str,
    ) -> Result<Team, AppError> {
        validate_role_key(idempotency_key)?;
        let mut members = member_user_ids.to_vec();
        members.sort_unstable();
        members.dedup();
        let request_hash = hash_role_request(
            "team.members.replace",
            tenant_id,
            &(&team_id, &members, expected_version),
        )?;
        let mut tx = self.db.begin_identity().await?;
        match tx
            .claim_idempotency(tenant_id, idempotency_key, &request_hash)
            .await?
        {
            crate::repository::IdempotencyClaim::Replay(json) => {
                return serde_json::from_str(&json)
                    .map_err(|e| AppError::Storage(format!("幂等团队成员结果无法解析：{e}")));
            }
            crate::repository::IdempotencyClaim::New => {}
        }
        self.lock_identity_tenant(&mut tx, tenant_id).await?;
        let previous = tx
            .lock_team(tenant_id, team_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("团队 {team_id}")))?;
        if previous.version != expected_version {
            return Err(AppError::Conflict(format!(
                "团队 {} 已被其他操作修改（版本 {}）",
                previous.team_code, expected_version
            )));
        }
        let team = tx
            .replace_team_members(tenant_id, team_id, expected_version, &members)
            .await?;
        let mut affected: Vec<UserId> = previous
            .member_user_ids
            .iter()
            .copied()
            .filter(|user_id| !members.contains(user_id))
            .collect();
        affected.extend(
            members
                .iter()
                .copied()
                .filter(|user_id| !previous.member_user_ids.contains(user_id)),
        );
        affected.sort_unstable();
        affected.dedup();
        let mut revoked = 0_u64;
        for user_id in &affected {
            self.lock_user_unchecked(&mut tx, tenant_id, *user_id)
                .await?;
            tx.bump_user_authz_version(tenant_id, *user_id).await?;
            revoked += tx.revoke_user_sessions(tenant_id, *user_id).await?;
        }
        tx.append_audit(&audit_event(
            tenant_id,
            Some(actor_user_id),
            "team.members_replaced",
            "team",
            team_id,
            serde_json::json!({
                "previous_member_user_ids": previous.member_user_ids,
                "member_user_ids": members,
                "version": team.version,
                "revoked_sessions": revoked,
            }),
        ))
        .await?;
        save_role_response(&mut tx, tenant_id, idempotency_key, &team).await?;
        tx.commit().await?;
        Ok(team)
    }

    /// 列出租户的角色目录（不含软删除角色）。
    pub async fn roles(&self, tenant_id: TenantId) -> Result<Vec<Role>, AppError> {
        self.db.list_roles(tenant_id).await
    }

    /// 读取单个未删除角色；不存在或不属于该租户均返回 NotFound。
    pub async fn get_role(&self, tenant_id: TenantId, role_id: RoleId) -> Result<Role, AppError> {
        self.db
            .get_role(tenant_id, role_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("角色 {role_id} 不存在或不属于当前账套")))
    }

    /// 新建自定义角色；权限点必须来自服务端固定注册表。
    pub async fn create_role(
        &self,
        tenant_id: TenantId,
        actor_user_id: UserId,
        mut input: NewRole,
        idempotency_key: &str,
    ) -> Result<Role, AppError> {
        validate_role_key(idempotency_key)?;
        validate_new_role(&mut input)?;
        let request_hash = hash_role_request("role.create", tenant_id, &input)?;
        let mut tx = self.db.begin_identity().await?;
        match tx
            .claim_idempotency(tenant_id, idempotency_key, &request_hash)
            .await?
        {
            crate::repository::IdempotencyClaim::Replay(json) => {
                return serde_json::from_str(&json)
                    .map_err(|e| AppError::Storage(format!("幂等角色结果无法解析：{e}")));
            }
            crate::repository::IdempotencyClaim::New => {}
        }
        self.lock_identity_tenant(&mut tx, tenant_id).await?;
        if tx.role_code_exists(tenant_id, &input.role_code).await? {
            return Err(AppError::Conflict(format!(
                "角色编码 {} 已存在",
                input.role_code
            )));
        }
        let role = Role {
            id: new_id(),
            tenant_id,
            role_code: input.role_code,
            role_name: input.role_name,
            permissions: input.permissions,
            version: 1,
            deleted_at: None,
        };
        tx.insert_role(&role).await?;
        tx.append_audit(&audit_event(
            tenant_id,
            Some(actor_user_id),
            "role.created",
            "role",
            role.id,
            serde_json::json!({
                "role_code": role.role_code,
                "role_name": role.role_name,
                "permissions": role.permissions,
                "version": role.version,
            }),
        ))
        .await?;
        save_role_response(&mut tx, tenant_id, idempotency_key, &role).await?;
        tx.commit().await?;
        Ok(role)
    }

    /// 修改自定义角色。权限变化会在同一事务内提升受影响用户授权版本并撤销旧会话。
    pub async fn update_role(
        &self,
        tenant_id: TenantId,
        actor_user_id: UserId,
        role_id: RoleId,
        mut input: RoleUpdate,
        expected_version: i64,
        idempotency_key: &str,
    ) -> Result<Role, AppError> {
        validate_role_key(idempotency_key)?;
        validate_role_update(&mut input)?;
        let request_hash = hash_role_request(
            "role.update",
            tenant_id,
            &(&role_id, &input, expected_version),
        )?;
        let mut tx = self.db.begin_identity().await?;
        match tx
            .claim_idempotency(tenant_id, idempotency_key, &request_hash)
            .await?
        {
            crate::repository::IdempotencyClaim::Replay(json) => {
                return serde_json::from_str(&json)
                    .map_err(|e| AppError::Storage(format!("幂等角色结果无法解析：{e}")));
            }
            crate::repository::IdempotencyClaim::New => {}
        }
        self.lock_identity_tenant(&mut tx, tenant_id).await?;
        let mut role = self.lock_role(&mut tx, tenant_id, role_id).await?;
        if role.is_builtin() {
            return Err(AppError::Validation("内置角色禁止修改".into()));
        }
        if expected_version != role.version {
            return Err(role_version_conflict(&role, expected_version));
        }

        let permissions_changed = role.permissions != input.permissions;
        let removes_admin = role.can(permission::ADMIN_MANAGE)
            && !input
                .permissions
                .iter()
                .any(|p| p == permission::ADMIN_MANAGE);
        let affected = if permissions_changed {
            tx.list_role_user_ids(tenant_id, role_id).await?
        } else {
            Vec::new()
        };
        if removes_admin {
            let admins = tx.list_active_admin_user_ids(tenant_id).await?;
            if !admins.is_empty() && admins.iter().all(|user_id| affected.contains(user_id)) {
                return Err(AppError::Validation(
                    "不能移除系统最后一个可启用管理员所依赖的角色权限".into(),
                ));
            }
        }
        if permissions_changed {
            for user_id in &affected {
                self.lock_user_unchecked(&mut tx, tenant_id, *user_id)
                    .await?;
            }
        }

        role.role_name = input.role_name;
        role.permissions = input.permissions;
        role.version += 1;
        tx.update_role(&role, expected_version).await?;
        let mut revoked = 0_u64;
        if permissions_changed {
            for user_id in &affected {
                tx.bump_user_authz_version(tenant_id, *user_id).await?;
                revoked += tx.revoke_user_sessions(tenant_id, *user_id).await?;
            }
        }
        tx.append_audit(&audit_event(
            tenant_id,
            Some(actor_user_id),
            "role.updated",
            "role",
            role.id,
            serde_json::json!({
                "role_code": role.role_code,
                "role_name": role.role_name,
                "permissions": role.permissions,
                "permissions_changed": permissions_changed,
                "affected_user_ids": affected,
                "revoked_sessions": revoked,
                "version": role.version,
            }),
        ))
        .await?;
        save_role_response(&mut tx, tenant_id, idempotency_key, &role).await?;
        tx.commit().await?;
        Ok(role)
    }

    /// 软删除自定义角色；已分配角色禁止删除，审计引用和角色编码永久保留。
    pub async fn delete_role(
        &self,
        tenant_id: TenantId,
        actor_user_id: UserId,
        role_id: RoleId,
        expected_version: i64,
        idempotency_key: &str,
    ) -> Result<Role, AppError> {
        validate_role_key(idempotency_key)?;
        let request_hash =
            hash_role_request("role.delete", tenant_id, &(role_id, expected_version))?;
        let mut tx = self.db.begin_identity().await?;
        match tx
            .claim_idempotency(tenant_id, idempotency_key, &request_hash)
            .await?
        {
            crate::repository::IdempotencyClaim::Replay(json) => {
                return serde_json::from_str(&json)
                    .map_err(|e| AppError::Storage(format!("幂等角色结果无法解析：{e}")));
            }
            crate::repository::IdempotencyClaim::New => {}
        }
        self.lock_identity_tenant(&mut tx, tenant_id).await?;
        let mut role = self.lock_role(&mut tx, tenant_id, role_id).await?;
        if role.is_builtin() {
            return Err(AppError::Validation("内置角色禁止删除".into()));
        }
        if expected_version != role.version {
            return Err(role_version_conflict(&role, expected_version));
        }
        let assigned = tx.list_role_user_ids(tenant_id, role_id).await?;
        if !assigned.is_empty() {
            return Err(AppError::Conflict("角色已分配给用户，禁止删除".into()));
        }
        role.deleted_at = Some(OffsetDateTime::now_utc());
        role.version += 1;
        tx.soft_delete_role(tenant_id, role_id, expected_version)
            .await?;
        tx.append_audit(&audit_event(
            tenant_id,
            Some(actor_user_id),
            "role.deleted",
            "role",
            role.id,
            serde_json::json!({
                "role_code": role.role_code,
                "soft_deleted": true,
                "version": role.version,
            }),
        ))
        .await?;
        save_role_response(&mut tx, tenant_id, idempotency_key, &role).await?;
        tx.commit().await?;
        Ok(role)
    }

    /// 角色生命周期审计（包含软删除后的记录）。
    pub async fn role_audit(
        &self,
        tenant_id: TenantId,
        role_id: RoleId,
    ) -> Result<Vec<AuditEvent>, AppError> {
        self.db.list_role_audit(tenant_id, role_id).await
    }

    pub async fn role_authorization(
        &self,
        tenant_id: TenantId,
        role_id: RoleId,
    ) -> Result<AuthorizationSettings, AppError> {
        let mut tx = self.db.begin_identity().await?;
        self.lock_identity_tenant(&mut tx, tenant_id).await?;
        let role = self.lock_role(&mut tx, tenant_id, role_id).await?;
        let policy = tx
            .authorization_for_subject(tenant_id, "role", role.id)
            .await?;
        tx.commit().await?;
        Ok(AuthorizationSettings {
            policy,
            version: role.version,
        })
    }

    pub async fn user_authorization(
        &self,
        tenant_id: TenantId,
        user_id: UserId,
    ) -> Result<AuthorizationSettings, AppError> {
        let mut tx = self.db.begin_identity().await?;
        self.lock_identity_tenant(&mut tx, tenant_id).await?;
        let user = self
            .lock_user_unchecked(&mut tx, tenant_id, user_id)
            .await?;
        let policy = tx
            .authorization_for_subject(tenant_id, "user", user.id)
            .await?;
        tx.commit().await?;
        Ok(AuthorizationSettings {
            policy,
            version: user.version,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn replace_role_authorization(
        &self,
        tenant_id: TenantId,
        actor_user_id: UserId,
        role_id: RoleId,
        policy: AuthorizationPolicy,
        expected_version: i64,
        reason: &str,
        idempotency_key: &str,
    ) -> Result<AuthorizationSettings, AppError> {
        self.replace_authorization(
            tenant_id,
            actor_user_id,
            "role",
            role_id,
            policy,
            expected_version,
            reason,
            idempotency_key,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn replace_user_authorization(
        &self,
        tenant_id: TenantId,
        actor_user_id: UserId,
        user_id: UserId,
        policy: AuthorizationPolicy,
        expected_version: i64,
        reason: &str,
        idempotency_key: &str,
    ) -> Result<AuthorizationSettings, AppError> {
        self.replace_authorization(
            tenant_id,
            actor_user_id,
            "user",
            user_id,
            policy,
            expected_version,
            reason,
            idempotency_key,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn replace_authorization(
        &self,
        tenant_id: TenantId,
        actor_user_id: UserId,
        subject_type: &str,
        subject_id: uuid::Uuid,
        policy: AuthorizationPolicy,
        expected_version: i64,
        reason: &str,
        idempotency_key: &str,
    ) -> Result<AuthorizationSettings, AppError> {
        validate_role_key(idempotency_key)?;
        policy.validate()?;
        let reason = reason.trim();
        if reason.is_empty() || reason.chars().count() > 500 {
            return Err(AppError::Validation(
                "授权变更原因须为 1～500 个字符".into(),
            ));
        }
        let request_hash = hash_role_request(
            "authorization.replace",
            tenant_id,
            &(subject_type, subject_id, &policy, expected_version, reason),
        )?;
        let mut tx = self.db.begin_identity().await?;
        match tx
            .claim_idempotency(tenant_id, idempotency_key, &request_hash)
            .await?
        {
            crate::repository::IdempotencyClaim::Replay(json) => {
                return serde_json::from_str(&json)
                    .map_err(|e| AppError::Storage(format!("幂等授权结果无法解析：{e}")));
            }
            crate::repository::IdempotencyClaim::New => {}
        }
        self.lock_identity_tenant(&mut tx, tenant_id).await?;
        let current_version = match subject_type {
            "role" => {
                let role = self.lock_role(&mut tx, tenant_id, subject_id).await?;
                if role.version != expected_version {
                    return Err(role_version_conflict(&role, expected_version));
                }
                role.version
            }
            "user" => {
                let user = self
                    .lock_user(&mut tx, tenant_id, subject_id, expected_version)
                    .await?;
                user.version
            }
            _ => return Err(AppError::Validation("未知授权主体".into())),
        };
        let previous = tx
            .authorization_for_subject(tenant_id, subject_type, subject_id)
            .await?;
        let affected = if subject_type == "role" {
            tx.list_role_user_ids(tenant_id, subject_id).await?
        } else {
            vec![subject_id]
        };
        let version = tx
            .replace_authorization(tenant_id, subject_type, subject_id, &policy)
            .await?;
        let response = serde_json::to_string(&AuthorizationSettings {
            policy: policy.clone(),
            version,
        })
        .map_err(|e| AppError::Storage(format!("授权响应无法序列化：{e}")))?;
        tx.append_audit(&audit_event(
            tenant_id,
            Some(actor_user_id),
            "authorization.updated",
            subject_type,
            subject_id,
            serde_json::json!({
                "reason": reason,
                "previous": previous,
                "current": policy,
                "from_version": current_version,
                "version": version,
                "affected_user_ids": affected,
            }),
        ))
        .await?;
        tx.save_idempotency_response(tenant_id, idempotency_key, &response)
            .await?;
        tx.commit().await?;
        Ok(AuthorizationSettings { policy, version })
    }

    /// 按登录名查用户（用户管理/引导账号检查用）。
    pub async fn find_user_by_login(
        &self,
        login_name: &str,
    ) -> Result<Option<UserAccount>, AppError> {
        self.db.find_user_by_login(login_name).await
    }

    async fn require_user(
        &self,
        tenant_id: TenantId,
        user_id: UserId,
    ) -> Result<ManagedUser, AppError> {
        self.db
            .find_managed_user(tenant_id, user_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("用户 {user_id} 不存在或不属于当前账套")))
    }

    async fn lock_identity_tenant(
        &self,
        tx: &mut Box<dyn IdentityTransaction>,
        tenant_id: TenantId,
    ) -> Result<(), AppError> {
        if tx.lock_identity_tenant(tenant_id).await? {
            Ok(())
        } else {
            Err(AppError::NotFound(format!("账套 {tenant_id} 不存在")))
        }
    }

    async fn lock_role(
        &self,
        tx: &mut Box<dyn IdentityTransaction>,
        tenant_id: TenantId,
        role_id: RoleId,
    ) -> Result<Role, AppError> {
        tx.lock_role(tenant_id, role_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("角色 {role_id} 不存在或不属于当前账套")))
    }

    async fn lock_user_unchecked(
        &self,
        tx: &mut Box<dyn IdentityTransaction>,
        tenant_id: TenantId,
        user_id: UserId,
    ) -> Result<ManagedUser, AppError> {
        tx.lock_user(tenant_id, user_id).await?.ok_or_else(|| {
            AppError::Storage(format!("角色分配引用的用户 {user_id} 不属于当前账套"))
        })
    }

    async fn lock_user(
        &self,
        tx: &mut Box<dyn IdentityTransaction>,
        tenant_id: TenantId,
        user_id: UserId,
        expected_version: i64,
    ) -> Result<ManagedUser, AppError> {
        let current = tx
            .lock_user(tenant_id, user_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("用户 {user_id} 不存在或不属于当前账套")))?;
        if expected_version != current.version {
            return Err(AppError::Conflict(format!(
                "用户数据已被修改：当前版本 {}，请求版本 {}",
                current.version, expected_version
            )));
        }
        Ok(current)
    }

    async fn resolve_roles(
        &self,
        tenant_id: TenantId,
        role_codes: &[&str],
    ) -> Result<(Vec<RoleId>, Vec<String>), AppError> {
        let roles = self.db.list_roles(tenant_id).await?;
        let mut ids = Vec::new();
        let mut codes = Vec::new();
        for code in role_codes {
            if codes.iter().any(|existing| existing == code) {
                continue;
            }
            let role = roles
                .iter()
                .find(|role| role.role_code == *code)
                .ok_or_else(|| AppError::NotFound(format!("角色 {code}（请先初始化默认角色）")))?;
            ids.push(role.id);
            codes.push((*code).to_string());
        }
        Ok((ids, codes))
    }
}

impl Role {
    fn can(&self, permission: &str) -> bool {
        self.permissions.iter().any(|p| p == permission)
    }
}

impl DefaultRole {
    fn to_role(&self, tenant_id: TenantId) -> Role {
        Role {
            id: new_id(),
            tenant_id,
            role_code: self.code.to_string(),
            role_name: self.name.to_string(),
            permissions: self.permissions.iter().map(|p| p.to_string()).collect(),
            version: 1,
            deleted_at: None,
        }
    }
}

fn validate_role_key(key: &str) -> Result<(), AppError> {
    if key.trim().is_empty() || key.chars().count() > 200 {
        return Err(AppError::Validation(
            "Idempotency-Key 不能为空且不超过 200 字符".into(),
        ));
    }
    Ok(())
}

fn validate_new_role(input: &mut NewRole) -> Result<(), AppError> {
    input.role_code = input.role_code.trim().to_string();
    input.role_name = input.role_name.trim().to_string();
    if input.role_code.is_empty()
        || input.role_code.chars().count() > 40
        || !input
            .role_code
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        || !input
            .role_code
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
    {
        return Err(AppError::Validation(
            "角色编码须为 1～40 位字母、数字、下划线或连字符，且以字母或数字开头".into(),
        ));
    }
    if DEFAULT_ROLES
        .iter()
        .any(|default| default.code == input.role_code)
    {
        return Err(AppError::Validation(
            "内置角色编码禁止用于自定义角色".into(),
        ));
    }
    input.permissions = normalize_permissions(&input.permissions)?;
    validate_role_update(&mut RoleUpdate {
        role_name: input.role_name.clone(),
        permissions: input.permissions.clone(),
    })?;
    input.role_name = input.role_name.trim().to_string();
    Ok(())
}

fn validate_role_update(input: &mut RoleUpdate) -> Result<(), AppError> {
    input.role_name = input.role_name.trim().to_string();
    if input.role_name.is_empty() || input.role_name.chars().count() > 120 {
        return Err(AppError::Validation("角色名称须为 1～120 个字符".into()));
    }
    input.permissions = normalize_permissions(&input.permissions)?;
    Ok(())
}

fn normalize_permissions(permissions: &[String]) -> Result<Vec<String>, AppError> {
    let mut normalized = Vec::new();
    for permission in permissions {
        if !permission::ALL.contains(&permission.as_str()) {
            return Err(AppError::Validation(format!(
                "未知权限点 {permission}；权限必须来自服务端注册表"
            )));
        }
        if !normalized.iter().any(|existing| existing == permission) {
            normalized.push(permission.clone());
        }
    }
    normalized.sort();
    Ok(normalized)
}

fn role_version_conflict(role: &Role, expected_version: i64) -> AppError {
    AppError::Conflict(format!(
        "角色数据已被修改：当前版本 {}，请求版本 {}",
        role.version, expected_version
    ))
}

fn hash_role_request<T: serde::Serialize>(
    action: &str,
    tenant_id: TenantId,
    request: &T,
) -> Result<String, AppError> {
    let bytes = serde_json::to_vec(&(action, tenant_id, request))
        .map_err(|e| AppError::Validation(format!("角色请求无法序列化：{e}")))?;
    Ok(hex::encode(Sha256::digest(bytes)))
}

async fn save_role_response<T: serde::Serialize>(
    tx: &mut Box<dyn IdentityTransaction>,
    tenant_id: TenantId,
    idempotency_key: &str,
    response: &T,
) -> Result<(), AppError> {
    let response = serde_json::to_string(response)
        .map_err(|e| AppError::Storage(format!("身份响应无法序列化：{e}")))?;
    tx.save_idempotency_response(tenant_id, idempotency_key, &response)
        .await
}

fn audit_event(
    tenant_id: TenantId,
    actor_user_id: Option<UserId>,
    action: &str,
    target_type: &str,
    target_id: uuid::Uuid,
    detail: serde_json::Value,
) -> AuditEvent {
    AuditEvent {
        id: new_id(),
        tenant_id,
        actor_user_id,
        action: action.to_string(),
        target_type: target_type.to_string(),
        target_id,
        detail,
        occurred_at: OffsetDateTime::now_utc(),
    }
}

/// Argon2id 哈希明文密码。
fn hash_password(password: &str) -> Result<String, AppError> {
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map(|hash| hash.to_string())
        .map_err(|e| AppError::Storage(format!("密码哈希失败：{e}")))
}

/// 校验明文密码与 Argon2id 哈希。
fn verify_password(password: &str, hash: &str) -> bool {
    let parsed = match argon2::PasswordHash::new(hash) {
        Ok(parsed) => parsed,
        Err(_) => return false,
    };
    Argon2::default()
        .verify_password(password.as_bytes(), &parsed)
        .is_ok()
}

fn hash_token(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

/// 32 字节随机会话令牌（十六进制 64 字符）。
fn random_token() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    hex::encode(bytes)
}

fn random_pairing_code() -> String {
    const ALPHABET: &[u8] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
    let mut bytes = [0u8; 10];
    OsRng.fill_bytes(&mut bytes);
    bytes
        .iter()
        .map(|byte| ALPHABET[usize::from(byte % ALPHABET.len() as u8)] as char)
        .collect()
}
