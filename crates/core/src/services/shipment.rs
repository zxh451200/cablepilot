//! 物流与签收服务。所有写操作均锁聚合并与审计、Outbox、幂等响应原子提交；
//! 签收只记录收货结果，不改变库存、财务或原销售交付明细。

use crate::domain::attachment::AttachmentSourceType;
use crate::domain::ids::{new_id, DocumentId, OrganizationId, TenantId, UserId};
use crate::domain::sales::{SalesDelivery, SalesOrderStatus};
use crate::domain::shipment::{
    validate_signoff_lines, DeliveryException, DeliveryExceptionStatus, DeliveryExceptionType,
    DeliverySignoff, EvidenceLink, Shipment, ShipmentStatus, SignoffLine, SignoffStatus,
    TrackingEvent,
};
use crate::repository::{
    AuditEvent, Database, IdempotencyClaim, OutboxEvent, ShipmentState, Transaction,
};
use crate::AppError;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use time::OffsetDateTime;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateShipmentCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub sales_delivery_id: DocumentId,
    pub document_no: String,
    pub carrier: Option<String>,
    pub tracking_no: Option<String>,
    pub actor_user_id: UserId,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordTrackingEventCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub shipment_id: DocumentId,
    pub expected_version: i64,
    pub event_type: String,
    pub description: Option<String>,
    pub location: Option<String>,
    pub occurred_at: String,
    pub new_status: Option<ShipmentStatus>,
    pub actor_user_id: UserId,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewSignoffLine {
    pub shipment_line_id: DocumentId,
    pub signed_qty: Decimal,
    pub refused_qty: Decimal,
    pub unresolved_qty: Decimal,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateSignoffCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub shipment_id: DocumentId,
    pub receiver_name: String,
    pub note: Option<String>,
    pub lines: Vec<NewSignoffLine>,
    pub actor_user_id: UserId,
    pub idempotency_key: String,
}

/// `expected_version` 是物流单版本；每份物流单只有一份签收，签收版本在锁内 CAS。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfirmSignoffCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub shipment_id: DocumentId,
    pub expected_version: i64,
    pub signed_at: String,
    pub actor_user_id: UserId,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenExceptionCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub shipment_id: DocumentId,
    pub signoff_line_id: Option<DocumentId>,
    pub exception_type: DeliveryExceptionType,
    pub description: String,
    pub actor_user_id: UserId,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolveExceptionCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub shipment_id: DocumentId,
    pub exception_id: DocumentId,
    pub expected_version: i64,
    pub resolution_note: String,
    pub actor_user_id: UserId,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LinkEvidenceCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub shipment_id: DocumentId,
    pub attachment_id: DocumentId,
    pub signoff_id: Option<DocumentId>,
    pub exception_id: Option<DocumentId>,
    pub actor_user_id: UserId,
    pub idempotency_key: String,
}

#[derive(Clone)]
pub struct ShipmentService {
    db: Arc<dyn Database>,
}

impl ShipmentService {
    pub fn new(db: Arc<dyn Database>) -> Self {
        Self { db }
    }

    pub async fn get(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        shipment_id: DocumentId,
    ) -> Result<ShipmentState, AppError> {
        self.db
            .get_shipment(tenant_id, organization_id, shipment_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("物流单 {shipment_id}")))
    }

    pub async fn list(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
    ) -> Result<Vec<ShipmentState>, AppError> {
        self.db.list_shipments(tenant_id, organization_id).await
    }

    /// 以真实已过账交付的全部明细建立物流单和冻结快照；一个交付最多一份物流单。
    pub async fn create_from_delivery(
        &self,
        cmd: CreateShipmentCommand,
    ) -> Result<ShipmentState, AppError> {
        let request_hash = hash_request(&cmd)?;
        let key = storage_key("create", &cmd.idempotency_key)?;
        // Repository 没有事务内交付列表接口。这里只预读不可变 ID 作为定位快照；
        // claim 之后重新锁头、订单和每一行，所有归属与过账校验均以事务内数据为准。
        let delivery_locator = self
            .db
            .list_sales_deliveries(cmd.tenant_id, None)
            .await?
            .into_iter()
            .find(|(delivery, _)| delivery.id == cmd.sales_delivery_id);
        let mut tx = self.db.begin().await?;
        if let Some(result) = claim(&mut tx, cmd.tenant_id, &key, &request_hash).await? {
            return Ok(result);
        }
        if tx
            .find_shipment_by_delivery_for_update(
                cmd.tenant_id,
                cmd.organization_id,
                cmd.sales_delivery_id,
            )
            .await?
            .is_some()
        {
            return Err(AppError::Conflict(format!(
                "销售交付 {} 已有物流单",
                cmd.sales_delivery_id
            )));
        }
        let (_locator, locator_lines) = delivery_locator
            .ok_or_else(|| AppError::NotFound(format!("销售交付 {}", cmd.sales_delivery_id)))?;
        let delivery = tx
            .find_sales_delivery_for_update(cmd.tenant_id, cmd.sales_delivery_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("销售交付 {}", cmd.sales_delivery_id)))?;
        validate_delivery_scope(&delivery, cmd.organization_id)?;
        if delivery.delivered_at.trim().is_empty() {
            return Err(AppError::Validation("销售交付缺少过账时间".into()));
        }
        if tx
            .get_warehouse(cmd.tenant_id, cmd.organization_id, delivery.warehouse_id)
            .await?
            .is_none()
        {
            return Err(AppError::Validation(
                "交付仓库不存在或不属于当前组织".into(),
            ));
        }
        let (order, order_lines) = tx
            .find_sales_order_for_update(cmd.tenant_id, delivery.sales_order_id)
            .await?
            .ok_or_else(|| AppError::NotFound("交付关联销售订单不存在".into()))?;
        if order.organization_id != cmd.organization_id
            || order.warehouse_id != delivery.warehouse_id
            || !matches!(
                order.status,
                SalesOrderStatus::PartiallyDelivered | SalesOrderStatus::Delivered
            )
        {
            return Err(AppError::Validation(
                "销售交付的组织、仓库或已过账状态不满足物流单创建条件".into(),
            ));
        }

        let mut delivery_lines = Vec::with_capacity(locator_lines.len());
        for locator_line in &locator_lines {
            let line = tx
                .lock_sales_delivery_line(
                    cmd.tenant_id,
                    cmd.organization_id,
                    delivery.warehouse_id,
                    locator_line.id,
                )
                .await?
                .ok_or_else(|| AppError::NotFound(format!("销售交付行 {}", locator_line.id)))?;
            if line.tenant_id != cmd.tenant_id
                || line.delivery_id != delivery.id
                || line.sales_order_id != delivery.sales_order_id
                || line.warehouse_id != delivery.warehouse_id
            {
                return Err(AppError::Validation("销售交付行归属或仓库不一致".into()));
            }
            let order_line = order_lines
                .iter()
                .find(|order_line| order_line.id == line.sales_order_line_id)
                .ok_or_else(|| AppError::Validation("交付行缺少对应订单行".into()))?;
            if order_line.sku_id != line.sku_id {
                return Err(AppError::Validation("交付行与订单行 SKU 不一致".into()));
            }
            delivery_lines.push(line);
        }
        if delivery_lines.is_empty() || delivery_lines.len() != locator_lines.len() {
            return Err(AppError::Validation("销售交付必须包含全部真实明细".into()));
        }
        delivery_lines.sort_by_key(|line| (line.line_no, line.id));
        let mut unit_codes = Vec::with_capacity(delivery_lines.len());
        for line in &delivery_lines {
            let sku = tx
                .lock_sku_for_update(cmd.tenant_id, line.sku_id)
                .await?
                .ok_or_else(|| AppError::NotFound(format!("商品 {}", line.sku_id)))?;
            if sku.tenant_id != cmd.tenant_id || sku.base_unit_code.trim().is_empty() {
                return Err(AppError::Validation("商品租户或基本单位不合法".into()));
            }
            unit_codes.push(sku.base_unit_code);
        }
        let now = now_text()?;
        let (shipment, lines) = Shipment::from_delivery(
            &delivery,
            &delivery_lines,
            &unit_codes,
            require_text(cmd.document_no.clone(), "document_no")?,
            clean_optional(cmd.carrier.clone(), "carrier")?,
            clean_optional(cmd.tracking_no.clone(), "tracking_no")?,
            cmd.actor_user_id,
            now.clone(),
        )?;
        tx.insert_shipment(&shipment, &lines).await?;
        let mut event = TrackingEvent {
            id: new_id(),
            tenant_id: shipment.tenant_id,
            organization_id: shipment.organization_id,
            shipment_id: shipment.id,
            sequence: 0,
            event_type: "created".into(),
            status: shipment.status,
            description: Some("物流单已创建".into()),
            location: None,
            occurred_at: now,
            recorded_by: cmd.actor_user_id,
            recorded_at: now_text()?,
        };
        tx.append_tracking_event(&mut event).await?;
        let result = lock_state(&mut tx, cmd.tenant_id, cmd.organization_id, shipment.id).await?;
        finish(
            &mut tx,
            cmd.tenant_id,
            &key,
            cmd.actor_user_id,
            "shipment.created",
            shipment.id,
            &result,
            serde_json::json!({
                "organization_id": cmd.organization_id,
                "shipment_id": shipment.id,
                "sales_delivery_id": shipment.sales_delivery_id,
                "warehouse_id": shipment.warehouse_id,
                "line_count": result.lines.len(),
                "tracking_event_id": event.id,
            }),
        )
        .await?;
        tx.commit().await?;
        Ok(result)
    }

    /// 追加物流事件；状态迁移与事件同事务，关闭前再次校验签收、异常和证据完整性。
    pub async fn record_tracking_event(
        &self,
        cmd: RecordTrackingEventCommand,
    ) -> Result<TrackingEvent, AppError> {
        let request_hash = hash_request(&cmd)?;
        let key = storage_key("tracking", &cmd.idempotency_key)?;
        let mut tx = self.db.begin().await?;
        if let Some(event) = claim(&mut tx, cmd.tenant_id, &key, &request_hash).await? {
            return Ok(event);
        }
        validate_version(cmd.expected_version)?;
        let mut state =
            lock_state(&mut tx, cmd.tenant_id, cmd.organization_id, cmd.shipment_id).await?;
        ensure_shipment_version(&state.shipment, cmd.expected_version)?;
        if state.shipment.status == ShipmentStatus::Closed {
            return Err(AppError::Validation("已关闭物流单不能追加轨迹".into()));
        }
        let before_version = state.shipment.version;
        let before_status = state.shipment.status;
        if let Some(next) = cmd.new_status {
            validate_transition(&state, next)?;
            state
                .shipment
                .transition_to(next, require_text(cmd.occurred_at.clone(), "occurred_at")?)?;
            tx.update_shipment(&state.shipment, before_version).await?;
        }
        let mut event = TrackingEvent {
            id: new_id(),
            tenant_id: cmd.tenant_id,
            organization_id: cmd.organization_id,
            shipment_id: state.shipment.id,
            sequence: 0,
            event_type: require_text(cmd.event_type.clone(), "event_type")?,
            status: state.shipment.status,
            description: clean_optional(cmd.description.clone(), "description")?,
            location: clean_optional(cmd.location.clone(), "location")?,
            occurred_at: require_text(cmd.occurred_at.clone(), "occurred_at")?,
            recorded_by: cmd.actor_user_id,
            recorded_at: now_text()?,
        };
        tx.append_tracking_event(&mut event).await?;
        finish(
            &mut tx,
            cmd.tenant_id,
            &key,
            cmd.actor_user_id,
            "shipment.tracking_recorded",
            state.shipment.id,
            &event,
            serde_json::json!({
                "organization_id": cmd.organization_id,
                "shipment_id": state.shipment.id,
                "tracking_event_id": event.id,
                "sequence": event.sequence,
                "before_status": before_status.as_code(),
                "after_status": event.status.as_code(),
                "before_version": before_version,
                "after_version": state.shipment.version,
            }),
        )
        .await?;
        tx.commit().await?;
        Ok(event)
    }

    /// 在途物流单建立唯一签收草稿；草稿也必须有完整、精确的数量分解。
    pub async fn create_signoff(
        &self,
        cmd: CreateSignoffCommand,
    ) -> Result<(DeliverySignoff, Vec<SignoffLine>), AppError> {
        let request_hash = hash_request(&cmd)?;
        let key = storage_key("signoff-create", &cmd.idempotency_key)?;
        let mut tx = self.db.begin().await?;
        if let Some(signoff) = claim(&mut tx, cmd.tenant_id, &key, &request_hash).await? {
            return Ok(signoff);
        }
        let state =
            lock_state(&mut tx, cmd.tenant_id, cmd.organization_id, cmd.shipment_id).await?;
        if !matches!(
            state.shipment.status,
            ShipmentStatus::InTransit | ShipmentStatus::Exception
        ) {
            return Err(AppError::Validation(format!(
                "物流单当前状态 {}，不能创建签收",
                state.shipment.status.as_code()
            )));
        }
        if state.signoff.is_some() {
            return Err(AppError::Conflict("该物流单已有签收".into()));
        }
        let signoff = DeliverySignoff {
            id: new_id(),
            tenant_id: cmd.tenant_id,
            organization_id: cmd.organization_id,
            shipment_id: state.shipment.id,
            receiver_name: require_text(cmd.receiver_name.clone(), "receiver_name")?,
            signed_at: None,
            note: clean_optional(cmd.note.clone(), "note")?,
            status: SignoffStatus::Draft,
            version: 1,
        };
        let lines: Vec<_> = cmd
            .lines
            .iter()
            .map(|input| SignoffLine {
                id: new_id(),
                signoff_id: signoff.id,
                shipment_line_id: input.shipment_line_id,
                signed_qty: input.signed_qty,
                refused_qty: input.refused_qty,
                unresolved_qty: input.unresolved_qty,
                version: 1,
            })
            .collect();
        validate_signoff_lines(&state.lines, &lines)
            .map_err(|error| AppError::Validation(error.to_string()))?;
        tx.insert_delivery_signoff(&signoff, &lines).await?;
        let result = (signoff, lines);
        finish(
            &mut tx,
            cmd.tenant_id,
            &key,
            cmd.actor_user_id,
            "shipment.signoff_created",
            state.shipment.id,
            &result,
            serde_json::json!({
                "organization_id": cmd.organization_id,
                "shipment_id": state.shipment.id,
                "signoff_id": result.0.id,
                "line_count": result.1.len(),
            }),
        )
        .await?;
        tx.commit().await?;
        Ok(result)
    }

    /// 确认签收正文并保留签收行 ID；在途单转为已签收，异常单保留异常状态直至关闭。
    pub async fn confirm_signoff(
        &self,
        cmd: ConfirmSignoffCommand,
    ) -> Result<ShipmentState, AppError> {
        let request_hash = hash_request(&cmd)?;
        let key = storage_key("signoff-confirm", &cmd.idempotency_key)?;
        let mut tx = self.db.begin().await?;
        if let Some(state) = claim(&mut tx, cmd.tenant_id, &key, &request_hash).await? {
            return Ok(state);
        }
        validate_version(cmd.expected_version)?;
        let mut state =
            lock_state(&mut tx, cmd.tenant_id, cmd.organization_id, cmd.shipment_id).await?;
        ensure_shipment_version(&state.shipment, cmd.expected_version)?;
        if !matches!(
            state.shipment.status,
            ShipmentStatus::InTransit | ShipmentStatus::Exception
        ) {
            return Err(AppError::Validation(format!(
                "物流单当前状态 {}，不能确认签收",
                state.shipment.status.as_code()
            )));
        }
        let signed_at = require_text(cmd.signed_at.clone(), "signed_at")?;
        let (mut signoff, mut lines) = state
            .signoff
            .clone()
            .ok_or_else(|| AppError::NotFound("该物流单尚未创建签收".into()))?;
        let signoff_id = signoff.id;
        let expected_signoff_version = signoff.version;
        signoff.confirm(signed_at.clone(), &state.lines, &lines)?;
        for line in &mut lines {
            line.version += 1;
        }
        tx.update_delivery_signoff(&signoff, &lines, expected_signoff_version)
            .await?;
        if state.shipment.status == ShipmentStatus::InTransit {
            let expected_shipment_version = state.shipment.version;
            state
                .shipment
                .transition_to(ShipmentStatus::Signed, signed_at.clone())?;
            tx.update_shipment(&state.shipment, expected_shipment_version)
                .await?;
        }
        let mut tracking_event = TrackingEvent {
            id: new_id(),
            tenant_id: cmd.tenant_id,
            organization_id: cmd.organization_id,
            shipment_id: state.shipment.id,
            sequence: 0,
            event_type: "signoff_confirmed".into(),
            status: state.shipment.status,
            description: Some("签收已确认".into()),
            location: None,
            occurred_at: signed_at,
            recorded_by: cmd.actor_user_id,
            recorded_at: now_text()?,
        };
        tx.append_tracking_event(&mut tracking_event).await?;
        let result = lock_state(
            &mut tx,
            cmd.tenant_id,
            cmd.organization_id,
            state.shipment.id,
        )
        .await?;
        finish(
            &mut tx,
            cmd.tenant_id,
            &key,
            cmd.actor_user_id,
            "shipment.signoff_confirmed",
            state.shipment.id,
            &result,
            serde_json::json!({
                "organization_id": cmd.organization_id,
                "shipment_id": state.shipment.id,
                "signoff_id": signoff_id,
                "signed_at": result.signoff.as_ref().map(|(signoff, _)| signoff.signed_at.clone()),
                "shipment_version": result.shipment.version,
                "tracking_event_id": tracking_event.id,
            }),
        )
        .await?;
        tx.commit().await?;
        Ok(result)
    }

    /// 记录异常；在途单立即进入异常状态，其他未关闭状态保持原状态。
    pub async fn open_exception(
        &self,
        cmd: OpenExceptionCommand,
    ) -> Result<DeliveryException, AppError> {
        let request_hash = hash_request(&cmd)?;
        let key = storage_key("exception-open", &cmd.idempotency_key)?;
        let mut tx = self.db.begin().await?;
        if let Some(exception) = claim(&mut tx, cmd.tenant_id, &key, &request_hash).await? {
            return Ok(exception);
        }
        let mut state =
            lock_state(&mut tx, cmd.tenant_id, cmd.organization_id, cmd.shipment_id).await?;
        if state.shipment.status == ShipmentStatus::Closed {
            return Err(AppError::Validation("已关闭物流单不能新增异常".into()));
        }
        if let Some(signoff_line_id) = cmd.signoff_line_id {
            let belongs = state
                .signoff
                .as_ref()
                .is_some_and(|(_, lines)| lines.iter().any(|line| line.id == signoff_line_id));
            if !belongs {
                return Err(AppError::Validation(
                    "异常引用的签收行不属于该物流单".into(),
                ));
            }
        }
        let before_status = state.shipment.status;
        if before_status == ShipmentStatus::InTransit {
            let expected_version = state.shipment.version;
            state
                .shipment
                .transition_to(ShipmentStatus::Exception, now_text()?)?;
            tx.update_shipment(&state.shipment, expected_version)
                .await?;
        }
        let exception = DeliveryException {
            id: new_id(),
            tenant_id: cmd.tenant_id,
            organization_id: cmd.organization_id,
            shipment_id: state.shipment.id,
            signoff_line_id: cmd.signoff_line_id,
            exception_type: cmd.exception_type,
            description: require_text(cmd.description.clone(), "description")?,
            status: DeliveryExceptionStatus::Open,
            resolution_note: None,
            version: 1,
            created_by: cmd.actor_user_id,
            created_at: now_text()?,
            resolved_by: None,
            resolved_at: None,
        };
        tx.insert_delivery_exception(&exception).await?;
        let mut tracking_event = TrackingEvent {
            id: new_id(),
            tenant_id: cmd.tenant_id,
            organization_id: cmd.organization_id,
            shipment_id: state.shipment.id,
            sequence: 0,
            event_type: "exception_opened".into(),
            status: state.shipment.status,
            description: Some(exception.description.clone()),
            location: None,
            occurred_at: exception.created_at.clone(),
            recorded_by: cmd.actor_user_id,
            recorded_at: exception.created_at.clone(),
        };
        tx.append_tracking_event(&mut tracking_event).await?;
        finish(
            &mut tx,
            cmd.tenant_id,
            &key,
            cmd.actor_user_id,
            "shipment.exception_opened",
            state.shipment.id,
            &exception,
            serde_json::json!({
                "organization_id": cmd.organization_id,
                "shipment_id": state.shipment.id,
                "exception_id": exception.id,
                "signoff_line_id": exception.signoff_line_id,
                "exception_type": exception.exception_type.as_code(),
                "before_status": before_status.as_code(),
                "after_status": state.shipment.status.as_code(),
                "tracking_event_id": tracking_event.id,
            }),
        )
        .await?;
        tx.commit().await?;
        Ok(exception)
    }

    /// 仅 CAS 解决异常，不自动退库、退款或修改应收。
    pub async fn resolve_exception(
        &self,
        cmd: ResolveExceptionCommand,
    ) -> Result<DeliveryException, AppError> {
        let request_hash = hash_request(&cmd)?;
        let key = storage_key("exception-resolve", &cmd.idempotency_key)?;
        let mut tx = self.db.begin().await?;
        if let Some(exception) = claim(&mut tx, cmd.tenant_id, &key, &request_hash).await? {
            return Ok(exception);
        }
        validate_version(cmd.expected_version)?;
        let state =
            lock_state(&mut tx, cmd.tenant_id, cmd.organization_id, cmd.shipment_id).await?;
        if state.shipment.status == ShipmentStatus::Closed {
            return Err(AppError::Validation("已关闭物流单不能处理异常".into()));
        }
        let mut exception = state
            .exceptions
            .iter()
            .find(|exception| exception.id == cmd.exception_id)
            .cloned()
            .ok_or_else(|| AppError::NotFound(format!("异常 {}", cmd.exception_id)))?;
        if exception.version != cmd.expected_version {
            return Err(AppError::Conflict(format!(
                "异常 {} 当前版本 {}，请求版本 {} 已过期",
                exception.id, exception.version, cmd.expected_version
            )));
        }
        exception.resolve(
            require_text(cmd.resolution_note.clone(), "resolution_note")?,
            cmd.actor_user_id,
            now_text()?,
        )?;
        tx.resolve_delivery_exception(&exception, cmd.expected_version)
            .await?;
        finish(
            &mut tx,
            cmd.tenant_id,
            &key,
            cmd.actor_user_id,
            "shipment.exception_resolved",
            state.shipment.id,
            &exception,
            serde_json::json!({
                "organization_id": cmd.organization_id,
                "shipment_id": state.shipment.id,
                "exception_id": exception.id,
                "exception_version": exception.version,
                "resolution_note": exception.resolution_note,
            }),
        )
        .await?;
        tx.commit().await?;
        Ok(exception)
    }

    /// 将同租户/组织、来源于本物流单交付的附件关联到签收或异常；证据只追加。
    pub async fn link_evidence(&self, cmd: LinkEvidenceCommand) -> Result<EvidenceLink, AppError> {
        let request_hash = hash_request(&cmd)?;
        let key = storage_key("evidence-link", &cmd.idempotency_key)?;
        // 附件元数据不可变；预读避免 SQLite 写事务再从池取连接，claim 后仍锁聚合验证目标。
        let attachment = self
            .db
            .get_attachment(cmd.tenant_id, cmd.organization_id, cmd.attachment_id)
            .await?;
        let mut tx = self.db.begin().await?;
        if let Some(link) = claim(&mut tx, cmd.tenant_id, &key, &request_hash).await? {
            return Ok(link);
        }
        let state =
            lock_state(&mut tx, cmd.tenant_id, cmd.organization_id, cmd.shipment_id).await?;
        if state.shipment.status == ShipmentStatus::Closed {
            return Err(AppError::Validation("已关闭物流单不能关联凭证".into()));
        }
        let attachment =
            attachment.ok_or_else(|| AppError::NotFound(format!("附件 {}", cmd.attachment_id)))?;
        if attachment.tenant_id != cmd.tenant_id
            || attachment.organization_id != cmd.organization_id
            || attachment.source_type != AttachmentSourceType::SalesDelivery
            || attachment.source_id != state.shipment.sales_delivery_id
        {
            return Err(AppError::Validation(
                "附件必须同租户/组织且来源于本物流单的销售交付".into(),
            ));
        }
        if let Some(signoff_id) = cmd.signoff_id {
            if state
                .signoff
                .as_ref()
                .is_none_or(|(signoff, _)| signoff.id != signoff_id)
            {
                return Err(AppError::Validation("证据引用的签收不属于该物流单".into()));
            }
        }
        if let Some(exception_id) = cmd.exception_id {
            if !state
                .exceptions
                .iter()
                .any(|exception| exception.id == exception_id)
            {
                return Err(AppError::Validation("证据引用的异常不属于该物流单".into()));
            }
        }
        let link = EvidenceLink {
            id: new_id(),
            tenant_id: cmd.tenant_id,
            organization_id: cmd.organization_id,
            shipment_id: state.shipment.id,
            signoff_id: cmd.signoff_id,
            exception_id: cmd.exception_id,
            attachment_id: cmd.attachment_id,
            created_by: cmd.actor_user_id,
            created_at: now_text()?,
        };
        link.validate()?;
        tx.insert_evidence_link(&link).await?;
        finish(
            &mut tx,
            cmd.tenant_id,
            &key,
            cmd.actor_user_id,
            "shipment.evidence_linked",
            state.shipment.id,
            &link,
            serde_json::json!({
                "organization_id": cmd.organization_id,
                "shipment_id": state.shipment.id,
                "evidence_link_id": link.id,
                "attachment_id": link.attachment_id,
                "signoff_id": link.signoff_id,
                "exception_id": link.exception_id,
            }),
        )
        .await?;
        tx.commit().await?;
        Ok(link)
    }
}

fn validate_delivery_scope(
    delivery: &SalesDelivery,
    organization_id: OrganizationId,
) -> Result<(), AppError> {
    if delivery.organization_id != organization_id {
        return Err(AppError::NotFound(format!(
            "销售交付 {} 不属于当前组织",
            delivery.id
        )));
    }
    Ok(())
}

fn validate_transition(state: &ShipmentState, next: ShipmentStatus) -> Result<(), AppError> {
    match next {
        ShipmentStatus::Signed => {
            let confirmed = state.signoff.as_ref().is_some_and(|(signoff, lines)| {
                signoff.status == SignoffStatus::Confirmed
                    && validate_signoff_lines(&state.lines, lines).is_ok()
            });
            if !confirmed {
                return Err(AppError::Validation(
                    "转为已签收前必须有完整已确认签收".into(),
                ));
            }
        }
        ShipmentStatus::Exception => {
            if !state
                .exceptions
                .iter()
                .any(|exception| exception.status == DeliveryExceptionStatus::Open)
            {
                return Err(AppError::Validation("转为异常前必须已有未解决异常".into()));
            }
        }
        ShipmentStatus::Closed => validate_closable(state)?,
        ShipmentStatus::Draft | ShipmentStatus::InTransit => {}
    }
    if !state.shipment.status.can_transition_to(next) {
        return Err(AppError::Validation(format!(
            "物流单不能从 {} 变更为 {}",
            state.shipment.status.as_code(),
            next.as_code()
        )));
    }
    Ok(())
}

fn validate_closable(state: &ShipmentState) -> Result<(), AppError> {
    let Some((signoff, signoff_lines)) = state.signoff.as_ref() else {
        return Err(AppError::Validation("关闭前必须已有签收".into()));
    };
    if signoff.status != SignoffStatus::Confirmed {
        return Err(AppError::Validation("关闭前必须确认签收".into()));
    }
    validate_signoff_lines(&state.lines, signoff_lines)?;
    if state
        .exceptions
        .iter()
        .any(|exception| exception.status != DeliveryExceptionStatus::Resolved)
    {
        return Err(AppError::Validation("关闭前所有异常必须已解决".into()));
    }
    for line in signoff_lines {
        if (line.refused_qty > Decimal::ZERO || line.unresolved_qty > Decimal::ZERO)
            && !state.exceptions.iter().any(|exception| {
                exception.signoff_line_id == Some(line.id)
                    && exception.status == DeliveryExceptionStatus::Resolved
            })
        {
            return Err(AppError::Validation(format!(
                "拒收/未定签收行 {} 缺少关联异常",
                line.shipment_line_id
            )));
        }
    }
    for exception in &state.exceptions {
        if matches!(
            exception.exception_type,
            DeliveryExceptionType::Shortage
                | DeliveryExceptionType::Damage
                | DeliveryExceptionType::Refusal
        ) && !state
            .evidence_links
            .iter()
            .any(|link| link.exception_id == Some(exception.id))
        {
            return Err(AppError::Validation(format!(
                "{} 异常 {} 缺少证据",
                exception.exception_type.as_code(),
                exception.id
            )));
        }
    }
    Ok(())
}

async fn lock_state(
    tx: &mut Box<dyn Transaction>,
    tenant_id: TenantId,
    organization_id: OrganizationId,
    shipment_id: DocumentId,
) -> Result<ShipmentState, AppError> {
    tx.find_shipment_for_update(tenant_id, organization_id, shipment_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("物流单 {shipment_id}")))
}

fn ensure_shipment_version(shipment: &Shipment, expected: i64) -> Result<(), AppError> {
    if shipment.version != expected {
        return Err(AppError::Conflict(format!(
            "物流单 {} 当前版本 {}，请求版本 {expected} 已过期",
            shipment.document_no, shipment.version
        )));
    }
    Ok(())
}

fn validate_version(version: i64) -> Result<(), AppError> {
    if version < 1 {
        return Err(AppError::Validation("expected_version 必须大于 0".into()));
    }
    Ok(())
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
            .map_err(|error| AppError::Storage(format!("物流幂等结果无法解析：{error}"))),
    }
}

#[allow(clippy::too_many_arguments)]
async fn finish<T: Serialize>(
    tx: &mut Box<dyn Transaction>,
    tenant_id: TenantId,
    key: &str,
    actor: UserId,
    action: &str,
    shipment_id: DocumentId,
    result: &T,
    detail: serde_json::Value,
) -> Result<(), AppError> {
    let now = OffsetDateTime::now_utc();
    tx.append_audit(&AuditEvent {
        id: new_id(),
        tenant_id,
        actor_user_id: Some(actor),
        action: action.into(),
        target_type: "shipment".into(),
        target_id: shipment_id,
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
    let key = require_text(key.to_string(), "idempotency_key")?;
    let digest = Sha256::digest(format!("{action}\0{key}").as_bytes());
    Ok(format!("shipment-{action}-{}", hex::encode(digest)))
}

fn hash_request<T: Serialize>(command: &T) -> Result<String, AppError> {
    let bytes =
        serde_json::to_vec(command).map_err(|error| AppError::Validation(error.to_string()))?;
    Ok(hex::encode(Sha256::digest(bytes)))
}

fn now_text() -> Result<String, AppError> {
    OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .map_err(|error| AppError::Validation(error.to_string()))
}

fn require_text(value: String, field: &str) -> Result<String, AppError> {
    let value = value.trim().to_string();
    if value.is_empty() {
        return Err(AppError::Validation(format!("{field} 不能为空")));
    }
    Ok(value)
}

fn clean_optional(value: Option<String>, field: &str) -> Result<Option<String>, AppError> {
    value
        .map(|value| {
            let value = value.trim().to_string();
            if value.is_empty() {
                Err(AppError::Validation(format!("{field} 不能为空字符串")))
            } else {
                Ok(value)
            }
        })
        .transpose()
}
