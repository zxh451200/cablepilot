//! 采购服务：采购订单（建单 → 确认）→ 收货过账 → 应付形成（规格 3.6、23.1、23.2）。
//!
//! 收货过账复用 [`InventoryService::receive_reel`]（规格 24.1 统一库存写入入口），
//! 盘号、流水、余额、盘号事件都由它写入；本服务负责单据流转、订单行核销和应付记录。
//! 幂等：过账以收货单为单位（一个幂等键），同键重放首次结果；换键重复过账被拒绝。

use crate::domain::ids::{new_id, DocumentId, OrganizationId, TenantId, UserId, WarehouseId};
use crate::domain::inventory::{
    BalanceKey, LedgerEntry, MovementKind, SourceDocumentType, SourceRef,
};
use crate::domain::partner::PartnerStatus;
use crate::domain::purchase::{
    FinanceDirection, FinanceDocument, FinanceStatus, GoodsReceipt, GoodsReceiptLine,
    GoodsReceiptStatus, NewGoodsReceiptLine, NewPurchaseOrderLine, NewPurchaseReturnLine,
    PurchaseOrder, PurchaseOrderLine, PurchaseOrderStatus, PurchaseReturn, PurchaseReturnLine,
    PurchaseReturnSourceLine, PurchaseReturnStatus,
};
use crate::domain::quantity::{Meters, Money};
use crate::domain::reel::{CableReel, QualityStatus, ReelStatus};
use crate::repository::{
    AuditEvent, Database, IdempotencyClaim, OutboxEvent, ReelEvent, Transaction,
};
use crate::services::InventoryService;
use crate::AppError;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use time::OffsetDateTime;

/// 采购退货的一行库存过账结果；非盘号行的 `reel` 为空。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PurchaseReturnStockResult {
    pub return_line_id: DocumentId,
    pub reel: Option<CableReel>,
    pub quantity: Decimal,
    pub cost_out: Decimal,
}

/// 采购退货原子过账响应。同键重放时原样返回，包含负应付贷项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PurchaseReturnPostResult {
    pub document: PurchaseReturn,
    pub lines: Vec<PurchaseReturnLine>,
    pub postings: Vec<PurchaseReturnStockResult>,
    pub credit_note: FinanceDocument,
    pub total_amount: Decimal,
}

#[derive(Clone)]
pub struct PurchaseService {
    db: Arc<dyn Database>,
    inventory: InventoryService,
}

impl PurchaseService {
    pub fn new(db: Arc<dyn Database>, inventory: InventoryService) -> PurchaseService {
        PurchaseService { db, inventory }
    }

    /// 建采购订单（草稿）。行内容做基本校验；商品必须存在。
    pub async fn create_order(
        &self,
        tenant_id: TenantId,
        organization_id: crate::domain::ids::OrganizationId,
        supplier_id: crate::domain::ids::PartnerId,
        warehouse_id: crate::domain::ids::WarehouseId,
        lines: Vec<NewPurchaseOrderLine>,
        note: Option<String>,
    ) -> Result<(PurchaseOrder, Vec<PurchaseOrderLine>), AppError> {
        if lines.is_empty() {
            return Err(AppError::Validation("采购订单至少要有一行".into()));
        }

        // 伙伴必须存在且未冻结；供应商语义（客户/both 也允许采购，两者都可作供应商）。
        {
            let partner = self
                .db
                .find_partner(tenant_id, supplier_id)
                .await?
                .ok_or_else(|| AppError::NotFound(format!("供应商 {supplier_id}")))?;
            if partner.status != PartnerStatus::Active {
                return Err(AppError::Validation(format!(
                    "供应商 {} 已被冻结，不能开单",
                    partner.display_name
                )));
            }
        }

        let mut tx = self.db.begin().await?;
        let document_no = tx
            .next_document_number(tenant_id, "purchase_order", "PO")
            .await?;

        let order = PurchaseOrder {
            id: new_id(),
            tenant_id,
            organization_id,
            document_no,
            supplier_id,
            warehouse_id,
            document_date: OffsetDateTime::now_utc().date().to_string(),
            status: PurchaseOrderStatus::Draft,
            note,
            version: 1,
        };

        let mut order_lines = Vec::new();
        for (index, input) in lines.into_iter().enumerate() {
            let sku = tx
                .get_sku(tenant_id, input.sku_id)
                .await?
                .ok_or_else(|| AppError::NotFound(format!("商品 {}", input.sku_id)))?;
            if input.reel_count == 0 {
                return Err(AppError::Validation("订购盘数必须大于 0".into()));
            }
            order_lines.push(PurchaseOrderLine {
                id: new_id(),
                tenant_id,
                purchase_order_id: order.id,
                line_no: (index + 1) as i32,
                sku_id: sku.id,
                sku_code_snapshot: sku.code.clone(),
                name_snapshot: sku.name.clone(),
                base_unit_code: sku.base_unit_code.clone(),
                reel_count: input.reel_count,
                expected_length: Meters::positive(input.expected_length, "expected_length")?,
                unit_cost: Money::new(input.unit_cost, "unit_cost")?,
                received_reels: 0,
            });
        }

        tx.insert_purchase_order(&order, &order_lines).await?;
        tx.commit().await?;
        Ok((order, order_lines))
    }

    /// 确认采购订单（draft → confirmed）。
    pub async fn confirm_order(
        &self,
        tenant_id: TenantId,
        order_id: DocumentId,
        expected_version: i64,
    ) -> Result<PurchaseOrder, AppError> {
        let (mut order, _lines) = self.find_order(tenant_id, order_id).await?;
        order.confirm()?;
        let mut tx = self.db.begin().await?;
        tx.update_purchase_order_status(&order, expected_version)
            .await?;
        tx.commit().await?;
        Ok(order)
    }

    /// 取消草稿订单。
    pub async fn cancel_order(
        &self,
        tenant_id: TenantId,
        order_id: DocumentId,
        expected_version: i64,
    ) -> Result<PurchaseOrder, AppError> {
        let (mut order, _lines) = self.find_order(tenant_id, order_id).await?;
        order.cancel()?;
        let mut tx = self.db.begin().await?;
        tx.update_purchase_order_status(&order, expected_version)
            .await?;
        tx.commit().await?;
        Ok(order)
    }

    /// 创建收货单（草稿）。`purchase_order_id` 为 None 表示现货直收。
    pub async fn create_receipt(
        &self,
        tenant_id: TenantId,
        organization_id: crate::domain::ids::OrganizationId,
        purchase_order_id: Option<DocumentId>,
        warehouse_id: crate::domain::ids::WarehouseId,
        lines: Vec<NewGoodsReceiptLine>,
        note: Option<String>,
    ) -> Result<(GoodsReceipt, Vec<GoodsReceiptLine>), AppError> {
        if lines.is_empty() {
            return Err(AppError::Validation("收货单至少要有一行".into()));
        }

        let mut supplier_id = None;
        // 关联订单时：订单必须可收货；行必须来自该订单且商品一致。
        if let Some(order_id) = purchase_order_id {
            let (order, order_lines) = self.find_order(tenant_id, order_id).await?;
            if !order.status.is_receivable() {
                return Err(AppError::Validation(format!(
                    "采购订单 {} 当前状态不能收货（{}）",
                    order.document_no,
                    order.status.as_code()
                )));
            }
            supplier_id = Some(order.supplier_id);
            if warehouse_id != order.warehouse_id {
                return Err(AppError::Validation("收货仓库必须与采购订单一致".into()));
            }
            for line in &lines {
                let Some(po_line) = line.purchase_order_line_id else {
                    return Err(AppError::Validation(
                        "关联订单的收货行必须指定订单行".into(),
                    ));
                };
                let po_line = order_lines
                    .iter()
                    .find(|l| l.id == po_line)
                    .ok_or_else(|| AppError::Validation("收货行不属于这张采购订单".into()))?;
                if po_line.sku_id != line.sku_id {
                    return Err(AppError::Validation(format!(
                        "收货行商品与订单行 {} 不一致",
                        po_line.sku_code_snapshot
                    )));
                }
                if po_line.received_reels >= po_line.reel_count {
                    return Err(AppError::Validation(format!(
                        "订单行 {} 已收满 {} 盘",
                        po_line.line_no, po_line.reel_count
                    )));
                }
            }
        }

        // 盘号必须非空且 SKU 存在。
        for line in &lines {
            if line.reel_code.trim().is_empty() {
                return Err(AppError::Validation("收货行盘号不能为空".into()));
            }
        }

        let mut tx = self.db.begin().await?;
        let document_no = tx
            .next_document_number(tenant_id, "goods_receipt", "GR")
            .await?;
        let receipt = GoodsReceipt::new(
            tenant_id,
            organization_id,
            document_no,
            purchase_order_id,
            supplier_id,
            warehouse_id,
            note,
        );
        let mut receipt_lines = Vec::new();
        for (index, input) in lines.into_iter().enumerate() {
            let sku = tx
                .get_sku(tenant_id, input.sku_id)
                .await?
                .ok_or_else(|| AppError::NotFound(format!("商品 {}", input.sku_id)))?;
            receipt_lines.push(GoodsReceiptLine {
                id: new_id(),
                tenant_id,
                goods_receipt_id: receipt.id,
                line_no: (index + 1) as i32,
                purchase_order_line_id: input.purchase_order_line_id,
                sku_id: sku.id,
                reel_code: input.reel_code.trim().to_string(),
                lot_code: input.lot_code,
                received_length: Meters::positive(input.received_length, "received_length")?,
                cost_value: Money::new(input.cost_value, "cost_value")?,
                quality_status: input.quality_status,
            });
        }
        tx.insert_goods_receipt(&receipt, &receipt_lines).await?;
        tx.commit().await?;
        Ok((receipt, receipt_lines))
    }

    /// 过账收货单：库存、订单核销、应付和单据状态在同一数据库事务内提交。
    /// 一个收货单一个幂等键；同键重放返回首次结果，换键重复过账返回 Conflict。
    pub async fn post_receipt(
        &self,
        tenant_id: TenantId,
        receipt_id: DocumentId,
        idempotency_key: &str,
    ) -> Result<(Vec<crate::services::inventory::PostingResult>, Decimal), AppError> {
        if idempotency_key.trim().is_empty() {
            return Err(AppError::Validation("缺少幂等键".into()));
        }
        let request = serde_json::json!({
            "operation": "goods_receipt.post",
            "tenant_id": tenant_id,
            "receipt_id": receipt_id,
        });
        let request_hash = hex::encode(Sha256::digest(
            serde_json::to_vec(&request).map_err(|e| AppError::Validation(e.to_string()))?,
        ));
        let mut tx = self.db.begin().await?;

        // 1. 收货级幂等。claim 与全部业务写入位于同一事务，失败不会占用幂等键。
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

        // 2. 锁收货单并重新读取 Draft/版本和行，不能使用事务外的快照做决定。
        let (receipt, lines, receipt_version) = tx
            .find_goods_receipt_for_update(tenant_id, receipt_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("收货单 {receipt_id}")))?;
        if receipt.status != GoodsReceiptStatus::Draft {
            return Err(AppError::Conflict(format!(
                "收货单 {} 已过账，不能重复过账",
                receipt.document_no
            )));
        }
        if lines.is_empty() {
            return Err(AppError::Validation("收货单至少要有收货行".into()));
        }
        if tx
            .get_warehouse(tenant_id, receipt.organization_id, receipt.warehouse_id)
            .await?
            .is_none()
        {
            return Err(AppError::Validation(format!(
                "仓库 {} 不存在或不属于当前账套/组织",
                receipt.warehouse_id
            )));
        }

        // 3. 锁采购订单，按订单行汇总本次实收盘数和长度，并在写库存前校验剩余可收量。
        let mut order_posting = None;
        if let Some(order_id) = receipt.purchase_order_id {
            let (order, mut order_lines) = tx
                .find_purchase_order_for_update(tenant_id, order_id)
                .await?
                .ok_or_else(|| AppError::NotFound(format!("采购订单 {order_id}")))?;
            if !order.status.is_receivable() {
                return Err(AppError::Validation(format!(
                    "采购订单 {} 当前状态不能收货（{}）",
                    order.document_no,
                    order.status.as_code()
                )));
            }
            if receipt.organization_id != order.organization_id
                || receipt.warehouse_id != order.warehouse_id
                || receipt.supplier_id != Some(order.supplier_id)
            {
                return Err(AppError::Validation(
                    "收货单组织、仓库或供应商与采购订单不一致".into(),
                ));
            }

            let mut totals: HashMap<DocumentId, (u32, Decimal)> = HashMap::new();
            for line in &lines {
                let po_line_id = line
                    .purchase_order_line_id
                    .ok_or_else(|| AppError::Validation("关联订单的收货行必须指定订单行".into()))?;
                let po_line = order_lines
                    .iter()
                    .find(|line| line.id == po_line_id)
                    .ok_or_else(|| AppError::Validation("收货行不属于这张采购订单".into()))?;
                if po_line.sku_id != line.sku_id {
                    return Err(AppError::Validation(format!(
                        "收货行商品与订单行 {} 不一致",
                        po_line.line_no
                    )));
                }
                let total = totals.entry(po_line_id).or_insert((0, Decimal::ZERO));
                total.0 = total.0.checked_add(1).ok_or_else(|| {
                    AppError::Validation(format!("订单行 {} 本次收货盘数超出范围", po_line.line_no))
                })?;
                total.1 += line.received_length.value();
            }

            for (po_line_id, (received_delta, received_length)) in &totals {
                let po_line = order_lines
                    .iter_mut()
                    .find(|line| line.id == *po_line_id)
                    .expect("汇总中的订单行已校验存在");
                let remaining_reels = po_line.reel_count.saturating_sub(po_line.received_reels);
                if *received_delta > remaining_reels {
                    return Err(AppError::Validation(format!(
                        "订单行 {} 本次实收 {} 盘，超过剩余可收数量 {} 盘",
                        po_line.line_no, received_delta, remaining_reels
                    )));
                }
                let remaining_length =
                    po_line.expected_length.value() * Decimal::from(remaining_reels);
                if *received_length > remaining_length {
                    return Err(AppError::Validation(format!(
                        "订单行 {} 本次实收长度 {} 米，超过剩余可收长度 {} 米",
                        po_line.line_no, received_length, remaining_length
                    )));
                }
                po_line.received_reels += received_delta;
            }
            order_posting = Some((order, order_lines, totals));
        } else if lines
            .iter()
            .any(|line| line.purchase_order_line_id.is_some())
        {
            return Err(AppError::Validation(
                "无采购订单的收货行不能关联订单行".into(),
            ));
        }

        // 4. 逐盘调用库存统一入口，但只使用当前事务，不自行提交。
        let mut postings = Vec::new();
        let mut total_amount = Decimal::ZERO;
        for line in &lines {
            let posting = self
                .inventory
                .receive_reel_in_transaction(
                    &mut tx,
                    crate::services::inventory::ReceiveReelCommand {
                        tenant_id,
                        organization_id: receipt.organization_id,
                        warehouse_id: receipt.warehouse_id,
                        location_id: None,
                        sku_id: line.sku_id,
                        reel_code: line.reel_code.clone(),
                        lot_code: line.lot_code.clone(),
                        length_m: line.received_length.value(),
                        cost_value: line.cost_value.value(),
                        quality_status: line.quality_status,
                        receipt_id: receipt.id,
                        line_no: line.line_no,
                        idempotency_key: format!("{idempotency_key}:{}", line.line_no),
                        actor_user_id: None,
                    },
                )
                .await?;
            total_amount += line.cost_value.value();
            postings.push(posting);
        }

        // 5. 原子核销订单行、推进订单状态。数据库条件更新再校验一次原收盘数。
        if let Some((mut order, order_lines, totals)) = order_posting {
            for (po_line_id, (received_delta, _)) in totals {
                let previous = order_lines
                    .iter()
                    .find(|line| line.id == po_line_id)
                    .map(|line| line.received_reels - received_delta)
                    .expect("汇总中的订单行已校验存在");
                tx.update_purchase_order_line_received(
                    tenant_id,
                    po_line_id,
                    received_delta,
                    previous,
                )
                .await?;
            }
            let all_completed = order_lines
                .iter()
                .all(|line| line.received_reels >= line.reel_count);
            let expected_version = order.version;
            order.advance_on_receive(all_completed)?;
            tx.update_purchase_order_status(&order, expected_version)
                .await?;
        }

        // 6. 形成应付并更新收货状态；唯一约束保证一张收货单最多一笔应付。
        let due_date = match receipt.supplier_id {
            Some(supplier_id) => match tx.find_partner(tenant_id, supplier_id).await? {
                Some(partner) => {
                    let due = OffsetDateTime::now_utc()
                        + time::Duration::days(partner.payment_term_days as i64);
                    Some(due.date().to_string())
                }
                None => None,
            },
            None => None,
        };
        let payable = FinanceDocument {
            id: new_id(),
            tenant_id,
            organization_id: receipt.organization_id,
            document_no: format!("AP-{}", receipt.document_no.trim_start_matches("GR-")),
            direction: FinanceDirection::Payable,
            partner_id: receipt.supplier_id,
            source_document_type: "goods_receipt".into(),
            source_document_id: receipt.id,
            amount: Money::new(total_amount, "payable_amount")?,
            settled_amount: Money::ZERO,
            status: FinanceStatus::Open,
            due_date,
            version: 1,
        };
        tx.insert_finance_document(&payable).await?;
        tx.mark_goods_receipt_posted(tenant_id, receipt.id, receipt_version)
            .await?;
        tx.append_audit(&AuditEvent {
            id: new_id(),
            tenant_id,
            actor_user_id: None,
            action: "goods_receipt.posted".into(),
            target_type: "goods_receipt".into(),
            target_id: receipt.id,
            detail: serde_json::json!({ "document_no": receipt.document_no, "amount": total_amount.to_string(), "lines": lines.len() }),
            occurred_at: OffsetDateTime::now_utc(),
        })
        .await?;
        let response = (postings, total_amount);
        tx.save_idempotency_response(
            tenant_id,
            idempotency_key,
            &serde_json::to_string(&response).map_err(|e| AppError::Storage(e.to_string()))?,
        )
        .await?;
        tx.commit().await?;

        Ok(response)
    }

    /// 创建采购退货草稿。商品、仓库、盘号、质量和原单位成本只从已过账收货行派生。
    pub async fn create_return(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        warehouse_id: WarehouseId,
        lines: Vec<NewPurchaseReturnLine>,
        note: Option<String>,
    ) -> Result<(PurchaseReturn, Vec<PurchaseReturnLine>), AppError> {
        if lines.is_empty() {
            return Err(AppError::Validation("采购退货单至少要有一行".into()));
        }
        let mut tx = self.db.begin().await?;
        let document_no = tx
            .next_document_number(tenant_id, "purchase_return", "PR")
            .await?;
        let mut document = PurchaseReturn::new(
            tenant_id,
            organization_id,
            document_no,
            None,
            warehouse_id,
            note,
        );
        let (lines, supplier_id) = self
            .build_return_lines(
                &mut tx,
                tenant_id,
                organization_id,
                warehouse_id,
                document.id,
                lines,
            )
            .await?;
        document.supplier_id = supplier_id;
        tx.insert_purchase_return(&document, &lines).await?;
        append_return_event(
            &mut tx,
            "purchase_return.created",
            &document,
            serde_json::json!({ "lines": lines.len() }),
            OffsetDateTime::now_utc(),
        )
        .await?;
        tx.commit().await?;
        Ok((document, lines))
    }

    /// 查询采购退货详情（含行）；跨租户统一返回 NotFound。
    pub async fn get_return(
        &self,
        tenant_id: TenantId,
        return_id: DocumentId,
    ) -> Result<(PurchaseReturn, Vec<PurchaseReturnLine>), AppError> {
        self.find_return(tenant_id, return_id).await
    }

    pub async fn list_returns(
        &self,
        tenant_id: TenantId,
    ) -> Result<Vec<(PurchaseReturn, Vec<PurchaseReturnLine>)>, AppError> {
        self.db.list_purchase_returns(tenant_id).await
    }

    /// 整单替换草稿退货行并更新备注；批准后不可编辑。
    pub async fn update_return(
        &self,
        tenant_id: TenantId,
        return_id: DocumentId,
        lines: Vec<NewPurchaseReturnLine>,
        note: Option<String>,
        expected_version: i64,
    ) -> Result<(PurchaseReturn, Vec<PurchaseReturnLine>), AppError> {
        validate_return_version(expected_version)?;
        let mut tx = self.db.begin().await?;
        let (mut document, _old_lines, version) =
            self.locked_return(&mut tx, tenant_id, return_id).await?;
        if document.status != PurchaseReturnStatus::Draft {
            return Err(AppError::Validation("只有草稿采购退货单可以编辑".into()));
        }
        if version != expected_version {
            return Err(return_version_conflict(&document, expected_version));
        }
        let (lines, supplier_id) = self
            .build_return_lines(
                &mut tx,
                tenant_id,
                document.organization_id,
                document.warehouse_id,
                document.id,
                lines,
            )
            .await?;
        if document.supplier_id != supplier_id {
            return Err(AppError::Validation("退货行供应商与原退货单不一致".into()));
        }
        document.note = note;
        document.version += 1;
        tx.update_purchase_return(&document, &lines, expected_version)
            .await?;
        append_return_event(
            &mut tx,
            "purchase_return.updated",
            &document,
            serde_json::json!({ "lines": lines.len(), "expected_version": expected_version }),
            OffsetDateTime::now_utc(),
        )
        .await?;
        tx.commit().await?;
        Ok((document, lines))
    }

    /// 提交审批：记录请求和 Outbox，状态仍为 draft；版本不变，批准后才进入 approved。
    pub async fn submit_return_for_approval(
        &self,
        tenant_id: TenantId,
        return_id: DocumentId,
        expected_version: i64,
        actor_user_id: Option<UserId>,
    ) -> Result<PurchaseReturn, AppError> {
        validate_return_version(expected_version)?;
        let mut tx = self.db.begin().await?;
        let (document, lines, version) = self.locked_return(&mut tx, tenant_id, return_id).await?;
        if document.status != PurchaseReturnStatus::Draft {
            return Err(AppError::Validation(
                "只有草稿采购退货单可以提交审批".into(),
            ));
        }
        if version != expected_version {
            return Err(return_version_conflict(&document, expected_version));
        }
        if lines.is_empty() {
            return Err(AppError::Validation("采购退货单至少要有退货行".into()));
        }
        append_return_event(
            &mut tx,
            "purchase_return.submitted",
            &document,
            serde_json::json!({ "actor_user_id": actor_user_id, "lines": lines.len() }),
            OffsetDateTime::now_utc(),
        )
        .await?;
        tx.commit().await?;
        Ok(document)
    }

    /// 批准采购退货（draft → approved）。
    pub async fn approve_return(
        &self,
        tenant_id: TenantId,
        return_id: DocumentId,
        expected_version: i64,
        actor_user_id: Option<UserId>,
    ) -> Result<PurchaseReturn, AppError> {
        validate_return_version(expected_version)?;
        let mut tx = self.db.begin().await?;
        let (mut document, lines, version) =
            self.locked_return(&mut tx, tenant_id, return_id).await?;
        if document.status != PurchaseReturnStatus::Draft {
            return Err(AppError::Validation("只有草稿采购退货单可以批准".into()));
        }
        if version != expected_version {
            return Err(return_version_conflict(&document, expected_version));
        }
        if lines.is_empty() {
            return Err(AppError::Validation("采购退货单至少要有退货行".into()));
        }
        document.approve()?;
        tx.transition_purchase_return(&document, PurchaseReturnStatus::Draft, expected_version)
            .await?;
        append_return_event(
            &mut tx,
            "purchase_return.approved",
            &document,
            serde_json::json!({ "actor_user_id": actor_user_id }),
            OffsetDateTime::now_utc(),
        )
        .await?;
        tx.commit().await?;
        Ok(document)
    }

    /// 原子过账采购退货：库存成本层、盘号/余额、累计退货、负应付、审计、Outbox 和幂等响应同事务提交。
    pub async fn post_return(
        &self,
        tenant_id: TenantId,
        return_id: DocumentId,
        expected_version: i64,
        idempotency_key: &str,
        actor_user_id: Option<UserId>,
    ) -> Result<PurchaseReturnPostResult, AppError> {
        validate_return_version(expected_version)?;
        if idempotency_key.trim().is_empty() {
            return Err(AppError::Validation("缺少幂等键".into()));
        }
        let request = serde_json::json!({
            "operation": "purchase_return.post",
            "tenant_id": tenant_id,
            "return_id": return_id,
            "expected_version": expected_version,
        });
        let request_hash = hex::encode(Sha256::digest(
            serde_json::to_vec(&request)
                .map_err(|error| AppError::Validation(error.to_string()))?,
        ));
        let mut tx = self.db.begin().await?;
        match tx
            .claim_idempotency(tenant_id, idempotency_key, &request_hash)
            .await?
        {
            IdempotencyClaim::Replay(json) => {
                return serde_json::from_str(&json)
                    .map_err(|error| AppError::Storage(format!("幂等退货结果无法解析：{error}")));
            }
            IdempotencyClaim::New => {}
        }

        let (mut document, lines, version) =
            self.locked_return(&mut tx, tenant_id, return_id).await?;
        if version != expected_version {
            return Err(return_version_conflict(&document, expected_version));
        }
        match document.status {
            PurchaseReturnStatus::Posted => {
                return Err(AppError::Conflict("采购退货单已过账，不能重复过账".into()));
            }
            PurchaseReturnStatus::Approved => {}
            _ => {
                return Err(AppError::Validation("采购退货单批准后方可过账".into()));
            }
        }
        if lines.is_empty() {
            return Err(AppError::Validation("采购退货单至少要有退货行".into()));
        }
        if tx
            .get_warehouse(tenant_id, document.organization_id, document.warehouse_id)
            .await?
            .is_none()
        {
            return Err(AppError::Validation(format!(
                "仓库 {} 不存在或不属于当前账套/组织",
                document.warehouse_id
            )));
        }

        // 原收货行按 ID 顺序加锁，两个退货单争用同一来源时串行核算累计退货。
        let mut sources = HashMap::new();
        let mut requested_by_source: HashMap<DocumentId, Decimal> = HashMap::new();
        for line in &lines {
            let source = tx
                .lock_purchase_return_source_line(tenant_id, line.receipt_line_id)
                .await?
                .ok_or_else(|| {
                    AppError::NotFound(format!(
                        "原收货行 {} 不存在、未过账或不属于当前租户",
                        line.receipt_line_id
                    ))
                })?;
            if source.tenant_id != tenant_id
                || source.organization_id != document.organization_id
                || source.warehouse_id != document.warehouse_id
                || source.supplier_id != document.supplier_id
                || line.sku_id != source.sku_id
                || line.warehouse_id != source.warehouse_id
                || line.quality_status != source.quality_status
                || line.unit_cost != source.unit_cost
                || line.lot_code != source.lot_code
                || (source.reel_tracked
                    && line.reel_code_snapshot.as_deref() != Some(source.reel_code.as_str()))
            {
                return Err(AppError::Validation("退货行快照与原收货归属不一致".into()));
            }
            if source.reel_tracked != line.reel_id.is_some() {
                return Err(AppError::Validation(
                    "退货行盘号维度与原收货商品不一致".into(),
                ));
            }
            if source.quality_status != QualityStatus::Released {
                return Err(AppError::Validation(
                    "待检、隔离或拒收库存不允许采购退货".into(),
                ));
            }
            *requested_by_source
                .entry(source.receipt_line_id)
                .or_default() += line.return_qty.value();
            sources.insert(source.receipt_line_id, source);
        }
        for (source_id, requested) in &requested_by_source {
            let source = sources.get(source_id).expect("已锁定的来源行");
            if source.returned_qty.value() + *requested > source.received_qty.value() {
                return Err(AppError::Validation(format!(
                    "原收货行 {} 累计退货 {} 超过原收数量 {}",
                    source.receipt_line_no,
                    source.returned_qty.value() + *requested,
                    source.received_qty.value()
                )));
            }
        }

        // 成本按“原收成本 × 累计退货量 / 原收量”减去已冲减成本分配，尾差归最后一笔。
        let mut posted_lines = lines.clone();
        let mut total_amount = Decimal::ZERO;
        for line in &mut posted_lines {
            let source = sources.get(&line.receipt_line_id).expect("已锁定的来源行");
            let cumulative_qty = source.returned_qty.value() + line.return_qty.value();
            let target_cost = Money::rounded(
                source.received_cost.value() * cumulative_qty / source.received_qty.value(),
            );
            let cost_value = target_cost - source.returned_cost;
            if cost_value.value() < Decimal::ZERO {
                return Err(AppError::Validation("原收货成本层已冲减完毕".into()));
            }
            tx.update_purchase_return_line_cost(tenant_id, line.id, cost_value)
                .await?;
            line.cost_value = cost_value;
            total_amount += cost_value.value();
        }
        if total_amount <= Decimal::ZERO {
            return Err(AppError::Validation(
                "零成本采购退货不能形成应付贷项".into(),
            ));
        }

        let mut postings = Vec::with_capacity(posted_lines.len());
        for line in &posted_lines {
            let source = sources.get(&line.receipt_line_id).expect("已锁定的来源行");
            let posting = self
                .post_return_stock_line(&mut tx, &document, line, source, actor_user_id)
                .await?;
            tx.update_goods_receipt_line_returned(
                tenant_id,
                line.receipt_line_id,
                line.return_qty.value(),
                line.cost_value,
                source.returned_qty.value(),
                source.returned_cost.value(),
            )
            .await?;
            postings.push(posting);
        }

        let credit_note = post_return_credit_note(&mut tx, &document, total_amount).await?;
        document.post()?;
        tx.transition_purchase_return(&document, PurchaseReturnStatus::Approved, expected_version)
            .await?;
        let detail = serde_json::json!({
            "document_no": document.document_no,
            "amount": total_amount.to_string(),
            "credit_note_id": credit_note.id,
            "actor_user_id": actor_user_id,
            "lines": posted_lines.len(),
        });
        append_return_event(
            &mut tx,
            "purchase_return.posted",
            &document,
            detail.clone(),
            OffsetDateTime::now_utc(),
        )
        .await?;
        let response = PurchaseReturnPostResult {
            document,
            lines: posted_lines,
            postings,
            credit_note,
            total_amount,
        };
        let json = serde_json::to_string(&response)
            .map_err(|error| AppError::Storage(error.to_string()))?;
        tx.save_idempotency_response(tenant_id, idempotency_key, &json)
            .await?;
        tx.commit().await?;
        Ok(response)
    }

    /// 取消采购退货；只有草稿可取消，已批准和已过账均不可取消。
    pub async fn cancel_return(
        &self,
        tenant_id: TenantId,
        return_id: DocumentId,
        expected_version: i64,
        actor_user_id: Option<UserId>,
    ) -> Result<PurchaseReturn, AppError> {
        validate_return_version(expected_version)?;
        let mut tx = self.db.begin().await?;
        let (mut document, _lines, version) =
            self.locked_return(&mut tx, tenant_id, return_id).await?;
        if document.status != PurchaseReturnStatus::Draft {
            return Err(AppError::Validation("只有草稿采购退货单可以取消".into()));
        }
        if version != expected_version {
            return Err(return_version_conflict(&document, expected_version));
        }
        document.cancel()?;
        tx.transition_purchase_return(&document, PurchaseReturnStatus::Draft, expected_version)
            .await?;
        append_return_event(
            &mut tx,
            "purchase_return.cancelled",
            &document,
            serde_json::json!({ "actor_user_id": actor_user_id }),
            OffsetDateTime::now_utc(),
        )
        .await?;
        tx.commit().await?;
        Ok(document)
    }

    async fn build_return_lines(
        &self,
        tx: &mut Box<dyn Transaction>,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        warehouse_id: WarehouseId,
        return_id: DocumentId,
        mut inputs: Vec<NewPurchaseReturnLine>,
    ) -> Result<
        (
            Vec<PurchaseReturnLine>,
            Option<crate::domain::ids::PartnerId>,
        ),
        AppError,
    > {
        if inputs.is_empty() {
            return Err(AppError::Validation("采购退货单至少要有一行".into()));
        }
        inputs.sort_by_key(|line| line.receipt_line_id);
        let mut seen = HashSet::new();
        let mut supplier_id = None;
        let mut lines = Vec::with_capacity(inputs.len());
        for (index, input) in inputs.into_iter().enumerate() {
            if !seen.insert(input.receipt_line_id) {
                return Err(AppError::Validation(
                    "同一退货单不能重复引用原收货行".into(),
                ));
            }
            let return_qty = Meters::positive(input.return_qty, "return_qty")?;
            let reason = input.reason.trim().to_string();
            if reason.is_empty() {
                return Err(AppError::Validation("退货原因不能为空".into()));
            }
            let source = tx
                .lock_purchase_return_source_line(tenant_id, input.receipt_line_id)
                .await?
                .ok_or_else(|| {
                    AppError::NotFound(format!(
                        "原收货行 {} 不存在、未过账或不属于当前租户",
                        input.receipt_line_id
                    ))
                })?;
            if source.tenant_id != tenant_id
                || source.organization_id != organization_id
                || source.warehouse_id != warehouse_id
            {
                return Err(AppError::Validation(
                    "原收货行不属于当前租户/组织/仓库".into(),
                ));
            }
            if source.returned_qty.value() + return_qty.value() > source.received_qty.value() {
                return Err(AppError::Validation(format!(
                    "累计退货数量 {} 超过原收货数量 {}",
                    source.returned_qty.value() + return_qty.value(),
                    source.received_qty
                )));
            }
            if let Some(expected) = supplier_id {
                if source.supplier_id != Some(expected) {
                    return Err(AppError::Validation(
                        "同一退货单的退货行供应商必须一致".into(),
                    ));
                }
            }
            supplier_id = source.supplier_id;

            let reel_id = if source.reel_tracked {
                let reel_id = input.reel_id.ok_or_else(|| {
                    AppError::Validation("盘号管理商品的退货行必须指定原盘号".into())
                })?;
                let reel = tx
                    .lock_reel(tenant_id, reel_id)
                    .await?
                    .ok_or_else(|| AppError::NotFound(format!("盘号 {reel_id}")))?;
                if reel.sku_id != source.sku_id || reel.reel_code != source.reel_code {
                    return Err(AppError::Validation("指定盘号与原收货行不一致".into()));
                }
                if reel.warehouse_id != source.warehouse_id {
                    return Err(AppError::Validation(
                        "原盘号已移库，不能从原收货仓库退货".into(),
                    ));
                }
                Some(reel_id)
            } else {
                if input.reel_id.is_some() {
                    return Err(AppError::Validation(
                        "非盘号商品的退货行不能指定盘号".into(),
                    ));
                }
                None
            };
            let cumulative_qty = source.returned_qty.value() + return_qty.value();
            let target_cost = Money::rounded(
                source.received_cost.value() * cumulative_qty / source.received_qty.value(),
            );
            let line = PurchaseReturnLine {
                id: new_id(),
                tenant_id,
                purchase_return_id: return_id,
                line_no: (index + 1) as i32,
                receipt_line_id: source.receipt_line_id,
                sku_id: source.sku_id,
                warehouse_id: source.warehouse_id,
                reel_id,
                reel_code_snapshot: if source.reel_tracked {
                    Some(source.reel_code)
                } else {
                    None
                },
                lot_code: source.lot_code,
                return_qty,
                unit_cost: source.unit_cost,
                cost_value: target_cost - source.returned_cost,
                quality_status: source.quality_status,
                reason,
            };
            line.validate()?;
            lines.push(line);
        }
        Ok((lines, supplier_id))
    }

    async fn locked_return(
        &self,
        tx: &mut Box<dyn Transaction>,
        tenant_id: TenantId,
        return_id: DocumentId,
    ) -> Result<(PurchaseReturn, Vec<PurchaseReturnLine>, i64), AppError> {
        tx.find_purchase_return_for_update(tenant_id, return_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("采购退货单 {return_id}")))
    }

    async fn post_return_stock_line(
        &self,
        tx: &mut Box<dyn Transaction>,
        document: &PurchaseReturn,
        line: &PurchaseReturnLine,
        source: &PurchaseReturnSourceLine,
        actor_user_id: Option<UserId>,
    ) -> Result<PurchaseReturnStockResult, AppError> {
        let tenant_id = document.tenant_id;
        let mut key = BalanceKey {
            tenant_id,
            organization_id: document.organization_id,
            warehouse_id: line.warehouse_id,
            location_id: None,
            sku_id: line.sku_id,
            reel_id: line.reel_id,
            lot_code: line.lot_code.clone(),
            quality_status: line.quality_status.as_code().to_string(),
        };
        let quantity = line.return_qty.value();
        let mut reel_result = None;
        if let Some(reel_id) = line.reel_id {
            let mut reel = tx
                .lock_reel(tenant_id, reel_id)
                .await?
                .ok_or_else(|| AppError::NotFound(format!("盘号 {reel_id}")))?;
            if reel.sku_id != line.sku_id
                || reel.reel_code != source.reel_code
                || reel.warehouse_id != line.warehouse_id
                || reel.lot_code != line.lot_code
                || reel.quality_status != line.quality_status
            {
                return Err(AppError::Validation("当前盘号与原收货快照不一致".into()));
            }
            key.location_id = reel.location_id;
            if reel.quality_status != QualityStatus::Released
                || !matches!(reel.status, ReelStatus::Available | ReelStatus::Picking)
                || !reel.reserved_length.is_zero()
            {
                return Err(AppError::Validation(
                    "盘号处于待检、冻结或预留状态，不能退货".into(),
                ));
            }
            if quantity > reel.available_length().value() {
                return Err(AppError::Validation(format!(
                    "盘号 {} 当前可退实物不足：需要 {}，可用 {}",
                    reel.reel_code,
                    quantity,
                    reel.available_length()
                )));
            }
            let mut balance = tx.lock_balance(&key).await?.ok_or_else(|| {
                AppError::Validation(format!("盘号 {} 缺少库存余额", reel.reel_code))
            })?;
            if balance.on_hand != reel.remaining_length.value()
                || !balance.reserved.is_zero()
                || !balance.blocked.is_zero()
            {
                return Err(AppError::Validation(
                    "盘号余额存在预留/冻结或与盘号不一致".into(),
                ));
            }
            let remaining_after = reel
                .remaining_length
                .checked_sub(line.return_qty)
                .ok_or_else(|| AppError::Validation("退货长度超过盘号剩余长度".into()))?;
            if line.cost_value.value() > reel.remaining_cost_value.value()
                || (remaining_after.is_zero() && line.cost_value != reel.remaining_cost_value)
            {
                return Err(AppError::Validation(
                    "原收货成本层与盘号剩余成本不一致".into(),
                ));
            }
            let old_version = reel.version;
            reel.remaining_length = remaining_after;
            reel.remaining_cost_value = reel.remaining_cost_value - line.cost_value;
            reel.status = if remaining_after.is_zero() {
                ReelStatus::Empty
            } else {
                ReelStatus::Available
            };
            reel.version = old_version + 1;
            reel.check_invariants()?;
            tx.update_reel(&reel, old_version).await?;
            balance.apply(-quantity)?;
            tx.save_balance(&balance).await?;
            reel_result = Some(reel);
        } else {
            let mut balance = tx.lock_balance(&key).await?.ok_or_else(|| {
                AppError::Validation(format!("商品 {} 缺少退货仓库库存余额", line.sku_id))
            })?;
            if !balance.reserved.is_zero() || !balance.blocked.is_zero() {
                return Err(AppError::Validation(
                    "非盘号库存存在预留或冻结，不能退货".into(),
                ));
            }
            if quantity > balance.on_hand {
                return Err(AppError::Validation(format!(
                    "非盘号库存当前可退实物不足：需要 {}，在库 {}",
                    quantity, balance.on_hand
                )));
            }
            balance.apply(-quantity)?;
            tx.save_balance(&balance).await?;
        }

        let now = OffsetDateTime::now_utc();
        let source_ref = SourceRef {
            doc_type: SourceDocumentType::PurchaseReturn,
            doc_id: document.id,
        };
        let entry = LedgerEntry {
            id: new_id(),
            key,
            source: source_ref,
            line_no: line.line_no,
            kind: MovementKind::PurchaseReturn,
            quantity_delta: -quantity,
            base_unit_code: source.base_unit_code.clone(),
            cost_delta: Money::ZERO - line.cost_value,
            blocked_delta: Decimal::ZERO,
            correlation_id: new_id(),
            effective_at: now,
        };
        tx.append_ledger(&entry).await?;
        if let Some(reel) = reel_result.as_ref() {
            tx.append_reel_event(&ReelEvent {
                id: new_id(),
                tenant_id,
                reel_id: reel.id,
                event_type: "purchase_returned".into(),
                source_document_type: "purchase_return".into(),
                source_document_id: document.id,
                length_delta_m: -quantity,
                loss_length_m: Decimal::ZERO,
                reservation_id: None,
                reservation_delta_m: Decimal::ZERO,
                blocked_delta_m: Decimal::ZERO,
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
        let detail = serde_json::json!({
            "return_line_id": line.id,
            "receipt_line_id": line.receipt_line_id,
            "sku_id": line.sku_id,
            "reel_id": line.reel_id,
            "quantity": quantity.to_string(),
            "cost_out": line.cost_value.to_string(),
            "reason": line.reason,
        });
        tx.append_audit(&AuditEvent {
            id: new_id(),
            tenant_id,
            actor_user_id,
            action: "inventory.purchase_returned".into(),
            target_type: if line.reel_id.is_some() {
                "cable_reel"
            } else {
                "product_sku"
            }
            .into(),
            target_id: line.reel_id.unwrap_or(line.sku_id),
            detail: detail.clone(),
            occurred_at: now,
        })
        .await?;
        tx.append_outbox(&OutboxEvent {
            id: new_id(),
            tenant_id,
            event_type: "inventory.purchase_returned".into(),
            payload: detail,
            created_at: now,
        })
        .await?;
        Ok(PurchaseReturnStockResult {
            return_line_id: line.id,
            reel: reel_result,
            quantity,
            cost_out: line.cost_value.value(),
        })
    }

    async fn find_return(
        &self,
        tenant_id: TenantId,
        return_id: DocumentId,
    ) -> Result<(PurchaseReturn, Vec<PurchaseReturnLine>), AppError> {
        self.db
            .list_purchase_returns(tenant_id)
            .await?
            .into_iter()
            .find(|(document, _)| document.id == return_id)
            .ok_or_else(|| AppError::NotFound(format!("采购退货单 {return_id}")))
    }

    pub async fn list_orders(
        &self,
        tenant_id: TenantId,
    ) -> Result<Vec<(PurchaseOrder, Vec<PurchaseOrderLine>)>, AppError> {
        self.db.list_purchase_orders(tenant_id).await
    }

    pub async fn list_receipts(
        &self,
        tenant_id: TenantId,
    ) -> Result<Vec<(GoodsReceipt, Vec<GoodsReceiptLine>)>, AppError> {
        self.db.list_goods_receipts(tenant_id).await
    }

    /// 按单据 id 找采购订单（含行）。通过列表过滤（订单数量少；正式版本换专用查询）。
    async fn find_order(
        &self,
        tenant_id: TenantId,
        order_id: DocumentId,
    ) -> Result<(PurchaseOrder, Vec<PurchaseOrderLine>), AppError> {
        self.db
            .list_purchase_orders(tenant_id)
            .await?
            .into_iter()
            .find(|(o, _)| o.id == order_id)
            .ok_or_else(|| AppError::NotFound(format!("采购订单 {order_id}")))
    }
}

fn validate_return_version(expected_version: i64) -> Result<(), AppError> {
    if expected_version < 1 {
        return Err(AppError::Validation("expected_version 必须大于 0".into()));
    }
    Ok(())
}

fn return_version_conflict(document: &PurchaseReturn, expected_version: i64) -> AppError {
    AppError::Conflict(format!(
        "采购退货单 {} 当前版本为 {}，请求版本 {expected_version} 已过期",
        document.document_no, document.version
    ))
}

async fn append_return_event(
    tx: &mut Box<dyn Transaction>,
    action: &str,
    document: &PurchaseReturn,
    detail: serde_json::Value,
    now: OffsetDateTime,
) -> Result<(), AppError> {
    let actor_user_id = detail
        .get("actor_user_id")
        .and_then(serde_json::Value::as_str)
        .and_then(|text| uuid::Uuid::parse_str(text).ok());
    tx.append_audit(&AuditEvent {
        id: new_id(),
        tenant_id: document.tenant_id,
        actor_user_id,
        action: action.into(),
        target_type: "purchase_return".into(),
        target_id: document.id,
        detail: detail.clone(),
        occurred_at: now,
    })
    .await?;
    tx.append_outbox(&OutboxEvent {
        id: new_id(),
        tenant_id: document.tenant_id,
        event_type: action.into(),
        payload: detail,
        created_at: now,
    })
    .await
}

/// 采购退货的原子财务过账 helper：复用 FinanceService 的应付单据核心模式，
/// 直接使用调用方事务，不另开事务、不发起网络调用。负应付不能进入收付款核销。
async fn post_return_credit_note(
    tx: &mut Box<dyn Transaction>,
    document: &PurchaseReturn,
    total_amount: Decimal,
) -> Result<FinanceDocument, AppError> {
    let now = OffsetDateTime::now_utc();
    let credit_note = FinanceDocument {
        id: new_id(),
        tenant_id: document.tenant_id,
        organization_id: document.organization_id,
        document_no: format!("APR-{}", document.document_no.trim_start_matches("PR-")),
        direction: FinanceDirection::Payable,
        partner_id: document.supplier_id,
        source_document_type: "purchase_return".into(),
        source_document_id: document.id,
        amount: Money::new(-total_amount, "purchase_return_credit_amount")?,
        settled_amount: Money::ZERO,
        status: FinanceStatus::Open,
        due_date: None,
        version: 1,
    };
    tx.insert_finance_document(&credit_note).await?;
    let detail = serde_json::json!({
        "finance_document_id": credit_note.id,
        "purchase_return_id": document.id,
        "amount": credit_note.amount.to_string(),
        "direction": "payable",
    });
    tx.append_audit(&AuditEvent {
        id: new_id(),
        tenant_id: document.tenant_id,
        actor_user_id: None,
        action: "finance.purchase_return_credited".into(),
        target_type: "finance_document".into(),
        target_id: credit_note.id,
        detail: detail.clone(),
        occurred_at: now,
    })
    .await?;
    tx.append_outbox(&OutboxEvent {
        id: new_id(),
        tenant_id: document.tenant_id,
        event_type: "finance.purchase_return_credited".into(),
        payload: detail,
        created_at: now,
    })
    .await?;
    Ok(credit_note)
}
