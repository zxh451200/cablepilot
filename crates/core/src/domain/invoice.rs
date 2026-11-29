//! #55 开票交接的纯领域模型。
//!
//! 本模块只描述申请、供应商交接、外部票及事件投影，不访问数据库、财务或库存，
//! 不计算税额，也不生成供应商 payload。调用方负责在事务中保存聚合，并提供跨票的
//! credit 承诺额与事件去重注册表；领域方法不会隐式释放来源单占用。

use crate::domain::ids::{new_id, DocumentId, OrganizationId, TenantId, UserId};
use crate::domain::quantity::Money;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use thiserror::Error;
use time::OffsetDateTime;

/// 开票领域规则失败。独立错误类型避免为尚未接线的模块改动既有 DomainError。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum InvoiceError {
    #[error("{entity} 当前状态 {from} 不允许 {action}")]
    InvalidTransition {
        entity: &'static str,
        from: String,
        action: &'static str,
    },
    #[error("{field} 不合法：{message}")]
    Validation {
        field: &'static str,
        message: String,
    },
    #[error("金额不一致：期望 {expected}，实际 {actual}")]
    AmountMismatch { expected: String, actual: String },
    #[error("币种不一致：期望 {expected}，实际 {actual}")]
    CurrencyMismatch { expected: String, actual: String },
    #[error("金额超出范围：{field}")]
    AmountOutOfRange { field: &'static str },
    #[error("credit 超出原票未红冲额：申请 {requested}，可用 {available}")]
    CreditLimitExceeded {
        requested: String,
        available: String,
    },
    #[error("租户或组织不匹配：{field}")]
    ScopeMismatch { field: &'static str },
    #[error("交接结果未知，申请已冻结：{0}")]
    FrozenHandoff(String),
    #[error("事件序号乱序：期望 {expected}，实际 {actual}")]
    OutOfOrderSequence { expected: u64, actual: u64 },
    #[error("provider + event_id 已存在，但事件内容不一致")]
    ConflictingDuplicateEvent,
    #[error("外部发票 {0} 已计入申请")]
    DuplicateIssuance(DocumentId),
}

impl InvoiceError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidTransition { .. } => "INVOICE_INVALID_TRANSITION",
            Self::Validation { .. } => "INVOICE_VALIDATION_FAILED",
            Self::AmountMismatch { .. } | Self::AmountOutOfRange { .. } => "INVOICE_AMOUNT_INVALID",
            Self::CurrencyMismatch { .. } => "INVOICE_CURRENCY_MISMATCH",
            Self::CreditLimitExceeded { .. } => "INVOICE_CREDIT_LIMIT_EXCEEDED",
            Self::ScopeMismatch { .. } => "INVOICE_SCOPE_MISMATCH",
            Self::FrozenHandoff(_) => "INVOICE_HANDOFF_FROZEN",
            Self::OutOfOrderSequence { .. } => "INVOICE_EVENT_OUT_OF_ORDER",
            Self::ConflictingDuplicateEvent => "INVOICE_EVENT_CONFLICT",
            Self::DuplicateIssuance(_) => "INVOICE_ISSUANCE_DUPLICATE",
        }
    }
}

/// 申请类型：正向票或基于原票的 red invoice/credit。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum InvoiceRequestKind {
    Normal,
    Credit,
}

impl InvoiceRequestKind {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Credit => "credit",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "normal" => Some(Self::Normal),
            "credit" => Some(Self::Credit),
            _ => None,
        }
    }
}

/// 申请状态。rejected/cancelled/issued 为终态；handoff_pending 与 partially_issued
/// 可由下一次交接或已受理外部票的投影互相推进。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum InvoiceRequestStatus {
    Draft,
    Submitted,
    Approved,
    HandoffPending,
    PartiallyIssued,
    Issued,
    Rejected,
    Cancelled,
}

impl InvoiceRequestStatus {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Submitted => "submitted",
            Self::Approved => "approved",
            Self::HandoffPending => "handoff_pending",
            Self::PartiallyIssued => "partially_issued",
            Self::Issued => "issued",
            Self::Rejected => "rejected",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "draft" => Some(Self::Draft),
            "submitted" => Some(Self::Submitted),
            "approved" => Some(Self::Approved),
            "handoff_pending" => Some(Self::HandoffPending),
            "partially_issued" => Some(Self::PartiallyIssued),
            "issued" => Some(Self::Issued),
            "rejected" => Some(Self::Rejected),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Issued | Self::Rejected | Self::Cancelled)
    }
}

/// 来源类型只保存封闭标识；来源单存在性及余额由应用服务查询。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum InvoiceRequestSourceType {
    SalesOrder,
    SalesDelivery,
    SalesReturn,
    FinanceDocument,
    GoodsReceipt,
    PurchaseReturn,
    ExternalInvoice,
}

impl InvoiceRequestSourceType {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::SalesOrder => "sales_order",
            Self::SalesDelivery => "sales_delivery",
            Self::SalesReturn => "sales_return",
            Self::FinanceDocument => "finance_document",
            Self::GoodsReceipt => "goods_receipt",
            Self::PurchaseReturn => "purchase_return",
            Self::ExternalInvoice => "external_invoice",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "sales_order" => Some(Self::SalesOrder),
            "sales_delivery" => Some(Self::SalesDelivery),
            "sales_return" => Some(Self::SalesReturn),
            "finance_document" => Some(Self::FinanceDocument),
            "goods_receipt" => Some(Self::GoodsReceipt),
            "purchase_return" => Some(Self::PurchaseReturn),
            "external_invoice" => Some(Self::ExternalInvoice),
            _ => None,
        }
    }
}

/// 一条申请来源。amount 是该来源承诺给本申请的金额，不是来源单余额。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InvoiceRequestSource {
    pub id: DocumentId,
    pub source_type: InvoiceRequestSourceType,
    pub source_document_id: DocumentId,
    pub amount: Money,
    pub currency: String,
}

/// 开票申请聚合。issued_amount/released_amount 是来源占用的领域投影：
/// 拒绝释放全额；取消释放尚未开票额；草稿取消不产生占用，故释放额为 0。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InvoiceRequest {
    pub id: DocumentId,
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub document_no: String,
    pub kind: InvoiceRequestKind,
    pub sources: Vec<InvoiceRequestSource>,
    pub amount: Money,
    pub currency: String,
    /// credit 必填；normal 必须为空。
    pub original_invoice_id: Option<DocumentId>,
    pub status: InvoiceRequestStatus,
    pub issued_amount: Money,
    pub released_amount: Money,
    /// 已投影为外部票的 ID，防止同一外部票重复增加 issued_amount。
    pub issued_invoice_ids: Vec<DocumentId>,
    pub created_by: UserId,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    pub submitted_by: Option<UserId>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub submitted_at: Option<OffsetDateTime>,
    pub approved_by: Option<UserId>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub approved_at: Option<OffsetDateTime>,
    pub rejected_by: Option<UserId>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub rejected_at: Option<OffsetDateTime>,
    pub cancelled_by: Option<UserId>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub cancelled_at: Option<OffsetDateTime>,
    pub decision_reason: Option<String>,
    pub cancellation_reason: Option<String>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub last_issued_at: Option<OffsetDateTime>,
    pub version: i64,
}

impl InvoiceRequest {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        tenant_id: TenantId,
        organization_id: OrganizationId,
        document_no: String,
        kind: InvoiceRequestKind,
        sources: Vec<InvoiceRequestSource>,
        amount: Money,
        currency: String,
        original_invoice_id: Option<DocumentId>,
        created_by: UserId,
        created_at: OffsetDateTime,
    ) -> Result<Self, InvoiceError> {
        let request = Self {
            id: new_id(),
            tenant_id,
            organization_id,
            document_no,
            kind,
            sources,
            amount,
            currency,
            original_invoice_id,
            status: InvoiceRequestStatus::Draft,
            issued_amount: Money::ZERO,
            released_amount: Money::ZERO,
            issued_invoice_ids: Vec::new(),
            created_by,
            created_at,
            submitted_by: None,
            submitted_at: None,
            approved_by: None,
            approved_at: None,
            rejected_by: None,
            rejected_at: None,
            cancelled_by: None,
            cancelled_at: None,
            decision_reason: None,
            cancellation_reason: None,
            last_issued_at: None,
            version: 1,
        };
        request.validate()?;
        Ok(request)
    }

    /// 来源总额必须等于申请额；重复来源、非正金额和币种混用均被拒绝。
    pub fn source_total(&self) -> Result<Money, InvoiceError> {
        validate_currency(&self.currency, "currency")?;
        require_positive(&self.amount, "amount")?;
        if self.sources.is_empty() {
            return Err(validation("sources", "至少需要一条来源"));
        }
        let mut seen = BTreeSet::new();
        let mut total = Money::ZERO;
        for source in &self.sources {
            require_positive(&source.amount, "source.amount")?;
            require_same_currency(&self.currency, &source.currency, "source.currency")?;
            let key = (source.source_type, source.source_document_id);
            if !seen.insert(key) {
                return Err(validation("sources", "同一来源单不能重复"));
            }
            total = checked_add(total, source.amount, "source_total")?;
        }
        if total != self.amount {
            return Err(InvoiceError::AmountMismatch {
                expected: self.amount.to_string(),
                actual: total.to_string(),
            });
        }
        Ok(total)
    }

    /// 可从存储恢复后调用的完整不变量校验；状态推进前也会调用。
    pub fn validate(&self) -> Result<(), InvoiceError> {
        self.source_total()?;
        require_text(&self.document_no, "document_no", 128)?;
        require_non_negative(&self.issued_amount, "issued_amount")?;
        require_non_negative(&self.released_amount, "released_amount")?;
        let committed = checked_add(self.issued_amount, self.released_amount, "committed_amount")?;
        if committed > self.amount {
            return Err(InvoiceError::AmountOutOfRange {
                field: "committed_amount",
            });
        }
        let mut issued_ids = BTreeSet::new();
        for id in &self.issued_invoice_ids {
            if !issued_ids.insert(*id) {
                return Err(validation("issued_invoice_ids", "外部发票不能重复计入"));
            }
        }
        match self.kind {
            InvoiceRequestKind::Normal => {
                if self.original_invoice_id.is_some()
                    || self
                        .sources
                        .iter()
                        .any(|s| s.source_type == InvoiceRequestSourceType::ExternalInvoice)
                {
                    return Err(validation("original_invoice_id", "normal 申请不能引用原票"));
                }
            }
            InvoiceRequestKind::Credit => {
                let original_id = self
                    .original_invoice_id
                    .ok_or_else(|| validation("original_invoice_id", "credit 必须引用原票"))?;
                if self.sources.len() != 1
                    || self.sources[0].source_type != InvoiceRequestSourceType::ExternalInvoice
                    || self.sources[0].source_document_id != original_id
                {
                    return Err(validation("sources", "credit 必须且只能以原票作为来源"));
                }
            }
        }
        match self.status {
            InvoiceRequestStatus::Draft => {
                require_zero(&self.issued_amount, "issued_amount")?;
                require_zero(&self.released_amount, "released_amount")?;
            }
            InvoiceRequestStatus::Submitted | InvoiceRequestStatus::Approved => {
                require_zero(&self.issued_amount, "issued_amount")?;
                require_zero(&self.released_amount, "released_amount")?;
                if self.submitted_at.is_none() {
                    return Err(validation("submitted_at", "已提交申请缺少提交时间"));
                }
            }
            InvoiceRequestStatus::HandoffPending => {
                require_zero(&self.released_amount, "released_amount")?;
                if self.issued_amount >= self.amount {
                    return Err(validation("issued_amount", "待交接申请必须仍有未开票额"));
                }
            }
            InvoiceRequestStatus::PartiallyIssued => {
                require_zero(&self.released_amount, "released_amount")?;
                if self.issued_amount.is_zero() || self.issued_amount >= self.amount {
                    return Err(validation(
                        "issued_amount",
                        "部分开票额必须在 0 与申请额之间",
                    ));
                }
            }
            InvoiceRequestStatus::Issued => {
                require_zero(&self.released_amount, "released_amount")?;
                if self.issued_amount != self.amount || self.issued_invoice_ids.is_empty() {
                    return Err(validation("issued_amount", "已开票申请必须足额且有外部票"));
                }
            }
            InvoiceRequestStatus::Rejected => {
                require_zero(&self.issued_amount, "issued_amount")?;
                if self.released_amount != self.amount || self.rejected_at.is_none() {
                    return Err(validation("released_amount", "拒绝必须释放全额并记录时间"));
                }
            }
            InvoiceRequestStatus::Cancelled => {
                let expected = if self.submitted_at.is_none() {
                    Money::ZERO
                } else {
                    self.amount - self.issued_amount
                };
                if self.released_amount != expected || self.cancelled_at.is_none() {
                    return Err(validation("released_amount", "取消释放额与未开票额不一致"));
                }
            }
        }
        Ok(())
    }

    pub fn submit(
        &mut self,
        submitted_by: UserId,
        submitted_at: OffsetDateTime,
    ) -> Result<(), InvoiceError> {
        self.ensure_status(InvoiceRequestStatus::Draft, "submit")?;
        self.validate()?;
        self.ensure_time(submitted_at)?;
        self.status = InvoiceRequestStatus::Submitted;
        self.submitted_by = Some(submitted_by);
        self.submitted_at = Some(submitted_at);
        self.version += 1;
        Ok(())
    }

    pub fn approve(
        &mut self,
        approved_by: UserId,
        approved_at: OffsetDateTime,
    ) -> Result<(), InvoiceError> {
        self.ensure_status(InvoiceRequestStatus::Submitted, "approve")?;
        self.validate()?;
        self.ensure_time(approved_at)?;
        self.status = InvoiceRequestStatus::Approved;
        self.approved_by = Some(approved_by);
        self.approved_at = Some(approved_at);
        self.version += 1;
        Ok(())
    }

    /// 只有未进入交接的 submitted 可拒绝；释放额代表解除全部来源占用。
    pub fn reject(
        &mut self,
        rejected_by: UserId,
        reason: String,
        rejected_at: OffsetDateTime,
    ) -> Result<(), InvoiceError> {
        self.ensure_status(InvoiceRequestStatus::Submitted, "reject")?;
        let reason = require_reason(reason, "decision_reason")?;
        self.validate()?;
        self.ensure_time(rejected_at)?;
        self.status = InvoiceRequestStatus::Rejected;
        self.rejected_by = Some(rejected_by);
        self.rejected_at = Some(rejected_at);
        self.decision_reason = Some(reason);
        self.released_amount = self.amount;
        self.version += 1;
        Ok(())
    }

    /// 取消释放尚未开票额；部分开票后的已开票部分保留。未知、排队、发送中或
    /// 已受理但未投影的交接阻止取消；rejected 和已投影的 accepted 不再阻塞。
    pub fn cancel(
        &mut self,
        cancelled_by: UserId,
        reason: String,
        cancelled_at: OffsetDateTime,
        handoffs: &[InvoiceHandoff],
    ) -> Result<(), InvoiceError> {
        self.cancel_after_reconciliation(
            cancelled_by,
            reason,
            cancelled_at,
            handoffs,
            &BTreeSet::new(),
        )
    }

    /// 已确认供应商未建票的 unknown 交接由调用方传入；冻结的交接历史本身不可改写。
    pub fn cancel_after_reconciliation(
        &mut self,
        cancelled_by: UserId,
        reason: String,
        cancelled_at: OffsetDateTime,
        handoffs: &[InvoiceHandoff],
        reconciled_handoff_ids: &BTreeSet<DocumentId>,
    ) -> Result<(), InvoiceError> {
        if !matches!(
            self.status,
            InvoiceRequestStatus::Draft
                | InvoiceRequestStatus::Submitted
                | InvoiceRequestStatus::Approved
                | InvoiceRequestStatus::HandoffPending
                | InvoiceRequestStatus::PartiallyIssued
        ) {
            return Err(self.transition_error("cancel"));
        }
        let reason = require_reason(reason, "cancellation_reason")?;
        self.validate()?;
        self.ensure_time(cancelled_at)?;
        for handoff in handoffs {
            if handoff.request_id != self.id
                || handoff.tenant_id != self.tenant_id
                || handoff.organization_id != self.organization_id
            {
                return Err(InvoiceError::ScopeMismatch { field: "handoff" });
            }
            if handoff.status == InvoiceHandoffStatus::Unknown {
                if reconciled_handoff_ids.contains(&handoff.id) {
                    continue;
                }
                return Err(InvoiceError::FrozenHandoff(handoff.id.to_string()));
            }
            if matches!(
                handoff.status,
                InvoiceHandoffStatus::Queued | InvoiceHandoffStatus::Sending
            ) {
                return Err(validation("handoffs", "存在未结束的交接"));
            }
            if handoff.status == InvoiceHandoffStatus::Accepted {
                let accepted_id = handoff
                    .attempts
                    .last()
                    .and_then(|attempt| attempt.external_invoice_id);
                if !accepted_id.is_some_and(|id| self.issued_invoice_ids.contains(&id)) {
                    return Err(validation("handoffs", "存在已受理但未投影的交接"));
                }
            }
        }
        let was_draft = self.status == InvoiceRequestStatus::Draft;
        self.status = InvoiceRequestStatus::Cancelled;
        self.cancelled_by = Some(cancelled_by);
        self.cancelled_at = Some(cancelled_at);
        self.cancellation_reason = Some(reason);
        self.released_amount = if was_draft {
            Money::ZERO
        } else {
            self.amount - self.issued_amount
        };
        self.version += 1;
        Ok(())
    }

    /// 建立一次部分或全额交接，并把 approved/partially_issued 推入 handoff_pending；
    /// handoff_pending 下的重试保持申请版本不变。
    pub fn queue_handoff(
        &mut self,
        provider: String,
        amount: Money,
        created_by: UserId,
        created_at: OffsetDateTime,
    ) -> Result<InvoiceHandoff, InvoiceError> {
        if !matches!(
            self.status,
            InvoiceRequestStatus::Approved
                | InvoiceRequestStatus::HandoffPending
                | InvoiceRequestStatus::PartiallyIssued
        ) {
            return Err(self.transition_error("queue_handoff"));
        }
        self.validate()?;
        self.ensure_time(created_at)?;
        require_positive(&amount, "handoff.amount")?;
        let remaining = self.amount - self.issued_amount - self.released_amount;
        if amount > remaining {
            return Err(InvoiceError::AmountOutOfRange {
                field: "handoff.amount",
            });
        }
        let handoff = InvoiceHandoff::new(
            self.tenant_id,
            self.organization_id,
            self.id,
            self.kind,
            provider,
            amount,
            self.currency.clone(),
            created_by,
            created_at,
        )?;
        if self.status != InvoiceRequestStatus::HandoffPending {
            self.status = InvoiceRequestStatus::HandoffPending;
            self.version += 1;
        }
        Ok(handoff)
    }

    /// 外部票发生 issued 事件后计入申请；同一外部票不能重复计入。
    pub fn record_external_invoice_issued(
        &mut self,
        invoice: &ExternalInvoice,
        issued_at: OffsetDateTime,
    ) -> Result<(), InvoiceError> {
        if !matches!(
            self.status,
            InvoiceRequestStatus::HandoffPending | InvoiceRequestStatus::PartiallyIssued
        ) {
            return Err(self.transition_error("record_issuance"));
        }
        self.validate()?;
        self.ensure_scope(
            invoice.tenant_id,
            invoice.organization_id,
            "external_invoice",
        )?;
        if invoice.request_id != self.id {
            return Err(validation(
                "external_invoice",
                "外部票不属于本申请的有效交接",
            ));
        }
        if invoice.kind != self.kind {
            return Err(validation(
                "external_invoice.kind",
                "外部票类型与申请不一致",
            ));
        }
        require_same_currency(
            &self.currency,
            &invoice.currency,
            "external_invoice.currency",
        )?;
        require_positive(&invoice.amount, "external_invoice.amount")?;
        if !matches!(
            invoice.status,
            ExternalInvoiceStatus::Issued
                | ExternalInvoiceStatus::Voided
                | ExternalInvoiceStatus::RedInvoiced
        ) || invoice.issued_at.is_none()
        {
            return Err(validation("external_invoice", "外部票尚未开具"));
        }
        if self.issued_invoice_ids.contains(&invoice.id) {
            return Err(InvoiceError::DuplicateIssuance(invoice.id));
        }
        let issued = checked_add(self.issued_amount, invoice.amount, "issued_amount")?;
        if issued > self.amount {
            return Err(InvoiceError::AmountOutOfRange {
                field: "issued_amount",
            });
        }
        self.ensure_time(issued_at)?;
        if self
            .last_issued_at
            .is_some_and(|previous| issued_at < previous)
        {
            return Err(validation("issued_at", "开票时间不能早于上次开票"));
        }
        self.issued_amount = issued;
        self.issued_invoice_ids.push(invoice.id);
        self.last_issued_at = Some(issued_at);
        self.status = if issued == self.amount {
            InvoiceRequestStatus::Issued
        } else {
            InvoiceRequestStatus::PartiallyIssued
        };
        self.version += 1;
        Ok(())
    }

    /// credit 校验必须结合调用方事务内的其他有效 credit 承诺额，避免多张草稿
    /// 分别通过校验却共同超出原票。已取消/拒绝的承诺不应传入 committed_credit_amount。
    pub fn validate_credit_limit(
        &self,
        original: &ExternalInvoice,
        committed_credit_amount: Money,
    ) -> Result<(), InvoiceError> {
        self.validate()?;
        if self.kind != InvoiceRequestKind::Credit {
            return Err(validation("kind", "只有 credit 申请需要校验原票"));
        }
        self.ensure_scope(
            original.tenant_id,
            original.organization_id,
            "original_invoice",
        )?;
        if self.original_invoice_id != Some(original.id) {
            return Err(validation("original_invoice_id", "原票引用不匹配"));
        }
        require_same_currency(
            &self.currency,
            &original.currency,
            "original_invoice.currency",
        )?;
        require_non_negative(&committed_credit_amount, "committed_credit_amount")?;
        let available = original.remaining_red_invoice_amount()?;
        let requested = checked_add(self.amount, committed_credit_amount, "credit_total")?;
        if requested > available {
            return Err(InvoiceError::CreditLimitExceeded {
                requested: requested.to_string(),
                available: available.to_string(),
            });
        }
        Ok(())
    }

    pub fn remaining_amount(&self) -> Result<Money, InvoiceError> {
        self.validate()?;
        Ok(self.amount - self.issued_amount - self.released_amount)
    }

    fn ensure_status(
        &self,
        expected: InvoiceRequestStatus,
        action: &'static str,
    ) -> Result<(), InvoiceError> {
        if self.status == expected {
            Ok(())
        } else {
            Err(self.transition_error(action))
        }
    }

    fn transition_error(&self, action: &'static str) -> InvoiceError {
        InvoiceError::InvalidTransition {
            entity: "InvoiceRequest",
            from: self.status.as_code().into(),
            action,
        }
    }

    fn ensure_scope(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        field: &'static str,
    ) -> Result<(), InvoiceError> {
        if self.tenant_id == tenant_id && self.organization_id == organization_id {
            Ok(())
        } else {
            Err(InvoiceError::ScopeMismatch { field })
        }
    }

    fn ensure_time(&self, at: OffsetDateTime) -> Result<(), InvoiceError> {
        if at < self.created_at
            || self.submitted_at.is_some_and(|previous| at < previous)
            || self.approved_at.is_some_and(|previous| at < previous)
            || self.last_issued_at.is_some_and(|previous| at < previous)
        {
            return Err(validation("timestamp", "时间不能早于前序领域事件"));
        }
        Ok(())
    }
}

/// 单次供应商交接的状态。unknown 是冻结终态，不能由本模型自动重试。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum InvoiceHandoffStatus {
    Queued,
    Sending,
    Accepted,
    Rejected,
    Unknown,
}

impl InvoiceHandoffStatus {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Sending => "sending",
            Self::Accepted => "accepted",
            Self::Rejected => "rejected",
            Self::Unknown => "unknown",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "queued" => Some(Self::Queued),
            "sending" => Some(Self::Sending),
            "accepted" => Some(Self::Accepted),
            "rejected" => Some(Self::Rejected),
            "unknown" => Some(Self::Unknown),
            _ => None,
        }
    }
}

/// 一次交接及不可变尝试历史。accepted 仅表示供应商受理，不等于外部票已 issued。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InvoiceHandoff {
    pub id: DocumentId,
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub request_id: DocumentId,
    pub request_kind: InvoiceRequestKind,
    pub provider: String,
    pub amount: Money,
    pub currency: String,
    pub status: InvoiceHandoffStatus,
    pub current_attempt_id: Option<DocumentId>,
    pub attempts: Vec<InvoiceHandoffAttempt>,
    pub created_by: UserId,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub updated_at: Option<OffsetDateTime>,
    pub version: i64,
}

impl InvoiceHandoff {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        tenant_id: TenantId,
        organization_id: OrganizationId,
        request_id: DocumentId,
        request_kind: InvoiceRequestKind,
        provider: String,
        amount: Money,
        currency: String,
        created_by: UserId,
        created_at: OffsetDateTime,
    ) -> Result<Self, InvoiceError> {
        require_positive(&amount, "amount")?;
        validate_currency(&currency, "currency")?;
        let provider = require_provider(provider)?;
        Ok(Self {
            id: new_id(),
            tenant_id,
            organization_id,
            request_id,
            request_kind,
            provider,
            amount,
            currency,
            status: InvoiceHandoffStatus::Queued,
            current_attempt_id: None,
            attempts: Vec::new(),
            created_by,
            created_at,
            updated_at: None,
            version: 1,
        })
    }

    pub fn start_sending(
        &mut self,
        started_by: UserId,
        started_at: OffsetDateTime,
    ) -> Result<DocumentId, InvoiceError> {
        self.ensure_status(InvoiceHandoffStatus::Queued, "start_sending")?;
        self.ensure_time(started_at)?;
        let attempt = InvoiceHandoffAttempt {
            id: new_id(),
            handoff_id: self.id,
            attempt_no: self.attempts.len() as u32 + 1,
            status: InvoiceHandoffAttemptStatus::Sending,
            started_by,
            started_at,
            completed_at: None,
            provider_reference: None,
            external_invoice_id: None,
            failure_code: None,
        };
        let id = attempt.id;
        self.attempts.push(attempt);
        self.current_attempt_id = Some(id);
        self.status = InvoiceHandoffStatus::Sending;
        self.updated_at = Some(started_at);
        self.version += 1;
        Ok(id)
    }

    /// 完成当前发送尝试。拒绝/未知必须带失败码；受理必须带外部发票 ID。
    pub fn complete_attempt(
        &mut self,
        attempt_id: DocumentId,
        outcome: InvoiceHandoffOutcome,
        provider_reference: Option<String>,
        external_invoice_id: Option<DocumentId>,
        failure_code: Option<String>,
        completed_at: OffsetDateTime,
    ) -> Result<(), InvoiceError> {
        self.ensure_status(InvoiceHandoffStatus::Sending, "complete_attempt")?;
        if self.current_attempt_id != Some(attempt_id) {
            return Err(validation("attempt_id", "只能完成当前发送尝试"));
        }
        self.ensure_time(completed_at)?;
        let attempt = self
            .attempts
            .iter_mut()
            .find(|attempt| attempt.id == attempt_id)
            .ok_or_else(|| validation("attempt_id", "发送尝试不存在"))?;
        if attempt.status != InvoiceHandoffAttemptStatus::Sending {
            return Err(validation("attempt_id", "发送尝试已结束"));
        }
        if completed_at < attempt.started_at {
            return Err(validation("completed_at", "完成时间不能早于开始时间"));
        }
        let provider_reference = provider_reference
            .map(|value| require_text(&value, "provider_reference", 255).map(str::to_string))
            .transpose()?;
        let failure_code = failure_code
            .map(|value| require_text(&value, "failure_code", 128).map(str::to_string))
            .transpose()?;
        match outcome {
            InvoiceHandoffOutcome::Accepted => {
                if external_invoice_id.is_none() || failure_code.is_some() {
                    return Err(validation("outcome", "受理结果缺少外部票或包含失败码"));
                }
            }
            InvoiceHandoffOutcome::Rejected | InvoiceHandoffOutcome::Unknown => {
                if failure_code.is_none() || external_invoice_id.is_some() {
                    return Err(validation(
                        "outcome",
                        "拒绝/未知结果需要失败码且不能带外部票",
                    ));
                }
            }
        }
        attempt.status = match outcome {
            InvoiceHandoffOutcome::Accepted => InvoiceHandoffAttemptStatus::Accepted,
            InvoiceHandoffOutcome::Rejected => InvoiceHandoffAttemptStatus::Rejected,
            InvoiceHandoffOutcome::Unknown => InvoiceHandoffAttemptStatus::Unknown,
        };
        attempt.completed_at = Some(completed_at);
        attempt.provider_reference = provider_reference;
        attempt.external_invoice_id = external_invoice_id;
        attempt.failure_code = failure_code;
        self.status = match outcome {
            InvoiceHandoffOutcome::Accepted => InvoiceHandoffStatus::Accepted,
            InvoiceHandoffOutcome::Rejected => InvoiceHandoffStatus::Rejected,
            InvoiceHandoffOutcome::Unknown => InvoiceHandoffStatus::Unknown,
        };
        self.updated_at = Some(completed_at);
        self.version += 1;
        Ok(())
    }

    fn ensure_status(
        &self,
        expected: InvoiceHandoffStatus,
        action: &'static str,
    ) -> Result<(), InvoiceError> {
        if self.status == expected {
            Ok(())
        } else {
            Err(InvoiceError::InvalidTransition {
                entity: "InvoiceHandoff",
                from: self.status.as_code().into(),
                action,
            })
        }
    }

    fn ensure_time(&self, at: OffsetDateTime) -> Result<(), InvoiceError> {
        if at < self.created_at || self.updated_at.is_some_and(|previous| at < previous) {
            return Err(validation("timestamp", "时间不能早于前序交接事件"));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum InvoiceHandoffOutcome {
    Accepted,
    Rejected,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum InvoiceHandoffAttemptStatus {
    Sending,
    Accepted,
    Rejected,
    Unknown,
}

impl InvoiceHandoffAttemptStatus {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::Sending => "sending",
            Self::Accepted => "accepted",
            Self::Rejected => "rejected",
            Self::Unknown => "unknown",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "sending" => Some(Self::Sending),
            "accepted" => Some(Self::Accepted),
            "rejected" => Some(Self::Rejected),
            "unknown" => Some(Self::Unknown),
            _ => None,
        }
    }
}

/// 一次不可变发送尝试的审计快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InvoiceHandoffAttempt {
    pub id: DocumentId,
    pub handoff_id: DocumentId,
    pub attempt_no: u32,
    pub status: InvoiceHandoffAttemptStatus,
    pub started_by: UserId,
    #[serde(with = "time::serde::rfc3339")]
    pub started_at: OffsetDateTime,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub completed_at: Option<OffsetDateTime>,
    pub provider_reference: Option<String>,
    pub external_invoice_id: Option<DocumentId>,
    pub failure_code: Option<String>,
}

/// 外部票投影。red_invoiced 表示全额红冲；部分红冲仍保持 issued。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ExternalInvoiceStatus {
    Pending,
    Issued,
    Voided,
    RedInvoiced,
}

impl ExternalInvoiceStatus {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Issued => "issued",
            Self::Voided => "voided",
            Self::RedInvoiced => "red_invoiced",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "pending" => Some(Self::Pending),
            "issued" => Some(Self::Issued),
            "voided" => Some(Self::Voided),
            "red_invoiced" => Some(Self::RedInvoiced),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalInvoice {
    pub id: DocumentId,
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub provider: String,
    pub invoice_no: String,
    pub request_id: DocumentId,
    pub handoff_id: DocumentId,
    pub kind: InvoiceRequestKind,
    pub amount: Money,
    pub currency: String,
    pub red_invoiced_amount: Money,
    pub status: ExternalInvoiceStatus,
    /// 已应用的 provider 事件序号；只接受恰好 +1 的事件。
    pub last_sequence: u64,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub issued_at: Option<OffsetDateTime>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub voided_at: Option<OffsetDateTime>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub red_invoiced_at: Option<OffsetDateTime>,
    pub version: i64,
}

impl ExternalInvoice {
    /// 供应商受理后登记 pending 投影；issued 事件到达前不能用于 credit。
    pub fn pending_from_handoff(
        handoff: &InvoiceHandoff,
        external_invoice_id: DocumentId,
        invoice_no: String,
    ) -> Result<Self, InvoiceError> {
        if handoff.status != InvoiceHandoffStatus::Accepted {
            return Err(InvoiceError::InvalidTransition {
                entity: "ExternalInvoice",
                from: handoff.status.as_code().into(),
                action: "create_pending",
            });
        }
        let accepted = handoff
            .attempts
            .last()
            .filter(|attempt| attempt.status == InvoiceHandoffAttemptStatus::Accepted)
            .ok_or_else(|| validation("handoff", "已受理交接缺少受理尝试"))?;
        if accepted.external_invoice_id != Some(external_invoice_id) {
            return Err(validation("external_invoice_id", "与交接受理结果不一致"));
        }
        Ok(Self {
            id: external_invoice_id,
            tenant_id: handoff.tenant_id,
            organization_id: handoff.organization_id,
            provider: handoff.provider.clone(),
            invoice_no: require_text(&invoice_no, "invoice_no", 128)?.to_string(),
            request_id: handoff.request_id,
            handoff_id: handoff.id,
            kind: handoff.request_kind,
            amount: handoff.amount,
            currency: handoff.currency.clone(),
            red_invoiced_amount: Money::ZERO,
            status: ExternalInvoiceStatus::Pending,
            last_sequence: 0,
            issued_at: None,
            voided_at: None,
            red_invoiced_at: None,
            version: 1,
        })
    }

    /// 原票当前可用于新 credit 的未红冲额；voided/red_invoiced 均不再可用。
    pub fn remaining_red_invoice_amount(&self) -> Result<Money, InvoiceError> {
        require_positive(&self.amount, "amount")?;
        require_non_negative(&self.red_invoiced_amount, "red_invoiced_amount")?;
        if self.red_invoiced_amount > self.amount {
            return Err(InvoiceError::AmountOutOfRange {
                field: "red_invoiced_amount",
            });
        }
        if self.status != ExternalInvoiceStatus::Issued {
            return Ok(Money::ZERO);
        }
        Ok(self.amount - self.red_invoiced_amount)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ExternalInvoiceEventKind {
    Issued,
    Voided,
    RedInvoiced,
}

impl ExternalInvoiceEventKind {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::Issued => "issued",
            Self::Voided => "voided",
            Self::RedInvoiced => "red_invoiced",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "issued" => Some(Self::Issued),
            "voided" => Some(Self::Voided),
            "red_invoiced" => Some(Self::RedInvoiced),
            _ => None,
        }
    }
}

/// 供应商事件的最小领域快照，不含供应商 payload 或税务明细。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalInvoiceEvent {
    pub id: DocumentId,
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub provider: String,
    pub event_id: String,
    pub sequence: u64,
    pub external_invoice_id: DocumentId,
    pub kind: ExternalInvoiceEventKind,
    /// issued 为票面额；red_invoiced 为本次红冲额；voided 必须为 0。
    pub amount: Money,
    pub currency: String,
    pub occurred_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub recorded_at: OffsetDateTime,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ExternalInvoiceEventDisposition {
    Applied,
    Duplicate,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct EventKey {
    provider: String,
    event_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct EventFingerprint {
    sequence: u64,
    external_invoice_id: DocumentId,
    kind: ExternalInvoiceEventKind,
    amount: Money,
    currency: String,
    occurred_at: OffsetDateTime,
}

impl EventFingerprint {
    fn from_event(event: &ExternalInvoiceEvent) -> Self {
        Self {
            sequence: event.sequence,
            external_invoice_id: event.external_invoice_id,
            kind: event.kind,
            amount: event.amount,
            currency: event.currency.clone(),
            occurred_at: event.occurred_at,
        }
    }
}

/// 调用方事务内的事件去重注册表。只有成功应用的事件才登记；乱序事件可稍后重放。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExternalInvoiceEventRegistry {
    events: BTreeMap<EventKey, EventFingerprint>,
}

impl ExternalInvoiceEventRegistry {
    /// 从持久化事件恢复去重注册表。只接受已成功应用的事件；同键异内容说明存储已损坏。
    pub fn from_events(
        events: impl IntoIterator<Item = ExternalInvoiceEvent>,
    ) -> Result<Self, InvoiceError> {
        let mut registry = Self::default();
        for event in events {
            let provider = require_provider(event.provider.clone())?;
            let event_id = require_text(&event.event_id, "event_id", 255)?.to_string();
            let key = EventKey { provider, event_id };
            let fingerprint = EventFingerprint::from_event(&event);
            match registry.events.insert(key, fingerprint.clone()) {
                Some(previous) if previous != fingerprint => {
                    return Err(InvoiceError::ConflictingDuplicateEvent);
                }
                _ => {}
            }
        }
        Ok(registry)
    }
}

/// 原子应用一个事件：provider + event_id 去重、序号连续、投影不可回退。
/// 任何校验失败都不改变发票或注册表。
pub fn apply_external_invoice_event(
    invoice: &mut ExternalInvoice,
    event: &ExternalInvoiceEvent,
    registry: &mut ExternalInvoiceEventRegistry,
) -> Result<ExternalInvoiceEventDisposition, InvoiceError> {
    let provider = require_provider(event.provider.clone())?;
    let event_id = require_text(&event.event_id, "event_id", 255)?.to_string();
    let key = EventKey {
        provider: provider.clone(),
        event_id,
    };
    let fingerprint = EventFingerprint::from_event(event);
    if event.tenant_id != invoice.tenant_id || event.organization_id != invoice.organization_id {
        return Err(InvoiceError::ScopeMismatch { field: "event" });
    }
    if event.external_invoice_id != invoice.id || event.provider != invoice.provider {
        return Err(InvoiceError::ScopeMismatch {
            field: "event.external_invoice",
        });
    }
    if let Some(existing) = registry.events.get(&key) {
        return if existing == &fingerprint {
            Ok(ExternalInvoiceEventDisposition::Duplicate)
        } else {
            Err(InvoiceError::ConflictingDuplicateEvent)
        };
    }
    validate_currency(&event.currency, "event.currency")?;
    require_same_currency(&invoice.currency, &event.currency, "event.currency")?;
    if event.sequence == 0 {
        return Err(validation("event.sequence", "序号必须从 1 开始"));
    }
    let expected = invoice
        .last_sequence
        .checked_add(1)
        .ok_or_else(|| validation("event.sequence", "序号已耗尽"))?;
    if event.sequence != expected {
        return Err(InvoiceError::OutOfOrderSequence {
            expected,
            actual: event.sequence,
        });
    }
    if event.recorded_at < event.occurred_at {
        return Err(validation("recorded_at", "记录时间不能早于事件发生时间"));
    }

    match (invoice.status, event.kind) {
        (ExternalInvoiceStatus::Pending, ExternalInvoiceEventKind::Issued) => {
            require_positive(&event.amount, "event.amount")?;
            if event.amount != invoice.amount {
                return Err(InvoiceError::AmountMismatch {
                    expected: invoice.amount.to_string(),
                    actual: event.amount.to_string(),
                });
            }
            invoice.status = ExternalInvoiceStatus::Issued;
            invoice.issued_at = Some(event.occurred_at);
        }
        (ExternalInvoiceStatus::Issued, ExternalInvoiceEventKind::Voided) => {
            require_non_negative(&event.amount, "event.amount")?;
            if !event.amount.is_zero() || !invoice.red_invoiced_amount.is_zero() {
                return Err(validation(
                    "event.amount",
                    "已红冲原票不能作废或作废金额非零",
                ));
            }
            invoice.status = ExternalInvoiceStatus::Voided;
            invoice.voided_at = Some(event.occurred_at);
        }
        (ExternalInvoiceStatus::Issued, ExternalInvoiceEventKind::RedInvoiced) => {
            require_positive(&event.amount, "event.amount")?;
            let red_total = checked_add(
                invoice.red_invoiced_amount,
                event.amount,
                "red_invoiced_amount",
            )?;
            if red_total > invoice.amount {
                return Err(InvoiceError::AmountOutOfRange {
                    field: "red_invoiced_amount",
                });
            }
            invoice.red_invoiced_amount = red_total;
            if red_total == invoice.amount {
                invoice.status = ExternalInvoiceStatus::RedInvoiced;
                invoice.red_invoiced_at = Some(event.occurred_at);
            }
        }
        (from, _) => {
            return Err(InvoiceError::InvalidTransition {
                entity: "ExternalInvoice",
                from: from.as_code().into(),
                action: "apply_event",
            });
        }
    }
    invoice.last_sequence = event.sequence;
    invoice.version += 1;
    registry.events.insert(key, fingerprint);
    Ok(ExternalInvoiceEventDisposition::Applied)
}

fn validation(field: &'static str, message: impl Into<String>) -> InvoiceError {
    InvoiceError::Validation {
        field,
        message: message.into(),
    }
}

fn require_positive(value: &Money, field: &'static str) -> Result<(), InvoiceError> {
    if value.value() <= Decimal::ZERO {
        return Err(InvoiceError::AmountOutOfRange { field });
    }
    Ok(())
}

fn require_non_negative(value: &Money, field: &'static str) -> Result<(), InvoiceError> {
    if value.value() < Decimal::ZERO {
        return Err(InvoiceError::AmountOutOfRange { field });
    }
    Ok(())
}

fn require_zero(value: &Money, field: &'static str) -> Result<(), InvoiceError> {
    if !value.is_zero() {
        return Err(InvoiceError::AmountOutOfRange { field });
    }
    Ok(())
}

fn checked_add(left: Money, right: Money, field: &'static str) -> Result<Money, InvoiceError> {
    let value = left
        .value()
        .checked_add(right.value())
        .ok_or(InvoiceError::AmountOutOfRange { field })?;
    Money::new(value, field).map_err(|_| InvoiceError::AmountOutOfRange { field })
}

fn validate_currency(currency: &str, field: &'static str) -> Result<(), InvoiceError> {
    if currency.len() != 3
        || !currency
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() && byte.is_ascii_alphabetic())
    {
        return Err(validation(field, "必须为三位大写 ISO 4217 币种代码"));
    }
    Ok(())
}

fn require_same_currency(
    expected: &str,
    actual: &str,
    field: &'static str,
) -> Result<(), InvoiceError> {
    validate_currency(actual, field)?;
    if expected == actual {
        Ok(())
    } else {
        Err(InvoiceError::CurrencyMismatch {
            expected: expected.into(),
            actual: actual.into(),
        })
    }
}

fn require_text<'a>(
    value: &'a str,
    field: &'static str,
    max_len: usize,
) -> Result<&'a str, InvoiceError> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.len() > max_len || trimmed.chars().any(char::is_control) {
        return Err(validation(field, "文本为空、过长或包含控制字符"));
    }
    Ok(trimmed)
}

fn require_reason(value: String, field: &'static str) -> Result<String, InvoiceError> {
    Ok(require_text(&value, field, 1000)?.to_string())
}

fn require_provider(value: String) -> Result<String, InvoiceError> {
    Ok(require_text(&value, "provider", 128)?.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn money(value: i64) -> Money {
        Money::new(Decimal::from(value), "test.amount").unwrap()
    }

    fn at(second: u8) -> OffsetDateTime {
        OffsetDateTime::parse(
            &format!("2026-01-01T00:00:{second:02}Z"),
            &time::format_description::well_known::Rfc3339,
        )
        .unwrap()
    }

    fn source(id: DocumentId, amount: Money, currency: &str) -> InvoiceRequestSource {
        InvoiceRequestSource {
            id: new_id(),
            source_type: InvoiceRequestSourceType::SalesOrder,
            source_document_id: id,
            amount,
            currency: currency.into(),
        }
    }

    fn normal_request(amount: i64) -> InvoiceRequest {
        InvoiceRequest::new(
            new_id(),
            new_id(),
            "INV-1".into(),
            InvoiceRequestKind::Normal,
            vec![source(new_id(), money(amount), "CNY")],
            money(amount),
            "CNY".into(),
            None,
            new_id(),
            at(0),
        )
        .unwrap()
    }

    fn submit_and_approve(request: &mut InvoiceRequest) {
        request.submit(new_id(), at(1)).unwrap();
        request.approve(new_id(), at(2)).unwrap();
    }

    fn issue_handoff(
        request: &mut InvoiceRequest,
        amount: i64,
        registry: &mut ExternalInvoiceEventRegistry,
        second: u8,
    ) -> (ExternalInvoice, InvoiceHandoff) {
        let queued_at = second - 4;
        let mut handoff = request
            .queue_handoff("provider-a".into(), money(amount), new_id(), at(queued_at))
            .unwrap();
        let attempt = handoff.start_sending(new_id(), at(queued_at + 1)).unwrap();
        let external_id = new_id();
        handoff
            .complete_attempt(
                attempt,
                InvoiceHandoffOutcome::Accepted,
                Some("ref-1".into()),
                Some(external_id),
                None,
                at(queued_at + 2),
            )
            .unwrap();
        let mut invoice =
            ExternalInvoice::pending_from_handoff(&handoff, external_id, "EXT-1".into()).unwrap();
        let event = ExternalInvoiceEvent {
            id: new_id(),
            tenant_id: invoice.tenant_id,
            organization_id: invoice.organization_id,
            provider: invoice.provider.clone(),
            event_id: format!("issued-{second}"),
            sequence: 1,
            external_invoice_id: invoice.id,
            kind: ExternalInvoiceEventKind::Issued,
            amount: money(amount),
            currency: "CNY".into(),
            occurred_at: at(queued_at + 3),
            recorded_at: at(queued_at + 3),
        };
        apply_external_invoice_event(&mut invoice, &event, registry).unwrap();
        request
            .record_external_invoice_issued(&invoice, at(second))
            .unwrap();
        (invoice, handoff)
    }

    fn credit_request(
        tenant: TenantId,
        org: OrganizationId,
        original: DocumentId,
        amount: i64,
    ) -> InvoiceRequest {
        InvoiceRequest::new(
            tenant,
            org,
            "CR-1".into(),
            InvoiceRequestKind::Credit,
            vec![InvoiceRequestSource {
                id: new_id(),
                source_type: InvoiceRequestSourceType::ExternalInvoice,
                source_document_id: original,
                amount: money(amount),
                currency: "CNY".into(),
            }],
            money(amount),
            "CNY".into(),
            Some(original),
            new_id(),
            at(10),
        )
        .unwrap()
    }

    #[test]
    fn partial_issuance_round_trips_and_finishes_without_overissue() {
        let mut request = normal_request(100);
        submit_and_approve(&mut request);
        let mut registry = ExternalInvoiceEventRegistry::default();
        issue_handoff(&mut request, 40, &mut registry, 7);
        assert_eq!(request.status, InvoiceRequestStatus::PartiallyIssued);
        assert_eq!(request.issued_amount, money(40));
        issue_handoff(&mut request, 60, &mut registry, 12);
        assert_eq!(request.status, InvoiceRequestStatus::Issued);
        assert_eq!(request.issued_amount, money(100));
        assert!(request
            .queue_handoff("provider-a".into(), money(1), new_id(), at(9))
            .is_err());
        assert!(request.submit(new_id(), at(9)).is_err());
    }

    #[test]
    fn reconciled_unknown_handoff_unfreezes_cancellation() {
        let mut request = normal_request(100);
        submit_and_approve(&mut request);
        let mut handoff = request
            .queue_handoff("provider-a".into(), money(100), new_id(), at(3))
            .unwrap();
        let attempt = handoff.start_sending(new_id(), at(4)).unwrap();
        handoff
            .complete_attempt(
                attempt,
                InvoiceHandoffOutcome::Unknown,
                None,
                None,
                Some("timeout".into()),
                at(5),
            )
            .unwrap();
        assert!(matches!(
            request.cancel(new_id(), "cancel".into(), at(6), &[handoff.clone()]),
            Err(InvoiceError::FrozenHandoff(_))
        ));
        request
            .cancel_after_reconciliation(
                new_id(),
                "cancel".into(),
                at(7),
                &[handoff.clone()],
                &BTreeSet::from([handoff.id]),
            )
            .unwrap();
        assert_eq!(request.status, InvoiceRequestStatus::Cancelled);
        assert_eq!(request.released_amount, money(100));
    }

    #[test]
    fn retry_from_handoff_pending_keeps_request_version() {
        let mut request = normal_request(100);
        submit_and_approve(&mut request);
        let mut handoff = request
            .queue_handoff("provider-a".into(), money(100), new_id(), at(3))
            .unwrap();
        let version = request.version;
        let attempt = handoff.start_sending(new_id(), at(4)).unwrap();
        handoff
            .complete_attempt(
                attempt,
                InvoiceHandoffOutcome::Rejected,
                None,
                None,
                Some("rejected".into()),
                at(5),
            )
            .unwrap();
        let retry = request
            .queue_handoff("provider-b".into(), money(100), new_id(), at(6))
            .unwrap();
        assert_eq!(request.status, InvoiceRequestStatus::HandoffPending);
        assert_eq!(request.version, version);
        assert_ne!(retry.id, handoff.id);
    }

    #[test]
    fn source_totals_currencies_and_non_negative_amounts_are_enforced() {
        let tenant = new_id();
        let org = new_id();
        let sources = vec![
            source(new_id(), money(60), "CNY"),
            source(new_id(), money(40), "CNY"),
        ];
        let request = InvoiceRequest::new(
            tenant,
            org,
            "INV-2".into(),
            InvoiceRequestKind::Normal,
            sources.clone(),
            money(100),
            "CNY".into(),
            None,
            new_id(),
            at(0),
        )
        .unwrap();
        assert_eq!(request.source_total().unwrap(), money(100));

        let mut mixed = sources.clone();
        mixed[0].currency = "USD".into();
        assert!(InvoiceRequest::new(
            tenant,
            org,
            "INV-2".into(),
            InvoiceRequestKind::Normal,
            mixed,
            money(100),
            "CNY".into(),
            None,
            new_id(),
            at(0),
        )
        .is_err());
        let duplicate = vec![sources[0].clone(), sources[0].clone()];
        assert!(InvoiceRequest::new(
            tenant,
            org,
            "INV-2".into(),
            InvoiceRequestKind::Normal,
            duplicate,
            money(120),
            "CNY".into(),
            None,
            new_id(),
            at(0),
        )
        .is_err());
        let negative = vec![source(
            new_id(),
            Money::new(Decimal::from(-1), "negative").unwrap(),
            "CNY",
        )];
        assert!(InvoiceRequest::new(
            tenant,
            org,
            "INV-2".into(),
            InvoiceRequestKind::Normal,
            negative,
            money(1),
            "CNY".into(),
            None,
            new_id(),
            at(0),
        )
        .is_err());
        assert!(InvoiceRequest::new(
            tenant,
            org,
            "INV-2".into(),
            InvoiceRequestKind::Normal,
            sources,
            money(99),
            "CNY".into(),
            None,
            new_id(),
            at(0),
        )
        .is_err());
    }

    #[test]
    fn rejection_cancellation_and_draft_cancel_have_distinct_release_semantics() {
        let mut rejected = normal_request(100);
        rejected.submit(new_id(), at(1)).unwrap();
        rejected
            .reject(new_id(), "资料不完整".into(), at(2))
            .unwrap();
        assert_eq!(rejected.status, InvoiceRequestStatus::Rejected);
        assert_eq!(rejected.released_amount, money(100));
        assert!(rejected.approve(new_id(), at(3)).is_err());

        let mut cancelled = normal_request(100);
        submit_and_approve(&mut cancelled);
        cancelled
            .cancel(new_id(), "客户撤回".into(), at(3), &[])
            .unwrap();
        assert_eq!(cancelled.status, InvoiceRequestStatus::Cancelled);
        assert_eq!(cancelled.released_amount, money(100));
        assert!(cancelled
            .queue_handoff("provider-a".into(), money(1), new_id(), at(4))
            .is_err());

        let mut draft = normal_request(100);
        draft.cancel(new_id(), "误建".into(), at(1), &[]).unwrap();
        assert_eq!(draft.released_amount, Money::ZERO);
    }

    #[test]
    fn partial_cancel_releases_only_unissued_amount() {
        let mut request = normal_request(100);
        submit_and_approve(&mut request);
        let mut registry = ExternalInvoiceEventRegistry::default();
        let (_, accepted) = issue_handoff(&mut request, 40, &mut registry, 7);
        request
            .cancel(new_id(), "剩余不再开具".into(), at(8), &[accepted])
            .unwrap();
        assert_eq!(request.status, InvoiceRequestStatus::Cancelled);
        assert_eq!(request.issued_amount, money(40));
        assert_eq!(request.released_amount, money(60));
        request.validate().unwrap();
    }

    #[test]
    fn unknown_handoff_freezes_cancel_and_cannot_retry() {
        let mut request = normal_request(100);
        submit_and_approve(&mut request);
        let mut handoff = request
            .queue_handoff("provider-a".into(), money(100), new_id(), at(3))
            .unwrap();
        assert!(request
            .cancel(
                new_id(),
                "撤回".into(),
                at(4),
                std::slice::from_ref(&handoff),
            )
            .is_err());
        let attempt = handoff.start_sending(new_id(), at(4)).unwrap();
        handoff
            .complete_attempt(
                attempt,
                InvoiceHandoffOutcome::Unknown,
                None,
                None,
                Some("TIMEOUT".into()),
                at(5),
            )
            .unwrap();
        assert_eq!(handoff.status, InvoiceHandoffStatus::Unknown);
        assert!(matches!(
            request.cancel(
                new_id(),
                "撤回".into(),
                at(6),
                std::slice::from_ref(&handoff),
            ),
            Err(InvoiceError::FrozenHandoff(_))
        ));
        assert!(handoff.start_sending(new_id(), at(6)).is_err());
        assert!(handoff
            .complete_attempt(
                attempt,
                InvoiceHandoffOutcome::Rejected,
                None,
                None,
                Some("LATE".into()),
                at(6),
            )
            .is_err());
    }

    #[test]
    fn rejected_handoff_releases_request_for_cancellation() {
        let mut request = normal_request(100);
        submit_and_approve(&mut request);
        let mut handoff = request
            .queue_handoff("provider-a".into(), money(100), new_id(), at(3))
            .unwrap();
        let attempt = handoff.start_sending(new_id(), at(4)).unwrap();
        handoff
            .complete_attempt(
                attempt,
                InvoiceHandoffOutcome::Rejected,
                None,
                None,
                Some("REJECTED".into()),
                at(5),
            )
            .unwrap();
        request
            .cancel(new_id(), "停止开票".into(), at(6), &[handoff])
            .unwrap();
        assert_eq!(request.released_amount, money(100));
    }

    #[test]
    fn credit_limit_uses_original_unred_amount_and_other_commitments() {
        let mut original_request = normal_request(100);
        submit_and_approve(&mut original_request);
        let mut registry = ExternalInvoiceEventRegistry::default();
        let (mut original, _) = issue_handoff(&mut original_request, 100, &mut registry, 7);
        let red = ExternalInvoiceEvent {
            id: new_id(),
            tenant_id: original.tenant_id,
            organization_id: original.organization_id,
            provider: original.provider.clone(),
            event_id: "red-30".into(),
            sequence: 2,
            external_invoice_id: original.id,
            kind: ExternalInvoiceEventKind::RedInvoiced,
            amount: money(30),
            currency: "CNY".into(),
            occurred_at: at(8),
            recorded_at: at(8),
        };
        apply_external_invoice_event(&mut original, &red, &mut registry).unwrap();
        assert_eq!(original.remaining_red_invoice_amount().unwrap(), money(70));
        let too_large = credit_request(
            original.tenant_id,
            original.organization_id,
            original.id,
            80,
        );
        assert!(matches!(
            too_large.validate_credit_limit(&original, Money::ZERO),
            Err(InvoiceError::CreditLimitExceeded { .. })
        ));
        let valid = credit_request(
            original.tenant_id,
            original.organization_id,
            original.id,
            70,
        );
        valid.validate_credit_limit(&original, Money::ZERO).unwrap();
        assert!(valid.validate_credit_limit(&original, money(1)).is_err());
    }

    #[test]
    fn duplicate_and_out_of_order_events_are_idempotent_without_regression() {
        let mut request = normal_request(100);
        submit_and_approve(&mut request);
        let mut registry = ExternalInvoiceEventRegistry::default();
        let mut handoff = request
            .queue_handoff("provider-a".into(), money(100), new_id(), at(3))
            .unwrap();
        let attempt = handoff.start_sending(new_id(), at(4)).unwrap();
        let external_id = new_id();
        handoff
            .complete_attempt(
                attempt,
                InvoiceHandoffOutcome::Accepted,
                None,
                Some(external_id),
                None,
                at(5),
            )
            .unwrap();
        let mut invoice =
            ExternalInvoice::pending_from_handoff(&handoff, external_id, "EXT-1".into()).unwrap();
        let issued = ExternalInvoiceEvent {
            id: new_id(),
            tenant_id: invoice.tenant_id,
            organization_id: invoice.organization_id,
            provider: invoice.provider.clone(),
            event_id: "event-1".into(),
            sequence: 1,
            external_invoice_id: invoice.id,
            kind: ExternalInvoiceEventKind::Issued,
            amount: money(100),
            currency: "CNY".into(),
            occurred_at: at(6),
            recorded_at: at(6),
        };
        let mut gap = issued.clone();
        gap.id = new_id();
        gap.event_id = "event-3".into();
        gap.sequence = 3;
        gap.kind = ExternalInvoiceEventKind::Voided;
        gap.amount = Money::ZERO;
        assert!(matches!(
            apply_external_invoice_event(&mut invoice, &gap, &mut registry),
            Err(InvoiceError::OutOfOrderSequence {
                expected: 1,
                actual: 3
            })
        ));
        assert_eq!(invoice.last_sequence, 0);
        assert_eq!(invoice.status, ExternalInvoiceStatus::Pending);
        apply_external_invoice_event(&mut invoice, &issued, &mut registry).unwrap();
        let version = invoice.version;
        assert_eq!(
            apply_external_invoice_event(&mut invoice, &issued, &mut registry).unwrap(),
            ExternalInvoiceEventDisposition::Duplicate
        );
        assert_eq!(invoice.version, version);
        let mut conflict = issued.clone();
        conflict.amount = money(99);
        assert!(matches!(
            apply_external_invoice_event(&mut invoice, &conflict, &mut registry),
            Err(InvoiceError::ConflictingDuplicateEvent)
        ));
        let mut stale = issued.clone();
        stale.id = new_id();
        stale.event_id = "stale".into();
        stale.sequence = 1;
        assert!(matches!(
            apply_external_invoice_event(&mut invoice, &stale, &mut registry),
            Err(InvoiceError::OutOfOrderSequence {
                expected: 2,
                actual: 1
            })
        ));
        let mut void = gap;
        void.event_id = "event-2".into();
        void.sequence = 2;
        apply_external_invoice_event(&mut invoice, &void, &mut registry).unwrap();
        assert_eq!(invoice.status, ExternalInvoiceStatus::Voided);
        assert!(invoice.remaining_red_invoice_amount().unwrap().is_zero());
        assert!(apply_external_invoice_event(&mut invoice, &issued, &mut registry).is_ok());
        assert_eq!(invoice.status, ExternalInvoiceStatus::Voided);
    }

    #[test]
    fn red_invoicing_is_cumulative_terminal_and_never_exceeds_original() {
        let mut request = normal_request(100);
        submit_and_approve(&mut request);
        let mut registry = ExternalInvoiceEventRegistry::default();
        let (mut invoice, _) = issue_handoff(&mut request, 100, &mut registry, 7);
        let (tenant_id, organization_id, provider, invoice_id) = (
            invoice.tenant_id,
            invoice.organization_id,
            invoice.provider.clone(),
            invoice.id,
        );
        let red = |sequence, amount, event_id: &str| ExternalInvoiceEvent {
            id: new_id(),
            tenant_id,
            organization_id,
            provider: provider.clone(),
            event_id: event_id.into(),
            sequence,
            external_invoice_id: invoice_id,
            kind: ExternalInvoiceEventKind::RedInvoiced,
            amount: money(amount),
            currency: "CNY".into(),
            occurred_at: at(8),
            recorded_at: at(8),
        };
        apply_external_invoice_event(&mut invoice, &red(2, 60, "red-60"), &mut registry).unwrap();
        assert_eq!(invoice.status, ExternalInvoiceStatus::Issued);
        assert!(matches!(
            apply_external_invoice_event(&mut invoice, &red(3, 50, "red-excess"), &mut registry),
            Err(InvoiceError::AmountOutOfRange { .. })
        ));
        assert_eq!(invoice.last_sequence, 2);
        assert_eq!(invoice.red_invoiced_amount, money(60));
        apply_external_invoice_event(&mut invoice, &red(3, 40, "red-40"), &mut registry).unwrap();
        assert_eq!(invoice.red_invoiced_amount, money(100));
        assert_eq!(invoice.status, ExternalInvoiceStatus::RedInvoiced);
        assert!(
            apply_external_invoice_event(&mut invoice, &red(4, 1, "red-extra"), &mut registry)
                .is_err()
        );
        assert_eq!(invoice.red_invoiced_amount, money(100));
    }

    #[test]
    fn public_records_reject_unknown_json_fields() {
        let value = serde_json::to_value(normal_request(100)).unwrap();
        let mut unknown = value.clone();
        unknown
            .as_object_mut()
            .unwrap()
            .insert("unexpected".into(), json!(true));
        assert!(serde_json::from_value::<InvoiceRequest>(unknown).is_err());
        assert!(serde_json::from_value::<InvoiceRequestStatus>(json!("approved_now")).is_err());
        assert!(serde_json::from_value::<InvoiceHandoffStatus>(json!({"queued": true})).is_err());
    }
}
