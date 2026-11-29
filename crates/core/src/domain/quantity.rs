//! 精确数值。业务里的长度、数量、重量和金额都用 Decimal，不用浮点数。
//!
//! 精度约定（PostgreSQL 和 SQLite 一致）：长度/数量/重量/金额都保留 6 位小数。

use crate::domain::DomainError;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::ops::{Add, Sub};

/// 小数位数上限。
pub const SCALE: u32 = 6;

/// 检查小数位数，并去掉末尾多余的 0（例如 1.500 → 1.5）。
fn check_scale(value: Decimal, field: &'static str) -> Result<Decimal, DomainError> {
    let normalized = value.normalize();
    if normalized.scale() > SCALE {
        return Err(DomainError::PrecisionExceeded {
            field,
            scale: SCALE,
        });
    }
    Ok(normalized)
}

/// 长度（米），不能为负数。
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct Meters(Decimal);

impl Meters {
    pub const ZERO: Meters = Meters(Decimal::ZERO);

    /// 创建长度，允许为 0。
    pub fn new(value: Decimal, field: &'static str) -> Result<Meters, DomainError> {
        if value < Decimal::ZERO {
            return Err(DomainError::Negative { field });
        }
        let value = check_scale(value, field)?;
        Ok(Meters(value))
    }

    /// 创建长度，必须大于 0。
    pub fn positive(value: Decimal, field: &'static str) -> Result<Meters, DomainError> {
        let meters = Meters::new(value, field)?;
        if meters.is_zero() {
            return Err(DomainError::NotPositive { field });
        }
        Ok(meters)
    }

    pub fn value(self) -> Decimal {
        self.0
    }

    pub fn is_zero(self) -> bool {
        self.0.is_zero()
    }

    /// 减法。结果小于 0 时返回 `None`，调用方必须处理“不够减”的情况。
    pub fn checked_sub(self, other: Meters) -> Option<Meters> {
        let result = self.0 - other.0;
        if result < Decimal::ZERO {
            None
        } else {
            Some(Meters(result.normalize()))
        }
    }
}

impl Add for Meters {
    type Output = Meters;

    fn add(self, other: Meters) -> Meters {
        Meters((self.0 + other.0).normalize())
    }
}

impl fmt::Display for Meters {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// 金额。作为差额使用时可以为负。
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct Money(Decimal);

impl Money {
    pub const ZERO: Money = Money(Decimal::ZERO);

    pub fn new(value: Decimal, field: &'static str) -> Result<Money, DomainError> {
        let value = check_scale(value, field)?;
        Ok(Money(value))
    }

    /// 计算结果按 6 位小数四舍五入。
    pub fn rounded(value: Decimal) -> Money {
        let rounded = value
            .round_dp_with_strategy(SCALE, rust_decimal::RoundingStrategy::MidpointAwayFromZero);
        Money(rounded.normalize())
    }

    pub fn value(self) -> Decimal {
        self.0
    }

    pub fn is_zero(self) -> bool {
        self.0.is_zero()
    }
}

impl Add for Money {
    type Output = Money;

    fn add(self, other: Money) -> Money {
        Money((self.0 + other.0).normalize())
    }
}

impl Sub for Money {
    type Output = Money;

    fn sub(self, other: Money) -> Money {
        Money((self.0 - other.0).normalize())
    }
}

impl fmt::Display for Money {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    #[test]
    fn rejects_negative_length() {
        assert!(Meters::new(Decimal::from(-1), "len").is_err());
    }

    #[test]
    fn rejects_too_many_decimal_places() {
        let seven_places = Decimal::from_str("1.0000001").unwrap();
        let six_places = Decimal::from_str("1.000001").unwrap();
        assert!(Meters::new(seven_places, "len").is_err());
        assert!(Meters::new(six_places, "len").is_ok());
    }

    #[test]
    fn subtraction_never_goes_negative() {
        let five = Meters::new(Decimal::from(5), "a").unwrap();
        let six = Meters::new(Decimal::from(6), "b").unwrap();
        assert_eq!(five.checked_sub(six), None);
        assert_eq!(six.checked_sub(five).unwrap().value(), Decimal::ONE);
    }
}
