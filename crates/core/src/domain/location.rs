//! 货架、库位与同仓盘号移库；库存数量、成本和预留的变更由服务层原子完成。

use crate::domain::ids::{new_id, OrganizationId, ReelId, TenantId, UserId, WarehouseId};
use crate::domain::reel::{CableReel, QualityStatus, ReelStatus};
use crate::domain::DomainError;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

pub type WarehouseRackId = Uuid;
pub type WarehouseLocationId = Uuid;
pub type WarehouseZoneId = Uuid;
pub type ReelLocationMoveId = Uuid;

/// 仓库区域的固定业务语义；不使用任意字符串表达区域类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WarehouseZoneType {
    Normal,
    Staging,
    Quarantine,
    Returns,
    InTransit,
}

impl WarehouseZoneType {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Staging => "staging",
            Self::Quarantine => "quarantine",
            Self::Returns => "returns",
            Self::InTransit => "in_transit",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "normal" => Some(Self::Normal),
            "staging" => Some(Self::Staging),
            "quarantine" => Some(Self::Quarantine),
            "returns" => Some(Self::Returns),
            "in_transit" => Some(Self::InTransit),
            _ => None,
        }
    }
}

/// 多仓库区域。编码在租户、组织和仓库范围内唯一，状态修改使用乐观版本。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WarehouseZone {
    pub id: WarehouseZoneId,
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub warehouse_id: WarehouseId,
    pub code: String,
    pub name: String,
    pub zone_type: WarehouseZoneType,
    pub is_active: bool,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
    pub version: i64,
}

impl WarehouseZone {
    pub fn new(
        tenant_id: TenantId,
        organization_id: OrganizationId,
        warehouse_id: WarehouseId,
        code: &str,
        name: &str,
        zone_type: WarehouseZoneType,
        created_at: OffsetDateTime,
    ) -> Result<Self, DomainError> {
        let zone = Self {
            id: new_id(),
            tenant_id,
            organization_id,
            warehouse_id,
            code: normalize_code(code, "zone_code")?,
            name: require_text(name, "zone_name")?,
            zone_type,
            is_active: true,
            created_at,
            updated_at: created_at,
            version: 1,
        };
        zone.validate()?;
        Ok(zone)
    }

    pub fn validate(&self) -> Result<(), DomainError> {
        if normalize_code(&self.code, "zone_code")? != self.code {
            return Err(DomainError::BalanceInvariant("区域编码未规范化".into()));
        }
        if self.code.chars().count() > 64 {
            return Err(DomainError::BalanceInvariant(
                "区域编码不能超过 64 个字符".into(),
            ));
        }
        let name = require_text(&self.name, "zone_name")?;
        if name.chars().count() > 128 {
            return Err(DomainError::BalanceInvariant(
                "区域名称不能超过 128 个字符".into(),
            ));
        }
        if self.version < 1 {
            return Err(DomainError::BalanceInvariant("区域版本必须大于 0".into()));
        }
        if self.updated_at < self.created_at {
            return Err(DomainError::BalanceInvariant(
                "区域更新时间不能早于创建时间".into(),
            ));
        }
        Ok(())
    }

    pub fn ensure_code_unique(&self, existing: &[Self]) -> Result<(), DomainError> {
        self.validate()?;
        if existing.iter().any(|zone| {
            zone.id != self.id
                && zone.tenant_id == self.tenant_id
                && zone.organization_id == self.organization_id
                && zone.warehouse_id == self.warehouse_id
                && zone.code == self.code
        }) {
            return Err(DomainError::BalanceInvariant(format!(
                "仓库 {} 已存在区域编码 {}",
                self.warehouse_id, self.code
            )));
        }
        Ok(())
    }

    pub fn ensure_active(&self) -> Result<(), DomainError> {
        if !self.is_active {
            return Err(DomainError::BalanceInvariant(format!(
                "区域 {} 已停用，不能分配库存",
                self.code
            )));
        }
        Ok(())
    }

    pub fn validate_rack(&self, rack: &WarehouseRack) -> Result<(), DomainError> {
        if rack.zone_id != Some(self.id)
            || rack.tenant_id != self.tenant_id
            || rack.organization_id != self.organization_id
            || rack.warehouse_id != self.warehouse_id
        {
            return Err(DomainError::BalanceInvariant(
                "货架必须属于同一租户、组织和仓库的指定区域".into(),
            ));
        }
        self.ensure_active()?;
        Ok(())
    }

    pub fn update(
        &mut self,
        name: &str,
        zone_type: WarehouseZoneType,
        is_active: bool,
        expected_version: i64,
        updated_at: OffsetDateTime,
    ) -> Result<(), DomainError> {
        if expected_version < 1 || self.version != expected_version {
            return Err(DomainError::BalanceInvariant(format!(
                "区域版本已过期：当前 {}，请求 {expected_version}",
                self.version
            )));
        }
        if updated_at < self.created_at {
            return Err(DomainError::BalanceInvariant(
                "区域更新时间不能早于创建时间".into(),
            ));
        }
        self.name = require_text(name, "zone_name")?;
        self.zone_type = zone_type;
        self.is_active = is_active;
        self.updated_at = updated_at;
        self.version += 1;
        self.validate()
    }
}

/// 区域 -> 货架 -> 库位的只读树，供 HTTP 与桌面客户端共享同一契约。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WarehouseZoneTree {
    #[serde(flatten)]
    pub zone: WarehouseZone,
    pub racks: Vec<WarehouseRackTree>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WarehouseRackTree {
    #[serde(flatten)]
    pub rack: WarehouseRack,
    pub locations: Vec<WarehouseLocation>,
}

/// 仓库内的货架。编码在租户、组织和仓库范围内唯一。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WarehouseRack {
    pub id: WarehouseRackId,
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub warehouse_id: WarehouseId,
    pub zone_id: Option<WarehouseZoneId>,
    pub code: String,
    pub name: String,
    pub is_active: bool,
}

impl WarehouseRack {
    /// 保留旧数据/夹具的无区域构造；新业务创建必须使用 `new_in_zone`。
    pub fn new(
        tenant_id: TenantId,
        organization_id: OrganizationId,
        warehouse_id: WarehouseId,
        code: &str,
    ) -> Result<Self, DomainError> {
        let code = normalize_code(code, "rack_code")?;
        Ok(Self {
            id: new_id(),
            tenant_id,
            organization_id,
            warehouse_id,
            zone_id: None,
            name: code.clone(),
            code,
            is_active: true,
        })
    }

    pub fn new_in_zone(
        tenant_id: TenantId,
        organization_id: OrganizationId,
        warehouse_id: WarehouseId,
        zone: &WarehouseZone,
        code: &str,
        name: &str,
    ) -> Result<Self, DomainError> {
        let mut rack = Self::new_with_name(tenant_id, organization_id, warehouse_id, code, name)?;
        rack.zone_id = Some(zone.id);
        zone.validate_rack(&rack)?;
        Ok(rack)
    }

    pub fn new_with_name(
        tenant_id: TenantId,
        organization_id: OrganizationId,
        warehouse_id: WarehouseId,
        code: &str,
        name: &str,
    ) -> Result<Self, DomainError> {
        let mut rack = Self::new(tenant_id, organization_id, warehouse_id, code)?;
        rack.name = require_text(name, "rack_name")?;
        Ok(rack)
    }

    pub fn validate(&self) -> Result<(), DomainError> {
        let code = normalize_code(&self.code, "rack_code")?;
        if code != self.code {
            return Err(DomainError::BalanceInvariant("货架编码未规范化".into()));
        }
        require_text(&self.name, "rack_name")?;
        Ok(())
    }

    /// 创建前由服务层传入同作用域已有货架，检查规范化后的重复编码。
    pub fn ensure_code_unique(&self, existing: &[Self]) -> Result<(), DomainError> {
        self.validate()?;
        if existing.iter().any(|rack| {
            rack.id != self.id
                && rack.tenant_id == self.tenant_id
                && rack.organization_id == self.organization_id
                && rack.warehouse_id == self.warehouse_id
                && rack.code == self.code
        }) {
            return Err(DomainError::BalanceInvariant(format!(
                "仓库 {} 已存在货架编码 {}",
                self.warehouse_id, self.code
            )));
        }
        Ok(())
    }
}

/// 货架下的库位。只实现现有规格中的启用状态，不引入未定义的容量模型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WarehouseLocation {
    pub id: WarehouseLocationId,
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub warehouse_id: WarehouseId,
    pub rack_id: WarehouseRackId,
    pub zone_id: Option<WarehouseZoneId>,
    pub parent_id: Option<WarehouseLocationId>,
    pub code: String,
    pub name: String,
    pub location_type: String,
    pub picking_sequence: i32,
    pub is_active: bool,
}

impl WarehouseLocation {
    pub fn new(
        tenant_id: TenantId,
        organization_id: OrganizationId,
        warehouse_id: WarehouseId,
        rack: &WarehouseRack,
        code: &str,
    ) -> Result<Self, DomainError> {
        if rack.tenant_id != tenant_id
            || rack.organization_id != organization_id
            || rack.warehouse_id != warehouse_id
        {
            return Err(DomainError::BalanceInvariant(
                "货架与库位必须属于同一租户、组织和仓库".into(),
            ));
        }
        let code = normalize_code(code, "location_code")?;
        Ok(Self {
            id: new_id(),
            tenant_id,
            organization_id,
            warehouse_id,
            rack_id: rack.id,
            zone_id: rack.zone_id,
            parent_id: None,
            code: code.clone(),
            name: code,
            location_type: "storage".into(),
            picking_sequence: 100,
            is_active: true,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_with_parent(
        tenant_id: TenantId,
        organization_id: OrganizationId,
        warehouse_id: WarehouseId,
        rack: &WarehouseRack,
        parent: Option<&WarehouseLocation>,
        code: &str,
        name: &str,
        location_type: &str,
        picking_sequence: i32,
    ) -> Result<Self, DomainError> {
        let mut location = Self::new(tenant_id, organization_id, warehouse_id, rack, code)?;
        location.parent_id = parent.map(|value| value.id);
        location.name = require_text(name, "location_name")?;
        location.location_type = require_text(location_type, "location_type")?;
        location.picking_sequence = picking_sequence;
        if let Some(parent) = parent {
            location.validate_parent_reference(parent)?;
        }
        location.validate()?;
        Ok(location)
    }

    /// 新库位必须继承启用货架的有效区域，父级也必须位于同一货架和区域。
    #[allow(clippy::too_many_arguments)]
    pub fn new_with_parent_in_zone(
        tenant_id: TenantId,
        organization_id: OrganizationId,
        warehouse_id: WarehouseId,
        rack: &WarehouseRack,
        zone: &WarehouseZone,
        parent: Option<&WarehouseLocation>,
        code: &str,
        name: &str,
        location_type: &str,
        picking_sequence: i32,
    ) -> Result<Self, DomainError> {
        zone.validate_rack(rack)?;
        let mut location = Self::new_with_parent(
            tenant_id,
            organization_id,
            warehouse_id,
            rack,
            parent,
            code,
            name,
            location_type,
            picking_sequence,
        )?;
        location.zone_id = Some(zone.id);
        location.validate_zone(zone)?;
        Ok(location)
    }

    pub fn validate(&self) -> Result<(), DomainError> {
        let code = normalize_code(&self.code, "location_code")?;
        if code != self.code {
            return Err(DomainError::BalanceInvariant("库位编码未规范化".into()));
        }
        require_text(&self.name, "location_name")?;
        require_text(&self.location_type, "location_type")?;
        if self.picking_sequence < 0 {
            return Err(DomainError::BalanceInvariant(
                "库位拣货顺序不能为负数".into(),
            ));
        }
        if self.parent_id == Some(self.id) {
            return Err(DomainError::BalanceInvariant("库位不能以自身为父级".into()));
        }
        Ok(())
    }

    fn validate_parent_reference(&self, parent: &Self) -> Result<(), DomainError> {
        if parent.id == self.id
            || parent.tenant_id != self.tenant_id
            || parent.organization_id != self.organization_id
            || parent.warehouse_id != self.warehouse_id
            || parent.rack_id != self.rack_id
            || parent.zone_id != self.zone_id
        {
            return Err(DomainError::BalanceInvariant(
                "父级库位必须属于同一租户、组织和仓库且不能是自身".into(),
            ));
        }
        Ok(())
    }

    pub fn validate_parent(&self, existing: &[Self]) -> Result<(), DomainError> {
        self.validate()?;
        let Some(parent_id) = self.parent_id else {
            return Ok(());
        };
        let mut current = parent_id;
        let mut visited = std::collections::BTreeSet::new();
        loop {
            if !visited.insert(current) {
                return Err(DomainError::BalanceInvariant("库位层级存在循环".into()));
            }
            if current == self.id {
                return Err(DomainError::BalanceInvariant("库位层级存在循环".into()));
            }
            let parent = existing
                .iter()
                .find(|location| location.id == current)
                .ok_or_else(|| DomainError::BalanceInvariant("父级库位不存在".into()))?;
            if parent.tenant_id != self.tenant_id
                || parent.organization_id != self.organization_id
                || parent.warehouse_id != self.warehouse_id
                || parent.rack_id != self.rack_id
                || parent.zone_id != self.zone_id
            {
                return Err(DomainError::BalanceInvariant(
                    "父级库位必须属于同一租户、组织、仓库、货架和区域".into(),
                ));
            }
            match parent.parent_id {
                Some(next) => current = next,
                None => return Ok(()),
            }
        }
    }

    /// 反序列化或修改后重新校验归属；调用方须同时提供对应货架。
    pub fn validate_rack(&self, rack: &WarehouseRack) -> Result<(), DomainError> {
        if self.rack_id != rack.id
            || self.tenant_id != rack.tenant_id
            || self.organization_id != rack.organization_id
            || self.warehouse_id != rack.warehouse_id
            || self.zone_id != rack.zone_id
        {
            return Err(DomainError::BalanceInvariant(
                "货架与库位必须属于同一租户、组织、仓库和区域".into(),
            ));
        }
        self.validate()?;
        if !rack.is_active {
            return Err(DomainError::BalanceInvariant("货架已停用".into()));
        }
        Ok(())
    }

    /// 新库位必须与区域及货架同作用域；无区域旧库位仍可读取。
    pub fn validate_zone(&self, zone: &WarehouseZone) -> Result<(), DomainError> {
        if self.zone_id != Some(zone.id)
            || self.tenant_id != zone.tenant_id
            || self.organization_id != zone.organization_id
            || self.warehouse_id != zone.warehouse_id
        {
            return Err(DomainError::BalanceInvariant(
                "库位必须属于同一租户、组织和仓库的指定区域".into(),
            ));
        }
        zone.ensure_active()
    }

    pub fn ensure_zone_active(&self, zone: Option<&WarehouseZone>) -> Result<(), DomainError> {
        match (self.zone_id, zone) {
            (Some(_), Some(zone)) => self.validate_zone(zone),
            (None, None) => Ok(()),
            _ => Err(DomainError::BalanceInvariant(
                "库位区域与区域记录不一致".into(),
            )),
        }
    }

    pub fn ensure_active(&self) -> Result<(), DomainError> {
        if !self.is_active {
            return Err(DomainError::BalanceInvariant(format!(
                "库位 {} 已停用，不能用于移库",
                self.code
            )));
        }
        Ok(())
    }

    /// 创建前由服务层传入同作用域已有库位，检查规范化后的重复编码。
    pub fn ensure_code_unique(&self, existing: &[Self]) -> Result<(), DomainError> {
        self.validate()?;
        if existing.iter().any(|location| {
            location.id != self.id
                && location.tenant_id == self.tenant_id
                && location.organization_id == self.organization_id
                && location.warehouse_id == self.warehouse_id
                && location.code == self.code
        }) {
            return Err(DomainError::BalanceInvariant(format!(
                "仓库 {} 已存在库位编码 {}",
                self.warehouse_id, self.code
            )));
        }
        Ok(())
    }
}

/// 同仓移库单状态。`posted` 是终态，不能撤销后再次过账。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReelLocationMoveStatus {
    Draft,
    Posted,
}

impl ReelLocationMoveStatus {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Posted => "posted",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "draft" => Some(Self::Draft),
            "posted" => Some(Self::Posted),
            _ => None,
        }
    }

    pub fn is_terminal(self) -> bool {
        self == Self::Posted
    }
}

/// 一盘电缆在同一仓库内的货架/库位移动记录。
///
/// 领域对象只验证移动资格和状态迁移，不修改盘号或库存余额。跨仓调拨必须使用调拨单。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReelLocationMove {
    pub id: ReelLocationMoveId,
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub warehouse_id: WarehouseId,
    pub document_no: String,
    pub reel_id: ReelId,
    pub from_location_id: WarehouseLocationId,
    pub to_location_id: WarehouseLocationId,
    pub reason: String,
    pub created_by: UserId,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
    pub status: ReelLocationMoveStatus,
    pub posted_by: Option<UserId>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub posted_at: Option<OffsetDateTime>,
    pub version: i64,
}

impl ReelLocationMove {
    #[allow(clippy::too_many_arguments)]
    pub fn draft(
        tenant_id: TenantId,
        organization_id: OrganizationId,
        warehouse_id: WarehouseId,
        document_no: &str,
        reel_id: ReelId,
        from: &WarehouseLocation,
        to: &WarehouseLocation,
        reason: &str,
        created_by: UserId,
        created_at: OffsetDateTime,
    ) -> Result<Self, DomainError> {
        validate_route(tenant_id, organization_id, warehouse_id, from, to)?;
        let reason = require_reason(reason)?;
        Ok(Self {
            id: new_id(),
            tenant_id,
            organization_id,
            warehouse_id,
            document_no: require_text(document_no, "document_no")?,
            reel_id,
            from_location_id: from.id,
            to_location_id: to.id,
            reason,
            created_by,
            created_at,
            updated_at: created_at,
            status: ReelLocationMoveStatus::Draft,
            posted_by: None,
            posted_at: None,
            version: 1,
        })
    }

    /// 校验记录自身在持久化后仍自洽，不访问或修改库存。
    pub fn validate(&self) -> Result<(), DomainError> {
        if self.version < 1 {
            return Err(DomainError::BalanceInvariant("移库单版本必须大于 0".into()));
        }
        require_reason(&self.reason)?;
        require_text(&self.document_no, "document_no")?;
        if self.from_location_id == self.to_location_id {
            return Err(DomainError::BalanceInvariant(
                "移库来源库位与目的库位不能相同".into(),
            ));
        }
        if self.updated_at < self.created_at {
            return Err(DomainError::BalanceInvariant(
                "移库单更新时间不能早于创建时间".into(),
            ));
        }
        match self.status {
            ReelLocationMoveStatus::Draft
                if self.posted_by.is_some() || self.posted_at.is_some() =>
            {
                return Err(DomainError::BalanceInvariant(
                    "草稿移库单不能有过账人或过账时间".into(),
                ));
            }
            ReelLocationMoveStatus::Posted => match (self.posted_by, self.posted_at) {
                (Some(_), Some(posted_at))
                    if posted_at >= self.created_at && self.updated_at == posted_at => {}
                _ => {
                    return Err(DomainError::BalanceInvariant(
                        "已过账移库单必须具有不早于创建时间的过账人和过账时间".into(),
                    ));
                }
            },
            _ => {}
        }
        Ok(())
    }

    /// 同仓移库上下文守卫：只允许已放行、可用且非空的盘；拒绝待检、冻结、预留等状态。
    /// 本方法不改变盘号、预留、blocked、质量状态或任何库存余额。
    pub fn validate_move_context(
        &self,
        from: &WarehouseLocation,
        to: &WarehouseLocation,
        reel: &CableReel,
    ) -> Result<(), DomainError> {
        self.validate()?;
        validate_route(
            self.tenant_id,
            self.organization_id,
            self.warehouse_id,
            from,
            to,
        )?;
        if self.from_location_id != from.id || self.to_location_id != to.id {
            return Err(DomainError::BalanceInvariant(
                "移库单库位与上下文来源或目的库位不一致".into(),
            ));
        }
        if reel.id != self.reel_id
            || reel.tenant_id != self.tenant_id
            || reel.warehouse_id != self.warehouse_id
        {
            return Err(DomainError::BalanceInvariant(
                "盘号与移库单的租户、仓库或盘号标识不一致".into(),
            ));
        }
        if reel.location_id != Some(self.from_location_id) {
            return Err(DomainError::BalanceInvariant(
                "盘号当前库位与移库来源不一致".into(),
            ));
        }
        reel.check_invariants()?;
        if reel.quality_status != QualityStatus::Released {
            return Err(DomainError::ReelQualityBlocked {
                reel_code: reel.reel_code.clone(),
                quality: reel.quality_status.as_code().into(),
            });
        }
        if reel.status != ReelStatus::Available || reel.remaining_length.is_zero() {
            return Err(DomainError::ReelNotUsable {
                reel_code: reel.reel_code.clone(),
                status: reel.status.as_code().into(),
            });
        }
        Ok(())
    }

    /// 过账为终态。服务层须在同一事务中完成库位投影及数量、成本、预留、blocked 守恒。
    pub fn post(
        &mut self,
        from: &WarehouseLocation,
        to: &WarehouseLocation,
        reel: &CableReel,
        expected_version: i64,
        posted_by: UserId,
        posted_at: OffsetDateTime,
    ) -> Result<(), DomainError> {
        if expected_version < 1 || self.version != expected_version {
            return Err(DomainError::BalanceInvariant(format!(
                "移库单版本已过期：当前 {}，请求 {expected_version}",
                self.version
            )));
        }
        if self.status != ReelLocationMoveStatus::Draft {
            return Err(DomainError::BalanceInvariant(
                "只有草稿移库单可以过账".into(),
            ));
        }
        if posted_at < self.created_at {
            return Err(DomainError::BalanceInvariant(
                "移库过账时间不能早于创建时间".into(),
            ));
        }
        self.validate_move_context(from, to, reel)?;

        self.status = ReelLocationMoveStatus::Posted;
        self.posted_by = Some(posted_by);
        self.posted_at = Some(posted_at);
        self.updated_at = posted_at;
        self.version += 1;
        self.validate()
    }
}

fn normalize_code(code: &str, field: &'static str) -> Result<String, DomainError> {
    let code = code.trim();
    if code.is_empty() {
        return Err(DomainError::BalanceInvariant(format!("{field} 不能为空")));
    }
    Ok(code.to_string())
}

fn require_text(value: &str, field: &str) -> Result<String, DomainError> {
    let value = value.trim();
    if value.is_empty() {
        return Err(DomainError::BalanceInvariant(format!("{field} 不能为空")));
    }
    Ok(value.to_string())
}

fn require_reason(reason: &str) -> Result<String, DomainError> {
    let reason = reason.trim();
    if reason.is_empty() {
        return Err(DomainError::BalanceInvariant("移库原因不能为空".into()));
    }
    Ok(reason.to_string())
}

fn validate_route(
    tenant_id: TenantId,
    organization_id: OrganizationId,
    warehouse_id: WarehouseId,
    from: &WarehouseLocation,
    to: &WarehouseLocation,
) -> Result<(), DomainError> {
    if from.id == to.id {
        return Err(DomainError::BalanceInvariant(
            "移库来源库位与目的库位不能相同".into(),
        ));
    }
    for location in [from, to] {
        if location.tenant_id != tenant_id
            || location.organization_id != organization_id
            || location.warehouse_id != warehouse_id
        {
            return Err(DomainError::BalanceInvariant(
                "移库来源和目的库位必须属于同一租户、组织和仓库".into(),
            ));
        }
        location.ensure_active()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::quantity::{Meters, Money};
    use crate::domain::reel::NewReel;
    use rust_decimal::Decimal;
    use time::macros::datetime;

    struct Fixture {
        rack: WarehouseRack,
        from: WarehouseLocation,
        to: WarehouseLocation,
        reel: CableReel,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        warehouse_id: WarehouseId,
    }

    fn fixture() -> Fixture {
        let tenant_id = new_id();
        let organization_id = new_id();
        let warehouse_id = new_id();
        let rack = WarehouseRack::new(tenant_id, organization_id, warehouse_id, " A ").unwrap();
        let from =
            WarehouseLocation::new(tenant_id, organization_id, warehouse_id, &rack, " A-01 ")
                .unwrap();
        let to = WarehouseLocation::new(tenant_id, organization_id, warehouse_id, &rack, "A-02")
            .unwrap();
        let reel = CableReel::receive(NewReel {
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
        Fixture {
            rack,
            from,
            to,
            reel,
            tenant_id,
            organization_id,
            warehouse_id,
        }
    }

    fn draft(f: &Fixture) -> ReelLocationMove {
        ReelLocationMove::draft(
            f.tenant_id,
            f.organization_id,
            f.warehouse_id,
            "LM-001",
            f.reel.id,
            &f.from,
            &f.to,
            " 整理库位  ",
            new_id(),
            datetime!(2026-01-01 08:00 UTC),
        )
        .unwrap()
    }

    #[test]
    fn rack_and_location_codes_are_trimmed_and_duplicates_rejected() {
        let f = fixture();
        assert_eq!(f.rack.code, "A");
        assert_eq!(f.from.code, "A-01");
        let duplicate_rack =
            WarehouseRack::new(f.tenant_id, f.organization_id, f.warehouse_id, "A ").unwrap();
        assert!(duplicate_rack
            .ensure_code_unique(std::slice::from_ref(&f.rack))
            .is_err());

        let duplicate_location = WarehouseLocation::new(
            f.tenant_id,
            f.organization_id,
            f.warehouse_id,
            &f.rack,
            " A-01",
        )
        .unwrap();
        assert!(duplicate_location
            .ensure_code_unique(std::slice::from_ref(&f.from))
            .is_err());
        assert!(f
            .from
            .ensure_code_unique(std::slice::from_ref(&f.from))
            .is_ok());
        assert!(WarehouseRack::new(f.tenant_id, f.organization_id, f.warehouse_id, " ").is_err());
        let mut unnormalized = f.from.clone();
        unnormalized.code = " A-01 ".into();
        assert!(unnormalized.validate().is_err());
        assert!(WarehouseLocation::new_with_parent(
            f.tenant_id,
            f.organization_id,
            f.warehouse_id,
            &f.rack,
            None,
            "A-03",
            "负顺序",
            "bin",
            -1,
        )
        .is_err());
    }

    #[test]
    fn location_must_belong_to_the_same_rack_owner() {
        let f = fixture();
        let other_tenant =
            WarehouseRack::new(new_id(), f.organization_id, f.warehouse_id, "B").unwrap();
        let other_org = WarehouseRack::new(f.tenant_id, new_id(), f.warehouse_id, "B").unwrap();
        let other_warehouse =
            WarehouseRack::new(f.tenant_id, f.organization_id, new_id(), "B").unwrap();
        for rack in [&other_tenant, &other_org, &other_warehouse] {
            assert!(WarehouseLocation::new(
                f.tenant_id,
                f.organization_id,
                f.warehouse_id,
                rack,
                "B-01",
            )
            .is_err());
        }
        let mut tampered = f.from.clone();
        tampered.rack_id = other_warehouse.id;
        assert!(tampered.validate_rack(&other_warehouse).is_err());
    }

    #[test]
    fn move_rejects_same_location_and_cross_warehouse_routes() {
        let f = fixture();
        assert!(ReelLocationMove::draft(
            f.tenant_id,
            f.organization_id,
            f.warehouse_id,
            "LM-001",
            f.reel.id,
            &f.from,
            &f.from,
            "整理",
            new_id(),
            datetime!(2026-01-01 08:00 UTC),
        )
        .is_err());

        let other_warehouse = new_id();
        let other_rack =
            WarehouseRack::new(f.tenant_id, f.organization_id, other_warehouse, "B").unwrap();
        let other_location = WarehouseLocation::new(
            f.tenant_id,
            f.organization_id,
            other_warehouse,
            &other_rack,
            "B-01",
        )
        .unwrap();
        assert!(ReelLocationMove::draft(
            f.tenant_id,
            f.organization_id,
            f.warehouse_id,
            "LM-001",
            f.reel.id,
            &f.from,
            &other_location,
            "跨仓调拨不能走同仓移库",
            new_id(),
            datetime!(2026-01-01 08:00 UTC),
        )
        .is_err());
    }

    #[test]
    fn inactive_location_and_blank_reason_are_rejected() {
        let f = fixture();
        let mut inactive = f.to.clone();
        inactive.is_active = false;
        assert!(ReelLocationMove::draft(
            f.tenant_id,
            f.organization_id,
            f.warehouse_id,
            "LM-001",
            f.reel.id,
            &f.from,
            &inactive,
            "整理",
            new_id(),
            datetime!(2026-01-01 08:00 UTC),
        )
        .is_err());
        assert!(ReelLocationMove::draft(
            f.tenant_id,
            f.organization_id,
            f.warehouse_id,
            "LM-001",
            f.reel.id,
            &f.from,
            &f.to,
            "  ",
            new_id(),
            datetime!(2026-01-01 08:00 UTC),
        )
        .is_err());
    }

    #[test]
    fn valid_post_is_terminal_and_does_not_mutate_reel_stock() {
        let f = fixture();
        let reel_before = f.reel.clone();
        let mut movement = draft(&f);
        let operator = new_id();
        let posted_at = datetime!(2026-01-01 09:00 UTC);
        movement
            .post(
                &f.from,
                &f.to,
                &f.reel,
                movement.version,
                operator,
                posted_at,
            )
            .unwrap();

        assert_eq!(movement.status, ReelLocationMoveStatus::Posted);
        assert!(movement.status.is_terminal());
        assert_eq!(movement.posted_by, Some(operator));
        assert_eq!(movement.posted_at, Some(posted_at));
        assert_eq!(movement.updated_at, posted_at);
        assert_eq!(movement.version, 2);
        assert_eq!(movement.reason, "整理库位");
        assert_eq!(f.reel, reel_before);

        let second = movement.post(
            &f.from,
            &f.to,
            &f.reel,
            movement.version,
            new_id(),
            datetime!(2026-01-01 10:00 UTC),
        );
        assert!(second.is_err());
        assert_eq!(movement.version, 2);
        assert_eq!(movement.posted_at, Some(posted_at));
    }

    #[test]
    fn pending_quality_and_frozen_reels_cannot_move() {
        let f = fixture();
        let movement = draft(&f);

        let mut pending = f.reel.clone();
        pending.begin_quality_inspection().unwrap();
        assert!(matches!(
            movement.validate_move_context(&f.from, &f.to, &pending),
            Err(DomainError::ReelQualityBlocked { .. })
        ));

        let mut frozen = f.reel.clone();
        frozen.freeze().unwrap();
        assert!(matches!(
            movement.validate_move_context(&f.from, &f.to, &frozen),
            Err(DomainError::ReelNotUsable { .. })
        ));
    }

    #[test]
    fn reserved_picking_empty_and_in_transit_states_cannot_move() {
        let f = fixture();
        let movement = draft(&f);
        for status in [
            ReelStatus::Reserved,
            ReelStatus::Picking,
            ReelStatus::Empty,
            ReelStatus::InTransit,
            ReelStatus::Scrapped,
            ReelStatus::Quarantined,
        ] {
            let mut reel = f.reel.clone();
            reel.status = status;
            assert!(movement
                .validate_move_context(&f.from, &f.to, &reel)
                .is_err());
        }
    }

    #[test]
    fn inconsistent_posted_state_and_unknown_status_are_rejected() {
        let f = fixture();
        let mut movement = draft(&f);
        movement.status = ReelLocationMoveStatus::Posted;
        assert!(movement.validate().is_err());

        let json = serde_json::json!({
            "id": movement.id,
            "tenant_id": movement.tenant_id,
            "organization_id": movement.organization_id,
            "warehouse_id": movement.warehouse_id,
            "document_no": movement.document_no,
            "reel_id": movement.reel_id,
            "from_location_id": movement.from_location_id,
            "to_location_id": movement.to_location_id,
            "reason": "invalid",
            "created_by": movement.created_by,
            "created_at": "2026-01-01T08:00:00Z",
            "updated_at": "2026-01-01T08:00:00Z",
            "status": "cancelled",
            "posted_by": null,
            "posted_at": null,
            "version": 1
        });
        assert!(serde_json::from_value::<ReelLocationMove>(json).is_err());
    }

    #[test]
    fn parent_hierarchy_rejects_cross_scope_missing_and_cycles() {
        let f = fixture();
        let child = WarehouseLocation::new_with_parent(
            f.tenant_id,
            f.organization_id,
            f.warehouse_id,
            &f.rack,
            Some(&f.from),
            "A-01-01",
            "子库位",
            "bin",
            10,
        )
        .unwrap();
        child
            .validate_parent(&[f.from.clone(), child.clone()])
            .unwrap();

        let other_rack = WarehouseRack::new(f.tenant_id, f.organization_id, new_id(), "B").unwrap();
        let other_parent = WarehouseLocation::new(
            f.tenant_id,
            f.organization_id,
            other_rack.warehouse_id,
            &other_rack,
            "B-01",
        )
        .unwrap();
        assert!(WarehouseLocation::new_with_parent(
            f.tenant_id,
            f.organization_id,
            f.warehouse_id,
            &f.rack,
            Some(&other_parent),
            "A-03",
            "跨仓子库位",
            "bin",
            10,
        )
        .is_err());

        let mut missing = child.clone();
        missing.parent_id = Some(new_id());
        assert!(missing
            .validate_parent(std::slice::from_ref(&f.from))
            .is_err());
        let mut cyclic_parent = f.from.clone();
        cyclic_parent.parent_id = Some(child.id);
        assert!(child
            .validate_parent(&[cyclic_parent, child.clone()])
            .is_err());
    }

    #[test]
    fn source_location_mismatch_and_stale_document_version_are_rejected() {
        let f = fixture();
        let mut movement = draft(&f);
        let mut wrong_source = f.reel.clone();
        wrong_source.location_id = Some(f.to.id);
        assert!(movement
            .validate_move_context(&f.from, &f.to, &wrong_source)
            .is_err());
        let before = movement.clone();
        assert!(movement
            .post(
                &f.from,
                &f.to,
                &f.reel,
                before.version + 1,
                new_id(),
                datetime!(2026-01-01 09:00 UTC),
            )
            .is_err());
        assert_eq!(movement, before);
    }

    #[test]
    fn relocation_preserves_stock_and_rejects_inactive_or_wrong_warehouse_locations() {
        let f = fixture();
        let mut reel = f.reel.clone();
        reel.reserved_length = Meters::new(Decimal::from(20), "reserved").unwrap();
        let before = reel.clone();
        reel.relocate_to(&f.to).unwrap();
        assert_eq!(reel.location_id, Some(f.to.id));
        assert_eq!(reel.version, before.version + 1);
        assert_eq!(reel.remaining_length, before.remaining_length);
        assert_eq!(reel.reserved_length, before.reserved_length);
        assert_eq!(reel.remaining_cost_value, before.remaining_cost_value);
        assert_eq!(reel.quality_status, before.quality_status);
        assert_eq!(reel.warehouse_id, before.warehouse_id);

        let mut inactive = f.to.clone();
        inactive.is_active = false;
        assert!(reel.relocate_to(&inactive).is_err());
        let other_rack = WarehouseRack::new(f.tenant_id, f.organization_id, new_id(), "B").unwrap();
        let other = WarehouseLocation::new(
            f.tenant_id,
            f.organization_id,
            other_rack.warehouse_id,
            &other_rack,
            "B-01",
        )
        .unwrap();
        assert!(reel.relocate_to(&other).is_err());
        let mut inactive_rack = f.rack.clone();
        inactive_rack.is_active = false;
        assert!(f.from.validate_rack(&inactive_rack).is_err());
    }

    #[test]
    fn zone_types_are_fixed_and_zone_rack_location_scopes_are_checked() {
        let tenant_id = new_id();
        let organization_id = new_id();
        let warehouse_id = new_id();
        let now = datetime!(2026-01-01 08:00 UTC);
        let zone = WarehouseZone::new(
            tenant_id,
            organization_id,
            warehouse_id,
            " Z-NORMAL ",
            "正常存储区",
            WarehouseZoneType::Normal,
            now,
        )
        .unwrap();
        assert_eq!(zone.code, "Z-NORMAL");
        assert_eq!(zone.version, 1);
        assert_eq!(
            WarehouseZoneType::from_code("in_transit"),
            Some(WarehouseZoneType::InTransit)
        );
        assert!(WarehouseZoneType::from_code("arbitrary").is_none());
        assert!(serde_json::from_value::<WarehouseZoneType>(serde_json::json!("other")).is_err());

        let duplicate = WarehouseZone::new(
            tenant_id,
            organization_id,
            warehouse_id,
            "Z-NORMAL",
            "重复区域",
            WarehouseZoneType::Staging,
            now,
        )
        .unwrap();
        assert!(duplicate
            .ensure_code_unique(std::slice::from_ref(&zone))
            .is_err());
        let rack = WarehouseRack::new_in_zone(
            tenant_id,
            organization_id,
            warehouse_id,
            &zone,
            "A",
            "A 货架",
        )
        .unwrap();
        let location = WarehouseLocation::new_with_parent_in_zone(
            tenant_id,
            organization_id,
            warehouse_id,
            &rack,
            &zone,
            None,
            "A-01",
            "A-01 库位",
            "storage",
            100,
        )
        .unwrap();
        assert_eq!(location.zone_id, Some(zone.id));
        location.validate_zone(&zone).unwrap();

        let mut wrong_scope = zone.clone();
        wrong_scope.warehouse_id = new_id();
        assert!(wrong_scope.validate_rack(&rack).is_err());
        let other_zone = WarehouseZone::new(
            tenant_id,
            organization_id,
            warehouse_id,
            "Z-OTHER",
            "暂存区",
            WarehouseZoneType::Staging,
            now,
        )
        .unwrap();
        let other_rack = WarehouseRack::new_in_zone(
            tenant_id,
            organization_id,
            warehouse_id,
            &other_zone,
            "B",
            "B 货架",
        )
        .unwrap();
        assert!(WarehouseLocation::new_with_parent_in_zone(
            tenant_id,
            organization_id,
            warehouse_id,
            &other_rack,
            &zone,
            None,
            "B-01",
            "跨区库位",
            "storage",
            100,
        )
        .is_err());
        let child = WarehouseLocation::new_with_parent_in_zone(
            tenant_id,
            organization_id,
            warehouse_id,
            &rack,
            &zone,
            Some(&location),
            "A-01-01",
            "子库位",
            "bin",
            10,
        )
        .unwrap();
        let mut cyclic = location.clone();
        cyclic.parent_id = Some(child.id);
        assert!(child.validate_parent(&[cyclic, child.clone()]).is_err());

        let mut inactive = zone.clone();
        inactive.is_active = false;
        assert!(inactive.ensure_active().is_err());
        assert!(WarehouseRack::new_in_zone(
            tenant_id,
            organization_id,
            warehouse_id,
            &inactive,
            "C",
            "停用区域货架",
        )
        .is_err());
    }

    #[test]
    fn zone_updates_require_current_version_and_legacy_locations_allow_null_zone() {
        let now = datetime!(2026-01-01 08:00 UTC);
        let mut zone = WarehouseZone::new(
            new_id(),
            new_id(),
            new_id(),
            "ZONE",
            "区域",
            WarehouseZoneType::Normal,
            now,
        )
        .unwrap();
        let before = zone.clone();
        assert!(zone
            .update("停用", WarehouseZoneType::Returns, false, 2, now)
            .is_err());
        assert_eq!(zone, before);
        zone.update(
            "退货区",
            WarehouseZoneType::Returns,
            false,
            1,
            datetime!(2026-01-01 09:00 UTC),
        )
        .unwrap();
        assert_eq!(zone.version, 2);
        assert!(!zone.is_active);
        assert_eq!(zone.zone_type, WarehouseZoneType::Returns);

        let rack = WarehouseRack::new(new_id(), new_id(), new_id(), "LEGACY").unwrap();
        let location = WarehouseLocation::new(
            rack.tenant_id,
            rack.organization_id,
            rack.warehouse_id,
            &rack,
            "LEGACY-01",
        )
        .unwrap();
        assert_eq!(rack.zone_id, None);
        assert_eq!(location.zone_id, None);
        location.validate_rack(&rack).unwrap();
        location.ensure_zone_active(None).unwrap();
    }

    #[test]
    fn posted_move_round_trips_with_rfc3339_time() {
        let f = fixture();
        let mut movement = draft(&f);
        movement
            .post(
                &f.from,
                &f.to,
                &f.reel,
                movement.version,
                new_id(),
                datetime!(2026-01-01 09:00 UTC),
            )
            .unwrap();
        let json = serde_json::to_string(&movement).unwrap();
        assert!(json.contains("2026-01-01T09:00:00"));
        let restored: ReelLocationMove = serde_json::from_str(&json).unwrap();
        assert_eq!(restored, movement);
    }
}
