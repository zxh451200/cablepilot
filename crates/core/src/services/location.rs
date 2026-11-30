//! `InventoryService` 的货架、库位与同仓盘号移库用例；库存投影保持原子写入。

use crate::domain::ids::{new_id, OrganizationId, ReelId, TenantId, UserId, WarehouseId};
use crate::domain::inventory::{
    BalanceKey, InventoryBalance, LedgerEntry, MovementKind, SourceDocumentType, SourceRef,
};
use crate::domain::location::{
    ReelLocationMove, ReelLocationMoveStatus, WarehouseLocation, WarehouseLocationId,
    WarehouseRack, WarehouseRackTree, WarehouseZone, WarehouseZoneId, WarehouseZoneTree,
    WarehouseZoneType,
};
use crate::domain::quantity::Money;
use crate::domain::reel::CableReel;
use crate::domain::DomainError;
use crate::repository::{AuditEvent, IdempotencyClaim, OutboxEvent, ReelEvent, Transaction};
use crate::AppError;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use time::OffsetDateTime;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateWarehouseZoneCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub warehouse_id: WarehouseId,
    pub code: String,
    pub name: String,
    pub zone_type: WarehouseZoneType,
    pub idempotency_key: String,
    pub actor_user_id: Option<UserId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateWarehouseZoneCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub warehouse_id: WarehouseId,
    pub zone_id: WarehouseZoneId,
    pub name: String,
    pub zone_type: WarehouseZoneType,
    pub expected_version: i64,
    pub idempotency_key: String,
    pub actor_user_id: Option<UserId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetWarehouseZoneStatusCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub warehouse_id: WarehouseId,
    pub zone_id: WarehouseZoneId,
    pub is_active: bool,
    pub expected_version: i64,
    pub idempotency_key: String,
    pub actor_user_id: Option<UserId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateWarehouseRackCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub warehouse_id: WarehouseId,
    pub zone_id: WarehouseZoneId,
    pub code: String,
    pub name: String,
    pub idempotency_key: String,
    pub actor_user_id: Option<UserId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateWarehouseLocationCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub warehouse_id: WarehouseId,
    pub rack_id: Uuid,
    pub parent_id: Option<WarehouseLocationId>,
    pub code: String,
    pub name: String,
    pub location_type: String,
    pub picking_sequence: i32,
    pub is_active: bool,
    pub idempotency_key: String,
    pub actor_user_id: Option<UserId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateReelLocationMoveCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub warehouse_id: WarehouseId,
    pub document_no: String,
    pub reel_id: ReelId,
    pub from_location_id: WarehouseLocationId,
    pub to_location_id: WarehouseLocationId,
    pub reason: String,
    pub created_by: UserId,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PostReelLocationMoveCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub warehouse_id: WarehouseId,
    pub move_id: Uuid,
    pub expected_document_version: i64,
    pub expected_reel_version: i64,
    pub posted_by: UserId,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReelLocationMoveResult {
    pub movement: ReelLocationMove,
    pub reel: CableReel,
    pub transfer_out: LedgerEntry,
    pub transfer_in: LedgerEntry,
}

impl crate::services::inventory::InventoryService {
    pub async fn create_warehouse_zone(
        &self,
        command: CreateWarehouseZoneCommand,
    ) -> Result<WarehouseZone, AppError> {
        let existing = self
            .db
            .list_warehouse_zones(
                command.tenant_id,
                command.organization_id,
                command.warehouse_id,
            )
            .await?;
        let hash = hash_request(&command)?;
        let mut tx = self.db.begin().await?;
        if let Some(json) = claim(&mut tx, &command, &hash).await? {
            return serde_json::from_str(&json)
                .map_err(|error| AppError::Storage(format!("幂等结果无法解析：{error}")));
        }
        validate_warehouse(
            &mut tx,
            command.tenant_id,
            command.organization_id,
            command.warehouse_id,
        )
        .await?;
        let zone = WarehouseZone::new(
            command.tenant_id,
            command.organization_id,
            command.warehouse_id,
            &command.code,
            &command.name,
            command.zone_type,
            OffsetDateTime::now_utc(),
        )?;
        zone.ensure_code_unique(&existing)?;
        tx.insert_warehouse_zone(&zone).await?;
        write_change(
            &mut tx,
            command.tenant_id,
            command.actor_user_id,
            "warehouse.zone_created",
            "warehouse_zone",
            zone.id,
            &zone,
        )
        .await?;
        save_response(&mut tx, &command, &zone).await?;
        tx.commit().await?;
        Ok(zone)
    }

    pub async fn update_warehouse_zone(
        &self,
        command: UpdateWarehouseZoneCommand,
    ) -> Result<WarehouseZone, AppError> {
        self.change_warehouse_zone(&command).await
    }

    pub async fn set_warehouse_zone_status(
        &self,
        command: SetWarehouseZoneStatusCommand,
    ) -> Result<WarehouseZone, AppError> {
        self.change_warehouse_zone(&command).await
    }

    async fn change_warehouse_zone<C: ZoneChangeCommand>(
        &self,
        command: &C,
    ) -> Result<WarehouseZone, AppError> {
        let hash = hash_request(command)?;
        let mut tx = self.db.begin().await?;
        if let Some(json) = claim(&mut tx, command, &hash).await? {
            return serde_json::from_str(&json)
                .map_err(|error| AppError::Storage(format!("幂等结果无法解析：{error}")));
        }
        validate_expected_version(command.expected_version(), "expected_version")?;
        validate_warehouse(
            &mut tx,
            command.tenant_id(),
            command.organization_id(),
            command.warehouse_id(),
        )
        .await?;
        let mut zone = tx
            .find_warehouse_zone_for_update(
                command.tenant_id(),
                command.organization_id(),
                command.warehouse_id(),
                command.zone_id(),
            )
            .await?
            .ok_or_else(|| AppError::NotFound(format!("区域 {}", command.zone_id())))?;
        if command.deactivates()
            && zone.is_active
            && tx
                .warehouse_zone_has_reels(
                    command.tenant_id(),
                    command.organization_id(),
                    command.warehouse_id(),
                    command.zone_id(),
                )
                .await?
        {
            return Err(AppError::Conflict(
                "区域内仍有盘号，请先移库后再停用".into(),
            ));
        }
        command.apply(&mut zone, OffsetDateTime::now_utc())?;
        tx.update_warehouse_zone(&zone, command.expected_version())
            .await?;
        write_zone_change(&mut tx, command, command.event_type(), &zone).await?;
        save_response(&mut tx, command, &zone).await?;
        tx.commit().await?;
        Ok(zone)
    }

    pub async fn list_warehouse_zone_trees(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        warehouse_id: WarehouseId,
    ) -> Result<Vec<WarehouseZoneTree>, AppError> {
        let zones = self
            .db
            .list_warehouse_zones(tenant_id, organization_id, warehouse_id)
            .await?;
        let racks = self
            .db
            .list_warehouse_racks(tenant_id, organization_id, warehouse_id)
            .await?;
        let locations = self
            .db
            .list_warehouse_locations(tenant_id, organization_id, warehouse_id)
            .await?;
        Ok(zones
            .into_iter()
            .map(|zone| WarehouseZoneTree {
                racks: racks
                    .iter()
                    .filter(|rack| rack.zone_id == Some(zone.id))
                    .map(|rack| WarehouseRackTree {
                        locations: locations
                            .iter()
                            .filter(|location| location.rack_id == rack.id)
                            .cloned()
                            .collect(),
                        rack: rack.clone(),
                    })
                    .collect(),
                zone,
            })
            .collect())
    }

    pub async fn create_warehouse_rack(
        &self,
        command: CreateWarehouseRackCommand,
    ) -> Result<WarehouseRack, AppError> {
        let existing = self
            .db
            .list_warehouse_racks(
                command.tenant_id,
                command.organization_id,
                command.warehouse_id,
            )
            .await?;
        let hash = hash_request(&command)?;
        let mut tx = self.db.begin().await?;
        if let Some(json) = claim(&mut tx, &command, &hash).await? {
            return serde_json::from_str(&json)
                .map_err(|error| AppError::Storage(format!("幂等结果无法解析：{error}")));
        }
        validate_warehouse(
            &mut tx,
            command.tenant_id,
            command.organization_id,
            command.warehouse_id,
        )
        .await?;
        let zone = load_active_zone(
            &mut tx,
            command.tenant_id,
            command.organization_id,
            command.warehouse_id,
            command.zone_id,
        )
        .await?;
        let rack = WarehouseRack::new_in_zone(
            command.tenant_id,
            command.organization_id,
            command.warehouse_id,
            &zone,
            &command.code,
            &command.name,
        )?;
        rack.ensure_code_unique(&existing)?;
        tx.insert_warehouse_rack(&rack).await?;
        write_change(
            &mut tx,
            command.tenant_id,
            command.actor_user_id,
            "warehouse.rack_created",
            "warehouse_rack",
            rack.id,
            &rack,
        )
        .await?;
        save_response(&mut tx, &command, &rack).await?;
        tx.commit().await?;
        Ok(rack)
    }

    pub async fn create_warehouse_location(
        &self,
        command: CreateWarehouseLocationCommand,
    ) -> Result<WarehouseLocation, AppError> {
        let racks = self
            .db
            .list_warehouse_racks(
                command.tenant_id,
                command.organization_id,
                command.warehouse_id,
            )
            .await?;
        let existing = self
            .db
            .list_warehouse_locations(
                command.tenant_id,
                command.organization_id,
                command.warehouse_id,
            )
            .await?;
        let hash = hash_request(&command)?;
        let mut tx = self.db.begin().await?;
        if let Some(json) = claim(&mut tx, &command, &hash).await? {
            return serde_json::from_str(&json)
                .map_err(|error| AppError::Storage(format!("幂等结果无法解析：{error}")));
        }
        validate_warehouse(
            &mut tx,
            command.tenant_id,
            command.organization_id,
            command.warehouse_id,
        )
        .await?;
        let rack = racks
            .into_iter()
            .find(|rack| rack.id == command.rack_id)
            .ok_or_else(|| AppError::NotFound(format!("货架 {}", command.rack_id)))?;
        let zone_id = rack
            .zone_id
            .ok_or_else(|| AppError::Validation("旧货架尚未分配区域，请先迁移到启用区域".into()))?;
        let zone = load_active_zone(
            &mut tx,
            command.tenant_id,
            command.organization_id,
            command.warehouse_id,
            zone_id,
        )
        .await?;
        zone.validate_rack(&rack)?;
        let parent = match command.parent_id {
            Some(parent_id) => Some(
                existing
                    .iter()
                    .find(|location| location.id == parent_id)
                    .ok_or_else(|| AppError::NotFound(format!("父级库位 {parent_id}")))?,
            ),
            None => None,
        };
        let mut location = WarehouseLocation::new_with_parent_in_zone(
            command.tenant_id,
            command.organization_id,
            command.warehouse_id,
            &rack,
            &zone,
            parent,
            &command.code,
            &command.name,
            &command.location_type,
            command.picking_sequence,
        )?;
        location.is_active = command.is_active;
        location.validate_rack(&rack)?;
        location.validate_parent(&existing)?;
        location.ensure_code_unique(&existing)?;
        tx.insert_warehouse_location(&location).await?;
        write_change(
            &mut tx,
            command.tenant_id,
            command.actor_user_id,
            "warehouse.location_created",
            "warehouse_location",
            location.id,
            &location,
        )
        .await?;
        save_response(&mut tx, &command, &location).await?;
        tx.commit().await?;
        Ok(location)
    }

    pub async fn create_reel_location_move(
        &self,
        command: CreateReelLocationMoveCommand,
    ) -> Result<ReelLocationMove, AppError> {
        let hash = hash_request(&command)?;
        let mut tx = self.db.begin().await?;
        if let Some(json) = claim(&mut tx, &command, &hash).await? {
            return serde_json::from_str(&json)
                .map_err(|error| AppError::Storage(format!("幂等结果无法解析：{error}")));
        }
        let from = load_location(&mut tx, &command, command.from_location_id).await?;
        let to = load_location(&mut tx, &command, command.to_location_id).await?;
        let reel = tx
            .lock_reel(command.tenant_id, command.reel_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("盘号 {}", command.reel_id)))?;
        validate_reel_organization(&mut tx, &reel, command.organization_id).await?;
        let movement = ReelLocationMove::draft(
            command.tenant_id,
            command.organization_id,
            command.warehouse_id,
            &command.document_no,
            command.reel_id,
            &from,
            &to,
            &command.reason,
            command.created_by,
            OffsetDateTime::now_utc(),
        )?;
        movement.validate_move_context(&from, &to, &reel)?;
        tx.insert_reel_location_move(&movement).await?;
        write_audit(
            &mut tx,
            command.tenant_id,
            Some(command.created_by),
            "inventory.reel_location_move_created",
            "reel_location_move",
            movement.id,
            serde_json::to_value(&movement)
                .map_err(|error| AppError::Storage(error.to_string()))?,
        )
        .await?;
        save_response(&mut tx, &command, &movement).await?;
        tx.commit().await?;
        Ok(movement)
    }

    pub async fn post_reel_location_move(
        &self,
        command: PostReelLocationMoveCommand,
    ) -> Result<ReelLocationMoveResult, AppError> {
        let hash = hash_request(&command)?;
        let mut tx = self.db.begin().await?;
        if let Some(json) = claim(&mut tx, &command, &hash).await? {
            return serde_json::from_str(&json)
                .map_err(|error| AppError::Storage(format!("幂等结果无法解析：{error}")));
        }
        validate_expected_version(
            command.expected_document_version,
            "expected_document_version",
        )?;
        validate_expected_version(command.expected_reel_version, "expected_reel_version")?;

        let mut movement = tx
            .find_reel_location_move_for_update(
                command.tenant_id,
                command.organization_id,
                command.move_id,
            )
            .await?
            .ok_or_else(|| AppError::NotFound(format!("移库单 {}", command.move_id)))?;
        if movement.warehouse_id != command.warehouse_id {
            return Err(AppError::Validation("移库单不属于指定仓库".into()));
        }
        if movement.status == ReelLocationMoveStatus::Posted {
            return Err(AppError::Conflict("移库单已过账，不能重复过账".into()));
        }
        if movement.version != command.expected_document_version {
            return Err(AppError::Conflict(format!(
                "移库单当前版本为 {}，请求版本 {} 已过期",
                movement.version, command.expected_document_version
            )));
        }

        let mut reel = tx
            .lock_reel(command.tenant_id, movement.reel_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("盘号 {}", movement.reel_id)))?;
        validate_reel_organization(&mut tx, &reel, command.organization_id).await?;
        if reel.version != command.expected_reel_version {
            return Err(AppError::Conflict(format!(
                "盘号 {} 当前版本为 {}，请求版本 {} 已过期",
                reel.reel_code, reel.version, command.expected_reel_version
            )));
        }
        let from = load_location(&mut tx, &command, movement.from_location_id).await?;
        let to = load_location(&mut tx, &command, movement.to_location_id).await?;
        let now = OffsetDateTime::now_utc();
        let expected_reel_version = reel.version;
        let expected_move_version = movement.version;
        movement.post(
            &from,
            &to,
            &reel,
            expected_move_version,
            command.posted_by,
            now,
        )?;

        let source_key = reel_balance_key(&reel, movement.organization_id, Some(from.id));
        let destination_key = reel_balance_key(&reel, movement.organization_id, Some(to.id));
        let mut keys = BTreeMap::new();
        keys.insert(source_key.dimension_key(), source_key.clone());
        keys.insert(destination_key.dimension_key(), destination_key.clone());
        let mut locked = BTreeMap::new();
        for key in keys.values() {
            locked.insert(key.dimension_key(), tx.lock_balance(key).await?);
        }
        let source_balance = locked
            .get(&source_key.dimension_key())
            .and_then(Option::as_ref)
            .ok_or_else(|| missing_balance(&reel, &source_key))?;
        let destination_balance = locked
            .get(&destination_key.dimension_key())
            .and_then(Option::as_ref);
        let plan = relocation_plan(&movement, &reel, source_balance, destination_balance, now)?;
        tx.lock_cost_layers(
            movement.tenant_id,
            movement.organization_id,
            movement.reel_id,
        )
        .await?;

        reel.relocate_to(&to)?;
        tx.update_reel(&reel, expected_reel_version).await?;
        tx.save_balance(&plan.source).await?;
        tx.save_balance(&plan.destination).await?;
        tx.append_ledger(&plan.transfer_out).await?;
        tx.append_ledger(&plan.transfer_in).await?;
        tx.update_reel_location_move(&movement, expected_move_version)
            .await?;
        let event = ReelEvent {
            id: new_id(),
            tenant_id: reel.tenant_id,
            reel_id: reel.id,
            event_type: "relocated".into(),
            source_document_type: SourceDocumentType::ReelLocationMove.as_code().to_string(),
            source_document_id: movement.id,
            length_delta_m: Decimal::ZERO,
            loss_length_m: Decimal::ZERO,
            reservation_id: None,
            reservation_delta_m: Decimal::ZERO,
            blocked_delta_m: Decimal::ZERO,
            from_warehouse_id: None,
            to_warehouse_id: None,
            from_location_id: Some(from.id),
            to_location_id: Some(to.id),
            reason: Some(movement.reason.clone()),
            actor_user_id: Some(command.posted_by),
            occurred_at: now,
        };
        tx.append_reel_event(&event).await?;
        let result = ReelLocationMoveResult {
            movement,
            reel,
            transfer_out: plan.transfer_out,
            transfer_in: plan.transfer_in,
        };
        let detail =
            serde_json::to_value(&result).map_err(|error| AppError::Storage(error.to_string()))?;
        write_audit(
            &mut tx,
            command.tenant_id,
            Some(command.posted_by),
            "inventory.reel_location_move_posted",
            "reel_location_move",
            result.movement.id,
            detail.clone(),
        )
        .await?;
        tx.append_outbox(&OutboxEvent {
            id: new_id(),
            tenant_id: command.tenant_id,
            event_type: "inventory.reel_location_move_posted".into(),
            payload: detail,
            created_at: now,
        })
        .await?;
        save_response(&mut tx, &command, &result).await?;
        tx.commit().await?;
        Ok(result)
    }

    pub async fn get_reel_location_move(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        move_id: Uuid,
    ) -> Result<Option<ReelLocationMove>, AppError> {
        self.db
            .get_reel_location_move(tenant_id, organization_id, move_id)
            .await
    }

    pub async fn list_reel_location_moves(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
    ) -> Result<Vec<ReelLocationMove>, AppError> {
        self.db
            .list_reel_location_moves(tenant_id, organization_id)
            .await
    }
}

struct RelocationPlan {
    source: InventoryBalance,
    destination: InventoryBalance,
    transfer_out: LedgerEntry,
    transfer_in: LedgerEntry,
}

fn relocation_plan(
    movement: &ReelLocationMove,
    reel: &CableReel,
    source: &InventoryBalance,
    destination: Option<&InventoryBalance>,
    now: OffsetDateTime,
) -> Result<RelocationPlan, AppError> {
    let expected_source = reel_balance_key(
        reel,
        movement.organization_id,
        Some(movement.from_location_id),
    );
    if source.key != expected_source {
        return Err(AppError::Domain(DomainError::BalanceInvariant(
            "来源余额维度与移库单不一致".into(),
        )));
    }
    if source.on_hand != reel.remaining_length.value()
        || source.reserved != reel.reserved_length.value()
    {
        return Err(AppError::Domain(DomainError::BalanceInvariant(
            "盘号与来源余额的长度或预留不一致".into(),
        )));
    }
    source.check()?;
    if let Some(destination) = destination {
        if destination.on_hand != Decimal::ZERO
            || destination.reserved != Decimal::ZERO
            || destination.blocked != Decimal::ZERO
        {
            return Err(AppError::Conflict("目的库位已有该盘号库存".into()));
        }
        destination.check()?;
    }
    let destination_key = reel_balance_key(
        reel,
        movement.organization_id,
        Some(movement.to_location_id),
    );
    let quantity = source.on_hand;
    let cost = reel.remaining_cost_value;
    let mut source_after = source.clone();
    source_after.on_hand = Decimal::ZERO;
    source_after.reserved = Decimal::ZERO;
    source_after.blocked = Decimal::ZERO;
    source_after.version += 1;
    let mut destination_after = destination
        .cloned()
        .unwrap_or_else(|| InventoryBalance::empty(destination_key.clone()));
    destination_after.on_hand = quantity;
    destination_after.reserved = source.reserved;
    destination_after.blocked = source.blocked;
    destination_after.version += 1;
    destination_after.check()?;
    let source_ref = SourceRef {
        doc_type: SourceDocumentType::ReelLocationMove,
        doc_id: movement.id,
    };
    let correlation_id = new_id();
    let transfer_out = LedgerEntry {
        id: new_id(),
        key: source.key.clone(),
        source: source_ref,
        line_no: 1,
        kind: MovementKind::TransferOut,
        quantity_delta: -quantity,
        base_unit_code: "m".into(),
        cost_delta: Money::rounded(-cost.value()),
        blocked_delta: if source.blocked.is_zero() {
            Decimal::ZERO
        } else {
            -source.blocked
        },
        correlation_id,
        effective_at: now,
    };
    let transfer_in = LedgerEntry {
        id: new_id(),
        key: destination_key,
        source: source_ref,
        line_no: 2,
        kind: MovementKind::TransferIn,
        quantity_delta: quantity,
        base_unit_code: "m".into(),
        cost_delta: cost,
        blocked_delta: if source.blocked.is_zero() {
            Decimal::ZERO
        } else {
            source.blocked
        },
        correlation_id,
        effective_at: now,
    };
    Ok(RelocationPlan {
        source: source_after,
        destination: destination_after,
        transfer_out,
        transfer_in,
    })
}

fn reel_balance_key(
    reel: &CableReel,
    organization_id: OrganizationId,
    location_id: Option<WarehouseLocationId>,
) -> BalanceKey {
    BalanceKey {
        tenant_id: reel.tenant_id,
        organization_id,
        warehouse_id: reel.warehouse_id,
        location_id,
        sku_id: reel.sku_id,
        reel_id: Some(reel.id),
        lot_code: reel.lot_code.clone(),
        quality_status: reel.quality_status.as_code().into(),
    }
}

fn missing_balance(reel: &CableReel, key: &BalanceKey) -> AppError {
    AppError::Domain(DomainError::BalanceInvariant(format!(
        "盘号 {} 缺少库位余额 {}",
        reel.reel_code,
        key.dimension_key()
    )))
}

async fn load_location(
    tx: &mut Box<dyn Transaction>,
    command: &impl LocationScope,
    location_id: WarehouseLocationId,
) -> Result<WarehouseLocation, AppError> {
    let location = tx
        .get_warehouse_location(
            command.tenant_id(),
            command.organization_id(),
            command.warehouse_id(),
            location_id,
        )
        .await?
        .ok_or_else(|| AppError::NotFound(format!("库位 {location_id}")))?;
    if location.tenant_id != command.tenant_id()
        || location.organization_id != command.organization_id()
        || location.warehouse_id != command.warehouse_id()
    {
        return Err(AppError::Validation("库位不属于指定仓库".into()));
    }
    location.ensure_active()?;
    let rack = tx
        .get_warehouse_rack(
            command.tenant_id(),
            command.organization_id(),
            command.warehouse_id(),
            location.rack_id,
        )
        .await?
        .ok_or_else(|| AppError::NotFound(format!("货架 {}", location.rack_id)))?;
    location.validate_rack(&rack)?;
    if let Some(zone_id) = location.zone_id {
        let zone = tx
            .get_warehouse_zone(
                command.tenant_id(),
                command.organization_id(),
                command.warehouse_id(),
                zone_id,
            )
            .await?
            .ok_or_else(|| AppError::NotFound(format!("区域 {zone_id}")))?;
        location.ensure_zone_active(Some(&zone))?;
    }
    Ok(location)
}

async fn load_active_zone(
    tx: &mut Box<dyn Transaction>,
    tenant_id: TenantId,
    organization_id: OrganizationId,
    warehouse_id: WarehouseId,
    zone_id: WarehouseZoneId,
) -> Result<WarehouseZone, AppError> {
    let zone = tx
        .get_warehouse_zone(tenant_id, organization_id, warehouse_id, zone_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("区域 {zone_id}")))?;
    zone.ensure_active()?;
    Ok(zone)
}

trait LocationScope {
    fn tenant_id(&self) -> TenantId;
    fn organization_id(&self) -> OrganizationId;
    fn warehouse_id(&self) -> WarehouseId;
}

impl LocationScope for CreateReelLocationMoveCommand {
    fn tenant_id(&self) -> TenantId {
        self.tenant_id
    }
    fn organization_id(&self) -> OrganizationId {
        self.organization_id
    }
    fn warehouse_id(&self) -> WarehouseId {
        self.warehouse_id
    }
}

impl LocationScope for PostReelLocationMoveCommand {
    fn tenant_id(&self) -> TenantId {
        self.tenant_id
    }
    fn organization_id(&self) -> OrganizationId {
        self.organization_id
    }
    fn warehouse_id(&self) -> WarehouseId {
        self.warehouse_id
    }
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

fn validate_expected_version(version: i64, field: &str) -> Result<(), AppError> {
    if version < 1 {
        return Err(AppError::Validation(format!("{field} 必须大于 0")));
    }
    Ok(())
}

fn hash_request<T: Serialize>(request: &T) -> Result<String, AppError> {
    let bytes =
        serde_json::to_vec(request).map_err(|error| AppError::Validation(error.to_string()))?;
    Ok(hex::encode(Sha256::digest(bytes)))
}

async fn claim<T: Serialize + IdempotencyCommand>(
    tx: &mut Box<dyn Transaction>,
    command: &T,
    hash: &str,
) -> Result<Option<String>, AppError> {
    if command.idempotency_key().trim().is_empty() {
        return Err(AppError::Validation("缺少幂等键 idempotency_key".into()));
    }
    match tx
        .claim_idempotency(command.tenant_id(), command.idempotency_key(), hash)
        .await?
    {
        IdempotencyClaim::New => Ok(None),
        IdempotencyClaim::Replay(json) => Ok(Some(json)),
    }
}

trait IdempotencyCommand {
    fn tenant_id(&self) -> TenantId;
    fn idempotency_key(&self) -> &str;
}

trait ZoneChangeCommand: IdempotencyCommand + serde::Serialize {
    fn organization_id(&self) -> OrganizationId;
    fn warehouse_id(&self) -> WarehouseId;
    fn zone_id(&self) -> WarehouseZoneId;
    fn expected_version(&self) -> i64;
    fn actor_user_id(&self) -> Option<UserId>;
    fn event_type(&self) -> &'static str;
    fn deactivates(&self) -> bool;
    fn apply(
        &self,
        zone: &mut WarehouseZone,
        updated_at: OffsetDateTime,
    ) -> Result<(), DomainError>;
}

impl ZoneChangeCommand for UpdateWarehouseZoneCommand {
    fn organization_id(&self) -> OrganizationId {
        self.organization_id
    }
    fn warehouse_id(&self) -> WarehouseId {
        self.warehouse_id
    }
    fn zone_id(&self) -> WarehouseZoneId {
        self.zone_id
    }
    fn expected_version(&self) -> i64 {
        self.expected_version
    }
    fn actor_user_id(&self) -> Option<UserId> {
        self.actor_user_id
    }
    fn event_type(&self) -> &'static str {
        "warehouse.zone_updated"
    }
    fn deactivates(&self) -> bool {
        false
    }
    fn apply(
        &self,
        zone: &mut WarehouseZone,
        updated_at: OffsetDateTime,
    ) -> Result<(), DomainError> {
        zone.update(
            &self.name,
            self.zone_type,
            zone.is_active,
            self.expected_version,
            updated_at,
        )
    }
}

impl ZoneChangeCommand for SetWarehouseZoneStatusCommand {
    fn organization_id(&self) -> OrganizationId {
        self.organization_id
    }
    fn warehouse_id(&self) -> WarehouseId {
        self.warehouse_id
    }
    fn zone_id(&self) -> WarehouseZoneId {
        self.zone_id
    }
    fn expected_version(&self) -> i64 {
        self.expected_version
    }
    fn actor_user_id(&self) -> Option<UserId> {
        self.actor_user_id
    }
    fn event_type(&self) -> &'static str {
        "warehouse.zone_status_changed"
    }
    fn deactivates(&self) -> bool {
        !self.is_active
    }
    fn apply(
        &self,
        zone: &mut WarehouseZone,
        updated_at: OffsetDateTime,
    ) -> Result<(), DomainError> {
        let name = zone.name.clone();
        zone.update(
            &name,
            zone.zone_type,
            self.is_active,
            self.expected_version,
            updated_at,
        )
    }
}

impl IdempotencyCommand for CreateWarehouseZoneCommand {
    fn tenant_id(&self) -> TenantId {
        self.tenant_id
    }
    fn idempotency_key(&self) -> &str {
        &self.idempotency_key
    }
}

impl IdempotencyCommand for UpdateWarehouseZoneCommand {
    fn tenant_id(&self) -> TenantId {
        self.tenant_id
    }
    fn idempotency_key(&self) -> &str {
        &self.idempotency_key
    }
}

impl IdempotencyCommand for SetWarehouseZoneStatusCommand {
    fn tenant_id(&self) -> TenantId {
        self.tenant_id
    }
    fn idempotency_key(&self) -> &str {
        &self.idempotency_key
    }
}

impl IdempotencyCommand for CreateWarehouseRackCommand {
    fn tenant_id(&self) -> TenantId {
        self.tenant_id
    }
    fn idempotency_key(&self) -> &str {
        &self.idempotency_key
    }
}

impl IdempotencyCommand for CreateWarehouseLocationCommand {
    fn tenant_id(&self) -> TenantId {
        self.tenant_id
    }
    fn idempotency_key(&self) -> &str {
        &self.idempotency_key
    }
}

impl IdempotencyCommand for CreateReelLocationMoveCommand {
    fn tenant_id(&self) -> TenantId {
        self.tenant_id
    }
    fn idempotency_key(&self) -> &str {
        &self.idempotency_key
    }
}

impl IdempotencyCommand for PostReelLocationMoveCommand {
    fn tenant_id(&self) -> TenantId {
        self.tenant_id
    }
    fn idempotency_key(&self) -> &str {
        &self.idempotency_key
    }
}

async fn save_response<T: Serialize>(
    tx: &mut Box<dyn Transaction>,
    command: &impl IdempotencyCommand,
    response: &T,
) -> Result<(), AppError> {
    let json = serde_json::to_string(response)
        .map_err(|error| AppError::Storage(format!("幂等结果无法序列化：{error}")))?;
    tx.save_idempotency_response(command.tenant_id(), command.idempotency_key(), &json)
        .await
}

async fn write_audit(
    tx: &mut Box<dyn Transaction>,
    tenant_id: TenantId,
    actor_user_id: Option<UserId>,
    action: &str,
    target_type: &str,
    target_id: Uuid,
    detail: serde_json::Value,
) -> Result<(), AppError> {
    tx.append_audit(&AuditEvent {
        id: new_id(),
        tenant_id,
        actor_user_id,
        action: action.into(),
        target_type: target_type.into(),
        target_id,
        detail,
        occurred_at: OffsetDateTime::now_utc(),
    })
    .await
}

async fn write_zone_change<C: ZoneChangeCommand, T: Serialize>(
    tx: &mut Box<dyn Transaction>,
    command: &C,
    event_type: &str,
    value: &T,
) -> Result<(), AppError> {
    write_change(
        tx,
        command.tenant_id(),
        command.actor_user_id(),
        event_type,
        "warehouse_zone",
        command.zone_id(),
        value,
    )
    .await
}

async fn write_change<T: Serialize>(
    tx: &mut Box<dyn Transaction>,
    tenant_id: TenantId,
    actor_user_id: Option<UserId>,
    action: &str,
    target_type: &str,
    target_id: Uuid,
    value: &T,
) -> Result<(), AppError> {
    let detail = serde_json::to_value(value)
        .map_err(|error| AppError::Storage(format!("审计明细无法序列化：{error}")))?;
    tx.append_audit(&AuditEvent {
        id: new_id(),
        tenant_id,
        actor_user_id,
        action: action.into(),
        target_type: target_type.into(),
        target_id,
        detail: detail.clone(),
        occurred_at: OffsetDateTime::now_utc(),
    })
    .await?;
    tx.append_outbox(&OutboxEvent {
        id: new_id(),
        tenant_id,
        event_type: action.into(),
        payload: detail,
        created_at: OffsetDateTime::now_utc(),
    })
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::location::WarehouseRack;
    use crate::domain::quantity::{Meters, Money};
    use crate::domain::reel::{NewReel, QualityStatus};
    use time::macros::datetime;

    fn fixture() -> (ReelLocationMove, CableReel, InventoryBalance) {
        let tenant_id = new_id();
        let organization_id = new_id();
        let warehouse_id = new_id();
        let rack = WarehouseRack::new(tenant_id, organization_id, warehouse_id, "A").unwrap();
        let from = WarehouseLocation::new(tenant_id, organization_id, warehouse_id, &rack, "A-01")
            .unwrap();
        let to = WarehouseLocation::new(tenant_id, organization_id, warehouse_id, &rack, "A-02")
            .unwrap();
        let mut reel = CableReel::receive(NewReel {
            tenant_id,
            sku_id: new_id(),
            warehouse_id,
            location_id: Some(from.id),
            reel_code: "R-001".into(),
            lot_code: None,
            length: Meters::new(Decimal::from(100), "length").unwrap(),
            cost_value: Money::new(Decimal::from(1000), "cost").unwrap(),
            quality_status: QualityStatus::Released,
        })
        .unwrap();
        reel.reserve(Meters::new(Decimal::from(20), "length").unwrap())
            .unwrap();
        let movement = ReelLocationMove::draft(
            tenant_id,
            organization_id,
            warehouse_id,
            "LM-001",
            reel.id,
            &from,
            &to,
            "整理",
            new_id(),
            datetime!(2026-01-01 08:00 UTC),
        )
        .unwrap();
        let key = reel_balance_key(&reel, organization_id, Some(from.id));
        let source = InventoryBalance {
            key,
            on_hand: Decimal::from(100),
            reserved: Decimal::from(20),
            blocked: Decimal::from(5),
            version: 3,
        };
        (movement, reel, source)
    }

    #[test]
    fn paired_location_ledger_reconciles_with_zero_warehouse_net() {
        let (movement, reel, source) = fixture();
        let plan = relocation_plan(
            &movement,
            &reel,
            &source,
            None,
            datetime!(2026-01-01 09:00 UTC),
        )
        .unwrap();
        assert_eq!(
            plan.transfer_out.correlation_id,
            plan.transfer_in.correlation_id
        );
        assert_eq!(
            plan.transfer_out.key.location_id,
            plan.source.key.location_id
        );
        assert_eq!(
            plan.transfer_in.key.location_id,
            plan.destination.key.location_id
        );
        assert_eq!(
            plan.transfer_out.quantity_delta + plan.transfer_in.quantity_delta,
            Decimal::ZERO
        );
        assert_eq!(
            plan.transfer_out.cost_delta.value() + plan.transfer_in.cost_delta.value(),
            Decimal::ZERO
        );
        assert_eq!(
            plan.transfer_out.blocked_delta + plan.transfer_in.blocked_delta,
            Decimal::ZERO
        );
        assert!(plan.source.on_hand.is_zero());
        assert_eq!(plan.destination.on_hand, source.on_hand);
        assert_eq!(plan.destination.reserved, source.reserved);
        assert_eq!(plan.destination.blocked, source.blocked);
        assert_eq!(reel.remaining_length.value(), Decimal::from(100));
        assert_eq!(reel.remaining_cost_value.value(), Decimal::from(1000));
    }

    #[test]
    fn zero_blocked_relocation_serializes_without_negative_zero() {
        let (movement, reel, mut source) = fixture();
        source.blocked = Decimal::ZERO;
        let plan = relocation_plan(
            &movement,
            &reel,
            &source,
            None,
            datetime!(2026-01-01 09:00 UTC),
        )
        .unwrap();
        let transfer_out = serde_json::to_value(plan.transfer_out).unwrap();
        let transfer_in = serde_json::to_value(plan.transfer_in).unwrap();
        assert_eq!(transfer_out["blocked_delta"], "0");
        assert_eq!(transfer_in["blocked_delta"], "0");
    }

    #[test]
    fn relocation_rejects_inconsistent_source_and_occupied_destination() {
        let (movement, reel, mut source) = fixture();
        source.reserved = Decimal::from(21);
        assert!(relocation_plan(
            &movement,
            &reel,
            &source,
            None,
            datetime!(2026-01-01 09:00 UTC)
        )
        .is_err());
        let (_, _, source) = fixture();
        let destination = InventoryBalance {
            key: reel_balance_key(
                &reel,
                movement.organization_id,
                Some(movement.to_location_id),
            ),
            on_hand: Decimal::ONE,
            ..InventoryBalance::empty(reel_balance_key(
                &reel,
                movement.organization_id,
                Some(movement.to_location_id),
            ))
        };
        assert!(relocation_plan(
            &movement,
            &reel,
            &source,
            Some(&destination),
            datetime!(2026-01-01 09:00 UTC)
        )
        .is_err());
    }

    #[test]
    fn idempotency_hash_replays_only_for_identical_payloads() {
        let command = PostReelLocationMoveCommand {
            tenant_id: new_id(),
            organization_id: new_id(),
            warehouse_id: new_id(),
            move_id: new_id(),
            expected_document_version: 1,
            expected_reel_version: 4,
            posted_by: new_id(),
            idempotency_key: "post-1".into(),
        };
        let original = hash_request(&command).unwrap();
        assert_eq!(original, hash_request(&command).unwrap());
        let mut changed = command.clone();
        changed.expected_reel_version = 5;
        assert_ne!(original, hash_request(&changed).unwrap());
        let mut changed_key = command;
        changed_key.idempotency_key = "post-2".into();
        assert_ne!(original, hash_request(&changed_key).unwrap());
    }
}
