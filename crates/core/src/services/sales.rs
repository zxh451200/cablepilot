//! 销售服务：销售订单（建单 → 确认含信用检查）→ 交付过账 → 应收形成（规格 3.7、23.4、23.5）。
//!
//! 交付复用 [`InventoryService`] 的三种出库（零切 / 整盘 / 按数量），
//! 每次交付形成一笔应收（金额 = 交付数量 × 行单价）。

use crate::domain::ids::{
    new_id, DocumentId, OrganizationId, PartnerId, ReelId, TenantId, UserId, WarehouseId,
};
use crate::domain::inventory::{
    BalanceKey, InventoryBalance, LedgerEntry, MovementKind, SourceDocumentType, SourceRef,
};
use crate::domain::partner::PartnerStatus;
use crate::domain::purchase::{FinanceDirection, FinanceDocument, FinanceStatus};
use crate::domain::quantity::{Meters, Money};
use crate::domain::quote::{QuoteStatus, SalesQuote};
use crate::domain::reel::{CableReel, NewReel, QualityStatus, ReelStatus};
use crate::domain::reservation::{ReservationStatus, StockReservation};
use crate::domain::sales::{
    DeliveryMode, NewSalesOrderLine, NewSalesReturnLine, SalesDelivery, SalesDeliveryLine,
    SalesOrder, SalesOrderLine, SalesOrderStatus, SalesReturn, SalesReturnCredit, SalesReturnLine,
    SalesReturnStatus,
};
use crate::repository::IdempotencyClaim;
use crate::repository::{AuditEvent, Database, OutboxEvent, ReelEvent, Transaction};
use crate::services::{InventoryService, QuoteService};
use crate::AppError;
use rust_decimal::Decimal;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use time::OffsetDateTime;

#[derive(Clone)]
pub struct SalesService {
    db: Arc<dyn Database>,
    inventory: InventoryService,
}

impl SalesService {
    pub fn new(db: Arc<dyn Database>, inventory: InventoryService) -> SalesService {
        SalesService { db, inventory }
    }

    /// 创建共享同一账套和销售订单服务的报价服务。
    ///
    /// HTTP 层通过它访问报价单，避免在 `AppState` 中新增字段而破坏现有部署装配。
    pub fn quote_service(&self) -> QuoteService {
        QuoteService::new(self.db.clone(), self.clone())
    }

    pub fn printing_service(&self) -> crate::services::printing::PrintService {
        crate::services::printing::PrintService::new(self.db.clone())
    }

    /// 建销售订单（草稿）。客户必须存在且未冻结。
    pub async fn create_order(
        &self,
        tenant_id: TenantId,
        organization_id: crate::domain::ids::OrganizationId,
        customer_id: crate::domain::ids::PartnerId,
        warehouse_id: crate::domain::ids::WarehouseId,
        lines: Vec<NewSalesOrderLine>,
        note: Option<String>,
    ) -> Result<(SalesOrder, Vec<SalesOrderLine>), AppError> {
        self.create_order_with_actor(
            tenant_id,
            organization_id,
            customer_id,
            warehouse_id,
            lines,
            note,
            None,
            None,
        )
        .await
    }

    /// 建销售订单并由认证用户承担负责人；可选团队在存储事务内校验。
    pub async fn create_order_with_actor(
        &self,
        tenant_id: TenantId,
        organization_id: crate::domain::ids::OrganizationId,
        customer_id: crate::domain::ids::PartnerId,
        warehouse_id: crate::domain::ids::WarehouseId,
        lines: Vec<NewSalesOrderLine>,
        note: Option<String>,
        owner_user_id: Option<UserId>,
        team_id: Option<crate::domain::ids::TeamId>,
    ) -> Result<(SalesOrder, Vec<SalesOrderLine>), AppError> {
        if lines.is_empty() {
            return Err(AppError::Validation("销售订单至少要有一行".into()));
        }
        let customer = self
            .db
            .find_partner(tenant_id, customer_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("客户 {customer_id}")))?;
        if customer.status != PartnerStatus::Active {
            return Err(AppError::Validation(format!(
                "客户 {} 已被冻结，不能开单",
                customer.display_name
            )));
        }

        // 审批触发（规格 3.7 超信用审批 + 26.5）：客户启用额度 → 待审批。
        let needs_approval = customer.credit_limit.value() > Decimal::ZERO;

        let mut tx = self.db.begin().await?;
        if tx
            .get_warehouse(tenant_id, organization_id, warehouse_id)
            .await?
            .is_none()
        {
            return Err(AppError::Validation(format!(
                "仓库 {warehouse_id} 不存在或不属于当前账套/组织"
            )));
        }
        let document_no = tx
            .next_document_number(tenant_id, "sales_order", "SO")
            .await?;
        let order = SalesOrder {
            id: new_id(),
            tenant_id,
            organization_id,
            document_no,
            customer_id,
            warehouse_id,
            owner_user_id,
            team_id,
            document_date: OffsetDateTime::now_utc().date().to_string(),
            status: SalesOrderStatus::Draft,
            approval_status: if needs_approval {
                crate::domain::sales::ApprovalStatus::Pending
            } else {
                crate::domain::sales::ApprovalStatus::NotRequired
            },
            note,
            version: 1,
        };
        let mut order_lines = Vec::new();
        for (index, input) in lines.into_iter().enumerate() {
            if input.unit_price < Decimal::ZERO {
                return Err(AppError::Validation("销售单价不能为负数".into()));
            }
            let sku = tx
                .get_sku(tenant_id, input.sku_id)
                .await?
                .ok_or_else(|| AppError::NotFound(format!("商品 {}", input.sku_id)))?;
            order_lines.push(SalesOrderLine {
                id: new_id(),
                tenant_id,
                sales_order_id: order.id,
                line_no: (index + 1) as i32,
                sku_id: sku.id,
                sku_code_snapshot: sku.code.clone(),
                name_snapshot: sku.name.clone(),
                base_unit_code: sku.base_unit_code.clone(),
                ordered_qty: Meters::positive(input.ordered_qty, "ordered_qty")?,
                unit_price: Money::new(input.unit_price, "unit_price")?,
                delivered_qty: Meters::ZERO,
            });
        }
        tx.insert_sales_order(&order, &order_lines).await?;
        tx.commit().await?;
        Ok((order, order_lines))
    }

    /// 已接受报价转销售订单草稿：报价锁、建单、报价转换状态和幂等响应同事务提交。
    /// 行快照直接取自报价，避免商品后续改名或改价影响历史报价。
    pub async fn create_from_quote(
        &self,
        tenant_id: TenantId,
        quote_id: DocumentId,
        idempotency_key: &str,
    ) -> Result<(SalesOrder, Vec<SalesOrderLine>), AppError> {
        if idempotency_key.trim().is_empty() {
            return Err(AppError::Validation("缺少幂等键".into()));
        }
        let request_hash = Self::quote_conversion_request_hash(tenant_id, quote_id)?;
        let mut tx = self.db.begin().await?;
        match tx
            .claim_idempotency(tenant_id, idempotency_key, &request_hash)
            .await?
        {
            IdempotencyClaim::Replay(json) => {
                return serde_json::from_str(&json)
                    .map_err(|e| AppError::Storage(format!("幂等结果无法解析：{e}")));
            }
            IdempotencyClaim::New => {}
        }

        let (mut quote, lines) = tx
            .find_sales_quote_for_update(tenant_id, quote_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("报价单 {quote_id}")))?;
        Self::ensure_quote_convertible(&quote)?;
        let customer = tx
            .find_partner(tenant_id, quote.customer_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("客户 {}", quote.customer_id)))?;
        if customer.status != PartnerStatus::Active {
            return Err(AppError::Validation(format!(
                "客户 {} 已被冻结，不能转订单",
                customer.display_name
            )));
        }
        if tx
            .get_warehouse(tenant_id, quote.organization_id, quote.warehouse_id)
            .await?
            .is_none()
        {
            return Err(AppError::Validation(format!(
                "仓库 {} 不存在或不属于当前账套/组织",
                quote.warehouse_id
            )));
        }

        let document_no = tx
            .next_document_number(tenant_id, "sales_order", "SO")
            .await?;
        let order = SalesOrder {
            id: new_id(),
            tenant_id,
            organization_id: quote.organization_id,
            document_no,
            customer_id: quote.customer_id,
            warehouse_id: quote.warehouse_id,
            owner_user_id: quote.owner_user_id,
            team_id: quote.team_id,
            document_date: OffsetDateTime::now_utc().date().to_string(),
            status: SalesOrderStatus::Draft,
            approval_status: if customer.credit_limit.value() > Decimal::ZERO {
                crate::domain::sales::ApprovalStatus::Pending
            } else {
                crate::domain::sales::ApprovalStatus::NotRequired
            },
            note: Some(quote.order_source_note()),
            version: 1,
        };
        let mut order_lines = Vec::with_capacity(lines.len());
        for (index, quote_line) in lines.iter().enumerate() {
            order_lines.push(SalesOrderLine {
                id: new_id(),
                tenant_id,
                sales_order_id: order.id,
                line_no: (index + 1) as i32,
                sku_id: quote_line.sku_id,
                sku_code_snapshot: quote_line.sku_code_snapshot.clone(),
                name_snapshot: quote_line.name_snapshot.clone(),
                base_unit_code: quote_line.base_unit_code.clone(),
                ordered_qty: quote_line.quoted_qty,
                unit_price: quote_line.unit_price,
                delivered_qty: Meters::ZERO,
            });
        }
        tx.insert_sales_order(&order, &order_lines).await?;
        quote.mark_converted(order.id)?;
        let expected_version = quote.version - 1;
        tx.update_sales_quote_status(&quote, expected_version)
            .await?;
        let response = (order, order_lines);
        tx.save_idempotency_response(
            tenant_id,
            idempotency_key,
            &serde_json::to_string(&response).map_err(|e| AppError::Storage(e.to_string()))?,
        )
        .await?;
        tx.commit().await?;
        Ok(response)
    }

    /// 确认订单（draft → confirmed）。启用信用额度的客户要检查：
    /// 未收应收 + 其他已确认订单的未交付金额 + 本单金额 ≤ 额度。
    pub async fn confirm_order(
        &self,
        tenant_id: TenantId,
        order_id: DocumentId,
        expected_version: i64,
    ) -> Result<SalesOrder, AppError> {
        let mut tx = self.db.begin().await?;
        let (mut order, lines) = tx
            .find_sales_order_for_update(tenant_id, order_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("销售订单 {order_id}")))?;
        if order.version != expected_version {
            return Err(AppError::Conflict(format!(
                "销售订单 {} 已被其他操作修改（版本 {}）",
                order.document_no, expected_version
            )));
        }
        order.confirm()?;

        // 客户锁与信用敞口读取必须在同一写事务内。SQLite 从 BEGIN IMMEDIATE
        // 起独占写锁；PostgreSQL 在客户行上等待 FOR UPDATE 后，后续查询会看到
        // 前一笔已提交的确认/交付，不能再用池外快照加版本号重试代替。
        let customer = tx
            .lock_partner_for_update(tenant_id, order.customer_id)
            .await?
            .ok_or_else(|| AppError::NotFound("客户".into()))?;
        if customer.status != PartnerStatus::Active {
            return Err(AppError::Validation(format!(
                "客户 {} 已被冻结，不能确认订单",
                customer.display_name
            )));
        }
        if customer.credit_limit.value() > Decimal::ZERO {
            let order_total: Decimal = lines
                .iter()
                .map(|line| {
                    Money::rounded(line.ordered_qty.value() * line.unit_price.value()).value()
                })
                .sum();
            let exposure = tx
                .sales_credit_exposure(tenant_id, customer.id, order.id)
                .await?;
            let open_receivable = exposure.open_receivable;
            let open_order_total = exposure.open_order_total;
            let total = open_receivable + open_order_total + order_total;
            if total > customer.credit_limit.value() {
                return Err(AppError::Validation(format!(
                    "超出信用额度：客户 {} 未收应收 {} + 其他未关闭订单 {} + 本单 {} = {} > 额度 {}",
                    customer.display_name,
                    open_receivable,
                    open_order_total,
                    order_total,
                    total,
                    customer.credit_limit
                )));
            }
        }

        tx.update_sales_order_status(&order, expected_version)
            .await?;
        tx.commit().await?;
        Ok(order)
    }

    /// 审批通过（P1 审批流：manager/admin 权限在 server 路由层检查）。
    pub async fn approve_order(
        &self,
        tenant_id: TenantId,
        order_id: DocumentId,
        expected_version: i64,
    ) -> Result<SalesOrder, AppError> {
        let (mut order, _lines) = self.find_order(tenant_id, order_id).await?;
        order.approve()?;
        let mut tx = self.db.begin().await?;
        tx.update_sales_order_status(&order, expected_version)
            .await?;
        tx.commit().await?;
        Ok(order)
    }

    /// 审批拒绝。
    pub async fn reject_order_approval(
        &self,
        tenant_id: TenantId,
        order_id: DocumentId,
        expected_version: i64,
    ) -> Result<SalesOrder, AppError> {
        let (mut order, _lines) = self.find_order(tenant_id, order_id).await?;
        order.reject_approval()?;
        let mut tx = self.db.begin().await?;
        tx.update_sales_order_status(&order, expected_version)
            .await?;
        tx.commit().await?;
        Ok(order)
    }

    /// 为订单行建立库存预留。确认订单本身不扣实物，只有交付才扣减在库。
    /// 兼容不带操作人的旧调用；HTTP 层应使用 [`Self::reserve_order_line_with_actor`]。
    #[allow(clippy::too_many_arguments)]
    pub async fn reserve_order_line(
        &self,
        tenant_id: TenantId,
        order_id: DocumentId,
        line_id: DocumentId,
        reel_id: Option<ReelId>,
        quantity: Decimal,
        allocation_rule: String,
        idempotency_key: &str,
    ) -> Result<StockReservation, AppError> {
        self.reserve_order_line_with_actor(
            tenant_id,
            order_id,
            line_id,
            reel_id,
            quantity,
            allocation_rule,
            idempotency_key,
            None,
        )
        .await
    }

    /// 为订单行建立库存预留，并把操作人写入审计和盘号事件。
    #[allow(clippy::too_many_arguments)]
    pub async fn reserve_order_line_with_actor(
        &self,
        tenant_id: TenantId,
        order_id: DocumentId,
        line_id: DocumentId,
        reel_id: Option<ReelId>,
        quantity: Decimal,
        allocation_rule: String,
        idempotency_key: &str,
        actor_user_id: Option<UserId>,
    ) -> Result<StockReservation, AppError> {
        if idempotency_key.trim().is_empty() {
            return Err(AppError::Validation("缺少幂等键".into()));
        }
        let allocation_rule = allocation_rule.trim().to_string();
        if allocation_rule.is_empty() {
            return Err(AppError::Validation("分配规则不能为空".into()));
        }
        if quantity <= Decimal::ZERO {
            return Err(AppError::Validation("预留数量必须大于 0".into()));
        }
        let request_hash = Self::reservation_request_hash(
            "reserve",
            tenant_id,
            order_id,
            line_id,
            reel_id,
            quantity,
            &allocation_rule,
        )?;
        let storage_key = Self::reservation_idempotency_key("reserve", idempotency_key);
        let mut tx = self.db.begin().await?;
        match tx
            .claim_idempotency(tenant_id, &storage_key, &request_hash)
            .await?
        {
            IdempotencyClaim::Replay(json) => {
                return serde_json::from_str(&json)
                    .map_err(|e| AppError::Storage(format!("幂等结果无法解析：{e}")));
            }
            IdempotencyClaim::New => {}
        }

        let (mut order, lines) = tx
            .find_sales_order_for_update(tenant_id, order_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("销售订单 {order_id}")))?;
        order.ensure_reservable()?;
        if tx
            .get_warehouse(tenant_id, order.organization_id, order.warehouse_id)
            .await?
            .is_none()
        {
            return Err(AppError::Validation(format!(
                "仓库 {} 不存在或不属于当前账套/组织",
                order.warehouse_id
            )));
        }
        let line = lines
            .iter()
            .find(|line| line.id == line_id)
            .cloned()
            .ok_or_else(|| AppError::NotFound(format!("订单行 {line_id}")))?;
        let sku = tx
            .get_sku(tenant_id, line.sku_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("商品 {}", line.sku_id)))?;
        if reel_id.is_some() != sku.reel_tracked {
            return Err(AppError::Validation(format!(
                "商品 {} 的盘号管理方式与预留指定不一致",
                sku.code
            )));
        }

        let mut reservations = tx
            .list_stock_reservations_in_transaction(tenant_id, Some(order.id))
            .await?;
        let active = active_reserved_for_line(&reservations, &line);
        let demand = line.ordered_qty.value() - line.delivered_qty.value();
        if quantity > demand - active {
            return Err(AppError::Validation(format!(
                "订单行 {} 剩余可预留数量为 {}，本次预留 {}",
                line.line_no,
                demand - active,
                quantity
            )));
        }

        let now = OffsetDateTime::now_utc();
        let reservation = StockReservation {
            id: new_id(),
            tenant_id,
            organization_id: order.organization_id,
            source_document_id: order.id,
            source_line_id: line.id,
            sku_id: line.sku_id,
            warehouse_id: order.warehouse_id,
            reel_id,
            reserved_qty: quantity,
            fulfilled_qty: Decimal::ZERO,
            released_qty: Decimal::ZERO,
            status: ReservationStatus::Active,
            version: 1,
            allocation_rule,
            algorithm_version: "manual-v1".into(),
            expires_at: None,
            created_at: now
                .format(&time::format_description::well_known::Rfc3339)
                .map_err(|e| AppError::Validation(e.to_string()))?,
            released_at: None,
        };
        reservation.validate()?;
        // 盘号事件通过 reservation_id 外键指向预留，因此先插入预留再写事件。
        // 任一后续操作失败都会随当前事务整体回滚。
        tx.insert_stock_reservation(&reservation).await?;
        let target = ReservationStockTarget {
            order: &order,
            line: &line,
            reel_id,
        };
        Self::apply_reservation_stock_delta(
            &mut tx,
            &target,
            quantity,
            &reservation,
            "stock_reserved",
            now,
            actor_user_id,
        )
        .await?;
        reservations.push(reservation.clone());

        let expected_version = order.version;
        Self::advance_order_allocation(&mut order, &lines, &reservations)?;
        tx.update_sales_order_status(&order, expected_version)
            .await?;
        let detail = serde_json::json!({
            "order_id": order.id,
            "line_id": line.id,
            "reservation_id": reservation.id,
            "reel_id": reel_id,
            "quantity": quantity.to_string(),
            "allocation_rule": reservation.allocation_rule,
            "algorithm_version": reservation.algorithm_version,
            "status": order.status.as_code(),
        });
        Self::append_reservation_audit_and_outbox(
            &mut tx,
            tenant_id,
            "sales_order.reserved",
            reservation.id,
            detail,
            now,
            actor_user_id,
        )
        .await?;
        let response =
            serde_json::to_string(&reservation).map_err(|e| AppError::Storage(e.to_string()))?;
        tx.save_idempotency_response(tenant_id, &storage_key, &response)
            .await?;
        tx.commit().await?;
        Ok(reservation)
    }

    /// 部分或全部释放本订单的一条预留（兼容不带操作人的旧调用）。
    pub async fn release_order_reservation(
        &self,
        tenant_id: TenantId,
        order_id: DocumentId,
        reservation_id: DocumentId,
        quantity: Decimal,
        reason: String,
        idempotency_key: &str,
    ) -> Result<StockReservation, AppError> {
        self.release_order_reservation_with_actor(
            tenant_id,
            order_id,
            reservation_id,
            quantity,
            reason,
            idempotency_key,
            None,
        )
        .await
    }

    /// 部分或全部释放本订单的一条预留，并把操作人写入审计和盘号事件。
    #[allow(clippy::too_many_arguments)]
    pub async fn release_order_reservation_with_actor(
        &self,
        tenant_id: TenantId,
        order_id: DocumentId,
        reservation_id: DocumentId,
        quantity: Decimal,
        reason: String,
        idempotency_key: &str,
        actor_user_id: Option<UserId>,
    ) -> Result<StockReservation, AppError> {
        if idempotency_key.trim().is_empty() {
            return Err(AppError::Validation("缺少幂等键".into()));
        }
        let reason = reason.trim().to_string();
        if reason.is_empty() {
            return Err(AppError::Validation("释放原因不能为空".into()));
        }
        if quantity <= Decimal::ZERO {
            return Err(AppError::Validation("释放数量必须大于 0".into()));
        }
        let request_hash = Self::reservation_request_hash(
            "release",
            tenant_id,
            order_id,
            reservation_id,
            None,
            quantity,
            &reason,
        )?;
        let storage_key = Self::reservation_idempotency_key("release", idempotency_key);
        let mut tx = self.db.begin().await?;
        match tx
            .claim_idempotency(tenant_id, &storage_key, &request_hash)
            .await?
        {
            IdempotencyClaim::Replay(json) => {
                return serde_json::from_str(&json)
                    .map_err(|e| AppError::Storage(format!("幂等结果无法解析：{e}")));
            }
            IdempotencyClaim::New => {}
        }

        let (mut order, lines) = tx
            .find_sales_order_for_update(tenant_id, order_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("销售订单 {order_id}")))?;
        order.ensure_reservable()?;
        let mut reservation =
            Self::lock_own_reservation(&mut tx, tenant_id, order.id, &lines, reservation_id)
                .await?;
        if quantity > reservation.remaining() {
            return Err(AppError::Validation(format!(
                "预留 {} 剩余可释放数量为 {}，本次释放 {}",
                reservation.id,
                reservation.remaining(),
                quantity
            )));
        }
        let line = reservation_line(&lines, &reservation)?;
        let target = ReservationStockTarget {
            order: &order,
            line,
            reel_id: reservation.reel_id,
        };
        let now = OffsetDateTime::now_utc();
        let expected_reservation_version = reservation.version;
        reservation.release(quantity)?;
        Self::apply_reservation_stock_delta(
            &mut tx,
            &target,
            -quantity,
            &reservation,
            "stock_reservation_released",
            now,
            actor_user_id,
        )
        .await?;
        tx.update_stock_reservation(&reservation, expected_reservation_version)
            .await?;

        let reservations = tx
            .list_stock_reservations_in_transaction(tenant_id, Some(order.id))
            .await?;
        let expected_version = order.version;
        Self::advance_order_allocation(&mut order, &lines, &reservations)?;
        tx.update_sales_order_status(&order, expected_version)
            .await?;
        let detail = serde_json::json!({
            "order_id": order.id,
            "line_id": reservation.source_line_id,
            "reservation_id": reservation.id,
            "reel_id": reservation.reel_id,
            "quantity": quantity.to_string(),
            "reason": reason,
            "status": reservation.status.as_code(),
            "order_status": order.status.as_code(),
        });
        Self::append_reservation_audit_and_outbox(
            &mut tx,
            tenant_id,
            "sales_order.reservation_released",
            reservation.id,
            detail,
            now,
            actor_user_id,
        )
        .await?;
        let response =
            serde_json::to_string(&reservation).map_err(|e| AppError::Storage(e.to_string()))?;
        tx.save_idempotency_response(tenant_id, &storage_key, &response)
            .await?;
        tx.commit().await?;
        Ok(reservation)
    }

    pub async fn list_order_reservations(
        &self,
        tenant_id: TenantId,
        order_id: DocumentId,
    ) -> Result<Vec<StockReservation>, AppError> {
        self.db
            .list_stock_reservations(tenant_id, Some(order_id))
            .await
    }

    /// 取消订单；保留已交付数量，并释放全部未履约预留。
    pub async fn cancel_order(
        &self,
        tenant_id: TenantId,
        order_id: DocumentId,
        expected_version: i64,
    ) -> Result<SalesOrder, AppError> {
        self.cancel_order_with_reason(tenant_id, order_id, expected_version, None)
            .await
    }

    pub async fn cancel_order_with_reason(
        &self,
        tenant_id: TenantId,
        order_id: DocumentId,
        expected_version: i64,
        reason: Option<String>,
    ) -> Result<SalesOrder, AppError> {
        self.cancel_order_with_actor(tenant_id, order_id, expected_version, reason, None)
            .await
    }

    /// 取消订单并记录操作人；释放预留的审计和盘号事件使用同一操作人。
    pub async fn cancel_order_with_actor(
        &self,
        tenant_id: TenantId,
        order_id: DocumentId,
        expected_version: i64,
        reason: Option<String>,
        actor_user_id: Option<UserId>,
    ) -> Result<SalesOrder, AppError> {
        self.finish_order(
            tenant_id,
            order_id,
            expected_version,
            reason,
            false,
            actor_user_id,
        )
        .await
    }

    /// 关闭订单；部分交付后必须填写原因，并释放剩余预留。
    pub async fn close_order_with_reason(
        &self,
        tenant_id: TenantId,
        order_id: DocumentId,
        expected_version: i64,
        reason: Option<String>,
    ) -> Result<SalesOrder, AppError> {
        self.close_order_with_actor(tenant_id, order_id, expected_version, reason, None)
            .await
    }

    /// 关闭订单并记录操作人；释放预留的审计和盘号事件使用同一操作人。
    pub async fn close_order_with_actor(
        &self,
        tenant_id: TenantId,
        order_id: DocumentId,
        expected_version: i64,
        reason: Option<String>,
        actor_user_id: Option<UserId>,
    ) -> Result<SalesOrder, AppError> {
        self.finish_order(
            tenant_id,
            order_id,
            expected_version,
            reason,
            true,
            actor_user_id,
        )
        .await
    }

    /// 交付一行：按交付方式过账，核销行数量，推进订单状态，形成应收。
    /// `idempotency_key` 以交付动作为单位。库存、订单和应收在同一个事务中提交。
    pub async fn deliver_line(
        &self,
        tenant_id: TenantId,
        order_id: DocumentId,
        line_id: DocumentId,
        mode: DeliveryMode,
        idempotency_key: &str,
    ) -> Result<(Decimal, Decimal), AppError> {
        self.deliver_line_with_actor(tenant_id, order_id, line_id, mode, idempotency_key, None)
            .await
    }

    /// 交付一行，并把操作人写入销售、库存和盘号事件审计。
    pub async fn deliver_line_with_actor(
        &self,
        tenant_id: TenantId,
        order_id: DocumentId,
        line_id: DocumentId,
        mode: DeliveryMode,
        idempotency_key: &str,
        actor_user_id: Option<UserId>,
    ) -> Result<(Decimal, Decimal), AppError> {
        if idempotency_key.trim().is_empty() {
            return Err(AppError::Validation("缺少幂等键".into()));
        }
        let request_hash = Self::delivery_request_hash(tenant_id, order_id, line_id, &mode)?;
        let mut tx = self.db.begin().await?;

        // 1. 交付级幂等：重放直接返回上次结果，不再次扣库存或形成应收。
        match tx
            .claim_idempotency(tenant_id, idempotency_key, &request_hash)
            .await?
        {
            IdempotencyClaim::Replay(json) => {
                return serde_json::from_str(&json)
                    .map_err(|e| AppError::Storage(format!("幂等结果无法解析：{e}")));
            }
            IdempotencyClaim::New => {}
        }

        // 2. 在同一事务内锁定订单并读取最新已交付数量。
        let (mut order, mut lines) = tx
            .find_sales_order_for_update(tenant_id, order_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("销售订单 {order_id}")))?;
        order.ensure_deliverable()?;
        if tx
            .get_warehouse(tenant_id, order.organization_id, order.warehouse_id)
            .await?
            .is_none()
        {
            return Err(AppError::Validation(format!(
                "仓库 {} 不存在或不属于当前账套/组织",
                order.warehouse_id
            )));
        }
        let line = lines
            .iter()
            .find(|l| l.id == line_id)
            .cloned()
            .ok_or_else(|| AppError::NotFound(format!("订单行 {line_id}")))?;
        let remaining = line.ordered_qty.value() - line.delivered_qty.value();
        let delivered_before = line.delivered_qty.value();
        let line_no = line.line_no;
        let unit_price = line.unit_price.value();
        if remaining <= Decimal::ZERO {
            return Err(AppError::Validation(format!(
                "订单行 {} 已交付完毕",
                line.line_no
            )));
        }
        // 交付会新增应收，统一与确认订单共用客户行锁。不能先读 credit_limit
        // 再决定是否加锁，否则额度启用的并发更新可能让交付绕过同一序列。
        let customer = tx
            .lock_partner_for_update(tenant_id, order.customer_id)
            .await?;
        let due_date = match customer {
            Some(customer) => {
                let due = OffsetDateTime::now_utc()
                    + time::Duration::days(customer.payment_term_days as i64);
                Some(due.date().to_string())
            }
            None => None,
        };

        // 先解析并校验唯一实际交付数量；预留核销和库存过账都使用这个值。
        let delivery_quantity =
            Self::resolve_delivery_quantity(&mut tx, &order, &line, &mode, remaining).await?;

        // 订单头已锁定，同一订单的交付流水行号可以安全递增。
        let ledger_line_no = tx.next_sales_issue_line_no(tenant_id, order.id).await?;
        let delivery_no = tx
            .next_document_number(tenant_id, "sales_delivery", "SD")
            .await?;

        // 3. 先核销且只核销本订单、本行、同库存维度的预留。自有预留重新变为可用后，
        //    库存方法才能把对应长度/数量出库；损耗仍需要额外的未预留可用量。
        let reservation_consumed = Self::consume_order_reservations(
            &mut tx,
            &order,
            &line,
            &mode,
            delivery_quantity,
            actor_user_id,
        )
        .await?;

        // 4. 业务校验通过后才允许库存过账；库存方法只使用当前事务，不自行提交。
        let (delivered_qty, loss_qty, cost_out, posted_reel) = match &mode {
            DeliveryMode::Cut {
                reel_id,
                planned,
                actual,
                loss,
                tolerance,
            } => {
                let result = self
                    .inventory
                    .cut_reel_in_transaction(
                        &mut tx,
                        crate::services::inventory::CutReelCommand {
                            tenant_id,
                            organization_id: order.organization_id,
                            reel_id: *reel_id,
                            planned_length_m: *planned,
                            actual_length_m: *actual,
                            loss_length_m: *loss,
                            tolerance_m: *tolerance,
                            issue_id: order.id,
                            idempotency_key: idempotency_key.to_string(),
                            actor_user_id,
                        },
                        Some(line.sku_id),
                        Some(order.warehouse_id),
                        Some(delivery_quantity),
                        ledger_line_no,
                    )
                    .await?;
                (
                    result.delivered_m,
                    result.loss_m,
                    result.cost_out,
                    Some(result.reel),
                )
            }
            DeliveryMode::WholeReel { reel_id } => {
                let result = self
                    .inventory
                    .issue_whole_reel_in_transaction(
                        &mut tx,
                        crate::services::inventory::IssueWholeReelCommand {
                            tenant_id,
                            organization_id: order.organization_id,
                            reel_id: *reel_id,
                            issue_id: order.id,
                            idempotency_key: idempotency_key.to_string(),
                            actor_user_id,
                        },
                        Some(line.sku_id),
                        Some(order.warehouse_id),
                        Some(delivery_quantity),
                        ledger_line_no,
                    )
                    .await?;
                (
                    result.delivered_m,
                    result.loss_m,
                    result.cost_out,
                    Some(result.reel),
                )
            }
            DeliveryMode::Quantity | DeliveryMode::QuantityRequested { .. } => {
                let result = self
                    .inventory
                    .issue_quantity_in_transaction(
                        &mut tx,
                        crate::services::inventory::IssueQuantityCommand {
                            tenant_id,
                            organization_id: order.organization_id,
                            warehouse_id: order.warehouse_id,
                            sku_id: line.sku_id,
                            quantity: delivery_quantity,
                            order_id: order.id,
                            idempotency_key: idempotency_key.to_string(),
                            actor_user_id,
                        },
                        Some(line.sku_id),
                        Some(order.warehouse_id),
                        Some(delivery_quantity),
                        ledger_line_no,
                    )
                    .await?;
                (result.quantity, Decimal::ZERO, Decimal::ZERO, None)
            }
        };

        if delivered_qty != delivery_quantity {
            return Err(AppError::Storage(format!(
                "库存过账数量 {delivered_qty} 与交付数量 {delivery_quantity} 不一致"
            )));
        }

        // 4. 核销行 + 推进订单状态 + 形成应收，任何失败都连同库存一起回滚。
        let mut all_delivered = true;
        for l in &mut lines {
            if l.id == line_id {
                l.delivered_qty =
                    Meters::new(l.delivered_qty.value() + delivered_qty, "delivered_qty")
                        .map_err(AppError::from)?;
            }
            if l.delivered_qty.value() < l.ordered_qty.value() {
                all_delivered = false;
            }
        }
        let expected_version = order.version;
        order.advance_on_deliver(all_delivered)?;

        // 按累计应收差额确认本次金额，避免逐次四舍五入造成分笔合计与行总额不一致。
        let delivered_after = lines
            .iter()
            .find(|l| l.id == line_id)
            .unwrap()
            .delivered_qty
            .value();
        let amount = Money::rounded(delivered_after * unit_price)
            - Money::rounded(delivered_before * unit_price);
        tx.update_sales_order_line_delivered(tenant_id, line_id, delivered_after)
            .await?;
        tx.update_sales_order_status(&order, expected_version)
            .await?;
        // 同一行可分次交付，流水行号保证每次应收单号唯一。
        let mut receivable_document_id = None;
        if amount.value() > Decimal::ZERO {
            let receivable = FinanceDocument {
                id: new_id(),
                tenant_id,
                organization_id: order.organization_id,
                document_no: format!(
                    "AR-{}-{}-{}",
                    order.document_no.trim_start_matches("SO-"),
                    line_no,
                    ledger_line_no
                ),
                direction: FinanceDirection::Receivable,
                partner_id: Some(order.customer_id),
                source_document_type: "sales_order".into(),
                source_document_id: order.id,
                amount,
                settled_amount: Money::ZERO,
                status: FinanceStatus::Open,
                due_date,
                version: 1,
            };
            tx.insert_finance_document(&receivable).await?;
            receivable_document_id = Some(receivable.id);
        }

        // 交付明细与库存/应收同事务落库：退货以后只能引用这里保存的真实快照。
        let consumed_qty = delivered_qty + loss_qty;
        let loss_cost = if consumed_qty.is_zero() {
            Money::ZERO
        } else {
            Money::rounded(cost_out * loss_qty / consumed_qty)
        };
        let delivered_cost = Money::new(cost_out - loss_cost.value(), "delivered_cost")?;
        let unit_cost = Money::rounded(delivered_cost.value() / delivered_qty);
        let delivery_id = new_id();
        let now = OffsetDateTime::now_utc();
        let delivery = SalesDelivery {
            id: delivery_id,
            tenant_id,
            organization_id: order.organization_id,
            sales_order_id: order.id,
            document_no: delivery_no,
            customer_id: order.customer_id,
            warehouse_id: order.warehouse_id,
            delivered_at: now
                .format(&time::format_description::well_known::Rfc3339)
                .map_err(|e| AppError::Validation(e.to_string()))?,
            idempotency_key: idempotency_key.to_string(),
            version: 1,
        };
        let delivery_line = SalesDeliveryLine {
            id: new_id(),
            tenant_id,
            delivery_id,
            sales_order_id: order.id,
            sales_order_line_id: line.id,
            line_no: 1,
            sku_id: line.sku_id,
            warehouse_id: order.warehouse_id,
            reel_id: posted_reel.as_ref().map(|reel| reel.id),
            lot_code: posted_reel.as_ref().and_then(|reel| reel.lot_code.clone()),
            delivered_qty: Meters::positive(delivered_qty, "delivered_qty")?,
            loss_qty: Meters::new(loss_qty, "loss_qty")?,
            unit_cost,
            cost_amount: delivered_cost,
            unit_price: Money::new(unit_price, "unit_price")?,
            sales_amount: amount,
            quality_status: posted_reel
                .as_ref()
                .map(|reel| reel.quality_status.as_code().to_string())
                .unwrap_or_else(|| QualityStatus::Released.as_code().to_string()),
            source_ledger_line_no: ledger_line_no,
            receivable_document_id,
            returned_qty: Meters::ZERO,
            returned_cost: Money::ZERO,
            returned_credit: Money::ZERO,
        };
        tx.insert_sales_delivery(&delivery, std::slice::from_ref(&delivery_line))
            .await?;

        tx.append_audit(&AuditEvent {
            id: new_id(),
            tenant_id,
            actor_user_id,
            action: "sales_order.delivered".into(),
            target_type: "sales_order".into(),
            target_id: order.id,
            detail: serde_json::json!({
                "line": line_no,
                "delivered": delivered_qty.to_string(),
                "reservation_consumed": reservation_consumed.to_string(),
                "amount": amount.to_string(),
                "delivery_id": delivery.id,
                "delivery_line_id": delivery_line.id,
                "cost": delivered_cost.to_string(),
                "order_status": order.status.as_code(),
            }),
            occurred_at: OffsetDateTime::now_utc(),
        })
        .await?;
        let outbox_payload = serde_json::json!({
            "order_id": order.id,
            "line_id": line.id,
            "delivered": delivered_qty.to_string(),
            "reservation_consumed": reservation_consumed.to_string(),
            "amount": amount.to_string(),
            "delivery_id": delivery.id,
            "delivery_line_id": delivery_line.id,
            "cost": delivered_cost.to_string(),
            "status": order.status.as_code(),
        });
        tx.append_outbox(&OutboxEvent {
            id: new_id(),
            tenant_id,
            event_type: "sales_order.delivered".into(),
            payload: outbox_payload,
            created_at: OffsetDateTime::now_utc(),
        })
        .await?;
        let response = (delivered_qty, amount.value());
        tx.save_idempotency_response(
            tenant_id,
            idempotency_key,
            &serde_json::to_string(&response).map_err(|e| AppError::Storage(e.to_string()))?,
        )
        .await?;
        tx.commit().await?;

        Ok(response)
    }

    pub async fn list_orders(
        &self,
        tenant_id: TenantId,
    ) -> Result<Vec<(SalesOrder, Vec<SalesOrderLine>)>, AppError> {
        self.db.list_sales_orders(tenant_id).await
    }

    /// 读取真实交付明细（含累计已退数量/成本/贷项）。
    pub async fn list_deliveries(
        &self,
        tenant_id: TenantId,
        sales_order_id: Option<DocumentId>,
    ) -> Result<Vec<(SalesDelivery, Vec<SalesDeliveryLine>)>, AppError> {
        self.db
            .list_sales_deliveries(tenant_id, sales_order_id)
            .await
    }

    /// 新建销售退货草稿。所有库存维度和原成本/成交价均从原交付快照派生。
    pub async fn create_return(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        customer_id: PartnerId,
        warehouse_id: WarehouseId,
        lines: Vec<NewSalesReturnLine>,
        note: Option<String>,
    ) -> Result<(SalesReturn, Vec<SalesReturnLine>), AppError> {
        if lines.is_empty() {
            return Err(AppError::Validation("销售退货至少要有一行".into()));
        }
        let customer = self
            .db
            .find_partner(tenant_id, customer_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("客户 {customer_id}")))?;
        if customer.status != PartnerStatus::Active {
            return Err(AppError::Validation("客户已冻结，不能新建销售退货".into()));
        }

        let mut tx = self.db.begin().await?;
        if tx
            .get_warehouse(tenant_id, organization_id, warehouse_id)
            .await?
            .is_none()
        {
            return Err(AppError::Validation(format!(
                "仓库 {warehouse_id} 不存在或不属于当前账套/组织"
            )));
        }
        let document_no = tx
            .next_document_number(tenant_id, "sales_return", "SR")
            .await?;
        let returned = SalesReturn {
            id: new_id(),
            tenant_id,
            organization_id,
            document_no,
            customer_id,
            warehouse_id,
            document_date: OffsetDateTime::now_utc().date().to_string(),
            status: SalesReturnStatus::Draft,
            note,
            version: 1,
            posted_at: None,
            rejected_at: None,
            cancelled_at: None,
        };
        let mut seen = HashSet::new();
        let mut return_lines = Vec::with_capacity(lines.len());
        for (index, input) in lines.into_iter().enumerate() {
            let return_qty = Meters::positive(input.return_qty, "return_qty")?;
            let reason = input.reason.trim().to_string();
            if reason.is_empty() {
                return Err(AppError::Validation("退货原因不能为空".into()));
            }
            if !seen.insert(input.delivery_line_id) {
                return Err(AppError::Validation(format!(
                    "原交付行 {} 在同一退货单中重复",
                    input.delivery_line_id
                )));
            }
            let delivery_line = tx
                .lock_sales_delivery_line(
                    tenant_id,
                    organization_id,
                    warehouse_id,
                    input.delivery_line_id,
                )
                .await?
                .ok_or_else(|| {
                    AppError::NotFound(format!(
                        "原交付行 {} 不存在或不属于当前租户/组织/仓库",
                        input.delivery_line_id
                    ))
                })?;
            let delivery = tx
                .find_sales_delivery_for_update(tenant_id, delivery_line.delivery_id)
                .await?
                .ok_or_else(|| AppError::NotFound("原交付单不存在".into()))?;
            if delivery.tenant_id != tenant_id
                || delivery.organization_id != organization_id
                || delivery.customer_id != customer_id
                || delivery.warehouse_id != warehouse_id
                || delivery_line.tenant_id != tenant_id
                || delivery_line.delivery_id != delivery.id
                || delivery_line.sales_order_id != delivery.sales_order_id
                || delivery_line.warehouse_id != warehouse_id
            {
                return Err(AppError::Validation("原交付归属与退货单不一致".into()));
            }
            if return_qty.value() > delivery_line.remaining_returnable() {
                return Err(AppError::Validation(format!(
                    "原交付行 {} 剩余可退数量为 {}，本次退货 {}",
                    delivery_line.id,
                    delivery_line.remaining_returnable(),
                    return_qty
                )));
            }
            return_lines.push(SalesReturnLine {
                id: new_id(),
                tenant_id,
                sales_return_id: returned.id,
                line_no: (index + 1) as i32,
                delivery_line_id: delivery_line.id,
                sales_order_id: delivery_line.sales_order_id,
                sales_order_line_id: delivery_line.sales_order_line_id,
                sku_id: delivery_line.sku_id,
                warehouse_id: delivery_line.warehouse_id,
                reel_id: delivery_line.reel_id,
                return_qty,
                original_unit_cost: delivery_line.unit_cost,
                cost_amount: Money::ZERO,
                original_unit_price: delivery_line.unit_price,
                credit_amount: Money::ZERO,
                reason,
                returned_reel_id: None,
                ledger_entry_id: None,
            });
        }
        tx.insert_sales_return(&returned, &return_lines).await?;
        let detail = serde_json::json!({
            "return_id": returned.id,
            "document_no": returned.document_no,
            "customer_id": returned.customer_id,
            "warehouse_id": returned.warehouse_id,
            "line_count": return_lines.len(),
            "status": returned.status.as_code(),
        });
        Self::append_return_audit_and_outbox(
            &mut tx,
            tenant_id,
            "sales_return.created",
            returned.id,
            detail,
            None,
        )
        .await?;
        tx.commit().await?;
        Ok((returned, return_lines))
    }

    pub async fn list_returns(
        &self,
        tenant_id: TenantId,
    ) -> Result<Vec<(SalesReturn, Vec<SalesReturnLine>)>, AppError> {
        self.db.list_sales_returns(tenant_id).await
    }

    pub async fn approve_return(
        &self,
        tenant_id: TenantId,
        return_id: DocumentId,
        expected_version: i64,
    ) -> Result<SalesReturn, AppError> {
        self.approve_return_with_actor(tenant_id, return_id, expected_version, None)
            .await
    }

    pub async fn approve_return_with_actor(
        &self,
        tenant_id: TenantId,
        return_id: DocumentId,
        expected_version: i64,
        actor_user_id: Option<UserId>,
    ) -> Result<SalesReturn, AppError> {
        let mut tx = self.db.begin().await?;
        let (mut returned, lines) = tx
            .find_sales_return_for_update(tenant_id, return_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("销售退货 {return_id}")))?;
        Self::ensure_return_version(&returned, expected_version)?;
        returned.approve()?;
        tx.update_sales_return_status(&returned, expected_version)
            .await?;
        let detail = serde_json::json!({
            "return_id": returned.id,
            "line_count": lines.len(),
            "status": returned.status.as_code(),
        });
        Self::append_return_audit_and_outbox(
            &mut tx,
            tenant_id,
            "sales_return.approved",
            returned.id,
            detail,
            actor_user_id,
        )
        .await?;
        tx.commit().await?;
        Ok(returned)
    }

    pub async fn reject_return(
        &self,
        tenant_id: TenantId,
        return_id: DocumentId,
        expected_version: i64,
        reason: String,
    ) -> Result<SalesReturn, AppError> {
        self.reject_return_with_actor(tenant_id, return_id, expected_version, reason, None)
            .await
    }

    pub async fn reject_return_with_actor(
        &self,
        tenant_id: TenantId,
        return_id: DocumentId,
        expected_version: i64,
        reason: String,
        actor_user_id: Option<UserId>,
    ) -> Result<SalesReturn, AppError> {
        let reason = reason.trim().to_string();
        if reason.is_empty() {
            return Err(AppError::Validation("拒收原因不能为空".into()));
        }
        let mut tx = self.db.begin().await?;
        let (mut returned, lines) = tx
            .find_sales_return_for_update(tenant_id, return_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("销售退货 {return_id}")))?;
        Self::ensure_return_version(&returned, expected_version)?;
        let now = Self::now_rfc3339()?;
        returned.reject(now)?;
        tx.update_sales_return_status(&returned, expected_version)
            .await?;
        let detail = serde_json::json!({
            "return_id": returned.id,
            "line_count": lines.len(),
            "reason": reason,
            "status": returned.status.as_code(),
        });
        Self::append_return_audit_and_outbox(
            &mut tx,
            tenant_id,
            "sales_return.rejected",
            returned.id,
            detail,
            actor_user_id,
        )
        .await?;
        tx.commit().await?;
        Ok(returned)
    }

    pub async fn cancel_return(
        &self,
        tenant_id: TenantId,
        return_id: DocumentId,
        expected_version: i64,
        reason: Option<String>,
    ) -> Result<SalesReturn, AppError> {
        self.cancel_return_with_actor(tenant_id, return_id, expected_version, reason, None)
            .await
    }

    pub async fn cancel_return_with_actor(
        &self,
        tenant_id: TenantId,
        return_id: DocumentId,
        expected_version: i64,
        reason: Option<String>,
        actor_user_id: Option<UserId>,
    ) -> Result<SalesReturn, AppError> {
        let mut tx = self.db.begin().await?;
        let (mut returned, lines) = tx
            .find_sales_return_for_update(tenant_id, return_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("销售退货 {return_id}")))?;
        Self::ensure_return_version(&returned, expected_version)?;
        let now = Self::now_rfc3339()?;
        returned.cancel(now)?;
        tx.update_sales_return_status(&returned, expected_version)
            .await?;
        let detail = serde_json::json!({
            "return_id": returned.id,
            "line_count": lines.len(),
            "reason": reason,
            "status": returned.status.as_code(),
        });
        Self::append_return_audit_and_outbox(
            &mut tx,
            tenant_id,
            "sales_return.cancelled",
            returned.id,
            detail,
            actor_user_id,
        )
        .await?;
        tx.commit().await?;
        Ok(returned)
    }

    /// 过账销售退货：待检入库、恢复原出库成本、AR 贷项、审计和幂等响应同事务提交。
    pub async fn post_return(
        &self,
        tenant_id: TenantId,
        return_id: DocumentId,
        expected_version: i64,
        idempotency_key: &str,
    ) -> Result<SalesReturn, AppError> {
        self.post_return_with_actor(
            tenant_id,
            return_id,
            expected_version,
            idempotency_key,
            None,
        )
        .await
    }

    pub async fn post_return_with_actor(
        &self,
        tenant_id: TenantId,
        return_id: DocumentId,
        expected_version: i64,
        idempotency_key: &str,
        actor_user_id: Option<UserId>,
    ) -> Result<SalesReturn, AppError> {
        if idempotency_key.trim().is_empty() {
            return Err(AppError::Validation("缺少幂等键".into()));
        }
        let request_hash =
            Self::sales_return_post_request_hash(tenant_id, return_id, expected_version)?;
        let storage_key = Self::sales_return_post_idempotency_key(idempotency_key);
        let mut tx = self.db.begin().await?;
        match tx
            .claim_idempotency(tenant_id, &storage_key, &request_hash)
            .await?
        {
            IdempotencyClaim::Replay(json) => {
                return serde_json::from_str(&json)
                    .map_err(|e| AppError::Storage(format!("幂等结果无法解析：{e}")));
            }
            IdempotencyClaim::New => {}
        }

        let (mut returned, lines) = tx
            .find_sales_return_for_update(tenant_id, return_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("销售退货 {return_id}")))?;
        Self::ensure_return_version(&returned, expected_version)?;
        if returned.status != SalesReturnStatus::Approved {
            return Err(AppError::Validation(format!(
                "销售退货 {} 当前状态不能过账（{}）",
                returned.document_no,
                returned.status.as_code()
            )));
        }
        if tx
            .get_warehouse(tenant_id, returned.organization_id, returned.warehouse_id)
            .await?
            .is_none()
        {
            return Err(AppError::Validation(
                "退货仓库不存在或不属于当前账套/组织".into(),
            ));
        }
        if tx
            .lock_partner_for_update(tenant_id, returned.customer_id)
            .await?
            .is_none()
        {
            return Err(AppError::NotFound("退货客户不存在".into()));
        }

        // 先按固定顺序锁住全部原交付行，再完成超退/归属/快照预检，避免死锁和部分写入。
        let mut locked_lines = HashMap::new();
        let mut lock_order: Vec<_> = lines.iter().map(|line| line.delivery_line_id).collect();
        lock_order.sort_unstable();
        for delivery_line_id in lock_order {
            let delivery_line = tx
                .lock_sales_delivery_line(
                    tenant_id,
                    returned.organization_id,
                    returned.warehouse_id,
                    delivery_line_id,
                )
                .await?
                .ok_or_else(|| AppError::NotFound(format!("原交付行 {delivery_line_id}")))?;
            let delivery = tx
                .find_sales_delivery_for_update(tenant_id, delivery_line.delivery_id)
                .await?
                .ok_or_else(|| AppError::NotFound("原交付单不存在".into()))?;
            if delivery.tenant_id != tenant_id
                || delivery.organization_id != returned.organization_id
                || delivery.customer_id != returned.customer_id
                || delivery.warehouse_id != returned.warehouse_id
                || delivery_line.tenant_id != tenant_id
                || delivery_line.delivery_id != delivery.id
                || delivery_line.sales_order_id != delivery.sales_order_id
                || delivery_line.warehouse_id != returned.warehouse_id
            {
                return Err(AppError::Validation("原交付归属与退货单不一致".into()));
            }
            locked_lines.insert(delivery_line_id, delivery_line);
        }

        let now = OffsetDateTime::now_utc();
        let now_text = Self::now_rfc3339()?;
        let mut plans = Vec::with_capacity(lines.len());
        for line in &lines {
            let mut delivery = locked_lines
                .get(&line.delivery_line_id)
                .cloned()
                .ok_or_else(|| AppError::NotFound("原交付行不存在".into()))?;
            if line.tenant_id != tenant_id
                || line.sales_return_id != returned.id
                || line.sales_order_id != delivery.sales_order_id
                || line.sales_order_line_id != delivery.sales_order_line_id
                || line.sku_id != delivery.sku_id
                || line.warehouse_id != delivery.warehouse_id
                || line.reel_id != delivery.reel_id
                || line.original_unit_cost != delivery.unit_cost
                || line.original_unit_price != delivery.unit_price
            {
                return Err(AppError::Validation("退货行与原交付快照不一致".into()));
            }
            if line.return_qty.value() > delivery.remaining_returnable() {
                return Err(AppError::Validation(format!(
                    "原交付行 {} 剩余可退数量为 {}，本次退货 {}",
                    delivery.id,
                    delivery.remaining_returnable(),
                    line.return_qty
                )));
            }
            let old_returned_qty = delivery.returned_qty.value();
            let old_returned_cost = delivery.returned_cost;
            let old_returned_credit = delivery.returned_credit;
            let returned_after = old_returned_qty + line.return_qty.value();
            let target_cost = Money::rounded(
                delivery.cost_amount.value() * returned_after / delivery.delivered_qty.value(),
            );
            let target_credit = Money::rounded(
                delivery.sales_amount.value() * returned_after / delivery.delivered_qty.value(),
            );
            let mut return_line = line.clone();
            return_line.cost_amount = Money::new(
                target_cost.value() - old_returned_cost.value(),
                "cost_amount",
            )?;
            return_line.credit_amount = Money::new(
                target_credit.value() - old_returned_credit.value(),
                "credit_amount",
            )?;
            delivery.returned_qty = Meters::new(returned_after, "returned_qty")?;
            delivery.returned_cost = target_cost;
            delivery.returned_credit = target_credit;
            plans.push((
                return_line,
                delivery,
                old_returned_qty,
                old_returned_cost,
                old_returned_credit,
            ));
        }

        // 原应收也按固定顺序加锁，既验证贷项归属，也与收付款/信用检查串行。
        let mut receivable_ids: Vec<_> = plans
            .iter()
            .filter_map(|(_, delivery, _, _, _)| delivery.receivable_document_id)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        receivable_ids.sort_unstable();
        for receivable_id in receivable_ids {
            let delivery = plans
                .iter()
                .find(|(_, delivery, _, _, _)| {
                    delivery.receivable_document_id == Some(receivable_id)
                })
                .map(|(_, delivery, _, _, _)| delivery)
                .ok_or_else(|| AppError::Storage("原应收映射缺失".into()))?;
            let receivable = tx
                .find_finance_document_for_update(
                    tenant_id,
                    returned.organization_id,
                    receivable_id,
                )
                .await?
                .ok_or_else(|| AppError::NotFound(format!("原应收单 {receivable_id}")))?;
            if receivable.direction != FinanceDirection::Receivable
                || receivable.partner_id != Some(returned.customer_id)
                || receivable.source_document_id != delivery.sales_order_id
                || receivable.amount != delivery.sales_amount
                || receivable.status == FinanceStatus::Void
            {
                return Err(AppError::Validation(
                    "原应收单与交付快照不一致或已作废".into(),
                ));
            }
        }

        let mut total_cost = Money::ZERO;
        let mut total_credit = Money::ZERO;
        let mut total_qty = Decimal::ZERO;
        for (line, delivery, old_qty, old_cost, old_credit) in plans {
            let (returned_reel_id, ledger_entry_id) = self
                .receive_sales_return_line_in_transaction(
                    &mut tx,
                    &returned,
                    &line,
                    &delivery,
                    actor_user_id,
                    now,
                )
                .await?;
            tx.update_sales_delivery_line_returned(&delivery, old_qty, old_cost, old_credit)
                .await?;
            tx.set_sales_return_line_posting(
                tenant_id,
                line.id,
                line.cost_amount,
                line.credit_amount,
                returned_reel_id,
                ledger_entry_id,
            )
            .await?;
            if line.credit_amount.value() > Decimal::ZERO {
                let original_receivable_id = delivery
                    .receivable_document_id
                    .ok_or_else(|| AppError::Storage("有成交金额的交付缺少原应收单".into()))?;
                let credit = SalesReturnCredit {
                    id: new_id(),
                    tenant_id,
                    organization_id: returned.organization_id,
                    sales_return_id: returned.id,
                    sales_return_line_id: line.id,
                    original_receivable_id,
                    customer_id: returned.customer_id,
                    document_no: format!("CM-{}-{}", returned.document_no, line.line_no),
                    amount: line.credit_amount,
                    original_unit_price: line.original_unit_price,
                    status: "issued".into(),
                    created_at: now_text.clone(),
                };
                tx.insert_sales_return_credit(&credit).await?;
            }
            total_qty += line.return_qty.value();
            total_cost = total_cost + line.cost_amount;
            total_credit = total_credit + line.credit_amount;
        }

        returned.post(now_text.clone())?;
        tx.update_sales_return_status(&returned, expected_version)
            .await?;
        let detail = serde_json::json!({
            "return_id": returned.id,
            "document_no": returned.document_no,
            "line_count": lines.len(),
            "returned_qty": total_qty.to_string(),
            "restored_cost": total_cost.to_string(),
            "credit_amount": total_credit.to_string(),
            "inventory_quality_status": QualityStatus::Pending.as_code(),
            "status": returned.status.as_code(),
        });
        Self::append_return_audit_and_outbox(
            &mut tx,
            tenant_id,
            "sales_return.posted",
            returned.id,
            detail,
            actor_user_id,
        )
        .await?;
        let response =
            serde_json::to_string(&returned).map_err(|e| AppError::Storage(e.to_string()))?;
        tx.save_idempotency_response(tenant_id, &storage_key, &response)
            .await?;
        tx.commit().await?;
        Ok(returned)
    }

    /// 销售退货专用待检入库。盘号商品创建明确子盘，非盘号商品进入原 pending 桶。
    /// 两者都只增加 on_hand + blocked，绝不增加可用库存。
    async fn receive_sales_return_line_in_transaction(
        &self,
        tx: &mut Box<dyn Transaction>,
        returned: &SalesReturn,
        line: &SalesReturnLine,
        delivery: &SalesDeliveryLine,
        actor_user_id: Option<UserId>,
        now: OffsetDateTime,
    ) -> Result<(Option<ReelId>, DocumentId), AppError> {
        let sku = tx
            .lock_sku_for_update(returned.tenant_id, line.sku_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("商品 {}", line.sku_id)))?;
        if sku.reel_tracked != line.reel_id.is_some() {
            return Err(AppError::Validation(
                "退货商品盘号管理方式与原交付不一致".into(),
            ));
        }
        let quantity = line.return_qty.value();
        let mut returned_reel_id = None;
        let key = if let Some(original_reel_id) = line.reel_id {
            let original = tx
                .lock_reel(returned.tenant_id, original_reel_id)
                .await?
                .ok_or_else(|| AppError::NotFound(format!("原盘号 {original_reel_id}")))?;
            if original.sku_id != line.sku_id || original.tenant_id != returned.tenant_id {
                return Err(AppError::Validation("原盘号 SKU/租户与交付不一致".into()));
            }
            if original.status == ReelStatus::Scrapped {
                return Err(AppError::Validation("已报废原盘不能接收退货子盘".into()));
            }
            let mut child = CableReel::receive(NewReel {
                tenant_id: returned.tenant_id,
                sku_id: line.sku_id,
                warehouse_id: returned.warehouse_id,
                location_id: None,
                reel_code: format!(
                    "{}-RTN-{}-{}",
                    original.reel_code.chars().take(40).collect::<String>(),
                    line.id.simple(),
                    line.line_no
                ),
                lot_code: delivery.lot_code.clone(),
                length: line.return_qty,
                cost_value: line.cost_amount,
                quality_status: QualityStatus::Pending,
            })?;
            child.parent_reel_id = Some(original.id);
            child.check_invariants()?;
            tx.insert_reel(&child).await?;
            returned_reel_id = Some(child.id);
            BalanceKey {
                tenant_id: returned.tenant_id,
                organization_id: returned.organization_id,
                warehouse_id: returned.warehouse_id,
                location_id: child.location_id,
                sku_id: line.sku_id,
                reel_id: Some(child.id),
                lot_code: child.lot_code.clone(),
                quality_status: QualityStatus::Pending.as_code().into(),
            }
        } else {
            BalanceKey {
                tenant_id: returned.tenant_id,
                organization_id: returned.organization_id,
                warehouse_id: returned.warehouse_id,
                location_id: None,
                sku_id: line.sku_id,
                reel_id: None,
                lot_code: delivery.lot_code.clone(),
                quality_status: QualityStatus::Pending.as_code().into(),
            }
        };

        let mut balance = match tx.lock_balance(&key).await? {
            Some(balance) => balance,
            None => InventoryBalance::empty(key.clone()),
        };
        balance.apply(quantity)?;
        balance.blocked += quantity;
        balance.check()?;
        tx.save_balance(&balance).await?;

        let ledger_entry = LedgerEntry {
            id: new_id(),
            key,
            source: SourceRef {
                doc_type: SourceDocumentType::StockAdjustment,
                doc_id: returned.id,
            },
            line_no: line.line_no,
            kind: MovementKind::StockAdjustment,
            quantity_delta: quantity,
            base_unit_code: sku.base_unit_code,
            cost_delta: line.cost_amount,
            blocked_delta: quantity,
            correlation_id: line.id,
            effective_at: now,
        };
        tx.append_ledger(&ledger_entry).await?;

        if let Some(reel_id) = returned_reel_id {
            tx.append_reel_event(&ReelEvent {
                id: new_id(),
                tenant_id: returned.tenant_id,
                reel_id,
                event_type: "sales_return_received_pending".into(),
                source_document_type: "sales_return".into(),
                source_document_id: returned.id,
                length_delta_m: quantity,
                loss_length_m: Decimal::ZERO,
                reservation_id: None,
                reservation_delta_m: Decimal::ZERO,
                blocked_delta_m: quantity,
                from_warehouse_id: None,
                to_warehouse_id: None,
                from_location_id: None,
                to_location_id: None,
                reason: Some(line.reason.clone()),
                actor_user_id,
                occurred_at: now,
            })
            .await?;
        }
        Ok((returned_reel_id, ledger_entry.id))
    }

    async fn finish_order(
        &self,
        tenant_id: TenantId,
        order_id: DocumentId,
        expected_version: i64,
        reason: Option<String>,
        close: bool,
        actor_user_id: Option<UserId>,
    ) -> Result<SalesOrder, AppError> {
        let reason = reason
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        let mut tx = self.db.begin().await?;
        let (mut order, lines) = tx
            .find_sales_order_for_update(tenant_id, order_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("销售订单 {order_id}")))?;
        let delivered_qty: Decimal = lines.iter().map(|line| line.delivered_qty.value()).sum();
        let mut transitioned = order.clone();
        if close {
            if delivered_qty > Decimal::ZERO && reason.is_none() {
                return Err(AppError::Validation(
                    "部分交付后关闭订单必须填写原因".into(),
                ));
            }
            transitioned.close()?;
        } else {
            transitioned.cancel()?;
        }

        let reservations = tx
            .list_stock_reservations_in_transaction(tenant_id, Some(order.id))
            .await?;
        let now = OffsetDateTime::now_utc();
        let mut released_qty = Decimal::ZERO;
        let mut released_count = 0;
        for candidate in reservations
            .iter()
            .filter(|value| value.source_document_id == order.id)
        {
            if candidate.status != ReservationStatus::Active {
                continue;
            }
            let mut reservation =
                Self::lock_own_reservation(&mut tx, tenant_id, order.id, &lines, candidate.id)
                    .await?;
            if reservation.status != ReservationStatus::Active {
                continue;
            }
            let quantity = reservation.remaining();
            if quantity.is_zero() {
                continue;
            }
            let line = reservation_line(&lines, &reservation)?;
            let target = ReservationStockTarget {
                order: &order,
                line,
                reel_id: reservation.reel_id,
            };
            let expected_reservation_version = reservation.version;
            reservation.release(quantity)?;
            Self::apply_reservation_stock_delta(
                &mut tx,
                &target,
                -quantity,
                &reservation,
                "stock_reservation_released",
                now,
                actor_user_id,
            )
            .await?;
            tx.update_stock_reservation(&reservation, expected_reservation_version)
                .await?;
            released_qty += quantity;
            released_count += 1;
        }

        order = transitioned;
        tx.update_sales_order_status(&order, expected_version)
            .await?;
        let action = if close {
            "sales_order.closed"
        } else {
            "sales_order.cancelled"
        };
        let detail = serde_json::json!({
            "order_id": order.id,
            "reason": reason,
            "released_reservation_count": released_count,
            "released_quantity": released_qty.to_string(),
            "delivered_quantity": delivered_qty.to_string(),
            "status": order.status.as_code(),
        });
        Self::append_reservation_audit_and_outbox(
            &mut tx,
            tenant_id,
            action,
            order.id,
            detail,
            now,
            actor_user_id,
        )
        .await?;
        tx.commit().await?;
        Ok(order)
    }

    async fn resolve_delivery_quantity(
        tx: &mut Box<dyn Transaction>,
        order: &SalesOrder,
        line: &SalesOrderLine,
        mode: &DeliveryMode,
        remaining: Decimal,
    ) -> Result<Decimal, AppError> {
        let quantity = match mode {
            DeliveryMode::Cut { actual, .. } => {
                if *actual <= Decimal::ZERO {
                    return Err(AppError::Validation("实际交付长度必须大于 0".into()));
                }
                *actual
            }
            DeliveryMode::WholeReel { reel_id } => {
                let reel = tx
                    .lock_reel(order.tenant_id, *reel_id)
                    .await?
                    .ok_or_else(|| AppError::NotFound(format!("盘号 {reel_id}")))?;
                Self::validate_reservation_reel(&reel, order, line)?;
                reel.remaining_length.value()
            }
            DeliveryMode::Quantity => remaining,
            DeliveryMode::QuantityRequested { requested } => {
                Meters::positive(*requested, "requested_quantity")?.value()
            }
        };
        if quantity <= Decimal::ZERO {
            return Err(AppError::Validation("交付数量必须大于 0".into()));
        }
        if quantity > remaining {
            return Err(AppError::Validation(format!(
                "交付数量 {quantity} 超过订单行剩余可出库数量 {remaining}"
            )));
        }
        Ok(quantity)
    }

    async fn consume_order_reservations(
        tx: &mut Box<dyn Transaction>,
        order: &SalesOrder,
        line: &SalesOrderLine,
        mode: &DeliveryMode,
        delivery_quantity: Decimal,
        actor_user_id: Option<UserId>,
    ) -> Result<Decimal, AppError> {
        let reel_id = match mode {
            DeliveryMode::Cut { reel_id, .. } | DeliveryMode::WholeReel { reel_id } => {
                Some(*reel_id)
            }
            DeliveryMode::Quantity | DeliveryMode::QuantityRequested { .. } => None,
        };

        let reservations = tx
            .list_stock_reservations_in_transaction(order.tenant_id, Some(order.id))
            .await?;
        let mut left_to_consume = delivery_quantity;
        let mut consumed = Decimal::ZERO;
        let now = OffsetDateTime::now_utc();
        for candidate in reservations {
            if candidate.status != ReservationStatus::Active
                || candidate.source_document_id != order.id
                || candidate.source_line_id != line.id
                || candidate.sku_id != line.sku_id
                || candidate.warehouse_id != order.warehouse_id
                || candidate.reel_id != reel_id
            {
                continue;
            }
            let mut reservation = Self::lock_own_reservation(
                tx,
                order.tenant_id,
                order.id,
                std::slice::from_ref(line),
                candidate.id,
            )
            .await?;
            if reservation.status != ReservationStatus::Active
                || reservation.source_document_id != order.id
                || reservation.source_line_id != line.id
                || reservation.sku_id != line.sku_id
                || reservation.warehouse_id != order.warehouse_id
                || reservation.reel_id != reel_id
            {
                continue;
            }
            let quantity = left_to_consume.min(reservation.remaining());
            if quantity.is_zero() {
                continue;
            }
            let target = ReservationStockTarget {
                order,
                line,
                reel_id,
            };
            let expected_reservation_version = reservation.version;
            reservation.consume(quantity)?;
            Self::apply_reservation_stock_delta(
                tx,
                &target,
                -quantity,
                &reservation,
                "stock_reservation_fulfilled",
                now,
                actor_user_id,
            )
            .await?;
            tx.update_stock_reservation(&reservation, expected_reservation_version)
                .await?;
            left_to_consume -= quantity;
            consumed += quantity;
            if left_to_consume.is_zero() {
                break;
            }
        }
        Ok(consumed)
    }

    async fn lock_own_reservation(
        tx: &mut Box<dyn Transaction>,
        tenant_id: TenantId,
        order_id: DocumentId,
        lines: &[SalesOrderLine],
        reservation_id: DocumentId,
    ) -> Result<StockReservation, AppError> {
        let reservation = tx
            .find_stock_reservation_for_update(tenant_id, reservation_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("预留 {reservation_id}")))?;
        if reservation.source_document_id != order_id
            || !lines
                .iter()
                .any(|line| line.id == reservation.source_line_id)
        {
            return Err(AppError::Validation(format!(
                "预留 {reservation_id} 不属于销售订单 {order_id}"
            )));
        }
        Ok(reservation)
    }

    #[allow(clippy::too_many_arguments)]
    async fn apply_reservation_stock_delta(
        tx: &mut Box<dyn Transaction>,
        target: &ReservationStockTarget<'_>,
        delta: Decimal,
        reservation: &StockReservation,
        event_type: &str,
        now: OffsetDateTime,
        actor_user_id: Option<UserId>,
    ) -> Result<(), AppError> {
        if delta.is_zero()
            || reservation.tenant_id != target.order.tenant_id
            || reservation.organization_id != target.order.organization_id
            || reservation.source_document_id != target.order.id
            || reservation.source_line_id != target.line.id
            || reservation.sku_id != target.line.sku_id
            || reservation.warehouse_id != target.order.warehouse_id
            || reservation.reel_id != target.reel_id
        {
            return Err(AppError::Validation("预留与订单行或库存维度不一致".into()));
        }

        if let Some(reel_id) = target.reel_id {
            let mut reel = tx
                .lock_reel(target.order.tenant_id, reel_id)
                .await?
                .ok_or_else(|| AppError::NotFound(format!("盘号 {reel_id}")))?;
            Self::validate_reservation_reel(&reel, target.order, target.line)?;
            let quantity = delta.abs();
            if delta > Decimal::ZERO {
                reel.reserve(Meters::positive(quantity, "reserved_qty")?)?;
            } else {
                reel.release(Meters::positive(quantity, "released_qty")?)?;
            }
            let key = reel_balance_key(&reel, target.order.organization_id);
            let mut balance = tx.lock_balance(&key).await?.ok_or_else(|| {
                AppError::Domain(crate::domain::DomainError::BalanceInvariant(format!(
                    "盘号 {} 缺少余额记录",
                    reel.reel_code
                )))
            })?;
            balance.reserved = reel.reserved_length.value();
            balance.check()?;
            let old_version = reel.version;
            reel.version += 1;
            tx.update_reel(&reel, old_version).await?;
            tx.save_balance(&balance).await?;
            tx.append_reel_event(&ReelEvent {
                id: new_id(),
                tenant_id: reel.tenant_id,
                reel_id: reel.id,
                event_type: event_type.into(),
                source_document_type: "sales_order".into(),
                source_document_id: target.order.id,
                length_delta_m: Decimal::ZERO,
                loss_length_m: Decimal::ZERO,
                reservation_id: Some(reservation.id),
                reservation_delta_m: delta.normalize(),
                blocked_delta_m: Decimal::ZERO,
                from_warehouse_id: None,
                to_warehouse_id: None,
                from_location_id: None,
                to_location_id: None,
                reason: None,
                actor_user_id,
                occurred_at: now,
            })
            .await?;
            return Ok(());
        }

        let key = non_reel_balance_key(target.order, target.line);
        let mut balance = match tx.lock_balance(&key).await? {
            Some(balance) => balance,
            None => InventoryBalance::empty(key),
        };
        if delta > Decimal::ZERO {
            if delta > balance.available() {
                return Err(AppError::Domain(
                    crate::domain::DomainError::StockInsufficient {
                        available: balance.available().normalize().to_string(),
                        required: delta.normalize().to_string(),
                    },
                ));
            }
            balance.reserved += delta;
        } else {
            let quantity = -delta;
            if quantity > balance.reserved {
                return Err(AppError::Domain(
                    crate::domain::DomainError::BalanceInvariant(format!(
                        "非盘号库存预留不足：需要释放 {quantity}，当前预留 {}",
                        balance.reserved
                    )),
                ));
            }
            balance.reserved -= quantity;
        }
        balance.check()?;
        tx.save_balance(&balance).await?;
        Ok(())
    }

    fn validate_reservation_reel(
        reel: &CableReel,
        order: &SalesOrder,
        line: &SalesOrderLine,
    ) -> Result<(), AppError> {
        if reel.sku_id != line.sku_id || reel.warehouse_id != order.warehouse_id {
            return Err(AppError::Validation(format!(
                "盘号 {} 的 SKU/仓库与订单行不一致",
                reel.reel_code
            )));
        }
        Ok(())
    }

    fn advance_order_allocation(
        order: &mut SalesOrder,
        lines: &[SalesOrderLine],
        reservations: &[StockReservation],
    ) -> Result<(), AppError> {
        let mut remaining_demand = Decimal::ZERO;
        let mut delivered_qty = Decimal::ZERO;
        for line in lines {
            remaining_demand += line.ordered_qty.value() - line.delivered_qty.value();
            delivered_qty += line.delivered_qty.value();
        }
        let mut active_reserved = Decimal::ZERO;
        for reservation in reservations
            .iter()
            .filter(|value| value.source_document_id == order.id)
        {
            if reservation.status != ReservationStatus::Active {
                continue;
            }
            let line = reservation_line(lines, reservation)?;
            if reservation.sku_id != line.sku_id
                || reservation.warehouse_id != order.warehouse_id
                || reservation.organization_id != order.organization_id
            {
                return Err(AppError::Validation("订单预留维度不一致".into()));
            }
            active_reserved += reservation.remaining();
        }
        order.advance_after_reservation_change(remaining_demand, active_reserved, delivered_qty)?;
        Ok(())
    }

    fn reservation_request_hash(
        action: &str,
        tenant_id: TenantId,
        order_id: DocumentId,
        source_id: DocumentId,
        reel_id: Option<ReelId>,
        quantity: Decimal,
        detail: &str,
    ) -> Result<String, AppError> {
        let request = serde_json::json!({
            "action": action,
            "tenant_id": tenant_id,
            "order_id": order_id,
            "source_id": source_id,
            "reel_id": reel_id,
            "quantity": quantity,
            "detail": detail,
        });
        let bytes =
            serde_json::to_vec(&request).map_err(|e| AppError::Validation(e.to_string()))?;
        Ok(hex::encode(Sha256::digest(bytes)))
    }

    fn reservation_idempotency_key(action: &str, key: &str) -> String {
        let digest = Sha256::digest(format!("{action}\0{key}").as_bytes());
        format!("sales-{action}-{}", hex::encode(digest))
    }

    async fn append_reservation_audit_and_outbox(
        tx: &mut Box<dyn Transaction>,
        tenant_id: TenantId,
        action: &str,
        target_id: DocumentId,
        detail: serde_json::Value,
        now: OffsetDateTime,
        actor_user_id: Option<UserId>,
    ) -> Result<(), AppError> {
        tx.append_audit(&AuditEvent {
            id: new_id(),
            tenant_id,
            actor_user_id,
            action: action.into(),
            target_type: if matches!(action, "sales_order.cancelled" | "sales_order.closed") {
                "sales_order"
            } else {
                "stock_reservation"
            }
            .into(),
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
        .await
    }

    fn now_rfc3339() -> Result<String, AppError> {
        Self::format_timestamp(OffsetDateTime::now_utc())
    }

    fn format_timestamp(now: OffsetDateTime) -> Result<String, AppError> {
        now.format(&time::format_description::well_known::Rfc3339)
            .map_err(|e| AppError::Validation(format!("时间格式无法生成：{e}")))
    }

    fn ensure_return_version(
        returned: &SalesReturn,
        expected_version: i64,
    ) -> Result<(), AppError> {
        if returned.version != expected_version {
            return Err(AppError::Conflict(format!(
                "销售退货 {} 已被其他操作修改（版本 {}）",
                returned.document_no, expected_version
            )));
        }
        Ok(())
    }

    fn sales_return_post_request_hash(
        tenant_id: TenantId,
        return_id: DocumentId,
        expected_version: i64,
    ) -> Result<String, AppError> {
        let request = serde_json::json!({
            "tenant_id": tenant_id,
            "return_id": return_id,
            "expected_version": expected_version,
            "action": "post_sales_return",
        });
        let bytes =
            serde_json::to_vec(&request).map_err(|e| AppError::Validation(e.to_string()))?;
        Ok(hex::encode(Sha256::digest(bytes)))
    }

    fn sales_return_post_idempotency_key(key: &str) -> String {
        let digest = Sha256::digest(format!("sales-return-post\0{key}").as_bytes());
        format!("sales-return-post-{}", hex::encode(digest))
    }

    async fn append_return_audit_and_outbox(
        tx: &mut Box<dyn Transaction>,
        tenant_id: TenantId,
        action: &str,
        target_id: DocumentId,
        detail: serde_json::Value,
        actor_user_id: Option<UserId>,
    ) -> Result<(), AppError> {
        let now = OffsetDateTime::now_utc();
        tx.append_audit(&AuditEvent {
            id: new_id(),
            tenant_id,
            actor_user_id,
            action: action.into(),
            target_type: "sales_return".into(),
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
        .await
    }

    fn ensure_quote_convertible(quote: &SalesQuote) -> Result<(), AppError> {
        if quote.status != QuoteStatus::Accepted || quote.converted_order_id.is_some() {
            return Err(AppError::Conflict(format!(
                "报价单 {} 只有已接受且未转换状态可以转订单（当前 {}）",
                quote.document_no,
                quote.status.as_code()
            )));
        }
        if let Some(valid_until) = &quote.valid_until {
            let today = OffsetDateTime::now_utc().date().to_string();
            if today.as_str() > valid_until.as_str() {
                return Err(AppError::Validation(format!(
                    "报价单 {} 已过有效期（{valid_until}）",
                    quote.document_no
                )));
            }
        }
        Ok(())
    }

    fn quote_conversion_request_hash(
        tenant_id: TenantId,
        quote_id: DocumentId,
    ) -> Result<String, AppError> {
        let request = serde_json::json!({
            "tenant_id": tenant_id, "quote_id": quote_id, "action": "convert_to_order",
        });
        let bytes =
            serde_json::to_vec(&request).map_err(|e| AppError::Validation(e.to_string()))?;
        Ok(hex::encode(Sha256::digest(bytes)))
    }

    fn delivery_request_hash(
        tenant_id: TenantId,
        order_id: DocumentId,
        line_id: DocumentId,
        mode: &DeliveryMode,
    ) -> Result<String, AppError> {
        let mode = match mode {
            DeliveryMode::Cut {
                reel_id,
                planned,
                actual,
                loss,
                tolerance,
            } => serde_json::json!({
                "kind": "cut", "reel_id": reel_id, "planned": planned,
                "actual": actual, "loss": loss, "tolerance": tolerance,
            }),
            DeliveryMode::WholeReel { reel_id } => {
                serde_json::json!({ "kind": "whole_reel", "reel_id": reel_id })
            }
            DeliveryMode::Quantity => serde_json::json!({ "kind": "quantity" }),
            DeliveryMode::QuantityRequested { requested } => {
                serde_json::json!({ "kind": "quantity_requested", "requested": requested })
            }
        };
        let request = serde_json::json!({
            "tenant_id": tenant_id, "order_id": order_id, "line_id": line_id, "mode": mode,
        });
        let bytes =
            serde_json::to_vec(&request).map_err(|e| AppError::Validation(e.to_string()))?;
        Ok(hex::encode(Sha256::digest(bytes)))
    }

    async fn find_order(
        &self,
        tenant_id: TenantId,
        order_id: DocumentId,
    ) -> Result<(SalesOrder, Vec<SalesOrderLine>), AppError> {
        self.db
            .list_sales_orders(tenant_id)
            .await?
            .into_iter()
            .find(|(o, _)| o.id == order_id)
            .ok_or_else(|| AppError::NotFound(format!("销售订单 {order_id}")))
    }
}

struct ReservationStockTarget<'a> {
    order: &'a SalesOrder,
    line: &'a SalesOrderLine,
    reel_id: Option<ReelId>,
}

fn active_reserved_for_line(reservations: &[StockReservation], line: &SalesOrderLine) -> Decimal {
    reservations
        .iter()
        .filter(|reservation| {
            reservation.status == ReservationStatus::Active
                && reservation.source_document_id == line.sales_order_id
                && reservation.source_line_id == line.id
                && reservation.sku_id == line.sku_id
        })
        .map(StockReservation::remaining)
        .sum()
}

fn reservation_line<'a>(
    lines: &'a [SalesOrderLine],
    reservation: &StockReservation,
) -> Result<&'a SalesOrderLine, AppError> {
    lines
        .iter()
        .find(|line| line.id == reservation.source_line_id)
        .ok_or_else(|| AppError::Validation("预留对应的订单行不存在".into()))
}

fn reel_balance_key(
    reel: &CableReel,
    organization_id: crate::domain::ids::OrganizationId,
) -> BalanceKey {
    BalanceKey {
        tenant_id: reel.tenant_id,
        organization_id,
        warehouse_id: reel.warehouse_id,
        location_id: reel.location_id,
        sku_id: reel.sku_id,
        reel_id: Some(reel.id),
        lot_code: reel.lot_code.clone(),
        quality_status: reel.quality_status.as_code().to_string(),
    }
}

fn non_reel_balance_key(order: &SalesOrder, line: &SalesOrderLine) -> BalanceKey {
    BalanceKey {
        tenant_id: order.tenant_id,
        organization_id: order.organization_id,
        warehouse_id: order.warehouse_id,
        location_id: None,
        sku_id: line.sku_id,
        reel_id: None,
        lot_code: None,
        quality_status: "released".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::ids::new_id;

    fn quote(status: QuoteStatus, valid_until: Option<&str>) -> SalesQuote {
        SalesQuote {
            id: new_id(),
            tenant_id: new_id(),
            organization_id: new_id(),
            document_no: "QT-SERVICE-TEST".into(),
            customer_id: new_id(),
            warehouse_id: new_id(),
            owner_user_id: None,
            team_id: None,
            document_date: "2026-01-01".into(),
            valid_until: valid_until.map(str::to_string),
            status,
            converted_order_id: None,
            note: None,
            version: 1,
        }
    }

    #[test]
    fn quote_conversion_requires_accepted_unconverted_and_unexpired() {
        assert!(SalesService::ensure_quote_convertible(&quote(
            QuoteStatus::Accepted,
            Some("2999-12-31")
        ))
        .is_ok());
        for status in [
            QuoteStatus::Draft,
            QuoteStatus::Sent,
            QuoteStatus::Converted,
            QuoteStatus::Rejected,
        ] {
            assert!(matches!(
                SalesService::ensure_quote_convertible(&quote(status, None)),
                Err(AppError::Conflict(_))
            ));
        }
        assert!(matches!(
            SalesService::ensure_quote_convertible(&quote(
                QuoteStatus::Accepted,
                Some("2000-01-01")
            )),
            Err(AppError::Validation(_))
        ));
    }

    #[test]
    fn quote_conversion_hash_is_stable_and_bound_to_quote() {
        let tenant_id = new_id();
        let quote_id = new_id();
        let first = SalesService::quote_conversion_request_hash(tenant_id, quote_id).unwrap();
        let replay = SalesService::quote_conversion_request_hash(tenant_id, quote_id).unwrap();
        let other = SalesService::quote_conversion_request_hash(tenant_id, new_id()).unwrap();
        assert_eq!(first, replay);
        assert_ne!(first, other);
    }
}
