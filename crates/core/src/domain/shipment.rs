//! 物流签收领域。签收只记录收货结果，不改变库存、应收或原销售交付明细。

use crate::domain::ids::{
    DocumentId, OrganizationId, ReelId, SkuId, TenantId, UserId, WarehouseId,
};
use crate::domain::quantity::SCALE;
use crate::domain::sales::{SalesDelivery, SalesDeliveryLine};
use crate::domain::DomainError;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShipmentStatus {
    Draft,
    InTransit,
    Signed,
    Exception,
    Closed,
}

impl ShipmentStatus {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::InTransit => "in_transit",
            Self::Signed => "signed",
            Self::Exception => "exception",
            Self::Closed => "closed",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "draft" => Some(Self::Draft),
            "in_transit" => Some(Self::InTransit),
            "signed" => Some(Self::Signed),
            "exception" => Some(Self::Exception),
            "closed" => Some(Self::Closed),
            _ => None,
        }
    }

    pub fn can_transition_to(self, next: Self) -> bool {
        matches!(
            (self, next),
            (Self::Draft, Self::InTransit)
                | (Self::InTransit, Self::Signed | Self::Exception)
                | (Self::Signed | Self::Exception, Self::Closed)
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shipment {
    pub id: DocumentId,
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub sales_delivery_id: DocumentId,
    pub warehouse_id: WarehouseId,
    pub document_no: String,
    pub carrier: Option<String>,
    pub tracking_no: Option<String>,
    pub status: ShipmentStatus,
    pub version: i64,
    pub created_by: UserId,
    pub created_at: String,
    pub updated_at: String,
}

impl Shipment {
    #[allow(clippy::too_many_arguments)]
    pub fn draft(
        tenant_id: TenantId,
        organization_id: OrganizationId,
        sales_delivery_id: DocumentId,
        warehouse_id: WarehouseId,
        document_no: String,
        carrier: Option<String>,
        tracking_no: Option<String>,
        created_by: UserId,
        created_at: String,
    ) -> Result<Self, DomainError> {
        let mut shipment = Self {
            id: crate::domain::ids::new_id(),
            tenant_id,
            organization_id,
            sales_delivery_id,
            warehouse_id,
            document_no,
            carrier,
            tracking_no,
            status: ShipmentStatus::Draft,
            version: 1,
            created_by,
            created_at,
            updated_at: String::new(),
        };
        let created_at = shipment.created_at.clone();
        shipment.updated_at = created_at;
        shipment.validate()?;
        Ok(shipment)
    }

    /// 从真实出库单及全部实际交付行构造物流单和冻结快照。
    /// `unit_codes` 必须与 `delivery_lines` 同序，由服务层按 SKU 基本单位提供。
    #[allow(clippy::too_many_arguments)]
    pub fn from_delivery(
        delivery: &SalesDelivery,
        delivery_lines: &[SalesDeliveryLine],
        unit_codes: &[String],
        document_no: String,
        carrier: Option<String>,
        tracking_no: Option<String>,
        created_by: UserId,
        created_at: String,
    ) -> Result<(Self, Vec<ShipmentLine>), DomainError> {
        if delivery_lines.is_empty() || delivery_lines.len() != unit_codes.len() {
            return Err(DomainError::BalanceInvariant(
                "物流单必须覆盖真实交付的全部行且单位快照齐全".into(),
            ));
        }
        let shipment = Self::draft(
            delivery.tenant_id,
            delivery.organization_id,
            delivery.id,
            delivery.warehouse_id,
            document_no,
            carrier,
            tracking_no,
            created_by,
            created_at,
        )?;
        let mut lines = Vec::with_capacity(delivery_lines.len());
        let mut source_ids = HashSet::new();
        let mut line_numbers = HashSet::new();
        for (source, unit_code) in delivery_lines.iter().zip(unit_codes) {
            if source.tenant_id != shipment.tenant_id
                || source.delivery_id != shipment.sales_delivery_id
                || source.warehouse_id != shipment.warehouse_id
            {
                return Err(DomainError::BalanceInvariant(
                    "交付行与物流单的租户、出库单或仓库不一致".into(),
                ));
            }
            if !source_ids.insert(source.id) || !line_numbers.insert(source.line_no) {
                return Err(DomainError::BalanceInvariant("交付行 ID 或行号重复".into()));
            }
            lines.push(ShipmentLine {
                id: crate::domain::ids::new_id(),
                shipment_id: shipment.id,
                sales_delivery_line_id: source.id,
                line_no: source.line_no,
                sku_id: source.sku_id,
                reel_id: source.reel_id,
                lot_code: source.lot_code.clone(),
                shipped_qty: source.delivered_qty.value(),
                unit_code: unit_code.clone(),
                version: 1,
            });
        }
        for line in &lines {
            line.validate()?;
        }
        Ok((shipment, lines))
    }

    pub fn validate(&self) -> Result<(), DomainError> {
        if self.document_no.trim().is_empty()
            || self.created_at.trim().is_empty()
            || self.updated_at.trim().is_empty()
        {
            return Err(DomainError::BalanceInvariant(
                "物流单缺少单号或审计时间".into(),
            ));
        }
        validate_version(self.version, "shipment.version")
    }

    pub fn transition_to(
        &mut self,
        next: ShipmentStatus,
        updated_at: String,
    ) -> Result<(), DomainError> {
        if !self.status.can_transition_to(next) {
            return Err(DomainError::BalanceInvariant(format!(
                "物流单 {} 不能从 {} 变更为 {}",
                self.document_no,
                self.status.as_code(),
                next.as_code()
            )));
        }
        if updated_at.trim().is_empty() {
            return Err(DomainError::BalanceInvariant("物流单缺少状态时间".into()));
        }
        self.status = next;
        self.updated_at = updated_at;
        self.version += 1;
        self.validate()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShipmentLine {
    pub id: DocumentId,
    pub shipment_id: DocumentId,
    pub sales_delivery_line_id: DocumentId,
    pub line_no: i32,
    pub sku_id: SkuId,
    pub reel_id: Option<ReelId>,
    pub lot_code: Option<String>,
    pub shipped_qty: Decimal,
    pub unit_code: String,
    pub version: i64,
}

impl ShipmentLine {
    pub fn validate(&self) -> Result<(), DomainError> {
        if self.line_no <= 0 || self.unit_code.trim().is_empty() {
            return Err(DomainError::BalanceInvariant(
                "物流行缺少有效行号或单位".into(),
            ));
        }
        validate_quantity(self.shipped_qty, true, "shipped_qty")?;
        validate_version(self.version, "shipment_line.version")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackingEvent {
    pub id: DocumentId,
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub shipment_id: DocumentId,
    pub sequence: i64,
    pub event_type: String,
    pub status: ShipmentStatus,
    pub description: Option<String>,
    pub location: Option<String>,
    pub occurred_at: String,
    pub recorded_by: UserId,
    pub recorded_at: String,
}

impl TrackingEvent {
    pub fn validate(&self) -> Result<(), DomainError> {
        if self.event_type.trim().is_empty()
            || self.occurred_at.trim().is_empty()
            || self.recorded_at.trim().is_empty()
            || self.sequence < 0
        {
            return Err(DomainError::BalanceInvariant(
                "物流事件缺少类型、时间或有效序号".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignoffStatus {
    Draft,
    Confirmed,
}

impl SignoffStatus {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Confirmed => "confirmed",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "draft" => Some(Self::Draft),
            "confirmed" => Some(Self::Confirmed),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliverySignoff {
    pub id: DocumentId,
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub shipment_id: DocumentId,
    pub receiver_name: String,
    pub signed_at: Option<String>,
    pub note: Option<String>,
    pub status: SignoffStatus,
    pub version: i64,
}

impl DeliverySignoff {
    pub fn validate(&self) -> Result<(), DomainError> {
        validate_version(self.version, "signoff.version")?;
        if self.status == SignoffStatus::Confirmed
            && (self.receiver_name.trim().is_empty()
                || self
                    .signed_at
                    .as_deref()
                    .is_none_or(|value| value.trim().is_empty()))
        {
            return Err(DomainError::BalanceInvariant(
                "已确认签收必须记录签收人和签收时间".into(),
            ));
        }
        Ok(())
    }

    /// 确认后正文（含全部签收行）不可变。数量等式与一一对应在确认前校验。
    pub fn confirm(
        &mut self,
        signed_at: String,
        shipment_lines: &[ShipmentLine],
        signoff_lines: &[SignoffLine],
    ) -> Result<(), DomainError> {
        if self.status != SignoffStatus::Draft {
            return Err(DomainError::BalanceInvariant("签收已确认，不能修改".into()));
        }
        if self.receiver_name.trim().is_empty() || signed_at.trim().is_empty() {
            return Err(DomainError::BalanceInvariant(
                "签收确认缺少签收人或签收时间".into(),
            ));
        }
        validate_signoff_lines(shipment_lines, signoff_lines)?;
        self.signed_at = Some(signed_at);
        self.status = SignoffStatus::Confirmed;
        self.version += 1;
        self.validate()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignoffLine {
    pub id: DocumentId,
    pub signoff_id: DocumentId,
    pub shipment_line_id: DocumentId,
    pub signed_qty: Decimal,
    pub refused_qty: Decimal,
    pub unresolved_qty: Decimal,
    pub version: i64,
}

impl SignoffLine {
    pub fn validate(&self) -> Result<(), DomainError> {
        validate_quantity(self.signed_qty, false, "signed_qty")?;
        validate_quantity(self.refused_qty, false, "refused_qty")?;
        validate_quantity(self.unresolved_qty, false, "unresolved_qty")?;
        validate_version(self.version, "signoff_line.version")
    }

    pub fn validate_against(&self, shipped: &ShipmentLine) -> Result<(), DomainError> {
        self.validate()?;
        if self.shipment_line_id != shipped.id {
            return Err(DomainError::BalanceInvariant(
                "签收行与原物流行引用不一致".into(),
            ));
        }
        if self.signed_qty + self.refused_qty + self.unresolved_qty != shipped.shipped_qty {
            return Err(DomainError::BalanceInvariant(format!(
                "签收数量等式不成立：物流行 {}",
                shipped.line_no
            )));
        }
        Ok(())
    }
}

pub fn validate_signoff_lines(
    shipment_lines: &[ShipmentLine],
    signoff_lines: &[SignoffLine],
) -> Result<(), DomainError> {
    if shipment_lines.is_empty() || shipment_lines.len() != signoff_lines.len() {
        return Err(DomainError::BalanceInvariant(
            "签收必须与每个物流行一一对应".into(),
        ));
    }
    let shipped: HashSet<_> = shipment_lines.iter().map(|line| line.id).collect();
    if shipped.len() != shipment_lines.len() {
        return Err(DomainError::BalanceInvariant("物流行 ID 重复".into()));
    }
    let mut seen = HashSet::new();
    for line in signoff_lines {
        if !seen.insert(line.shipment_line_id) {
            return Err(DomainError::BalanceInvariant("签收行重复".into()));
        }
        let source = shipment_lines
            .iter()
            .find(|source| source.id == line.shipment_line_id)
            .ok_or_else(|| DomainError::BalanceInvariant("签收引用了未知物流行".into()))?;
        line.validate_against(source)?;
    }
    if seen != shipped {
        return Err(DomainError::BalanceInvariant("签收行集合不完整".into()));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryExceptionType {
    Shortage,
    Damage,
    Refusal,
    Other,
}

impl DeliveryExceptionType {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::Shortage => "shortage",
            Self::Damage => "damage",
            Self::Refusal => "refusal",
            Self::Other => "other",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "shortage" => Some(Self::Shortage),
            "damage" => Some(Self::Damage),
            "refusal" => Some(Self::Refusal),
            "other" => Some(Self::Other),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryExceptionStatus {
    Open,
    Resolved,
}

impl DeliveryExceptionStatus {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Resolved => "resolved",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "open" => Some(Self::Open),
            "resolved" => Some(Self::Resolved),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryException {
    pub id: DocumentId,
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub shipment_id: DocumentId,
    pub signoff_line_id: Option<DocumentId>,
    pub exception_type: DeliveryExceptionType,
    pub description: String,
    pub status: DeliveryExceptionStatus,
    pub resolution_note: Option<String>,
    pub version: i64,
    pub created_by: UserId,
    pub created_at: String,
    pub resolved_by: Option<UserId>,
    pub resolved_at: Option<String>,
}

impl DeliveryException {
    pub fn validate(&self) -> Result<(), DomainError> {
        if self.description.trim().is_empty() || self.created_at.trim().is_empty() {
            return Err(DomainError::BalanceInvariant(
                "物流异常缺少描述或创建时间".into(),
            ));
        }
        validate_version(self.version, "exception.version")?;
        if self.status == DeliveryExceptionStatus::Resolved
            && (self
                .resolution_note
                .as_deref()
                .is_none_or(|v| v.trim().is_empty())
                || self.resolved_by.is_none()
                || self
                    .resolved_at
                    .as_deref()
                    .is_none_or(|v| v.trim().is_empty()))
        {
            return Err(DomainError::BalanceInvariant(
                "已解决异常缺少解决说明、操作者或时间".into(),
            ));
        }
        Ok(())
    }

    pub fn resolve(
        &mut self,
        resolution_note: String,
        resolved_by: UserId,
        resolved_at: String,
    ) -> Result<(), DomainError> {
        if self.status != DeliveryExceptionStatus::Open {
            return Err(DomainError::BalanceInvariant(
                "异常已解决，不能重复处理".into(),
            ));
        }
        if resolution_note.trim().is_empty() || resolved_at.trim().is_empty() {
            return Err(DomainError::BalanceInvariant(
                "异常解决缺少说明或时间".into(),
            ));
        }
        self.resolution_note = Some(resolution_note);
        self.resolved_by = Some(resolved_by);
        self.resolved_at = Some(resolved_at);
        self.status = DeliveryExceptionStatus::Resolved;
        self.version += 1;
        self.validate()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceLink {
    pub id: DocumentId,
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub shipment_id: DocumentId,
    pub signoff_id: Option<DocumentId>,
    pub exception_id: Option<DocumentId>,
    pub attachment_id: DocumentId,
    pub created_by: UserId,
    pub created_at: String,
}

impl EvidenceLink {
    pub fn validate(&self) -> Result<(), DomainError> {
        if self.signoff_id.is_some() == self.exception_id.is_some()
            || self.created_at.trim().is_empty()
        {
            return Err(DomainError::BalanceInvariant(
                "证据必须且只能关联一份签收或一个异常".into(),
            ));
        }
        Ok(())
    }
}

fn validate_quantity(
    value: Decimal,
    positive: bool,
    field: &'static str,
) -> Result<(), DomainError> {
    if value < Decimal::ZERO || positive && value == Decimal::ZERO {
        return Err(DomainError::BalanceInvariant(format!(
            "{field} 必须为{}",
            if positive { "正数" } else { "非负数" }
        )));
    }
    if value.normalize().scale() > SCALE {
        return Err(DomainError::PrecisionExceeded {
            field,
            scale: SCALE,
        });
    }
    Ok(())
}

fn validate_version(version: i64, field: &'static str) -> Result<(), DomainError> {
    if version < 1 {
        return Err(DomainError::BalanceInvariant(format!("{field} 必须大于 0")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::ids::new_id;

    fn line(shipped: Decimal) -> ShipmentLine {
        ShipmentLine {
            id: new_id(),
            shipment_id: new_id(),
            sales_delivery_line_id: new_id(),
            line_no: 1,
            sku_id: new_id(),
            reel_id: None,
            lot_code: None,
            shipped_qty: shipped,
            unit_code: "m".into(),
            version: 1,
        }
    }

    #[test]
    fn signoff_quantities_are_exact_and_confirmation_is_immutable() {
        let shipped = line(Decimal::from(10));
        let mut signoff_line = SignoffLine {
            id: new_id(),
            signoff_id: new_id(),
            shipment_line_id: shipped.id,
            signed_qty: Decimal::from(6),
            refused_qty: Decimal::from(2),
            unresolved_qty: Decimal::from(2),
            version: 1,
        };
        signoff_line.validate_against(&shipped).unwrap();
        signoff_line.unresolved_qty = Decimal::from(3);
        assert!(signoff_line.validate_against(&shipped).is_err());
        signoff_line.unresolved_qty = Decimal::from(2);
        let mut signoff = DeliverySignoff {
            id: new_id(),
            tenant_id: new_id(),
            organization_id: new_id(),
            shipment_id: shipped.shipment_id,
            receiver_name: "签收人".into(),
            signed_at: None,
            note: None,
            status: SignoffStatus::Draft,
            version: 1,
        };
        signoff
            .confirm("2026-11-25T08:00:00Z".into(), &[shipped], &[signoff_line])
            .unwrap();
        assert!(signoff.confirm("later".into(), &[], &[]).is_err());
        assert_eq!(signoff.version, 2);
    }

    #[test]
    fn shipment_transitions_are_strict_and_closed_is_terminal() {
        let mut shipment = Shipment::draft(
            new_id(),
            new_id(),
            new_id(),
            new_id(),
            "SH-TEST".into(),
            None,
            None,
            new_id(),
            "2026-11-25T08:00:00Z".into(),
        )
        .unwrap();
        assert!(shipment
            .transition_to(ShipmentStatus::Signed, "now".into())
            .is_err());
        shipment
            .transition_to(ShipmentStatus::InTransit, "now".into())
            .unwrap();
        shipment
            .transition_to(ShipmentStatus::Exception, "now".into())
            .unwrap();
        shipment
            .transition_to(ShipmentStatus::Closed, "now".into())
            .unwrap();
        assert!(shipment
            .transition_to(ShipmentStatus::InTransit, "later".into())
            .is_err());
        assert_eq!(shipment.version, 4);
    }
}
