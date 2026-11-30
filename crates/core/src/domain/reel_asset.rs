//! 可重复使用的盘具资产、借还生命周期与可退押金负债台账。

use super::ids::{new_id, DocumentId, OrganizationId, PartnerId, TenantId, UserId};
use super::quantity::Money;
use crate::domain::DomainError;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReelAssetStatus {
    #[default]
    Available,
    Lent,
    Lost,
    Scrapped,
}

impl ReelAssetStatus {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::Available => "available",
            Self::Lent => "lent",
            Self::Lost => "lost",
            Self::Scrapped => "scrapped",
        }
    }

    pub fn parse(code: &str) -> Option<Self> {
        match code {
            "available" => Some(Self::Available),
            "lent" => Some(Self::Lent),
            "lost" => Some(Self::Lost),
            "scrapped" => Some(Self::Scrapped),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReelAssetEventKind {
    #[default]
    Created,
    Lent,
    Returned,
    Lost,
    Scrapped,
    DepositReceived,
    DepositRefunded,
    DepositForfeited,
}

impl ReelAssetEventKind {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Lent => "lent",
            Self::Returned => "returned",
            Self::Lost => "lost",
            Self::Scrapped => "scrapped",
            Self::DepositReceived => "deposit_received",
            Self::DepositRefunded => "deposit_refunded",
            Self::DepositForfeited => "deposit_forfeited",
        }
    }

    pub fn parse(code: &str) -> Option<Self> {
        match code {
            "created" => Some(Self::Created),
            "lent" => Some(Self::Lent),
            "returned" => Some(Self::Returned),
            "lost" => Some(Self::Lost),
            "scrapped" => Some(Self::Scrapped),
            "deposit_received" => Some(Self::DepositReceived),
            "deposit_refunded" => Some(Self::DepositRefunded),
            "deposit_forfeited" => Some(Self::DepositForfeited),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReelAsset {
    pub id: DocumentId,
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub asset_code: String,
    pub specification: Option<String>,
    pub owner_partner_id: Option<PartnerId>,
    pub deposit_amount: Money,
    pub status: ReelAssetStatus,
    pub open_loan_id: Option<DocumentId>,
    pub version: i64,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
}

impl ReelAsset {
    pub fn new(
        tenant_id: TenantId,
        organization_id: OrganizationId,
        asset_code: &str,
        specification: Option<String>,
        owner_partner_id: Option<PartnerId>,
        deposit_amount: Money,
    ) -> Result<Self, DomainError> {
        let asset_code = asset_code.trim();
        if asset_code.is_empty() || asset_code.chars().count() > 80 {
            return Err(DomainError::BalanceInvariant(
                "盘具编码不能为空且不能超过 80 个字符".into(),
            ));
        }
        if deposit_amount.value() < rust_decimal::Decimal::ZERO {
            return Err(DomainError::Negative {
                field: "deposit_amount",
            });
        }
        let specification = specification
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        let now = OffsetDateTime::now_utc();
        Ok(Self {
            id: new_id(),
            tenant_id,
            organization_id,
            asset_code: asset_code.into(),
            specification,
            owner_partner_id,
            deposit_amount,
            status: ReelAssetStatus::Available,
            open_loan_id: None,
            version: 1,
            created_at: now,
            updated_at: now,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReelAssetDeposit {
    pub asset_id: DocumentId,
    /// 企业尚未偿还的押金，属于负债，始终非负。
    pub balance: Money,
    pub received_total: Money,
    pub refunded_total: Money,
    pub forfeited_total: Money,
}

impl ReelAssetDeposit {
    pub fn empty(asset_id: DocumentId) -> Self {
        Self {
            asset_id,
            balance: Money::ZERO,
            received_total: Money::ZERO,
            refunded_total: Money::ZERO,
            forfeited_total: Money::ZERO,
        }
    }

    pub fn receive(&mut self, amount: Money) -> Result<(), DomainError> {
        if amount.value() < rust_decimal::Decimal::ZERO {
            return Err(DomainError::Negative {
                field: "deposit_amount",
            });
        }
        self.balance = self.balance + amount;
        self.received_total = self.received_total + amount;
        Ok(())
    }

    pub fn refund(&mut self) -> Result<Money, DomainError> {
        let amount = self.balance;
        self.balance = Money::ZERO;
        self.refunded_total = self.refunded_total + amount;
        Ok(amount)
    }

    pub fn forfeit(&mut self) -> Result<Money, DomainError> {
        let amount = self.balance;
        self.balance = Money::ZERO;
        self.forfeited_total = self.forfeited_total + amount;
        Ok(amount)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReelAssetEvent {
    pub id: DocumentId,
    pub asset_id: DocumentId,
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub loan_id: Option<DocumentId>,
    pub kind: ReelAssetEventKind,
    pub partner_id: Option<PartnerId>,
    pub amount: Money,
    pub reason: Option<String>,
    pub actor_user_id: UserId,
    pub occurred_at: OffsetDateTime,
}

impl ReelAssetEvent {
    pub fn new(
        asset: &ReelAsset,
        kind: ReelAssetEventKind,
        loan_id: Option<DocumentId>,
        partner_id: Option<PartnerId>,
        amount: Money,
        reason: Option<String>,
        actor_user_id: UserId,
    ) -> Self {
        Self {
            id: new_id(),
            asset_id: asset.id,
            tenant_id: asset.tenant_id,
            organization_id: asset.organization_id,
            loan_id,
            kind,
            partner_id,
            amount,
            reason,
            actor_user_id,
            occurred_at: OffsetDateTime::now_utc(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReelAssetState {
    pub asset: ReelAsset,
    pub deposit: ReelAssetDeposit,
    pub events: Vec<ReelAssetEvent>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompanySettings {
    pub tenant_id: TenantId,
    pub reel_asset_lending: bool,
    pub version: i64,
}

impl CompanySettings {
    pub fn disabled(tenant_id: TenantId) -> Self {
        Self {
            tenant_id,
            reel_asset_lending: false,
            version: 1,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReelAssetAction {
    Lend,
    Return,
    Lose,
    Scrap,
}

impl ReelAssetAction {
    pub fn event_kind(self) -> ReelAssetEventKind {
        match self {
            Self::Lend => ReelAssetEventKind::Lent,
            Self::Return => ReelAssetEventKind::Returned,
            Self::Lose => ReelAssetEventKind::Lost,
            Self::Scrap => ReelAssetEventKind::Scrapped,
        }
    }
}

impl ReelAssetState {
    pub fn validate_appended_events(&self, previous: &Self) -> Result<(), DomainError> {
        if self.asset.id != previous.asset.id
            || self.events.len() <= previous.events.len()
            || self.events[..previous.events.len()] != *previous.events.as_slice()
        {
            return Err(DomainError::BalanceInvariant(
                "盘具历史只能原样保留并追加新事件".into(),
            ));
        }
        let loan_id = match (previous.asset.status, self.asset.status) {
            (ReelAssetStatus::Available, ReelAssetStatus::Lent) => self.asset.open_loan_id,
            _ => previous.asset.open_loan_id,
        };
        let partner_id = previous
            .events
            .iter()
            .rev()
            .find(|event| event.kind == ReelAssetEventKind::Lent)
            .and_then(|event| event.partner_id);
        let (kind, partner_id, deposit_kind, deposit_amount) =
            match (previous.asset.status, self.asset.status) {
                (ReelAssetStatus::Available, ReelAssetStatus::Lent) => (
                    ReelAssetEventKind::Lent,
                    self.events[previous.events.len()].partner_id,
                    ReelAssetEventKind::DepositReceived,
                    self.asset.deposit_amount,
                ),
                (ReelAssetStatus::Available, ReelAssetStatus::Scrapped) => (
                    ReelAssetEventKind::Scrapped,
                    self.asset.owner_partner_id,
                    ReelAssetEventKind::DepositForfeited,
                    Money::ZERO,
                ),
                (ReelAssetStatus::Lent, ReelAssetStatus::Available) => (
                    ReelAssetEventKind::Returned,
                    partner_id,
                    ReelAssetEventKind::DepositRefunded,
                    previous.deposit.balance,
                ),
                (ReelAssetStatus::Lent, ReelAssetStatus::Lost) => (
                    ReelAssetEventKind::Lost,
                    partner_id,
                    ReelAssetEventKind::DepositForfeited,
                    previous.deposit.balance,
                ),
                (ReelAssetStatus::Lent, ReelAssetStatus::Scrapped) => (
                    ReelAssetEventKind::Scrapped,
                    partner_id,
                    ReelAssetEventKind::DepositForfeited,
                    previous.deposit.balance,
                ),
                _ => return Err(DomainError::BalanceInvariant("盘具状态转换不合法".into())),
            };
        let appended = &self.events[previous.events.len()..];
        if (kind == ReelAssetEventKind::Lent || previous.asset.status == ReelAssetStatus::Lent)
            && partner_id.is_none()
        {
            return Err(DomainError::BalanceInvariant(
                "盘具借还或报废事件缺少往来单位".into(),
            ));
        }
        let expected_len = if deposit_amount.is_zero() { 1 } else { 2 };
        if appended.len() != expected_len {
            return Err(DomainError::BalanceInvariant(
                "盘具状态事件与押金事件必须成对追加".into(),
            ));
        }
        let lifecycle = &appended[0];
        if lifecycle.kind != kind
            || lifecycle.loan_id != loan_id
            || lifecycle.partner_id != partner_id
            || !lifecycle.amount.is_zero()
        {
            return Err(DomainError::BalanceInvariant(
                "盘具生命周期事件与状态或借次不匹配".into(),
            ));
        }
        if matches!(
            kind,
            ReelAssetEventKind::Lost | ReelAssetEventKind::Scrapped
        ) && lifecycle
            .reason
            .as_deref()
            .is_none_or(|reason| reason.trim().is_empty())
        {
            return Err(DomainError::BalanceInvariant(
                "遗失或报废事件必须填写原因".into(),
            ));
        }
        if expected_len == 2 {
            let deposit = &appended[1];
            if deposit.kind != deposit_kind
                || deposit.loan_id != loan_id
                || deposit.partner_id != partner_id
                || deposit.amount != deposit_amount
                || deposit.reason.is_some()
            {
                return Err(DomainError::BalanceInvariant(
                    "押金事件与生命周期事件或金额不匹配".into(),
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal::Decimal;
    use uuid::Uuid;

    fn asset() -> ReelAsset {
        ReelAsset::new(
            Uuid::now_v7(),
            Uuid::now_v7(),
            " DRUM-001 ",
            Some(" 木盘 ".into()),
            None,
            Money::new(Decimal::new(5000, 2), "deposit").unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn lifecycle_is_strict_and_deposit_is_a_conserved_liability() {
        let mut state = ReelAssetState {
            asset: asset(),
            deposit: ReelAssetDeposit::empty(asset().id),
            events: Vec::new(),
        };
        state.deposit = ReelAssetDeposit::empty(state.asset.id);
        assert_eq!(state.asset.asset_code, "DRUM-001");
        assert_eq!(state.asset.specification.as_deref(), Some("木盘"));
        let deposit = state.asset.deposit_amount;
        state.deposit.receive(deposit).unwrap();
        assert_eq!(state.deposit.balance, deposit);
        assert_eq!(state.deposit.refund().unwrap(), deposit);
        assert_eq!(state.deposit.balance, Money::ZERO);
        assert_eq!(state.deposit.received_total, state.deposit.refunded_total);

        state.deposit.receive(deposit).unwrap();
        assert_eq!(state.deposit.forfeit().unwrap(), deposit);
        assert_eq!(
            state.deposit.received_total,
            state.deposit.balance + state.deposit.refunded_total + state.deposit.forfeited_total
        );
        assert_eq!(state.deposit.balance, Money::ZERO);
    }

    #[test]
    fn codes_round_trip_and_unknown_codes_are_rejected() {
        for status in [
            ReelAssetStatus::Available,
            ReelAssetStatus::Lent,
            ReelAssetStatus::Lost,
            ReelAssetStatus::Scrapped,
        ] {
            assert_eq!(ReelAssetStatus::parse(status.as_code()), Some(status));
        }
        for kind in [
            ReelAssetEventKind::Created,
            ReelAssetEventKind::Lent,
            ReelAssetEventKind::Returned,
            ReelAssetEventKind::Lost,
            ReelAssetEventKind::Scrapped,
            ReelAssetEventKind::DepositReceived,
            ReelAssetEventKind::DepositRefunded,
            ReelAssetEventKind::DepositForfeited,
        ] {
            assert_eq!(ReelAssetEventKind::parse(kind.as_code()), Some(kind));
        }
        assert_eq!(ReelAssetStatus::parse("deleted"), None);
        assert!(
            ReelAsset::new(Uuid::now_v7(), Uuid::now_v7(), " ", None, None, Money::ZERO).is_err()
        );
    }

    #[test]
    fn appended_events_require_matching_deposit_and_loan_lineage() {
        let mut previous = ReelAssetState {
            asset: asset(),
            deposit: ReelAssetDeposit::empty(asset().id),
            events: Vec::new(),
        };
        previous.deposit = ReelAssetDeposit::empty(previous.asset.id);
        previous.events.push(ReelAssetEvent::new(
            &previous.asset,
            ReelAssetEventKind::Created,
            None,
            None,
            Money::ZERO,
            None,
            Uuid::now_v7(),
        ));
        let partner_id = Uuid::now_v7();
        let loan_id = new_id();
        let mut lent = previous.clone();
        lent.asset.status = ReelAssetStatus::Lent;
        lent.asset.open_loan_id = Some(loan_id);
        lent.deposit.receive(lent.asset.deposit_amount).unwrap();
        lent.events.push(ReelAssetEvent::new(
            &lent.asset,
            ReelAssetEventKind::Lent,
            Some(loan_id),
            Some(partner_id),
            Money::ZERO,
            None,
            Uuid::now_v7(),
        ));
        lent.events.push(ReelAssetEvent::new(
            &lent.asset,
            ReelAssetEventKind::DepositReceived,
            Some(loan_id),
            Some(partner_id),
            lent.asset.deposit_amount,
            None,
            Uuid::now_v7(),
        ));
        lent.validate_appended_events(&previous).unwrap();

        previous.asset.status = ReelAssetStatus::Lent;
        previous.asset.open_loan_id = Some(loan_id);
        previous
            .deposit
            .receive(previous.asset.deposit_amount)
            .unwrap();
        previous.events.push(ReelAssetEvent::new(
            &previous.asset,
            ReelAssetEventKind::Lent,
            Some(loan_id),
            Some(partner_id),
            Money::ZERO,
            None,
            Uuid::now_v7(),
        ));
        previous.events.push(ReelAssetEvent::new(
            &previous.asset,
            ReelAssetEventKind::DepositReceived,
            Some(loan_id),
            Some(partner_id),
            previous.asset.deposit_amount,
            None,
            Uuid::now_v7(),
        ));

        let mut next = previous.clone();
        next.asset.status = ReelAssetStatus::Scrapped;
        next.asset.open_loan_id = None;
        let forfeited = next.deposit.forfeit().unwrap();
        next.events.push(ReelAssetEvent::new(
            &next.asset,
            ReelAssetEventKind::Scrapped,
            Some(loan_id),
            Some(partner_id),
            Money::ZERO,
            Some("借出期间报废".into()),
            Uuid::now_v7(),
        ));
        next.events.push(ReelAssetEvent::new(
            &next.asset,
            ReelAssetEventKind::DepositForfeited,
            Some(loan_id),
            Some(partner_id),
            forfeited,
            None,
            Uuid::now_v7(),
        ));
        next.validate_appended_events(&previous).unwrap();

        let mut missing_deposit = next.clone();
        missing_deposit.events.pop();
        assert!(missing_deposit.validate_appended_events(&previous).is_err());

        let mut lost_lineage = next.clone();
        lost_lineage.events[previous.events.len()].loan_id = None;
        assert!(lost_lineage.validate_appended_events(&previous).is_err());

        let mut wrong_partner = next;
        wrong_partner.events[previous.events.len() + 1].partner_id = Some(Uuid::now_v7());
        assert!(wrong_partner.validate_appended_events(&previous).is_err());
    }
}
