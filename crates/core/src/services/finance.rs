//! 财务往来服务：跨单收付款分配、整笔冲销与应收应付账龄。
//!
//! 金额使用 Decimal/Money；收付款头、分配、单据余额、审计和 Outbox 在同一事务写入。
//! 已过账分配不可修改，退款/冲销通过负向分配的反向流水完成。

use crate::domain::finance::{
    AgingBucket, FinanceAgingItem, FinanceAgingQuery, FinanceAgingReport, FinancePayment,
    FinancePaymentResult, FinancePaymentStatus, NewPaymentAllocation, PaymentAllocation,
};
use crate::domain::ids::{new_id, DocumentId, OrganizationId, TenantId, UserId};
use crate::domain::purchase::{FinanceDirection, FinanceDocument, FinanceStatus};
use crate::domain::quantity::Money;
use crate::repository::{AuditEvent, Database, IdempotencyClaim, OutboxEvent, Transaction};
use crate::AppError;
use rust_decimal::Decimal;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use time::{Date, OffsetDateTime, UtcOffset};

#[derive(Serialize)]
struct PaymentRequest<'a> {
    tenant_id: TenantId,
    organization_id: OrganizationId,
    finance_document_id: DocumentId,
    amount: Decimal,
    method: &'a str,
    note: Option<&'a str>,
}

#[derive(Serialize)]
struct AllocatedPaymentRequest<'a> {
    tenant_id: TenantId,
    organization_id: OrganizationId,
    allocations: Vec<NewPaymentAllocation>,
    method: &'a str,
    note: Option<&'a str>,
}

#[derive(Serialize)]
struct VoidDocumentRequest<'a> {
    tenant_id: TenantId,
    organization_id: OrganizationId,
    finance_document_id: DocumentId,
    expected_version: i64,
    reason: &'a str,
}

#[derive(Serialize)]
struct ReversalRequest<'a> {
    tenant_id: TenantId,
    organization_id: OrganizationId,
    payment_id: DocumentId,
    reason: &'a str,
}

#[derive(Clone)]
pub struct FinanceService {
    db: Arc<dyn Database>,
}

impl FinanceService {
    pub fn new(db: Arc<dyn Database>) -> FinanceService {
        FinanceService { db }
    }

    pub fn invoice_service(&self) -> crate::services::InvoiceService {
        crate::services::InvoiceService::new(Arc::clone(&self.db))
    }

    /// 兼容旧单笔入口：登记一笔收款/付款并核销到一张单据。
    pub async fn record_payment(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        finance_document_id: DocumentId,
        amount: Decimal,
        method: &str,
        note: Option<String>,
    ) -> Result<(FinancePayment, FinanceDocument), AppError> {
        self.record_payment_with_key(
            tenant_id,
            organization_id,
            finance_document_id,
            amount,
            method,
            note,
            &new_id().to_string(),
        )
        .await
    }

    /// 使用调用方幂等键登记单笔收付款；重复请求返回首次提交的流水和单据。
    #[allow(clippy::too_many_arguments)]
    pub async fn record_payment_with_key(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        finance_document_id: DocumentId,
        amount: Decimal,
        method: &str,
        note: Option<String>,
        idempotency_key: &str,
    ) -> Result<(FinancePayment, FinanceDocument), AppError> {
        self.record_payment_with_key_and_actor(
            tenant_id,
            organization_id,
            finance_document_id,
            amount,
            method,
            note,
            idempotency_key,
            None,
        )
        .await
    }

    /// 与旧入口相同的返回形状，但审计记录真实服务器操作者。
    #[allow(clippy::too_many_arguments)]
    pub async fn record_payment_with_key_and_actor(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        finance_document_id: DocumentId,
        amount: Decimal,
        method: &str,
        note: Option<String>,
        idempotency_key: &str,
        actor_user_id: Option<UserId>,
    ) -> Result<(FinancePayment, FinanceDocument), AppError> {
        validate_payment_input(amount, method, idempotency_key)?;
        let request = PaymentRequest {
            tenant_id,
            organization_id,
            finance_document_id,
            amount,
            method: method.trim(),
            note: note.as_deref(),
        };
        let request_hash = hash_request(&request)?;
        let mut tx = self.db.begin().await?;
        match tx
            .claim_idempotency(tenant_id, idempotency_key, &request_hash)
            .await?
        {
            IdempotencyClaim::Replay(json) => {
                return serde_json::from_str(&json)
                    .map_err(|e| AppError::Storage(format!("幂等收付款结果无法解析：{e}")));
            }
            IdempotencyClaim::New => {}
        }
        let result = post_allocated_payment(
            &mut tx,
            tenant_id,
            organization_id,
            vec![NewPaymentAllocation {
                finance_document_id,
                amount,
            }],
            method,
            note,
            actor_user_id,
        )
        .await?;
        let response = serde_json::to_string(&(&result.payment, &result.documents[0]))
            .map_err(|e| AppError::Storage(e.to_string()))?;
        tx.save_idempotency_response(tenant_id, idempotency_key, &response)
            .await?;
        tx.commit().await?;
        Ok((result.payment, result.documents[0].clone()))
    }

    /// 一笔收付款分配到一个或多个销售/采购来源的应收应付单据。
    pub async fn record_allocated_payment_with_key(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        allocations: Vec<NewPaymentAllocation>,
        method: &str,
        note: Option<String>,
        idempotency_key: &str,
    ) -> Result<FinancePaymentResult, AppError> {
        self.record_allocated_payment_with_key_and_actor(
            tenant_id,
            organization_id,
            allocations,
            method,
            note,
            idempotency_key,
            None,
        )
        .await
    }

    /// 跨单收付款；全部余额校验、行锁、分配、审计和 Outbox 均在同一事务内。
    #[allow(clippy::too_many_arguments)]
    pub async fn record_allocated_payment_with_key_and_actor(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        allocations: Vec<NewPaymentAllocation>,
        method: &str,
        note: Option<String>,
        idempotency_key: &str,
        actor_user_id: Option<UserId>,
    ) -> Result<FinancePaymentResult, AppError> {
        validate_method_and_key(method, idempotency_key)?;
        let allocations = normalize_allocations(allocations)?;
        let request = AllocatedPaymentRequest {
            tenant_id,
            organization_id,
            allocations: allocations.clone(),
            method: method.trim(),
            note: note.as_deref(),
        };
        let request_hash = hash_request(&request)?;
        let mut tx = self.db.begin().await?;
        match tx
            .claim_idempotency(tenant_id, idempotency_key, &request_hash)
            .await?
        {
            IdempotencyClaim::Replay(json) => {
                return serde_json::from_str(&json)
                    .map_err(|e| AppError::Storage(format!("幂等跨单收付款结果无法解析：{e}")));
            }
            IdempotencyClaim::New => {}
        }
        let result = post_allocated_payment(
            &mut tx,
            tenant_id,
            organization_id,
            allocations,
            method,
            note,
            actor_user_id,
        )
        .await?;
        save_and_commit(tx, tenant_id, idempotency_key, &result).await?;
        Ok(result)
    }

    /// 整笔冲销/退款：新增等额负向分配，恢复原单据未结余额并标记原流水已冲销。
    pub async fn reverse_payment_with_key(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        payment_id: DocumentId,
        reason: String,
        idempotency_key: &str,
    ) -> Result<FinancePaymentResult, AppError> {
        self.reverse_payment_with_key_and_actor(
            tenant_id,
            organization_id,
            payment_id,
            reason,
            idempotency_key,
            None,
        )
        .await
    }

    /// 带操作者审计的整笔冲销。原流水和全部分配保持不可变历史。
    #[allow(clippy::too_many_arguments)]
    pub async fn reverse_payment_with_key_and_actor(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        payment_id: DocumentId,
        reason: String,
        idempotency_key: &str,
        actor_user_id: Option<UserId>,
    ) -> Result<FinancePaymentResult, AppError> {
        let reason = reason.trim();
        if reason.is_empty() {
            return Err(AppError::Validation("冲销原因不能为空".into()));
        }
        validate_key(idempotency_key)?;
        let request = ReversalRequest {
            tenant_id,
            organization_id,
            payment_id,
            reason,
        };
        let request_hash = hash_request(&request)?;
        let mut tx = self.db.begin().await?;
        match tx
            .claim_idempotency(tenant_id, idempotency_key, &request_hash)
            .await?
        {
            IdempotencyClaim::Replay(json) => {
                return serde_json::from_str(&json)
                    .map_err(|e| AppError::Storage(format!("幂等冲销结果无法解析：{e}")));
            }
            IdempotencyClaim::New => {}
        }
        let (original, original_allocations) = tx
            .find_finance_payment_for_update(tenant_id, organization_id, payment_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("收付款流水 {payment_id}")))?;
        if original.status != FinancePaymentStatus::Posted || original.reversal_of_id.is_some() {
            return Err(AppError::Conflict(
                "该流水已冲销或本身是冲销流水，不能重复冲销".into(),
            ));
        }
        if original_allocations.is_empty()
            || original_allocations
                .iter()
                .any(|line| line.amount.value() <= Decimal::ZERO)
        {
            return Err(AppError::Conflict("原流水没有可冲销的正向分配".into()));
        }

        let mut lines_by_document = BTreeMap::new();
        for line in &original_allocations {
            lines_by_document.insert(line.finance_document_id, line);
        }
        let mut updated_documents = Vec::with_capacity(lines_by_document.len());
        for (document_id, line) in lines_by_document {
            let mut document = tx
                .find_finance_document_for_update(tenant_id, organization_id, document_id)
                .await?
                .ok_or_else(|| AppError::NotFound(format!("财务单据 {document_id}")))?;
            validate_document_for_allocation(&document)?;
            if document.settled_amount.value() < line.amount.value() {
                return Err(AppError::Conflict(format!(
                    "单据 {} 当前已结金额不足以冲销原分配 {}",
                    document.document_no, line.amount
                )));
            }
            document.settled_amount = Money::new(
                document.settled_amount.value() - line.amount.value(),
                "settled_after_reversal",
            )?;
            document.status = status_for_settled(&document);
            document.version += 1;
            tx.update_finance_document_settled(&document, document.version - 1)
                .await?;
            updated_documents.push(document);
        }

        let now = OffsetDateTime::now_utc();
        let reversal = FinancePayment {
            id: new_id(),
            tenant_id,
            organization_id,
            finance_document_id: original.finance_document_id,
            direction: original.direction,
            partner_id: original.partner_id,
            amount: original.amount,
            method: "reversal".into(),
            note: Some(reason.to_string()),
            paid_at: now,
            correlation_id: new_id(),
            status: FinancePaymentStatus::Posted,
            reversal_of_id: Some(original.id),
            reversed_at: None,
        };
        let reversal_allocations = original_allocations
            .iter()
            .map(|line| {
                Ok::<_, AppError>(PaymentAllocation {
                    id: new_id(),
                    tenant_id,
                    organization_id,
                    payment_id: reversal.id,
                    finance_document_id: line.finance_document_id,
                    amount: Money::new(-line.amount.value(), "reversal_allocation")?,
                    created_at: now,
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        tx.insert_payment(&reversal, &reversal_allocations).await?;
        tx.mark_finance_payment_reversed(tenant_id, organization_id, original.id, now)
            .await?;
        let detail = serde_json::json!({
            "reversal_payment_id": reversal.id,
            "original_payment_id": original.id,
            "reason": reason,
            "amount": reversal.amount.to_string(),
            "allocations": reversal_allocations.iter().map(|line| serde_json::json!({
                "finance_document_id": line.finance_document_id,
                "amount": line.amount.to_string()
            })).collect::<Vec<_>>()
        });
        append_payment_audit_and_outbox(
            &mut tx,
            &reversal,
            "finance.payment_reversed",
            detail.clone(),
            actor_user_id,
            now,
        )
        .await?;
        let result = FinancePaymentResult {
            payment: reversal,
            allocations: reversal_allocations,
            documents: updated_documents,
        };
        save_and_commit(tx, tenant_id, idempotency_key, &result).await?;
        Ok(result)
    }

    /// 当前组织的应收应付；不允许退化为只看 tenant 的宽范围查询。
    pub async fn list_documents(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
    ) -> Result<Vec<FinanceDocument>, AppError> {
        self.db
            .list_finance_documents_for_organization(tenant_id, organization_id)
            .await
    }

    pub async fn list_payments(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
    ) -> Result<Vec<(FinancePayment, Vec<PaymentAllocation>)>, AppError> {
        self.db
            .list_finance_payments(tenant_id, organization_id)
            .await
    }

    /// 作废未核销的正向财务单据；状态、作废时间、审计、Outbox 和幂等响应原子提交。
    pub async fn void_document(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        document_id: DocumentId,
        actor_user_id: UserId,
        expected_version: i64,
        reason: &str,
        idempotency_key: &str,
    ) -> Result<FinanceDocument, AppError> {
        let reason = reason.trim();
        if reason.is_empty() {
            return Err(AppError::Validation("作废原因不能为空".into()));
        }
        validate_key(idempotency_key)?;
        let request = VoidDocumentRequest {
            tenant_id,
            organization_id,
            finance_document_id: document_id,
            expected_version,
            reason,
        };
        let request_hash = hash_request(&request)?;
        let mut tx = self.db.begin().await?;
        match tx
            .claim_idempotency(tenant_id, idempotency_key, &request_hash)
            .await?
        {
            IdempotencyClaim::Replay(json) => {
                return serde_json::from_str(&json)
                    .map_err(|e| AppError::Storage(format!("幂等作废结果无法解析：{e}")));
            }
            IdempotencyClaim::New => {}
        }
        let mut document = tx
            .find_finance_document_for_update(tenant_id, organization_id, document_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("财务单据 {document_id}")))?;
        if document.status == FinanceStatus::Void {
            return Err(AppError::Conflict(format!(
                "单据 {} 已作废",
                document.document_no
            )));
        }
        if document.version != expected_version {
            return Err(AppError::Conflict(format!(
                "单据 {} 当前版本 {}，请求版本 {} 已过期",
                document.document_no, document.version, expected_version
            )));
        }
        if document.amount.value() <= Decimal::ZERO {
            return Err(AppError::Conflict(format!(
                "单据 {} 是退货贷项，不能直接作废",
                document.document_no
            )));
        }
        if document.settled_amount.value() != Decimal::ZERO
            || document.status != FinanceStatus::Open
        {
            return Err(AppError::Conflict(format!(
                "单据 {} 已有核销或已结状态，请先按原分配整笔冲销；作废不会删除收付款历史",
                document.document_no
            )));
        }
        let now = OffsetDateTime::now_utc();
        tx.mark_finance_document_void(
            tenant_id,
            organization_id,
            document_id,
            expected_version,
            now,
        )
        .await?;
        document.status = FinanceStatus::Void;
        document.version = expected_version + 1;
        let detail = serde_json::json!({
            "finance_document_id": document.id,
            "document_no": document.document_no,
            "previous_version": expected_version,
            "version": document.version,
            "reason": reason,
            "voided_at": now.to_string(),
        });
        tx.append_audit(&AuditEvent {
            id: new_id(),
            tenant_id,
            actor_user_id: Some(actor_user_id),
            action: "finance.document_voided".into(),
            target_type: "finance_document".into(),
            target_id: document_id,
            detail: detail.clone(),
            occurred_at: now,
        })
        .await?;
        tx.append_outbox(&OutboxEvent {
            id: new_id(),
            tenant_id,
            event_type: "finance.document_voided".into(),
            payload: detail,
            created_at: now,
        })
        .await?;
        let response = serde_json::to_string(&document)
            .map_err(|e| AppError::Storage(format!("财务作废结果无法序列化：{e}")))?;
        tx.save_idempotency_response(tenant_id, idempotency_key, &response)
            .await?;
        tx.commit().await?;
        Ok(document)
    }

    /// 按统计时点、到期日范围、方向、伙伴和账龄区间查询未核销项目。
    pub async fn aging(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        query: FinanceAgingQuery,
    ) -> Result<FinanceAgingReport, AppError> {
        if query
            .due_from
            .is_some_and(|from| query.due_to.is_some_and(|to| from > to))
        {
            return Err(AppError::Validation(
                "到期日开始日期不能晚于结束日期".into(),
            ));
        }
        let snapshot_before = query
            .as_of
            .next_day()
            .ok_or_else(|| AppError::Validation("as_of 超出可支持的日期范围".into()))?
            .midnight()
            .assume_offset(UtcOffset::UTC);
        let snapshots = self
            .db
            .list_finance_document_snapshots_as_of(tenant_id, organization_id, snapshot_before)
            .await?;
        let mut items = Vec::new();
        let mut buckets: BTreeMap<AgingBucket, Money> = [
            AgingBucket::NotDue,
            AgingBucket::Days1To30,
            AgingBucket::Days31To60,
            AgingBucket::Days61To90,
            AgingBucket::Over90,
            AgingBucket::Undated,
        ]
        .into_iter()
        .map(|bucket| (bucket, Money::ZERO))
        .collect();
        let mut receivable_total = Money::ZERO;
        let mut payable_total = Money::ZERO;
        let mut overdue_total = Money::ZERO;

        for (mut document, settled_amount) in snapshots {
            // 存储层已按 voided_at 还原时点状态；未知作废时间的旧数据仍保守排除。
            if document.status == FinanceStatus::Void || document.amount.value() <= Decimal::ZERO {
                continue;
            }
            if query
                .direction
                .is_some_and(|direction| direction != document.direction)
                || query
                    .partner_id
                    .is_some_and(|partner| Some(partner) != document.partner_id)
            {
                continue;
            }
            if settled_amount.value() < Decimal::ZERO
                || settled_amount.value() > document.amount.value()
            {
                return Err(AppError::Storage(format!(
                    "财务单据 {} 在快照时点的分配净额超出未结边界：{} / {}",
                    document.document_no, settled_amount, document.amount
                )));
            }
            // 当前余额只是写入优化投影；历史已结、状态和账龄一律由快照净额还原。
            document.settled_amount = settled_amount;
            document.status = status_for_settled(&document);
            let outstanding = Money::new(
                document.amount.value() - document.settled_amount.value(),
                "outstanding",
            )?;
            if outstanding.value() <= Decimal::ZERO {
                continue;
            }
            let due_date = document
                .due_date
                .as_deref()
                .map(|value| {
                    Date::parse(
                        value,
                        time::macros::format_description!("[year]-[month]-[day]"),
                    )
                    .map_err(|e| {
                        AppError::Storage(format!(
                            "财务单据 {} 到期日无效：{e}",
                            document.document_no
                        ))
                    })
                })
                .transpose()?;
            if query
                .due_from
                .is_some_and(|from| due_date.is_none_or(|due| due < from))
                || query
                    .due_to
                    .is_some_and(|to| due_date.is_none_or(|due| due > to))
            {
                continue;
            }
            let (days_overdue, bucket) = match due_date {
                Some(due) => {
                    let days = (query.as_of - due).whole_days().max(0);
                    let bucket = if days == 0 {
                        AgingBucket::NotDue
                    } else {
                        AgingBucket::for_overdue_days(days)
                    };
                    (Some(days), bucket)
                }
                None => (None, AgingBucket::Undated),
            };
            if query.bucket.is_some_and(|selected| selected != bucket) {
                continue;
            }
            let bucket_total = buckets
                .get_mut(&bucket)
                .expect("all aging buckets initialized");
            *bucket_total = *bucket_total + outstanding;
            match document.direction {
                FinanceDirection::Receivable => receivable_total = receivable_total + outstanding,
                FinanceDirection::Payable => payable_total = payable_total + outstanding,
            }
            if matches!(
                bucket,
                AgingBucket::Days1To30
                    | AgingBucket::Days31To60
                    | AgingBucket::Days61To90
                    | AgingBucket::Over90
            ) {
                overdue_total = overdue_total + outstanding;
            }
            items.push(FinanceAgingItem {
                document,
                outstanding,
                days_overdue,
                bucket,
            });
        }
        items.sort_by(|left, right| {
            left.document
                .due_date
                .is_none()
                .cmp(&right.document.due_date.is_none())
                .then_with(|| left.document.due_date.cmp(&right.document.due_date))
                .then_with(|| left.document.document_no.cmp(&right.document.document_no))
        });
        Ok(FinanceAgingReport {
            as_of: query.as_of,
            items,
            buckets,
            receivable_total,
            payable_total,
            overdue_total,
        })
    }
}

fn validate_payment_input(amount: Decimal, method: &str, key: &str) -> Result<(), AppError> {
    if amount <= Decimal::ZERO {
        return Err(AppError::Validation("收付款金额必须大于 0".into()));
    }
    Money::new(amount, "payment_amount")?;
    validate_method_and_key(method, key)
}

fn validate_method_and_key(method: &str, key: &str) -> Result<(), AppError> {
    if method.trim().is_empty() {
        return Err(AppError::Validation("收付款方式不能为空".into()));
    }
    validate_key(key)
}

fn validate_key(key: &str) -> Result<(), AppError> {
    if key.trim().is_empty() {
        return Err(AppError::Validation("缺少幂等键 idempotency_key".into()));
    }
    Ok(())
}

fn normalize_allocations(
    mut allocations: Vec<NewPaymentAllocation>,
) -> Result<Vec<NewPaymentAllocation>, AppError> {
    if allocations.is_empty() {
        return Err(AppError::Validation("跨单收付款至少需要一条分配".into()));
    }
    let mut seen = HashSet::new();
    for line in &mut allocations {
        if line.amount <= Decimal::ZERO {
            return Err(AppError::Validation("每张单据的分配金额必须大于 0".into()));
        }
        Money::new(line.amount, "allocation_amount")?;
        if !seen.insert(line.finance_document_id) {
            return Err(AppError::Validation(format!(
                "财务单据 {} 在同一笔收付款中重复分配",
                line.finance_document_id
            )));
        }
    }
    allocations.sort_by_key(|line| line.finance_document_id);
    Ok(allocations)
}

#[allow(clippy::too_many_arguments)]
async fn post_allocated_payment(
    tx: &mut Box<dyn Transaction>,
    tenant_id: TenantId,
    organization_id: OrganizationId,
    allocations: Vec<NewPaymentAllocation>,
    method: &str,
    note: Option<String>,
    actor_user_id: Option<UserId>,
) -> Result<FinancePaymentResult, AppError> {
    let allocations = normalize_allocations(allocations)?;
    let total = allocations.iter().try_fold(Decimal::ZERO, |sum, line| {
        sum.checked_add(line.amount)
            .ok_or_else(|| AppError::Validation("收付款分配总额超出范围".into()))
    })?;
    let total = Money::new(total, "payment_amount")?;
    let mut documents = Vec::with_capacity(allocations.len());
    let mut direction = None;
    let mut partner_id = None;
    for line in &allocations {
        let document = tx
            .find_finance_document_for_update(tenant_id, organization_id, line.finance_document_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("财务单据 {}", line.finance_document_id)))?;
        if let Some(expected) = direction {
            if expected != document.direction {
                return Err(AppError::Validation(
                    "一笔收付款不能同时分配应收和应付单据".into(),
                ));
            }
        } else {
            direction = Some(document.direction);
            partner_id = document.partner_id;
        }
        if document.partner_id != partner_id {
            return Err(AppError::Validation(
                "一笔收付款只能分配给同一客户或供应商".into(),
            ));
        }
        validate_document_for_allocation(&document)?;
        let mut updated = document;
        updated.settled_amount = Money::new(
            updated.settled_amount.value() + line.amount,
            "settled_after",
        )?;
        if updated.settled_amount.value() > updated.amount.value() {
            return Err(AppError::Validation(format!(
                "核销金额超过单据未结余额：{} 已结 {} + 本次 {} > {}",
                updated.document_no,
                updated.settled_amount.value() - line.amount,
                line.amount,
                updated.amount
            )));
        }
        updated.status = status_for_settled(&updated);
        updated.version += 1;
        tx.update_finance_document_settled(&updated, updated.version - 1)
            .await?;
        documents.push(updated);
    }

    let now = OffsetDateTime::now_utc();
    let payment = FinancePayment {
        id: new_id(),
        tenant_id,
        organization_id,
        finance_document_id: (allocations.len() == 1).then(|| allocations[0].finance_document_id),
        direction: direction.expect("non-empty allocations"),
        partner_id,
        amount: total,
        method: method.trim().to_string(),
        note,
        paid_at: now,
        correlation_id: new_id(),
        status: FinancePaymentStatus::Posted,
        reversal_of_id: None,
        reversed_at: None,
    };
    let payment_allocations = allocations
        .iter()
        .map(|line| {
            Ok::<_, AppError>(PaymentAllocation {
                id: new_id(),
                tenant_id,
                organization_id,
                payment_id: payment.id,
                finance_document_id: line.finance_document_id,
                amount: Money::new(line.amount, "allocation_amount")?,
                created_at: now,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    tx.insert_payment(&payment, &payment_allocations).await?;
    let detail = serde_json::json!({
        "payment_id": payment.id,
        "amount": payment.amount.to_string(),
        "method": payment.method,
        "allocations": payment_allocations.iter().map(|line| serde_json::json!({
            "finance_document_id": line.finance_document_id,
            "amount": line.amount.to_string()
        })).collect::<Vec<_>>()
    });
    let action = match payment.direction {
        FinanceDirection::Receivable => "finance.received",
        FinanceDirection::Payable => "finance.paid",
    };
    append_payment_audit_and_outbox(tx, &payment, action, detail, actor_user_id, now).await?;
    Ok(FinancePaymentResult {
        payment,
        allocations: payment_allocations,
        documents,
    })
}

fn validate_document_for_allocation(document: &FinanceDocument) -> Result<(), AppError> {
    if document.status == FinanceStatus::Void {
        return Err(AppError::Validation(format!(
            "单据 {} 已作废，不能收付",
            document.document_no
        )));
    }
    if document.amount.value() <= Decimal::ZERO {
        return Err(AppError::Validation(format!(
            "单据 {} 是退货贷项，不能直接作为收付款分配对象",
            document.document_no
        )));
    }
    Ok(())
}

fn status_for_settled(document: &FinanceDocument) -> FinanceStatus {
    if document.settled_amount.value() == document.amount.value() {
        FinanceStatus::Settled
    } else if document.settled_amount.value() == Decimal::ZERO {
        FinanceStatus::Open
    } else {
        FinanceStatus::PartiallySettled
    }
}

#[allow(clippy::too_many_arguments)]
async fn append_payment_audit_and_outbox(
    tx: &mut Box<dyn Transaction>,
    payment: &FinancePayment,
    action: &str,
    detail: serde_json::Value,
    actor_user_id: Option<UserId>,
    now: OffsetDateTime,
) -> Result<(), AppError> {
    tx.append_audit(&AuditEvent {
        id: new_id(),
        tenant_id: payment.tenant_id,
        actor_user_id,
        action: action.into(),
        target_type: "finance_payment".into(),
        target_id: payment.id,
        detail: detail.clone(),
        occurred_at: now,
    })
    .await?;
    tx.append_outbox(&OutboxEvent {
        id: new_id(),
        tenant_id: payment.tenant_id,
        event_type: if payment.reversal_of_id.is_some() {
            "finance.payment_reversed"
        } else {
            "finance.payment_posted"
        }
        .into(),
        payload: detail,
        created_at: now,
    })
    .await
}

async fn save_and_commit(
    mut tx: Box<dyn Transaction>,
    tenant_id: TenantId,
    idempotency_key: &str,
    result: &FinancePaymentResult,
) -> Result<(), AppError> {
    let response = serde_json::to_string(result)
        .map_err(|e| AppError::Storage(format!("财务结果无法序列化：{e}")))?;
    tx.save_idempotency_response(tenant_id, idempotency_key, &response)
        .await?;
    tx.commit().await
}

fn hash_request(request: &impl Serialize) -> Result<String, AppError> {
    let bytes = serde_json::to_vec(request)
        .map_err(|e| AppError::Validation(format!("财务请求无法序列化：{e}")))?;
    Ok(hex::encode(Sha256::digest(bytes)))
}
