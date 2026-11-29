//! 线缆盘号：每盘的实际长度、预留长度、剩余成本和状态（规格 3.8、23.9、24.3、24.4、24.6）。

use crate::domain::ids::{new_id, ReelId, SkuId, TenantId, WarehouseId};
use crate::domain::location::{WarehouseLocation, WarehouseLocationId};
use crate::domain::quantity::{Meters, Money};
use crate::domain::DomainError;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// 盘号状态。数据库里存英文代码（`as_code` / `from_code`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReelStatus {
    Available,
    Reserved,
    Picking,
    Empty,
    Frozen,
    /// 已按调拨单发出，余额位于独立的在途桶。
    InTransit,
    Scrapped,
    Quarantined,
}

impl ReelStatus {
    pub fn as_code(self) -> &'static str {
        match self {
            ReelStatus::Available => "available",
            ReelStatus::Reserved => "reserved",
            ReelStatus::Picking => "picking",
            ReelStatus::Empty => "empty",
            ReelStatus::Frozen => "frozen",
            ReelStatus::InTransit => "in_transit",
            ReelStatus::Scrapped => "scrapped",
            ReelStatus::Quarantined => "quarantined",
        }
    }

    pub fn from_code(code: &str) -> Option<ReelStatus> {
        match code {
            "available" => Some(ReelStatus::Available),
            "reserved" => Some(ReelStatus::Reserved),
            "picking" => Some(ReelStatus::Picking),
            "empty" => Some(ReelStatus::Empty),
            "frozen" => Some(ReelStatus::Frozen),
            "in_transit" => Some(ReelStatus::InTransit),
            "scrapped" => Some(ReelStatus::Scrapped),
            "quarantined" => Some(ReelStatus::Quarantined),
            _ => None,
        }
    }
}

/// 质量状态。只有 `Released`（已放行）的盘才能出库。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QualityStatus {
    Pending,
    Released,
    Quarantined,
    Rejected,
}

impl QualityStatus {
    pub fn as_code(self) -> &'static str {
        match self {
            QualityStatus::Pending => "pending",
            QualityStatus::Released => "released",
            QualityStatus::Quarantined => "quarantined",
            QualityStatus::Rejected => "rejected",
        }
    }

    pub fn from_code(code: &str) -> Option<QualityStatus> {
        match code {
            "pending" => Some(QualityStatus::Pending),
            "released" => Some(QualityStatus::Released),
            "quarantined" => Some(QualityStatus::Quarantined),
            "rejected" => Some(QualityStatus::Rejected),
            _ => None,
        }
    }
}

/// 一盘电缆。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CableReel {
    pub id: ReelId,
    pub tenant_id: TenantId,
    pub sku_id: SkuId,
    pub warehouse_id: WarehouseId,
    pub location_id: Option<WarehouseLocationId>,
    pub reel_code: String,
    pub lot_code: Option<String>,
    pub parent_reel_id: Option<ReelId>,
    pub original_length: Meters,
    pub remaining_length: Meters,
    pub reserved_length: Meters,
    pub remaining_cost_value: Money,
    pub quality_status: QualityStatus,
    pub status: ReelStatus,
    /// 乐观锁版本号，每次修改加 1。
    pub version: i64,
}

/// 新盘入库需要的信息。
#[derive(Debug, Clone)]
pub struct NewReel {
    pub tenant_id: TenantId,
    pub sku_id: SkuId,
    pub warehouse_id: WarehouseId,
    pub location_id: Option<WarehouseLocationId>,
    pub reel_code: String,
    pub lot_code: Option<String>,
    pub length: Meters,
    pub cost_value: Money,
    pub quality_status: QualityStatus,
}

/// 零切请求（规格 24.4）。
#[derive(Debug, Clone, Copy)]
pub struct CutRequest {
    /// 计划切出长度。
    pub planned: Meters,
    /// 实际交付长度。
    pub actual: Meters,
    /// 端头/锯缝损耗。
    pub loss: Meters,
    /// 允许的 |实际 - 计划| 偏差。
    pub tolerance: Meters,
}

/// 一次出库（零切或整盘）对这盘的影响。库存服务据此写流水和事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Consumption {
    /// 交付给客户的长度。
    pub delivered: Meters,
    /// 损耗长度。
    pub loss: Meters,
    /// 本次一共从盘上扣掉的长度 = 交付 + 损耗。
    pub consumed: Meters,
    /// 本次转出的成本。
    pub cost_out: Money,
    /// 扣完后盘上还剩多少米。
    pub remaining_after: Meters,
}

impl CableReel {
    /// 采购入库一盘新电缆。
    pub fn receive(input: NewReel) -> Result<CableReel, DomainError> {
        if input.length.is_zero() {
            return Err(DomainError::NotPositive { field: "length_m" });
        }
        if input.cost_value.value() < Decimal::ZERO {
            return Err(DomainError::Negative {
                field: "cost_value",
            });
        }

        // 质检未放行的盘，先放在隔离状态。
        let status = if input.quality_status == QualityStatus::Released {
            ReelStatus::Available
        } else {
            ReelStatus::Quarantined
        };

        Ok(CableReel {
            id: new_id(),
            tenant_id: input.tenant_id,
            sku_id: input.sku_id,
            warehouse_id: input.warehouse_id,
            location_id: input.location_id,
            reel_code: input.reel_code,
            lot_code: input.lot_code,
            parent_reel_id: None,
            original_length: input.length,
            remaining_length: input.length,
            reserved_length: Meters::ZERO,
            remaining_cost_value: input.cost_value,
            quality_status: input.quality_status,
            status,
            version: 1,
        })
    }

    /// 可用长度 = 剩余长度 - 已预留长度。
    pub fn available_length(&self) -> Meters {
        match self.remaining_length.checked_sub(self.reserved_length) {
            Some(available) => available,
            None => Meters::ZERO,
        }
    }

    /// 检查盘号数据是否自洽：0 <= 预留 <= 剩余 <= 原始；没有长度时成本也必须为 0。
    pub fn check_invariants(&self) -> Result<(), DomainError> {
        if self.reserved_length > self.remaining_length
            || self.remaining_length > self.original_length
        {
            return Err(DomainError::BalanceInvariant(format!(
                "盘号 {}: 需满足 0 <= 预留({}) <= 剩余({}) <= 原始({})",
                self.reel_code, self.reserved_length, self.remaining_length, self.original_length
            )));
        }
        if self.remaining_length.is_zero() && !self.remaining_cost_value.is_zero() {
            return Err(DomainError::BalanceInvariant(format!(
                "盘号 {} 已经没有长度，但还有成本 {}",
                self.reel_code, self.remaining_cost_value
            )));
        }
        Ok(())
    }

    /// 检查这盘现在能不能出库。
    fn ensure_issuable(&self) -> Result<(), DomainError> {
        if self.quality_status != QualityStatus::Released {
            return Err(DomainError::ReelQualityBlocked {
                reel_code: self.reel_code.clone(),
                quality: self.quality_status.as_code().to_string(),
            });
        }
        match self.status {
            ReelStatus::Available | ReelStatus::Reserved | ReelStatus::Picking => Ok(()),
            other => Err(DomainError::ReelNotUsable {
                reel_code: self.reel_code.clone(),
                status: other.as_code().to_string(),
            }),
        }
    }

    /// 零切：按“实际交付 + 损耗”扣减长度，成本按长度比例转出，最后一刀把剩余成本全部结清。
    pub fn cut(&mut self, request: CutRequest) -> Result<Consumption, DomainError> {
        self.ensure_issuable()?;
        if request.actual.is_zero() {
            return Err(DomainError::NotPositive {
                field: "actual_length_m",
            });
        }

        // 实切长度和计划长度差太多，需要人工复核，不能直接过账。
        let deviation = (request.actual.value() - request.planned.value()).abs();
        if deviation > request.tolerance.value() {
            return Err(DomainError::ToleranceExceeded {
                deviation: deviation.normalize().to_string(),
                tolerance: request.tolerance.to_string(),
            });
        }

        let consumed = request.actual + request.loss;
        self.consume(request.actual, request.loss, consumed)
    }

    /// 整盘出库：交付全部剩余长度，没有损耗。盘上有预留时不允许整盘出库。
    pub fn issue_whole(&mut self) -> Result<Consumption, DomainError> {
        self.ensure_issuable()?;
        if !self.reserved_length.is_zero() {
            return Err(DomainError::ReelNotUsable {
                reel_code: self.reel_code.clone(),
                status: "partially_reserved".to_string(),
            });
        }
        let all = self.remaining_length;
        self.consume(all, Meters::ZERO, all)
    }

    /// 从盘上扣掉 `consumed` 米，并按比例转出成本。
    fn consume(
        &mut self,
        delivered: Meters,
        loss: Meters,
        consumed: Meters,
    ) -> Result<Consumption, DomainError> {
        let available = self.available_length();
        if consumed > available {
            return Err(DomainError::ReelLengthInsufficient {
                reel_code: self.reel_code.clone(),
                required: consumed.to_string(),
                available: available.to_string(),
            });
        }

        let remaining_after = match self.remaining_length.checked_sub(consumed) {
            Some(value) => value,
            None => {
                return Err(DomainError::BalanceInvariant(
                    "扣减后长度小于 0".to_string(),
                ))
            }
        };

        // 成本转出：最后一次把剩余成本全部转出；否则按“本次长度 / 剩余长度”的比例转出。
        let cost_out = if remaining_after.is_zero() {
            self.remaining_cost_value
        } else {
            let share = self.remaining_cost_value.value() * consumed.value()
                / self.remaining_length.value();
            Money::rounded(share)
        };

        self.remaining_length = remaining_after;
        self.remaining_cost_value = self.remaining_cost_value - cost_out;

        if remaining_after.is_zero() {
            self.status = ReelStatus::Empty;
        } else if self.reserved_length.is_zero() {
            self.status = ReelStatus::Available;
        } else {
            self.status = ReelStatus::Reserved;
        }

        self.check_invariants()?;
        Ok(Consumption {
            delivered,
            loss,
            consumed,
            cost_out,
            remaining_after,
        })
    }

    /// 预留长度（给某个订单留着，别人不能切）。
    pub fn reserve(&mut self, length: Meters) -> Result<(), DomainError> {
        self.ensure_issuable()?;
        let available = self.available_length();
        if length > available {
            return Err(DomainError::ReelLengthInsufficient {
                reel_code: self.reel_code.clone(),
                required: length.to_string(),
                available: available.to_string(),
            });
        }
        self.reserved_length = self.reserved_length + length;
        self.status = ReelStatus::Reserved;
        self.check_invariants()
    }

    /// 冻结整盘不可用数量。预留仍保留在预留桶，冻结量只覆盖未预留部分。
    pub fn freeze(&mut self) -> Result<(), DomainError> {
        self.ensure_released_for_freeze()?;
        if !matches!(
            self.status,
            ReelStatus::Available | ReelStatus::Reserved | ReelStatus::Picking
        ) {
            return Err(DomainError::ReelNotUsable {
                reel_code: self.reel_code.clone(),
                status: self.status.as_code().to_string(),
            });
        }
        if self.remaining_length.is_zero() {
            return Err(DomainError::ReelNotUsable {
                reel_code: self.reel_code.clone(),
                status: "empty".to_string(),
            });
        }
        self.status = ReelStatus::Frozen;
        self.check_invariants()
    }

    /// 解冻并恢复可用/预留状态；质量状态未放行的盘不能通过人工解冻绕过质检。
    pub fn unfreeze(&mut self) -> Result<(), DomainError> {
        self.ensure_released_for_freeze()?;
        if self.status != ReelStatus::Frozen {
            return Err(DomainError::ReelNotUsable {
                reel_code: self.reel_code.clone(),
                status: self.status.as_code().to_string(),
            });
        }
        self.status = if self.reserved_length.is_zero() {
            ReelStatus::Available
        } else {
            ReelStatus::Reserved
        };
        self.check_invariants()
    }

    /// 按调拨单发出整盘。长度和成本留在盘号上，库存投影搬到独立在途桶；
    /// 冻结桶随货搬迁，但订单预留必须已经释放。
    pub fn begin_transfer(&mut self) -> Result<Decimal, DomainError> {
        if !self.reserved_length.is_zero() {
            return Err(DomainError::ReelNotUsable {
                reel_code: self.reel_code.clone(),
                status: "partially_reserved".into(),
            });
        }
        if !matches!(
            self.quality_status,
            QualityStatus::Released | QualityStatus::Quarantined
        ) {
            return Err(DomainError::ReelQualityBlocked {
                reel_code: self.reel_code.clone(),
                quality: self.quality_status.as_code().into(),
            });
        }
        if !matches!(
            self.status,
            ReelStatus::Available | ReelStatus::Frozen | ReelStatus::Quarantined
        ) || self.remaining_length.is_zero()
        {
            return Err(DomainError::ReelNotUsable {
                reel_code: self.reel_code.clone(),
                status: self.status.as_code().into(),
            });
        }
        let blocked = if self.status == ReelStatus::Frozen {
            self.remaining_length.value()
        } else {
            Decimal::ZERO
        };
        self.status = ReelStatus::InTransit;
        self.location_id = None;
        self.check_invariants()?;
        Ok(blocked)
    }

    /// 调拨收货：整盘恢复目的仓，冻结桶保留；未放行质量恢复为隔离状态。
    pub fn receive_from_transfer(
        &mut self,
        warehouse_id: WarehouseId,
        blocked: Decimal,
    ) -> Result<(), DomainError> {
        if self.status != ReelStatus::InTransit {
            return Err(DomainError::ReelNotUsable {
                reel_code: self.reel_code.clone(),
                status: self.status.as_code().into(),
            });
        }
        if warehouse_id == self.warehouse_id {
            return Err(DomainError::BalanceInvariant(
                "调拨收货仓库不能与发出仓库相同；同仓移库请使用移库单".into(),
            ));
        }
        if blocked < Decimal::ZERO || blocked > self.remaining_length.value() {
            return Err(DomainError::BalanceInvariant(
                "调拨冻结桶超出盘号剩余长度".into(),
            ));
        }
        self.warehouse_id = warehouse_id;
        self.location_id = None;
        self.status = if self.quality_status != QualityStatus::Released {
            ReelStatus::Quarantined
        } else if blocked > Decimal::ZERO {
            ReelStatus::Frozen
        } else {
            ReelStatus::Available
        };
        self.check_invariants()
    }

    /// 差异关闭按报损冲销未收整盘。只能对在途盘执行，且成本/长度同时结清。
    pub fn lose_in_transfer(&mut self) -> Result<(), DomainError> {
        if self.status != ReelStatus::InTransit {
            return Err(DomainError::ReelNotUsable {
                reel_code: self.reel_code.clone(),
                status: self.status.as_code().into(),
            });
        }
        self.remaining_length = Meters::ZERO;
        self.remaining_cost_value = Money::ZERO;
        self.reserved_length = Meters::ZERO;
        self.status = ReelStatus::Scrapped;
        self.check_invariants()
    }

    /// 提交质量检查：盘号进入质量冻结，预留保持不变。
    /// 已因普通冻结被锁定的已放行盘必须先解冻，避免两种冻结来源混淆。
    pub fn begin_quality_inspection(&mut self) -> Result<(), DomainError> {
        if self.status == ReelStatus::Scrapped {
            return Err(DomainError::ReelNotUsable {
                reel_code: self.reel_code.clone(),
                status: "scrapped".into(),
            });
        }
        if matches!(
            self.status,
            ReelStatus::Empty | ReelStatus::InTransit | ReelStatus::Picking
        ) || (self.status == ReelStatus::Frozen
            && self.quality_status == QualityStatus::Released)
        {
            return Err(DomainError::ReelNotUsable {
                reel_code: self.reel_code.clone(),
                status: self.status.as_code().into(),
            });
        }
        self.quality_status = QualityStatus::Pending;
        self.status = ReelStatus::Frozen;
        self.check_invariants()
    }

    /// 质量审批放行：清除质量冻结；仍有订单预留时恢复为 Reserved。
    pub fn release_quality(&mut self) -> Result<(), DomainError> {
        if self.quality_status != QualityStatus::Pending || self.status != ReelStatus::Frozen {
            return Err(DomainError::ReelQualityBlocked {
                reel_code: self.reel_code.clone(),
                quality: self.quality_status.as_code().into(),
            });
        }
        self.quality_status = QualityStatus::Released;
        self.status = if self.reserved_length.is_zero() {
            ReelStatus::Available
        } else {
            ReelStatus::Reserved
        };
        self.check_invariants()
    }

    /// 质量审批驳回：保持质量冻结，等待重新检查或报废审批。
    pub fn reject_quality(&mut self) -> Result<(), DomainError> {
        if self.quality_status != QualityStatus::Pending || self.status != ReelStatus::Frozen {
            return Err(DomainError::ReelQualityBlocked {
                reel_code: self.reel_code.clone(),
                quality: self.quality_status.as_code().into(),
            });
        }
        self.quality_status = QualityStatus::Rejected;
        self.check_invariants()
    }

    /// 质量审批报废：预留必须先释放，长度、成本和预留同时结清。
    pub fn scrap_quality(&mut self) -> Result<(), DomainError> {
        if self.status == ReelStatus::Scrapped {
            return Err(DomainError::ReelNotUsable {
                reel_code: self.reel_code.clone(),
                status: "scrapped".into(),
            });
        }
        if !self.reserved_length.is_zero() {
            return Err(DomainError::ReelNotUsable {
                reel_code: self.reel_code.clone(),
                status: "partially_reserved".into(),
            });
        }
        self.remaining_length = Meters::ZERO;
        self.remaining_cost_value = Money::ZERO;
        self.reserved_length = Meters::ZERO;
        self.quality_status = QualityStatus::Rejected;
        self.status = ReelStatus::Scrapped;
        self.check_invariants()
    }

    /// 同仓移库只改变库位；调用方负责以原版本执行 CAS。
    pub fn relocate_to(&mut self, location: &WarehouseLocation) -> Result<(), DomainError> {
        if location.tenant_id != self.tenant_id || location.warehouse_id != self.warehouse_id {
            return Err(DomainError::BalanceInvariant(
                "库位与盘号必须属于同一租户和仓库".into(),
            ));
        }
        if self.location_id == Some(location.id) {
            return Err(DomainError::BalanceInvariant("盘号已位于目的库位".into()));
        }
        location.ensure_active()?;
        self.check_invariants()?;
        if self.quality_status != QualityStatus::Released {
            return Err(DomainError::ReelQualityBlocked {
                reel_code: self.reel_code.clone(),
                quality: self.quality_status.as_code().into(),
            });
        }
        if self.status != ReelStatus::Available || self.remaining_length.is_zero() {
            return Err(DomainError::ReelNotUsable {
                reel_code: self.reel_code.clone(),
                status: self.status.as_code().into(),
            });
        }
        self.location_id = Some(location.id);
        self.version += 1;
        self.check_invariants()
    }

    /// 同组织即时移库只改变仓位，不改变长度、预留、冻结、成本或质量状态。
    /// 有订单预留或正在拣货的盘必须先释放/完成相关业务，避免预留仍指向旧仓。
    pub fn transfer_to(&mut self, warehouse_id: WarehouseId) -> Result<(), DomainError> {
        if warehouse_id == self.warehouse_id {
            return Err(DomainError::BalanceInvariant(
                "跨仓调拨仓库不能相同；同仓移库请使用移库单".into(),
            ));
        }
        if !self.reserved_length.is_zero()
            || self.status == ReelStatus::Picking
            || self.status == ReelStatus::InTransit
        {
            return Err(DomainError::ReelNotUsable {
                reel_code: self.reel_code.clone(),
                status: "reserved_or_picking_or_in_transit".to_string(),
            });
        }
        if !matches!(
            self.status,
            ReelStatus::Available | ReelStatus::Frozen | ReelStatus::Quarantined
        ) || self.remaining_length.is_zero()
        {
            return Err(DomainError::ReelNotUsable {
                reel_code: self.reel_code.clone(),
                status: self.status.as_code().to_string(),
            });
        }
        self.warehouse_id = warehouse_id;
        self.location_id = None;
        self.check_invariants()
    }

    fn ensure_released_for_freeze(&self) -> Result<(), DomainError> {
        if self.quality_status != QualityStatus::Released {
            return Err(DomainError::ReelQualityBlocked {
                reel_code: self.reel_code.clone(),
                quality: self.quality_status.as_code().to_string(),
            });
        }
        Ok(())
    }

    /// 取消预留。
    pub fn release(&mut self, length: Meters) -> Result<(), DomainError> {
        match self.reserved_length.checked_sub(length) {
            Some(value) => self.reserved_length = value,
            None => {
                return Err(DomainError::BalanceInvariant(format!(
                    "释放长度 {} 超过已预留 {}",
                    length, self.reserved_length
                )))
            }
        }
        if self.reserved_length.is_zero() && self.status == ReelStatus::Reserved {
            self.status = ReelStatus::Available;
        }
        self.check_invariants()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    fn meters(text: &str) -> Meters {
        Meters::new(Decimal::from_str(text).unwrap(), "test").unwrap()
    }

    fn money(text: &str) -> Money {
        Money::new(Decimal::from_str(text).unwrap(), "test").unwrap()
    }

    /// 造一盘已放行的电缆。
    fn new_reel(length: &str, cost: &str) -> CableReel {
        let input = NewReel {
            tenant_id: new_id(),
            sku_id: new_id(),
            warehouse_id: new_id(),
            location_id: None,
            reel_code: "R-001".to_string(),
            lot_code: None,
            length: meters(length),
            cost_value: money(cost),
            quality_status: QualityStatus::Released,
        };
        CableReel::receive(input).unwrap()
    }

    fn cut_request(planned: &str, actual: &str, loss: &str) -> CutRequest {
        CutRequest {
            planned: meters(planned),
            actual: meters(actual),
            loss: meters(loss),
            tolerance: meters("0.5"),
        }
    }

    #[test]
    fn cut_deducts_actual_plus_loss_and_moves_cost() {
        let mut reel = new_reel("300", "3000");
        let result = reel.cut(cut_request("120", "120.2", "0.3")).unwrap();

        assert_eq!(result.consumed, meters("120.5"));
        assert_eq!(reel.remaining_length, meters("179.5"));
        assert_eq!(result.cost_out, money("1205"));
        assert_eq!(reel.remaining_cost_value, money("1795"));
    }

    #[test]
    fn last_cut_settles_remaining_cost() {
        let mut reel = new_reel("3", "10");
        let first = reel.cut(cut_request("1", "1", "0")).unwrap();
        let second = reel.cut(cut_request("1", "1", "0")).unwrap();
        let last = reel.cut(cut_request("1", "1", "0")).unwrap();

        assert_eq!(reel.status, ReelStatus::Empty);
        assert!(reel.remaining_cost_value.is_zero());
        // 10 / 3 分三次转出：3.333333 + 3.333334 + 3.333333，合计正好 10。
        let total = first.cost_out + second.cost_out + last.cost_out;
        assert_eq!(total, money("10"));
    }

    #[test]
    fn cannot_cut_more_than_available() {
        let mut reel = new_reel("10", "100");
        let result = reel.cut(cut_request("10", "10", "0.1"));
        assert!(matches!(
            result,
            Err(DomainError::ReelLengthInsufficient { .. })
        ));
    }

    #[test]
    fn cut_outside_tolerance_needs_review() {
        let mut reel = new_reel("10", "100");
        let result = reel.cut(cut_request("5", "6", "0"));
        assert!(matches!(result, Err(DomainError::ToleranceExceeded { .. })));
    }

    #[test]
    fn quarantined_reel_cannot_be_cut() {
        let mut reel = new_reel("10", "100");
        reel.quality_status = QualityStatus::Quarantined;
        let result = reel.cut(cut_request("1", "1", "0"));
        assert!(matches!(
            result,
            Err(DomainError::ReelQualityBlocked { .. })
        ));
    }

    #[test]
    fn reserved_length_cannot_be_cut() {
        let mut reel = new_reel("100", "100");
        reel.reserve(meters("80")).unwrap();

        assert!(reel.cut(cut_request("30", "30", "0")).is_err());
        reel.cut(cut_request("20", "20", "0")).unwrap();
        assert_eq!(reel.available_length(), Meters::ZERO);

        reel.release(meters("80")).unwrap();
        assert_eq!(reel.status, ReelStatus::Available);
    }

    /// 连续切很多刀：长度和成本都必须守恒，任何时候数据都自洽。
    #[test]
    fn freeze_blocks_only_unreserved_length_and_unfreeze_restores_reserved() {
        let mut reel = new_reel("100", "1000");
        reel.reserve(meters("30")).unwrap();
        reel.freeze().unwrap();
        assert_eq!(reel.status, ReelStatus::Frozen);
        assert_eq!(reel.reserved_length, meters("30"));
        assert!(reel.reserve(meters("1")).is_err());
        assert!(reel.cut(cut_request("1", "1", "0")).is_err());
        assert!(reel.issue_whole().is_err());

        reel.unfreeze().unwrap();
        assert_eq!(reel.status, ReelStatus::Reserved);
        assert_eq!(reel.available_length(), meters("70"));
        assert!(reel.freeze().is_ok());
    }

    #[test]
    fn transfer_preserves_stock_and_rejects_reserved_reel() {
        let mut reel = new_reel("100", "1000");
        let source = reel.warehouse_id;
        let destination = new_id();
        assert!(reel.transfer_to(source).is_err());
        reel.transfer_to(destination).unwrap();
        assert_eq!(reel.warehouse_id, destination);
        assert_eq!(reel.remaining_length, meters("100"));
        assert_eq!(reel.remaining_cost_value, money("1000"));

        reel.reserve(meters("10")).unwrap();
        assert!(reel.transfer_to(new_id()).is_err());
        assert_eq!(reel.warehouse_id, destination);
    }

    #[test]
    fn many_cuts_keep_length_and_cost_balanced() {
        let mut reel = new_reel("1000", "8888.88");
        let mut total_consumed = Decimal::ZERO;
        let mut total_cost = Decimal::ZERO;

        for i in 1..=60 {
            // 长度在 0.37 ~ 37 米之间变化，损耗 0 ~ 0.4 米。
            let actual = Decimal::new((i * 37) % 3700 + 37, 2);
            let loss = Decimal::new(i % 5, 1);
            let request = CutRequest {
                planned: Meters::new(actual, "a").unwrap(),
                actual: Meters::new(actual, "a").unwrap(),
                loss: Meters::new(loss, "l").unwrap(),
                tolerance: Meters::ZERO,
            };
            // 不够切时会返回错误，这里跳过即可。
            if let Ok(result) = reel.cut(request) {
                total_consumed += result.consumed.value();
                total_cost += result.cost_out.value();
            }
            reel.check_invariants().unwrap();
        }

        assert_eq!(
            total_consumed + reel.remaining_length.value(),
            Decimal::from(1000)
        );
        assert_eq!(
            total_cost + reel.remaining_cost_value.value(),
            Decimal::from_str("8888.88").unwrap()
        );
    }
}
