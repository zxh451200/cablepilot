//! 首次启动后创建企业账套，以及基础资料维护。
//!
//! 只有用户在向导里明确确认使用方式后，桌面端/服务端才会调用这里（规格 7.1.1 B.3）。

use crate::domain::ids::{new_id, TenantId, UserId};
use crate::domain::master::{
    Company, Sku, SkuStatus, UpdateSkuCommand, UpdateSkuStockCommand, Warehouse,
};
use crate::repository::{AuditEvent, Database, IdempotencyClaim, OutboxEvent};
use crate::AppError;
use sha2::{Digest, Sha256};
use std::sync::Arc;

#[derive(Debug, Clone, serde::Serialize)]
pub struct ScanProduct {
    pub sku: Sku,
    pub matched_by: String,
}

#[derive(Clone)]
pub struct SetupService {
    db: Arc<dyn Database>,
}

impl SetupService {
    pub fn new(db: Arc<dyn Database>) -> Self {
        Self { db }
    }

    /// 创建企业账套和一个默认仓库。已存在账套时直接返回已有账套，不重复创建。
    pub async fn create_company(&self, name: &str) -> Result<Company, AppError> {
        let name = name.trim();
        if name.is_empty() {
            return Err(AppError::Validation("企业名称不能为空".into()));
        }
        if let Some(existing) = self.db.find_company().await? {
            return Ok(existing);
        }
        let company = Company {
            tenant_id: new_id(),
            organization_id: new_id(),
            name: name.to_string(),
        };
        let warehouse = Warehouse {
            id: new_id(),
            tenant_id: company.tenant_id,
            organization_id: company.organization_id,
            code: "WH01".into(),
            name: "主仓库".into(),
        };
        let mut tx = self.db.begin().await?;
        tx.insert_company(&company).await?;
        tx.insert_warehouse(&warehouse).await?;
        tx.commit().await?;
        Ok(company)
    }

    pub async fn company(&self) -> Result<Option<Company>, AppError> {
        self.db.find_company().await
    }

    pub async fn create_sku(
        &self,
        tenant_id: TenantId,
        code: &str,
        name: &str,
        reel_tracked: bool,
    ) -> Result<Sku, AppError> {
        if code.trim().is_empty() || name.trim().is_empty() {
            return Err(AppError::Validation("商品编码和名称不能为空".into()));
        }
        let sku = Sku::new(tenant_id, code, name, reel_tracked).map_err(AppError::Domain)?;
        let mut tx = self.db.begin().await?;
        tx.insert_sku(&sku).await?;
        tx.commit().await?;
        Ok(sku)
    }

    /// 创建带商品级库存阈值的 SKU；业务行、审计、Outbox 和幂等响应同事务提交。
    #[allow(clippy::too_many_arguments)]
    pub async fn create_sku_with_stock_levels(
        &self,
        tenant_id: TenantId,
        code: &str,
        name: &str,
        reel_tracked: bool,
        min_stock: rust_decimal::Decimal,
        safety_stock: rust_decimal::Decimal,
        actor_user_id: UserId,
        reason: &str,
        idempotency_key: &str,
    ) -> Result<Sku, AppError> {
        let idempotency_key = require_idempotency_key(idempotency_key)?;
        let reason = require_reason(reason)?;
        let sku = Sku::new_with_stock_levels(
            tenant_id,
            code,
            name,
            reel_tracked,
            min_stock,
            safety_stock,
        )
        .map_err(AppError::Domain)?;
        let request_hash =
            hash_request(&("sku.create_with_stock_levels", &sku, actor_user_id, reason))?;
        let mut tx = self.db.begin().await?;
        if let Some(json) = claim_replay(&mut tx, tenant_id, idempotency_key, &request_hash).await?
        {
            return serde_json::from_str(&json)
                .map_err(|error| AppError::Storage(format!("SKU 幂等结果无法解析：{error}")));
        }
        tx.insert_sku(&sku).await?;
        let now = time::OffsetDateTime::now_utc();
        let detail = serde_json::json!({
            "reason": reason,
            "actor_user_id": actor_user_id,
            "after": &sku,
        });
        tx.append_audit(&AuditEvent {
            id: new_id(),
            tenant_id,
            actor_user_id: Some(actor_user_id),
            action: "sku.created".into(),
            target_type: "product_sku".into(),
            target_id: sku.id,
            detail: detail.clone(),
            occurred_at: now,
        })
        .await?;
        tx.append_outbox(&OutboxEvent {
            id: new_id(),
            tenant_id,
            event_type: "sku.created".into(),
            payload: detail,
            created_at: now,
        })
        .await?;
        save_replay(&mut tx, tenant_id, idempotency_key, &sku).await?;
        tx.commit().await?;
        Ok(sku)
    }

    pub async fn warehouses(&self, tenant_id: TenantId) -> Result<Vec<Warehouse>, AppError> {
        self.db.list_warehouses(tenant_id).await
    }

    pub async fn skus(&self, tenant_id: TenantId) -> Result<Vec<Sku>, AppError> {
        self.db.list_skus(tenant_id).await
    }

    /// 按租户读取 SKU 详情；停用商品仍可读取，跨租户统一返回 NotFound。
    pub async fn get_sku(
        &self,
        tenant_id: TenantId,
        sku_id: crate::domain::ids::SkuId,
    ) -> Result<Sku, AppError> {
        self.db
            .get_sku(tenant_id, sku_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("商品 {sku_id}")))
    }

    pub async fn sku_barcodes(
        &self,
        tenant_id: TenantId,
        sku_id: crate::domain::ids::SkuId,
    ) -> Result<Vec<String>, AppError> {
        self.get_sku(tenant_id, sku_id).await?;
        self.db.list_sku_barcodes(tenant_id, sku_id).await
    }

    pub async fn set_sku_barcodes(
        &self,
        tenant_id: TenantId,
        sku_id: crate::domain::ids::SkuId,
        barcodes: Vec<String>,
    ) -> Result<Vec<String>, AppError> {
        let mut normalized = Vec::new();
        for barcode in barcodes {
            let barcode = barcode.trim().to_string();
            if barcode.is_empty() || barcode.chars().count() > 120 {
                return Err(AppError::Validation("条码需为 1–120 个字符".into()));
            }
            if !normalized.contains(&barcode) {
                normalized.push(barcode);
            }
        }
        if normalized.len() > 20 {
            return Err(AppError::Validation("每个商品最多登记 20 个条码".into()));
        }
        let skus = self.skus(tenant_id).await?;
        for sku in &skus {
            if sku.id == sku_id {
                continue;
            }
            if normalized.iter().any(|barcode| barcode == &sku.code) {
                return Err(AppError::Validation("条码不能与其他商品编码相同".into()));
            }
            let registered = self.db.list_sku_barcodes(tenant_id, sku.id).await?;
            if registered
                .iter()
                .any(|barcode| normalized.contains(barcode))
            {
                return Err(AppError::Validation("条码已登记给其他商品".into()));
            }
        }
        let mut tx = self.db.begin().await?;
        tx.lock_sku_for_update(tenant_id, sku_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("商品 {sku_id}")))?;
        tx.replace_sku_barcodes(tenant_id, sku_id, &normalized)
            .await?;
        tx.commit().await?;
        Ok(normalized)
    }

    pub async fn resolve_scan_product(
        &self,
        tenant_id: TenantId,
        barcode: &str,
    ) -> Result<Option<ScanProduct>, AppError> {
        let barcode = barcode.trim();
        if barcode.is_empty() || barcode.chars().count() > 120 {
            return Err(AppError::Validation("条码长度无效".into()));
        }
        let skus = self.skus(tenant_id).await?;
        if let Some(sku) = skus.iter().find(|sku| sku.code == barcode).cloned() {
            sku.ensure_active().map_err(AppError::Domain)?;
            return Ok(Some(ScanProduct {
                sku,
                matched_by: "internal_code".into(),
            }));
        }
        for sku in skus {
            let codes = self.db.list_sku_barcodes(tenant_id, sku.id).await?;
            if codes.iter().any(|code| code == barcode) {
                sku.ensure_active().map_err(AppError::Domain)?;
                return Ok(Some(ScanProduct {
                    sku,
                    matched_by: "product_barcode".into(),
                }));
            }
        }
        Ok(None)
    }

    /// 编辑 SKU 资料。事务顺序：幂等 claim → 行锁 → 校验 → CAS 更新/审计/Outbox/响应 → 提交。
    pub async fn update_sku(
        &self,
        command: UpdateSkuCommand,
        actor_user_id: UserId,
        reason: &str,
        idempotency_key: &str,
    ) -> Result<Sku, AppError> {
        let idempotency_key = require_idempotency_key(idempotency_key)?;
        let reason = reason.trim();
        let request_hash = hash_request(&("sku.update", &command, actor_user_id, reason))?;
        let mut tx = self.db.begin().await?;
        if let Some(json) =
            claim_replay(&mut tx, command.tenant_id, idempotency_key, &request_hash).await?
        {
            return serde_json::from_str(&json)
                .map_err(|error| AppError::Storage(format!("SKU 幂等结果无法解析：{error}")));
        }

        let mut sku = tx
            .lock_sku_for_update(command.tenant_id, command.sku_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("商品 {}", command.sku_id)))?;
        let reason = require_reason(reason)?;
        if sku.version != command.expected_version {
            return Err(AppError::Conflict(format!(
                "商品 {} 已被其他操作修改（当前版本 {}）",
                sku.code, sku.version
            )));
        }
        if command.name.trim().is_empty() {
            return Err(AppError::Validation("商品名称不能为空".into()));
        }
        let before = sku.clone();
        sku.apply_update(&command)?;
        tx.update_sku(&sku, command.expected_version).await?;

        let now = time::OffsetDateTime::now_utc();
        let detail = serde_json::json!({
            "reason": reason,
            "actor_user_id": actor_user_id,
            "expected_version": command.expected_version,
            "before": &before,
            "after": &sku,
        });
        tx.append_audit(&AuditEvent {
            id: new_id(),
            tenant_id: sku.tenant_id,
            actor_user_id: Some(actor_user_id),
            action: "sku.updated".into(),
            target_type: "product_sku".into(),
            target_id: sku.id,
            detail: detail.clone(),
            occurred_at: now,
        })
        .await?;
        tx.append_outbox(&OutboxEvent {
            id: new_id(),
            tenant_id: sku.tenant_id,
            event_type: "sku.updated".into(),
            payload: detail,
            created_at: now,
        })
        .await?;
        save_replay(&mut tx, sku.tenant_id, idempotency_key, &sku).await?;
        tx.commit().await?;
        Ok(sku)
    }

    /// CAS 更新 SKU 最低/安全库存；审计、Outbox、幂等响应与 SKU 同事务。
    pub async fn update_sku_stock_levels(
        &self,
        command: UpdateSkuStockCommand,
        actor_user_id: UserId,
        reason: &str,
        idempotency_key: &str,
    ) -> Result<Sku, AppError> {
        let idempotency_key = require_idempotency_key(idempotency_key)?;
        let reason = require_reason(reason)?;
        let request_hash = hash_request(&("sku.stock_levels", &command, actor_user_id, reason))?;
        let mut tx = self.db.begin().await?;
        if let Some(json) =
            claim_replay(&mut tx, command.tenant_id, idempotency_key, &request_hash).await?
        {
            return serde_json::from_str(&json)
                .map_err(|error| AppError::Storage(format!("SKU 幂等结果无法解析：{error}")));
        }
        let mut sku = tx
            .lock_sku_for_update(command.tenant_id, command.sku_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("商品 {}", command.sku_id)))?;
        if sku.version != command.expected_version {
            return Err(AppError::Conflict(format!(
                "商品 {} 已被其他操作修改（当前版本 {}）",
                sku.code, sku.version
            )));
        }
        let before = sku.clone();
        sku.apply_stock_update(&command)?;
        tx.update_sku(&sku, command.expected_version).await?;
        let now = time::OffsetDateTime::now_utc();
        let detail = serde_json::json!({
            "reason": reason,
            "actor_user_id": actor_user_id,
            "expected_version": command.expected_version,
            "before": &before,
            "after": &sku,
        });
        tx.append_audit(&AuditEvent {
            id: new_id(),
            tenant_id: sku.tenant_id,
            actor_user_id: Some(actor_user_id),
            action: "sku.stock_levels_updated".into(),
            target_type: "product_sku".into(),
            target_id: sku.id,
            detail: detail.clone(),
            occurred_at: now,
        })
        .await?;
        tx.append_outbox(&OutboxEvent {
            id: new_id(),
            tenant_id: sku.tenant_id,
            event_type: "sku.stock_levels_updated".into(),
            payload: detail,
            created_at: now,
        })
        .await?;
        save_replay(&mut tx, sku.tenant_id, idempotency_key, &sku).await?;
        tx.commit().await?;
        Ok(sku)
    }

    /// 逻辑启停 SKU。已有采购、销售、库存引用不删除；停用后新业务由统一 SKU 守卫拒绝。
    #[allow(clippy::too_many_arguments)]
    pub async fn set_sku_status(
        &self,
        tenant_id: TenantId,
        sku_id: crate::domain::ids::SkuId,
        status: SkuStatus,
        expected_version: i64,
        actor_user_id: UserId,
        reason: &str,
        idempotency_key: &str,
    ) -> Result<Sku, AppError> {
        let idempotency_key = require_idempotency_key(idempotency_key)?;
        let reason = reason.trim();
        let request_hash = hash_request(&(
            "sku.status",
            tenant_id,
            sku_id,
            status,
            expected_version,
            actor_user_id,
            reason,
        ))?;
        let mut tx = self.db.begin().await?;
        if let Some(json) = claim_replay(&mut tx, tenant_id, idempotency_key, &request_hash).await?
        {
            return serde_json::from_str(&json)
                .map_err(|error| AppError::Storage(format!("SKU 幂等结果无法解析：{error}")));
        }

        let mut sku = tx
            .lock_sku_for_update(tenant_id, sku_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("商品 {sku_id}")))?;
        let reason = require_reason(reason)?;
        if sku.version != expected_version {
            return Err(AppError::Conflict(format!(
                "商品 {} 已被其他操作修改（当前版本 {}）",
                sku.code, sku.version
            )));
        }
        let before = sku.clone();
        sku.set_status(status);
        tx.update_sku(&sku, expected_version).await?;

        let now = time::OffsetDateTime::now_utc();
        let action = if status == SkuStatus::Active {
            "sku.activated"
        } else {
            "sku.inactivated"
        };
        let detail = serde_json::json!({
            "reason": reason,
            "actor_user_id": actor_user_id,
            "expected_version": expected_version,
            "before": &before,
            "after": &sku,
        });
        tx.append_audit(&AuditEvent {
            id: new_id(),
            tenant_id,
            actor_user_id: Some(actor_user_id),
            action: action.into(),
            target_type: "product_sku".into(),
            target_id: sku_id,
            detail: detail.clone(),
            occurred_at: now,
        })
        .await?;
        tx.append_outbox(&OutboxEvent {
            id: new_id(),
            tenant_id,
            event_type: "sku.status_changed".into(),
            payload: detail,
            created_at: now,
        })
        .await?;
        save_replay(&mut tx, tenant_id, idempotency_key, &sku).await?;
        tx.commit().await?;
        Ok(sku)
    }

    pub async fn sku_audit_events(
        &self,
        tenant_id: TenantId,
        sku_id: crate::domain::ids::SkuId,
    ) -> Result<Vec<AuditEvent>, AppError> {
        self.db.list_sku_audit_events(tenant_id, sku_id).await
    }
}

fn require_idempotency_key(key: &str) -> Result<&str, AppError> {
    let key = key.trim();
    if key.is_empty() {
        return Err(AppError::Validation("缺少 SKU 幂等键".into()));
    }
    Ok(key)
}

fn require_reason(reason: &str) -> Result<&str, AppError> {
    let reason = reason.trim();
    if reason.is_empty() {
        return Err(AppError::Validation("SKU 操作原因不能为空".into()));
    }
    Ok(reason)
}

fn hash_request(request: &impl serde::Serialize) -> Result<String, AppError> {
    let bytes = serde_json::to_vec(request)
        .map_err(|error| AppError::Validation(format!("SKU 请求无法序列化：{error}")))?;
    Ok(hex::encode(Sha256::digest(bytes)))
}

async fn claim_replay(
    tx: &mut Box<dyn crate::repository::Transaction>,
    tenant_id: TenantId,
    key: &str,
    request_hash: &str,
) -> Result<Option<String>, AppError> {
    match tx.claim_idempotency(tenant_id, key, request_hash).await? {
        IdempotencyClaim::New => Ok(None),
        IdempotencyClaim::Replay(json) => Ok(Some(json)),
    }
}

async fn save_replay(
    tx: &mut Box<dyn crate::repository::Transaction>,
    tenant_id: TenantId,
    key: &str,
    sku: &Sku,
) -> Result<(), AppError> {
    let response = serde_json::to_string(sku)
        .map_err(|error| AppError::Storage(format!("SKU 幂等响应无法序列化：{error}")))?;
    tx.save_idempotency_response(tenant_id, key, &response)
        .await
}
