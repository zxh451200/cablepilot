//! 财务往来：收付款头、跨单分配、整笔冲销与应收应付账龄。

use super::ids::{DocumentId, OrganizationId, PartnerId, TenantId};
use super::purchase::{FinanceDirection, FinanceDocument};
use super::quantity::Money;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use time::{Date, OffsetDateTime};
use uuid::Uuid;

time::serde::format_description!(date_format, Date, "[year]-[month]-[day]");

/// 收付款状态。已过账的金额和分配不可修改；冲销新增反向流水并更新原流水状态。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinancePaymentStatus {
    #[default]
    Posted,
    Reversed,
}

impl FinancePaymentStatus {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::Posted => "posted",
            Self::Reversed => "reversed",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "posted" => Some(Self::Posted),
            "reversed" => Some(Self::Reversed),
            _ => None,
        }
    }
}

/// 收付款头。`finance_document_id` 仅保留旧单笔接口的主核销单据；
/// 跨单收付以 `allocations` 为权威，该字段为 None。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinancePayment {
    pub id: DocumentId,
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub finance_document_id: Option<DocumentId>,
    pub direction: FinanceDirection,
    pub partner_id: Option<PartnerId>,
    /// 收付款总额，始终为正；反向分配记录在 allocation.amount。
    pub amount: Money,
    pub method: String,
    pub note: Option<String>,
    pub paid_at: OffsetDateTime,
    pub correlation_id: Uuid,
    #[serde(default)]
    pub status: FinancePaymentStatus,
    /// 非空表示这是针对某笔收付款的整笔反向流水。
    pub reversal_of_id: Option<DocumentId>,
    pub reversed_at: Option<OffsetDateTime>,
}

/// 一笔收付款对一张应收/应付的分配。正向分配为正，冲销分配为负。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaymentAllocation {
    pub id: DocumentId,
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub payment_id: DocumentId,
    pub finance_document_id: DocumentId,
    pub amount: Money,
    pub created_at: OffsetDateTime,
}

/// 调用方提交的分配，不包含由服务补齐的租户、组织、流水和审计字段。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewPaymentAllocation {
    pub finance_document_id: DocumentId,
    pub amount: Decimal,
}

/// 收付款及同一事务内更新的全部单据。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinancePaymentResult {
    pub payment: FinancePayment,
    pub allocations: Vec<PaymentAllocation>,
    pub documents: Vec<FinanceDocument>,
}

/// 账龄区间。未到期包含到期日当天；未设到期日单列，不伪装成未逾期。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum AgingBucket {
    NotDue,
    #[serde(rename = "1_30")]
    Days1To30,
    #[serde(rename = "31_60")]
    Days31To60,
    #[serde(rename = "61_90")]
    Days61To90,
    #[serde(rename = "over_90")]
    Over90,
    Undated,
}

impl AgingBucket {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::NotDue => "not_due",
            Self::Days1To30 => "1_30",
            Self::Days31To60 => "31_60",
            Self::Days61To90 => "61_90",
            Self::Over90 => "over_90",
            Self::Undated => "undated",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "not_due" => Some(Self::NotDue),
            "1_30" => Some(Self::Days1To30),
            "31_60" => Some(Self::Days31To60),
            "61_90" => Some(Self::Days61To90),
            "over_90" => Some(Self::Over90),
            "undated" => Some(Self::Undated),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::NotDue => "未到期",
            Self::Days1To30 => "1–30 天",
            Self::Days31To60 => "31–60 天",
            Self::Days61To90 => "61–90 天",
            Self::Over90 => "90 天以上",
            Self::Undated => "未设到期日",
        }
    }

    pub fn for_overdue_days(days: i64) -> Self {
        match days {
            0..=30 => Self::Days1To30,
            31..=60 => Self::Days31To60,
            61..=90 => Self::Days61To90,
            _ => Self::Over90,
        }
    }
}

/// 账龄查询条件。日期均为含边界的日历日。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinanceAgingQuery {
    pub as_of: Date,
    #[serde(default)]
    pub direction: Option<FinanceDirection>,
    #[serde(default)]
    pub partner_id: Option<PartnerId>,
    #[serde(default)]
    pub due_from: Option<Date>,
    #[serde(default)]
    pub due_to: Option<Date>,
    #[serde(default)]
    pub bucket: Option<AgingBucket>,
}

/// 未核销项目及其账龄快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinanceAgingItem {
    pub document: FinanceDocument,
    pub outstanding: Money,
    pub days_overdue: Option<i64>,
    pub bucket: AgingBucket,
}

/// 账龄表及按区间汇总的未结金额。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinanceAgingReport {
    #[serde(with = "date_format")]
    pub as_of: Date,
    pub items: Vec<FinanceAgingItem>,
    pub buckets: BTreeMap<AgingBucket, Money>,
    pub receivable_total: Money,
    pub payable_total: Money,
    pub overdue_total: Money,
}

impl FinanceAgingReport {
    pub fn empty(as_of: Date) -> Self {
        Self {
            as_of,
            items: Vec::new(),
            buckets: [
                AgingBucket::NotDue,
                AgingBucket::Days1To30,
                AgingBucket::Days31To60,
                AgingBucket::Days61To90,
                AgingBucket::Over90,
                AgingBucket::Undated,
            ]
            .into_iter()
            .map(|bucket| (bucket, Money::ZERO))
            .collect(),
            receivable_total: Money::ZERO,
            payable_total: Money::ZERO,
            overdue_total: Money::ZERO,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn legacy_payment_json_remains_replayable() {
        let id = Uuid::now_v7();
        let document_id = Uuid::now_v7();
        let paid_at = OffsetDateTime::parse(
            "2025-01-01T00:00:00Z",
            &time::format_description::well_known::Rfc3339,
        )
        .unwrap();
        let payment: FinancePayment = serde_json::from_value(json!({
            "id": id,
            "tenant_id": Uuid::now_v7(),
            "organization_id": Uuid::now_v7(),
            "finance_document_id": document_id,
            "direction": "receivable",
            "partner_id": null,
            "amount": "10.000000",
            "method": "bank",
            "note": null,
            "paid_at": serde_json::to_value(paid_at).unwrap(),
            "correlation_id": Uuid::now_v7()
        }))
        .unwrap();
        assert_eq!(payment.finance_document_id, Some(document_id));
        assert_eq!(payment.status, FinancePaymentStatus::Posted);
        assert_eq!(payment.reversal_of_id, None);
        assert_eq!(payment.reversed_at, None);
    }

    #[test]
    fn aging_bucket_codes_are_stable() {
        for (bucket, code) in [
            (AgingBucket::NotDue, "not_due"),
            (AgingBucket::Days1To30, "1_30"),
            (AgingBucket::Days31To60, "31_60"),
            (AgingBucket::Days61To90, "61_90"),
            (AgingBucket::Over90, "over_90"),
            (AgingBucket::Undated, "undated"),
        ] {
            assert_eq!(bucket.as_code(), code);
            assert_eq!(AgingBucket::from_code(code), Some(bucket));
            assert_eq!(serde_json::to_value(bucket).unwrap(), json!(code));
        }
        assert_eq!(AgingBucket::for_overdue_days(30), AgingBucket::Days1To30);
        assert_eq!(AgingBucket::for_overdue_days(31), AgingBucket::Days31To60);
        assert_eq!(AgingBucket::for_overdue_days(60), AgingBucket::Days31To60);
        assert_eq!(AgingBucket::for_overdue_days(61), AgingBucket::Days61To90);
        assert_eq!(AgingBucket::for_overdue_days(90), AgingBucket::Days61To90);
        assert_eq!(AgingBucket::for_overdue_days(91), AgingBucket::Over90);
    }
}
