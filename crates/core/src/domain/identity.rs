//! 身份与权限：用户、角色、权限点（规格 11.1、26）。
//!
//! 权限点是固定的字符串常量（`permission::` 前缀），服务端路由按它做检查；
//! 角色是权限点的集合。默认角色目录见 [`DEFAULT_ROLES`]。

use crate::domain::ids::{new_id, RoleId, TeamId, TenantId, UserId};
use serde::{Deserialize, Serialize};

/// 权限点常量（规格 26.2 命名规则：`模块.资源.动作`）。
pub mod permission {
    pub const SKU_MANAGE: &str = "master.sku.manage";
    pub const PARTNER_MANAGE: &str = "master.partner.manage";
    pub const INVENTORY_RECEIVE: &str = "inventory.receive";
    pub const INVENTORY_ISSUE: &str = "inventory.issue";
    pub const INVENTORY_RESERVE: &str = "inventory.reserve";
    pub const INVENTORY_ADJUST: &str = "inventory.adjust";
    pub const QUALITY_APPROVE: &str = "quality.inspection.approve";
    pub const INVENTORY_VIEW: &str = "inventory.view";
    pub const PURCHASE_MANAGE: &str = "purchase.order.manage";
    pub const SALES_MANAGE: &str = "sales.order.manage";
    ///  legacy 财务综合权限，仍用于销售/采购审批等既有敏感操作。
    pub const FINANCE_MANAGE: &str = "finance.payment.manage";
    /// 财务只读权限：列表、账龄、导出和财务 AI 概览。
    pub const FINANCE_VIEW: &str = "finance.view";
    /// 收付款过账权限；不包含冲销权。
    pub const FINANCE_PAYMENT_POST: &str = "finance.payment.post";
    /// 整笔退款/冲销权限；与收付款过账独立。
    pub const FINANCE_REVERSAL_POST: &str = "finance.reversal.post";
    pub const REPORT_VIEW: &str = "report.view";
    pub const PRINT_DOCUMENT: &str = "document.print";
    pub const AI_INVOKE: &str = "ai.invoke";
    pub const ADMIN_MANAGE: &str = "admin.user.manage";
    pub const BACKUP_MANAGE: &str = "system.backup.manage";

    /// 全部权限点（admin 角色使用）。
    pub const ALL: &[&str] = &[
        SKU_MANAGE,
        PARTNER_MANAGE,
        INVENTORY_RECEIVE,
        INVENTORY_ISSUE,
        INVENTORY_RESERVE,
        INVENTORY_ADJUST,
        QUALITY_APPROVE,
        INVENTORY_VIEW,
        PURCHASE_MANAGE,
        SALES_MANAGE,
        FINANCE_MANAGE,
        FINANCE_VIEW,
        FINANCE_PAYMENT_POST,
        FINANCE_REVERSAL_POST,
        REPORT_VIEW,
        PRINT_DOCUMENT,
        AI_INVOKE,
        ADMIN_MANAGE,
        BACKUP_MANAGE,
    ];
}

/// 默认角色（规格 26.1）：编码 → 名称 → 权限点集合。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultRole {
    pub code: &'static str,
    pub name: &'static str,
    pub permissions: &'static [&'static str],
}

/// 首次初始化时种入的默认角色目录。
pub const DEFAULT_ROLES: &[DefaultRole] = &[
    DefaultRole {
        code: "admin",
        name: "管理员",
        permissions: permission::ALL,
    },
    DefaultRole {
        code: "manager",
        name: "经理",
        permissions: &[
            permission::SKU_MANAGE,
            permission::PARTNER_MANAGE,
            permission::INVENTORY_VIEW,
            permission::INVENTORY_ADJUST,
            permission::QUALITY_APPROVE,
            permission::INVENTORY_RESERVE,
            permission::PURCHASE_MANAGE,
            permission::SALES_MANAGE,
            permission::FINANCE_MANAGE,
            permission::FINANCE_VIEW,
            permission::FINANCE_PAYMENT_POST,
            permission::FINANCE_REVERSAL_POST,
            permission::REPORT_VIEW,
            permission::PRINT_DOCUMENT,
            permission::AI_INVOKE,
        ],
    },
    DefaultRole {
        code: "sales",
        name: "销售",
        permissions: &[
            permission::PARTNER_MANAGE,
            permission::INVENTORY_VIEW,
            permission::INVENTORY_RESERVE,
            permission::SALES_MANAGE,
            permission::PRINT_DOCUMENT,
            permission::AI_INVOKE,
        ],
    },
    DefaultRole {
        code: "purchaser",
        name: "采购",
        permissions: &[
            permission::PARTNER_MANAGE,
            permission::INVENTORY_VIEW,
            permission::PURCHASE_MANAGE,
            permission::PRINT_DOCUMENT,
            permission::AI_INVOKE,
        ],
    },
    DefaultRole {
        code: "warehouse",
        name: "仓管",
        permissions: &[
            permission::INVENTORY_RECEIVE,
            permission::INVENTORY_ISSUE,
            permission::INVENTORY_RESERVE,
            permission::INVENTORY_ADJUST,
            permission::INVENTORY_VIEW,
            permission::PRINT_DOCUMENT,
        ],
    },
    DefaultRole {
        code: "finance",
        name: "财务",
        permissions: &[
            permission::INVENTORY_VIEW,
            permission::FINANCE_MANAGE,
            permission::FINANCE_VIEW,
            permission::FINANCE_PAYMENT_POST,
            permission::FINANCE_REVERSAL_POST,
            permission::REPORT_VIEW,
            permission::PRINT_DOCUMENT,
        ],
    },
];

/// 一个用户账号（跨租户身份）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserAccount {
    pub id: UserId,
    pub login_name: String,
    pub display_name: String,
    /// Argon2id 哈希；本地免密账号为 None。永不进入管理接口响应。
    #[serde(skip_serializing)]
    pub password_hash: Option<String>,
    pub status: UserStatus,
}

/// 用户管理视图：不包含密码哈希，并带角色、权限和审计版本。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedUser {
    pub id: UserId,
    pub login_name: String,
    pub display_name: String,
    pub status: UserStatus,
    pub role_codes: Vec<String>,
    pub permissions: Vec<String>,
    /// 用户管理审计的版本号；每次创建、状态或角色变更后递增。
    pub version: i64,
    /// 持久化授权版本；角色权限变化时递增，用于拒绝持有旧快照的会话。
    pub authz_version: i64,
}

impl ManagedUser {
    pub fn can(&self, permission: &str) -> bool {
        self.permissions.iter().any(|p| p == permission)
    }
}

/// 可展示给管理员的会话元数据；绝不包含令牌或其哈希。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub id: uuid::Uuid,
    pub user_id: UserId,
    pub login_name: String,
    pub display_name: String,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: time::OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub expires_at: time::OffsetDateTime,
    /// 签发时保存的用户授权版本；与租户成员当前版本不一致的会话立即失效。
    pub authz_version: i64,
    #[serde(default)]
    pub session_kind: SessionKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_name: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionKind {
    #[default]
    Desktop,
    Mobile,
}

impl SessionKind {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::Desktop => "desktop",
            Self::Mobile => "mobile",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "desktop" => Some(Self::Desktop),
            "mobile" => Some(Self::Mobile),
            _ => None,
        }
    }
}

/// 一次性手机配对码；只在签发响应中返回明文。
#[derive(Debug, Clone)]
pub struct MobilePairing {
    pub id: uuid::Uuid,
    pub tenant_id: TenantId,
    pub user_id: UserId,
    pub code: String,
    pub expires_at: time::OffsetDateTime,
}

#[derive(Debug, Clone)]
pub struct MobileSessionIssued {
    pub pairing: MobilePairing,
    pub session: IssuedMobileSession,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct IssuedMobileSession {
    pub token: String,
    pub session_id: uuid::Uuid,
    pub display_name: String,
    pub permissions: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserStatus {
    Active,
    Locked,
    Disabled,
}

impl UserStatus {
    /// 只有 active 账号可以建立或继续使用用户会话。
    pub fn can_authenticate(self) -> bool {
        self == UserStatus::Active
    }

    pub fn as_code(self) -> &'static str {
        match self {
            UserStatus::Active => "active",
            UserStatus::Locked => "locked",
            UserStatus::Disabled => "disabled",
        }
    }

    pub fn from_code(code: &str) -> Option<UserStatus> {
        match code {
            "active" => Some(UserStatus::Active),
            "locked" => Some(UserStatus::Locked),
            "disabled" => Some(UserStatus::Disabled),
            _ => None,
        }
    }
}

/// 一个角色（租户内）。
///
/// 自定义角色使用软删除：删除后保留角色、权限关联及审计引用，但不再出现在
/// 目录中，也不能再分配或修改。内置角色由编码目录识别，始终禁止修改和删除。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Role {
    pub id: RoleId,
    pub tenant_id: TenantId,
    pub role_code: String,
    pub role_name: String,
    pub permissions: Vec<String>,
    /// 乐观锁版本；创建为 1，每次修改或软删除递增。
    pub version: i64,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "time::serde::rfc3339::option"
    )]
    pub deleted_at: Option<time::OffsetDateTime>,
}

impl Role {
    pub fn is_builtin(&self) -> bool {
        DEFAULT_ROLES
            .iter()
            .any(|default| default.code == self.role_code)
    }
}

/// 新建自定义角色；内置角色编码保留给默认目录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewRole {
    pub role_code: String,
    pub role_name: String,
    pub permissions: Vec<String>,
}

/// 修改自定义角色名称和权限；角色编码不可变。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleUpdate {
    pub role_name: String,
    pub permissions: Vec<String>,
}

/// 租户内团队；编码在租户内唯一。成员替换会递增版本并撤销受影响会话。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Team {
    pub id: TeamId,
    pub tenant_id: TenantId,
    pub team_code: String,
    pub team_name: String,
    pub status: TeamStatus,
    pub member_user_ids: Vec<UserId>,
    pub version: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeamStatus {
    Active,
    Inactive,
}

impl TeamStatus {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Inactive => "inactive",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "active" => Some(Self::Active),
            "inactive" => Some(Self::Inactive),
            _ => None,
        }
    }
}

/// 持久化的租户团队成员关系。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamMember {
    pub tenant_id: TenantId,
    pub team_id: TeamId,
    pub user_id: UserId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewTeam {
    pub team_code: String,
    pub team_name: String,
}

impl NewTeam {
    pub fn validate(&self) -> Result<(), crate::AppError> {
        validate_team_code(&self.team_code)?;
        if self.team_name.trim().is_empty() || self.team_name.trim().chars().count() > 120 {
            return Err(crate::AppError::Validation(
                "团队名称不能为空且不能超过 120 个字符".into(),
            ));
        }
        Ok(())
    }
}

pub(crate) fn validate_team_code(code: &str) -> Result<(), crate::AppError> {
    let code = code.trim();
    if code.is_empty()
        || code.chars().count() > 40
        || !code
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
    {
        return Err(crate::AppError::Validation(
            "团队编码只能包含字母、数字、点、下划线和连字符，且不能超过 40 个字符".into(),
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScopeType {
    Tenant,
    Organization,
    Warehouse,
    Owner,
    Team,
    Explicit,
}

impl ScopeType {
    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "tenant" => Some(Self::Tenant),
            "organization" => Some(Self::Organization),
            "warehouse" => Some(Self::Warehouse),
            "owner" => Some(Self::Owner),
            "team" => Some(Self::Team),
            "explicit" => Some(Self::Explicit),
            _ => None,
        }
    }

    pub fn as_code(self) -> &'static str {
        match self {
            Self::Tenant => "tenant",
            Self::Organization => "organization",
            Self::Warehouse => "warehouse",
            Self::Owner => "owner",
            Self::Team => "team",
            Self::Explicit => "explicit",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessEffect {
    Allow,
    Deny,
}

impl AccessEffect {
    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "allow" => Some(Self::Allow),
            "deny" => Some(Self::Deny),
            _ => None,
        }
    }

    pub fn as_code(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Deny => "deny",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DataScopeRule {
    pub resource: String,
    pub scope_type: ScopeType,
    pub scope_key: Option<String>,
    pub effect: AccessEffect,
}

impl DataScopeRule {
    pub fn allow(resource: &str, scope_type: ScopeType, scope_key: Option<String>) -> Self {
        Self {
            resource: resource.to_string(),
            scope_type,
            scope_key,
            effect: AccessEffect::Allow,
        }
    }

    pub fn deny(resource: &str, scope_type: ScopeType, scope_key: Option<String>) -> Self {
        Self {
            resource: resource.to_string(),
            scope_type,
            scope_key,
            effect: AccessEffect::Deny,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FieldPermissionRule {
    pub field: String,
    pub effect: AccessEffect,
}

pub const AUTHORIZATION_RESOURCES: &[&str] = &[
    "*",
    "warehouse",
    "sku",
    "reel",
    "reel_asset",
    "partner",
    "purchase_order",
    "goods_receipt",
    "purchase_return",
    "sales_quote",
    "sales_order",
    "sales_return",
    "fulfillment_plan",
    "fulfillment_delivery",
    "transfer_order",
    "stock_count",
    "partner_statement",
    "adjustment",
    "finance_document",
    "payment",
    "invoice_request",
    "invoice_handoff",
    "external_invoice",
    "fulfillment_task",
    "sales_delivery",
    "shipment",
    "delivery_signoff",
    "delivery_exception",
    "quality_inspection",
    "attachment",
    "audit_event",
];

pub const SENSITIVE_FIELDS: &[&str] = &[
    "*",
    "inventory.cost",
    "moving_average_cost",
    "recent_purchase_price",
    "supplier_discount",
    "purchase_price",
    "sales_margin",
    "sales.unit_price",
    "partner.credit_limit",
    "partner.tax_identifier",
    "partner.phone",
    "partner.email",
    "finance.amount",
    "payment_account",
];

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorizationPolicy {
    #[serde(default)]
    pub data_scopes: Vec<DataScopeRule>,
    #[serde(default)]
    pub field_permissions: Vec<FieldPermissionRule>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthorizationSettings {
    pub policy: AuthorizationPolicy,
    pub version: i64,
}

impl AuthorizationPolicy {
    pub fn unrestricted() -> Self {
        Self {
            data_scopes: vec![DataScopeRule::allow("*", ScopeType::Tenant, None)],
            field_permissions: vec![FieldPermissionRule {
                field: "*".into(),
                effect: AccessEffect::Allow,
            }],
        }
    }

    fn resource_matches(rule: &DataScopeRule, resource: &str) -> bool {
        rule.resource == "*" || rule.resource == resource
    }

    fn scope_matches(
        rule: &DataScopeRule,
        actor_user_id: UserId,
        organization_id: Option<crate::domain::ids::OrganizationId>,
        warehouse_id: Option<crate::domain::ids::WarehouseId>,
        owner_user_id: Option<UserId>,
        team_ids: &[String],
        object_id: Option<uuid::Uuid>,
    ) -> bool {
        let key = rule.scope_key.as_deref();
        match rule.scope_type {
            ScopeType::Tenant => true,
            ScopeType::Organization => key
                .and_then(|key| uuid::Uuid::parse_str(key).ok())
                .zip(organization_id)
                .is_some_and(|(allowed, actual)| allowed == actual),
            ScopeType::Warehouse => key
                .and_then(|key| uuid::Uuid::parse_str(key).ok())
                .zip(warehouse_id)
                .is_some_and(|(allowed, actual)| allowed == actual),
            ScopeType::Owner => match key {
                None | Some("*") => owner_user_id == Some(actor_user_id),
                Some(key) => key
                    .parse::<uuid::Uuid>()
                    .ok()
                    .zip(owner_user_id)
                    .is_some_and(|(allowed, actual)| allowed == actual),
            },
            ScopeType::Team => key.is_some_and(|key| team_ids.iter().any(|team| team == key)),
            ScopeType::Explicit => key
                .and_then(|key| uuid::Uuid::parse_str(key).ok())
                .zip(object_id)
                .is_some_and(|(allowed, actual)| allowed == actual),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn allows(
        &self,
        actor_user_id: UserId,
        resource: &str,
        organization_id: Option<crate::domain::ids::OrganizationId>,
        warehouse_id: Option<crate::domain::ids::WarehouseId>,
        owner_user_id: Option<UserId>,
        team_ids: &[String],
        object_id: Option<uuid::Uuid>,
    ) -> bool {
        let mut allowed = false;
        for rule in &self.data_scopes {
            if !Self::resource_matches(rule, resource) {
                continue;
            }
            if Self::scope_matches(
                rule,
                actor_user_id,
                organization_id,
                warehouse_id,
                owner_user_id,
                team_ids,
                object_id,
            ) {
                match rule.effect {
                    AccessEffect::Deny => return false,
                    AccessEffect::Allow => allowed = true,
                }
            } else if rule.effect == AccessEffect::Deny
                && matches!(rule.scope_type, ScopeType::Owner | ScopeType::Team)
            {
                // 缺少负责人或团队上下文时，拒绝规则不能因无法匹配而被绕过。
                return false;
            }
        }
        allowed
    }

    pub fn allows_organization(
        &self,
        actor_user_id: UserId,
        resource: &str,
        organization_id: crate::domain::ids::OrganizationId,
    ) -> bool {
        self.allows(
            actor_user_id,
            resource,
            Some(organization_id),
            None,
            None,
            &[],
            None,
        )
    }

    pub fn allows_warehouse(
        &self,
        actor_user_id: UserId,
        resource: &str,
        organization_id: crate::domain::ids::OrganizationId,
        warehouse_id: crate::domain::ids::WarehouseId,
    ) -> bool {
        self.allows(
            actor_user_id,
            resource,
            Some(organization_id),
            Some(warehouse_id),
            None,
            &[],
            None,
        )
    }

    pub fn allows_owned(
        &self,
        actor_user_id: UserId,
        resource: &str,
        organization_id: crate::domain::ids::OrganizationId,
        owner_user_id: UserId,
    ) -> bool {
        self.allows(
            actor_user_id,
            resource,
            Some(organization_id),
            None,
            Some(owner_user_id),
            &[],
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn allows_object(
        &self,
        actor_user_id: UserId,
        resource: &str,
        organization_id: crate::domain::ids::OrganizationId,
        warehouse_id: Option<crate::domain::ids::WarehouseId>,
        owner_user_id: Option<UserId>,
        team_ids: &[String],
        object_id: uuid::Uuid,
    ) -> bool {
        self.allows(
            actor_user_id,
            resource,
            Some(organization_id),
            warehouse_id,
            owner_user_id,
            team_ids,
            Some(object_id),
        )
    }

    /// 写入使用更严格约束：先应用读取并集与拒绝优先，再要求所有已匹配的
    /// 非租户允许范围同时命中，避免“负责人或团队”在写操作中被拓宽为并集。
    #[allow(clippy::too_many_arguments)]
    pub fn allows_write_object(
        &self,
        actor_user_id: UserId,
        resource: &str,
        organization_id: crate::domain::ids::OrganizationId,
        warehouse_id: Option<crate::domain::ids::WarehouseId>,
        owner_user_id: Option<UserId>,
        team_ids: &[String],
        object_id: uuid::Uuid,
    ) -> bool {
        if !self.allows_object(
            actor_user_id,
            resource,
            organization_id,
            warehouse_id,
            owner_user_id,
            team_ids,
            object_id,
        ) {
            return false;
        }
        self.data_scopes.iter().all(|rule| {
            if !Self::resource_matches(rule, resource)
                || rule.effect != AccessEffect::Allow
                || rule.scope_type == ScopeType::Tenant
            {
                return true;
            }
            Self::scope_matches(
                rule,
                actor_user_id,
                Some(organization_id),
                warehouse_id,
                owner_user_id,
                team_ids,
                Some(object_id),
            )
        })
    }

    pub fn validate(&self) -> Result<(), crate::AppError> {
        for rule in &self.data_scopes {
            if !AUTHORIZATION_RESOURCES.contains(&rule.resource.as_str()) {
                return Err(crate::AppError::Validation(format!(
                    "未知数据范围资源 {}",
                    rule.resource
                )));
            }
            let key = rule.scope_key.as_deref().unwrap_or("");
            match rule.scope_type {
                ScopeType::Tenant | ScopeType::Owner if key.is_empty() || key == "*" => {}
                ScopeType::Owner
                | ScopeType::Organization
                | ScopeType::Warehouse
                | ScopeType::Team
                | ScopeType::Explicit
                    if !key.is_empty() && uuid::Uuid::parse_str(key).is_ok() => {}
                ScopeType::Organization | ScopeType::Warehouse | ScopeType::Explicit => {
                    return Err(crate::AppError::Validation(format!(
                        "{} 范围必须填写有效的对象 ID",
                        rule.scope_type.as_code()
                    )));
                }
                ScopeType::Team => {
                    return Err(crate::AppError::Validation(
                        "团队范围必须填写有效的团队 ID".into(),
                    ));
                }
                ScopeType::Owner => {
                    return Err(crate::AppError::Validation(
                        "负责人范围只能留空、填写 * 或有效的用户 ID".into(),
                    ));
                }
                ScopeType::Tenant => {
                    return Err(crate::AppError::Validation(
                        "租户范围不能指定对象 ID".into(),
                    ));
                }
            }
        }
        for rule in &self.field_permissions {
            if !SENSITIVE_FIELDS.contains(&rule.field.as_str()) {
                return Err(crate::AppError::Validation(format!(
                    "未知敏感字段 {}",
                    rule.field
                )));
            }
        }
        Ok(())
    }

    pub fn allows_field(&self, field: &str) -> bool {
        if self.field_permissions.iter().any(|rule| {
            (rule.field == field || rule.field == "*") && rule.effect == AccessEffect::Deny
        }) {
            return false;
        }
        self.field_permissions.iter().any(|rule| {
            (rule.field == field || rule.field == "*") && rule.effect == AccessEffect::Allow
        })
    }
}

/// 校验通过后的会话上下文：路由层用它做权限检查和审计署名。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthContext {
    pub tenant_id: TenantId,
    pub user_id: UserId,
    pub display_name: String,
    pub permissions: Vec<String>,
    #[serde(default)]
    pub authorization: AuthorizationPolicy,
    /// 当前租户内活跃团队的有效成员关系；仅由认证仓储加载。
    #[serde(default)]
    pub team_ids: Vec<TeamId>,
}

impl AuthContext {
    pub fn can(&self, permission: &str) -> bool {
        self.permissions.iter().any(|p| p == permission)
    }

    pub fn allows_organization(
        &self,
        resource: &str,
        organization_id: crate::domain::ids::OrganizationId,
    ) -> bool {
        self.authorization
            .allows_organization(self.user_id, resource, organization_id)
    }

    pub fn allows_warehouse(
        &self,
        resource: &str,
        organization_id: crate::domain::ids::OrganizationId,
        warehouse_id: crate::domain::ids::WarehouseId,
    ) -> bool {
        self.authorization
            .allows_warehouse(self.user_id, resource, organization_id, warehouse_id)
    }

    pub fn allows_owned(
        &self,
        resource: &str,
        organization_id: crate::domain::ids::OrganizationId,
        owner_user_id: UserId,
    ) -> bool {
        self.authorization
            .allows_owned(self.user_id, resource, organization_id, owner_user_id)
    }

    pub fn allows_object(
        &self,
        resource: &str,
        organization_id: crate::domain::ids::OrganizationId,
        warehouse_id: Option<crate::domain::ids::WarehouseId>,
        owner_user_id: Option<UserId>,
        team_ids: &[String],
        object_id: uuid::Uuid,
    ) -> bool {
        self.authorization.allows_object(
            self.user_id,
            resource,
            organization_id,
            warehouse_id,
            owner_user_id,
            team_ids,
            object_id,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn allows_write_object(
        &self,
        resource: &str,
        organization_id: crate::domain::ids::OrganizationId,
        warehouse_id: Option<crate::domain::ids::WarehouseId>,
        owner_user_id: Option<UserId>,
        object_id: uuid::Uuid,
    ) -> bool {
        self.allows_write_object_with_team(
            resource,
            organization_id,
            warehouse_id,
            owner_user_id,
            None,
            object_id,
        )
    }

    /// 与读取不同，团队写范围必须同时命中对象团队和操作人的有效团队成员关系。
    /// 这样可以避免操作人同属多个团队时，仅凭其中一个团队写入另一团队的单据。
    #[allow(clippy::too_many_arguments)]
    pub fn allows_write_object_with_team(
        &self,
        resource: &str,
        organization_id: crate::domain::ids::OrganizationId,
        warehouse_id: Option<crate::domain::ids::WarehouseId>,
        owner_user_id: Option<UserId>,
        object_team_id: Option<TeamId>,
        object_id: uuid::Uuid,
    ) -> bool {
        let team_ids: Vec<String> = object_team_id
            .filter(|team_id| self.team_ids.contains(team_id))
            .into_iter()
            .map(|team_id| team_id.to_string())
            .collect();
        self.authorization.allows_write_object(
            self.user_id,
            resource,
            organization_id,
            warehouse_id,
            owner_user_id,
            &team_ids,
            object_id,
        )
    }

    pub fn allows_field(&self, field: &str) -> bool {
        self.authorization.allows_field(field)
    }

    /// 没有权限时返回统一的授权错误。
    pub fn require(&self, permission: &str) -> Result<(), crate::AppError> {
        if self.can(permission) {
            Ok(())
        } else {
            Err(crate::AppError::Forbidden(format!(
                "{permission}（需要管理员分配角色）"
            )))
        }
    }
}

/// 创建用户账号的输入。
#[derive(Debug, Clone)]
pub struct NewUser {
    pub login_name: String,
    pub display_name: String,
    /// 明文密码（服务里完成哈希）；None 表示本地免密账号。
    pub password: Option<String>,
}

impl UserAccount {
    pub fn create(
        input: NewUser,
        password_hash: Option<String>,
    ) -> Result<UserAccount, crate::domain::DomainError> {
        let login_name = input.login_name.trim().to_string();
        let display_name = input.display_name.trim().to_string();
        if login_name.is_empty() {
            return Err(crate::domain::DomainError::BalanceInvariant(
                "登录名不能为空".into(),
            ));
        }
        if !login_name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
        {
            return Err(crate::domain::DomainError::BalanceInvariant(
                "登录名只能包含字母、数字、点、下划线和连字符".into(),
            ));
        }
        if display_name.is_empty() {
            return Err(crate::domain::DomainError::BalanceInvariant(
                "显示名不能为空".into(),
            ));
        }
        Ok(UserAccount {
            id: new_id(),
            login_name,
            display_name,
            password_hash,
            status: UserStatus::Active,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authorization_defaults_to_deny_and_deny_rules_win() {
        let actor = new_id();
        let organization = new_id();
        let warehouse = new_id();
        let other_warehouse = new_id();
        let policy = AuthorizationPolicy {
            data_scopes: vec![
                DataScopeRule::allow("reel", ScopeType::Tenant, None),
                DataScopeRule::deny("reel", ScopeType::Warehouse, Some(warehouse.to_string())),
                DataScopeRule::allow("sales_order", ScopeType::Owner, Some("*".into())),
            ],
            field_permissions: vec![
                FieldPermissionRule {
                    field: "*".into(),
                    effect: AccessEffect::Allow,
                },
                FieldPermissionRule {
                    field: "inventory.cost".into(),
                    effect: AccessEffect::Deny,
                },
            ],
        };
        assert!(policy.allows_organization(actor, "reel", organization));
        assert!(policy.allows_warehouse(actor, "reel", organization, other_warehouse));
        assert!(!policy.allows_warehouse(actor, "reel", organization, warehouse));
        assert!(policy.allows_owned(actor, "sales_order", organization, actor));
        assert!(!policy.allows_owned(actor, "sales_order", organization, new_id()));
        assert!(policy.allows_field("partner.phone"));
        assert!(!policy.allows_field("inventory.cost"));
        let field_deny = AuthorizationPolicy {
            data_scopes: Vec::new(),
            field_permissions: vec![
                FieldPermissionRule {
                    field: "*".into(),
                    effect: AccessEffect::Allow,
                },
                FieldPermissionRule {
                    field: "*".into(),
                    effect: AccessEffect::Deny,
                },
                FieldPermissionRule {
                    field: "partner.phone".into(),
                    effect: AccessEffect::Allow,
                },
            ],
        };
        assert!(!field_deny.allows_field("partner.phone"));
        assert!(!AuthorizationPolicy::default().allows_organization(actor, "reel", organization));
        assert!(!AuthorizationPolicy::default().allows_field("phone"));
    }

    #[test]
    fn ownership_denies_fail_closed_without_object_context() {
        let actor = new_id();
        let organization = new_id();
        for scope_type in [ScopeType::Owner, ScopeType::Team] {
            let policy = AuthorizationPolicy {
                data_scopes: vec![
                    DataScopeRule::allow("sales_order", ScopeType::Tenant, None),
                    DataScopeRule::deny("sales_order", scope_type, Some(new_id().to_string())),
                ],
                field_permissions: Vec::new(),
            };
            assert!(!policy.allows_object(
                actor,
                "sales_order",
                organization,
                None,
                None,
                &[],
                new_id(),
            ));
        }
    }

    #[test]
    fn authorization_rejects_unknown_codes_and_invalid_scope_keys() {
        let warehouse = new_id();
        let valid = AuthorizationPolicy {
            data_scopes: vec![
                DataScopeRule::allow("reel", ScopeType::Warehouse, Some(warehouse.to_string())),
                DataScopeRule::deny("sales_order", ScopeType::Owner, None),
            ],
            field_permissions: vec![FieldPermissionRule {
                field: "inventory.cost".into(),
                effect: AccessEffect::Allow,
            }],
        };
        assert!(valid.validate().is_ok());

        let mut invalid = valid.clone();
        invalid.data_scopes[0].resource = "inventroy".into();
        assert!(invalid.validate().is_err());
        let mut invalid = valid.clone();
        invalid.data_scopes[0].scope_key = None;
        assert!(invalid.validate().is_err());
        let mut invalid = valid;
        invalid.field_permissions[0].field = "secret".into();
        assert!(invalid.validate().is_err());
    }

    #[test]
    fn operational_print_roles_keep_the_independent_print_permission() {
        let role = |code| DEFAULT_ROLES.iter().find(|role| role.code == code).unwrap();
        for code in ["warehouse", "finance"] {
            assert!(role(code).permissions.contains(&permission::PRINT_DOCUMENT));
        }
        assert!(!role("warehouse")
            .permissions
            .contains(&permission::FINANCE_VIEW));
    }

    #[test]
    fn finance_permissions_are_registered_and_defaults_keep_actions_separate() {
        for permission in [
            permission::FINANCE_VIEW,
            permission::FINANCE_PAYMENT_POST,
            permission::FINANCE_REVERSAL_POST,
        ] {
            assert!(permission::ALL.contains(&permission));
        }
        let role = |code| DEFAULT_ROLES.iter().find(|role| role.code == code).unwrap();
        for code in ["admin", "manager", "finance"] {
            let permissions = role(code).permissions;
            assert!(permissions.contains(&permission::FINANCE_VIEW));
            assert!(permissions.contains(&permission::FINANCE_PAYMENT_POST));
            assert!(permissions.contains(&permission::FINANCE_REVERSAL_POST));
        }
        for code in ["sales", "purchaser", "warehouse"] {
            assert!(!role(code).permissions.contains(&permission::FINANCE_VIEW));
        }
        assert_ne!(permission::FINANCE_VIEW, permission::FINANCE_MANAGE);
        assert_ne!(
            permission::FINANCE_PAYMENT_POST,
            permission::FINANCE_REVERSAL_POST
        );
    }
}
