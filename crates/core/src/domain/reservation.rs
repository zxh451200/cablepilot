//! 订单库存预留（规格 23.4、23.5）。
//!
//! 确认订单只建立预留归属，不减少实物；交付核销 fulfilled，取消释放 released。
//! 数量使用 Decimal，持久化精度与其他库存数量一致（最多 6 位小数）。

use crate::domain::ids::{DocumentId, OrganizationId, ReelId, SkuId, TenantId, WarehouseId};
use crate::domain::quantity::SCALE;
use crate::domain::DomainError;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// 预留生命周期状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReservationStatus {
    Active,
    Fulfilled,
    Released,
}

impl ReservationStatus {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Fulfilled => "fulfilled",
            Self::Released => "released",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "active" => Some(Self::Active),
            "fulfilled" => Some(Self::Fulfilled),
            "released" => Some(Self::Released),
            _ => None,
        }
    }
}

/// 一条订单行在某个盘号或非盘号库存维度上的预留。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StockReservation {
    pub id: DocumentId,
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub source_document_id: DocumentId,
    pub source_line_id: DocumentId,
    pub sku_id: SkuId,
    pub warehouse_id: WarehouseId,
    pub reel_id: Option<ReelId>,
    pub reserved_qty: Decimal,
    pub fulfilled_qty: Decimal,
    pub released_qty: Decimal,
    pub status: ReservationStatus,
    pub version: i64,
    pub allocation_rule: String,
    pub algorithm_version: String,
    pub expires_at: Option<String>,
    pub created_at: String,
    pub released_at: Option<String>,
}

impl StockReservation {
    /// 尚未核销或释放的数量。
    pub fn remaining(&self) -> Decimal {
        self.reserved_qty - self.fulfilled_qty - self.released_qty
    }

    /// 校验数量、精度和终态不变量。持久化读取和写入前都应调用。
    pub fn validate(&self) -> Result<(), DomainError> {
        for (value, field) in [
            (self.reserved_qty, "reserved_qty"),
            (self.fulfilled_qty, "fulfilled_qty"),
            (self.released_qty, "released_qty"),
        ] {
            if value < Decimal::ZERO {
                return Err(DomainError::Negative { field });
            }
            if value.normalize().scale() > SCALE {
                return Err(DomainError::PrecisionExceeded {
                    field,
                    scale: SCALE,
                });
            }
        }
        if self.fulfilled_qty + self.released_qty > self.reserved_qty {
            return Err(DomainError::BalanceInvariant(
                "预留核销量与释放量之和不能超过预留量".into(),
            ));
        }
        if self.version < 1 {
            return Err(DomainError::BalanceInvariant("预留版本必须大于 0".into()));
        }
        match self.status {
            ReservationStatus::Fulfilled
                if self.remaining() != Decimal::ZERO || self.fulfilled_qty == Decimal::ZERO =>
            {
                return Err(DomainError::BalanceInvariant(
                    "已核销预留必须全部核销且核销量大于 0".into(),
                ));
            }
            ReservationStatus::Released
                if self.remaining() != Decimal::ZERO || self.released_qty == Decimal::ZERO =>
            {
                return Err(DomainError::BalanceInvariant(
                    "已释放预留必须全部释放且释放量大于 0".into(),
                ));
            }
            _ => {}
        }
        Ok(())
    }

    /// 交付同事务核销预留；全部核销后进入 Fulfilled。
    pub fn consume(&mut self, qty: Decimal) -> Result<(), DomainError> {
        self.validate()?;
        self.ensure_active()?;
        self.ensure_positive(qty, "consume_qty")?;
        if qty > self.remaining() {
            return Err(DomainError::StockInsufficient {
                available: self.remaining().to_string(),
                required: qty.to_string(),
            });
        }
        self.fulfilled_qty += qty;
        self.version += 1;
        if self.remaining() == Decimal::ZERO {
            self.status = ReservationStatus::Fulfilled;
        }
        Ok(())
    }

    /// 取消时释放未履约预留；全部释放后进入 Released。
    pub fn release(&mut self, qty: Decimal) -> Result<(), DomainError> {
        self.validate()?;
        self.ensure_active()?;
        self.ensure_positive(qty, "release_qty")?;
        if qty > self.remaining() {
            return Err(DomainError::StockInsufficient {
                available: self.remaining().to_string(),
                required: qty.to_string(),
            });
        }
        self.released_qty += qty;
        self.version += 1;
        if self.remaining() == Decimal::ZERO {
            self.status = ReservationStatus::Released;
            self.released_at = Some(now_rfc3339());
        }
        Ok(())
    }

    fn ensure_active(&self) -> Result<(), DomainError> {
        if self.status != ReservationStatus::Active {
            return Err(DomainError::BalanceInvariant(format!(
                "预留 {} 当前状态为 {}，不能继续核销或释放",
                self.id,
                self.status.as_code()
            )));
        }
        Ok(())
    }

    fn ensure_positive(&self, qty: Decimal, field: &'static str) -> Result<(), DomainError> {
        if qty <= Decimal::ZERO {
            return Err(DomainError::NotPositive { field });
        }
        if qty.normalize().scale() > SCALE {
            return Err(DomainError::PrecisionExceeded {
                field,
                scale: SCALE,
            });
        }
        Ok(())
    }
}

fn now_rfc3339() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .expect("UTC time always formats as RFC3339")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::ids::new_id;
    use std::str::FromStr;

    fn reservation() -> StockReservation {
        StockReservation {
            id: new_id(),
            tenant_id: new_id(),
            organization_id: new_id(),
            source_document_id: new_id(),
            source_line_id: new_id(),
            sku_id: new_id(),
            warehouse_id: new_id(),
            reel_id: Some(new_id()),
            reserved_qty: Decimal::from_str("12.5").unwrap(),
            fulfilled_qty: Decimal::ZERO,
            released_qty: Decimal::ZERO,
            status: ReservationStatus::Active,
            version: 1,
            allocation_rule: "fifo".into(),
            algorithm_version: "v1".into(),
            expires_at: Some("2026-12-01T00:00:00Z".into()),
            created_at: "2026-11-25T01:02:03Z".into(),
            released_at: None,
        }
    }

    #[test]
    fn status_codes_and_serde_are_snake_case() {
        for status in [
            ReservationStatus::Active,
            ReservationStatus::Fulfilled,
            ReservationStatus::Released,
        ] {
            assert_eq!(ReservationStatus::from_code(status.as_code()), Some(status));
        }
        assert_eq!(ReservationStatus::from_code("unknown"), None);
        assert_eq!(
            serde_json::to_string(&ReservationStatus::Active).unwrap(),
            "\"active\""
        );
        let original = reservation();
        let decoded: StockReservation =
            serde_json::from_str(&serde_json::to_string(&original).unwrap()).unwrap();
        assert_eq!(decoded, original);
    }

    #[test]
    fn consume_and_release_track_remaining_and_version() {
        let mut value = reservation();
        assert_eq!(value.remaining(), Decimal::from_str("12.5").unwrap());
        value.consume(Decimal::from_str("2.25").unwrap()).unwrap();
        assert_eq!(value.remaining(), Decimal::from_str("10.25").unwrap());
        assert_eq!(value.version, 2);
        value.release(Decimal::from_str("0.25").unwrap()).unwrap();
        assert_eq!(value.remaining(), Decimal::from(10));
        assert_eq!(value.version, 3);
        assert_eq!(value.status, ReservationStatus::Active);
        value.release(Decimal::from(10)).unwrap();
        assert_eq!(value.remaining(), Decimal::ZERO);
        assert_eq!(value.status, ReservationStatus::Released);
        assert_eq!(value.version, 4);
        assert!(value.released_at.is_some());
        value.validate().unwrap();
    }

    #[test]
    fn full_consumption_is_fulfilled_and_terminal_states_reject_changes() {
        let mut value = reservation();
        value.consume(value.reserved_qty).unwrap();
        assert_eq!(value.status, ReservationStatus::Fulfilled);
        assert!(value.consume(Decimal::ONE).is_err());
        assert!(value.release(Decimal::ONE).is_err());
        assert_eq!(value.version, 2);
    }

    #[test]
    fn rejects_invalid_quantities_without_mutating() {
        let mut value = reservation();
        for qty in [
            Decimal::ZERO,
            Decimal::from(-1),
            Decimal::from_str("12.500001").unwrap(),
            Decimal::from_str("1.0000001").unwrap(),
            Decimal::from_str("13").unwrap(),
        ] {
            let before = value.clone();
            assert!(value.consume(qty).is_err(), "consume {qty}");
            assert_eq!(value, before);
            assert!(value.release(qty).is_err(), "release {qty}");
            assert_eq!(value, before);
        }
        value.reserved_qty = Decimal::NEGATIVE_ONE;
        assert!(matches!(
            value.validate(),
            Err(DomainError::Negative {
                field: "reserved_qty"
            })
        ));
        value.reserved_qty = Decimal::ONE;
        value.fulfilled_qty = Decimal::ONE;
        value.released_qty = Decimal::ONE;
        assert!(value.validate().is_err());
    }

    #[test]
    fn validates_terminal_status_invariants() {
        let mut value = reservation();
        value.status = ReservationStatus::Fulfilled;
        assert!(value.validate().is_err());
        value.fulfilled_qty = value.reserved_qty;
        value.validate().unwrap();
        value.status = ReservationStatus::Released;
        assert!(value.validate().is_err());
    }
}
