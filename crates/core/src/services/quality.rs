//! 盘号质量检查服务：提交 → 审批放行 / 驳回 / 审批报废。
//!
//! 质量状态变化同时迁移质量维度的库存余额，并写不可变库存流水、盘号事件、
//! 审计和 outbox。提交与审批使用不同 actor；所有写操作都在同一事务内完成。

use crate::domain::ids::{new_id, DocumentId, OrganizationId, ReelId, TenantId, UserId};
use crate::domain::inventory::{
    BalanceKey, InventoryBalance, LedgerEntry, MovementKind, SourceDocumentType, SourceRef,
};
use crate::domain::quality::{
    QualityDecision, QualityInspection, QualityInspectionStatus, ScrapDisposition,
};
use crate::domain::quantity::Money;
use crate::domain::reel::{CableReel, ReelStatus};
use crate::repository::{
    AuditEvent, Database, IdempotencyClaim, OutboxEvent, ReelEvent, Transaction,
};
use crate::AppError;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use time::OffsetDateTime;

/// 提交一盘质量检查。`submitted_by` 是提交人，不是审批人。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubmitQualityInspectionCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub reel_id: ReelId,
    pub reason: String,
    pub expected_reel_version: i64,
    pub idempotency_key: String,
    pub submitted_by: UserId,
}

/// 审批质量处置。`approved_by` 必须与检查记录的提交人不同。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApproveQualityInspectionCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub inspection_id: DocumentId,
    pub decision: QualityDecision,
    pub reason: String,
    pub scrap_disposition: Option<ScrapDisposition>,
    pub expected_inspection_version: i64,
    pub expected_reel_version: i64,
    pub idempotency_key: String,
    pub approved_by: UserId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QualityInspectionResult {
    pub inspection: QualityInspection,
    pub reel: CableReel,
}

#[derive(Clone)]
pub struct QualityService {
    db: Arc<dyn Database>,
}

impl QualityService {
    pub fn new(db: Arc<dyn Database>) -> Self {
        Self { db }
    }

    /// 提交检查：盘号立即质量冻结，待审批期间不能自动分配或出库。
    pub async fn submit_inspection(
        &self,
        mut cmd: SubmitQualityInspectionCommand,
    ) -> Result<QualityInspectionResult, AppError> {
        cmd.reason = require_reason(cmd.reason, "质检原因")?;
        validate_version(cmd.expected_reel_version)?;
        let request_hash = hash_request(&cmd)?;
        let mut tx = self.db.begin().await?;
        if let Some(result) = claim::<QualityInspectionResult>(
            &mut tx,
            cmd.tenant_id,
            &cmd.idempotency_key,
            &request_hash,
        )
        .await?
        {
            return Ok(result);
        }

        // 先锁盘号，再锁该盘的检查记录；两个数据库的所有质量入口都遵循此顺序。
        let mut reel = lock_reel(&mut tx, cmd.tenant_id, cmd.reel_id).await?;
        validate_reel_version(&reel, cmd.expected_reel_version)?;
        validate_reel_organization(&mut tx, &reel, cmd.organization_id).await?;
        if tx
            .list_quality_inspections_in_transaction(
                cmd.tenant_id,
                cmd.organization_id,
                cmd.reel_id,
            )
            .await?
            .iter()
            .any(|inspection| inspection.status == QualityInspectionStatus::PendingApproval)
        {
            return Err(AppError::Validation(format!(
                "盘号 {} 已有待审批的质量检查",
                reel.reel_code
            )));
        }

        let old_reel = reel.clone();
        let old_blocked =
            lock_and_validate_source_balance(&mut tx, &old_reel, cmd.organization_id).await?;
        let now = OffsetDateTime::now_utc();
        let inspection = QualityInspection::submit(
            cmd.tenant_id,
            cmd.organization_id,
            cmd.reel_id,
            cmd.reason.clone(),
            cmd.submitted_by,
            now,
        )?;
        reel.begin_quality_inspection()?;
        reel.version = old_reel.version + 1;

        tx.insert_quality_inspection(&inspection).await?;
        tx.update_reel(&reel, old_reel.version).await?;
        let quality_blocked = reel.remaining_length.value() - reel.reserved_length.value();
        let source = SourceRef {
            doc_type: SourceDocumentType::ReelStatusChange,
            doc_id: inspection.id,
        };
        move_quality_balance(
            &mut tx,
            cmd.organization_id,
            &old_reel,
            &reel,
            old_blocked,
            quality_blocked,
            source,
            now,
        )
        .await?;
        append_reel_event(
            &mut tx,
            &reel,
            inspection.id,
            "quality_inspection_submitted",
            quality_blocked - old_blocked,
            Decimal::ZERO,
            cmd.submitted_by,
            &cmd.reason,
            now,
        )
        .await?;

        let result = QualityInspectionResult { inspection, reel };
        let detail = serde_json::json!({
            "organization_id": cmd.organization_id,
            "inspection_id": result.inspection.id,
            "reel_id": result.reel.id,
            "reel_code": result.reel.reel_code,
            "submitted_by": cmd.submitted_by,
            "reason": cmd.reason,
            "status": result.inspection.status.as_code(),
            "before": {
                "quality_status": old_reel.quality_status.as_code(),
                "reel_status": old_reel.status.as_code(),
                "version": old_reel.version,
                "blocked_m": old_blocked.to_string(),
            },
            "after": {
                "quality_status": result.reel.quality_status.as_code(),
                "reel_status": result.reel.status.as_code(),
                "version": result.reel.version,
                "blocked_m": quality_blocked.to_string(),
            },
        });
        finish(
            &mut tx,
            cmd.tenant_id,
            &cmd.idempotency_key,
            cmd.submitted_by,
            "quality.inspection_submitted",
            result.inspection.id,
            &result,
            detail,
            now,
        )
        .await?;
        tx.commit().await?;
        Ok(result)
    }

    /// 审批放行、驳回或报废。审批人与提交人必须不同。
    pub async fn approve_inspection(
        &self,
        mut cmd: ApproveQualityInspectionCommand,
    ) -> Result<QualityInspectionResult, AppError> {
        cmd.reason = require_reason(cmd.reason, "审批原因")?;
        validate_version(cmd.expected_inspection_version)?;
        validate_version(cmd.expected_reel_version)?;
        let request_hash = hash_request(&cmd)?;
        // 快照仅用于解析不可变 reel_id；BEGIN IMMEDIATE 后不得再从连接池取连接。
        let snapshot = self
            .db
            .get_quality_inspection(cmd.tenant_id, cmd.organization_id, cmd.inspection_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("质量检查 {}", cmd.inspection_id)))?;
        let mut tx = self.db.begin().await?;
        if let Some(result) = claim::<QualityInspectionResult>(
            &mut tx,
            cmd.tenant_id,
            &cmd.idempotency_key,
            &request_hash,
        )
        .await?
        {
            return Ok(result);
        }

        // 先用租户/组织限定快照解析不可变的 reel_id；随后按统一顺序锁盘号、检查记录。
        let mut reel = lock_reel(&mut tx, cmd.tenant_id, snapshot.reel_id).await?;
        let mut inspection = tx
            .find_quality_inspection_for_update(
                cmd.tenant_id,
                cmd.organization_id,
                cmd.inspection_id,
            )
            .await?
            .ok_or_else(|| AppError::NotFound(format!("质量检查 {}", cmd.inspection_id)))?;
        validate_reel_version(&reel, cmd.expected_reel_version)?;
        validate_reel_organization(&mut tx, &reel, cmd.organization_id).await?;
        if inspection.version != cmd.expected_inspection_version {
            return Err(AppError::Conflict(format!(
                "质量检查 {} 当前版本为 {}，请求版本 {} 已过期",
                inspection.id, inspection.version, cmd.expected_inspection_version
            )));
        }
        if inspection.status != QualityInspectionStatus::PendingApproval {
            return Err(AppError::Validation(format!(
                "质量检查 {} 当前状态为 {}，不能重复审批",
                inspection.id,
                inspection.status.as_code()
            )));
        }
        if inspection.reel_id != reel.id {
            return Err(AppError::Validation("质量检查与盘号归属不一致".into()));
        }

        let old_reel = reel.clone();
        let old_blocked =
            lock_and_validate_source_balance(&mut tx, &old_reel, cmd.organization_id).await?;
        let now = OffsetDateTime::now_utc();
        inspection.decide(
            cmd.decision,
            cmd.approved_by,
            cmd.reason.clone(),
            cmd.scrap_disposition,
            now,
        )?;
        let source = SourceRef {
            doc_type: SourceDocumentType::ReelStatusChange,
            doc_id: inspection.id,
        };
        let (event_type, action, scrapped_length, scrapped_cost) = match cmd.decision {
            QualityDecision::Release => {
                reel.release_quality()?;
                (
                    "quality_inspection_released",
                    "quality.inspection_released",
                    Decimal::ZERO,
                    Money::ZERO,
                )
            }
            QualityDecision::Reject => {
                reel.reject_quality()?;
                (
                    "quality_inspection_rejected",
                    "quality.inspection_rejected",
                    Decimal::ZERO,
                    Money::ZERO,
                )
            }
            QualityDecision::Scrap => {
                reel.scrap_quality()?;
                (
                    "quality_inspection_scrapped",
                    "quality.inspection_scrapped",
                    old_reel.remaining_length.value(),
                    old_reel.remaining_cost_value,
                )
            }
        };
        reel.version = old_reel.version + 1;

        tx.transition_quality_inspection(
            &inspection,
            QualityInspectionStatus::PendingApproval,
            cmd.expected_inspection_version,
        )
        .await?;
        tx.update_reel(&reel, old_reel.version).await?;
        if cmd.decision == QualityDecision::Scrap {
            scrap_balance(
                &mut tx,
                cmd.organization_id,
                &old_reel,
                &reel,
                old_blocked,
                source,
                now,
            )
            .await?;
        } else {
            let new_blocked = if cmd.decision == QualityDecision::Reject {
                old_blocked
            } else {
                Decimal::ZERO
            };
            move_quality_balance(
                &mut tx,
                cmd.organization_id,
                &old_reel,
                &reel,
                old_blocked,
                new_blocked,
                source,
                now,
            )
            .await?;
        }
        let blocked_delta = if matches!(
            cmd.decision,
            QualityDecision::Scrap | QualityDecision::Release
        ) {
            -old_blocked
        } else {
            Decimal::ZERO
        };
        let length_delta = if cmd.decision == QualityDecision::Scrap {
            -scrapped_length
        } else {
            Decimal::ZERO
        };
        append_reel_event(
            &mut tx,
            &reel,
            inspection.id,
            event_type,
            blocked_delta,
            length_delta,
            cmd.approved_by,
            &cmd.reason,
            now,
        )
        .await?;

        let result = QualityInspectionResult { inspection, reel };
        let detail = serde_json::json!({
            "organization_id": cmd.organization_id,
            "inspection_id": result.inspection.id,
            "reel_id": result.reel.id,
            "reel_code": result.reel.reel_code,
            "submitted_by": result.inspection.submitted_by,
            "approved_by": cmd.approved_by,
            "decision": cmd.decision.as_code(),
            "reason": cmd.reason,
            "scrap_disposition": cmd.scrap_disposition.map(ScrapDisposition::as_code),
            "status": result.inspection.status.as_code(),
            "scrapped_length_m": scrapped_length.to_string(),
            "scrapped_cost_value": scrapped_cost.value().to_string(),
            "cleared_blocked_m": if cmd.decision == QualityDecision::Scrap { old_blocked.to_string() } else { "0".into() },
            "before": {
                "quality_status": old_reel.quality_status.as_code(),
                "reel_status": old_reel.status.as_code(),
                "version": old_reel.version,
                "remaining_length_m": old_reel.remaining_length.to_string(),
                "remaining_cost_value": old_reel.remaining_cost_value.to_string(),
                "blocked_m": old_blocked.to_string(),
            },
            "after": {
                "quality_status": result.reel.quality_status.as_code(),
                "reel_status": result.reel.status.as_code(),
                "version": result.reel.version,
                "remaining_length_m": result.reel.remaining_length.to_string(),
                "remaining_cost_value": result.reel.remaining_cost_value.to_string(),
            },
        });
        finish(
            &mut tx,
            cmd.tenant_id,
            &cmd.idempotency_key,
            cmd.approved_by,
            action,
            result.inspection.id,
            &result,
            detail,
            now,
        )
        .await?;
        tx.commit().await?;
        Ok(result)
    }

    pub async fn get_inspection(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        inspection_id: DocumentId,
    ) -> Result<QualityInspection, AppError> {
        self.db
            .get_quality_inspection(tenant_id, organization_id, inspection_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("质量检查 {inspection_id}")))
    }

    pub async fn list_inspections_for_organization(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
    ) -> Result<Vec<QualityInspection>, AppError> {
        self.db
            .list_quality_inspections_for_organization(tenant_id, organization_id)
            .await
    }

    pub async fn list_inspections(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        reel_id: ReelId,
    ) -> Result<Vec<QualityInspection>, AppError> {
        self.db
            .list_quality_inspections(tenant_id, organization_id, reel_id)
            .await
    }
}

fn require_reason(reason: String, label: &str) -> Result<String, AppError> {
    let reason = reason.trim().to_string();
    if reason.is_empty() {
        return Err(AppError::Validation(format!("{label}不能为空")));
    }
    Ok(reason)
}

fn validate_version(version: i64) -> Result<(), AppError> {
    if version < 1 {
        return Err(AppError::Validation("expected_version 必须大于 0".into()));
    }
    Ok(())
}

fn validate_reel_version(reel: &CableReel, expected: i64) -> Result<(), AppError> {
    if reel.version != expected {
        return Err(AppError::Conflict(format!(
            "盘号 {} 当前版本为 {}，请求版本 {expected} 已过期",
            reel.reel_code, reel.version
        )));
    }
    Ok(())
}

async fn validate_reel_organization(
    tx: &mut Box<dyn Transaction>,
    reel: &CableReel,
    organization_id: OrganizationId,
) -> Result<(), AppError> {
    if tx
        .get_warehouse(reel.tenant_id, organization_id, reel.warehouse_id)
        .await?
        .is_none()
    {
        return Err(AppError::Validation(format!(
            "盘号 {} 的仓库不属于当前组织",
            reel.reel_code
        )));
    }
    Ok(())
}

async fn lock_reel(
    tx: &mut Box<dyn Transaction>,
    tenant_id: TenantId,
    reel_id: ReelId,
) -> Result<CableReel, AppError> {
    tx.lock_reel(tenant_id, reel_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("盘号 {reel_id}")))
}

fn balance_key(reel: &CableReel, organization_id: OrganizationId) -> BalanceKey {
    BalanceKey {
        tenant_id: reel.tenant_id,
        organization_id,
        warehouse_id: reel.warehouse_id,
        location_id: reel.location_id,
        sku_id: reel.sku_id,
        reel_id: Some(reel.id),
        lot_code: reel.lot_code.clone(),
        quality_status: reel.quality_status.as_code().into(),
    }
}

/// 锁定当前质量维度余额，并明确核对 blocked；任何异常都不允许被后续操作覆盖。
async fn lock_and_validate_source_balance(
    tx: &mut Box<dyn Transaction>,
    reel: &CableReel,
    organization_id: OrganizationId,
) -> Result<Decimal, AppError> {
    let key = balance_key(reel, organization_id);
    let balance = tx
        .lock_balance(&key)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("盘号 {} 缺少库存余额", reel.reel_code)))?;
    validate_balance(reel, &balance)?;
    let expected_blocked = if reel.status == ReelStatus::Frozen {
        reel.remaining_length.value() - reel.reserved_length.value()
    } else {
        Decimal::ZERO
    };
    if balance.blocked != expected_blocked {
        return Err(AppError::Validation(format!(
            "盘号 {} 的冻结桶 {} 与状态 {} 不一致，请先完成冻结处置",
            reel.reel_code,
            balance.blocked,
            reel.status.as_code()
        )));
    }
    Ok(balance.blocked)
}

fn validate_balance(reel: &CableReel, balance: &InventoryBalance) -> Result<(), AppError> {
    if balance.on_hand != reel.remaining_length.value()
        || balance.reserved != reel.reserved_length.value()
    {
        return Err(AppError::Validation(format!(
            "盘号 {} 与库存余额不一致，不能执行质量处置",
            reel.reel_code
        )));
    }
    balance.check()?;
    Ok(())
}

/// 质量维度迁移。来源和目标桶都加锁；同维度只写冻结差额，异维度写一对守恒流水。
#[allow(clippy::too_many_arguments)]
async fn move_quality_balance(
    tx: &mut Box<dyn Transaction>,
    organization_id: OrganizationId,
    old_reel: &CableReel,
    new_reel: &CableReel,
    old_blocked: Decimal,
    new_blocked: Decimal,
    source: SourceRef,
    now: OffsetDateTime,
) -> Result<(), AppError> {
    let old_key = balance_key(old_reel, organization_id);
    let mut source_balance = tx
        .lock_balance(&old_key)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("盘号 {} 缺少库存余额", old_reel.reel_code)))?;
    validate_balance(old_reel, &source_balance)?;
    let new_key = balance_key(new_reel, organization_id);
    let length = old_reel.remaining_length.value();
    let cost = old_reel.remaining_cost_value;

    if old_key == new_key {
        if source_balance.blocked != old_blocked {
            return Err(AppError::Validation("质量冻结桶在事务中发生变化".into()));
        }
        source_balance.blocked = new_blocked;
        source_balance.check()?;
        tx.save_balance(&source_balance).await?;
        if old_blocked != new_blocked {
            tx.append_ledger(&ledger(
                &new_key,
                source,
                1,
                MovementKind::StockFreeze,
                Decimal::ZERO,
                Money::ZERO,
                new_blocked - old_blocked,
                now,
            ))
            .await?;
        }
        return Ok(());
    }

    let mut target_balance = tx
        .lock_balance(&new_key)
        .await?
        .unwrap_or_else(|| InventoryBalance::empty(new_key.clone()));
    if !target_balance.on_hand.is_zero()
        || !target_balance.reserved.is_zero()
        || !target_balance.blocked.is_zero()
    {
        return Err(AppError::Validation(format!(
            "盘号 {} 的目标质量维度存在非零余额，不能覆盖",
            old_reel.reel_code
        )));
    }
    source_balance.on_hand = Decimal::ZERO;
    source_balance.reserved = Decimal::ZERO;
    source_balance.blocked = Decimal::ZERO;
    target_balance.on_hand = length;
    target_balance.reserved = new_reel.reserved_length.value();
    target_balance.blocked = new_blocked;
    source_balance.check()?;
    target_balance.check()?;
    tx.save_balance(&source_balance).await?;
    tx.save_balance(&target_balance).await?;

    let correlation_id = new_id();
    let mut out = ledger(
        &old_key,
        source,
        1,
        MovementKind::TransferOut,
        -length,
        Money::ZERO - cost,
        -old_blocked,
        now,
    );
    out.correlation_id = correlation_id;
    tx.append_ledger(&out).await?;
    let mut inbound = ledger(
        &new_key,
        source,
        2,
        MovementKind::TransferIn,
        length,
        cost,
        new_blocked,
        now,
    );
    inbound.correlation_id = correlation_id;
    tx.append_ledger(&inbound).await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn scrap_balance(
    tx: &mut Box<dyn Transaction>,
    organization_id: OrganizationId,
    old_reel: &CableReel,
    reel: &CableReel,
    blocked: Decimal,
    source: SourceRef,
    now: OffsetDateTime,
) -> Result<(), AppError> {
    let key = balance_key(old_reel, organization_id);
    let mut balance = tx
        .lock_balance(&key)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("盘号 {} 缺少库存余额", old_reel.reel_code)))?;
    validate_balance(old_reel, &balance)?;
    if balance.blocked != blocked {
        return Err(AppError::Validation("报废冻结桶在事务中发生变化".into()));
    }
    let length = old_reel.remaining_length.value();
    let cost = old_reel.remaining_cost_value;
    balance.on_hand = Decimal::ZERO;
    balance.reserved = Decimal::ZERO;
    balance.blocked = Decimal::ZERO;
    balance.check()?;
    tx.save_balance(&balance).await?;
    let rejected_key = balance_key(reel, organization_id);
    let rejected_balance = tx
        .lock_balance(&rejected_key)
        .await?
        .unwrap_or_else(|| InventoryBalance::empty(rejected_key));
    if !rejected_balance.on_hand.is_zero()
        || !rejected_balance.reserved.is_zero()
        || !rejected_balance.blocked.is_zero()
    {
        return Err(AppError::Validation(
            "报废盘号的拒收质量桶存在非零余额".into(),
        ));
    }
    rejected_balance.check()?;
    tx.save_balance(&rejected_balance).await?;
    tx.append_ledger(&ledger(
        &key,
        source,
        1,
        MovementKind::StockAdjustment,
        -length,
        Money::ZERO - cost,
        -blocked,
        now,
    ))
    .await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn ledger(
    key: &BalanceKey,
    source: SourceRef,
    line_no: i32,
    kind: MovementKind,
    quantity_delta: Decimal,
    cost_delta: Money,
    blocked_delta: Decimal,
    now: OffsetDateTime,
) -> LedgerEntry {
    LedgerEntry {
        id: new_id(),
        key: key.clone(),
        source,
        line_no,
        kind,
        quantity_delta,
        base_unit_code: "m".into(),
        cost_delta,
        blocked_delta,
        correlation_id: new_id(),
        effective_at: now,
    }
}

#[allow(clippy::too_many_arguments)]
async fn append_reel_event(
    tx: &mut Box<dyn Transaction>,
    reel: &CableReel,
    inspection_id: DocumentId,
    event_type: &str,
    blocked_delta: Decimal,
    length_delta: Decimal,
    actor: UserId,
    reason: &str,
    now: OffsetDateTime,
) -> Result<(), AppError> {
    tx.append_reel_event(&ReelEvent {
        id: new_id(),
        tenant_id: reel.tenant_id,
        reel_id: reel.id,
        event_type: event_type.into(),
        source_document_type: SourceDocumentType::ReelStatusChange.as_code().into(),
        source_document_id: inspection_id,
        length_delta_m: length_delta,
        loss_length_m: Decimal::ZERO,
        reservation_id: None,
        reservation_delta_m: Decimal::ZERO,
        blocked_delta_m: blocked_delta,
        from_warehouse_id: None,
        to_warehouse_id: None,
        from_location_id: None,
        to_location_id: None,
        reason: Some(reason.into()),
        actor_user_id: Some(actor),
        occurred_at: now,
    })
    .await
}

async fn claim<T: serde::de::DeserializeOwned>(
    tx: &mut Box<dyn Transaction>,
    tenant_id: TenantId,
    key: &str,
    request_hash: &str,
) -> Result<Option<T>, AppError> {
    if key.trim().is_empty() {
        return Err(AppError::Validation("缺少幂等键 idempotency_key".into()));
    }
    match tx.claim_idempotency(tenant_id, key, request_hash).await? {
        IdempotencyClaim::New => Ok(None),
        IdempotencyClaim::Replay(json) => serde_json::from_str(&json)
            .map(Some)
            .map_err(|e| AppError::Storage(format!("幂等结果无法解析：{e}"))),
    }
}

#[allow(clippy::too_many_arguments)]
async fn finish<T: Serialize>(
    tx: &mut Box<dyn Transaction>,
    tenant_id: TenantId,
    idempotency_key: &str,
    actor: UserId,
    action: &str,
    inspection_id: DocumentId,
    result: &T,
    detail: serde_json::Value,
    now: OffsetDateTime,
) -> Result<(), AppError> {
    tx.append_audit(&AuditEvent {
        id: new_id(),
        tenant_id,
        actor_user_id: Some(actor),
        action: action.into(),
        target_type: "quality_inspection".into(),
        target_id: inspection_id,
        detail: detail.clone(),
        occurred_at: now,
    })
    .await?;
    tx.append_outbox(&OutboxEvent {
        id: new_id(),
        tenant_id,
        event_type: action.into(),
        payload: detail,
        created_at: now,
    })
    .await?;
    let response = serde_json::to_string(result).map_err(|e| AppError::Storage(e.to_string()))?;
    tx.save_idempotency_response(tenant_id, idempotency_key, &response)
        .await?;
    Ok(())
}

fn hash_request<T: Serialize>(command: &T) -> Result<String, AppError> {
    let bytes = serde_json::to_vec(command).map_err(|e| AppError::Validation(e.to_string()))?;
    Ok(hex::encode(Sha256::digest(bytes)))
}
