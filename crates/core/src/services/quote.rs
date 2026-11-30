//! 报价服务：建报价 → 提交审批 → 审批通过 → 发送 → 客户接受/拒绝 → 转销售订单（规格 3.5、23.3）。
//!
//! 当前没有定价策略引擎，显式提交报价时保守地一律进入待审批。
//! 转单时把报价行原样变成销售订单行（价格快照继续沿用），报价单状态变为 converted。

use crate::domain::ids::{new_id, DocumentId, TenantId};
use crate::domain::quantity::Meters;
use crate::domain::quote::{NewQuoteLine, QuoteStatus, SalesQuote, SalesQuoteLine};
use crate::repository::Database;
use crate::services::SalesService;
use crate::AppError;
use std::sync::Arc;
use time::OffsetDateTime;

#[derive(Clone)]
pub struct QuoteService {
    db: Arc<dyn Database>,
    sales: SalesService,
}

impl QuoteService {
    pub fn new(db: Arc<dyn Database>, sales: SalesService) -> QuoteService {
        QuoteService { db, sales }
    }

    /// 建报价单（草稿）。
    #[allow(clippy::too_many_arguments)]
    pub async fn create_quote(
        &self,
        tenant_id: TenantId,
        organization_id: crate::domain::ids::OrganizationId,
        customer_id: crate::domain::ids::PartnerId,
        warehouse_id: crate::domain::ids::WarehouseId,
        lines: Vec<NewQuoteLine>,
        valid_until: Option<String>,
        note: Option<String>,
    ) -> Result<(SalesQuote, Vec<SalesQuoteLine>), AppError> {
        self.create_quote_with_actor(
            tenant_id,
            organization_id,
            customer_id,
            warehouse_id,
            lines,
            valid_until,
            note,
            None,
            None,
        )
        .await
    }

    /// 建报价草稿；HTTP 认证用户写入负责人，团队归属必须有效。
    #[allow(clippy::too_many_arguments)]
    pub async fn create_quote_with_actor(
        &self,
        tenant_id: TenantId,
        organization_id: crate::domain::ids::OrganizationId,
        customer_id: crate::domain::ids::PartnerId,
        warehouse_id: crate::domain::ids::WarehouseId,
        lines: Vec<NewQuoteLine>,
        valid_until: Option<String>,
        note: Option<String>,
        owner_user_id: Option<crate::domain::ids::UserId>,
        team_id: Option<crate::domain::ids::TeamId>,
    ) -> Result<(SalesQuote, Vec<SalesQuoteLine>), AppError> {
        if lines.is_empty() {
            return Err(AppError::Validation("报价单至少要有一行".into()));
        }
        let mut tx = self.db.begin().await?;
        let document_no = tx
            .next_document_number(tenant_id, "sales_quote", "QT")
            .await?;
        let quote = SalesQuote {
            id: new_id(),
            tenant_id,
            organization_id,
            document_no,
            customer_id,
            warehouse_id,
            owner_user_id,
            team_id,
            document_date: OffsetDateTime::now_utc().date().to_string(),
            valid_until,
            status: QuoteStatus::Draft,
            converted_order_id: None,
            note,
            version: 1,
        };
        let mut quote_lines = Vec::new();
        for (index, input) in lines.into_iter().enumerate() {
            let sku = tx
                .get_sku(tenant_id, input.sku_id)
                .await?
                .ok_or_else(|| AppError::NotFound(format!("商品 {}", input.sku_id)))?;
            quote_lines.push(SalesQuoteLine {
                id: new_id(),
                tenant_id,
                sales_quote_id: quote.id,
                line_no: (index + 1) as i32,
                sku_id: sku.id,
                sku_code_snapshot: sku.code.clone(),
                name_snapshot: sku.name.clone(),
                base_unit_code: sku.base_unit_code.clone(),
                quoted_qty: Meters::positive(input.quoted_qty, "quoted_qty")?,
                unit_price: crate::domain::quantity::Money::new(input.unit_price, "unit_price")?,
            });
        }
        tx.insert_sales_quote(&quote, &quote_lines).await?;
        tx.commit().await?;
        Ok((quote, quote_lines))
    }

    /// 状态推进：submit / approve / reject-approval / send / accept / reject，均保留 expected_version 乐观锁。
    pub async fn transition(
        &self,
        tenant_id: TenantId,
        quote_id: DocumentId,
        action: &str,
        expected_version: i64,
    ) -> Result<SalesQuote, AppError> {
        let mut tx = self.db.begin().await?;
        let (mut quote, _lines) = tx
            .find_sales_quote_for_update(tenant_id, quote_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("报价单 {quote_id}")))?;
        match action {
            "submit" => quote.submit()?,
            "approve" => quote.approve()?,
            "reject-approval" => quote.reject_approval()?,
            "send" => quote.send()?,
            "accept" => quote.accept()?,
            "reject" => quote.reject()?,
            other => return Err(AppError::Validation(format!("未知动作 {other}"))),
        }
        tx.update_sales_quote_status(&quote, expected_version)
            .await?;
        tx.commit().await?;
        Ok(quote)
    }

    /// 把已接受的报价转成销售订单（价格沿用报价快照），返回新订单。
    pub async fn convert_to_order(
        &self,
        tenant_id: TenantId,
        quote_id: DocumentId,
        idempotency_key: &str,
    ) -> Result<
        (
            crate::domain::sales::SalesOrder,
            Vec<crate::domain::sales::SalesOrderLine>,
        ),
        AppError,
    > {
        self.sales
            .create_from_quote(tenant_id, quote_id, idempotency_key)
            .await
    }

    pub async fn list_quotes(
        &self,
        tenant_id: TenantId,
    ) -> Result<Vec<(SalesQuote, Vec<SalesQuoteLine>)>, AppError> {
        self.db.list_sales_quotes(tenant_id).await
    }
}
