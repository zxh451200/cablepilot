//! #57 库存规划应用服务：快照评估、告警 hysteresis、采购建议与申请草稿。
//!
//! 所有写方法遵循同一事务序列：幂等 claim → 锁补货策略（单据）→ 锁 SKU/告警/
//! 建议 → 写业务聚合 → audit → outbox → 幂等响应 → commit。规划只读跨维度余额，
//! 不写 stock_ledger / inventory_balances / 盘号 / 成本层；确认不读取或修改库存。

use crate::domain::ids::{
    new_id, DocumentId, OrganizationId, PartnerId, SkuId, TenantId, UserId, WarehouseId,
};
use crate::domain::master::Sku;
use crate::domain::partner::PartnerType;
use crate::domain::stock_policy::{
    PurchaseRequestDraft, PurchaseSuggestion, PurchaseSuggestionStatus, StockAlert,
    StockAlertStatus, StockAssessment, StockPlanningInput, StockPolicy, StockRefreshDecision,
    StockSnapshot,
};
use crate::repository::{AuditEvent, Database, IdempotencyClaim, OutboxEvent, Transaction};
use crate::AppError;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use time::{OffsetDateTime, UtcOffset};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RefreshStockPlanningCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub warehouse_id: WarehouseId,
    pub sku_id: SkuId,
    pub as_of: OffsetDateTime,
    pub actor_user_id: UserId,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcknowledgeStockAlertCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub warehouse_id: WarehouseId,
    pub sku_id: SkuId,
    pub expected_episode_no: i64,
    pub expected_policy_version: i64,
    pub acknowledged_at: OffsetDateTime,
    pub actor_user_id: UserId,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConvertPurchaseSuggestionCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub warehouse_id: WarehouseId,
    pub sku_id: SkuId,
    pub suggestion_id: DocumentId,
    pub supplier_id: Option<PartnerId>,
    pub note: Option<String>,
    pub converted_at: OffsetDateTime,
    pub actor_user_id: UserId,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SaveStockPolicyCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub warehouse_id: WarehouseId,
    pub sku_id: SkuId,
    pub target_stock: Decimal,
    pub min_order_qty: Decimal,
    pub order_multiple: Decimal,
    pub lead_time_days: u32,
    pub enabled: bool,
    /// None 表示新建；Some 表示按版本 CAS 更新。
    pub expected_version: Option<i64>,
    pub actor_user_id: UserId,
    pub reason: String,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StockRefreshResult {
    pub snapshot: StockSnapshot,
    pub assessment: StockAssessment,
    pub alert: Option<StockAlert>,
    pub suggestion: Option<PurchaseSuggestion>,
}

#[derive(Clone)]
pub struct StockPlanningService {
    db: Arc<dyn Database>,
}

impl StockPlanningService {
    pub fn new(db: Arc<dyn Database>) -> Self {
        Self { db }
    }

    pub async fn list_policies(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
    ) -> Result<Vec<StockPolicy>, AppError> {
        self.db
            .list_stock_policies(tenant_id, organization_id)
            .await
    }

    pub async fn list_alerts(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        status: Option<StockAlertStatus>,
    ) -> Result<Vec<StockAlert>, AppError> {
        self.db
            .list_stock_alerts(tenant_id, organization_id, status)
            .await
    }

    pub async fn list_suggestions(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
    ) -> Result<Vec<PurchaseSuggestion>, AppError> {
        self.db
            .list_purchase_suggestions(tenant_id, organization_id)
            .await
    }

    pub async fn get_purchase_request_draft(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        draft_id: DocumentId,
    ) -> Result<PurchaseRequestDraft, AppError> {
        self.db
            .get_purchase_request_draft(tenant_id, organization_id, draft_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("采购申请草稿 {draft_id}")))
    }

    /// 保存仓库补货参数；SKU 安全库存不在此命令中。
    pub async fn save_policy(
        &self,
        command: SaveStockPolicyCommand,
    ) -> Result<StockPolicy, AppError> {
        let key = require_key(&command.idempotency_key, "补货策略")?;
        let reason = command.reason.trim();
        if reason.is_empty() {
            return Err(AppError::Validation("补货策略操作原因不能为空".into()));
        }
        if let Some(version) = command.expected_version {
            if version <= 0 {
                return Err(AppError::Validation("expected_version 必须大于 0".into()));
            }
        }
        let request_hash = hash_request(&("stock_policy.save", &command))?;
        let mut tx = self.db.begin().await?;
        if let Some(json) = claim_replay(&mut tx, command.tenant_id, key, &request_hash).await? {
            return serde_json::from_str(&json)
                .map_err(|error| AppError::Storage(format!("补货策略幂等结果无法解析：{error}")));
        }

        let current = tx
            .lock_stock_policy_for_update(
                command.tenant_id,
                command.organization_id,
                command.warehouse_id,
                command.sku_id,
            )
            .await?;
        let sku = lock_sku(&mut tx, command.tenant_id, command.sku_id).await?;
        if tx
            .get_warehouse(
                command.tenant_id,
                command.organization_id,
                command.warehouse_id,
            )
            .await?
            .is_none()
        {
            return Err(AppError::Validation(
                "仓库不存在或不属于当前账套/组织".into(),
            ));
        }
        let before = current.clone();
        let policy = match (current, command.expected_version) {
            (None, None) => StockPolicy::new(
                command.tenant_id,
                command.organization_id,
                command.warehouse_id,
                sku.id,
                command.target_stock,
                command.min_order_qty,
                command.order_multiple,
                command.lead_time_days,
                command.enabled,
                1,
            )
            .map_err(AppError::Domain)?,
            (None, Some(expected)) => {
                return Err(AppError::Conflict(format!(
                    "补货策略不存在，不能按版本 {expected} 更新"
                )))
            }
            (Some(_), None) => {
                return Err(AppError::Conflict(
                    "补货策略已存在，请提供 expected_version".into(),
                ))
            }
            (Some(mut policy), Some(expected)) => {
                if policy.version != expected {
                    return Err(AppError::Conflict(format!(
                        "补货策略当前版本 {}，请求版本 {expected} 已过期",
                        policy.version
                    )));
                }
                policy.target_stock = command.target_stock;
                policy.min_order_qty = command.min_order_qty;
                policy.order_multiple = command.order_multiple;
                policy.lead_time_days = command.lead_time_days;
                policy.enabled = command.enabled;
                policy.version += 1;
                policy.validate().map_err(AppError::Domain)?;
                tx.update_stock_policy(&policy, expected).await?;
                policy
            }
        };
        if before.is_none() {
            tx.insert_stock_policy(&policy).await?;
        }
        let now = OffsetDateTime::now_utc();
        let detail = serde_json::json!({
            "action": if before.is_some() { "updated" } else { "created" },
            "reason": reason,
            "actor_user_id": command.actor_user_id,
            "before": before,
            "after": &policy,
        });
        append_event(
            &mut tx,
            command.tenant_id,
            Some(command.actor_user_id),
            "stock_policy.saved",
            "warehouse_stock_policy",
            policy.sku_id,
            detail,
            now,
        )
        .await?;
        save_replay(&mut tx, command.tenant_id, key, &policy).await?;
        tx.commit().await?;
        Ok(policy)
    }

    /// 刷新一个仓 + SKU：跨 location 聚合，更新告警 episode 和采购建议。
    pub async fn refresh(
        &self,
        command: RefreshStockPlanningCommand,
    ) -> Result<StockRefreshResult, AppError> {
        let key = require_key(&command.idempotency_key, "库存规划刷新")?;
        let request_hash = hash_request(&("stock_planning.refresh", &command))?;
        let as_of = normalize_timestamp(command.as_of);
        let mut tx = self.db.begin().await?;
        if let Some(json) = claim_replay(&mut tx, command.tenant_id, key, &request_hash).await? {
            return serde_json::from_str(&json)
                .map_err(|error| AppError::Storage(format!("库存规划幂等结果无法解析：{error}")));
        }

        // 固定锁序：策略单据 → SKU 主数据 → 告警 → 建议。本服务不锁/写盘号、余额、成本层。
        let policy = tx
            .lock_stock_policy_for_update(
                command.tenant_id,
                command.organization_id,
                command.warehouse_id,
                command.sku_id,
            )
            .await?
            .ok_or_else(|| AppError::NotFound("仓库补货策略不存在".into()))?;
        let sku = lock_sku(&mut tx, command.tenant_id, command.sku_id).await?;
        let input = tx
            .get_stock_planning_input(
                command.tenant_id,
                command.organization_id,
                command.warehouse_id,
                command.sku_id,
            )
            .await?
            .unwrap_or_else(|| StockPlanningInput {
                tenant_id: command.tenant_id,
                organization_id: command.organization_id,
                warehouse_id: command.warehouse_id,
                sku_id: command.sku_id,
                balances: Vec::new(),
                in_transit_transfer: Decimal::ZERO,
                purchase_open: Decimal::ZERO,
            });
        let snapshot = StockSnapshot::from_planning_input(&input, &sku, as_of)?;
        let assessment = policy.assess(&sku, &snapshot)?;

        let mut alert = None;
        let mut suggestion = None;
        if policy.enabled {
            let current_alert = tx
                .find_stock_alert_for_update(
                    command.tenant_id,
                    command.organization_id,
                    command.warehouse_id,
                    command.sku_id,
                    None,
                )
                .await?;
            let next_episode_no = current_alert
                .as_ref()
                .map(|alert| {
                    alert
                        .episode_no
                        .checked_add(1)
                        .ok_or_else(|| AppError::Conflict("告警 episode 编号已耗尽".into()))
                })
                .transpose()?
                .unwrap_or(1);
            let decision = policy.refresh(
                &sku,
                current_alert.as_ref(),
                snapshot.clone(),
                next_episode_no,
            )?;
            match decision {
                StockRefreshDecision::NewEpisode { alert: created } => {
                    tx.insert_stock_alert(&created).await?;
                    alert = Some(created);
                }
                StockRefreshDecision::Continued { alert: updated }
                | StockRefreshDecision::Acknowledged { alert: updated }
                | StockRefreshDecision::Resolved { alert: updated } => {
                    let previous = current_alert.expect("更新决策必有当前告警");
                    tx.update_stock_alert(&updated, previous.episode_no, previous.policy_version)
                        .await?;
                    alert = Some(updated);
                }
                StockRefreshDecision::NoAlert => {}
            }

            let current_suggestion = tx
                .find_purchase_suggestion_for_update(
                    command.tenant_id,
                    command.organization_id,
                    command.warehouse_id,
                    command.sku_id,
                )
                .await?;
            let should_write_suggestion = if assessment.suggested_qty.is_zero() {
                current_suggestion
                    .as_ref()
                    .is_some_and(|suggestion| suggestion.status == PurchaseSuggestionStatus::Open)
            } else {
                true
            };
            suggestion = refresh_suggestion(
                current_suggestion,
                &policy,
                assessment.clone(),
                snapshot.clone(),
                as_of,
            )?;
            if should_write_suggestion {
                if let Some(updated) = suggestion.as_ref() {
                    if updated.version == 1 {
                        tx.insert_purchase_suggestion(updated).await?;
                    } else {
                        let expected_version = updated.version - 1;
                        tx.update_purchase_suggestion(updated, expected_version)
                            .await?;
                    }
                }
            }
        }

        let result = StockRefreshResult {
            snapshot,
            assessment,
            alert,
            suggestion,
        };
        let detail = serde_json::json!({
            "actor_user_id": command.actor_user_id,
            "warehouse_id": command.warehouse_id,
            "sku_id": command.sku_id,
            "policy_version": result.assessment.policy_version,
            "as_of": as_of,
            "result": &result,
        });
        append_event(
            &mut tx,
            command.tenant_id,
            Some(command.actor_user_id),
            "stock_planning.refreshed",
            "warehouse_stock_policy",
            command.sku_id,
            detail,
            as_of,
        )
        .await?;
        save_replay(&mut tx, command.tenant_id, key, &result).await?;
        tx.commit().await?;
        Ok(result)
    }

    /// episode + policy_version CAS 确认；不读取库存，也不写任何库存表。
    pub async fn acknowledge_alert(
        &self,
        command: AcknowledgeStockAlertCommand,
    ) -> Result<StockAlert, AppError> {
        let key = require_key(&command.idempotency_key, "告警确认")?;
        let request_hash = hash_request(&("stock_alert.acknowledge", &command))?;
        let acknowledged_at = normalize_timestamp(command.acknowledged_at);
        let mut tx = self.db.begin().await?;
        if let Some(json) = claim_replay(&mut tx, command.tenant_id, key, &request_hash).await? {
            return serde_json::from_str(&json)
                .map_err(|error| AppError::Storage(format!("告警确认幂等结果无法解析：{error}")));
        }
        let policy = tx
            .lock_stock_policy_for_update(
                command.tenant_id,
                command.organization_id,
                command.warehouse_id,
                command.sku_id,
            )
            .await?
            .ok_or_else(|| AppError::NotFound("仓库补货策略不存在".into()))?;
        let mut alert = tx
            .find_stock_alert_for_update(
                command.tenant_id,
                command.organization_id,
                command.warehouse_id,
                command.sku_id,
                Some(command.expected_episode_no),
            )
            .await?
            .ok_or_else(|| AppError::NotFound("告警 episode 不存在".into()))?;
        ensure_dimensions(&policy, &alert)?;
        let snapshot_before = alert.inventory_snapshot.clone();
        alert
            .acknowledge(
                command.expected_episode_no,
                command.expected_policy_version,
                command.actor_user_id,
                acknowledged_at,
            )
            .map_err(AppError::Domain)?;
        if alert.inventory_snapshot != snapshot_before {
            return Err(AppError::Validation("告警确认不得修改库存证据".into()));
        }
        tx.update_stock_alert(
            &alert,
            command.expected_episode_no,
            command.expected_policy_version,
        )
        .await?;
        let detail = serde_json::json!({
            "actor_user_id": command.actor_user_id,
            "episode_no": alert.episode_no,
            "policy_version": alert.policy_version,
            "acknowledged_at": acknowledged_at,
            "inventory_changed": false,
        });
        append_event(
            &mut tx,
            command.tenant_id,
            Some(command.actor_user_id),
            "stock_alert.acknowledged",
            "stock_alert_episode",
            alert.id,
            detail,
            acknowledged_at,
        )
        .await?;
        save_replay(&mut tx, command.tenant_id, key, &alert).await?;
        tx.commit().await?;
        Ok(alert)
    }

    /// 将 open 建议转换为采购申请草稿；不创建采购订单、不确认、不发送供应商。
    pub async fn convert_to_purchase_request_draft(
        &self,
        command: ConvertPurchaseSuggestionCommand,
    ) -> Result<PurchaseRequestDraft, AppError> {
        let key = require_key(&command.idempotency_key, "采购建议转换")?;
        let request_hash = hash_request(&("purchase_suggestion.convert", &command))?;
        let converted_at = normalize_timestamp(command.converted_at);
        let mut tx = self.db.begin().await?;
        if let Some(json) = claim_replay(&mut tx, command.tenant_id, key, &request_hash).await? {
            return serde_json::from_str(&json).map_err(|error| {
                AppError::Storage(format!("采购申请草稿幂等结果无法解析：{error}"))
            });
        }
        let policy = tx
            .lock_stock_policy_for_update(
                command.tenant_id,
                command.organization_id,
                command.warehouse_id,
                command.sku_id,
            )
            .await?
            .ok_or_else(|| AppError::NotFound("仓库补货策略不存在".into()))?;
        let mut suggestion = tx
            .find_purchase_suggestion_by_id_for_update(
                command.tenant_id,
                command.organization_id,
                command.suggestion_id,
            )
            .await?
            .ok_or_else(|| AppError::NotFound(format!("采购建议 {}", command.suggestion_id)))?;
        ensure_dimensions(&policy, &suggestion)?;
        if suggestion.status != PurchaseSuggestionStatus::Open || suggestion.draft_id.is_some() {
            return Err(AppError::Conflict("采购建议已转换或已关闭".into()));
        }
        if let Some(supplier_id) = command.supplier_id {
            let supplier = tx
                .find_partner(command.tenant_id, supplier_id)
                .await?
                .ok_or_else(|| AppError::NotFound(format!("供应商 {supplier_id}")))?;
            validate_supplier_type(supplier.partner_type)?;
        }
        let document_no = tx
            .next_document_number(command.tenant_id, "purchase_request_draft", "PRQ")
            .await?;
        let draft = PurchaseRequestDraft::from_suggestion(
            &suggestion,
            document_no,
            command.supplier_id,
            command.note,
            converted_at,
        )
        .map_err(AppError::Domain)?;
        tx.insert_purchase_request_draft(&draft).await?;
        let expected_version = suggestion.version;
        suggestion
            .mark_converted(draft.id, converted_at)
            .map_err(AppError::Domain)?;
        tx.update_purchase_suggestion(&suggestion, expected_version)
            .await?;
        let detail = serde_json::json!({
            "actor_user_id": command.actor_user_id,
            "suggestion_id": suggestion.id,
            "draft_id": draft.id,
            "document_no": draft.document_no,
            "purchase_order_created": false,
            "supplier_notified": false,
        });
        append_event(
            &mut tx,
            command.tenant_id,
            Some(command.actor_user_id),
            "purchase_suggestion.converted_to_draft",
            "purchase_request_draft",
            draft.id,
            detail,
            converted_at,
        )
        .await?;
        save_replay(&mut tx, command.tenant_id, key, &draft).await?;
        tx.commit().await?;
        Ok(draft)
    }
}

fn refresh_suggestion(
    current: Option<PurchaseSuggestion>,
    policy: &StockPolicy,
    assessment: StockAssessment,
    snapshot: StockSnapshot,
    as_of: OffsetDateTime,
) -> Result<Option<PurchaseSuggestion>, AppError> {
    if current
        .as_ref()
        .is_some_and(|suggestion| as_of < suggestion.updated_at)
    {
        return Err(AppError::Conflict(
            "库存快照时间不能早于当前采购建议更新时间".into(),
        ));
    }
    if assessment.suggested_qty.is_zero() {
        return match current {
            Some(mut suggestion) if suggestion.status == PurchaseSuggestionStatus::Open => {
                suggestion.dismiss(as_of).map_err(AppError::Domain)?;
                Ok(Some(suggestion))
            }
            other => Ok(other),
        };
    }
    match current {
        Some(mut suggestion) if suggestion.status == PurchaseSuggestionStatus::Open => {
            suggestion
                .refresh_open(assessment, snapshot, as_of)
                .map_err(AppError::Domain)?;
            Ok(Some(suggestion))
        }
        _ => Ok(Some(
            PurchaseSuggestion::new(policy, assessment, snapshot, as_of)
                .map_err(AppError::Domain)?,
        )),
    }
}

async fn lock_sku(
    tx: &mut Box<dyn Transaction>,
    tenant_id: TenantId,
    sku_id: SkuId,
) -> Result<Sku, AppError> {
    tx.lock_sku_for_update(tenant_id, sku_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("商品 {sku_id}")))
}

fn ensure_dimensions<T>(policy: &StockPolicy, value: &T) -> Result<(), AppError>
where
    T: HasStockDimensions,
{
    if value.tenant_id() != policy.tenant_id
        || value.organization_id() != policy.organization_id
        || value.warehouse_id() != policy.warehouse_id
        || value.sku_id() != policy.sku_id
    {
        return Err(AppError::Conflict(
            "补货策略与目标聚合的库存维度不一致".into(),
        ));
    }
    Ok(())
}

trait HasStockDimensions {
    fn tenant_id(&self) -> TenantId;
    fn organization_id(&self) -> OrganizationId;
    fn warehouse_id(&self) -> WarehouseId;
    fn sku_id(&self) -> SkuId;
}

impl HasStockDimensions for StockAlert {
    fn tenant_id(&self) -> TenantId {
        self.tenant_id
    }
    fn organization_id(&self) -> OrganizationId {
        self.organization_id
    }
    fn warehouse_id(&self) -> WarehouseId {
        self.warehouse_id
    }
    fn sku_id(&self) -> SkuId {
        self.sku_id
    }
}

impl HasStockDimensions for PurchaseSuggestion {
    fn tenant_id(&self) -> TenantId {
        self.tenant_id
    }
    fn organization_id(&self) -> OrganizationId {
        self.organization_id
    }
    fn warehouse_id(&self) -> WarehouseId {
        self.warehouse_id
    }
    fn sku_id(&self) -> SkuId {
        self.sku_id
    }
}

fn normalize_timestamp(value: OffsetDateTime) -> OffsetDateTime {
    value.to_offset(UtcOffset::UTC)
}

fn validate_supplier_type(partner_type: PartnerType) -> Result<(), AppError> {
    if !matches!(partner_type, PartnerType::Supplier | PartnerType::Both) {
        return Err(AppError::Validation(
            "采购申请供应商必须是供应商伙伴".into(),
        ));
    }
    Ok(())
}

fn require_key<'a>(key: &'a str, operation: &str) -> Result<&'a str, AppError> {
    let key = key.trim();
    if key.is_empty() {
        return Err(AppError::Validation(format!("缺少{operation}幂等键")));
    }
    Ok(key)
}

fn hash_request(request: &impl Serialize) -> Result<String, AppError> {
    let bytes = serde_json::to_vec(request)
        .map_err(|error| AppError::Validation(format!("库存规划请求无法序列化：{error}")))?;
    Ok(hex::encode(Sha256::digest(bytes)))
}

async fn claim_replay(
    tx: &mut Box<dyn Transaction>,
    tenant_id: TenantId,
    key: &str,
    request_hash: &str,
) -> Result<Option<String>, AppError> {
    match tx.claim_idempotency(tenant_id, key, request_hash).await? {
        IdempotencyClaim::New => Ok(None),
        IdempotencyClaim::Replay(json) => Ok(Some(json)),
    }
}

async fn save_replay<T: Serialize>(
    tx: &mut Box<dyn Transaction>,
    tenant_id: TenantId,
    key: &str,
    response: &T,
) -> Result<(), AppError> {
    let json = serde_json::to_string(response)
        .map_err(|error| AppError::Storage(format!("库存规划幂等响应无法序列化：{error}")))?;
    tx.save_idempotency_response(tenant_id, key, &json).await
}

#[allow(clippy::too_many_arguments)]
async fn append_event(
    tx: &mut Box<dyn Transaction>,
    tenant_id: TenantId,
    actor_user_id: Option<UserId>,
    action: &str,
    target_type: &str,
    target_id: uuid::Uuid,
    detail: serde_json::Value,
    now: OffsetDateTime,
) -> Result<(), AppError> {
    tx.append_audit(&AuditEvent {
        id: new_id(),
        tenant_id,
        actor_user_id,
        action: action.into(),
        target_type: target_type.into(),
        target_id,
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
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::ids::new_id;
    use crate::domain::master::Sku;

    fn at(second: i64) -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(1_767_225_600 + second).unwrap()
    }

    fn fixture() -> (Sku, StockPolicy, StockAssessment, StockSnapshot) {
        let sku = Sku::new_with_stock_levels(
            new_id(),
            "SKU",
            "商品",
            false,
            Decimal::from(3),
            Decimal::from(5),
        )
        .unwrap();
        let policy = StockPolicy::new(
            sku.tenant_id,
            new_id(),
            new_id(),
            sku.id,
            Decimal::from(20),
            Decimal::from(4),
            Decimal::from(3),
            2,
            true,
            1,
        )
        .unwrap();
        let snapshot = StockSnapshot::new(
            Decimal::from(8),
            Decimal::from(1),
            Decimal::from(2),
            Decimal::from(2),
            Decimal::from(1),
            Decimal::from(2),
            at(0),
            "pcs",
        )
        .unwrap();
        let assessment = policy.assess(&sku, &snapshot).unwrap();
        (sku, policy, assessment, snapshot)
    }

    #[test]
    fn supplier_and_both_partner_types_are_valid_for_request_drafts() {
        assert!(validate_supplier_type(PartnerType::Supplier).is_ok());
        assert!(validate_supplier_type(PartnerType::Both).is_ok());
        assert!(validate_supplier_type(PartnerType::Customer).is_err());
    }

    #[test]
    fn write_timestamps_are_normalized_to_utc_without_changing_the_instant() {
        let offset = UtcOffset::from_hms(8, 0, 0).unwrap();
        let local = at(0).to_offset(offset);
        let normalized = normalize_timestamp(local);
        assert_eq!(normalized.offset(), UtcOffset::UTC);
        assert_eq!(normalized.unix_timestamp(), local.unix_timestamp());
        assert_eq!(normalized.nanosecond(), local.nanosecond());
    }

    #[test]
    fn refresh_updates_open_suggestion_and_dismisses_it_when_shortage_is_zero() {
        let (_sku, mut policy, mut assessment, snapshot) = fixture();
        let created =
            PurchaseSuggestion::new(&policy, assessment.clone(), snapshot.clone(), at(0)).unwrap();
        let id = created.id;
        policy.version = 2;
        assessment.policy_version = 2;
        let refreshed = refresh_suggestion(
            Some(created),
            &policy,
            assessment.clone(),
            snapshot.clone(),
            at(1),
        )
        .unwrap()
        .unwrap();
        assert_eq!(refreshed.id, id);
        assert_eq!(refreshed.version, 2);
        assert_eq!(refreshed.assessment.policy_version, 2);
        let mut no_shortage = assessment;
        no_shortage.raw = Decimal::ZERO;
        no_shortage.shortage = Decimal::ZERO;
        no_shortage.suggested_qty = Decimal::ZERO;
        let dismissed = refresh_suggestion(Some(refreshed), &policy, no_shortage, snapshot, at(2))
            .unwrap()
            .unwrap();
        assert_eq!(dismissed.status, PurchaseSuggestionStatus::Dismissed);
    }

    #[test]
    fn converted_suggestion_is_immutable_and_next_shortage_creates_a_new_one() {
        let (_sku, policy, assessment, snapshot) = fixture();
        let mut converted =
            PurchaseSuggestion::new(&policy, assessment.clone(), snapshot.clone(), at(0)).unwrap();
        converted.mark_converted(new_id(), at(1)).unwrap();
        let old_id = converted.id;
        assert!(refresh_suggestion(
            Some(converted.clone()),
            &policy,
            assessment.clone(),
            snapshot.clone(),
            at(0),
        )
        .is_err());
        let next = refresh_suggestion(Some(converted), &policy, assessment, snapshot, at(2))
            .unwrap()
            .unwrap();
        assert_ne!(next.id, old_id);
        assert_eq!(next.status, PurchaseSuggestionStatus::Open);
        assert_eq!(next.draft_id, None);
    }

    #[test]
    fn request_draft_keeps_suggestion_evidence_and_never_has_order_identity() {
        let (_sku, policy, assessment, snapshot) = fixture();
        let suggestion =
            PurchaseSuggestion::new(&policy, assessment, snapshot.clone(), at(0)).unwrap();
        let draft = PurchaseRequestDraft::from_suggestion(
            &suggestion,
            "PRQ-TEST".into(),
            None,
            None,
            at(1),
        )
        .unwrap();
        assert_eq!(draft.source_suggestion_id, suggestion.id);
        assert_eq!(draft.quantity, suggestion.assessment.suggested_qty);
        assert_eq!(
            draft.status,
            crate::domain::stock_policy::PurchaseRequestDraftStatus::Draft
        );
        assert_eq!(draft.warehouse_id, suggestion.warehouse_id);
        assert_eq!(draft.unit, snapshot.unit);
    }
}
