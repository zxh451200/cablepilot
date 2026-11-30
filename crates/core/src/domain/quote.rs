//! 销售报价（规格 3.5、23.3）：报价单状态机 + 价格快照 + 转销售订单。
//!
//! 状态机（23.3）：draft → pending_approval → approved → sent → accepted / rejected / expired；
//! accepted 可转销售订单，转单后为 converted。当前没有定价策略引擎，显式提交报价时保守地一律进入待审批。
//! 价格快照在行上（unit_price），历史报价保留当时价格。

use crate::domain::ids::{
    DocumentId, OrganizationId, PartnerId, SkuId, TeamId, TenantId, UserId, WarehouseId,
};
use crate::domain::quantity::Money;
use crate::domain::DomainError;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// 报价单状态（23.3）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuoteStatus {
    Draft,
    PendingApproval,
    Approved,
    Sent,
    Accepted,
    Converted,
    Rejected,
    Expired,
}

impl QuoteStatus {
    pub fn as_code(self) -> &'static str {
        match self {
            QuoteStatus::Draft => "draft",
            QuoteStatus::PendingApproval => "pending_approval",
            QuoteStatus::Approved => "approved",
            QuoteStatus::Sent => "sent",
            QuoteStatus::Accepted => "accepted",
            QuoteStatus::Converted => "converted",
            QuoteStatus::Rejected => "rejected",
            QuoteStatus::Expired => "expired",
        }
    }

    /// 现有 migration 的 CHECK 不包含 converted；数据库保留 accepted，
    /// 转换关系由销售订单的来源标记重建，读取时再映射为 converted。
    pub fn storage_code(self) -> &'static str {
        match self {
            QuoteStatus::Converted => QuoteStatus::Accepted.as_code(),
            status => status.as_code(),
        }
    }

    pub fn from_code(code: &str) -> Option<QuoteStatus> {
        match code {
            "draft" => Some(QuoteStatus::Draft),
            "pending_approval" => Some(QuoteStatus::PendingApproval),
            "approved" => Some(QuoteStatus::Approved),
            "sent" => Some(QuoteStatus::Sent),
            "accepted" => Some(QuoteStatus::Accepted),
            "converted" => Some(QuoteStatus::Converted),
            "rejected" => Some(QuoteStatus::Rejected),
            "expired" => Some(QuoteStatus::Expired),
            _ => None,
        }
    }
}

/// 报价单头。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SalesQuote {
    pub id: DocumentId,
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub document_no: String,
    pub customer_id: PartnerId,
    pub warehouse_id: WarehouseId,
    /// 创建时写入认证用户；历史数据为 None，不会因负责人规则自动获权。
    #[serde(default)]
    pub owner_user_id: Option<UserId>,
    #[serde(default)]
    pub team_id: Option<TeamId>,
    pub document_date: String,
    /// 报价有效期（YYYY-MM-DD），过期不能转订单。
    pub valid_until: Option<String>,
    pub status: QuoteStatus,
    /// 转单后生成的销售订单；由订单来源标记重建，不新增数据库列。
    #[serde(default)]
    pub converted_order_id: Option<DocumentId>,
    pub note: Option<String>,
    pub version: i64,
}

impl SalesQuote {
    /// 销售订单中稳定、可追溯的报价来源标记。
    pub fn order_source_note(&self) -> String {
        format!(
            "CablePilot quote source: {} ({})",
            self.id, self.document_no
        )
    }

    /// 从订单备注解析报价 id；非报价来源订单返回 None。
    pub fn order_source_id(note: Option<&str>) -> Option<DocumentId> {
        let id = note?
            .strip_prefix("CablePilot quote source: ")?
            .split_whitespace()
            .next()?;
        uuid::Uuid::parse_str(id).ok()
    }
}

/// 报价行。unit_price 是当时的报价快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SalesQuoteLine {
    pub id: DocumentId,
    pub tenant_id: TenantId,
    pub sales_quote_id: DocumentId,
    pub line_no: i32,
    pub sku_id: SkuId,
    pub sku_code_snapshot: String,
    pub name_snapshot: String,
    pub base_unit_code: String,
    pub quoted_qty: crate::domain::quantity::Meters,
    pub unit_price: Money,
}

impl SalesQuote {
    /// 提交审批。当前缺少定价策略引擎，显式提交一律进入待审批，避免无审批绕过。
    pub fn submit(&mut self) -> Result<(), DomainError> {
        if self.status != QuoteStatus::Draft {
            return Err(DomainError::BalanceInvariant(format!(
                "报价单 {} 只有草稿可以提交审批（当前 {}）",
                self.document_no,
                self.status.as_code()
            )));
        }
        self.status = QuoteStatus::PendingApproval;
        self.version += 1;
        Ok(())
    }

    pub fn approve(&mut self) -> Result<(), DomainError> {
        if self.status != QuoteStatus::PendingApproval {
            return Err(DomainError::BalanceInvariant(format!(
                "报价单 {} 只有待审批状态可以审批通过（当前 {}）",
                self.document_no,
                self.status.as_code()
            )));
        }
        self.status = QuoteStatus::Approved;
        self.version += 1;
        Ok(())
    }

    /// 驳回待审批报价。与已发送报价的客户拒绝（`reject`）是不同动作。
    pub fn reject_approval(&mut self) -> Result<(), DomainError> {
        if self.status != QuoteStatus::PendingApproval {
            return Err(DomainError::BalanceInvariant(format!(
                "报价单 {} 只有待审批状态可以驳回（当前 {}）",
                self.document_no,
                self.status.as_code()
            )));
        }
        self.status = QuoteStatus::Rejected;
        self.version += 1;
        Ok(())
    }

    pub fn send(&mut self) -> Result<(), DomainError> {
        if self.status != QuoteStatus::Approved {
            return Err(DomainError::BalanceInvariant(format!(
                "报价单 {} 只有已审批状态可以发送（当前 {}）",
                self.document_no,
                self.status.as_code()
            )));
        }
        self.status = QuoteStatus::Sent;
        self.version += 1;
        Ok(())
    }

    pub fn accept(&mut self) -> Result<(), DomainError> {
        if self.status != QuoteStatus::Sent {
            return Err(DomainError::BalanceInvariant(format!(
                "报价单 {} 只有已发送状态可以接受（当前 {}）",
                self.document_no,
                self.status.as_code()
            )));
        }
        self.status = QuoteStatus::Accepted;
        self.version += 1;
        Ok(())
    }

    pub fn reject(&mut self) -> Result<(), DomainError> {
        if self.status != QuoteStatus::Sent {
            return Err(DomainError::BalanceInvariant(format!(
                "报价单 {} 只有已发送状态可以拒绝（当前 {}）",
                self.document_no,
                self.status.as_code()
            )));
        }
        self.status = QuoteStatus::Rejected;
        self.version += 1;
        Ok(())
    }

    /// 已接受报价成功生成订单后终结报价流程。重复转单必须拒绝。
    pub fn mark_converted(&mut self, order_id: DocumentId) -> Result<(), DomainError> {
        if self.status != QuoteStatus::Accepted || self.converted_order_id.is_some() {
            return Err(DomainError::BalanceInvariant(format!(
                "报价单 {} 只有已接受且未转换状态可以转订单（当前 {}）",
                self.document_no,
                self.status.as_code()
            )));
        }
        self.status = QuoteStatus::Converted;
        self.converted_order_id = Some(order_id);
        self.version += 1;
        Ok(())
    }
}

/// 建报价单的输入行。
#[derive(Debug, Clone)]
pub struct NewQuoteLine {
    pub sku_id: SkuId,
    pub quoted_qty: Decimal,
    pub unit_price: Decimal,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::ids::new_id;

    fn quote(status: QuoteStatus, version: i64) -> SalesQuote {
        SalesQuote {
            id: new_id(),
            tenant_id: new_id(),
            organization_id: new_id(),
            document_no: "QT-TEST".into(),
            customer_id: new_id(),
            warehouse_id: new_id(),
            owner_user_id: None,
            team_id: None,
            document_date: "2026-01-01".into(),
            valid_until: None,
            status,
            converted_order_id: None,
            note: None,
            version,
        }
    }

    #[test]
    fn status_codes_round_trip_including_approval_states() {
        let statuses = [
            QuoteStatus::Draft,
            QuoteStatus::PendingApproval,
            QuoteStatus::Approved,
            QuoteStatus::Sent,
            QuoteStatus::Accepted,
            QuoteStatus::Converted,
            QuoteStatus::Rejected,
            QuoteStatus::Expired,
        ];
        for status in statuses {
            assert_eq!(QuoteStatus::from_code(status.as_code()), Some(status));
            assert_eq!(
                serde_json::to_string(&status).unwrap(),
                format!("\"{}\"", status.as_code())
            );
            assert_eq!(
                serde_json::from_str::<QuoteStatus>(&format!("\"{}\"", status.as_code())).unwrap(),
                status
            );
        }
        assert_eq!(QuoteStatus::from_code("pending"), None);
        assert_eq!(QuoteStatus::from_code("unknown"), None);
    }

    #[test]
    fn submit_approve_send_accept_advance_status_and_version() {
        let mut quote = quote(QuoteStatus::Draft, 1);

        quote.submit().unwrap();
        assert_eq!(quote.status, QuoteStatus::PendingApproval);
        assert_eq!(quote.version, 2);
        quote.approve().unwrap();
        assert_eq!(quote.status, QuoteStatus::Approved);
        assert_eq!(quote.version, 3);
        quote.send().unwrap();
        assert_eq!(quote.status, QuoteStatus::Sent);
        assert_eq!(quote.version, 4);
        quote.accept().unwrap();
        assert_eq!(quote.status, QuoteStatus::Accepted);
        assert_eq!(quote.version, 5);
    }

    #[test]
    fn pending_quote_can_be_rejected_without_sending() {
        let mut quote = quote(QuoteStatus::PendingApproval, 2);

        quote.reject_approval().unwrap();
        assert_eq!(quote.status, QuoteStatus::Rejected);
        assert_eq!(quote.version, 3);
        assert!(quote.send().is_err());
    }

    #[test]
    fn invalid_transitions_do_not_change_status_or_version() {
        type Action = fn(&mut SalesQuote) -> Result<(), DomainError>;
        let invalid: &[(QuoteStatus, Action)] = &[
            (QuoteStatus::Draft, SalesQuote::approve),
            (QuoteStatus::Draft, SalesQuote::send),
            (QuoteStatus::Draft, SalesQuote::accept),
            (QuoteStatus::Draft, SalesQuote::reject),
            (QuoteStatus::Draft, SalesQuote::reject_approval),
            (QuoteStatus::PendingApproval, SalesQuote::submit),
            (QuoteStatus::PendingApproval, SalesQuote::send),
            (QuoteStatus::PendingApproval, SalesQuote::accept),
            (QuoteStatus::PendingApproval, SalesQuote::reject),
            (QuoteStatus::Approved, SalesQuote::submit),
            (QuoteStatus::Approved, SalesQuote::approve),
            (QuoteStatus::Approved, SalesQuote::accept),
            (QuoteStatus::Approved, SalesQuote::reject),
            (QuoteStatus::Sent, SalesQuote::submit),
            (QuoteStatus::Sent, SalesQuote::approve),
            (QuoteStatus::Sent, SalesQuote::send),
            (QuoteStatus::Accepted, SalesQuote::submit),
            (QuoteStatus::Accepted, SalesQuote::send),
            (QuoteStatus::Accepted, SalesQuote::accept),
            (QuoteStatus::Accepted, SalesQuote::reject),
            (QuoteStatus::Converted, SalesQuote::send),
            (QuoteStatus::Converted, SalesQuote::accept),
            (QuoteStatus::Rejected, SalesQuote::send),
            (QuoteStatus::Expired, SalesQuote::approve),
        ];
        for &(status, action) in invalid {
            let mut quote = quote(status, 7);
            assert!(
                action(&mut quote).is_err(),
                "状态 {} 不应允许该动作",
                status.as_code()
            );
            assert_eq!(quote.status, status);
            assert_eq!(quote.version, 7);
        }

        let mut rejected = quote(QuoteStatus::Sent, 4);
        rejected.reject().unwrap();
        assert_eq!(rejected.status, QuoteStatus::Rejected);
        assert_eq!(rejected.version, 5);
    }

    #[test]
    fn only_accepted_quote_can_be_converted_once() {
        let mut accepted = quote(QuoteStatus::Accepted, 5);
        let order_id = new_id();
        accepted.mark_converted(order_id).unwrap();
        assert_eq!(accepted.status, QuoteStatus::Converted);
        assert_eq!(accepted.converted_order_id, Some(order_id));
        assert_eq!(accepted.version, 6);
        assert_eq!(accepted.status.storage_code(), "accepted");
        assert!(accepted.mark_converted(new_id()).is_err());
        assert_eq!(accepted.converted_order_id, Some(order_id));
        assert_eq!(accepted.version, 6);

        let mut draft = quote(QuoteStatus::Draft, 1);
        assert!(draft.mark_converted(order_id).is_err());
        assert_eq!(draft.status, QuoteStatus::Draft);
        assert_eq!(draft.version, 1);
    }

    #[test]
    fn order_source_marker_round_trips_quote_id() {
        let quote = quote(QuoteStatus::Accepted, 1);
        let marker = quote.order_source_note();
        assert_eq!(SalesQuote::order_source_id(Some(&marker)), Some(quote.id));
        assert_eq!(SalesQuote::order_source_id(Some("普通订单备注")), None);
        assert_eq!(SalesQuote::order_source_id(None), None);
    }
}
