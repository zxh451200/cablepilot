//! 业务伙伴服务：客户 / 供应商主数据的增改查（规格 3.4）。
//!
//! 伙伴编码全租户唯一（数据库唯一约束兜底，冲突映射为 Conflict）；
//! 状态变更带乐观锁版本检查；联系人增删在同一事务内完成并写审计。

use crate::domain::ids::{PartnerId, TenantId, UserId};
use crate::domain::partner::{
    BusinessPartner, NewPartner, PartnerContact, PartnerStatus, PartnerType, UpdatePartnerCommand,
};
use crate::domain::quantity::Money;
use crate::repository::{AuditEvent, Database};
use crate::AppError;
use rust_decimal::Decimal;
use std::sync::Arc;

#[derive(Clone)]
pub struct PartnerService {
    db: Arc<dyn Database>,
}

impl PartnerService {
    pub fn new(db: Arc<dyn Database>) -> PartnerService {
        PartnerService { db }
    }

    /// 新建业务伙伴。编码重复返回 Conflict。
    #[allow(clippy::too_many_arguments)]
    pub async fn create_partner(
        &self,
        tenant_id: TenantId,
        partner_code: &str,
        partner_type: PartnerType,
        legal_name: &str,
        display_name: &str,
        tax_identifier: Option<String>,
        phone: Option<String>,
        email: Option<String>,
        payment_term_days: u32,
        credit_limit: Decimal,
    ) -> Result<BusinessPartner, AppError> {
        let partner = BusinessPartner::create(NewPartner {
            tenant_id,
            partner_code: partner_code.to_string(),
            partner_type,
            legal_name: legal_name.to_string(),
            display_name: display_name.to_string(),
            tax_identifier,
            phone,
            email,
            payment_term_days,
            credit_limit: Money::new(credit_limit, "credit_limit")?,
        })?;

        let mut tx = self.db.begin().await?;
        tx.insert_partner(&partner).await?;
        tx.append_audit(&crate::repository::AuditEvent {
            id: crate::domain::ids::new_id(),
            tenant_id,
            actor_user_id: None,
            action: "partner.created".into(),
            target_type: "business_partner".into(),
            target_id: partner.id,
            detail: serde_json::json!({ "code": partner.partner_code, "type": partner.partner_type.as_code() }),
            occurred_at: time::OffsetDateTime::now_utc(),
        })
        .await?;
        tx.commit().await?;
        Ok(partner)
    }

    /// 按租户和伙伴 ID 读取资料；跨租户与不存在统一返回 NotFound。
    pub async fn get_partner(
        &self,
        tenant_id: TenantId,
        partner_id: PartnerId,
    ) -> Result<BusinessPartner, AppError> {
        self.db
            .find_partner(tenant_id, partner_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("业务伙伴 {partner_id}")))
    }

    /// 编辑伙伴资料。读取、版本校验、更新和审计在同一事务内完成。
    pub async fn update_partner(
        &self,
        command: UpdatePartnerCommand,
    ) -> Result<BusinessPartner, AppError> {
        let reason = command.reason.trim().to_string();
        if reason.is_empty() {
            return Err(AppError::Validation("修改原因不能为空".into()));
        }
        let mut tx = self.db.begin().await?;
        let mut partner = tx
            .lock_partner_for_update(command.tenant_id, command.partner_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("业务伙伴 {}", command.partner_id)))?;
        if partner.version != command.expected_version {
            return Err(AppError::Conflict(format!(
                "业务伙伴 {} 已被其他操作修改（版本 {}）",
                partner.partner_code, command.expected_version
            )));
        }
        let before = partner.clone();
        partner.apply_update(&command)?;
        tx.update_partner(&partner, command.expected_version)
            .await?;
        tx.append_audit(&AuditEvent {
            id: crate::domain::ids::new_id(),
            tenant_id: command.tenant_id,
            actor_user_id: command.actor_user_id,
            action: "partner.updated".into(),
            target_type: "business_partner".into(),
            target_id: partner.id,
            detail: serde_json::json!({
                "reason": reason,
                "actor_user_id": command.actor_user_id,
                "expected_version": command.expected_version,
                "before": before,
                "after": partner,
            }),
            occurred_at: time::OffsetDateTime::now_utc(),
        })
        .await?;
        tx.commit().await?;
        Ok(partner)
    }

    /// 冻结 / 解冻伙伴。带乐观锁：并发修改过会返回 Conflict。
    pub async fn set_partner_status(
        &self,
        tenant_id: TenantId,
        partner_id: PartnerId,
        blocked: bool,
        expected_version: i64,
    ) -> Result<BusinessPartner, AppError> {
        self.set_partner_status_with_actor(
            tenant_id,
            partner_id,
            blocked,
            expected_version,
            None,
            None,
        )
        .await
    }

    /// 带操作者和原因说明的冻结 / 解冻入口。
    pub async fn set_partner_status_with_actor(
        &self,
        tenant_id: TenantId,
        partner_id: PartnerId,
        blocked: bool,
        expected_version: i64,
        actor_user_id: Option<UserId>,
        reason: Option<String>,
    ) -> Result<BusinessPartner, AppError> {
        let mut tx = self.db.begin().await?;
        let mut partner = tx
            .lock_partner_for_update(tenant_id, partner_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("业务伙伴 {partner_id}")))?;
        if partner.version != expected_version {
            return Err(AppError::Conflict(format!(
                "业务伙伴 {} 已被其他操作修改（版本 {}）",
                partner.partner_code, expected_version
            )));
        }
        let status = if blocked {
            PartnerStatus::Blocked
        } else {
            PartnerStatus::Active
        };
        if partner.status == status {
            tx.commit().await?;
            return Ok(partner);
        }
        let before = partner.clone();
        partner.set_status(status)?;
        tx.update_partner(&partner, expected_version).await?;
        tx.append_audit(&AuditEvent {
            id: crate::domain::ids::new_id(),
            tenant_id,
            actor_user_id,
            action: if blocked {
                "partner.blocked".into()
            } else {
                "partner.unblocked".into()
            },
            target_type: "business_partner".into(),
            target_id: partner_id,
            detail: serde_json::json!({
                "reason": reason,
                "expected_version": expected_version,
                "before": before,
                "after": partner,
            }),
            occurred_at: time::OffsetDateTime::now_utc(),
        })
        .await?;
        tx.commit().await?;
        Ok(partner)
    }

    /// 新增联系人。
    #[allow(clippy::too_many_arguments)]
    pub async fn add_contact(
        &self,
        tenant_id: TenantId,
        partner_id: PartnerId,
        name: &str,
        phone: Option<String>,
        email: Option<String>,
        role_title: Option<String>,
        is_primary: bool,
    ) -> Result<PartnerContact, AppError> {
        // 伙伴必须存在。
        if self.db.find_partner(tenant_id, partner_id).await?.is_none() {
            return Err(AppError::NotFound(format!("业务伙伴 {partner_id}")));
        }
        let contact = PartnerContact::create(
            tenant_id, partner_id, name, phone, email, role_title, is_primary,
        )?;
        let mut tx = self.db.begin().await?;
        tx.insert_partner_contact(&contact).await?;
        tx.commit().await?;
        Ok(contact)
    }

    /// 删除联系人（兼容旧入口）。
    ///
    /// 旧调用方没有提供伙伴 ID，因此先按租户解析联系人真实归属，再走带归属校验的删除。
    /// 新调用方应使用 [`Self::remove_contact_for_partner`]。
    pub async fn remove_contact(
        &self,
        tenant_id: TenantId,
        contact_id: PartnerId,
    ) -> Result<(), AppError> {
        let contact = self
            .db
            .find_partner_contact_by_id(tenant_id, contact_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("联系人 {contact_id}")))?;
        self.remove_contact_for_partner(tenant_id, contact.partner_id, contact_id)
            .await
    }

    /// 删除联系人：租户、伙伴和联系人 ID 必须同时匹配。
    pub async fn remove_contact_for_partner(
        &self,
        tenant_id: TenantId,
        partner_id: PartnerId,
        contact_id: PartnerId,
    ) -> Result<(), AppError> {
        let mut tx = self.db.begin().await?;
        tx.delete_partner_contact(tenant_id, partner_id, contact_id)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn list_partners(
        &self,
        tenant_id: TenantId,
        partner_type: Option<PartnerType>,
    ) -> Result<Vec<BusinessPartner>, AppError> {
        self.db.list_partners(tenant_id, partner_type).await
    }

    pub async fn list_contacts(
        &self,
        tenant_id: TenantId,
        partner_id: PartnerId,
    ) -> Result<Vec<PartnerContact>, AppError> {
        self.db.list_partner_contacts(tenant_id, partner_id).await
    }
}
