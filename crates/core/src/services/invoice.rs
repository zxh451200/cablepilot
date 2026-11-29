//! 开票申请、供应商交接与外部票事件。所有写操作原子提交审计、Outbox 和幂等响应。

use crate::domain::ids::{new_id, DocumentId, OrganizationId, TenantId, UserId};
use crate::domain::invoice::{
    apply_external_invoice_event, ExternalInvoice, ExternalInvoiceEvent,
    ExternalInvoiceEventDisposition, ExternalInvoiceEventKind, ExternalInvoiceEventRegistry,
    InvoiceError, InvoiceHandoff, InvoiceHandoffOutcome, InvoiceHandoffStatus, InvoiceRequest,
    InvoiceRequestKind, InvoiceRequestSource, InvoiceRequestSourceType, InvoiceRequestStatus,
};
use crate::domain::quantity::Money;
use crate::repository::{
    AuditEvent, Database, IdempotencyClaim, InvoiceEventResult, InvoiceHandoffState,
    InvoiceRequestState, OutboxEvent, Transaction,
};
use crate::AppError;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::sync::Arc;
use time::OffsetDateTime;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewInvoiceRequestSource {
    pub source_type: InvoiceRequestSourceType,
    pub source_document_id: DocumentId,
    pub amount: Money,
    pub currency: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateInvoiceRequestCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub document_no: String,
    pub kind: InvoiceRequestKind,
    pub sources: Vec<NewInvoiceRequestSource>,
    pub amount: Money,
    pub currency: String,
    pub original_invoice_id: Option<DocumentId>,
    pub actor_user_id: UserId,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubmitInvoiceRequestCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub request_id: DocumentId,
    pub expected_version: i64,
    pub actor_user_id: UserId,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApproveInvoiceRequestCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub request_id: DocumentId,
    pub expected_version: i64,
    pub actor_user_id: UserId,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RejectInvoiceRequestCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub request_id: DocumentId,
    pub expected_version: i64,
    pub reason: String,
    pub actor_user_id: UserId,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CancelInvoiceRequestCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub request_id: DocumentId,
    pub expected_version: i64,
    pub reason: String,
    pub actor_user_id: UserId,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueInvoiceHandoffCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub request_id: DocumentId,
    pub expected_version: i64,
    pub provider: String,
    pub amount: Money,
    pub actor_user_id: UserId,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StartInvoiceHandoffCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub handoff_id: DocumentId,
    pub expected_version: i64,
    pub actor_user_id: UserId,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompleteInvoiceHandoffCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub handoff_id: DocumentId,
    pub expected_version: i64,
    pub attempt_id: DocumentId,
    pub outcome: InvoiceHandoffOutcome,
    pub provider_reference: Option<String>,
    pub external_invoice_id: Option<DocumentId>,
    pub failure_code: Option<String>,
    pub actor_user_id: UserId,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum InvoiceHandoffReconciliationOutcome {
    NotCreated,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReconcileInvoiceHandoffCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub handoff_id: DocumentId,
    pub expected_version: i64,
    pub outcome: InvoiceHandoffReconciliationOutcome,
    pub evidence: String,
    pub actor_user_id: UserId,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InvoiceHandoffReconciliation {
    pub handoff: InvoiceHandoffState,
    pub outcome: InvoiceHandoffReconciliationOutcome,
    pub evidence: String,
    pub reconciled_by: UserId,
    pub reconciled_at: OffsetDateTime,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateExternalInvoiceCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub handoff_id: DocumentId,
    pub expected_version: i64,
    pub external_invoice_id: DocumentId,
    pub invoice_no: String,
    pub actor_user_id: UserId,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordExternalInvoiceEventCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub external_invoice_id: DocumentId,
    pub event_id: String,
    pub sequence: u64,
    pub kind: ExternalInvoiceEventKind,
    pub amount: Money,
    pub currency: String,
    pub occurred_at: String,
    pub actor_user_id: UserId,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InvoiceRequestDetail {
    pub request: InvoiceRequestState,
    pub handoffs: Vec<InvoiceHandoffState>,
    pub external_invoices: Vec<ExternalInvoice>,
}

struct ExternalInvoiceChain {
    request: InvoiceRequestState,
    invoice: ExternalInvoice,
}

#[derive(Clone)]
struct ReconciliationMarker {
    evidence: String,
    actor: UserId,
    at: OffsetDateTime,
}

#[derive(Clone)]
pub struct InvoiceService {
    db: Arc<dyn Database>,
}

impl InvoiceService {
    pub fn new(db: Arc<dyn Database>) -> Self {
        Self { db }
    }

    pub async fn get_request(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        request_id: DocumentId,
    ) -> Result<InvoiceRequestState, AppError> {
        self.db
            .get_invoice_request(tenant_id, organization_id, request_id)
            .await?
            .map(normalize_request_state)
            .ok_or_else(|| AppError::NotFound(format!("开票申请 {request_id}")))
    }

    pub async fn list_requests(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
    ) -> Result<Vec<InvoiceRequestState>, AppError> {
        Ok(self
            .db
            .list_invoice_requests(tenant_id, organization_id)
            .await?
            .into_iter()
            .map(normalize_request_state)
            .collect())
    }

    pub async fn get_request_detail(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        request_id: DocumentId,
    ) -> Result<InvoiceRequestDetail, AppError> {
        let request = self
            .get_request(tenant_id, organization_id, request_id)
            .await?;
        let handoffs = self
            .list_handoffs(tenant_id, organization_id, request_id)
            .await?;
        let external_invoices = self
            .db
            .list_external_invoices(tenant_id, organization_id, Some(request_id))
            .await?;
        Ok(InvoiceRequestDetail {
            request,
            handoffs,
            external_invoices,
        })
    }

    pub async fn create_request(
        &self,
        cmd: CreateInvoiceRequestCommand,
    ) -> Result<InvoiceRequestState, AppError> {
        let request_hash = hash_request(&cmd)?;
        let key = storage_key("request-create", &cmd.idempotency_key)?;
        let mut tx = self.db.begin().await?;
        if let Some(result) = claim(&mut tx, cmd.tenant_id, &key, &request_hash).await? {
            return Ok(result);
        }
        let sources = cmd
            .sources
            .into_iter()
            .map(|source| InvoiceRequestSource {
                id: new_id(),
                source_type: source.source_type,
                source_document_id: source.source_document_id,
                amount: source.amount,
                currency: source.currency,
            })
            .collect();
        let request = InvoiceRequest::new(
            cmd.tenant_id,
            cmd.organization_id,
            cmd.document_no,
            cmd.kind,
            sources,
            cmd.amount,
            cmd.currency,
            cmd.original_invoice_id,
            cmd.actor_user_id,
            now(),
        )?;
        validate_request_commitment(&mut tx, &request).await?;
        tx.insert_invoice_request(&request, &request.sources)
            .await?;
        let result = normalize_request_state(InvoiceRequestState {
            request,
            sources: Vec::new(),
        });
        finish(
            &mut tx,
            cmd.tenant_id,
            &key,
            cmd.actor_user_id,
            "invoice.request_created",
            "invoice_request",
            result.request.id,
            &result,
            serde_json::json!({
                "organization_id": cmd.organization_id,
                "request_id": result.request.id,
                "kind": result.request.kind.as_code(),
                "amount": result.request.amount,
                "source_count": result.request.sources.len(),
            }),
        )
        .await?;
        tx.commit().await?;
        Ok(result)
    }

    pub async fn submit_request(
        &self,
        cmd: SubmitInvoiceRequestCommand,
    ) -> Result<InvoiceRequestState, AppError> {
        let request_hash = hash_request(&cmd)?;
        let key = storage_key("request-submit", &cmd.idempotency_key)?;
        let mut tx = self.db.begin().await?;
        if let Some(result) = claim(&mut tx, cmd.tenant_id, &key, &request_hash).await? {
            return Ok(result);
        }
        let mut state =
            lock_request(&mut tx, cmd.tenant_id, cmd.organization_id, cmd.request_id).await?;
        ensure_version(&state.request, cmd.expected_version)?;
        validate_request_commitment(&mut tx, &state.request).await?;
        state.request.submit(cmd.actor_user_id, now())?;
        tx.update_invoice_request(&state.request, cmd.expected_version)
            .await?;
        let result = normalize_request_state(state);
        finish(
            &mut tx,
            cmd.tenant_id,
            &key,
            cmd.actor_user_id,
            "invoice.request_submitted",
            "invoice_request",
            result.request.id,
            &result,
            serde_json::json!({
                "organization_id": cmd.organization_id,
                "request_id": result.request.id,
                "status": result.request.status.as_code(),
                "version": result.request.version,
            }),
        )
        .await?;
        tx.commit().await?;
        Ok(result)
    }

    pub async fn approve_request(
        &self,
        cmd: ApproveInvoiceRequestCommand,
    ) -> Result<InvoiceRequestState, AppError> {
        let request_hash = hash_request(&cmd)?;
        let key = storage_key("request-approve", &cmd.idempotency_key)?;
        let mut tx = self.db.begin().await?;
        if let Some(result) = claim(&mut tx, cmd.tenant_id, &key, &request_hash).await? {
            return Ok(result);
        }
        let mut state =
            lock_request(&mut tx, cmd.tenant_id, cmd.organization_id, cmd.request_id).await?;
        ensure_version(&state.request, cmd.expected_version)?;
        validate_request_commitment(&mut tx, &state.request).await?;
        state.request.approve(cmd.actor_user_id, now())?;
        tx.update_invoice_request(&state.request, cmd.expected_version)
            .await?;
        let result = normalize_request_state(state);
        finish(
            &mut tx,
            cmd.tenant_id,
            &key,
            cmd.actor_user_id,
            "invoice.request_approved",
            "invoice_request",
            result.request.id,
            &result,
            serde_json::json!({
                "organization_id": cmd.organization_id,
                "request_id": result.request.id,
                "status": result.request.status.as_code(),
                "version": result.request.version,
            }),
        )
        .await?;
        tx.commit().await?;
        Ok(result)
    }

    pub async fn reject_request(
        &self,
        cmd: RejectInvoiceRequestCommand,
    ) -> Result<InvoiceRequestState, AppError> {
        let request_hash = hash_request(&cmd)?;
        let key = storage_key("request-reject", &cmd.idempotency_key)?;
        let mut tx = self.db.begin().await?;
        if let Some(result) = claim(&mut tx, cmd.tenant_id, &key, &request_hash).await? {
            return Ok(result);
        }
        let mut state =
            lock_request(&mut tx, cmd.tenant_id, cmd.organization_id, cmd.request_id).await?;
        ensure_version(&state.request, cmd.expected_version)?;
        state.request.reject(cmd.actor_user_id, cmd.reason, now())?;
        tx.update_invoice_request(&state.request, cmd.expected_version)
            .await?;
        let result = normalize_request_state(state);
        finish(
            &mut tx,
            cmd.tenant_id,
            &key,
            cmd.actor_user_id,
            "invoice.request_rejected",
            "invoice_request",
            result.request.id,
            &result,
            serde_json::json!({
                "organization_id": cmd.organization_id,
                "request_id": result.request.id,
                "status": result.request.status.as_code(),
                "released_amount": result.request.released_amount,
                "version": result.request.version,
            }),
        )
        .await?;
        tx.commit().await?;
        Ok(result)
    }

    pub async fn cancel_request(
        &self,
        cmd: CancelInvoiceRequestCommand,
    ) -> Result<InvoiceRequestState, AppError> {
        let request_hash = hash_request(&cmd)?;
        let key = storage_key("request-cancel", &cmd.idempotency_key)?;
        let reconciled = self
            .reconciled_handoff_ids_for_request(cmd.tenant_id, cmd.organization_id, cmd.request_id)
            .await?;
        let mut tx = self.db.begin().await?;
        if let Some(result) = claim(&mut tx, cmd.tenant_id, &key, &request_hash).await? {
            return Ok(result);
        }
        let mut state =
            lock_request(&mut tx, cmd.tenant_id, cmd.organization_id, cmd.request_id).await?;
        ensure_version(&state.request, cmd.expected_version)?;
        let handoffs =
            lock_request_handoffs(&mut tx, cmd.tenant_id, cmd.organization_id, cmd.request_id)
                .await?;
        state.request.cancel_after_reconciliation(
            cmd.actor_user_id,
            cmd.reason,
            now(),
            &handoffs,
            &reconciled,
        )?;
        tx.update_invoice_request(&state.request, cmd.expected_version)
            .await?;
        let result = normalize_request_state(state);
        finish(
            &mut tx,
            cmd.tenant_id,
            &key,
            cmd.actor_user_id,
            "invoice.request_cancelled",
            "invoice_request",
            result.request.id,
            &result,
            serde_json::json!({
                "organization_id": cmd.organization_id,
                "request_id": result.request.id,
                "status": result.request.status.as_code(),
                "released_amount": result.request.released_amount,
                "version": result.request.version,
            }),
        )
        .await?;
        tx.commit().await?;
        Ok(result)
    }

    pub async fn queue_handoff(
        &self,
        cmd: QueueInvoiceHandoffCommand,
    ) -> Result<InvoiceHandoffState, AppError> {
        let request_hash = hash_request(&cmd)?;
        let key = storage_key("handoff-queue", &cmd.idempotency_key)?;
        let reconciled = self
            .reconciled_handoff_ids_for_request(cmd.tenant_id, cmd.organization_id, cmd.request_id)
            .await?;
        let mut tx = self.db.begin().await?;
        if let Some(result) = claim(&mut tx, cmd.tenant_id, &key, &request_hash).await? {
            return Ok(result);
        }
        let mut request = lock_request(&mut tx, cmd.tenant_id, cmd.organization_id, cmd.request_id)
            .await?
            .request;
        ensure_version(&request, cmd.expected_version)?;
        let handoffs =
            lock_request_handoffs(&mut tx, cmd.tenant_id, cmd.organization_id, cmd.request_id)
                .await?;
        for handoff in &handoffs {
            match handoff.status {
                InvoiceHandoffStatus::Queued | InvoiceHandoffStatus::Sending => {
                    return Err(AppError::Validation("存在未结束的开票交接".into()));
                }
                InvoiceHandoffStatus::Unknown if !reconciled.contains(&handoff.id) => {
                    return Err(InvoiceError::FrozenHandoff(handoff.id.to_string()).into());
                }
                InvoiceHandoffStatus::Accepted => {
                    let external_id = handoff
                        .attempts
                        .last()
                        .and_then(|attempt| attempt.external_invoice_id)
                        .ok_or_else(|| AppError::Validation("已受理交接缺少外部票 ID".into()))?;
                    let external = tx
                        .find_external_invoice_for_update(
                            cmd.tenant_id,
                            cmd.organization_id,
                            external_id,
                        )
                        .await?;
                    if external.is_none()
                        || external.as_ref().is_some_and(|invoice| {
                            invoice.status == crate::domain::invoice::ExternalInvoiceStatus::Pending
                        })
                        || !request.issued_invoice_ids.contains(&external_id)
                    {
                        return Err(AppError::Validation(
                            "已受理交接必须先建立并开具外部票".into(),
                        ));
                    }
                }
                InvoiceHandoffStatus::Unknown | InvoiceHandoffStatus::Rejected => {}
            }
        }
        validate_request_commitment(&mut tx, &request).await?;
        let handoff = request.queue_handoff(cmd.provider, cmd.amount, cmd.actor_user_id, now())?;
        tx.insert_invoice_handoff(&handoff).await?;
        if request.version != cmd.expected_version {
            tx.update_invoice_request(&request, cmd.expected_version)
                .await?;
        }
        let result = normalize_handoff_state(InvoiceHandoffState {
            handoff,
            attempts: Vec::new(),
            reconciled: false,
        });
        finish(
            &mut tx,
            cmd.tenant_id,
            &key,
            cmd.actor_user_id,
            "invoice.handoff_queued",
            "invoice_handoff",
            result.handoff.id,
            &result,
            serde_json::json!({
                "organization_id": cmd.organization_id,
                "request_id": cmd.request_id,
                "handoff_id": result.handoff.id,
                "provider": result.handoff.provider,
                "amount": result.handoff.amount,
                "status": result.handoff.status.as_code(),
            }),
        )
        .await?;
        tx.commit().await?;
        Ok(result)
    }

    pub async fn start_handoff(
        &self,
        cmd: StartInvoiceHandoffCommand,
    ) -> Result<InvoiceHandoffState, AppError> {
        let request_hash = hash_request(&cmd)?;
        let key = storage_key("handoff-start", &cmd.idempotency_key)?;
        let parent = self
            .get_handoff(cmd.tenant_id, cmd.organization_id, cmd.handoff_id)
            .await?
            .handoff
            .request_id;
        let mut tx = self.db.begin().await?;
        if let Some(result) = claim(&mut tx, cmd.tenant_id, &key, &request_hash).await? {
            return Ok(result);
        }
        lock_request(&mut tx, cmd.tenant_id, cmd.organization_id, parent).await?;
        let mut state =
            lock_handoff(&mut tx, cmd.tenant_id, cmd.organization_id, cmd.handoff_id).await?;
        ensure_version(&state.handoff, cmd.expected_version)?;
        let attempt_id = state.handoff.start_sending(cmd.actor_user_id, now())?;
        let attempt = state
            .handoff
            .attempts
            .last()
            .cloned()
            .ok_or_else(|| AppError::Storage("发送尝试未写入聚合".into()))?;
        tx.update_invoice_handoff(&state.handoff, cmd.expected_version)
            .await?;
        tx.insert_invoice_handoff_attempt(&attempt).await?;
        let result = normalize_handoff_state(state);
        finish(
            &mut tx,
            cmd.tenant_id,
            &key,
            cmd.actor_user_id,
            "invoice.handoff_sending",
            "invoice_handoff",
            result.handoff.id,
            &result,
            serde_json::json!({
                "organization_id": cmd.organization_id,
                "request_id": result.handoff.request_id,
                "handoff_id": result.handoff.id,
                "attempt_id": attempt_id,
                "status": result.handoff.status.as_code(),
            }),
        )
        .await?;
        tx.commit().await?;
        Ok(result)
    }

    pub async fn complete_handoff(
        &self,
        cmd: CompleteInvoiceHandoffCommand,
    ) -> Result<InvoiceHandoffState, AppError> {
        let request_hash = hash_request(&cmd)?;
        let key = storage_key("handoff-complete", &cmd.idempotency_key)?;
        let parent = self
            .get_handoff(cmd.tenant_id, cmd.organization_id, cmd.handoff_id)
            .await?
            .handoff
            .request_id;
        let mut tx = self.db.begin().await?;
        if let Some(result) = claim(&mut tx, cmd.tenant_id, &key, &request_hash).await? {
            return Ok(result);
        }
        lock_request(&mut tx, cmd.tenant_id, cmd.organization_id, parent).await?;
        let mut state =
            lock_handoff(&mut tx, cmd.tenant_id, cmd.organization_id, cmd.handoff_id).await?;
        ensure_version(&state.handoff, cmd.expected_version)?;
        state.handoff.complete_attempt(
            cmd.attempt_id,
            cmd.outcome,
            cmd.provider_reference,
            cmd.external_invoice_id,
            cmd.failure_code.clone(),
            now(),
        )?;
        let attempt = state
            .handoff
            .attempts
            .last()
            .cloned()
            .ok_or_else(|| AppError::Storage("完成尝试未写入聚合".into()))?;
        tx.complete_invoice_handoff_attempt(&attempt).await?;
        tx.update_invoice_handoff(&state.handoff, cmd.expected_version)
            .await?;
        let result = normalize_handoff_state(state);
        finish(
            &mut tx,
            cmd.tenant_id,
            &key,
            cmd.actor_user_id,
            "invoice.handoff_completed",
            "invoice_handoff",
            result.handoff.id,
            &result,
            serde_json::json!({
                "organization_id": cmd.organization_id,
                "request_id": result.handoff.request_id,
                "handoff_id": result.handoff.id,
                "attempt_id": cmd.attempt_id,
                "outcome": result.handoff.status.as_code(),
                "external_invoice_id": cmd.external_invoice_id,
                "failure_code": cmd.failure_code.clone(),
                "status": result.handoff.status.as_code(),
            }),
        )
        .await?;
        tx.commit().await?;
        Ok(result)
    }

    pub async fn reconcile_handoff(
        &self,
        cmd: ReconcileInvoiceHandoffCommand,
    ) -> Result<InvoiceHandoffReconciliation, AppError> {
        let parent = self
            .get_handoff(cmd.tenant_id, cmd.organization_id, cmd.handoff_id)
            .await?;
        let existing_marker = self
            .find_reconciliation_marker(cmd.tenant_id, &parent.handoff)
            .await?;
        let request_hash = hash_request(&cmd)?;
        let key = storage_key("handoff-reconcile", &cmd.idempotency_key)?;
        let mut tx = self.db.begin().await?;
        if let Some(result) = claim(&mut tx, cmd.tenant_id, &key, &request_hash).await? {
            return Ok(result);
        }
        lock_request(
            &mut tx,
            cmd.tenant_id,
            cmd.organization_id,
            parent.handoff.request_id,
        )
        .await?;
        let state =
            lock_handoff(&mut tx, cmd.tenant_id, cmd.organization_id, cmd.handoff_id).await?;
        ensure_version(&state.handoff, cmd.expected_version)?;
        if state.handoff.status != InvoiceHandoffStatus::Unknown {
            return Err(AppError::Validation("只有未知交接结果需要对账".into()));
        }
        if let Some(marker) = existing_marker {
            let result = InvoiceHandoffReconciliation {
                handoff: normalize_handoff_state(state),
                outcome: cmd.outcome,
                evidence: marker.evidence,
                reconciled_by: marker.actor,
                reconciled_at: marker.at,
            };
            let response = serde_json::to_string(&result)
                .map_err(|error| AppError::Storage(error.to_string()))?;
            tx.save_idempotency_response(cmd.tenant_id, &key, &response)
                .await?;
            tx.commit().await?;
            return Ok(result);
        }
        let evidence = require_text(cmd.evidence, "evidence", 1000)?;
        let reconciled_at = now();
        let result = InvoiceHandoffReconciliation {
            handoff: normalize_handoff_state(state),
            outcome: cmd.outcome,
            evidence: evidence.clone(),
            reconciled_by: cmd.actor_user_id,
            reconciled_at,
        };
        finish(
            &mut tx,
            cmd.tenant_id,
            &key,
            cmd.actor_user_id,
            "invoice.handoff_reconciled",
            "invoice_handoff",
            cmd.handoff_id,
            &result,
            serde_json::json!({
                "organization_id": cmd.organization_id,
                "request_id": result.handoff.handoff.request_id,
                "handoff_id": cmd.handoff_id,
                "outcome": "not_created",
                "evidence": evidence,
            }),
        )
        .await?;
        tx.commit().await?;
        Ok(result)
    }

    pub async fn create_external_invoice(
        &self,
        cmd: CreateExternalInvoiceCommand,
    ) -> Result<ExternalInvoice, AppError> {
        let parent = self
            .get_handoff(cmd.tenant_id, cmd.organization_id, cmd.handoff_id)
            .await?
            .handoff
            .request_id;
        let request_hash = hash_request(&cmd)?;
        let key = storage_key("external-create", &cmd.idempotency_key)?;
        let mut tx = self.db.begin().await?;
        if let Some(result) = claim(&mut tx, cmd.tenant_id, &key, &request_hash).await? {
            return Ok(result);
        }
        let request = lock_request(&mut tx, cmd.tenant_id, cmd.organization_id, parent).await?;
        if matches!(
            request.request.status,
            InvoiceRequestStatus::Cancelled
                | InvoiceRequestStatus::Rejected
                | InvoiceRequestStatus::Issued
        ) {
            return Err(AppError::Validation("开票申请终态不可建立外部票".into()));
        }
        let handoff =
            lock_handoff(&mut tx, cmd.tenant_id, cmd.organization_id, cmd.handoff_id).await?;
        ensure_version(&handoff.handoff, cmd.expected_version)?;
        if tx
            .find_external_invoice_for_update(
                cmd.tenant_id,
                cmd.organization_id,
                cmd.external_invoice_id,
            )
            .await?
            .is_some()
        {
            return Err(AppError::Conflict("外部发票 ID 已登记".into()));
        }
        let invoice = ExternalInvoice::pending_from_handoff(
            &handoff.handoff,
            cmd.external_invoice_id,
            cmd.invoice_no,
        )?;
        tx.insert_external_invoice(&invoice).await?;
        finish(
            &mut tx,
            cmd.tenant_id,
            &key,
            cmd.actor_user_id,
            "invoice.external_pending",
            "external_invoice",
            invoice.id,
            &invoice,
            serde_json::json!({
                "organization_id": cmd.organization_id,
                "request_id": invoice.request_id,
                "handoff_id": invoice.handoff_id,
                "external_invoice_id": invoice.id,
                "invoice_no": invoice.invoice_no,
                "status": invoice.status.as_code(),
            }),
        )
        .await?;
        tx.commit().await?;
        Ok(invoice)
    }

    pub async fn record_external_invoice_event(
        &self,
        cmd: RecordExternalInvoiceEventCommand,
    ) -> Result<InvoiceEventResult, AppError> {
        let request_hash = hash_request(&cmd)?;
        let key = storage_key("external-event", &cmd.idempotency_key)?;
        let mut tx = self.db.begin().await?;
        let mut chain = lock_external_invoice_chain(
            &mut tx,
            cmd.tenant_id,
            cmd.organization_id,
            cmd.external_invoice_id,
        )
        .await?;
        if let Some(existing) = tx
            .find_external_invoice_event_by_key(
                cmd.tenant_id,
                &chain.invoice.provider,
                &cmd.event_id,
            )
            .await?
        {
            if same_event_content(&existing, &cmd) {
                tx.commit().await?;
                return Ok(InvoiceEventResult {
                    disposition: ExternalInvoiceEventDisposition::Duplicate,
                    event: existing,
                    invoice: chain.invoice,
                    request: chain.request,
                });
            }
            return Err(InvoiceError::ConflictingDuplicateEvent.into());
        }
        if let Some(result) = claim(&mut tx, cmd.tenant_id, &key, &request_hash).await? {
            return Ok(result);
        }
        let events = tx
            .list_external_invoice_events_in_transaction(
                cmd.tenant_id,
                cmd.organization_id,
                cmd.external_invoice_id,
            )
            .await?;
        let mut registry = ExternalInvoiceEventRegistry::from_events(events)?;
        let event = ExternalInvoiceEvent {
            id: new_id(),
            tenant_id: cmd.tenant_id,
            organization_id: cmd.organization_id,
            provider: chain.invoice.provider.clone(),
            event_id: cmd.event_id,
            sequence: cmd.sequence,
            external_invoice_id: cmd.external_invoice_id,
            kind: cmd.kind,
            amount: cmd.amount,
            currency: cmd.currency,
            occurred_at: parse_timestamp(&cmd.occurred_at)?,
            recorded_at: now(),
        };
        let disposition = apply_external_invoice_event(&mut chain.invoice, &event, &mut registry)?;
        if disposition != ExternalInvoiceEventDisposition::Applied {
            return Err(AppError::Conflict("外部事件去重结果不一致".into()));
        }
        let invoice_version = chain.invoice.version - 1;
        tx.insert_external_invoice_event(&event).await?;
        tx.update_external_invoice(&chain.invoice, invoice_version)
            .await?;
        if event.kind == ExternalInvoiceEventKind::Issued {
            let request_version = chain.request.request.version;
            chain
                .request
                .request
                .record_external_invoice_issued(&chain.invoice, event.occurred_at)?;
            tx.update_invoice_request(&chain.request.request, request_version)
                .await?;
        }
        let result = InvoiceEventResult {
            disposition,
            event,
            invoice: chain.invoice,
            request: normalize_request_state(chain.request),
        };
        finish(
            &mut tx,
            cmd.tenant_id,
            &key,
            cmd.actor_user_id,
            "invoice.external_event_applied",
            "external_invoice",
            cmd.external_invoice_id,
            &result,
            serde_json::json!({
                "organization_id": cmd.organization_id,
                "request_id": result.request.request.id,
                "external_invoice_id": cmd.external_invoice_id,
                "event_id": result.event.event_id,
                "sequence": result.event.sequence,
                "kind": result.event.kind.as_code(),
                "disposition": "applied",
                "invoice_status": result.invoice.status.as_code(),
                "issued_amount": result.request.request.issued_amount,
            }),
        )
        .await?;
        tx.commit().await?;
        Ok(result)
    }

    pub async fn get_handoff(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        handoff_id: DocumentId,
    ) -> Result<InvoiceHandoffState, AppError> {
        let state = self
            .db
            .get_invoice_handoff(tenant_id, organization_id, handoff_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("开票交接 {handoff_id}")))?;
        self.restore_reconciliation_state(state).await
    }

    pub async fn list_handoffs(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        request_id: DocumentId,
    ) -> Result<Vec<InvoiceHandoffState>, AppError> {
        let states = self
            .db
            .list_invoice_handoffs(tenant_id, organization_id, request_id)
            .await?;
        let mut restored = Vec::with_capacity(states.len());
        for state in states {
            restored.push(self.restore_reconciliation_state(state).await?);
        }
        Ok(restored)
    }

    async fn restore_reconciliation_state(
        &self,
        mut state: InvoiceHandoffState,
    ) -> Result<InvoiceHandoffState, AppError> {
        if state.handoff.status == InvoiceHandoffStatus::Unknown {
            state.reconciled = self
                .find_reconciliation_marker(state.handoff.tenant_id, &state.handoff)
                .await?
                .is_some();
        }
        Ok(normalize_handoff_state(state))
    }

    pub async fn list_external_invoices(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        request_id: Option<DocumentId>,
    ) -> Result<Vec<ExternalInvoice>, AppError> {
        self.db
            .list_external_invoices(tenant_id, organization_id, request_id)
            .await
    }

    pub async fn get_external_invoice(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        external_invoice_id: DocumentId,
    ) -> Result<ExternalInvoice, AppError> {
        self.db
            .get_external_invoice(tenant_id, organization_id, external_invoice_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("外部发票 {external_invoice_id}")))
    }

    pub async fn list_external_invoice_events(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        external_invoice_id: DocumentId,
    ) -> Result<Vec<ExternalInvoiceEvent>, AppError> {
        self.db
            .list_external_invoice_events(tenant_id, organization_id, external_invoice_id)
            .await
    }

    async fn reconciled_handoff_ids_for_request(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        request_id: DocumentId,
    ) -> Result<BTreeSet<DocumentId>, AppError> {
        let handoffs = self
            .db
            .list_invoice_handoffs(tenant_id, organization_id, request_id)
            .await?;
        let mut ids = BTreeSet::new();
        for state in handoffs {
            if state.reconciled
                || (state.handoff.status == InvoiceHandoffStatus::Unknown
                    && self
                        .find_reconciliation_marker(tenant_id, &state.handoff)
                        .await?
                        .is_some())
            {
                ids.insert(state.handoff.id);
            }
        }
        Ok(ids)
    }

    async fn find_reconciliation_marker(
        &self,
        tenant_id: TenantId,
        handoff: &InvoiceHandoff,
    ) -> Result<Option<ReconciliationMarker>, AppError> {
        let events = self
            .db
            .list_audit_events(tenant_id, "invoice_handoff", handoff.id)
            .await?;
        for event in events {
            if event.action != "invoice.handoff_reconciled"
                || event
                    .detail
                    .get("outcome")
                    .and_then(serde_json::Value::as_str)
                    != Some("not_created")
                || event
                    .detail
                    .get("handoff_id")
                    .and_then(serde_json::Value::as_str)
                    != Some(handoff.id.to_string().as_str())
                || event
                    .detail
                    .get("request_id")
                    .and_then(serde_json::Value::as_str)
                    != Some(handoff.request_id.to_string().as_str())
            {
                continue;
            }
            let evidence = event
                .detail
                .get("evidence")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            if evidence.trim().is_empty() {
                continue;
            }
            return Ok(Some(ReconciliationMarker {
                evidence: evidence.to_string(),
                actor: event
                    .actor_user_id
                    .ok_or_else(|| AppError::Storage("开票对账缺少操作人".into()))?,
                at: event.occurred_at,
            }));
        }
        Ok(None)
    }
}

async fn lock_request(
    tx: &mut Box<dyn Transaction>,
    tenant_id: TenantId,
    organization_id: OrganizationId,
    request_id: DocumentId,
) -> Result<InvoiceRequestState, AppError> {
    tx.find_invoice_request_for_update(tenant_id, organization_id, request_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("开票申请 {request_id}")))
}

async fn lock_handoff(
    tx: &mut Box<dyn Transaction>,
    tenant_id: TenantId,
    organization_id: OrganizationId,
    handoff_id: DocumentId,
) -> Result<InvoiceHandoffState, AppError> {
    let state = tx
        .find_invoice_handoff_for_update(tenant_id, organization_id, handoff_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("开票交接 {handoff_id}")))?;
    Ok(state)
}

async fn lock_request_handoffs(
    tx: &mut Box<dyn Transaction>,
    tenant_id: TenantId,
    organization_id: OrganizationId,
    request_id: DocumentId,
) -> Result<Vec<InvoiceHandoff>, AppError> {
    let handoffs = tx
        .list_invoice_handoffs_in_transaction(tenant_id, organization_id, request_id)
        .await?;
    let mut locked = Vec::with_capacity(handoffs.len());
    for handoff in handoffs {
        let state = lock_handoff(tx, tenant_id, organization_id, handoff.id).await?;
        if state.handoff.request_id != request_id {
            return Err(AppError::Validation("交接不属于当前开票申请".into()));
        }
        locked.push(state.handoff);
    }
    locked.sort_by_key(|handoff| (handoff.created_at, handoff.id));
    Ok(locked)
}

async fn lock_external_invoice_chain(
    tx: &mut Box<dyn Transaction>,
    tenant_id: TenantId,
    organization_id: OrganizationId,
    external_invoice_id: DocumentId,
) -> Result<ExternalInvoiceChain, AppError> {
    let (request_id, handoff_id) = tx
        .find_external_invoice_location(tenant_id, organization_id, external_invoice_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("外部发票 {external_invoice_id}")))?;
    let request = lock_request(tx, tenant_id, organization_id, request_id).await?;
    let handoff = lock_handoff(tx, tenant_id, organization_id, handoff_id).await?;
    let invoice = tx
        .find_external_invoice_for_update(tenant_id, organization_id, external_invoice_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("外部发票 {external_invoice_id}")))?;
    if handoff.handoff.request_id != request_id
        || invoice.request_id != request_id
        || invoice.handoff_id != handoff_id
    {
        return Err(AppError::Storage("外部发票聚合归属不一致".into()));
    }
    Ok(ExternalInvoiceChain { request, invoice })
}

async fn validate_request_commitment(
    tx: &mut Box<dyn Transaction>,
    request: &InvoiceRequest,
) -> Result<(), AppError> {
    let original = if request.kind == InvoiceRequestKind::Credit {
        let original_id = request
            .original_invoice_id
            .ok_or_else(|| AppError::Validation("credit 必须引用原票".into()))?;
        Some(
            lock_external_invoice_chain(
                tx,
                request.tenant_id,
                request.organization_id,
                original_id,
            )
            .await?
            .invoice,
        )
    } else {
        None
    };
    for source in &request.sources {
        let available = tx
            .invoice_source_available_amount(
                request.tenant_id,
                request.organization_id,
                source.source_type,
                source.source_document_id,
                Some(request.id),
            )
            .await?
            .ok_or_else(|| {
                AppError::Validation(format!(
                    "开票来源 {} 不存在或状态不可用",
                    source.source_document_id
                ))
            })?;
        if source.amount > available {
            return Err(AppError::Validation(format!(
                "开票来源 {} 申请金额 {} 超过可用额 {available}",
                source.source_document_id, source.amount
            )));
        }
    }
    if let Some(original) = original {
        let original_id = original.id;
        let committed = tx
            .committed_credit_amount(
                request.tenant_id,
                request.organization_id,
                original_id,
                Some(request.id),
            )
            .await?;
        request.validate_credit_limit(&original, committed)?;
    }
    Ok(())
}

fn same_event_content(
    existing: &ExternalInvoiceEvent,
    cmd: &RecordExternalInvoiceEventCommand,
) -> bool {
    existing.tenant_id == cmd.tenant_id
        && existing.organization_id == cmd.organization_id
        && existing.external_invoice_id == cmd.external_invoice_id
        && existing.event_id == cmd.event_id
        && existing.sequence == cmd.sequence
        && existing.kind == cmd.kind
        && existing.amount == cmd.amount
        && existing.currency == cmd.currency
        && parse_timestamp(&cmd.occurred_at)
            .is_ok_and(|occurred_at| existing.occurred_at == occurred_at)
}

fn normalize_request_state(mut state: InvoiceRequestState) -> InvoiceRequestState {
    state.sources = state.request.sources.clone();
    state
}

fn normalize_handoff_state(mut state: InvoiceHandoffState) -> InvoiceHandoffState {
    state.attempts = state.handoff.attempts.clone();
    state
}

fn ensure_version<T: Versioned>(entity: &T, expected_version: i64) -> Result<(), AppError> {
    if expected_version < 1 || entity.version() != expected_version {
        return Err(AppError::Conflict(format!(
            "当前版本 {}，请求版本 {expected_version} 已过期",
            entity.version()
        )));
    }
    Ok(())
}

trait Versioned {
    fn version(&self) -> i64;
}

impl Versioned for InvoiceRequest {
    fn version(&self) -> i64 {
        self.version
    }
}

impl Versioned for InvoiceHandoff {
    fn version(&self) -> i64 {
        self.version
    }
}

async fn claim<T: serde::de::DeserializeOwned>(
    tx: &mut Box<dyn Transaction>,
    tenant_id: TenantId,
    key: &str,
    request_hash: &str,
) -> Result<Option<T>, AppError> {
    match tx.claim_idempotency(tenant_id, key, request_hash).await? {
        IdempotencyClaim::New => Ok(None),
        IdempotencyClaim::Replay(json) => serde_json::from_str(&json)
            .map(Some)
            .map_err(|error| AppError::Storage(format!("开票幂等结果无法解析：{error}"))),
    }
}

#[allow(clippy::too_many_arguments)]
async fn finish<T: Serialize>(
    tx: &mut Box<dyn Transaction>,
    tenant_id: TenantId,
    key: &str,
    actor: UserId,
    action: &str,
    target_type: &str,
    target_id: DocumentId,
    result: &T,
    detail: serde_json::Value,
) -> Result<(), AppError> {
    let now = now();
    tx.append_audit(&AuditEvent {
        id: new_id(),
        tenant_id,
        actor_user_id: Some(actor),
        action: action.into(),
        target_type: target_type.into(),
        target_id,
        detail: detail.clone(),
        occurred_at: now,
    })
    .await?;
    tx.append_outbox(&OutboxEvent {
        id: new_id(),
        tenant_id,
        event_type: action.into(),
        payload: detail,
        created_at: now,
    })
    .await?;
    let response =
        serde_json::to_string(result).map_err(|error| AppError::Storage(error.to_string()))?;
    tx.save_idempotency_response(tenant_id, key, &response)
        .await
}

fn storage_key(action: &str, key: &str) -> Result<String, AppError> {
    let key = require_text(key.to_string(), "idempotency_key", 200)?;
    let digest = Sha256::digest(format!("invoice-{action}\0{key}").as_bytes());
    Ok(hex::encode(digest))
}

fn hash_request<T: Serialize>(command: &T) -> Result<String, AppError> {
    let bytes =
        serde_json::to_vec(command).map_err(|error| AppError::Validation(error.to_string()))?;
    Ok(hex::encode(Sha256::digest(bytes)))
}

fn now() -> OffsetDateTime {
    OffsetDateTime::now_utc()
}

fn parse_timestamp(value: &str) -> Result<OffsetDateTime, AppError> {
    OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339)
        .map_err(|error| AppError::Validation(format!("时间格式不合法：{error}")))
}

fn require_text(value: String, field: &str, max_len: usize) -> Result<String, AppError> {
    let value = value.trim().to_string();
    if value.is_empty() || value.len() > max_len || value.chars().any(char::is_control) {
        return Err(AppError::Validation(format!(
            "{field} 不能为空、过长或包含控制字符"
        )));
    }
    Ok(value)
}
