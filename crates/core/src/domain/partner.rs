//! 业务伙伴：客户、供应商（规格 3.4、22.4）。
//!
//! 报价、采购订单、销售订单、应收应付都引用这里的 partner_id。

use crate::domain::ids::{new_id, PartnerId, TenantId, UserId};
use crate::domain::quantity::Money;
use crate::domain::DomainError;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// 伙伴类型。`both` 表示既是客户又是供应商。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PartnerType {
    Customer,
    Supplier,
    Both,
}

impl PartnerType {
    pub fn as_code(self) -> &'static str {
        match self {
            PartnerType::Customer => "customer",
            PartnerType::Supplier => "supplier",
            PartnerType::Both => "both",
        }
    }

    pub fn from_code(code: &str) -> Option<PartnerType> {
        match code {
            "customer" => Some(PartnerType::Customer),
            "supplier" => Some(PartnerType::Supplier),
            "both" => Some(PartnerType::Both),
            _ => None,
        }
    }
}

/// 伙伴状态。被冻结（blocked）的伙伴不能开新单，已有单据不受影响。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PartnerStatus {
    Active,
    Blocked,
}

impl PartnerStatus {
    pub fn as_code(self) -> &'static str {
        match self {
            PartnerStatus::Active => "active",
            PartnerStatus::Blocked => "blocked",
        }
    }

    pub fn from_code(code: &str) -> Option<PartnerStatus> {
        match code {
            "active" => Some(PartnerStatus::Active),
            "blocked" => Some(PartnerStatus::Blocked),
            _ => None,
        }
    }
}

/// 一个业务伙伴。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BusinessPartner {
    pub id: PartnerId,
    pub tenant_id: TenantId,
    pub partner_code: String,
    pub partner_type: PartnerType,
    /// 工商注册全称。
    pub legal_name: String,
    /// 界面显示名（简称）。
    pub display_name: String,
    pub tax_identifier: Option<String>,
    pub phone: Option<String>,
    pub email: Option<String>,
    /// 付款/收款账期（天）。
    pub payment_term_days: u32,
    /// 信用额度（0 表示不启用信用控制）。
    pub credit_limit: Money,
    pub status: PartnerStatus,
    /// 乐观锁版本号。
    pub version: i64,
}

/// 编辑伙伴资料的命令。
///
/// 只包含可编辑字段；伙伴的身份、类型、编码和状态只能由专用命令修改。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdatePartnerCommand {
    pub tenant_id: TenantId,
    pub partner_id: PartnerId,
    pub legal_name: String,
    pub display_name: String,
    pub phone: Option<String>,
    pub email: Option<String>,
    pub payment_term_days: u32,
    pub credit_limit: Decimal,
    pub expected_version: i64,
    pub actor_user_id: Option<UserId>,
    pub reason: String,
}

/// 联系人。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartnerContact {
    pub id: PartnerId,
    pub tenant_id: TenantId,
    pub partner_id: PartnerId,
    pub name: String,
    pub phone: Option<String>,
    pub email: Option<String>,
    /// 职务，如“采购经理”。
    pub role_title: Option<String>,
    pub is_primary: bool,
}

/// 新建伙伴的输入。
#[derive(Debug, Clone)]
pub struct NewPartner {
    pub tenant_id: TenantId,
    pub partner_code: String,
    pub partner_type: PartnerType,
    pub legal_name: String,
    pub display_name: String,
    pub tax_identifier: Option<String>,
    pub phone: Option<String>,
    pub email: Option<String>,
    pub payment_term_days: u32,
    pub credit_limit: Money,
}

impl BusinessPartner {
    /// 创建伙伴：编码和名称必填。
    pub fn create(input: NewPartner) -> Result<BusinessPartner, DomainError> {
        let code = input.partner_code.trim().to_string();
        let legal = input.legal_name.trim().to_string();
        let display = input.display_name.trim().to_string();
        if code.is_empty() {
            return Err(DomainError::BalanceInvariant("伙伴编码不能为空".into()));
        }
        if legal.is_empty() {
            return Err(DomainError::BalanceInvariant("工商全称不能为空".into()));
        }
        if display.is_empty() {
            return Err(DomainError::BalanceInvariant("显示名称不能为空".into()));
        }
        Ok(BusinessPartner {
            id: new_id(),
            tenant_id: input.tenant_id,
            partner_code: code,
            partner_type: input.partner_type,
            legal_name: legal,
            display_name: display,
            tax_identifier: input.tax_identifier,
            phone: input.phone,
            email: input.email,
            payment_term_days: input.payment_term_days,
            credit_limit: input.credit_limit,
            status: PartnerStatus::Active,
            version: 1,
        })
    }

    /// 应用资料编辑并推进版本；不可编辑字段保持原值。
    pub fn apply_update(&mut self, command: &UpdatePartnerCommand) -> Result<(), DomainError> {
        if command.tenant_id != self.tenant_id || command.partner_id != self.id {
            return Err(DomainError::BalanceInvariant(
                "伙伴编辑命令与目标伙伴不属于同一租户".into(),
            ));
        }
        let legal_name = command.legal_name.trim().to_string();
        let display_name = command.display_name.trim().to_string();
        if legal_name.is_empty() {
            return Err(DomainError::BalanceInvariant("工商全称不能为空".into()));
        }
        if display_name.is_empty() {
            return Err(DomainError::BalanceInvariant("显示名称不能为空".into()));
        }
        if command.credit_limit < Decimal::ZERO {
            return Err(DomainError::Negative {
                field: "credit_limit",
            });
        }
        self.legal_name = legal_name;
        self.display_name = display_name;
        self.phone = command.phone.clone();
        self.email = command.email.clone();
        self.payment_term_days = command.payment_term_days;
        self.credit_limit = Money::new(command.credit_limit, "credit_limit")?;
        self.version += 1;
        Ok(())
    }

    /// 冻结 / 解冻。
    pub fn set_status(&mut self, status: PartnerStatus) -> Result<(), DomainError> {
        if self.status == status {
            return Ok(());
        }
        self.status = status;
        self.version += 1;
        Ok(())
    }
}

impl PartnerContact {
    pub fn create(
        tenant_id: TenantId,
        partner_id: PartnerId,
        name: &str,
        phone: Option<String>,
        email: Option<String>,
        role_title: Option<String>,
        is_primary: bool,
    ) -> Result<PartnerContact, DomainError> {
        let name = name.trim().to_string();
        if name.is_empty() {
            return Err(DomainError::BalanceInvariant("联系人姓名不能为空".into()));
        }
        Ok(PartnerContact {
            id: new_id(),
            tenant_id,
            partner_id,
            name,
            phone,
            email,
            role_title,
            is_primary,
        })
    }
}
