//! #57 安全库存、仓库补货策略、采购建议与告警 episode。
//!
//! `min_stock` / `safety_stock` 属于 SKU；仓库 + SKU 只保存补货参数。
//! 库存快照跨库位、盘号、批次和质量状态聚合，但不改写 #56 的余额维度。

use crate::domain::ids::{
    new_id, DocumentId, OrganizationId, PartnerId, SkuId, TenantId, UserId, WarehouseId,
};
use crate::domain::inventory::InventoryBalance;
use crate::domain::master::Sku;
use crate::domain::DomainError;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

// 旧内测数据使用九元素时间数组；读取兼容，写入统一 RFC 3339。
mod rfc3339_compat {
    use serde::de::{self, IgnoredAny, SeqAccess, Visitor};
    use serde::{Deserializer, Serializer};
    use std::fmt;
    use time::format_description::well_known::Rfc3339;
    use time::{Date, OffsetDateTime, UtcOffset};

    pub fn serialize<S>(value: &OffsetDateTime, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        time::serde::rfc3339::serialize(value, serializer)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<OffsetDateTime, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(DateTimeVisitor)
    }

    pub mod option {
        use super::{deserialize as deserialize_timestamp, OffsetDateTime};
        use serde::de::Visitor;
        use serde::{Deserializer, Serializer};
        use std::fmt;

        pub fn serialize<S>(
            value: &Option<OffsetDateTime>,
            serializer: S,
        ) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
        {
            time::serde::rfc3339::option::serialize(value, serializer)
        }

        pub fn deserialize<'de, D>(deserializer: D) -> Result<Option<OffsetDateTime>, D::Error>
        where
            D: Deserializer<'de>,
        {
            deserializer.deserialize_option(OptionVisitor)
        }

        struct OptionVisitor;

        impl<'de> Visitor<'de> for OptionVisitor {
            type Value = Option<OffsetDateTime>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an RFC 3339 timestamp, legacy timestamp tuple, or null")
            }

            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(None)
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(None)
            }

            fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
            where
                D: Deserializer<'de>,
            {
                deserialize_timestamp(deserializer).map(Some)
            }
        }
    }

    struct DateTimeVisitor;

    impl<'de> Visitor<'de> for DateTimeVisitor {
        type Value = OffsetDateTime;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("an RFC 3339 timestamp or legacy nine-element timestamp tuple")
        }

        fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            OffsetDateTime::parse(value, &Rfc3339).map_err(E::custom)
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            let year = seq
                .next_element()?
                .ok_or_else(|| de::Error::missing_field("year"))?;
            let ordinal = seq
                .next_element()?
                .ok_or_else(|| de::Error::missing_field("ordinal"))?;
            let hour = seq
                .next_element()?
                .ok_or_else(|| de::Error::missing_field("hour"))?;
            let minute = seq
                .next_element()?
                .ok_or_else(|| de::Error::missing_field("minute"))?;
            let second = seq
                .next_element()?
                .ok_or_else(|| de::Error::missing_field("second"))?;
            let nanosecond = seq
                .next_element()?
                .ok_or_else(|| de::Error::missing_field("nanosecond"))?;
            let offset_hours = seq
                .next_element()?
                .ok_or_else(|| de::Error::missing_field("offset_hours"))?;
            let offset_minutes = seq
                .next_element()?
                .ok_or_else(|| de::Error::missing_field("offset_minutes"))?;
            let offset_seconds = seq
                .next_element()?
                .ok_or_else(|| de::Error::missing_field("offset_seconds"))?;
            if seq.next_element::<IgnoredAny>()?.is_some() {
                return Err(de::Error::custom(
                    "legacy timestamp tuple must contain 9 items",
                ));
            }
            Date::from_ordinal_date(year, ordinal)
                .and_then(|date| date.with_hms_nano(hour, minute, second, nanosecond))
                .and_then(|datetime| {
                    UtcOffset::from_hms(offset_hours, offset_minutes, offset_seconds)
                        .map(|offset| datetime.assume_offset(offset))
                })
                .map_err(de::Error::custom)
        }
    }
}

fn non_negative(value: Decimal, field: &'static str) -> Result<Decimal, DomainError> {
    if value < Decimal::ZERO {
        return Err(DomainError::Negative { field });
    }
    Ok(value.normalize())
}

fn invariant(message: impl Into<String>) -> DomainError {
    DomainError::BalanceInvariant(message.into())
}

/// 仓储按同一组织、仓库、SKU 返回的规划读模型。
///
/// `balances` 必须包含该仓 + SKU 的全部非在途余额维度（所有库位、盘号、批次和
/// 质量状态），不得预先跨维度扣减。两个 incoming 字段只能包含当前有效供应：
/// 调拨目的仓为本仓、状态可收货且未收/未差异核销；采购订单已确认或部分收货、
/// 未完成/关闭/取消。仓储契约负责过滤有效性，服务负责聚合和计算。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StockPlanningInput {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub warehouse_id: WarehouseId,
    pub sku_id: SkuId,
    pub balances: Vec<InventoryBalance>,
    pub in_transit_transfer: Decimal,
    pub purchase_open: Decimal,
}

/// 仓库 + SKU 补货参数。安全库存和最低库存由 [`Sku`] 提供。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StockPolicy {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub warehouse_id: WarehouseId,
    pub sku_id: SkuId,
    pub target_stock: Decimal,
    pub min_order_qty: Decimal,
    pub order_multiple: Decimal,
    pub lead_time_days: u32,
    pub enabled: bool,
    /// 乐观锁版本；创建为 1，策略变更后递增。
    pub version: i64,
}

impl StockPolicy {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        tenant_id: TenantId,
        organization_id: OrganizationId,
        warehouse_id: WarehouseId,
        sku_id: SkuId,
        target_stock: Decimal,
        min_order_qty: Decimal,
        order_multiple: Decimal,
        lead_time_days: u32,
        enabled: bool,
        version: i64,
    ) -> Result<Self, DomainError> {
        let policy = Self {
            tenant_id,
            organization_id,
            warehouse_id,
            sku_id,
            target_stock: non_negative(target_stock, "target_stock")?,
            min_order_qty: non_negative(min_order_qty, "min_order_qty")?,
            order_multiple: non_negative(order_multiple, "order_multiple")?,
            lead_time_days,
            enabled,
            version,
        };
        policy.validate()?;
        Ok(policy)
    }

    pub fn validate(&self) -> Result<(), DomainError> {
        non_negative(self.target_stock, "target_stock")?;
        non_negative(self.min_order_qty, "min_order_qty")?;
        non_negative(self.order_multiple, "order_multiple")?;
        if self.order_multiple.is_zero() {
            return Err(DomainError::NotPositive {
                field: "order_multiple",
            });
        }
        if self.version <= 0 {
            return Err(invariant("仓库补货策略版本必须大于 0"));
        }
        Ok(())
    }

    /// 可用量 = 在库 - 预留 - 冻结；质量冻结已含在冻结中，不重复扣减。
    pub fn available(&self, snapshot: &StockSnapshot) -> Result<Decimal, DomainError> {
        snapshot.available()
    }

    fn ensure_sku(&self, sku: &Sku, snapshot: &StockSnapshot) -> Result<(), DomainError> {
        if self.tenant_id != sku.tenant_id || self.sku_id != sku.id {
            return Err(invariant("补货策略与 SKU 不属于同一租户/商品"));
        }
        if snapshot.unit != sku.base_unit_code {
            return Err(invariant("库存快照单位与 SKU 基本单位不一致"));
        }
        Ok(())
    }

    /// 按 SKU 安全库存判断是否触发；等号触发，仅严格大于才恢复。
    pub fn safety_stock_reached(
        &self,
        sku: &Sku,
        snapshot: &StockSnapshot,
    ) -> Result<bool, DomainError> {
        self.validate()?;
        self.ensure_sku(sku, snapshot)?;
        let available = snapshot.available()?;
        Ok(available <= sku.safety_stock)
    }

    /// 汇总全部余额维度后计算补货评估。shortage = 0 时建议量严格为 0。
    pub fn assess(
        &self,
        sku: &Sku,
        snapshot: &StockSnapshot,
    ) -> Result<StockAssessment, DomainError> {
        self.validate()?;
        self.ensure_sku(sku, snapshot)?;
        let available = snapshot.available()?;
        let incoming = snapshot.in_transit_transfer + snapshot.purchase_open;
        let raw = (self.target_stock - available - incoming).max(Decimal::ZERO);
        let shortage = raw.max(Decimal::ZERO);
        let suggested_qty = if shortage.is_zero() {
            Decimal::ZERO
        } else {
            let required = shortage.max(self.min_order_qty);
            ((required / self.order_multiple).ceil() * self.order_multiple).normalize()
        };
        Ok(StockAssessment {
            policy_version: self.version,
            target_stock: self.target_stock,
            min_stock: sku.min_stock,
            safety_stock: sku.safety_stock,
            lead_time_days: self.lead_time_days,
            available,
            incoming,
            raw,
            shortage,
            suggested_qty,
            safety_stock_reached: available <= sku.safety_stock,
        })
    }

    /// 用当前库存快照刷新告警。持续/确认期间保留 episode，恢复后新 breach 递增。
    pub fn refresh(
        &self,
        sku: &Sku,
        current: Option<&StockAlert>,
        snapshot: StockSnapshot,
        next_episode_no: i64,
    ) -> Result<StockRefreshDecision, DomainError> {
        self.validate()?;
        self.ensure_sku(sku, &snapshot)?;
        snapshot.validate()?;
        if let Some(alert) = current {
            alert.validate()?;
            if alert.tenant_id != self.tenant_id
                || alert.organization_id != self.organization_id
                || alert.warehouse_id != self.warehouse_id
                || alert.sku_id != self.sku_id
                || alert.alert_type != StockAlertType::SafetyStock
            {
                return Err(invariant("告警与补货策略的库存维度不一致"));
            }
            if snapshot.as_of < alert.inventory_snapshot.as_of {
                return Err(invariant("库存快照时间不能早于现有告警证据时间"));
            }
            if snapshot.unit != alert.inventory_snapshot.unit {
                return Err(invariant("库存快照单位与现有告警不一致"));
            }
            if alert.policy_version > self.version {
                return Err(invariant("补货策略版本高于待刷新版本"));
            }
        }

        let reached = self.safety_stock_reached(sku, &snapshot)?;
        match (current, reached) {
            (None, false)
            | (
                Some(StockAlert {
                    status: StockAlertStatus::Resolved,
                    ..
                }),
                false,
            ) => Ok(StockRefreshDecision::NoAlert),
            (None, true)
            | (
                Some(StockAlert {
                    status: StockAlertStatus::Resolved,
                    ..
                }),
                true,
            ) => {
                if next_episode_no <= 0 {
                    return Err(invariant("告警 episode 编号必须大于 0"));
                }
                if let Some(previous) = current {
                    if next_episode_no <= previous.episode_no {
                        return Err(invariant("新告警 episode 编号必须递增"));
                    }
                }
                let alert = StockAlert {
                    id: new_id(),
                    tenant_id: self.tenant_id,
                    organization_id: self.organization_id,
                    warehouse_id: self.warehouse_id,
                    sku_id: self.sku_id,
                    alert_type: StockAlertType::SafetyStock,
                    status: StockAlertStatus::Open,
                    episode_no: next_episode_no,
                    policy_version: self.version,
                    threshold_stock: sku.safety_stock,
                    first_detected_at: snapshot.as_of,
                    last_detected_at: snapshot.as_of,
                    resolved_at: None,
                    inventory_snapshot: snapshot,
                    acknowledged_at: None,
                    acknowledged_by: None,
                };
                alert.validate()?;
                Ok(StockRefreshDecision::NewEpisode { alert })
            }
            (
                Some(StockAlert {
                    status: StockAlertStatus::Open,
                    ..
                }),
                true,
            ) => {
                let mut alert = current.expect("matched open alert").clone();
                alert.last_detected_at = snapshot.as_of;
                alert.inventory_snapshot = snapshot;
                alert.policy_version = self.version;
                alert.threshold_stock = sku.safety_stock;
                alert.validate()?;
                Ok(StockRefreshDecision::Continued { alert })
            }
            (
                Some(StockAlert {
                    status: StockAlertStatus::Acknowledged,
                    ..
                }),
                true,
            ) => {
                let mut alert = current.expect("matched acknowledged alert").clone();
                alert.last_detected_at = snapshot.as_of;
                alert.inventory_snapshot = snapshot;
                alert.policy_version = self.version;
                alert.threshold_stock = sku.safety_stock;
                alert.validate()?;
                Ok(StockRefreshDecision::Acknowledged { alert })
            }
            (
                Some(StockAlert {
                    status: StockAlertStatus::Open | StockAlertStatus::Acknowledged,
                    ..
                }),
                false,
            ) => {
                let mut alert = current.expect("matched active alert").clone();
                alert.status = StockAlertStatus::Resolved;
                alert.inventory_snapshot = snapshot.clone();
                alert.policy_version = self.version;
                alert.threshold_stock = sku.safety_stock;
                alert.resolved_at = Some(snapshot.as_of);
                // last_detected_at 保留最后一次 breach；恢复快照和 resolved_at 是证据。
                alert.validate()?;
                Ok(StockRefreshDecision::Resolved { alert })
            }
        }
    }
}

/// 一次补货计算的全部证据，供列表、告警和采购申请草稿复用。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StockAssessment {
    pub policy_version: i64,
    pub target_stock: Decimal,
    pub min_stock: Decimal,
    pub safety_stock: Decimal,
    pub lead_time_days: u32,
    pub available: Decimal,
    pub incoming: Decimal,
    pub raw: Decimal,
    pub shortage: Decimal,
    pub suggested_qty: Decimal,
    pub safety_stock_reached: bool,
}

/// 跨 location 聚合后的库存投影。quality_blocked 仅展示，不参与第二次扣减。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StockSnapshot {
    pub on_hand: Decimal,
    pub reserved: Decimal,
    /// 全部冻结量，必须包含 quality_blocked。
    pub blocked: Decimal,
    /// blocked 的待检/质量冻结子集，仅用于展示。
    pub quality_blocked: Decimal,
    pub in_transit_transfer: Decimal,
    pub purchase_open: Decimal,
    #[serde(with = "rfc3339_compat")]
    pub as_of: OffsetDateTime,
    pub unit: String,
}

impl StockSnapshot {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        on_hand: Decimal,
        reserved: Decimal,
        blocked: Decimal,
        quality_blocked: Decimal,
        in_transit_transfer: Decimal,
        purchase_open: Decimal,
        as_of: OffsetDateTime,
        unit: impl Into<String>,
    ) -> Result<Self, DomainError> {
        let snapshot = Self {
            on_hand: non_negative(on_hand, "on_hand")?,
            reserved: non_negative(reserved, "reserved")?,
            blocked: non_negative(blocked, "blocked")?,
            quality_blocked: non_negative(quality_blocked, "quality_blocked")?,
            in_transit_transfer: non_negative(in_transit_transfer, "in_transit_transfer")?,
            purchase_open: non_negative(purchase_open, "purchase_open")?,
            as_of,
            unit: unit.into().trim().to_string(),
        };
        snapshot.validate()?;
        Ok(snapshot)
    }

    /// 汇总同一租户/组织/仓库/SKU 的所有非在途余额维度；在途桶由有效供应字段单独提供。
    pub fn from_planning_input(
        input: &StockPlanningInput,
        sku: &Sku,
        as_of: OffsetDateTime,
    ) -> Result<Self, DomainError> {
        if input.tenant_id != sku.tenant_id || input.sku_id != sku.id {
            return Err(invariant("规划读模型与 SKU 不属于同一租户/商品"));
        }
        let mut on_hand = Decimal::ZERO;
        let mut reserved = Decimal::ZERO;
        let mut blocked = Decimal::ZERO;
        let mut quality_blocked = Decimal::ZERO;
        for balance in &input.balances {
            let key = &balance.key;
            if key.tenant_id != input.tenant_id
                || key.organization_id != input.organization_id
                || key.warehouse_id != input.warehouse_id
                || key.sku_id != input.sku_id
                || key.is_in_transit()
            {
                continue;
            }
            balance.check()?;
            on_hand += balance.on_hand;
            reserved += balance.reserved;
            blocked += balance.blocked;
            if key.quality_status != "released" {
                quality_blocked += balance.blocked;
            }
        }
        Self::new(
            on_hand,
            reserved,
            blocked,
            quality_blocked,
            input.in_transit_transfer,
            input.purchase_open,
            as_of,
            sku.base_unit_code.clone(),
        )
    }

    pub fn validate(&self) -> Result<(), DomainError> {
        non_negative(self.on_hand, "on_hand")?;
        non_negative(self.reserved, "reserved")?;
        non_negative(self.blocked, "blocked")?;
        non_negative(self.quality_blocked, "quality_blocked")?;
        non_negative(self.in_transit_transfer, "in_transit_transfer")?;
        non_negative(self.purchase_open, "purchase_open")?;
        if self.unit.trim().is_empty() {
            return Err(invariant("库存快照单位不能为空"));
        }
        if self.reserved + self.blocked > self.on_hand {
            return Err(invariant("预留与冻结数量之和不能超过在库数量"));
        }
        if self.quality_blocked > self.blocked {
            return Err(invariant("质量冻结数量必须包含在冻结数量中"));
        }
        Ok(())
    }

    pub fn available(&self) -> Result<Decimal, DomainError> {
        self.validate()?;
        Ok((self.on_hand - self.reserved - self.blocked).normalize())
    }

    pub fn incoming(&self) -> Decimal {
        self.in_transit_transfer + self.purchase_open
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StockAlertType {
    SafetyStock,
}

impl StockAlertType {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::SafetyStock => "safety_stock",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "safety_stock" => Some(Self::SafetyStock),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StockAlertStatus {
    Open,
    Acknowledged,
    Resolved,
}

impl StockAlertStatus {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Acknowledged => "acknowledged",
            Self::Resolved => "resolved",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "open" => Some(Self::Open),
            "acknowledged" => Some(Self::Acknowledged),
            "resolved" => Some(Self::Resolved),
            _ => None,
        }
    }
}

/// 一次安全库存告警 episode；恢复证据保存在 inventory_snapshot / resolved_at。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StockAlert {
    pub id: DocumentId,
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub warehouse_id: WarehouseId,
    pub sku_id: SkuId,
    pub alert_type: StockAlertType,
    pub status: StockAlertStatus,
    pub episode_no: i64,
    pub policy_version: i64,
    /// 触发/恢复判定使用的 SKU 安全库存快照。
    pub threshold_stock: Decimal,
    #[serde(with = "rfc3339_compat")]
    pub first_detected_at: OffsetDateTime,
    #[serde(with = "rfc3339_compat")]
    pub last_detected_at: OffsetDateTime,
    #[serde(default, with = "rfc3339_compat::option")]
    pub resolved_at: Option<OffsetDateTime>,
    pub inventory_snapshot: StockSnapshot,
    #[serde(default, with = "rfc3339_compat::option")]
    pub acknowledged_at: Option<OffsetDateTime>,
    pub acknowledged_by: Option<UserId>,
}

impl StockAlert {
    pub fn validate(&self) -> Result<(), DomainError> {
        self.inventory_snapshot.validate()?;
        non_negative(self.threshold_stock, "threshold_stock")?;
        if self.alert_type != StockAlertType::SafetyStock {
            return Err(invariant("只支持安全库存告警"));
        }
        if self.episode_no <= 0 {
            return Err(invariant("告警 episode 编号必须大于 0"));
        }
        if self.policy_version <= 0 {
            return Err(invariant("告警策略版本必须大于 0"));
        }
        if self.last_detected_at < self.first_detected_at {
            return Err(invariant("告警最后检测时间不能早于首次检测时间"));
        }
        match self.status {
            StockAlertStatus::Open | StockAlertStatus::Acknowledged => {
                if self.resolved_at.is_some() {
                    return Err(invariant("未恢复告警不能包含恢复时间"));
                }
                if self.inventory_snapshot.available()? > self.threshold_stock {
                    return Err(invariant("活动告警快照必须达到安全库存阈值"));
                }
            }
            StockAlertStatus::Resolved => {
                if self.resolved_at != Some(self.inventory_snapshot.as_of) {
                    return Err(invariant("恢复时间必须与恢复证据快照时间一致"));
                }
                if self
                    .resolved_at
                    .is_some_and(|at| at < self.last_detected_at)
                {
                    return Err(invariant("恢复时间不能早于最后检测时间"));
                }
                if self.inventory_snapshot.available()? <= self.threshold_stock {
                    return Err(invariant("恢复证据必须严格高于安全库存阈值"));
                }
            }
        }
        match self.status {
            StockAlertStatus::Open => {
                if self.acknowledged_at.is_some() || self.acknowledged_by.is_some() {
                    return Err(invariant("未确认告警不能包含确认信息"));
                }
            }
            StockAlertStatus::Acknowledged => {
                if self.acknowledged_at.is_none() || self.acknowledged_by.is_none() {
                    return Err(invariant("已确认告警必须包含确认人和确认时间"));
                }
                if self
                    .acknowledged_at
                    .is_some_and(|at| at < self.first_detected_at)
                {
                    return Err(invariant("确认时间不能早于首次检测时间"));
                }
            }
            StockAlertStatus::Resolved => {
                if self.acknowledged_at.is_some() != self.acknowledged_by.is_some() {
                    return Err(invariant("确认人和确认时间必须同时存在或同时为空"));
                }
                if self
                    .acknowledged_at
                    .is_some_and(|at| at < self.first_detected_at)
                {
                    return Err(invariant("确认时间不能早于首次检测时间"));
                }
            }
        }
        Ok(())
    }

    /// episode + policy_version CAS；只改变告警元数据，不改变库存快照或库存。
    pub fn acknowledge(
        &mut self,
        expected_episode_no: i64,
        expected_policy_version: i64,
        acknowledged_by: UserId,
        acknowledged_at: OffsetDateTime,
    ) -> Result<(), DomainError> {
        self.validate()?;
        if self.episode_no != expected_episode_no {
            return Err(invariant("告警 episode 已变化，确认 CAS 失败"));
        }
        if self.policy_version != expected_policy_version {
            return Err(invariant("告警策略版本已变化，确认 CAS 失败"));
        }
        if self.status != StockAlertStatus::Open {
            return Err(invariant("只有 open 告警可以确认"));
        }
        if acknowledged_at < self.last_detected_at {
            return Err(invariant("确认时间不能早于最后检测时间"));
        }
        self.status = StockAlertStatus::Acknowledged;
        self.acknowledged_at = Some(acknowledged_at);
        self.acknowledged_by = Some(acknowledged_by);
        self.validate()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum StockRefreshDecision {
    Continued { alert: StockAlert },
    Resolved { alert: StockAlert },
    NewEpisode { alert: StockAlert },
    Acknowledged { alert: StockAlert },
    NoAlert,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PurchaseSuggestionStatus {
    Open,
    Converted,
    Dismissed,
}

impl PurchaseSuggestionStatus {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Converted => "converted",
            Self::Dismissed => "dismissed",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "open" => Some(Self::Open),
            "converted" => Some(Self::Converted),
            "dismissed" => Some(Self::Dismissed),
            _ => None,
        }
    }
}

/// 采购申请建议；不是采购订单，也不会自动发送给供应商。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PurchaseSuggestion {
    pub id: DocumentId,
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub warehouse_id: WarehouseId,
    pub sku_id: SkuId,
    pub assessment: StockAssessment,
    pub inventory_snapshot: StockSnapshot,
    pub status: PurchaseSuggestionStatus,
    pub draft_id: Option<DocumentId>,
    #[serde(with = "rfc3339_compat")]
    pub generated_at: OffsetDateTime,
    #[serde(with = "rfc3339_compat")]
    pub updated_at: OffsetDateTime,
    pub version: i64,
}

impl PurchaseSuggestion {
    pub fn new(
        policy: &StockPolicy,
        assessment: StockAssessment,
        inventory_snapshot: StockSnapshot,
        generated_at: OffsetDateTime,
    ) -> Result<Self, DomainError> {
        if assessment.suggested_qty <= Decimal::ZERO {
            return Err(invariant("零建议量不能生成采购建议"));
        }
        if assessment.policy_version != policy.version {
            return Err(invariant("采购建议策略版本不匹配"));
        }
        let suggestion = Self {
            id: new_id(),
            tenant_id: policy.tenant_id,
            organization_id: policy.organization_id,
            warehouse_id: policy.warehouse_id,
            sku_id: policy.sku_id,
            assessment,
            inventory_snapshot,
            status: PurchaseSuggestionStatus::Open,
            draft_id: None,
            generated_at,
            updated_at: generated_at,
            version: 1,
        };
        suggestion.validate()?;
        Ok(suggestion)
    }

    pub fn validate(&self) -> Result<(), DomainError> {
        self.inventory_snapshot.validate()?;
        if self.assessment.suggested_qty <= Decimal::ZERO {
            return Err(invariant("采购建议数量必须大于 0"));
        }
        if self.version <= 0 {
            return Err(invariant("采购建议版本必须大于 0"));
        }
        if self.updated_at < self.generated_at {
            return Err(invariant("采购建议更新时间不能早于生成时间"));
        }
        if (self.status == PurchaseSuggestionStatus::Converted) != self.draft_id.is_some() {
            return Err(invariant("采购建议草稿关联与状态不一致"));
        }
        Ok(())
    }

    fn ensure_update_time(&self, updated_at: OffsetDateTime) -> Result<(), DomainError> {
        if updated_at < self.updated_at {
            return Err(invariant("采购建议更新时间不能早于当前更新时间"));
        }
        Ok(())
    }

    pub fn refresh_open(
        &mut self,
        assessment: StockAssessment,
        inventory_snapshot: StockSnapshot,
        updated_at: OffsetDateTime,
    ) -> Result<(), DomainError> {
        if self.status != PurchaseSuggestionStatus::Open {
            return Err(invariant("只有 open 采购建议可以刷新"));
        }
        if assessment.suggested_qty <= Decimal::ZERO {
            return Err(invariant("采购建议刷新数量必须大于 0"));
        }
        self.ensure_update_time(updated_at)?;
        self.assessment = assessment;
        self.inventory_snapshot = inventory_snapshot;
        self.updated_at = updated_at;
        self.version += 1;
        self.validate()
    }

    pub fn dismiss(&mut self, updated_at: OffsetDateTime) -> Result<(), DomainError> {
        if self.status != PurchaseSuggestionStatus::Open {
            return Err(invariant("只有 open 采购建议可以关闭"));
        }
        self.ensure_update_time(updated_at)?;
        self.status = PurchaseSuggestionStatus::Dismissed;
        self.updated_at = updated_at;
        self.version += 1;
        self.validate()
    }

    pub fn mark_converted(
        &mut self,
        draft_id: DocumentId,
        converted_at: OffsetDateTime,
    ) -> Result<(), DomainError> {
        if self.status != PurchaseSuggestionStatus::Open || self.draft_id.is_some() {
            return Err(invariant("采购建议已转换或已关闭"));
        }
        self.ensure_update_time(converted_at)?;
        self.status = PurchaseSuggestionStatus::Converted;
        self.draft_id = Some(draft_id);
        self.updated_at = converted_at;
        self.version += 1;
        self.validate()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PurchaseRequestDraftStatus {
    Draft,
    Cancelled,
}

impl PurchaseRequestDraftStatus {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "draft" => Some(Self::Draft),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }
}

/// 采购申请草稿。转换服务不得创建 purchase_order、确认订单或发送供应商消息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PurchaseRequestDraft {
    pub id: DocumentId,
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub document_no: String,
    pub source_suggestion_id: DocumentId,
    pub line_no: i32,
    pub warehouse_id: WarehouseId,
    pub sku_id: SkuId,
    pub quantity: Decimal,
    pub unit: String,
    pub supplier_id: Option<PartnerId>,
    pub need_by_date: Option<String>,
    pub note: Option<String>,
    pub status: PurchaseRequestDraftStatus,
    #[serde(with = "rfc3339_compat")]
    pub created_at: OffsetDateTime,
    #[serde(with = "rfc3339_compat")]
    pub updated_at: OffsetDateTime,
    pub version: i64,
}

impl PurchaseRequestDraft {
    pub fn from_suggestion(
        suggestion: &PurchaseSuggestion,
        document_no: String,
        supplier_id: Option<PartnerId>,
        note: Option<String>,
        created_at: OffsetDateTime,
    ) -> Result<Self, DomainError> {
        suggestion.validate()?;
        if suggestion.status != PurchaseSuggestionStatus::Open || suggestion.draft_id.is_some() {
            return Err(invariant("只有未转换的 open 建议可以生成采购申请草稿"));
        }
        if document_no.trim().is_empty() {
            return Err(invariant("采购申请草稿单号不能为空"));
        }
        if created_at < suggestion.updated_at {
            return Err(invariant("采购申请草稿创建时间不能早于建议更新时间"));
        }
        let need_by_date = Some(
            (suggestion.inventory_snapshot.as_of.date()
                + time::Duration::days(i64::from(suggestion.assessment.lead_time_days)))
            .to_string(),
        );
        let draft = Self {
            id: new_id(),
            tenant_id: suggestion.tenant_id,
            organization_id: suggestion.organization_id,
            document_no: document_no.trim().to_string(),
            source_suggestion_id: suggestion.id,
            line_no: 1,
            warehouse_id: suggestion.warehouse_id,
            sku_id: suggestion.sku_id,
            quantity: suggestion.assessment.suggested_qty,
            unit: suggestion.inventory_snapshot.unit.clone(),
            supplier_id,
            need_by_date,
            note: note
                .map(|value| value.trim().to_string())
                .filter(|v| !v.is_empty()),
            status: PurchaseRequestDraftStatus::Draft,
            created_at,
            updated_at: created_at,
            version: 1,
        };
        draft.validate()?;
        Ok(draft)
    }

    pub fn validate(&self) -> Result<(), DomainError> {
        if self.document_no.trim().is_empty() || self.line_no != 1 {
            return Err(invariant("采购申请草稿单号或行号无效"));
        }
        if self.quantity <= Decimal::ZERO || self.unit.trim().is_empty() {
            return Err(invariant("采购申请草稿数量和单位必须有效"));
        }
        if self.version <= 0 || self.updated_at < self.created_at {
            return Err(invariant("采购申请草稿版本或时间无效"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::inventory::BalanceKey;
    use crate::domain::location::WarehouseLocationId;

    fn at(second: i64) -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(1_767_225_600 + second).unwrap()
    }

    fn sku(min: i64, safety: i64) -> Sku {
        Sku::new_with_stock_levels(
            new_id(),
            "SKU-1",
            "测试商品",
            false,
            Decimal::from(min),
            Decimal::from(safety),
        )
        .unwrap()
    }

    fn policy(sku: &Sku, target: i64, min_order: i64, multiple: i64) -> StockPolicy {
        StockPolicy::new(
            sku.tenant_id,
            new_id(),
            new_id(),
            sku.id,
            Decimal::from(target),
            Decimal::from(min_order),
            Decimal::from(multiple),
            7,
            true,
            1,
        )
        .unwrap()
    }

    fn snapshot(
        on_hand: i64,
        reserved: i64,
        blocked: i64,
        quality_blocked: i64,
        in_transit: i64,
        purchase_open: i64,
        second: i64,
    ) -> StockSnapshot {
        StockSnapshot::new(
            Decimal::from(on_hand),
            Decimal::from(reserved),
            Decimal::from(blocked),
            Decimal::from(quality_blocked),
            Decimal::from(in_transit),
            Decimal::from(purchase_open),
            at(second),
            "pcs",
        )
        .unwrap()
    }

    fn opened_alert(policy: &StockPolicy, sku: &Sku, snapshot: StockSnapshot) -> StockAlert {
        match policy.refresh(sku, None, snapshot, 1).unwrap() {
            StockRefreshDecision::NewEpisode { alert } => alert,
            other => panic!("expected new episode, got {other:?}"),
        }
    }

    fn balance(
        policy: &StockPolicy,
        location: Option<WarehouseLocationId>,
        quality: &str,
        on_hand: i64,
        reserved: i64,
        blocked: i64,
    ) -> InventoryBalance {
        InventoryBalance {
            key: BalanceKey {
                tenant_id: policy.tenant_id,
                organization_id: policy.organization_id,
                warehouse_id: policy.warehouse_id,
                location_id: location,
                sku_id: policy.sku_id,
                reel_id: None,
                lot_code: None,
                quality_status: quality.into(),
            },
            on_hand: Decimal::from(on_hand),
            reserved: Decimal::from(reserved),
            blocked: Decimal::from(blocked),
            version: 1,
        }
    }

    #[test]
    fn timestamps_serialize_as_rfc3339_and_read_legacy_tuples() {
        let sku = sku(0, 10);
        let policy = policy(&sku, 20, 1, 1);
        let snapshot = snapshot(10, 0, 0, 0, 0, 0, 0);
        let value = serde_json::to_value(&snapshot).unwrap();
        assert!(value["as_of"].is_string());
        assert_eq!(
            serde_json::from_value::<StockSnapshot>(value.clone()).unwrap(),
            snapshot
        );

        let mut legacy = value;
        legacy["as_of"] = serde_json::json!([2026, 1, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(
            serde_json::from_value::<StockSnapshot>(legacy).unwrap(),
            snapshot
        );

        let mut alert = opened_alert(&policy, &sku, snapshot);
        alert.acknowledge(1, 1, new_id(), at(1)).unwrap();
        let value = serde_json::to_value(&alert).unwrap();
        assert!(value["acknowledged_at"].is_string());
        assert_eq!(
            serde_json::from_value::<StockAlert>(value.clone()).unwrap(),
            alert
        );

        let mut legacy = value;
        legacy["acknowledged_at"] = serde_json::json!([2026, 1, 0, 0, 1, 0, 0, 0, 0]);
        assert_eq!(serde_json::from_value::<StockAlert>(legacy).unwrap(), alert);
    }

    #[test]
    fn validates_policy_and_snapshot_input_contract() {
        let sku = sku(0, 10);
        let mut invalid = policy(&sku, 20, 0, 1);
        invalid.target_stock = Decimal::from(-1);
        assert!(invalid.validate().is_err());
        let mut invalid = policy(&sku, 20, 0, 1);
        invalid.order_multiple = Decimal::ZERO;
        assert!(invalid.validate().is_err());

        let valid_args = |negative_field: usize| {
            let mut values = [0_i64; 6];
            values[negative_field] = -1;
            StockSnapshot::new(
                Decimal::from(values[0]),
                Decimal::from(values[1]),
                Decimal::from(values[2]),
                Decimal::from(values[3]),
                Decimal::from(values[4]),
                Decimal::from(values[5]),
                at(0),
                "pcs",
            )
        };
        for field in 0..6 {
            assert!(valid_args(field).is_err());
        }
        assert!(snapshot(0, 0, 0, 0, 0, 0, 0).unit == "pcs");
    }

    #[test]
    fn aggregation_crosses_locations_but_ignores_transit_and_other_dimensions() {
        let sku = sku(0, 10);
        let policy = policy(&sku, 100, 0, 1);
        let mut balances = vec![
            balance(&policy, None, "released", 20, 2, 1),
            balance(&policy, Some(new_id()), "pending", 10, 0, 4),
            balance(&policy, Some(new_id()), "released", 5, 0, 0),
        ];
        let mut transit = balance(&policy, None, "released", 999, 0, 0);
        transit.key = BalanceKey::in_transit(
            policy.tenant_id,
            policy.organization_id,
            policy.sku_id,
            None,
            None,
            "released".into(),
        );
        balances.push(transit);
        let mut other_sku = balance(&policy, None, "released", 999, 0, 0);
        other_sku.key.sku_id = new_id();
        balances.push(other_sku);
        let input = StockPlanningInput {
            tenant_id: policy.tenant_id,
            organization_id: policy.organization_id,
            warehouse_id: policy.warehouse_id,
            sku_id: policy.sku_id,
            balances,
            in_transit_transfer: Decimal::from(3),
            purchase_open: Decimal::from(4),
        };
        let snap = StockSnapshot::from_planning_input(&input, &sku, at(1)).unwrap();
        assert_eq!(snap.on_hand, Decimal::from(35));
        assert_eq!(snap.reserved, Decimal::from(2));
        assert_eq!(snap.blocked, Decimal::from(5));
        assert_eq!(snap.quality_blocked, Decimal::from(4));
        assert_eq!(snap.available().unwrap(), Decimal::from(28));
        assert_eq!(snap.incoming(), Decimal::from(7));
    }

    #[test]
    fn safety_stock_equality_triggers_but_one_unit_above_does_not() {
        let sku = sku(0, 10);
        let policy = policy(&sku, 20, 0, 1);
        assert!(policy
            .safety_stock_reached(&sku, &snapshot(10, 0, 0, 0, 0, 0, 0))
            .unwrap());
        assert!(!policy
            .safety_stock_reached(&sku, &snapshot(11, 0, 0, 0, 0, 0, 0))
            .unwrap());
        assert_eq!(
            policy
                .assess(&sku, &snapshot(10, 0, 0, 0, 0, 0, 0))
                .unwrap()
                .suggested_qty,
            Decimal::from(10)
        );
    }

    #[test]
    fn zero_inventory_triggers_even_when_safety_stock_is_zero() {
        let sku = sku(0, 0);
        let policy = policy(&sku, 10, 0, 1);
        let empty = snapshot(0, 0, 0, 0, 0, 0, 0);
        assert!(policy.safety_stock_reached(&sku, &empty).unwrap());
        assert_eq!(
            policy.assess(&sku, &empty).unwrap().suggested_qty,
            Decimal::from(10)
        );
    }

    #[test]
    fn quality_blocked_is_not_deducted_twice_or_counted_as_supply() {
        let sku = sku(0, 5);
        let policy = policy(&sku, 25, 0, 1);
        let stock = snapshot(20, 2, 5, 5, 3, 4, 0);
        let assessment = policy.assess(&sku, &stock).unwrap();
        assert_eq!(policy.available(&stock).unwrap(), Decimal::from(13));
        assert_eq!(assessment.available, Decimal::from(13));
        assert_eq!(assessment.incoming, Decimal::from(7));
        assert_eq!(assessment.raw, Decimal::from(5));
        assert_eq!(assessment.shortage, Decimal::from(5));
        assert_eq!(assessment.suggested_qty, Decimal::from(5));
    }

    #[test]
    fn suggestion_uses_valid_incoming_then_rounds_minimum_and_multiple_up() {
        let sku = sku(6, 5);
        let policy = policy(&sku, 17, 10, 4);
        let assessment = policy.assess(&sku, &snapshot(0, 0, 0, 0, 3, 2, 0)).unwrap();
        assert_eq!(assessment.available, Decimal::ZERO);
        assert_eq!(assessment.incoming, Decimal::from(5));
        assert!(assessment.safety_stock_reached);
        assert_eq!(assessment.raw, Decimal::from(12));
        assert_eq!(assessment.shortage, Decimal::from(12));
        assert_eq!(assessment.suggested_qty, Decimal::from(12));
        assert_eq!(
            policy
                .assess(&sku, &snapshot(0, 0, 0, 0, 0, 0, 0))
                .unwrap()
                .suggested_qty,
            Decimal::from(20)
        );
        assert_eq!(
            policy
                .assess(&sku, &snapshot(17, 0, 0, 0, 3, 2, 0))
                .unwrap()
                .suggested_qty,
            Decimal::ZERO
        );
    }

    #[test]
    fn refresh_continues_at_equality_and_resolves_only_above_safety() {
        let sku = sku(0, 10);
        let policy = policy(&sku, 20, 0, 1);
        let first = opened_alert(&policy, &sku, snapshot(10, 0, 0, 0, 0, 0, 1));
        let continued = match policy
            .refresh(&sku, Some(&first), snapshot(9, 0, 0, 0, 0, 0, 2), 2)
            .unwrap()
        {
            StockRefreshDecision::Continued { alert } => alert,
            other => panic!("expected continued alert, got {other:?}"),
        };
        assert_eq!(continued.episode_no, 1);
        assert_eq!(continued.first_detected_at, at(1));
        let equal = match policy
            .refresh(&sku, Some(&continued), snapshot(10, 0, 0, 0, 0, 0, 3), 2)
            .unwrap()
        {
            StockRefreshDecision::Continued { alert } => alert,
            other => panic!("expected continued alert, got {other:?}"),
        };
        assert_eq!(equal.episode_no, 1);
        assert_eq!(equal.first_detected_at, at(1));
        let resolved = match policy
            .refresh(&sku, Some(&equal), snapshot(11, 0, 0, 0, 0, 0, 4), 2)
            .unwrap()
        {
            StockRefreshDecision::Resolved { alert } => alert,
            other => panic!("expected resolved alert, got {other:?}"),
        };
        assert_eq!(resolved.status, StockAlertStatus::Resolved);
        assert_eq!(resolved.last_detected_at, at(3));
        assert_eq!(resolved.inventory_snapshot.as_of, at(4));
        assert_eq!(resolved.resolved_at, Some(at(4)));
    }

    #[test]
    fn resolved_alert_reopens_as_a_new_episode_with_an_increasing_number() {
        let sku = sku(0, 10);
        let policy = policy(&sku, 20, 0, 1);
        let first = opened_alert(&policy, &sku, snapshot(5, 0, 0, 0, 0, 0, 1));
        let resolved = match policy
            .refresh(&sku, Some(&first), snapshot(11, 0, 0, 0, 0, 0, 2), 2)
            .unwrap()
        {
            StockRefreshDecision::Resolved { alert } => alert,
            other => panic!("expected resolved alert, got {other:?}"),
        };
        assert!(policy
            .refresh(&sku, Some(&resolved), snapshot(10, 0, 0, 0, 0, 0, 1), 2)
            .is_err());
        for invalid_episode in [0, 1] {
            assert!(policy
                .refresh(
                    &sku,
                    Some(&resolved),
                    snapshot(10, 0, 0, 0, 0, 0, 3),
                    invalid_episode,
                )
                .is_err());
        }
        let reopened = match policy
            .refresh(&sku, Some(&resolved), snapshot(10, 0, 0, 0, 0, 0, 3), 2)
            .unwrap()
        {
            StockRefreshDecision::NewEpisode { alert } => alert,
            other => panic!("expected new episode, got {other:?}"),
        };
        assert_eq!(reopened.episode_no, 2);
        assert_eq!(reopened.first_detected_at, at(3));
    }

    #[test]
    fn acknowledge_is_cas_checked_and_does_not_change_inventory() {
        let sku = sku(0, 10);
        let policy = policy(&sku, 20, 0, 1);
        let mut alert = opened_alert(&policy, &sku, snapshot(5, 1, 1, 1, 0, 0, 1));
        let inventory_before = alert.inventory_snapshot.clone();
        let actor = new_id();
        let mut wrong_episode = alert.clone();
        assert!(wrong_episode.acknowledge(2, 1, actor, at(2)).is_err());
        let mut wrong_version = alert.clone();
        assert!(wrong_version.acknowledge(1, 2, actor, at(2)).is_err());
        alert.acknowledge(1, 1, actor, at(2)).unwrap();
        assert_eq!(alert.status, StockAlertStatus::Acknowledged);
        assert_eq!(alert.inventory_snapshot, inventory_before);
        assert!(alert.acknowledge(1, 1, actor, at(3)).is_err());
        let retained = match policy
            .refresh(&sku, Some(&alert), snapshot(4, 1, 1, 1, 0, 0, 3), 2)
            .unwrap()
        {
            StockRefreshDecision::Acknowledged { alert } => alert,
            other => panic!("expected retained acknowledgement, got {other:?}"),
        };
        assert_eq!(retained.acknowledged_by, Some(actor));
        assert_eq!(retained.last_detected_at, at(3));
    }

    #[test]
    fn suggestion_transitions_reject_timestamp_regression() {
        let sku = sku(0, 10);
        let policy = policy(&sku, 20, 0, 1);
        let snap = snapshot(5, 0, 0, 0, 0, 0, 1);
        let assessment = policy.assess(&sku, &snap).unwrap();
        let suggestion =
            PurchaseSuggestion::new(&policy, assessment.clone(), snap.clone(), at(1)).unwrap();

        let mut refreshed = suggestion.clone();
        assert!(refreshed
            .refresh_open(assessment.clone(), snap.clone(), at(0))
            .is_err());
        assert_eq!(refreshed, suggestion);

        let mut dismissed = suggestion.clone();
        assert!(dismissed.dismiss(at(0)).is_err());
        assert_eq!(dismissed, suggestion);

        let mut converted = suggestion;
        assert!(converted.mark_converted(new_id(), at(0)).is_err());
        assert_eq!(converted.status, PurchaseSuggestionStatus::Open);
        assert_eq!(converted.version, 1);
    }

    #[test]
    fn conversion_creates_only_a_purchase_request_draft() {
        let sku = sku(0, 10);
        let policy = policy(&sku, 20, 0, 1);
        let snap = snapshot(5, 0, 0, 0, 0, 0, 1);
        let assessment = policy.assess(&sku, &snap).unwrap();
        let mut suggestion =
            PurchaseSuggestion::new(&policy, assessment, snap.clone(), at(1)).unwrap();
        let suggestion_before = suggestion.clone();
        assert!(PurchaseRequestDraft::from_suggestion(
            &suggestion,
            "PRQ-OLD".into(),
            None,
            None,
            at(0),
        )
        .is_err());
        let draft = PurchaseRequestDraft::from_suggestion(
            &suggestion,
            "PRQ-1".into(),
            Some(new_id()),
            Some("补货".into()),
            at(2),
        )
        .unwrap();
        assert_eq!(draft.status, PurchaseRequestDraftStatus::Draft);
        assert_eq!(draft.quantity, Decimal::from(15));
        assert_eq!(draft.source_suggestion_id, suggestion.id);
        assert_eq!(suggestion, suggestion_before);
        assert_eq!(
            draft.need_by_date,
            Some((at(1).date() + time::Duration::days(7)).to_string())
        );
        suggestion.mark_converted(draft.id, at(2)).unwrap();
        assert!(PurchaseRequestDraft::from_suggestion(
            &suggestion,
            "PRQ-2".into(),
            None,
            None,
            at(3)
        )
        .is_err());
    }
}
