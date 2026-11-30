//! 库存过账服务：库存流水、余额和盘号长度由库存服务统一原子写入。
//!
//! 每个过账方法都按同样的步骤，在一个数据库事务里完成：
//!   1. 检查幂等键（同一请求重复提交，直接返回上次结果）
//!   2. 锁定并读取盘号
//!   3. 调用领域规则（domain::reel）计算扣减和成本
//!   4. 写库存流水、盘号事件、更新余额
//!   5. 写审计日志和待发布事件，然后提交
//!
//! 任何一步出错就直接 `return Err(...)`，事务对象被丢弃时会自动回滚。

use crate::domain::ids::{
    new_id, DocumentId, OrganizationId, ReelId, SkuId, TenantId, UserId, WarehouseId,
};
use crate::domain::inventory::{
    BalanceKey, InventoryBalance, LedgerEntry, MovementKind, NewTransferOrderLine,
    SourceDocumentType, SourceRef, TransferOrder, TransferOrderLine, TransferOrderStatus,
};
use crate::domain::quantity::{Meters, Money};
use crate::domain::reel::{CableReel, Consumption, CutRequest, NewReel, QualityStatus, ReelStatus};
use crate::domain::reservation::{ReservationStatus, StockReservation};
use crate::domain::sales::{SalesOrder, SalesOrderLine};
use crate::domain::DomainError;
use crate::repository::{
    AuditEvent, Database, IdempotencyClaim, OutboxEvent, ReelEvent, Transaction,
};
use crate::AppError;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use time::OffsetDateTime;
use uuid::Uuid;

/// 采购入库一整盘。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReceiveReelCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub warehouse_id: WarehouseId,
    #[serde(default)]
    pub location_id: Option<crate::domain::location::WarehouseLocationId>,
    pub sku_id: SkuId,
    pub reel_code: String,
    pub lot_code: Option<String>,
    pub length_m: Decimal,
    pub cost_value: Decimal,
    pub quality_status: QualityStatus,
    pub receipt_id: DocumentId,
    /// 同一张收货单里的行号（流水唯一键的一部分；单盘直收传 1）。
    pub line_no: i32,
    pub idempotency_key: String,
    pub actor_user_id: Option<UserId>,
}

/// 零切出库。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CutReelCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub reel_id: ReelId,
    pub planned_length_m: Decimal,
    pub actual_length_m: Decimal,
    pub loss_length_m: Decimal,
    pub tolerance_m: Decimal,
    pub issue_id: DocumentId,
    pub idempotency_key: String,
    pub actor_user_id: Option<UserId>,
}

/// 盘点调整命令。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdjustReelCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub reel_id: ReelId,
    /// 实测长度（盘点结果）。
    pub counted_length_m: Decimal,
    pub reason: String,
    pub adjustment_id: DocumentId,
    pub idempotency_key: String,
    pub actor_user_id: Option<UserId>,
}

/// 盘点调整结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdjustReelResult {
    pub reel: CableReel,
    /// 差异 = 实测 - 账面（正为盘盈，负为盘亏，0 为一致）。
    pub delta: Decimal,
    pub reason: String,
}

/// 非盘号商品按数量出库。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IssueQuantityCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub warehouse_id: WarehouseId,
    pub sku_id: SkuId,
    pub quantity: Decimal,
    /// 关联的销售订单（审计 / 关联用）。
    pub order_id: DocumentId,
    pub idempotency_key: String,
    pub actor_user_id: Option<UserId>,
}

/// 按数量出库结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuantityIssueResult {
    pub quantity: Decimal,
}

/// 整盘出库。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IssueWholeReelCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub reel_id: ReelId,
    pub issue_id: DocumentId,
    pub idempotency_key: String,
    pub actor_user_id: Option<UserId>,
}

/// 同组织内即时移库：立即改变盘号仓位，并在来源/目的仓生成一对守恒流水。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferReelCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub reel_id: ReelId,
    pub from_warehouse_id: WarehouseId,
    pub to_warehouse_id: WarehouseId,
    pub reason: String,
    pub transfer_id: DocumentId,
    pub expected_version: i64,
    pub idempotency_key: String,
    pub actor_user_id: Option<UserId>,
}

/// 冻结盘号。冻结量 = 剩余长度 - 已预留长度，预留桶不重复扣减。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FreezeReelCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub reel_id: ReelId,
    pub reason: String,
    pub operation_id: DocumentId,
    pub expected_version: i64,
    pub idempotency_key: String,
    pub actor_user_id: Option<UserId>,
}

/// 解冻盘号，恢复可用量；仍有预留时恢复为 Reserved。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnfreezeReelCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub reel_id: ReelId,
    pub reason: String,
    pub operation_id: DocumentId,
    pub expected_version: i64,
    pub idempotency_key: String,
    pub actor_user_id: Option<UserId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferReelResult {
    pub reel: CableReel,
    pub from_warehouse_id: WarehouseId,
    pub to_warehouse_id: WarehouseId,
    pub transferred_m: Decimal,
    pub transferred_cost_value: Money,
    pub reason: String,
}

/// 新建仓库调拨单。整盘行必须给 reel_id；非盘号行给计划数量和单位成本快照。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateTransferOrderCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub from_warehouse_id: WarehouseId,
    pub to_warehouse_id: WarehouseId,
    pub note: Option<String>,
    pub lines: Vec<NewTransferOrderLine>,
    pub idempotency_key: String,
    pub actor_user_id: Option<UserId>,
}

/// 调拨单状态命令（提交、审批、发出、确认在途、取消）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferOrderCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub transfer_order_id: DocumentId,
    pub expected_version: i64,
    pub idempotency_key: String,
    pub actor_user_id: Option<UserId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReceiveTransferLineCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub transfer_order_id: DocumentId,
    pub line_id: DocumentId,
    pub received_qty: Decimal,
    pub expected_version: i64,
    pub idempotency_key: String,
    pub actor_user_id: Option<UserId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloseTransferDifferenceCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub transfer_order_id: DocumentId,
    pub reason: String,
    pub approved_by: UserId,
    pub expected_version: i64,
    pub idempotency_key: String,
    pub actor_user_id: Option<UserId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferOrderResult {
    pub order: TransferOrder,
    pub lines: Vec<TransferOrderLine>,
    /// 仍位于独立在途桶的数量；正常关闭和差异冲销后必须为 0。
    pub remaining_in_transit: Decimal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReelFreezeResult {
    pub reel: CableReel,
    pub frozen: bool,
    /// 本次冻结/解冻变化的不可用长度；不含已预留长度。
    pub blocked_length_m: Decimal,
    pub reason: String,
}

/// 预留一段长度（给某个订单留着，别人不能切）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReserveReelCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub reel_id: ReelId,
    pub length_m: Decimal,
    /// 预留给哪张销售订单（销售单据完整建模前由调用方生成占位单据号）。
    pub order_id: DocumentId,
    pub idempotency_key: String,
    pub actor_user_id: Option<UserId>,
}

/// 取消一段预留。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseReservationCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub reel_id: ReelId,
    pub length_m: Decimal,
    pub order_id: DocumentId,
    pub idempotency_key: String,
    pub actor_user_id: Option<UserId>,
}

/// 过账结果。同一幂等键重复提交时原样返回。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostingResult {
    pub reel: CableReel,
    pub delivered_m: Decimal,
    pub loss_m: Decimal,
    pub cost_out: Decimal,
}

/// 预留操作结果（不产生库存数量变化，只改预留和状态）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReservationResult {
    pub reel: CableReel,
    pub reserved_length_m: Decimal,
}

/// 管理员释放历史无主预留。必须显式提供操作人，不能借用随机订单号绕过归属校验。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseLegacyReservationCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub reel_id: ReelId,
    pub reservation_id: DocumentId,
    pub quantity: Decimal,
    pub reason: String,
    pub idempotency_key: String,
    pub actor_user_id: UserId,
}

/// 历史无主预留释放结果；幂等重放时原样返回。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegacyReservationReleaseResult {
    pub reservation: StockReservation,
    pub reel: CableReel,
    pub released_length_m: Decimal,
    pub reason: String,
}

/// 盘号对账结果：用入库长度和事件、流水分别重算剩余长度，和当前记录对比（规格 24.5）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReelReconciliation {
    pub reel_id: ReelId,
    pub recorded_remaining_m: Decimal,
    pub rebuilt_from_events_m: Decimal,
    pub rebuilt_from_ledger_m: Decimal,
    pub balance_on_hand: Decimal,
    pub recorded_remaining_cost: Decimal,
    pub rebuilt_from_ledger_cost: Decimal,
    pub recorded_reserved_m: Decimal,
    pub rebuilt_from_events_reserved_m: Decimal,
    pub balance_reserved: Decimal,
    pub recorded_blocked_m: Decimal,
    pub rebuilt_from_events_blocked_m: Decimal,
    pub rebuilt_from_ledger_blocked_m: Decimal,
    pub balance_blocked: Decimal,
    pub consistent: bool,
}

#[derive(Clone)]
pub struct InventoryService {
    pub(crate) db: Arc<dyn Database>,
}

impl InventoryService {
    pub fn new(db: Arc<dyn Database>) -> InventoryService {
        InventoryService { db }
    }

    /// 采购入库一整盘电缆。
    pub async fn receive_reel(&self, cmd: ReceiveReelCommand) -> Result<PostingResult, AppError> {
        let mut tx = self.db.begin().await?;

        // 1. 幂等检查
        let request_hash = hash_request(&cmd)?;
        if let Some(previous) =
            check_idempotency(&mut tx, cmd.tenant_id, &cmd.idempotency_key, &request_hash).await?
        {
            return Ok(previous);
        }

        // 2. 在当前事务内过账，不自行提交。
        let result = self
            .receive_reel_in_transaction(&mut tx, cmd.clone())
            .await?;
        save_posting_response(&mut tx, cmd.tenant_id, &cmd.idempotency_key, &result).await?;
        tx.commit().await?;
        Ok(result)
    }

    /// 在调用方事务内采购入库。采购收货负责单据级幂等和提交，库存写入不另开事务。
    pub(crate) async fn receive_reel_in_transaction(
        &self,
        tx: &mut Box<dyn Transaction>,
        cmd: ReceiveReelCommand,
    ) -> Result<PostingResult, AppError> {
        validate_warehouse(tx, cmd.tenant_id, cmd.organization_id, cmd.warehouse_id).await?;
        if let Some(location_id) = cmd.location_id {
            let location = tx
                .get_warehouse_location(
                    cmd.tenant_id,
                    cmd.organization_id,
                    cmd.warehouse_id,
                    location_id,
                )
                .await?
                .ok_or_else(|| AppError::NotFound(format!("库位 {location_id}")))?;
            if location.tenant_id != cmd.tenant_id
                || location.organization_id != cmd.organization_id
                || location.warehouse_id != cmd.warehouse_id
            {
                return Err(AppError::Validation("库位不属于盘号所在仓库".into()));
            }
            location.ensure_active()?;
            let rack = tx
                .get_warehouse_rack(
                    cmd.tenant_id,
                    cmd.organization_id,
                    cmd.warehouse_id,
                    location.rack_id,
                )
                .await?
                .ok_or_else(|| AppError::NotFound(format!("货架 {}", location.rack_id)))?;
            location.validate_rack(&rack)?;
            if let Some(zone_id) = location.zone_id {
                let zone = tx
                    .get_warehouse_zone(
                        cmd.tenant_id,
                        cmd.organization_id,
                        cmd.warehouse_id,
                        zone_id,
                    )
                    .await?
                    .ok_or_else(|| AppError::NotFound(format!("区域 {zone_id}")))?;
                location.ensure_zone_active(Some(&zone))?;
            }
        }
        let sku = match tx.get_sku(cmd.tenant_id, cmd.sku_id).await? {
            Some(sku) => sku,
            None => return Err(AppError::NotFound(format!("商品 {}", cmd.sku_id))),
        };
        sku.ensure_active().map_err(AppError::Domain)?;
        if !sku.reel_tracked {
            return Err(AppError::Validation(format!(
                "商品 {} 没有启用盘号管理",
                sku.code
            )));
        }
        if cmd.reel_code.trim().is_empty() {
            return Err(AppError::Validation("盘号不能为空".to_string()));
        }

        let new_reel = NewReel {
            tenant_id: cmd.tenant_id,
            sku_id: cmd.sku_id,
            warehouse_id: cmd.warehouse_id,
            location_id: cmd.location_id,
            reel_code: cmd.reel_code.trim().to_string(),
            lot_code: cmd.lot_code.clone(),
            length: Meters::positive(cmd.length_m, "length_m")?,
            cost_value: Money::new(cmd.cost_value, "cost_value")?,
            quality_status: cmd.quality_status,
        };
        let reel = CableReel::receive(new_reel)?;
        tx.insert_reel(&reel).await?;

        let now = OffsetDateTime::now_utc();
        let source = SourceRef {
            doc_type: SourceDocumentType::PurchaseReceipt,
            doc_id: cmd.receipt_id,
        };
        let key = balance_key(&reel, cmd.organization_id);
        let length = reel.original_length.value();

        let mut balance = match tx.lock_balance(&key).await? {
            Some(balance) => balance,
            None => InventoryBalance::empty(key.clone()),
        };
        balance.apply(length)?;
        tx.save_balance(&balance).await?;

        let entry = new_ledger_entry(
            &key,
            source,
            cmd.line_no,
            MovementKind::ReceiveReel,
            length,
            reel.remaining_cost_value,
            &sku.base_unit_code,
            now,
        );
        tx.append_ledger(&entry).await?;

        let event = new_reel_event(
            &reel,
            "received",
            source,
            length,
            Decimal::ZERO,
            cmd.actor_user_id,
            now,
        );
        tx.append_reel_event(&event).await?;

        let result = PostingResult {
            reel,
            delivered_m: length,
            loss_m: Decimal::ZERO,
            cost_out: Decimal::ZERO,
        };
        record_posting(
            tx,
            cmd.tenant_id,
            cmd.actor_user_id,
            "reel.received",
            &result,
            now,
        )
        .await?;
        Ok(result)
    }

    /// 零切出库：从一盘上切下一段卖给客户。
    pub async fn cut_reel(&self, cmd: CutReelCommand) -> Result<PostingResult, AppError> {
        let mut tx = self.db.begin().await?;

        let request_hash = hash_request(&cmd)?;
        if let Some(previous) =
            check_idempotency(&mut tx, cmd.tenant_id, &cmd.idempotency_key, &request_hash).await?
        {
            return Ok(previous);
        }

        let result = self
            .cut_reel_in_transaction(&mut tx, cmd.clone(), None, None, None, 1)
            .await?;
        save_posting_response(&mut tx, cmd.tenant_id, &cmd.idempotency_key, &result).await?;
        tx.commit().await?;
        Ok(result)
    }

    /// 整盘出库。
    pub async fn issue_whole_reel(
        &self,
        cmd: IssueWholeReelCommand,
    ) -> Result<PostingResult, AppError> {
        let mut tx = self.db.begin().await?;

        let request_hash = hash_request(&cmd)?;
        if let Some(previous) =
            check_idempotency(&mut tx, cmd.tenant_id, &cmd.idempotency_key, &request_hash).await?
        {
            return Ok(previous);
        }

        let result = self
            .issue_whole_reel_in_transaction(&mut tx, cmd.clone(), None, None, None, 1)
            .await?;
        save_posting_response(&mut tx, cmd.tenant_id, &cmd.idempotency_key, &result).await?;
        tx.commit().await?;
        Ok(result)
    }

    /// 在调用方事务内零切。销售交付先校验 SKU 和剩余可出库量，再写任何库存记录。
    pub(crate) async fn cut_reel_in_transaction(
        &self,
        tx: &mut Box<dyn Transaction>,
        cmd: CutReelCommand,
        expected_sku_id: Option<SkuId>,
        expected_warehouse_id: Option<WarehouseId>,
        max_delivered_m: Option<Decimal>,
        ledger_line_no: i32,
    ) -> Result<PostingResult, AppError> {
        let request = CutRequest {
            planned: Meters::positive(cmd.planned_length_m, "planned_length_m")?,
            actual: Meters::positive(cmd.actual_length_m, "actual_length_m")?,
            loss: Meters::new(cmd.loss_length_m, "loss_length_m")?,
            tolerance: Meters::new(cmd.tolerance_m, "tolerance_m")?,
        };
        let mut reel = lock_reel(tx, cmd.tenant_id, cmd.reel_id).await?;
        validate_reel_organization(tx, &reel, cmd.organization_id).await?;
        validate_delivery_reel(&reel, expected_sku_id, expected_warehouse_id)?;
        let old_version = reel.version;
        let consumption = reel.cut(request)?;
        validate_delivery_quantity(consumption.delivered.value(), max_delivered_m)?;

        let source = SourceRef {
            doc_type: SourceDocumentType::SalesIssue,
            doc_id: cmd.issue_id,
        };
        save_consumption(
            tx,
            &mut reel,
            old_version,
            cmd.organization_id,
            source,
            &consumption,
            MovementKind::CutIssue,
            cmd.actor_user_id,
            ledger_line_no,
        )
        .await?;

        let now = OffsetDateTime::now_utc();
        let result = PostingResult {
            reel,
            delivered_m: consumption.delivered.value(),
            loss_m: consumption.loss.value(),
            cost_out: consumption.cost_out.value(),
        };
        record_posting(
            tx,
            cmd.tenant_id,
            cmd.actor_user_id,
            "reel.cut",
            &result,
            now,
        )
        .await?;
        Ok(result)
    }

    /// 在调用方事务内整盘出库。销售交付先校验 SKU 和剩余可出库量，再写任何库存记录。
    pub(crate) async fn issue_whole_reel_in_transaction(
        &self,
        tx: &mut Box<dyn Transaction>,
        cmd: IssueWholeReelCommand,
        expected_sku_id: Option<SkuId>,
        expected_warehouse_id: Option<WarehouseId>,
        max_delivered_m: Option<Decimal>,
        ledger_line_no: i32,
    ) -> Result<PostingResult, AppError> {
        let mut reel = lock_reel(tx, cmd.tenant_id, cmd.reel_id).await?;
        validate_reel_organization(tx, &reel, cmd.organization_id).await?;
        validate_delivery_reel(&reel, expected_sku_id, expected_warehouse_id)?;
        let old_version = reel.version;
        let consumption = reel.issue_whole()?;
        validate_delivery_quantity(consumption.delivered.value(), max_delivered_m)?;

        let source = SourceRef {
            doc_type: SourceDocumentType::SalesIssue,
            doc_id: cmd.issue_id,
        };
        save_consumption(
            tx,
            &mut reel,
            old_version,
            cmd.organization_id,
            source,
            &consumption,
            MovementKind::WholeReelIssue,
            cmd.actor_user_id,
            ledger_line_no,
        )
        .await?;

        let now = OffsetDateTime::now_utc();
        let result = PostingResult {
            reel,
            delivered_m: consumption.delivered.value(),
            loss_m: consumption.loss.value(),
            cost_out: consumption.cost_out.value(),
        };
        record_posting(
            tx,
            cmd.tenant_id,
            cmd.actor_user_id,
            "reel.issued_whole",
            &result,
            now,
        )
        .await?;
        Ok(result)
    }

    /// 同组织即时移库。来源与目的仓余额、长度和成本在同一事务内守恒。
    pub async fn transfer_reel(
        &self,
        mut cmd: TransferReelCommand,
    ) -> Result<TransferReelResult, AppError> {
        cmd.reason = require_reason(cmd.reason, "移库原因")?;
        validate_expected_version(cmd.expected_version)?;
        if cmd.from_warehouse_id == cmd.to_warehouse_id {
            return Err(AppError::Validation("来源仓与目的仓不能相同".into()));
        }

        let request_hash = hash_request(&cmd)?;
        let mut tx = self.db.begin().await?;
        if let Some(previous) =
            check_idempotency(&mut tx, cmd.tenant_id, &cmd.idempotency_key, &request_hash).await?
        {
            return Ok(previous);
        }

        let mut reel = lock_reel(&mut tx, cmd.tenant_id, cmd.reel_id).await?;
        validate_expected_version(reel.version)?;
        if reel.version != cmd.expected_version {
            return Err(version_conflict(&reel, cmd.expected_version));
        }
        validate_reel_organization(&mut tx, &reel, cmd.organization_id).await?;
        if reel.warehouse_id != cmd.from_warehouse_id {
            return Err(AppError::Validation(format!(
                "盘号 {} 当前在仓库 {}，不是指定的来源仓 {}",
                reel.reel_code, reel.warehouse_id, cmd.from_warehouse_id
            )));
        }
        validate_warehouse(
            &mut tx,
            cmd.tenant_id,
            cmd.organization_id,
            cmd.to_warehouse_id,
        )
        .await?;

        let source_key = balance_key(&reel, cmd.organization_id);
        let destination_key = BalanceKey {
            warehouse_id: cmd.to_warehouse_id,
            location_id: None,
            ..source_key.clone()
        };
        let mut keys = vec![source_key.clone(), destination_key.clone()];
        keys.sort_by_key(|key| key.dimension_key());

        // 先锁盘号，再按规范化维度键的固定顺序锁余额，避免并发移库死锁。
        let mut locked = Vec::with_capacity(keys.len());
        for key in keys {
            let balance = tx
                .lock_balance(&key)
                .await?
                .unwrap_or_else(|| InventoryBalance::empty(key.clone()));
            locked.push((key, balance));
        }
        let source_balance = locked
            .iter()
            .find(|(key, _)| *key == source_key)
            .map(|(_, balance)| balance)
            .ok_or_else(|| AppError::Storage("来源仓余额锁缺失".into()))?;
        let expected_blocked = match reel.status {
            ReelStatus::Frozen => reel.remaining_length.value() - reel.reserved_length.value(),
            _ => Decimal::ZERO,
        };
        validate_reel_balance(&reel, source_balance, expected_blocked)?;
        let destination_balance = locked
            .iter()
            .find(|(key, _)| *key == destination_key)
            .map(|(_, balance)| balance)
            .ok_or_else(|| AppError::Storage("目的仓余额锁缺失".into()))?;
        if destination_balance.on_hand != Decimal::ZERO
            || destination_balance.reserved != Decimal::ZERO
            || destination_balance.blocked != Decimal::ZERO
        {
            return Err(AppError::Domain(DomainError::BalanceInvariant(format!(
                "盘号 {} 在目的仓存在非零余额，不能覆盖",
                reel.reel_code
            ))));
        }

        let old_version = reel.version;
        let transferred_m = reel.remaining_length.value();
        let transferred_cost = reel.remaining_cost_value;
        let reserved = reel.reserved_length.value();
        let blocked = source_balance.blocked;
        reel.transfer_to(cmd.to_warehouse_id)?;
        reel.version = old_version + 1;
        tx.update_reel(&reel, old_version).await?;

        for (key, balance) in &mut locked {
            if *key == source_key {
                balance.on_hand = Decimal::ZERO;
                balance.reserved = Decimal::ZERO;
                balance.blocked = Decimal::ZERO;
            } else if *key == destination_key {
                balance.on_hand = transferred_m;
                balance.reserved = reserved;
                balance.blocked = blocked;
            }
            balance.check()?;
            tx.save_balance(balance).await?;
        }

        let now = OffsetDateTime::now_utc();
        let source = SourceRef {
            doc_type: SourceDocumentType::StockTransfer,
            doc_id: cmd.transfer_id,
        };
        let correlation_id = new_id();
        let mut out_entry = new_ledger_entry(
            &source_key,
            source,
            1,
            MovementKind::TransferOut,
            -transferred_m,
            crate::domain::quantity::Money::ZERO - transferred_cost,
            "m",
            now,
        );
        out_entry.blocked_delta = -blocked;
        out_entry.correlation_id = correlation_id;
        tx.append_ledger(&out_entry).await?;
        let mut in_entry = new_ledger_entry(
            &destination_key,
            source,
            2,
            MovementKind::TransferIn,
            transferred_m,
            transferred_cost,
            "m",
            now,
        );
        in_entry.blocked_delta = blocked;
        in_entry.correlation_id = correlation_id;
        tx.append_ledger(&in_entry).await?;

        let mut event = new_reel_event(
            &reel,
            "transferred",
            source,
            Decimal::ZERO,
            Decimal::ZERO,
            cmd.actor_user_id,
            now,
        );
        event.from_warehouse_id = Some(cmd.from_warehouse_id);
        event.to_warehouse_id = Some(cmd.to_warehouse_id);
        event.reason = Some(cmd.reason.clone());
        tx.append_reel_event(&event).await?;

        let result = TransferReelResult {
            reel,
            from_warehouse_id: cmd.from_warehouse_id,
            to_warehouse_id: cmd.to_warehouse_id,
            transferred_m,
            transferred_cost_value: transferred_cost,
            reason: cmd.reason,
        };
        finish(
            tx,
            cmd.tenant_id,
            &cmd.idempotency_key,
            cmd.actor_user_id,
            "inventory.reel_transferred",
            &result,
            now,
        )
        .await?;
        Ok(result)
    }

    /// 冻结盘号；预留保持不变，只冻结未预留部分。
    pub async fn freeze_reel(
        &self,
        mut cmd: FreezeReelCommand,
    ) -> Result<ReelFreezeResult, AppError> {
        cmd.reason = require_reason(cmd.reason, "冻结原因")?;
        let request_hash = hash_request(&cmd)?;
        let mut tx = self.db.begin().await?;
        if let Some(previous) =
            check_idempotency(&mut tx, cmd.tenant_id, &cmd.idempotency_key, &request_hash).await?
        {
            return Ok(previous);
        }

        let mut reel = lock_reel(&mut tx, cmd.tenant_id, cmd.reel_id).await?;
        validate_expected_version(cmd.expected_version)?;
        if reel.version != cmd.expected_version {
            return Err(version_conflict(&reel, cmd.expected_version));
        }
        validate_reel_organization(&mut tx, &reel, cmd.organization_id).await?;
        let key = balance_key(&reel, cmd.organization_id);
        let mut balance = tx.lock_balance(&key).await?.ok_or_else(|| {
            AppError::Domain(DomainError::BalanceInvariant(format!(
                "盘号 {} 缺少余额记录",
                reel.reel_code
            )))
        })?;
        validate_reel_balance(&reel, &balance, Decimal::ZERO)?;

        let old_version = reel.version;
        let blocked = reel.remaining_length.value() - reel.reserved_length.value();
        reel.freeze()?;
        reel.version = old_version + 1;
        tx.update_reel(&reel, old_version).await?;
        balance.blocked = blocked;
        balance.check()?;
        tx.save_balance(&balance).await?;

        let now = OffsetDateTime::now_utc();
        let source = SourceRef {
            doc_type: SourceDocumentType::ReelStatusChange,
            doc_id: cmd.operation_id,
        };
        let entry = new_ledger_entry(
            &key,
            source,
            1,
            MovementKind::StockFreeze,
            Decimal::ZERO,
            Money::ZERO,
            "m",
            now,
        );
        let entry = LedgerEntry {
            blocked_delta: blocked,
            ..entry
        };
        tx.append_ledger(&entry).await?;
        let mut event = new_reel_event(
            &reel,
            "frozen",
            source,
            Decimal::ZERO,
            Decimal::ZERO,
            cmd.actor_user_id,
            now,
        );
        event.blocked_delta_m = blocked;
        event.reason = Some(cmd.reason.clone());
        tx.append_reel_event(&event).await?;

        let result = ReelFreezeResult {
            reel,
            frozen: true,
            blocked_length_m: blocked,
            reason: cmd.reason,
        };
        finish(
            tx,
            cmd.tenant_id,
            &cmd.idempotency_key,
            cmd.actor_user_id,
            "inventory.reel_frozen",
            &result,
            now,
        )
        .await?;
        Ok(result)
    }

    /// 解冻盘号，清除冻结桶；已有预留仍保留并恢复到 Reserved 状态。
    pub async fn unfreeze_reel(
        &self,
        mut cmd: UnfreezeReelCommand,
    ) -> Result<ReelFreezeResult, AppError> {
        cmd.reason = require_reason(cmd.reason, "解冻原因")?;
        let request_hash = hash_request(&cmd)?;
        let mut tx = self.db.begin().await?;
        if let Some(previous) =
            check_idempotency(&mut tx, cmd.tenant_id, &cmd.idempotency_key, &request_hash).await?
        {
            return Ok(previous);
        }

        let mut reel = lock_reel(&mut tx, cmd.tenant_id, cmd.reel_id).await?;
        validate_expected_version(cmd.expected_version)?;
        if reel.version != cmd.expected_version {
            return Err(version_conflict(&reel, cmd.expected_version));
        }
        validate_reel_organization(&mut tx, &reel, cmd.organization_id).await?;
        let key = balance_key(&reel, cmd.organization_id);
        let mut balance = tx.lock_balance(&key).await?.ok_or_else(|| {
            AppError::Domain(DomainError::BalanceInvariant(format!(
                "盘号 {} 缺少余额记录",
                reel.reel_code
            )))
        })?;
        let expected_blocked = reel.remaining_length.value() - reel.reserved_length.value();
        validate_reel_balance(&reel, &balance, expected_blocked)?;

        let old_version = reel.version;
        reel.unfreeze()?;
        reel.version = old_version + 1;
        tx.update_reel(&reel, old_version).await?;
        balance.blocked = Decimal::ZERO;
        balance.check()?;
        tx.save_balance(&balance).await?;

        let now = OffsetDateTime::now_utc();
        let source = SourceRef {
            doc_type: SourceDocumentType::ReelStatusChange,
            doc_id: cmd.operation_id,
        };
        let entry = new_ledger_entry(
            &key,
            source,
            1,
            MovementKind::StockUnfreeze,
            Decimal::ZERO,
            Money::ZERO,
            "m",
            now,
        );
        let entry = LedgerEntry {
            blocked_delta: -expected_blocked,
            ..entry
        };
        tx.append_ledger(&entry).await?;
        let mut event = new_reel_event(
            &reel,
            "unfrozen",
            source,
            Decimal::ZERO,
            Decimal::ZERO,
            cmd.actor_user_id,
            now,
        );
        event.blocked_delta_m = -expected_blocked;
        event.reason = Some(cmd.reason.clone());
        tx.append_reel_event(&event).await?;

        let result = ReelFreezeResult {
            reel,
            frozen: false,
            blocked_length_m: expected_blocked,
            reason: cmd.reason,
        };
        finish(
            tx,
            cmd.tenant_id,
            &cmd.idempotency_key,
            cmd.actor_user_id,
            "inventory.reel_unfrozen",
            &result,
            now,
        )
        .await?;
        Ok(result)
    }

    /// 预留一段长度。预留不产生库存数量变化：只改盘号预留长度、余额预留和状态。
    pub async fn reserve_reel(
        &self,
        cmd: ReserveReelCommand,
    ) -> Result<ReservationResult, AppError> {
        let length = Meters::positive(cmd.length_m, "length_m")?;

        let mut tx = self.db.begin().await?;

        let request_hash = hash_request(&cmd)?;
        if let Some(previous) =
            check_idempotency(&mut tx, cmd.tenant_id, &cmd.idempotency_key, &request_hash).await?
        {
            return Ok(previous);
        }

        let mut reel = lock_reel(&mut tx, cmd.tenant_id, cmd.reel_id).await?;
        validate_reel_organization(&mut tx, &reel, cmd.organization_id).await?;
        let old_version = reel.version;
        reel.reserve(length)?;

        let source = SourceRef {
            doc_type: SourceDocumentType::SalesOrder,
            doc_id: cmd.order_id,
        };
        save_reservation(
            &mut tx,
            &mut reel,
            old_version,
            cmd.organization_id,
            source,
            "reserved",
            cmd.length_m,
            cmd.actor_user_id,
        )
        .await?;

        let now = OffsetDateTime::now_utc();
        let reserved_after = reel.reserved_length.value();
        let result = ReservationResult {
            reel,
            reserved_length_m: reserved_after,
        };
        finish(
            tx,
            cmd.tenant_id,
            &cmd.idempotency_key,
            cmd.actor_user_id,
            "reel.reserved",
            &result,
            now,
        )
        .await?;
        Ok(result)
    }

    /// 取消一段预留。预留的长度重新变为可用。
    pub async fn release_reel_reservation(
        &self,
        cmd: ReleaseReservationCommand,
    ) -> Result<ReservationResult, AppError> {
        let length = Meters::positive(cmd.length_m, "length_m")?;

        let mut tx = self.db.begin().await?;

        let request_hash = hash_request(&cmd)?;
        if let Some(previous) =
            check_idempotency(&mut tx, cmd.tenant_id, &cmd.idempotency_key, &request_hash).await?
        {
            return Ok(previous);
        }

        let mut reel = lock_reel(&mut tx, cmd.tenant_id, cmd.reel_id).await?;
        validate_reel_organization(&mut tx, &reel, cmd.organization_id).await?;
        let old_version = reel.version;
        reel.release(length)?;

        let source = SourceRef {
            doc_type: SourceDocumentType::SalesOrder,
            doc_id: cmd.order_id,
        };
        save_reservation(
            &mut tx,
            &mut reel,
            old_version,
            cmd.organization_id,
            source,
            "reservation_released",
            -cmd.length_m,
            cmd.actor_user_id,
        )
        .await?;

        let now = OffsetDateTime::now_utc();
        let reserved_after = reel.reserved_length.value();
        let result = ReservationResult {
            reel,
            reserved_length_m: reserved_after,
        };
        finish(
            tx,
            cmd.tenant_id,
            &cmd.idempotency_key,
            cmd.actor_user_id,
            "reel.reservation_released",
            &result,
            now,
        )
        .await?;
        Ok(result)
    }

    /// 查询指定盘号上仍有效的历史无主预留。
    ///
    /// “无主”不是根据 allocation_rule 猜的，而是当前租户中不存在同时匹配
    /// 订单头、订单行及库存维度的真实销售订单归属。列表仅用于管理员处理，
    /// 释放时会在写事务内重新锁定并校验。
    pub async fn list_legacy_reservations(
        &self,
        tenant_id: TenantId,
        reel_id: ReelId,
    ) -> Result<Vec<StockReservation>, AppError> {
        if self.db.get_reel(tenant_id, reel_id).await?.is_none() {
            return Err(AppError::NotFound(format!("盘号 {reel_id}")));
        }
        let reservations = self.db.list_stock_reservations(tenant_id, None).await?;
        let orders = self.db.list_sales_orders(tenant_id).await?;
        Ok(reservations
            .into_iter()
            .filter(|reservation| {
                reservation.reel_id == Some(reel_id)
                    && reservation.status == ReservationStatus::Active
                    && reservation.remaining() > Decimal::ZERO
                    && !has_real_order_owner(reservation, &orders)
            })
            .collect())
    }

    /// 管理员显式释放历史无主预留；普通订单预留不能走这个入口。
    ///
    /// 锁顺序与销售预留释放保持一致：先锁可能存在的来源订单，再锁预留和盘号。
    /// 预留、盘号、余额预留、盘号事件、审计、outbox 与幂等结果在同一事务提交。
    pub async fn release_legacy_reservation(
        &self,
        cmd: ReleaseLegacyReservationCommand,
    ) -> Result<LegacyReservationReleaseResult, AppError> {
        if cmd.idempotency_key.trim().is_empty() {
            return Err(AppError::Validation("缺少幂等键 idempotency_key".into()));
        }
        let reason = cmd.reason.trim().to_string();
        if reason.is_empty() {
            return Err(AppError::Validation("释放原因不能为空".into()));
        }
        if cmd.quantity <= Decimal::ZERO {
            return Err(AppError::Validation("释放数量必须大于 0".into()));
        }

        let request = serde_json::json!({
            "action": "release_legacy_reservation",
            "tenant_id": cmd.tenant_id,
            "organization_id": cmd.organization_id,
            "reel_id": cmd.reel_id,
            "reservation_id": cmd.reservation_id,
            "quantity": cmd.quantity,
            "reason": reason,
            "actor_user_id": cmd.actor_user_id,
        });
        let request_hash = hash_request(&request)?;
        let storage_key = legacy_reservation_storage_key(&cmd.idempotency_key);
        let mut tx = self.db.begin().await?;
        match tx
            .claim_idempotency(cmd.tenant_id, &storage_key, &request_hash)
            .await?
        {
            IdempotencyClaim::Replay(json) => {
                return serde_json::from_str(&json)
                    .map_err(|e| AppError::Storage(format!("幂等结果无法解析：{e}")));
            }
            IdempotencyClaim::New => {}
        }

        // 先用无锁快照找到来源订单；随后按销售服务的锁顺序先锁订单，再锁预留。
        let source_order_id = tx
            .list_stock_reservations_in_transaction(cmd.tenant_id, None)
            .await?
            .into_iter()
            .find(|reservation| reservation.id == cmd.reservation_id)
            .map(|reservation| reservation.source_document_id)
            .ok_or_else(|| AppError::NotFound(format!("预留 {}", cmd.reservation_id)))?;
        let source_order = tx
            .find_sales_order_for_update(cmd.tenant_id, source_order_id)
            .await?;
        let mut reservation = tx
            .find_stock_reservation_for_update(cmd.tenant_id, cmd.reservation_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("预留 {}", cmd.reservation_id)))?;

        if let Some((order, lines)) = source_order.as_ref() {
            if order_owns_reservation(&reservation, order, lines) {
                return Err(AppError::Validation(format!(
                    "预留 {} 有真实销售订单归属，不能通过历史无主入口释放",
                    reservation.id
                )));
            }
        }
        if reservation.organization_id != cmd.organization_id
            || reservation.reel_id != Some(cmd.reel_id)
        {
            return Err(AppError::Validation(format!(
                "预留 {} 不属于指定盘号 {} 或当前账套/组织",
                reservation.id, cmd.reel_id
            )));
        }
        if reservation.status != ReservationStatus::Active
            || reservation.remaining() <= Decimal::ZERO
        {
            return Err(AppError::Validation(format!(
                "预留 {} 当前状态为 {}，没有可释放的剩余数量",
                reservation.id,
                reservation.status.as_code()
            )));
        }
        if cmd.quantity > reservation.remaining() {
            return Err(AppError::Validation(format!(
                "预留 {} 剩余可释放数量为 {}，本次释放 {}",
                reservation.id,
                reservation.remaining(),
                cmd.quantity
            )));
        }

        let mut reel = lock_reel(&mut tx, cmd.tenant_id, cmd.reel_id).await?;
        validate_reel_organization(&mut tx, &reel, cmd.organization_id).await?;
        if reel.sku_id != reservation.sku_id || reel.warehouse_id != reservation.warehouse_id {
            return Err(AppError::Validation(format!(
                "盘号 {} 的 SKU/仓库与历史预留不一致",
                reel.reel_code
            )));
        }

        let now = OffsetDateTime::now_utc();
        let expected_reservation_version = reservation.version;
        let expected_reel_version = reel.version;
        reservation.release(cmd.quantity)?;
        reel.release(Meters::positive(cmd.quantity, "released_qty")?)?;
        reel.version = expected_reel_version + 1;
        tx.update_reel(&reel, expected_reel_version).await?;

        let key = balance_key(&reel, cmd.organization_id);
        let mut balance = tx.lock_balance(&key).await?.ok_or_else(|| {
            AppError::Domain(DomainError::BalanceInvariant(format!(
                "盘号 {} 缺少余额记录",
                reel.reel_code
            )))
        })?;
        balance.reserved = reel.reserved_length.value();
        balance.check()?;
        tx.save_balance(&balance).await?;
        tx.update_stock_reservation(&reservation, expected_reservation_version)
            .await?;

        let event = ReelEvent {
            id: new_id(),
            tenant_id: reel.tenant_id,
            reel_id: reel.id,
            event_type: "legacy_reservation_released".into(),
            source_document_type: "stock_reservation".into(),
            source_document_id: reservation.id,
            length_delta_m: Decimal::ZERO,
            loss_length_m: Decimal::ZERO,
            reservation_id: Some(reservation.id),
            reservation_delta_m: -cmd.quantity,
            blocked_delta_m: Decimal::ZERO,
            from_warehouse_id: None,
            to_warehouse_id: None,
            from_location_id: None,
            to_location_id: None,
            reason: Some(reason.clone()),
            actor_user_id: Some(cmd.actor_user_id),
            occurred_at: now,
        };
        tx.append_reel_event(&event).await?;

        let detail = serde_json::json!({
            "legacy": true,
            "actor_user_id": cmd.actor_user_id,
            "source_reservation_id": reservation.id,
            "source_document_id": reservation.source_document_id,
            "source_line_id": reservation.source_line_id,
            "reel_id": reel.id,
            "reel_code": reel.reel_code,
            "released_length_m": cmd.quantity.to_string(),
            "remaining_length_m": reservation.remaining().to_string(),
            "status": reservation.status.as_code(),
            "reason": reason,
        });
        tx.append_audit(&AuditEvent {
            id: new_id(),
            tenant_id: cmd.tenant_id,
            actor_user_id: Some(cmd.actor_user_id),
            action: "inventory.legacy_reservation_released".into(),
            target_type: "stock_reservation".into(),
            target_id: reservation.id,
            detail: detail.clone(),
            occurred_at: now,
        })
        .await?;
        tx.append_outbox(&OutboxEvent {
            id: new_id(),
            tenant_id: cmd.tenant_id,
            event_type: "inventory.legacy_reservation_released".into(),
            payload: detail,
            created_at: now,
        })
        .await?;

        let result = LegacyReservationReleaseResult {
            reservation,
            reel,
            released_length_m: cmd.quantity,
            reason,
        };
        save_posting_response(&mut tx, cmd.tenant_id, &storage_key, &result).await?;
        tx.commit().await?;
        Ok(result)
    }

    /// 非盘号商品按数量出库（规格 24.1 统一入口；余额维度不带盘号）。
    pub async fn issue_quantity(
        &self,
        cmd: IssueQuantityCommand,
    ) -> Result<QuantityIssueResult, AppError> {
        let mut tx = self.db.begin().await?;

        let request_hash = hash_request(&cmd)?;
        if let Some(previous) =
            check_idempotency(&mut tx, cmd.tenant_id, &cmd.idempotency_key, &request_hash).await?
        {
            return Ok(previous);
        }

        let result = self
            .issue_quantity_in_transaction(&mut tx, cmd.clone(), None, None, None, 1)
            .await?;
        save_posting_response(&mut tx, cmd.tenant_id, &cmd.idempotency_key, &result).await?;
        tx.commit().await?;
        Ok(result)
    }

    /// 在调用方事务内按数量出库；销售交付的数量上限必须在余额扣减前校验。
    pub(crate) async fn issue_quantity_in_transaction(
        &self,
        tx: &mut Box<dyn Transaction>,
        cmd: IssueQuantityCommand,
        expected_sku_id: Option<SkuId>,
        expected_warehouse_id: Option<WarehouseId>,
        max_quantity: Option<Decimal>,
        ledger_line_no: i32,
    ) -> Result<QuantityIssueResult, AppError> {
        if cmd.quantity <= Decimal::ZERO {
            return Err(AppError::Validation("出库数量必须大于 0".into()));
        }
        validate_delivery_quantity(cmd.quantity, max_quantity)?;
        if expected_warehouse_id.is_some_and(|expected| expected != cmd.warehouse_id) {
            return Err(AppError::Validation(format!(
                "出库仓库（{}）与订单仓库（{}）不一致",
                cmd.warehouse_id,
                expected_warehouse_id.unwrap()
            )));
        }
        if tx
            .get_warehouse(cmd.tenant_id, cmd.organization_id, cmd.warehouse_id)
            .await?
            .is_none()
        {
            return Err(AppError::Validation(format!(
                "仓库 {} 不存在或不属于当前账套/组织",
                cmd.warehouse_id
            )));
        }
        let sku = tx
            .get_sku(cmd.tenant_id, cmd.sku_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("商品 {}", cmd.sku_id)))?;
        if expected_sku_id.is_some_and(|expected| expected != sku.id) {
            return Err(AppError::Validation(format!(
                "商品 {}（{}）与订单行 SKU（{}）不一致",
                sku.code,
                sku.id,
                expected_sku_id.unwrap()
            )));
        }
        if sku.reel_tracked {
            return Err(AppError::Validation(format!(
                "商品 {} 是盘号管理商品，请用零切 / 整盘出库",
                sku.code
            )));
        }

        let key = BalanceKey {
            tenant_id: cmd.tenant_id,
            organization_id: cmd.organization_id,
            warehouse_id: cmd.warehouse_id,
            location_id: None,
            sku_id: cmd.sku_id,
            reel_id: None,
            lot_code: None,
            quality_status: crate::domain::reel::QualityStatus::Released
                .as_code()
                .to_string(),
        };
        let mut balance = match tx.lock_balance(&key).await? {
            Some(balance) => balance,
            None => InventoryBalance::empty(key.clone()),
        };
        balance.apply(-cmd.quantity)?;
        tx.save_balance(&balance).await?;

        let now = OffsetDateTime::now_utc();
        let source = SourceRef {
            doc_type: SourceDocumentType::SalesIssue,
            doc_id: cmd.order_id,
        };
        let entry = new_ledger_entry(
            &key,
            source,
            ledger_line_no,
            MovementKind::QuantityIssue,
            -cmd.quantity,
            Money::ZERO,
            &sku.base_unit_code,
            now,
        );
        tx.append_ledger(&entry).await?;

        let audit = AuditEvent {
            id: new_id(),
            tenant_id: cmd.tenant_id,
            actor_user_id: cmd.actor_user_id,
            action: "inventory.quantity_issued".into(),
            target_type: "product_sku".into(),
            target_id: cmd.sku_id,
            detail: serde_json::json!({ "qty": cmd.quantity.to_string() }),
            occurred_at: now,
        };
        tx.append_audit(&audit).await?;

        Ok(QuantityIssueResult {
            quantity: cmd.quantity,
        })
    }

    /// 盘点调整（规格 23.8、24.5）：实测长度和账面不符时，写一条差异调整过账。
    /// 差异 = 实测 - 账面。为正（盘盈）增加长度，为负（盘亏）扣减长度；
    /// 数量变化走余额 + StockAdjustment 流水 + 盘号事件，成本按比例同步。
    pub async fn adjust_reel(&self, cmd: AdjustReelCommand) -> Result<AdjustReelResult, AppError> {
        if cmd.reason.trim().is_empty() {
            return Err(AppError::Validation("盘点调整原因不能为空".into()));
        }
        let mut tx = self.db.begin().await?;

        let request_hash = hash_request(&cmd)?;
        if let Some(previous) =
            check_idempotency(&mut tx, cmd.tenant_id, &cmd.idempotency_key, &request_hash).await?
        {
            return Ok(previous);
        }

        let mut reel = lock_reel(&mut tx, cmd.tenant_id, cmd.reel_id).await?;
        validate_reel_organization(&mut tx, &reel, cmd.organization_id).await?;
        if reel.status == crate::domain::reel::ReelStatus::Scrapped {
            return Err(AppError::Validation("已报废盘号不能盘点调整".into()));
        }
        if reel.status == crate::domain::reel::ReelStatus::InTransit {
            return Err(AppError::Validation("在途盘号不能直接盘点调整".into()));
        }
        let old_version = reel.version;
        let counted = Meters::new(cmd.counted_length_m, "counted_length_m")?;
        let delta = counted.value() - reel.remaining_length.value();

        let key = balance_key(&reel, cmd.organization_id);
        let now = OffsetDateTime::now_utc();
        let source = SourceRef {
            doc_type: SourceDocumentType::StockAdjustment,
            doc_id: cmd.adjustment_id,
        };

        if !delta.is_zero() {
            let mut cost_out = Money::ZERO;
            // 长度调整：允许盘亏把长度减到 0，但不允许负；成本按比例同步。
            if delta < Decimal::ZERO && -delta > reel.remaining_length.value() {
                return Err(AppError::Validation(format!(
                    "盘亏长度 {} 超过账面长度 {}",
                    -delta, reel.remaining_length
                )));
            }
            let old_remaining = reel.remaining_length.value();
            reel.remaining_length = counted;
            // 成本同步：按减少比例结转（盘亏），盘盈不加成本（成本按实际入库计量）。
            if delta < Decimal::ZERO && !old_remaining.is_zero() {
                let ratio = (-delta) / old_remaining;
                cost_out = Money::rounded(reel.remaining_cost_value.value() * ratio);
                reel.remaining_cost_value = reel.remaining_cost_value - cost_out;
            }
            if reel.remaining_length.is_zero() {
                reel.remaining_cost_value = Money::ZERO;
                reel.status = ReelStatus::Empty;
            } else if reel.status == crate::domain::reel::ReelStatus::Empty {
                reel.status = if reel.quality_status == QualityStatus::Released {
                    ReelStatus::Available
                } else {
                    ReelStatus::Quarantined
                };
            }
            reel.version = old_version + 1;
            reel.check_invariants().map_err(AppError::from)?;
            tx.update_reel(&reel, old_version).await?;

            let mut balance = match tx.lock_balance(&key).await? {
                Some(balance) => balance,
                None => InventoryBalance::empty(key.clone()),
            };
            balance.apply(delta)?;
            tx.save_balance(&balance).await?;

            let entry = new_ledger_entry(
                &key,
                source,
                1,
                MovementKind::StockAdjustment,
                delta,
                Money::ZERO - cost_out,
                "m",
                now,
            );
            tx.append_ledger(&entry).await?;
            let event = new_reel_event(
                &reel,
                "adjusted",
                source,
                delta,
                Decimal::ZERO,
                cmd.actor_user_id,
                now,
            );
            tx.append_reel_event(&event).await?;
        }

        let audit = AuditEvent {
            id: new_id(),
            tenant_id: cmd.tenant_id,
            actor_user_id: cmd.actor_user_id,
            action: "inventory.adjusted".into(),
            target_type: "cable_reel".into(),
            target_id: reel.id,
            detail: serde_json::json!({ "counted": counted.to_string(), "delta": delta.to_string(), "reason": cmd.reason }),
            occurred_at: now,
        };
        tx.append_audit(&audit).await?;

        let result = AdjustReelResult {
            reel,
            delta,
            reason: cmd.reason.clone(),
        };
        tx.save_idempotency_response(
            cmd.tenant_id,
            &cmd.idempotency_key,
            &serde_json::to_string(&result).map_err(|e| AppError::Storage(e.to_string()))?,
        )
        .await?;
        tx.commit().await?;
        Ok(result)
    }

    /// 新建调拨单。建单只校验组织、仓库、SKU 和行的基本形态；盘号与库存在发出时加锁校验。
    pub async fn create_transfer_order(
        &self,
        cmd: CreateTransferOrderCommand,
    ) -> Result<TransferOrderResult, AppError> {
        if cmd.from_warehouse_id == cmd.to_warehouse_id {
            return Err(AppError::Validation("来源仓与目的仓不能相同".into()));
        }
        if cmd.lines.is_empty() {
            return Err(AppError::Validation("调拨单至少需要一行".into()));
        }
        let request = serde_json::json!({ "action": "create_transfer_order", "command": cmd });
        let request_hash = hash_request(&request)?;
        let mut tx = self.db.begin().await?;
        if let Some(previous) =
            check_idempotency(&mut tx, cmd.tenant_id, &cmd.idempotency_key, &request_hash).await?
        {
            return Ok(previous);
        }
        validate_warehouse(
            &mut tx,
            cmd.tenant_id,
            cmd.organization_id,
            cmd.from_warehouse_id,
        )
        .await?;
        validate_warehouse(
            &mut tx,
            cmd.tenant_id,
            cmd.organization_id,
            cmd.to_warehouse_id,
        )
        .await?;

        let mut line_numbers = BTreeSet::new();
        let mut reels = BTreeSet::new();
        let mut lines = Vec::with_capacity(cmd.lines.len());
        for input in &cmd.lines {
            if input.line_no <= 0 || !line_numbers.insert(input.line_no) {
                return Err(AppError::Validation("调拨行号必须为正且不能重复".into()));
            }
            let quantity = Meters::positive(input.quantity, "quantity")?;
            if input.unit_cost_value < Decimal::ZERO {
                return Err(AppError::Validation("单位成本不能为负".into()));
            }
            let sku = tx
                .get_sku(cmd.tenant_id, input.sku_id)
                .await?
                .ok_or_else(|| AppError::NotFound(format!("商品 {}", input.sku_id)))?;
            if sku.reel_tracked != input.reel_id.is_some() {
                return Err(AppError::Validation(format!(
                    "商品 {} 的盘号管理与调拨行类型不一致",
                    sku.code
                )));
            }
            if let Some(reel_id) = input.reel_id {
                if !reels.insert(reel_id) {
                    return Err(AppError::Validation("同一盘号不能出现在多条调拨行".into()));
                }
            }
            lines.push(TransferOrderLine {
                id: new_id(),
                tenant_id: cmd.tenant_id,
                transfer_order_id: DocumentId::nil(),
                line_no: input.line_no,
                sku_id: sku.id,
                sku_code_snapshot: sku.code,
                base_unit_code: sku.base_unit_code,
                reel_id: input.reel_id,
                lot_code: input.lot_code.clone(),
                quality_status: input.quality_status,
                planned_qty: quantity.value(),
                unit_cost_value: Money::new(input.unit_cost_value, "unit_cost_value")?,
                shipped_qty: Decimal::ZERO,
                received_qty: Decimal::ZERO,
                shipped_cost_value: Money::ZERO,
                received_cost_value: Money::ZERO,
                difference_qty: Decimal::ZERO,
                difference_cost_value: Money::ZERO,
                blocked_qty: Decimal::ZERO,
                version: 1,
            });
        }
        lines.sort_by_key(|line| line.line_no);
        let now = now_rfc3339();
        let order = TransferOrder {
            id: new_id(),
            tenant_id: cmd.tenant_id,
            organization_id: cmd.organization_id,
            document_no: tx
                .next_document_number(cmd.tenant_id, "transfer_order", "TO")
                .await?,
            from_warehouse_id: cmd.from_warehouse_id,
            to_warehouse_id: cmd.to_warehouse_id,
            status: TransferOrderStatus::Draft,
            note: cmd.note.clone(),
            version: 1,
            created_at: now.clone(),
            updated_at: now.clone(),
            shipped_at: None,
            received_at: None,
            closed_at: None,
            cancelled_at: None,
            difference_reason: None,
            difference_approved_by: None,
        };
        for line in &mut lines {
            line.transfer_order_id = order.id;
        }
        tx.insert_transfer_order(&order, &lines).await?;
        let result = transfer_order_result(order, lines);
        finish_transfer_result(
            tx,
            cmd.tenant_id,
            &cmd.idempotency_key,
            cmd.actor_user_id,
            "inventory.transfer_order_created",
            result.order.id,
            &result,
            &now,
        )
        .await?;
        Ok(result)
    }

    pub async fn get_transfer_order(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        transfer_order_id: DocumentId,
    ) -> Result<TransferOrderResult, AppError> {
        let (order, lines) = self
            .db
            .get_transfer_order(tenant_id, organization_id, transfer_order_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("调拨单 {transfer_order_id}")))?;
        Ok(transfer_order_result(order, lines))
    }

    pub async fn list_transfer_orders(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
    ) -> Result<Vec<TransferOrderResult>, AppError> {
        Ok(self
            .db
            .list_transfer_orders(tenant_id, organization_id)
            .await?
            .into_iter()
            .map(|(order, lines)| transfer_order_result(order, lines))
            .collect())
    }

    pub async fn submit_transfer_order(
        &self,
        cmd: TransferOrderCommand,
    ) -> Result<TransferOrderResult, AppError> {
        self.run_transfer_transition(cmd, "submit_transfer_order", TransferOrder::submit)
            .await
    }

    pub async fn approve_transfer_order(
        &self,
        cmd: TransferOrderCommand,
    ) -> Result<TransferOrderResult, AppError> {
        self.run_transfer_transition(cmd, "approve_transfer_order", TransferOrder::approve)
            .await
    }

    pub async fn mark_transfer_in_transit(
        &self,
        cmd: TransferOrderCommand,
    ) -> Result<TransferOrderResult, AppError> {
        self.run_transfer_transition(
            cmd,
            "mark_transfer_in_transit",
            TransferOrder::mark_in_transit,
        )
        .await
    }

    pub async fn cancel_transfer_order(
        &self,
        cmd: TransferOrderCommand,
    ) -> Result<TransferOrderResult, AppError> {
        self.run_transfer_transition(cmd, "cancel_transfer_order", TransferOrder::cancel)
            .await
    }

    async fn run_transfer_transition(
        &self,
        cmd: TransferOrderCommand,
        action: &str,
        transition: fn(&mut TransferOrder) -> Result<(), DomainError>,
    ) -> Result<TransferOrderResult, AppError> {
        validate_expected_version(cmd.expected_version)?;
        let request = serde_json::json!({ "action": action, "command": cmd });
        let request_hash = hash_request(&request)?;
        let mut tx = self.db.begin().await?;
        if let Some(previous) =
            check_idempotency(&mut tx, cmd.tenant_id, &cmd.idempotency_key, &request_hash).await?
        {
            return Ok(previous);
        }
        let (mut order, lines) = lock_transfer_order(
            &mut tx,
            cmd.tenant_id,
            cmd.organization_id,
            cmd.transfer_order_id,
        )
        .await?;
        validate_order_version(&order, cmd.expected_version)?;
        let now = now_rfc3339();
        transition(&mut order)?;
        order.updated_at = now.clone();
        if order.status == TransferOrderStatus::Cancelled {
            order.cancelled_at = Some(now.clone());
        }
        tx.update_transfer_order(&order, cmd.expected_version)
            .await?;
        let result = transfer_order_result(order, lines);
        finish_transfer_result(
            tx,
            cmd.tenant_id,
            &cmd.idempotency_key,
            cmd.actor_user_id,
            &format!("inventory.transfer_order_{}", result.order.status.as_code()),
            result.order.id,
            &result,
            &now,
        )
        .await?;
        Ok(result)
    }

    /// 发出调拨单：先锁单、再按盘号 ID 锁盘、最后按维度键锁余额。
    /// 来源仓出库与独立在途入账使用同一 correlation_id，成本/冻结桶严格守恒。
    pub async fn ship_transfer_order(
        &self,
        cmd: TransferOrderCommand,
    ) -> Result<TransferOrderResult, AppError> {
        validate_expected_version(cmd.expected_version)?;
        let request = serde_json::json!({ "action": "ship_transfer_order", "command": cmd });
        let request_hash = hash_request(&request)?;
        let mut tx = self.db.begin().await?;
        if let Some(previous) =
            check_idempotency(&mut tx, cmd.tenant_id, &cmd.idempotency_key, &request_hash).await?
        {
            return Ok(previous);
        }
        let (mut order, mut lines) = lock_transfer_order(
            &mut tx,
            cmd.tenant_id,
            cmd.organization_id,
            cmd.transfer_order_id,
        )
        .await?;
        validate_order_version(&order, cmd.expected_version)?;
        if order.status != TransferOrderStatus::Approved {
            return Err(AppError::Validation(format!(
                "调拨单 {} 当前状态 {} 不允许发出",
                order.document_no,
                order.status.as_code()
            )));
        }
        validate_warehouse(
            &mut tx,
            cmd.tenant_id,
            cmd.organization_id,
            order.from_warehouse_id,
        )
        .await?;
        validate_warehouse(
            &mut tx,
            cmd.tenant_id,
            cmd.organization_id,
            order.to_warehouse_id,
        )
        .await?;
        lines.sort_by_key(|line| line.line_no);

        let mut reel_ids: Vec<ReelId> = lines.iter().filter_map(|line| line.reel_id).collect();
        reel_ids.sort();
        reel_ids.dedup();
        let mut reels = BTreeMap::new();
        for reel_id in reel_ids {
            let reel = lock_reel(&mut tx, cmd.tenant_id, reel_id).await?;
            validate_reel_organization(&mut tx, &reel, cmd.organization_id).await?;
            reels.insert(reel_id, reel);
        }

        let mut source_keys = Vec::with_capacity(lines.len());
        let mut transit_keys = Vec::with_capacity(lines.len());
        for line in &mut lines {
            let sku = tx
                .get_sku(cmd.tenant_id, line.sku_id)
                .await?
                .ok_or_else(|| AppError::NotFound(format!("商品 {}", line.sku_id)))?;
            let key = if let Some(reel_id) = line.reel_id {
                let reel = reels
                    .get(&reel_id)
                    .ok_or_else(|| AppError::Storage("调拨盘号锁缺失".into()))?;
                if reel.sku_id != line.sku_id
                    || reel.warehouse_id != order.from_warehouse_id
                    || reel.quality_status != line.quality_status
                {
                    return Err(AppError::Validation(format!(
                        "盘号 {} 的 SKU/仓库/质量与调拨行不一致",
                        reel.reel_code
                    )));
                }
                line.lot_code = reel.lot_code.clone();
                line.quality_status = reel.quality_status;
                balance_key(reel, cmd.organization_id)
            } else {
                if sku.reel_tracked {
                    return Err(AppError::Validation(
                        "盘号管理商品必须使用整盘调拨行".into(),
                    ));
                }
                BalanceKey {
                    tenant_id: cmd.tenant_id,
                    organization_id: cmd.organization_id,
                    warehouse_id: order.from_warehouse_id,
                    location_id: None,
                    sku_id: line.sku_id,
                    reel_id: None,
                    lot_code: line.lot_code.clone(),
                    quality_status: line.quality_status.as_code().into(),
                }
            };
            source_keys.push(key.clone());
            transit_keys.push(BalanceKey::in_transit(
                key.tenant_id,
                key.organization_id,
                key.sku_id,
                key.reel_id,
                key.lot_code.clone(),
                key.quality_status.clone(),
            ));
        }
        let mut balance_keys = source_keys.clone();
        balance_keys.extend(transit_keys.iter().cloned());
        let mut balances = lock_transfer_balances(&mut tx, balance_keys).await?;
        let now = now_rfc3339();
        let effective_at = OffsetDateTime::now_utc();
        let source = SourceRef {
            doc_type: SourceDocumentType::TransferOrder,
            doc_id: order.id,
        };

        for (index, line) in lines.iter_mut().enumerate() {
            let source_key = &source_keys[index];
            let transit_key = &transit_keys[index];
            let (quantity, cost, blocked) = if let Some(reel_id) = line.reel_id {
                let reel = reels
                    .get(&reel_id)
                    .ok_or_else(|| AppError::Storage("调拨盘号锁缺失".into()))?;
                let expected_blocked = if reel.status == ReelStatus::Frozen {
                    reel.remaining_length.value() - reel.reserved_length.value()
                } else {
                    Decimal::ZERO
                };
                {
                    let source_balance = balances
                        .get(&source_key.dimension_key())
                        .ok_or_else(|| AppError::Storage("来源仓余额锁缺失".into()))?;
                    validate_reel_balance(reel, source_balance, expected_blocked)?;
                }
                if !reel.reserved_length.is_zero() {
                    return Err(AppError::Validation("整盘调拨不能带有订单预留".into()));
                }
                (
                    reel.remaining_length.value(),
                    reel.remaining_cost_value,
                    expected_blocked,
                )
            } else {
                let source_balance = balances
                    .get_mut(&source_key.dimension_key())
                    .ok_or_else(|| AppError::Storage("来源仓余额锁缺失".into()))?;
                if !source_balance.reserved.is_zero() || !source_balance.blocked.is_zero() {
                    return Err(AppError::Validation(
                        "非盘号调拨数量存在预留或冻结桶，不能发出".into(),
                    ));
                }
                source_balance.apply(-line.planned_qty)?;
                (
                    line.planned_qty,
                    Money::rounded(line.planned_qty * line.unit_cost_value.value()),
                    Decimal::ZERO,
                )
            };
            {
                let source_balance = balances
                    .get_mut(&source_key.dimension_key())
                    .ok_or_else(|| AppError::Storage("来源仓余额锁缺失".into()))?;
                if line.reel_id.is_some() {
                    source_balance.on_hand = Decimal::ZERO;
                    source_balance.reserved = Decimal::ZERO;
                    source_balance.blocked = Decimal::ZERO;
                }
                source_balance.check()?;
            }
            {
                let transit_balance = balances
                    .get_mut(&transit_key.dimension_key())
                    .ok_or_else(|| AppError::Storage("在途余额锁缺失".into()))?;
                transit_balance.on_hand += quantity;
                transit_balance.blocked += blocked;
                transit_balance.check()?;
            }

            let correlation_id = new_id();
            let mut out_entry = new_ledger_entry(
                source_key,
                source,
                line.line_no,
                MovementKind::TransferOut,
                -quantity,
                Money::ZERO - cost,
                &line.base_unit_code,
                effective_at,
            );
            out_entry.blocked_delta = -blocked;
            out_entry.correlation_id = correlation_id;
            tx.append_ledger(&out_entry).await?;
            let mut in_entry = new_ledger_entry(
                transit_key,
                source,
                line.line_no,
                MovementKind::TransferIn,
                quantity,
                cost,
                &line.base_unit_code,
                effective_at,
            );
            in_entry.blocked_delta = blocked;
            in_entry.correlation_id = correlation_id;
            tx.append_ledger(&in_entry).await?;

            if let Some(reel_id) = line.reel_id {
                let reel = reels
                    .get_mut(&reel_id)
                    .ok_or_else(|| AppError::Storage("调拨盘号锁缺失".into()))?;
                let old_version = reel.version;
                let actual_blocked = reel.begin_transfer()?;
                if actual_blocked != blocked {
                    return Err(AppError::Domain(DomainError::BalanceInvariant(
                        "盘号冻结桶在发出过程中发生变化".into(),
                    )));
                }
                line.lot_code = reel.lot_code.clone();
                line.quality_status = reel.quality_status;
                reel.version = old_version + 1;
                tx.update_reel(reel, old_version).await?;
                let mut event = new_reel_event(
                    reel,
                    "transfer_shipped",
                    source,
                    Decimal::ZERO,
                    Decimal::ZERO,
                    cmd.actor_user_id,
                    effective_at,
                );
                event.from_warehouse_id = Some(order.from_warehouse_id);
                event.to_warehouse_id = Some(order.to_warehouse_id);
                tx.append_reel_event(&event).await?;
            }
            let old_line_version = line.version;
            line.record_shipment(quantity, cost, blocked)?;
            tx.update_transfer_order_line(line, old_line_version)
                .await?;
        }
        for balance in balances.into_values() {
            tx.save_balance(&balance).await?;
        }
        let old_version = order.version;
        order.ship()?;
        order.shipped_at = Some(now.clone());
        order.updated_at = now.clone();
        tx.update_transfer_order(&order, old_version).await?;
        let result = transfer_order_result(order, lines);
        finish_transfer_result(
            tx,
            cmd.tenant_id,
            &cmd.idempotency_key,
            cmd.actor_user_id,
            "inventory.transfer_order_shipped",
            result.order.id,
            &result,
            &now,
        )
        .await?;
        Ok(result)
    }

    /// 按行收货。整盘行必须一次收完；非盘号行允许部分数量，累计实收不能超过发量。
    pub async fn receive_transfer_line(
        &self,
        mut cmd: ReceiveTransferLineCommand,
    ) -> Result<TransferOrderResult, AppError> {
        validate_expected_version(cmd.expected_version)?;
        let received_qty = Meters::positive(cmd.received_qty, "received_qty")?.value();
        cmd.received_qty = received_qty;
        let request = serde_json::json!({ "action": "receive_transfer_line", "command": cmd });
        let request_hash = hash_request(&request)?;
        let mut tx = self.db.begin().await?;
        if let Some(previous) =
            check_idempotency(&mut tx, cmd.tenant_id, &cmd.idempotency_key, &request_hash).await?
        {
            return Ok(previous);
        }
        let (mut order, mut lines) = lock_transfer_order(
            &mut tx,
            cmd.tenant_id,
            cmd.organization_id,
            cmd.transfer_order_id,
        )
        .await?;
        validate_order_version(&order, cmd.expected_version)?;
        if !order.status.can_receive() {
            return Err(AppError::Validation(format!(
                "调拨单 {} 当前状态 {} 不允许收货",
                order.document_no,
                order.status.as_code()
            )));
        }
        validate_warehouse(
            &mut tx,
            cmd.tenant_id,
            cmd.organization_id,
            order.to_warehouse_id,
        )
        .await?;
        let line_index = lines
            .iter()
            .position(|line| line.id == cmd.line_id)
            .ok_or_else(|| AppError::NotFound(format!("调拨行 {}", cmd.line_id)))?;
        if cmd.received_qty > lines[line_index].remaining_in_transit() {
            return Err(AppError::Validation(format!(
                "调拨行 {} 累计实收不能超过发量；剩余在途 {}",
                lines[line_index].line_no,
                lines[line_index].remaining_in_transit()
            )));
        }
        if lines[line_index].reel_id.is_some()
            && cmd.received_qty != lines[line_index].remaining_in_transit()
        {
            return Err(AppError::Validation("整盘调拨行不支持拆分收货".into()));
        }

        let mut reel = None;
        if let Some(reel_id) = lines[line_index].reel_id {
            let value = lock_reel(&mut tx, cmd.tenant_id, reel_id).await?;
            validate_reel_organization(&mut tx, &value, cmd.organization_id).await?;
            if value.status != ReelStatus::InTransit || value.sku_id != lines[line_index].sku_id {
                return Err(AppError::Validation(
                    "盘号当前不在途或与调拨行不一致".into(),
                ));
            }
            reel = Some(value);
        }
        let transit_key = BalanceKey::in_transit(
            cmd.tenant_id,
            cmd.organization_id,
            lines[line_index].sku_id,
            lines[line_index].reel_id,
            lines[line_index].lot_code.clone(),
            lines[line_index].quality_status.as_code().into(),
        );
        let destination_key = BalanceKey {
            warehouse_id: order.to_warehouse_id,
            location_id: None,
            ..transit_key.clone()
        };
        if destination_key.is_in_transit() {
            return Err(AppError::Storage("目的仓不能是在途标记".into()));
        }
        let mut balances =
            lock_transfer_balances(&mut tx, vec![transit_key.clone(), destination_key.clone()])
                .await?;
        {
            let transit_balance = balances
                .get(&transit_key.dimension_key())
                .ok_or_else(|| AppError::Storage("在途余额锁缺失".into()))?;
            if transit_balance.on_hand < cmd.received_qty || !transit_balance.reserved.is_zero() {
                return Err(AppError::Domain(DomainError::BalanceInvariant(
                    "在途余额不足或存在非法预留".into(),
                )));
            }
            if transit_balance.blocked < lines[line_index].blocked_qty {
                return Err(AppError::Domain(DomainError::BalanceInvariant(
                    "在途冻结桶小于调拨行冻结桶".into(),
                )));
            }
            let destination_balance = balances
                .get(&destination_key.dimension_key())
                .ok_or_else(|| AppError::Storage("目的仓余额锁缺失".into()))?;
            if reel.is_some()
                && (!destination_balance.on_hand.is_zero()
                    || !destination_balance.reserved.is_zero()
                    || !destination_balance.blocked.is_zero())
            {
                return Err(AppError::Domain(DomainError::BalanceInvariant(
                    "整盘调拨在目的仓存在非零余额".into(),
                )));
            }
        }

        let line = &lines[line_index];
        let cost = if cmd.received_qty == line.remaining_in_transit() {
            line.remaining_cost()
        } else {
            Money::rounded(line.shipped_cost_value.value() * cmd.received_qty / line.shipped_qty)
        };
        {
            let transit_balance = balances
                .get_mut(&transit_key.dimension_key())
                .ok_or_else(|| AppError::Storage("在途余额锁缺失".into()))?;
            transit_balance.on_hand -= cmd.received_qty;
            transit_balance.blocked -= lines[line_index].blocked_qty;
            transit_balance.check()?;
        }
        {
            let destination_balance = balances
                .get_mut(&destination_key.dimension_key())
                .ok_or_else(|| AppError::Storage("目的仓余额锁缺失".into()))?;
            destination_balance.on_hand += cmd.received_qty;
            destination_balance.blocked += lines[line_index].blocked_qty;
            destination_balance.check()?;
        }

        let now = now_rfc3339();
        let effective_at = OffsetDateTime::now_utc();
        let source = SourceRef {
            doc_type: SourceDocumentType::TransferOrder,
            doc_id: order.id,
        };
        let correlation_id = new_id();
        let mut out_entry = new_ledger_entry(
            &transit_key,
            source,
            lines[line_index].line_no,
            MovementKind::TransferOut,
            -cmd.received_qty,
            Money::ZERO - cost,
            &lines[line_index].base_unit_code,
            effective_at,
        );
        out_entry.blocked_delta = -lines[line_index].blocked_qty;
        out_entry.correlation_id = correlation_id;
        tx.append_ledger(&out_entry).await?;
        let mut in_entry = new_ledger_entry(
            &destination_key,
            source,
            lines[line_index].line_no,
            MovementKind::TransferIn,
            cmd.received_qty,
            cost,
            &lines[line_index].base_unit_code,
            effective_at,
        );
        in_entry.blocked_delta = lines[line_index].blocked_qty;
        in_entry.correlation_id = correlation_id;
        tx.append_ledger(&in_entry).await?;

        if let Some(mut value) = reel {
            let old_version = value.version;
            value.receive_from_transfer(order.to_warehouse_id, lines[line_index].blocked_qty)?;
            value.version = old_version + 1;
            tx.update_reel(&value, old_version).await?;
            let mut event = new_reel_event(
                &value,
                "transfer_received",
                source,
                Decimal::ZERO,
                Decimal::ZERO,
                cmd.actor_user_id,
                effective_at,
            );
            event.from_warehouse_id = Some(order.from_warehouse_id);
            event.to_warehouse_id = Some(order.to_warehouse_id);
            tx.append_reel_event(&event).await?;
        }
        for balance in balances.into_values() {
            tx.save_balance(&balance).await?;
        }
        let old_line_version = lines[line_index].version;
        lines[line_index].record_receipt(cmd.received_qty, cost)?;
        tx.update_transfer_order_line(&lines[line_index], old_line_version)
            .await?;
        let all_received = lines
            .iter()
            .all(|line| line.remaining_in_transit().is_zero());
        let old_order_version = order.version;
        order.advance_on_receive(all_received)?;
        order.updated_at = now.clone();
        if all_received {
            order.received_at = Some(now.clone());
        }
        tx.update_transfer_order(&order, old_order_version).await?;
        let result = transfer_order_result(order, lines);
        finish_transfer_result(
            tx,
            cmd.tenant_id,
            &cmd.idempotency_key,
            cmd.actor_user_id,
            "inventory.transfer_line_received",
            result.order.id,
            &result,
            &now,
        )
        .await?;
        Ok(result)
    }

    /// 正常关闭或差异关闭。未收部分不会自动消失：必须由 `approved_by` 明确批准，
    /// 并从在途桶写 `TransferLoss` 反向流水，按整盘报损/数量报损冲销成本和冻结桶。
    pub async fn close_transfer_order_with_difference(
        &self,
        cmd: CloseTransferDifferenceCommand,
    ) -> Result<TransferOrderResult, AppError> {
        validate_expected_version(cmd.expected_version)?;
        let reason = require_reason(cmd.reason.clone(), "差异关闭原因")?;
        let request = serde_json::json!({
            "action": "close_transfer_order_with_difference",
            "command": cmd,
            "normalized_reason": reason,
        });
        let request_hash = hash_request(&request)?;
        let mut tx = self.db.begin().await?;
        if let Some(previous) =
            check_idempotency(&mut tx, cmd.tenant_id, &cmd.idempotency_key, &request_hash).await?
        {
            return Ok(previous);
        }
        let (mut order, mut lines) = lock_transfer_order(
            &mut tx,
            cmd.tenant_id,
            cmd.organization_id,
            cmd.transfer_order_id,
        )
        .await?;
        validate_order_version(&order, cmd.expected_version)?;
        if !matches!(
            order.status,
            TransferOrderStatus::Shipped
                | TransferOrderStatus::InTransit
                | TransferOrderStatus::PartiallyReceived
                | TransferOrderStatus::Received
        ) {
            return Err(AppError::Validation(format!(
                "调拨单 {} 当前状态 {} 不允许关闭",
                order.document_no,
                order.status.as_code()
            )));
        }
        lines.sort_by_key(|line| line.line_no);
        let remaining_indices: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter_map(|(index, line)| {
                (line.remaining_in_transit() > Decimal::ZERO).then_some(index)
            })
            .collect();
        let mut reel_ids: Vec<ReelId> = remaining_indices
            .iter()
            .filter_map(|index| lines[*index].reel_id)
            .collect();
        reel_ids.sort();
        reel_ids.dedup();
        let mut reels = BTreeMap::new();
        for reel_id in reel_ids {
            let reel = lock_reel(&mut tx, cmd.tenant_id, reel_id).await?;
            validate_reel_organization(&mut tx, &reel, cmd.organization_id).await?;
            if reel.status != ReelStatus::InTransit {
                return Err(AppError::Validation("差异关闭只能冲销仍在途的盘号".into()));
            }
            reels.insert(reel_id, reel);
        }
        let transit_keys: Vec<BalanceKey> = remaining_indices
            .iter()
            .map(|index| {
                let line = &lines[*index];
                BalanceKey::in_transit(
                    cmd.tenant_id,
                    cmd.organization_id,
                    line.sku_id,
                    line.reel_id,
                    line.lot_code.clone(),
                    line.quality_status.as_code().into(),
                )
            })
            .collect();
        let mut balances = lock_transfer_balances(&mut tx, transit_keys.clone()).await?;
        let now = now_rfc3339();
        let effective_at = OffsetDateTime::now_utc();
        let source = SourceRef {
            doc_type: SourceDocumentType::TransferOrder,
            doc_id: order.id,
        };
        for (position, index) in remaining_indices.iter().copied().enumerate() {
            let key = &transit_keys[position];
            let balance = balances
                .get_mut(&key.dimension_key())
                .ok_or_else(|| AppError::Storage("在途余额锁缺失".into()))?;
            let quantity = lines[index].remaining_in_transit();
            let cost = lines[index].remaining_cost();
            if balance.on_hand < quantity || balance.blocked < lines[index].blocked_qty {
                return Err(AppError::Domain(DomainError::BalanceInvariant(
                    "在途余额不足以冲销调拨差异".into(),
                )));
            }
            balance.on_hand -= quantity;
            balance.blocked -= lines[index].blocked_qty;
            balance.check()?;
            let entry = new_ledger_entry(
                key,
                source,
                lines[index].line_no,
                MovementKind::TransferLoss,
                -quantity,
                Money::ZERO - cost,
                &lines[index].base_unit_code,
                effective_at,
            );
            let entry = LedgerEntry {
                blocked_delta: -lines[index].blocked_qty,
                ..entry
            };
            tx.append_ledger(&entry).await?;
            if let Some(reel_id) = lines[index].reel_id {
                let reel = reels
                    .get_mut(&reel_id)
                    .ok_or_else(|| AppError::Storage("差异盘号锁缺失".into()))?;
                let old_version = reel.version;
                let lost = reel.remaining_length.value();
                reel.lose_in_transfer()?;
                reel.version = old_version + 1;
                tx.update_reel(reel, old_version).await?;
                let mut event = new_reel_event(
                    reel,
                    "transfer_loss",
                    source,
                    -lost,
                    Decimal::ZERO,
                    cmd.actor_user_id,
                    effective_at,
                );
                event.from_warehouse_id = Some(order.from_warehouse_id);
                event.to_warehouse_id = Some(order.to_warehouse_id);
                event.reason = Some(reason.clone());
                tx.append_reel_event(&event).await?;
            }
            let old_line_version = lines[index].version;
            lines[index].record_difference(quantity, cost)?;
            tx.update_transfer_order_line(&lines[index], old_line_version)
                .await?;
        }
        for balance in balances.into_values() {
            tx.save_balance(&balance).await?;
        }
        let old_order_version = order.version;
        order.close()?;
        order.difference_reason = Some(reason);
        order.difference_approved_by = Some(cmd.approved_by);
        order.closed_at = Some(now.clone());
        order.updated_at = now.clone();
        tx.update_transfer_order(&order, old_order_version).await?;
        let result = transfer_order_result(order, lines);
        finish_transfer_result(
            tx,
            cmd.tenant_id,
            &cmd.idempotency_key,
            cmd.actor_user_id,
            "inventory.transfer_order_closed_with_difference",
            result.order.id,
            &result,
            &now,
        )
        .await?;
        Ok(result)
    }

    /// 盘号列表。
    pub async fn list_reels(&self, tenant_id: TenantId) -> Result<Vec<CableReel>, AppError> {
        self.db.list_reels(tenant_id).await
    }

    /// 盘号追溯：这盘发生过的所有事件。
    pub async fn reel_history(
        &self,
        tenant_id: TenantId,
        reel_id: ReelId,
    ) -> Result<Vec<ReelEvent>, AppError> {
        self.db.list_reel_events(tenant_id, reel_id).await
    }

    /// 盘号对账（只读，不修改任何数据）。
    pub async fn reconcile_reel(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        reel_id: ReelId,
    ) -> Result<ReelReconciliation, AppError> {
        let reel = match self.db.get_reel(tenant_id, reel_id).await? {
            Some(reel) => reel,
            None => return Err(AppError::NotFound(format!("盘号 {reel_id}"))),
        };

        // 用盘号事件重算长度、预留和冻结；移库事件的长度/冻结总量不变。
        let mut from_events = Decimal::ZERO;
        let mut events_reserved = Decimal::ZERO;
        let mut events_blocked = Decimal::ZERO;
        for event in self.db.list_reel_events(tenant_id, reel_id).await? {
            from_events += event.length_delta_m - event.loss_length_m;
            events_reserved += event.reservation_delta_m;
            events_blocked += event.blocked_delta_m;
        }

        // 用不可变流水重算在库长度、剩余成本和冻结桶。
        let mut from_ledger = Decimal::ZERO;
        let mut ledger_cost = Decimal::ZERO;
        let mut ledger_blocked = Decimal::ZERO;
        for entry in self.db.list_ledger_for_reel(tenant_id, reel_id).await? {
            from_ledger += entry.quantity_delta;
            ledger_cost += entry.cost_delta.value();
            ledger_blocked += entry.blocked_delta;
        }

        let key = balance_key(&reel, organization_id);
        let balance = self.db.get_balance(&key).await?;
        let mut balance_on_hand = balance
            .as_ref()
            .map_or(Decimal::ZERO, |value| value.on_hand);
        let balance_reserved = balance
            .as_ref()
            .map_or(Decimal::ZERO, |value| value.reserved);
        let mut balance_blocked = balance
            .as_ref()
            .map_or(Decimal::ZERO, |value| value.blocked);
        let transit_key = BalanceKey::in_transit(
            reel.tenant_id,
            organization_id,
            reel.sku_id,
            Some(reel.id),
            reel.lot_code.clone(),
            reel.quality_status.as_code().into(),
        );
        let transit_balance = self.db.get_balance(&transit_key).await?;
        let transit_on_hand = transit_balance
            .as_ref()
            .map_or(Decimal::ZERO, |value| value.on_hand);
        let transit_blocked = transit_balance
            .as_ref()
            .map_or(Decimal::ZERO, |value| value.blocked);
        balance_on_hand += transit_on_hand;
        balance_blocked += transit_blocked;

        let recorded = reel.remaining_length.value();
        let recorded_cost = reel.remaining_cost_value.value();
        let recorded_reserved = reel.reserved_length.value();
        let recorded_blocked = if reel.status == ReelStatus::Frozen {
            recorded - recorded_reserved
        } else if reel.status == ReelStatus::InTransit {
            transit_blocked
        } else {
            Decimal::ZERO
        };
        let consistent = recorded == from_events
            && recorded == from_ledger
            && recorded == balance_on_hand
            && recorded_cost == ledger_cost
            && recorded_reserved == events_reserved
            && recorded_reserved == balance_reserved
            && recorded_blocked == events_blocked
            && recorded_blocked == ledger_blocked
            && recorded_blocked == balance_blocked;
        Ok(ReelReconciliation {
            reel_id,
            recorded_remaining_m: recorded,
            rebuilt_from_events_m: from_events.normalize(),
            rebuilt_from_ledger_m: from_ledger.normalize(),
            balance_on_hand,
            recorded_remaining_cost: recorded_cost,
            rebuilt_from_ledger_cost: ledger_cost.normalize(),
            recorded_reserved_m: recorded_reserved,
            rebuilt_from_events_reserved_m: events_reserved.normalize(),
            balance_reserved,
            recorded_blocked_m: recorded_blocked,
            rebuilt_from_events_blocked_m: events_blocked.normalize(),
            rebuilt_from_ledger_blocked_m: ledger_blocked.normalize(),
            balance_blocked,
            consistent,
        })
    }
}

// ---------- 以下是上面几个方法共用的小函数 ----------

fn now_rfc3339() -> String {
    OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .expect("RFC3339 时间格式化不会失败")
}

fn transfer_order_result(
    order: TransferOrder,
    lines: Vec<TransferOrderLine>,
) -> TransferOrderResult {
    let remaining_in_transit = lines
        .iter()
        .map(TransferOrderLine::remaining_in_transit)
        .sum::<Decimal>()
        .normalize();
    TransferOrderResult {
        order,
        lines,
        remaining_in_transit,
    }
}

async fn lock_transfer_order(
    tx: &mut Box<dyn Transaction>,
    tenant_id: TenantId,
    organization_id: OrganizationId,
    transfer_order_id: DocumentId,
) -> Result<(TransferOrder, Vec<TransferOrderLine>), AppError> {
    tx.find_transfer_order_for_update(tenant_id, organization_id, transfer_order_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("调拨单 {transfer_order_id}")))
}

fn validate_order_version(order: &TransferOrder, expected_version: i64) -> Result<(), AppError> {
    if order.version != expected_version {
        return Err(AppError::Conflict(format!(
            "调拨单 {} 当前版本为 {}，请求版本 {expected_version} 已过期",
            order.document_no, order.version
        )));
    }
    Ok(())
}

/// 所有余额锁按规范化维度键排序；同一键只锁一次，聚合多行时不会重复锁或覆盖。
async fn lock_transfer_balances(
    tx: &mut Box<dyn Transaction>,
    keys: Vec<BalanceKey>,
) -> Result<BTreeMap<String, InventoryBalance>, AppError> {
    let mut keys = keys;
    keys.sort_by_key(|key| key.dimension_key());
    keys.dedup_by(|left, right| left.dimension_key() == right.dimension_key());
    let mut balances = BTreeMap::new();
    for key in keys {
        let balance = tx
            .lock_balance(&key)
            .await?
            .unwrap_or_else(|| InventoryBalance::empty(key.clone()));
        balances.insert(key.dimension_key(), balance);
    }
    Ok(balances)
}

#[allow(clippy::too_many_arguments)]
async fn finish_transfer_result<T: Serialize>(
    mut tx: Box<dyn Transaction>,
    tenant_id: TenantId,
    idempotency_key: &str,
    actor: Option<UserId>,
    action: &str,
    transfer_order_id: DocumentId,
    result: &T,
    now: &str,
) -> Result<(), AppError> {
    let payload = serde_json::to_value(result).map_err(|e| AppError::Storage(e.to_string()))?;
    let occurred_at = OffsetDateTime::parse(now, &time::format_description::well_known::Rfc3339)
        .map_err(|e| AppError::Storage(format!("调拨时间戳不合法：{e}")))?;
    tx.append_audit(&AuditEvent {
        id: new_id(),
        tenant_id,
        actor_user_id: actor,
        action: action.into(),
        target_type: "transfer_order".into(),
        target_id: transfer_order_id,
        detail: payload.clone(),
        occurred_at,
    })
    .await?;
    tx.append_outbox(&OutboxEvent {
        id: new_id(),
        tenant_id,
        event_type: action.into(),
        payload,
        created_at: occurred_at,
    })
    .await?;
    save_posting_response(&mut tx, tenant_id, idempotency_key, result).await?;
    tx.commit().await
}

fn has_real_order_owner(
    reservation: &StockReservation,
    orders: &[(SalesOrder, Vec<SalesOrderLine>)],
) -> bool {
    orders
        .iter()
        .any(|(order, lines)| order_owns_reservation(reservation, order, lines))
}

fn order_owns_reservation(
    reservation: &StockReservation,
    order: &SalesOrder,
    lines: &[SalesOrderLine],
) -> bool {
    order.id == reservation.source_document_id
        && order.tenant_id == reservation.tenant_id
        && order.organization_id == reservation.organization_id
        && order.warehouse_id == reservation.warehouse_id
        && lines.iter().any(|line| {
            line.id == reservation.source_line_id
                && line.sales_order_id == order.id
                && line.tenant_id == reservation.tenant_id
                && line.sku_id == reservation.sku_id
        })
}

fn legacy_reservation_storage_key(key: &str) -> String {
    let digest = Sha256::digest(format!("release-legacy-reservation\0{key}").as_bytes());
    format!("inventory-release-legacy-{}", hex::encode(digest))
}

fn validate_delivery_reel(
    reel: &CableReel,
    expected_sku_id: Option<SkuId>,
    expected_warehouse_id: Option<WarehouseId>,
) -> Result<(), AppError> {
    if expected_sku_id.is_some_and(|expected| expected != reel.sku_id) {
        return Err(AppError::Validation(format!(
            "盘号 {} 的 SKU（{}）与订单行 SKU（{}）不一致",
            reel.reel_code,
            reel.sku_id,
            expected_sku_id.unwrap()
        )));
    }
    if expected_warehouse_id.is_some_and(|expected| expected != reel.warehouse_id) {
        return Err(AppError::Validation(format!(
            "盘号 {} 的仓库（{}）与订单仓库（{}）不一致",
            reel.reel_code,
            reel.warehouse_id,
            expected_warehouse_id.unwrap()
        )));
    }
    Ok(())
}

fn validate_delivery_quantity(
    delivered: Decimal,
    remaining: Option<Decimal>,
) -> Result<(), AppError> {
    if remaining.is_some_and(|remaining| delivered > remaining) {
        return Err(AppError::Validation(format!(
            "交付数量 {delivered} 超过订单行剩余可出库数量 {}",
            remaining.unwrap()
        )));
    }
    Ok(())
}

async fn save_posting_response<T: Serialize>(
    tx: &mut Box<dyn Transaction>,
    tenant_id: TenantId,
    idempotency_key: &str,
    result: &T,
) -> Result<(), AppError> {
    let response = serde_json::to_string(result).map_err(|e| AppError::Storage(e.to_string()))?;
    tx.save_idempotency_response(tenant_id, idempotency_key, &response)
        .await
}

/// 余额维度：每盘单独一行余额。
fn balance_key(reel: &CableReel, organization_id: OrganizationId) -> BalanceKey {
    BalanceKey {
        tenant_id: reel.tenant_id,
        organization_id,
        warehouse_id: reel.warehouse_id,
        location_id: reel.location_id,
        sku_id: reel.sku_id,
        reel_id: Some(reel.id),
        lot_code: reel.lot_code.clone(),
        quality_status: reel.quality_status.as_code().to_string(),
    }
}

fn require_reason(reason: String, label: &str) -> Result<String, AppError> {
    let reason = reason.trim().to_string();
    if reason.is_empty() {
        return Err(AppError::Validation(format!("{label}不能为空")));
    }
    Ok(reason)
}

fn validate_expected_version(version: i64) -> Result<(), AppError> {
    if version < 1 {
        return Err(AppError::Validation("expected_version 必须大于 0".into()));
    }
    Ok(())
}

fn version_conflict(reel: &CableReel, expected_version: i64) -> AppError {
    AppError::Conflict(format!(
        "盘号 {} 当前版本为 {}，请求版本 {expected_version} 已过期",
        reel.reel_code, reel.version
    ))
}

async fn validate_warehouse(
    tx: &mut Box<dyn Transaction>,
    tenant_id: TenantId,
    organization_id: OrganizationId,
    warehouse_id: WarehouseId,
) -> Result<(), AppError> {
    if tx
        .get_warehouse(tenant_id, organization_id, warehouse_id)
        .await?
        .is_none()
    {
        return Err(AppError::Validation(format!(
            "仓库 {warehouse_id} 不存在或不属于当前租户/组织"
        )));
    }
    Ok(())
}

async fn validate_reel_organization(
    tx: &mut Box<dyn Transaction>,
    reel: &CableReel,
    organization_id: OrganizationId,
) -> Result<(), AppError> {
    validate_warehouse(tx, reel.tenant_id, organization_id, reel.warehouse_id).await
}

fn validate_reel_balance(
    reel: &CableReel,
    balance: &InventoryBalance,
    expected_blocked: Decimal,
) -> Result<(), AppError> {
    if balance.on_hand != reel.remaining_length.value()
        || balance.reserved != reel.reserved_length.value()
        || balance.blocked != expected_blocked
    {
        return Err(AppError::Domain(DomainError::BalanceInvariant(format!(
            "盘号 {} 与余额不一致：剩余={} 预留={}，余额在库={} 预留={} 冻结={}",
            reel.reel_code,
            reel.remaining_length,
            reel.reserved_length,
            balance.on_hand,
            balance.reserved,
            balance.blocked
        ))));
    }
    balance.check()?;
    Ok(())
}

/// 请求内容的 SHA-256，用来判断“同一个幂等键是不是同一个请求”。
fn hash_request<T: Serialize>(cmd: &T) -> Result<String, AppError> {
    let bytes = match serde_json::to_vec(cmd) {
        Ok(bytes) => bytes,
        Err(e) => return Err(AppError::Validation(e.to_string())),
    };
    let digest = Sha256::digest(&bytes);
    Ok(hex::encode(digest))
}

/// 幂等检查。返回 `Some(结果)` 表示这是重复请求，调用方直接把上次结果返回即可。
async fn check_idempotency<T: serde::de::DeserializeOwned>(
    tx: &mut Box<dyn Transaction>,
    tenant_id: TenantId,
    key: &str,
    request_hash: &str,
) -> Result<Option<T>, AppError> {
    if key.trim().is_empty() {
        return Err(AppError::Validation(
            "缺少幂等键 idempotency_key".to_string(),
        ));
    }
    match tx.claim_idempotency(tenant_id, key, request_hash).await? {
        IdempotencyClaim::New => Ok(None),
        IdempotencyClaim::Replay(json) => match serde_json::from_str(&json) {
            Ok(result) => Ok(Some(result)),
            Err(e) => Err(AppError::Storage(format!("幂等结果无法解析：{e}"))),
        },
    }
}

/// 锁定并读取盘号；不存在时返回 NotFound。
async fn lock_reel(
    tx: &mut Box<dyn Transaction>,
    tenant_id: TenantId,
    reel_id: ReelId,
) -> Result<CableReel, AppError> {
    match tx.lock_reel(tenant_id, reel_id).await? {
        Some(reel) => Ok(reel),
        None => Err(AppError::NotFound(format!("盘号 {reel_id}"))),
    }
}

/// 把一次出库写进数据库：更新盘号 → 更新余额 → 写交付流水和损耗流水 → 写盘号事件。
#[allow(clippy::too_many_arguments)]
async fn save_consumption(
    tx: &mut Box<dyn Transaction>,
    reel: &mut CableReel,
    old_version: i64,
    organization_id: OrganizationId,
    source: SourceRef,
    consumption: &Consumption,
    kind: MovementKind,
    actor: Option<UserId>,
    ledger_line_no: i32,
) -> Result<(), AppError> {
    let now = OffsetDateTime::now_utc();

    // 更新盘号（带版本号，别人同时改过就会失败）
    reel.version = old_version + 1;
    tx.update_reel(reel, old_version).await?;

    // 更新余额
    let key = balance_key(reel, organization_id);
    let mut balance = match tx.lock_balance(&key).await? {
        Some(balance) => balance,
        None => {
            let message = format!("盘号 {} 缺少余额记录", reel.reel_code);
            return Err(AppError::Domain(DomainError::BalanceInvariant(message)));
        }
    };
    balance.apply(-consumption.consumed.value())?;
    tx.save_balance(&balance).await?;

    // 成本按长度拆成“交付”和“损耗”两部分，两部分加起来等于本次转出成本。
    let loss_cost = if consumption.consumed.is_zero() {
        Money::ZERO
    } else {
        Money::rounded(
            consumption.cost_out.value() * consumption.loss.value() / consumption.consumed.value(),
        )
    };
    let delivered_cost = consumption.cost_out - loss_cost;

    // 交付流水（出库为负数）
    let delivered_entry = new_ledger_entry(
        &key,
        source,
        ledger_line_no,
        kind,
        -consumption.delivered.value(),
        Money::rounded(-delivered_cost.value()),
        "m",
        now,
    );
    tx.append_ledger(&delivered_entry).await?;

    // 损耗流水（有损耗才写）
    if !consumption.loss.is_zero() {
        let loss_entry = new_ledger_entry(
            &key,
            source,
            ledger_line_no,
            MovementKind::CutLoss,
            -consumption.loss.value(),
            Money::rounded(-loss_cost.value()),
            "m",
            now,
        );
        tx.append_ledger(&loss_entry).await?;
    }

    // 盘号事件
    let event_type = if kind == MovementKind::CutIssue {
        "cut"
    } else {
        "issued_whole"
    };
    let event = new_reel_event(
        reel,
        event_type,
        source,
        -consumption.delivered.value(),
        consumption.loss.value(),
        actor,
        now,
    );
    tx.append_reel_event(&event).await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn new_ledger_entry(
    key: &BalanceKey,
    source: SourceRef,
    line_no: i32,
    kind: MovementKind,
    quantity_delta: Decimal,
    cost_delta: Money,
    base_unit_code: &str,
    now: OffsetDateTime,
) -> LedgerEntry {
    LedgerEntry {
        id: new_id(),
        key: key.clone(),
        source,
        line_no,
        kind,
        quantity_delta: quantity_delta.normalize(),
        base_unit_code: base_unit_code.to_string(),
        cost_delta,
        blocked_delta: Decimal::ZERO,
        correlation_id: new_id(),
        effective_at: now,
    }
}

fn new_reel_event(
    reel: &CableReel,
    event_type: &str,
    source: SourceRef,
    length_delta: Decimal,
    loss: Decimal,
    actor: Option<UserId>,
    now: OffsetDateTime,
) -> ReelEvent {
    ReelEvent {
        id: new_id(),
        tenant_id: reel.tenant_id,
        reel_id: reel.id,
        event_type: event_type.to_string(),
        source_document_type: source.doc_type.as_code().to_string(),
        source_document_id: source.doc_id,
        length_delta_m: length_delta.normalize(),
        loss_length_m: loss.normalize(),
        reservation_id: None,
        reservation_delta_m: Decimal::ZERO,
        blocked_delta_m: Decimal::ZERO,
        from_warehouse_id: None,
        to_warehouse_id: None,
        from_location_id: None,
        to_location_id: None,
        reason: None,
        actor_user_id: actor,
        occurred_at: now,
    }
}

/// 把一次预留变化写进数据库：更新盘号 → 同步余额预留 → 写盘号事件。
/// 预留不产生库存流水（在库数量没有变化，可用长度是公式计算的）。
#[allow(clippy::too_many_arguments)]
async fn save_reservation(
    tx: &mut Box<dyn Transaction>,
    reel: &mut CableReel,
    old_version: i64,
    organization_id: OrganizationId,
    source: SourceRef,
    event_type: &str,
    reservation_delta: Decimal,
    actor: Option<UserId>,
) -> Result<(), AppError> {
    let now = OffsetDateTime::now_utc();

    reel.version = old_version + 1;
    tx.update_reel(reel, old_version).await?;

    // 余额维度和这盘一一对应（余额键里有盘号），预留直接取盘号上的值，避免两边各自累计。
    let key = balance_key(reel, organization_id);
    let mut balance = match tx.lock_balance(&key).await? {
        Some(balance) => balance,
        None => {
            let message = format!("盘号 {} 缺少余额记录", reel.reel_code);
            return Err(AppError::Domain(DomainError::BalanceInvariant(message)));
        }
    };
    balance.reserved = reel.reserved_length.value();
    balance.check()?;
    tx.save_balance(&balance).await?;

    let mut event = new_reel_event(
        reel,
        event_type,
        source,
        Decimal::ZERO,
        Decimal::ZERO,
        actor,
        now,
    );
    event.reservation_delta_m = reservation_delta.normalize();
    tx.append_reel_event(&event).await?;
    Ok(())
}

/// 写采购入库的审计日志、待发布事件、保存幂等结果，然后提交事务。
async fn finish<T: Serialize>(
    mut tx: Box<dyn Transaction>,
    tenant_id: TenantId,
    idempotency_key: &str,
    actor: Option<UserId>,
    action: &str,
    result: &T,
    now: OffsetDateTime,
) -> Result<(), AppError> {
    record_posting(&mut tx, tenant_id, actor, action, result, now).await?;
    save_posting_response(&mut tx, tenant_id, idempotency_key, result).await?;
    tx.commit().await
}

/// 在调用方事务内写库存过账的审计日志和待发布事件，不自行提交。
async fn record_posting<T: Serialize>(
    tx: &mut Box<dyn Transaction>,
    tenant_id: TenantId,
    actor: Option<UserId>,
    action: &str,
    result: &T,
    now: OffsetDateTime,
) -> Result<(), AppError> {
    let payload = serde_json::to_value(result).map_err(|e| AppError::Storage(e.to_string()))?;
    let target_id = payload
        .get("reel")
        .and_then(|reel| reel.get("id"))
        .and_then(|id| id.as_str())
        .and_then(|text| Uuid::parse_str(text).ok())
        .unwrap_or_else(Uuid::nil);

    let audit = AuditEvent {
        id: new_id(),
        tenant_id,
        actor_user_id: actor,
        action: action.to_string(),
        target_type: "cable_reel".to_string(),
        target_id,
        detail: payload.clone(),
        occurred_at: now,
    };
    tx.append_audit(&audit).await?;

    let outbox = OutboxEvent {
        id: new_id(),
        tenant_id,
        event_type: action.to_string(),
        payload,
        created_at: now,
    };
    tx.append_outbox(&outbox).await
}
