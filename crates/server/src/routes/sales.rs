use crate::auth::{idempotency_key, Auth};
use crate::error::ApiError;
use crate::routes::{
    redact_document_sensitive, redact_fields, require_company_warehouse, require_reel_scope,
    to_json,
};
use crate::state::AppState;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::Json;
use cablepilot_core::domain::identity::{permission, AuthContext};
use cablepilot_core::domain::ids::ReelId;
use cablepilot_core::domain::quote::{NewQuoteLine, SalesQuote};
use cablepilot_core::domain::reservation::StockReservation;
use cablepilot_core::domain::sales::{
    DeliveryMode, NewSalesOrderLine, NewSalesReturnLine, SalesDelivery, SalesDeliveryLine,
    SalesOrder, SalesOrderLine, SalesReturn, SalesReturnLine,
};
use cablepilot_core::AppError;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// 报价查询、创建、提交、发送和客户反馈均需要销售管理权限。
fn require_quote_manage(auth: &AuthContext) -> Result<(), ApiError> {
    auth.require(permission::SALES_MANAGE)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn require_sales_object(
    auth: &AuthContext,
    resource: &str,
    organization_id: cablepilot_core::domain::ids::OrganizationId,
    warehouse_id: cablepilot_core::domain::ids::WarehouseId,
    owner_user_id: Option<Uuid>,
    team_id: Option<Uuid>,
    object_id: Uuid,
    write: bool,
) -> Result<(), ApiError> {
    let team_ids: Vec<String> = team_id.into_iter().map(|id| id.to_string()).collect();
    let allowed = if write {
        auth.allows_write_object_with_team(
            resource,
            organization_id,
            Some(warehouse_id),
            owner_user_id,
            team_id,
            object_id,
        )
    } else {
        auth.allows_object(
            resource,
            organization_id,
            Some(warehouse_id),
            owner_user_id,
            &team_ids,
            object_id,
        )
    };
    if allowed {
        Ok(())
    } else {
        Err(AppError::Forbidden(format!("当前授权范围不含 {resource} 对象 {object_id}")).into())
    }
}

/// 新单据没有已存在的 Explicit 对象 ID；用请求 ID 做范围判定，确保 Owner/Team
/// 与仓库/组织允许规则在写入前按交集生效，而不是创建后再补检查。
fn require_sales_create_scope(
    auth: &AuthContext,
    resource: &str,
    organization_id: cablepilot_core::domain::ids::OrganizationId,
    warehouse_id: Uuid,
    team_id: Option<Uuid>,
) -> Result<(), ApiError> {
    let object_id = Uuid::new_v4();
    if auth.allows_write_object_with_team(
        resource,
        organization_id,
        Some(warehouse_id),
        Some(auth.user_id),
        team_id,
        object_id,
    ) {
        Ok(())
    } else {
        Err(AppError::Forbidden(format!("当前授权范围不允许创建 {resource}")).into())
    }
}

async fn require_sales_create_warehouse(
    s: &AppState,
    auth: &AuthContext,
    resource: &str,
    warehouse_id: Uuid,
    team_id: Option<Uuid>,
) -> Result<(), ApiError> {
    let warehouse = s
        .setup
        .warehouses(s.company.tenant_id)
        .await?
        .into_iter()
        .find(|warehouse| warehouse.id == warehouse_id)
        .ok_or_else(|| AppError::NotFound(format!("仓库 {warehouse_id}")))?;
    if warehouse.organization_id != s.company.organization_id {
        return Err(AppError::NotFound(format!("仓库 {warehouse_id}")).into());
    }
    require_sales_create_scope(
        auth,
        resource,
        s.company.organization_id,
        warehouse_id,
        team_id,
    )
}

async fn require_quote_scope(
    s: &AppState,
    auth: &AuthContext,
    quote_id: Uuid,
) -> Result<SalesQuote, ApiError> {
    let quote = s
        .sales
        .quote_service()
        .list_quotes(s.company.tenant_id)
        .await?
        .into_iter()
        .find(|(quote, _)| quote.id == quote_id)
        .map(|(quote, _)| quote)
        .ok_or_else(|| AppError::NotFound(format!("销售报价 {quote_id}")))?;
    if quote.organization_id != s.company.organization_id {
        return Err(AppError::NotFound(format!("销售报价 {quote_id}")).into());
    }
    require_sales_object(
        auth,
        "sales_quote",
        s.company.organization_id,
        quote.warehouse_id,
        quote.owner_user_id,
        quote.team_id,
        quote.id,
        false,
    )?;
    Ok(quote)
}

async fn require_quote_write_scope(
    s: &AppState,
    auth: &AuthContext,
    quote_id: Uuid,
) -> Result<SalesQuote, ApiError> {
    let quote = require_quote_scope(s, auth, quote_id).await?;
    require_sales_object(
        auth,
        "sales_quote",
        s.company.organization_id,
        quote.warehouse_id,
        quote.owner_user_id,
        quote.team_id,
        quote.id,
        true,
    )?;
    Ok(quote)
}

async fn require_order_scope(
    s: &AppState,
    auth: &AuthContext,
    order_id: Uuid,
) -> Result<(SalesOrder, Vec<SalesOrderLine>), ApiError> {
    let order = s
        .sales
        .list_orders(s.company.tenant_id)
        .await?
        .into_iter()
        .find(|(order, _)| order.id == order_id)
        .ok_or_else(|| AppError::NotFound(format!("销售订单 {order_id}")))?;
    if order.0.organization_id != s.company.organization_id {
        return Err(AppError::NotFound(format!("销售订单 {order_id}")).into());
    }
    require_sales_object(
        auth,
        "sales_order",
        s.company.organization_id,
        order.0.warehouse_id,
        order.0.owner_user_id,
        order.0.team_id,
        order.0.id,
        false,
    )?;
    Ok(order)
}

async fn require_order_write_scope(
    s: &AppState,
    auth: &AuthContext,
    order_id: Uuid,
) -> Result<(SalesOrder, Vec<SalesOrderLine>), ApiError> {
    let order = require_order_scope(s, auth, order_id).await?;
    require_sales_object(
        auth,
        "sales_order",
        s.company.organization_id,
        order.0.warehouse_id,
        order.0.owner_user_id,
        order.0.team_id,
        order.0.id,
        true,
    )?;
    Ok(order)
}

async fn require_return_scope(
    s: &AppState,
    auth: &AuthContext,
    return_id: Uuid,
) -> Result<(SalesReturn, Vec<SalesReturnLine>), ApiError> {
    require_return_scope_inner(s, auth, return_id, false).await
}

async fn require_return_write_scope(
    s: &AppState,
    auth: &AuthContext,
    return_id: Uuid,
) -> Result<(SalesReturn, Vec<SalesReturnLine>), ApiError> {
    require_return_scope_inner(s, auth, return_id, true).await
}

async fn require_return_scope_inner(
    s: &AppState,
    auth: &AuthContext,
    return_id: Uuid,
    write: bool,
) -> Result<(SalesReturn, Vec<SalesReturnLine>), ApiError> {
    let returned = s
        .sales
        .list_returns(s.company.tenant_id)
        .await?
        .into_iter()
        .find(|(returned, _)| returned.id == return_id)
        .ok_or_else(|| AppError::NotFound(format!("销售退货 {return_id}")))?;
    if returned.0.organization_id != s.company.organization_id {
        return Err(AppError::NotFound(format!("销售退货 {return_id}")).into());
    }
    if returned.1.is_empty() {
        require_sales_object(
            auth,
            "sales_return",
            s.company.organization_id,
            returned.0.warehouse_id,
            None,
            None,
            returned.0.id,
            write,
        )?;
    }
    for line in &returned.1 {
        let order = if write {
            require_order_write_scope(s, auth, line.sales_order_id).await?
        } else {
            require_order_scope(s, auth, line.sales_order_id).await?
        };
        require_sales_object(
            auth,
            "sales_return",
            s.company.organization_id,
            returned.0.warehouse_id,
            order.0.owner_user_id,
            order.0.team_id,
            returned.0.id,
            write,
        )?;
    }
    Ok(returned)
}

async fn require_reservation_scope(
    s: &AppState,
    auth: &AuthContext,
    order_id: Uuid,
    reservation_id: Uuid,
) -> Result<StockReservation, ApiError> {
    require_order_write_scope(s, auth, order_id).await?;
    let reservation = s
        .sales
        .list_order_reservations(s.company.tenant_id, order_id)
        .await?
        .into_iter()
        .find(|reservation| reservation.id == reservation_id)
        .ok_or_else(|| AppError::NotFound(format!("销售订单预留 {reservation_id}")))?;
    if reservation.organization_id != s.company.organization_id
        || reservation.source_document_id != order_id
    {
        return Err(AppError::NotFound(format!("销售订单预留 {reservation_id}")).into());
    }
    Ok(reservation)
}

async fn require_delivery_line_write_scope(
    s: &AppState,
    auth: &AuthContext,
    delivery_line_id: Uuid,
) -> Result<(SalesDelivery, SalesDeliveryLine), ApiError> {
    require_delivery_line_scope_inner(s, auth, delivery_line_id, true).await
}

async fn require_delivery_line_scope_inner(
    s: &AppState,
    auth: &AuthContext,
    delivery_line_id: Uuid,
    write: bool,
) -> Result<(SalesDelivery, SalesDeliveryLine), ApiError> {
    let (delivery, lines) = s
        .sales
        .list_deliveries(s.company.tenant_id, None)
        .await?
        .into_iter()
        .find(|(_, lines)| lines.iter().any(|line| line.id == delivery_line_id))
        .ok_or_else(|| AppError::NotFound(format!("销售交付明细 {delivery_line_id}")))?;
    if delivery.organization_id != s.company.organization_id {
        return Err(AppError::NotFound(format!("销售交付明细 {delivery_line_id}")).into());
    }
    let order = if write {
        require_order_write_scope(s, auth, delivery.sales_order_id).await?
    } else {
        require_order_scope(s, auth, delivery.sales_order_id).await?
    };
    require_sales_object(
        auth,
        "sales_delivery",
        s.company.organization_id,
        delivery.warehouse_id,
        order.0.owner_user_id,
        order.0.team_id,
        delivery.id,
        write,
    )?;
    let line = lines
        .into_iter()
        .find(|line| line.id == delivery_line_id)
        .ok_or_else(|| AppError::NotFound(format!("销售交付明细 {delivery_line_id}")))?;
    Ok((delivery, line))
}

fn sales_json<T: Serialize>(value: T, auth: &AuthContext) -> Result<serde_json::Value, ApiError> {
    let value = redact_document_sensitive(to_json(value)?, auth);
    Ok(if auth.allows_field("sales.unit_price") {
        value
    } else {
        redact_fields(value, &["unit_price", "original_unit_price"])
    })
}

/// GET /api/v1/quotes —— 查询当前租户的报价单及价格快照行。
pub async fn list_quotes(
    State(s): State<AppState>,
    auth: Auth,
) -> Result<Json<Vec<serde_json::Value>>, ApiError> {
    require_quote_manage(&auth)?;
    let quotes = s
        .sales
        .quote_service()
        .list_quotes(s.company.tenant_id)
        .await?
        .into_iter()
        .filter(|(quote, _)| {
            quote.organization_id == s.company.organization_id
                && auth.allows_object(
                    "sales_quote",
                    s.company.organization_id,
                    Some(quote.warehouse_id),
                    quote.owner_user_id,
                    &quote
                        .team_id
                        .map(|id| id.to_string())
                        .into_iter()
                        .collect::<Vec<_>>(),
                    quote.id,
                )
        })
        .map(|quote| sales_json(quote, &auth))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Json(quotes))
}

#[derive(Deserialize)]
pub struct CreateQuoteRequest {
    customer_id: Uuid,
    warehouse_id: Uuid,
    team_id: Option<Uuid>,
    valid_until: Option<String>,
    note: Option<String>,
    lines: Vec<CreateQuoteLine>,
}

#[derive(Deserialize)]
pub struct CreateQuoteLine {
    sku_id: Uuid,
    quoted_qty: Decimal,
    unit_price: Decimal,
}

/// POST /api/v1/quotes —— 创建报价草稿。
pub async fn create_quote(
    State(s): State<AppState>,
    auth: Auth,
    Json(req): Json<CreateQuoteRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_quote_manage(&auth)?;
    require_sales_create_warehouse(&s, &auth, "sales_quote", req.warehouse_id, req.team_id).await?;
    let lines = req
        .lines
        .into_iter()
        .map(|line| NewQuoteLine {
            sku_id: line.sku_id,
            quoted_qty: line.quoted_qty,
            unit_price: line.unit_price,
        })
        .collect();
    let quote = s
        .sales
        .quote_service()
        .create_quote_with_actor(
            s.company.tenant_id,
            s.company.organization_id,
            req.customer_id,
            req.warehouse_id,
            lines,
            req.valid_until,
            req.note,
            Some(auth.user_id),
            req.team_id,
        )
        .await?;
    Ok(Json(sales_json(quote, &auth)?))
}

#[derive(Deserialize)]
pub struct QuoteActionRequest {
    expected_version: i64,
}

/// POST /api/v1/quotes/{id}/submit —— 提交报价审批；当前保守地一律进入待审批。
pub async fn submit_quote(
    State(s): State<AppState>,
    auth: Auth,
    Path(quote_id): Path<Uuid>,
    Json(req): Json<QuoteActionRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_quote_manage(&auth)?;
    require_quote_write_scope(&s, &auth, quote_id).await?;
    Ok(Json(sales_json(
        s.sales
            .quote_service()
            .transition(
                s.company.tenant_id,
                quote_id,
                "submit",
                req.expected_version,
            )
            .await?,
        &auth,
    )?))
}

/// POST /api/v1/quotes/{id}/approve —— 审批通过待审批报价。
pub async fn approve_quote(
    State(s): State<AppState>,
    auth: Auth,
    Path(quote_id): Path<Uuid>,
    Json(req): Json<QuoteActionRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_sales_approval(&auth, "sales.quote.approve")?;
    require_quote_write_scope(&s, &auth, quote_id).await?;
    Ok(Json(sales_json(
        s.sales
            .quote_service()
            .transition(
                s.company.tenant_id,
                quote_id,
                "approve",
                req.expected_version,
            )
            .await?,
        &auth,
    )?))
}

/// POST /api/v1/quotes/{id}/reject-approval —— 驳回待审批报价。
/// 与 `/reject`（客户拒绝已发送报价）分开，避免混淆审批动作与客户反馈。
pub async fn reject_quote_approval(
    State(s): State<AppState>,
    auth: Auth,
    Path(quote_id): Path<Uuid>,
    Json(req): Json<QuoteActionRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_sales_approval(&auth, "sales.quote.approve")?;
    require_quote_write_scope(&s, &auth, quote_id).await?;
    Ok(Json(sales_json(
        s.sales
            .quote_service()
            .transition(
                s.company.tenant_id,
                quote_id,
                "reject-approval",
                req.expected_version,
            )
            .await?,
        &auth,
    )?))
}

/// POST /api/v1/quotes/{id}/send —— 将已审批报价标记为已发送。
pub async fn send_quote(
    State(s): State<AppState>,
    auth: Auth,
    Path(quote_id): Path<Uuid>,
    Json(req): Json<QuoteActionRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_quote_manage(&auth)?;
    require_quote_write_scope(&s, &auth, quote_id).await?;
    Ok(Json(sales_json(
        s.sales
            .quote_service()
            .transition(s.company.tenant_id, quote_id, "send", req.expected_version)
            .await?,
        &auth,
    )?))
}

/// POST /api/v1/quotes/{id}/accept —— 记录客户接受报价。
pub async fn accept_quote(
    State(s): State<AppState>,
    auth: Auth,
    Path(quote_id): Path<Uuid>,
    Json(req): Json<QuoteActionRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_quote_manage(&auth)?;
    require_quote_write_scope(&s, &auth, quote_id).await?;
    Ok(Json(sales_json(
        s.sales
            .quote_service()
            .transition(
                s.company.tenant_id,
                quote_id,
                "accept",
                req.expected_version,
            )
            .await?,
        &auth,
    )?))
}

/// POST /api/v1/quotes/{id}/reject —— 记录客户拒绝报价。
pub async fn reject_quote(
    State(s): State<AppState>,
    auth: Auth,
    Path(quote_id): Path<Uuid>,
    Json(req): Json<QuoteActionRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_quote_manage(&auth)?;
    require_quote_write_scope(&s, &auth, quote_id).await?;
    Ok(Json(sales_json(
        s.sales
            .quote_service()
            .transition(
                s.company.tenant_id,
                quote_id,
                "reject",
                req.expected_version,
            )
            .await?,
        &auth,
    )?))
}

/// POST /api/v1/quotes/{id}/convert-to-order —— 将已接受报价转为销售订单草稿。
pub async fn convert_quote_to_order(
    State(s): State<AppState>,
    auth: Auth,
    Path(quote_id): Path<Uuid>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_quote_manage(&auth)?;
    require_quote_write_scope(&s, &auth, quote_id).await?;
    let key = idempotency_key(&headers)?;
    Ok(Json(sales_json(
        s.sales
            .quote_service()
            .convert_to_order(s.company.tenant_id, quote_id, &key)
            .await?,
        &auth,
    )?))
}

/// GET /api/v1/sales/orders
pub async fn list_orders(
    State(s): State<AppState>,
    auth: Auth,
) -> Result<Json<Vec<serde_json::Value>>, ApiError> {
    auth.require(permission::INVENTORY_VIEW)?;
    let orders = s
        .sales
        .list_orders(s.company.tenant_id)
        .await?
        .into_iter()
        .filter(|(order, _)| {
            order.organization_id == s.company.organization_id
                && auth.allows_object(
                    "sales_order",
                    s.company.organization_id,
                    Some(order.warehouse_id),
                    order.owner_user_id,
                    &order
                        .team_id
                        .map(|id| id.to_string())
                        .into_iter()
                        .collect::<Vec<_>>(),
                    order.id,
                )
        })
        .map(|order| sales_json(order, &auth))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Json(orders))
}

#[derive(Deserialize)]
pub struct CreateOrderRequest {
    customer_id: Uuid,
    warehouse_id: Uuid,
    team_id: Option<Uuid>,
    note: Option<String>,
    lines: Vec<CreateOrderLine>,
}

#[derive(Deserialize)]
pub struct CreateOrderLine {
    sku_id: Uuid,
    ordered_qty: Decimal,
    unit_price: Decimal,
}

/// POST /api/v1/sales/orders —— 建销售订单（草稿）。
pub async fn create_order(
    State(s): State<AppState>,
    auth: Auth,
    Json(req): Json<CreateOrderRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::SALES_MANAGE)?;
    require_sales_create_warehouse(&s, &auth, "sales_order", req.warehouse_id, req.team_id).await?;
    let lines = req
        .lines
        .into_iter()
        .map(|line| NewSalesOrderLine {
            sku_id: line.sku_id,
            ordered_qty: line.ordered_qty,
            unit_price: line.unit_price,
        })
        .collect();
    let order = s
        .sales
        .create_order_with_actor(
            s.company.tenant_id,
            s.company.organization_id,
            req.customer_id,
            req.warehouse_id,
            lines,
            req.note,
            Some(auth.user_id),
            req.team_id,
        )
        .await?;
    Ok(Json(sales_json(order, &auth)?))
}

#[derive(Deserialize)]
pub struct OrderActionRequest {
    expected_version: i64,
}

/// 现有默认角色中，经理和管理员同时具备销售与财务管理权限；审批不允许普通销售角色自行完成。
fn require_sales_approval(auth: &AuthContext, action: &str) -> Result<(), ApiError> {
    if auth.can(permission::ADMIN_MANAGE)
        || (auth.can(permission::SALES_MANAGE) && auth.can(permission::FINANCE_MANAGE))
    {
        Ok(())
    } else {
        Err(cablepilot_core::AppError::Validation(format!(
            "没有权限：{action}（需要经理或管理员）"
        ))
        .into())
    }
}

/// POST /api/v1/sales/orders/{id}/approve —— 审批通过待审批订单。
pub async fn approve_order(
    State(s): State<AppState>,
    auth: Auth,
    Path(order_id): Path<Uuid>,
    Json(req): Json<OrderActionRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_sales_approval(&auth, "sales.order.approve")?;
    require_order_write_scope(&s, &auth, order_id).await?;
    Ok(Json(sales_json(
        s.sales
            .approve_order(s.company.tenant_id, order_id, req.expected_version)
            .await?,
        &auth,
    )?))
}

/// POST /api/v1/sales/orders/{id}/reject-approval —— 拒绝待审批订单。
pub async fn reject_order_approval(
    State(s): State<AppState>,
    auth: Auth,
    Path(order_id): Path<Uuid>,
    Json(req): Json<OrderActionRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_sales_approval(&auth, "sales.order.approve")?;
    require_order_write_scope(&s, &auth, order_id).await?;
    Ok(Json(sales_json(
        s.sales
            .reject_order_approval(s.company.tenant_id, order_id, req.expected_version)
            .await?,
        &auth,
    )?))
}

/// POST /api/v1/sales/orders/{id}/confirm
pub async fn confirm_order(
    State(s): State<AppState>,
    auth: Auth,
    Path(order_id): Path<Uuid>,
    Json(req): Json<OrderActionRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::SALES_MANAGE)?;
    require_order_write_scope(&s, &auth, order_id).await?;
    Ok(Json(sales_json(
        s.sales
            .confirm_order(s.company.tenant_id, order_id, req.expected_version)
            .await?,
        &auth,
    )?))
}

#[derive(Deserialize)]
pub struct OrderClosureRequest {
    expected_version: i64,
    reason: Option<String>,
}

/// POST /api/v1/sales/orders/{id}/cancel —— 取消订单并释放未履约预留，可选记录原因。
pub async fn cancel_order(
    State(s): State<AppState>,
    auth: Auth,
    Path(order_id): Path<Uuid>,
    Json(req): Json<OrderClosureRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::SALES_MANAGE)?;
    require_order_write_scope(&s, &auth, order_id).await?;
    Ok(Json(sales_json(
        s.sales
            .cancel_order_with_actor(
                s.company.tenant_id,
                order_id,
                req.expected_version,
                req.reason,
                Some(auth.user_id),
            )
            .await?,
        &auth,
    )?))
}

/// POST /api/v1/sales/orders/{id}/close —— 关闭已确认或部分交付订单，可选记录原因。
pub async fn close_order(
    State(s): State<AppState>,
    auth: Auth,
    Path(order_id): Path<Uuid>,
    Json(req): Json<OrderClosureRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::SALES_MANAGE)?;
    require_order_write_scope(&s, &auth, order_id).await?;
    Ok(Json(sales_json(
        s.sales
            .close_order_with_actor(
                s.company.tenant_id,
                order_id,
                req.expected_version,
                req.reason,
                Some(auth.user_id),
            )
            .await?,
        &auth,
    )?))
}

#[derive(Deserialize)]
pub struct ReserveOrderLineRequest {
    line_id: Uuid,
    reel_id: Option<ReelId>,
    quantity: Decimal,
    allocation_rule: String,
}

/// POST /api/v1/sales/orders/{id}/reservations —— 为订单行预留库存。
pub async fn reserve_order_line(
    State(s): State<AppState>,
    auth: Auth,
    Path(order_id): Path<Uuid>,
    headers: HeaderMap,
    Json(req): Json<ReserveOrderLineRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::SALES_MANAGE)?;
    let order = require_order_write_scope(&s, &auth, order_id).await?;
    if !order
        .1
        .iter()
        .any(|line| line.id == req.line_id && line.sales_order_id == order_id)
    {
        return Err(AppError::NotFound(format!("销售订单行 {}", req.line_id)).into());
    }
    if let Some(reel_id) = req.reel_id {
        require_reel_scope(&s, &auth, reel_id).await?;
    }
    let key = idempotency_key(&headers)?;
    Ok(Json(sales_json(
        s.sales
            .reserve_order_line_with_actor(
                s.company.tenant_id,
                order_id,
                req.line_id,
                req.reel_id,
                req.quantity,
                req.allocation_rule,
                &key,
                Some(auth.user_id),
            )
            .await?,
        &auth,
    )?))
}

#[derive(Deserialize)]
pub struct ReleaseOrderReservationRequest {
    quantity: Decimal,
    reason: String,
}

/// POST /api/v1/sales/orders/{id}/reservations/{reservation_id}/release
/// —— 释放订单预留的全部或部分数量。
pub async fn release_order_reservation(
    State(s): State<AppState>,
    auth: Auth,
    Path((order_id, reservation_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    Json(req): Json<ReleaseOrderReservationRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::SALES_MANAGE)?;
    require_reservation_scope(&s, &auth, order_id, reservation_id).await?;
    let key = idempotency_key(&headers)?;
    Ok(Json(sales_json(
        s.sales
            .release_order_reservation_with_actor(
                s.company.tenant_id,
                order_id,
                reservation_id,
                req.quantity,
                req.reason,
                &key,
                Some(auth.user_id),
            )
            .await?,
        &auth,
    )?))
}

/// GET /api/v1/sales/orders/{id}/reservations —— 查询订单全部预留及核销/释放状态。
pub async fn list_order_reservations(
    State(s): State<AppState>,
    auth: Auth,
    Path(order_id): Path<Uuid>,
) -> Result<Json<Vec<serde_json::Value>>, ApiError> {
    auth.require(permission::SALES_MANAGE)?;
    let order = require_order_scope(&s, &auth, order_id).await?;
    let reservations = s
        .sales
        .list_order_reservations(s.company.tenant_id, order_id)
        .await?
        .into_iter()
        .filter(|reservation| {
            reservation.organization_id == s.company.organization_id
                && reservation.source_document_id == order_id
                && auth.allows_object(
                    "sales_order",
                    s.company.organization_id,
                    Some(reservation.warehouse_id),
                    order.0.owner_user_id,
                    &order
                        .0
                        .team_id
                        .map(|id| id.to_string())
                        .into_iter()
                        .collect::<Vec<_>>(),
                    order.0.id,
                )
        })
        .map(|reservation| sales_json(reservation, &auth))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Json(reservations))
}

/// GET /api/v1/sales/returns
pub async fn list_returns(
    State(s): State<AppState>,
    auth: Auth,
) -> Result<Json<Vec<serde_json::Value>>, ApiError> {
    auth.require(permission::SALES_MANAGE)?;
    let returns = s.sales.list_returns(s.company.tenant_id).await?;
    let mut visible = Vec::new();
    for (returned, lines) in returns {
        if returned.organization_id != s.company.organization_id {
            continue;
        }
        let mut allowed = true;
        for line in &lines {
            let Ok(order) = require_order_scope(&s, &auth, line.sales_order_id).await else {
                allowed = false;
                break;
            };
            if auth.allows_object(
                "sales_return",
                s.company.organization_id,
                Some(returned.warehouse_id),
                order.0.owner_user_id,
                &order
                    .0
                    .team_id
                    .map(|id| id.to_string())
                    .into_iter()
                    .collect::<Vec<_>>(),
                returned.id,
            ) {
                continue;
            }
            allowed = false;
            break;
        }
        if allowed && lines.is_empty() {
            allowed = auth.allows_object(
                "sales_return",
                s.company.organization_id,
                Some(returned.warehouse_id),
                None,
                &[],
                returned.id,
            );
        }
        if allowed {
            visible.push(sales_json((returned, lines), &auth)?);
        }
    }
    Ok(Json(visible))
}

#[derive(Deserialize)]
pub struct CreateReturnRequest {
    customer_id: Uuid,
    warehouse_id: Uuid,
    note: Option<String>,
    lines: Vec<CreateReturnLine>,
}

#[derive(Deserialize)]
pub struct CreateReturnLine {
    delivery_line_id: Uuid,
    return_qty: Decimal,
    reason: String,
}

impl From<CreateReturnLine> for NewSalesReturnLine {
    fn from(line: CreateReturnLine) -> Self {
        Self {
            delivery_line_id: line.delivery_line_id,
            return_qty: line.return_qty,
            reason: line.reason,
        }
    }
}

/// POST /api/v1/sales/returns —— 普通销售可基于真实交付明细创建退货草稿。
pub async fn create_return(
    State(s): State<AppState>,
    auth: Auth,
    Json(req): Json<CreateReturnRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::SALES_MANAGE)?;
    require_company_warehouse(&s, &auth, "sales_return", req.warehouse_id).await?;
    for line in &req.lines {
        require_delivery_line_write_scope(&s, &auth, line.delivery_line_id).await?;
    }
    let lines = req.lines.into_iter().map(Into::into).collect();
    let returned = s
        .sales
        .create_return(
            s.company.tenant_id,
            s.company.organization_id,
            req.customer_id,
            req.warehouse_id,
            lines,
            req.note,
        )
        .await?;
    Ok(Json(sales_json(returned, &auth)?))
}

/// GET /api/v1/sales/returns/{id}
/// core 当前仅公开租户级列表查询，因此按 ID 精确筛选；跨租户统一返回 NotFound。
pub async fn get_return(
    State(s): State<AppState>,
    auth: Auth,
    Path(return_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::SALES_MANAGE)?;
    let returned = require_return_scope(&s, &auth, return_id).await?;
    Ok(Json(sales_json(returned, &auth)?))
}

#[derive(Deserialize)]
pub struct ListDeliveriesQuery {
    sales_order_id: Option<Uuid>,
}

/// GET /api/v1/sales/deliveries —— 读取真实交付单及明细，供退货选择原交付行。
pub async fn list_deliveries(
    State(s): State<AppState>,
    auth: Auth,
    Query(query): Query<ListDeliveriesQuery>,
) -> Result<Json<Vec<serde_json::Value>>, ApiError> {
    auth.require(permission::SALES_MANAGE)?;
    if let Some(order_id) = query.sales_order_id {
        require_order_scope(&s, &auth, order_id).await?;
    }
    let deliveries = s
        .sales
        .list_deliveries(s.company.tenant_id, query.sales_order_id)
        .await?;
    let mut visible = Vec::new();
    for (delivery, lines) in deliveries {
        if delivery.organization_id != s.company.organization_id {
            continue;
        }
        let Ok(order) = require_order_scope(&s, &auth, delivery.sales_order_id).await else {
            continue;
        };
        if auth.allows_object(
            "sales_delivery",
            s.company.organization_id,
            Some(delivery.warehouse_id),
            order.0.owner_user_id,
            &order
                .0
                .team_id
                .map(|id| id.to_string())
                .into_iter()
                .collect::<Vec<_>>(),
            delivery.id,
        ) {
            visible.push(sales_json((delivery, lines), &auth)?);
        }
    }
    Ok(Json(visible))
}

#[derive(Deserialize)]
pub struct ReturnActionRequest {
    expected_version: i64,
}

/// POST /api/v1/sales/returns/{id}/approve
pub async fn approve_return(
    State(s): State<AppState>,
    auth: Auth,
    Path(return_id): Path<Uuid>,
    Json(req): Json<ReturnActionRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_sales_approval(&auth, "sales.return.approve")?;
    require_return_write_scope(&s, &auth, return_id).await?;
    let returned = s
        .sales
        .approve_return_with_actor(
            s.company.tenant_id,
            return_id,
            req.expected_version,
            Some(auth.user_id),
        )
        .await?;
    Ok(Json(sales_json(returned, &auth)?))
}

#[derive(Deserialize)]
pub struct RejectReturnRequest {
    expected_version: i64,
    reason: String,
}

/// POST /api/v1/sales/returns/{id}/reject
pub async fn reject_return(
    State(s): State<AppState>,
    auth: Auth,
    Path(return_id): Path<Uuid>,
    Json(req): Json<RejectReturnRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_sales_approval(&auth, "sales.return.reject")?;
    require_return_write_scope(&s, &auth, return_id).await?;
    let returned = s
        .sales
        .reject_return_with_actor(
            s.company.tenant_id,
            return_id,
            req.expected_version,
            req.reason,
            Some(auth.user_id),
        )
        .await?;
    Ok(Json(sales_json(returned, &auth)?))
}

/// POST /api/v1/sales/returns/{id}/post —— 原子过账，必须携带 Idempotency-Key。
pub async fn post_return(
    State(s): State<AppState>,
    auth: Auth,
    Path(return_id): Path<Uuid>,
    headers: HeaderMap,
    Json(req): Json<ReturnActionRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_sales_approval(&auth, "sales.return.post")?;
    require_return_write_scope(&s, &auth, return_id).await?;
    let key = idempotency_key(&headers)?;
    let returned = s
        .sales
        .post_return_with_actor(
            s.company.tenant_id,
            return_id,
            req.expected_version,
            &key,
            Some(auth.user_id),
        )
        .await?;
    Ok(Json(sales_json(returned, &auth)?))
}

#[derive(Deserialize)]
pub struct CancelReturnRequest {
    expected_version: i64,
    reason: Option<String>,
}

/// POST /api/v1/sales/returns/{id}/cancel
pub async fn cancel_return(
    State(s): State<AppState>,
    auth: Auth,
    Path(return_id): Path<Uuid>,
    Json(req): Json<CancelReturnRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::SALES_MANAGE)?;
    require_return_write_scope(&s, &auth, return_id).await?;
    let returned = s
        .sales
        .cancel_return_with_actor(
            s.company.tenant_id,
            return_id,
            req.expected_version,
            req.reason,
            Some(auth.user_id),
        )
        .await?;
    Ok(Json(sales_json(returned, &auth)?))
}

#[derive(Deserialize)]
pub struct DeliverRequest {
    /// zero_cut | whole_reel | quantity
    mode: String,
    reel_id: Option<Uuid>,
    planned_length_m: Option<Decimal>,
    actual_length_m: Option<Decimal>,
    loss_length_m: Option<Decimal>,
    tolerance_m: Option<Decimal>,
    /// quantity 模式的分批数量；省略时保持交付订单行全部剩余数量。
    quantity: Option<Decimal>,
}

/// POST /api/v1/sales/orders/{id}/lines/{line_id}/deliver —— 交付一行。
pub async fn deliver_line(
    State(s): State<AppState>,
    auth: Auth,
    Path((order_id, line_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    Json(req): Json<DeliverRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::SALES_MANAGE)?;
    let order = require_order_write_scope(&s, &auth, order_id).await?;
    if !order
        .1
        .iter()
        .any(|line| line.id == line_id && line.sales_order_id == order_id)
    {
        return Err(AppError::NotFound(format!("销售订单行 {line_id}")).into());
    }
    let key = idempotency_key(&headers)?;
    let mode = match req.mode.as_str() {
        "zero_cut" => DeliveryMode::Cut {
            reel_id: req
                .reel_id
                .ok_or_else(|| ApiError::bad_request("零切需要 reel_id"))?,
            planned: req.planned_length_m.unwrap_or_default(),
            actual: req.actual_length_m.unwrap_or_default(),
            loss: req.loss_length_m.unwrap_or_default(),
            tolerance: req.tolerance_m.unwrap_or_default(),
        },
        "whole_reel" => DeliveryMode::WholeReel {
            reel_id: req
                .reel_id
                .ok_or_else(|| ApiError::bad_request("整盘出库需要 reel_id"))?,
        },
        "quantity" => match req.quantity {
            Some(requested) => DeliveryMode::QuantityRequested { requested },
            None => DeliveryMode::Quantity,
        },
        other => {
            return Err(ApiError::bad_request(format!(
                "mode 只能是 zero_cut / whole_reel / quantity，收到 {other}"
            )))
        }
    };
    if let DeliveryMode::Cut { reel_id, .. } | DeliveryMode::WholeReel { reel_id } = &mode {
        require_reel_scope(&s, &auth, *reel_id).await?;
    }
    let (delivered, amount) = s
        .sales
        .deliver_line_with_actor(
            s.company.tenant_id,
            order_id,
            line_id,
            mode,
            &key,
            Some(auth.user_id),
        )
        .await?;
    Ok(Json(sales_json(
        serde_json::json!({ "delivered_qty": delivered, "amount": amount }),
        &auth,
    )?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context(permissions: &[&str]) -> AuthContext {
        AuthContext {
            tenant_id: uuid::Uuid::nil(),
            user_id: uuid::Uuid::nil(),
            display_name: "测试用户".into(),
            permissions: permissions.iter().map(|p| (*p).to_string()).collect(),
            authorization: cablepilot_core::domain::identity::AuthorizationPolicy::unrestricted(),
            team_ids: Vec::new(),
        }
    }

    #[test]
    fn sales_price_redaction_is_independent_of_finance_amount_access() {
        use cablepilot_core::domain::identity::{AccessEffect, FieldPermissionRule};

        let mut denied = context(&[permission::SALES_MANAGE]);
        denied.authorization.field_permissions = vec![
            FieldPermissionRule {
                field: "finance.amount".into(),
                effect: AccessEffect::Allow,
            },
            FieldPermissionRule {
                field: "sales.unit_price".into(),
                effect: AccessEffect::Deny,
            },
        ];
        let value = serde_json::json!({
            "unit_price": "12.500000",
            "original_unit_price": "10.000000",
            "amount": "125.000000",
            "lines": [{ "unit_price": "12.500000" }]
        });
        let redacted = sales_json(value.clone(), &denied).unwrap();
        assert!(redacted.get("unit_price").is_none());
        assert!(redacted.get("original_unit_price").is_none());
        assert!(redacted["lines"][0].get("unit_price").is_none());
        assert_eq!(redacted["amount"], "125.000000");

        let allowed = sales_json(value.clone(), &context(&[permission::SALES_MANAGE])).unwrap();
        assert_eq!(allowed["unit_price"], "12.500000");
        assert_eq!(allowed["original_unit_price"], "10.000000");
        assert_eq!(allowed["lines"][0]["unit_price"], "12.500000");

        let mut price_only = context(&[permission::SALES_MANAGE]);
        price_only.authorization.field_permissions = vec![
            FieldPermissionRule {
                field: "finance.amount".into(),
                effect: AccessEffect::Deny,
            },
            FieldPermissionRule {
                field: "sales.unit_price".into(),
                effect: AccessEffect::Allow,
            },
        ];
        let redacted = sales_json(value, &price_only).unwrap();
        assert_eq!(redacted["unit_price"], "12.500000");
        assert_eq!(redacted["original_unit_price"], "10.000000");
        assert_eq!(redacted["lines"][0]["unit_price"], "12.500000");
        assert!(redacted.get("amount").is_none());
    }

    #[test]
    fn quote_read_create_and_submit_require_sales_manage() {
        let sales = context(&[permission::SALES_MANAGE]);
        let inventory = context(&[permission::INVENTORY_VIEW]);
        let finance = context(&[permission::FINANCE_MANAGE]);
        let unprivileged = context(&[]);

        assert!(require_quote_manage(&sales).is_ok());
        assert!(require_quote_manage(&inventory).is_err());
        assert!(require_quote_manage(&finance).is_err());
        assert!(require_quote_manage(&unprivileged).is_err());
    }

    #[test]
    fn sales_approval_allows_manager_and_admin_but_not_sales_or_finance() {
        let manager = context(&[permission::SALES_MANAGE, permission::FINANCE_MANAGE]);
        let admin = context(&[permission::ADMIN_MANAGE]);
        let sales = context(&[permission::SALES_MANAGE]);
        let finance = context(&[permission::FINANCE_MANAGE]);
        let inventory = context(&[permission::INVENTORY_VIEW]);

        for action in [
            "sales.order.approve",
            "sales.quote.approve",
            "sales.return.approve",
            "sales.return.reject",
            "sales.return.post",
        ] {
            assert!(require_sales_approval(&manager, action).is_ok());
            assert!(require_sales_approval(&admin, action).is_ok());
            assert!(require_sales_approval(&sales, action).is_err());
            assert!(require_sales_approval(&finance, action).is_err());
            assert!(require_sales_approval(&inventory, action).is_err());
        }
    }

    #[test]
    fn sales_return_request_deserializes_real_delivery_line() {
        let delivery_line_id = uuid::Uuid::new_v4();
        let request: CreateReturnRequest = serde_json::from_value(serde_json::json!({
            "customer_id": uuid::Uuid::new_v4(),
            "warehouse_id": uuid::Uuid::new_v4(),
            "note": null,
            "lines": [{
                "delivery_line_id": delivery_line_id,
                "return_qty": "8.250000",
                "reason": "客户退回"
            }]
        }))
        .unwrap();
        assert_eq!(request.lines.len(), 1);
        let line: NewSalesReturnLine = request.lines.into_iter().next().unwrap().into();
        assert_eq!(line.delivery_line_id, delivery_line_id);
        assert_eq!(line.return_qty, Decimal::new(8250000, 6));
        assert_eq!(line.reason, "客户退回");
    }

    #[test]
    fn sales_return_requests_reject_missing_or_invalid_fields() {
        assert!(
            serde_json::from_value::<CreateReturnRequest>(serde_json::json!({
                "customer_id": uuid::Uuid::new_v4(),
                "warehouse_id": uuid::Uuid::new_v4(),
                "lines": [{"delivery_line_id": uuid::Uuid::new_v4(), "return_qty": "1"}]
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<RejectReturnRequest>(serde_json::json!({
                "expected_version": 1
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<ReturnActionRequest>(serde_json::json!({
                "expected_version": 1.5
            }))
            .is_err()
        );
        let cancel: CancelReturnRequest = serde_json::from_value(serde_json::json!({
            "expected_version": 1
        }))
        .unwrap();
        assert!(cancel.reason.is_none());
    }

    #[test]
    fn sales_delivery_query_accepts_optional_order_filter() {
        let order_id = uuid::Uuid::new_v4();
        let query: ListDeliveriesQuery =
            serde_json::from_value(serde_json::json!({ "sales_order_id": order_id })).unwrap();
        assert_eq!(query.sales_order_id, Some(order_id));
        let query: ListDeliveriesQuery = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(query.sales_order_id.is_none());
    }
}
