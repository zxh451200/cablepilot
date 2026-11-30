use crate::auth::{idempotency_key, Auth};
use crate::error::ApiError;
use crate::routes::{
    redact_document_sensitive, redact_purchase_cost, require_company_warehouse, require_object,
    to_json,
};
use crate::state::AppState;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::Json;
use cablepilot_core::domain::identity::{permission, AuthContext};
use cablepilot_core::domain::ids::WarehouseId;
use cablepilot_core::domain::purchase::{
    GoodsReceipt, NewGoodsReceiptLine, NewPurchaseOrderLine, NewPurchaseReturnLine, PurchaseOrder,
    PurchaseReturn,
};
use cablepilot_core::AppError;
use rust_decimal::Decimal;
use serde::Deserialize;
use uuid::Uuid;

fn purchase_response(value: serde_json::Value, auth: &AuthContext) -> serde_json::Value {
    redact_purchase_cost(redact_document_sensitive(value, auth), auth)
}

async fn require_order_scope(
    s: &AppState,
    auth: &AuthContext,
    order_id: Uuid,
) -> Result<PurchaseOrder, ApiError> {
    let (order, _) = s
        .purchase
        .list_orders(s.company.tenant_id)
        .await?
        .into_iter()
        .find(|(order, _)| order.id == order_id)
        .ok_or_else(|| AppError::NotFound(format!("采购订单 {order_id}")))?;
    if order.organization_id != s.company.organization_id {
        return Err(AppError::NotFound(format!("采购订单 {order_id}")).into());
    }
    require_object(
        auth,
        "purchase_order",
        s.company.organization_id,
        Some(order.warehouse_id),
        order.id,
    )?;
    Ok(order)
}

async fn require_return_scope(
    s: &AppState,
    auth: &AuthContext,
    return_id: Uuid,
) -> Result<PurchaseReturn, ApiError> {
    let (document, _) = s
        .purchase
        .get_return(s.company.tenant_id, return_id)
        .await?;
    if document.organization_id != s.company.organization_id {
        return Err(AppError::NotFound(format!("采购退货 {return_id}")).into());
    }
    require_object(
        auth,
        "purchase_return",
        s.company.organization_id,
        Some(document.warehouse_id),
        document.id,
    )?;
    Ok(document)
}

async fn require_receipt_scope(
    s: &AppState,
    auth: &AuthContext,
    receipt_id: Uuid,
) -> Result<GoodsReceipt, ApiError> {
    let (receipt, _) = s
        .purchase
        .list_receipts(s.company.tenant_id)
        .await?
        .into_iter()
        .find(|(receipt, _)| receipt.id == receipt_id)
        .ok_or_else(|| AppError::NotFound(format!("收货单 {receipt_id}")))?;
    if receipt.organization_id != s.company.organization_id {
        return Err(AppError::NotFound(format!("收货单 {receipt_id}")).into());
    }
    require_object(
        auth,
        "goods_receipt",
        s.company.organization_id,
        Some(receipt.warehouse_id),
        receipt.id,
    )?;
    Ok(receipt)
}

/// GET /api/v1/purchase/orders
pub async fn list_orders(
    State(s): State<AppState>,
    auth: Auth,
) -> Result<Json<Vec<serde_json::Value>>, ApiError> {
    auth.require(permission::INVENTORY_VIEW)?;
    let orders = s
        .purchase
        .list_orders(s.company.tenant_id)
        .await?
        .into_iter()
        .filter(|(order, _)| {
            order.organization_id == s.company.organization_id
                && auth.0.allows_object(
                    "purchase_order",
                    s.company.organization_id,
                    Some(order.warehouse_id),
                    None,
                    &[],
                    order.id,
                )
        })
        .map(|order| to_json(order).map(|value| purchase_response(value, &auth.0)))
        .collect::<Result<Vec<_>, ApiError>>()?;
    Ok(Json(orders))
}

#[derive(Deserialize)]
pub struct CreateOrderRequest {
    supplier_id: Uuid,
    warehouse_id: Uuid,
    note: Option<String>,
    lines: Vec<CreateOrderLine>,
}

#[derive(Deserialize)]
pub struct CreateOrderLine {
    sku_id: Uuid,
    reel_count: u32,
    expected_length_m: Decimal,
    unit_cost: Decimal,
}

/// POST /api/v1/purchase/orders —— 建采购订单（草稿）。
pub async fn create_order(
    State(s): State<AppState>,
    auth: Auth,
    Json(req): Json<CreateOrderRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::PURCHASE_MANAGE)?;
    require_company_warehouse(&s, &auth.0, "purchase_order", req.warehouse_id).await?;
    let lines = req
        .lines
        .into_iter()
        .map(|line| NewPurchaseOrderLine {
            sku_id: line.sku_id,
            reel_count: line.reel_count,
            expected_length: line.expected_length_m,
            unit_cost: line.unit_cost,
        })
        .collect();
    let order = s
        .purchase
        .create_order(
            s.company.tenant_id,
            s.company.organization_id,
            req.supplier_id,
            req.warehouse_id,
            lines,
            req.note,
        )
        .await?;
    Ok(Json(purchase_response(to_json(order)?, &auth.0)))
}

#[derive(Deserialize)]
pub struct OrderActionRequest {
    expected_version: i64,
}

/// POST /api/v1/purchase/orders/{id}/confirm
pub async fn confirm_order(
    State(s): State<AppState>,
    auth: Auth,
    Path(order_id): Path<Uuid>,
    Json(req): Json<OrderActionRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::PURCHASE_MANAGE)?;
    require_order_scope(&s, &auth.0, order_id).await?;
    let order = s
        .purchase
        .confirm_order(s.company.tenant_id, order_id, req.expected_version)
        .await?;
    Ok(Json(purchase_response(to_json(order)?, &auth.0)))
}

/// POST /api/v1/purchase/orders/{id}/cancel
pub async fn cancel_order(
    State(s): State<AppState>,
    auth: Auth,
    Path(order_id): Path<Uuid>,
    Json(req): Json<OrderActionRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::PURCHASE_MANAGE)?;
    require_order_scope(&s, &auth.0, order_id).await?;
    let order = s
        .purchase
        .cancel_order(s.company.tenant_id, order_id, req.expected_version)
        .await?;
    Ok(Json(purchase_response(to_json(order)?, &auth.0)))
}

/// GET /api/v1/purchase/returns
pub async fn list_returns(
    State(s): State<AppState>,
    auth: Auth,
) -> Result<Json<Vec<serde_json::Value>>, ApiError> {
    auth.require(permission::INVENTORY_VIEW)?;
    let returns = s
        .purchase
        .list_returns(s.company.tenant_id)
        .await?
        .into_iter()
        .filter(|(document, _)| {
            document.organization_id == s.company.organization_id
                && auth.0.allows_object(
                    "purchase_return",
                    s.company.organization_id,
                    Some(document.warehouse_id),
                    None,
                    &[],
                    document.id,
                )
        })
        .map(|document| to_json(document).map(|value| purchase_response(value, &auth.0)))
        .collect::<Result<Vec<_>, ApiError>>()?;
    Ok(Json(returns))
}

#[derive(Deserialize)]
pub struct CreateReturnRequest {
    warehouse_id: Uuid,
    note: Option<String>,
    lines: Vec<CreateReturnLine>,
}

#[derive(Deserialize)]
pub struct CreateReturnLine {
    receipt_line_id: Uuid,
    reel_id: Option<Uuid>,
    return_qty: Decimal,
    reason: String,
}

impl From<CreateReturnLine> for NewPurchaseReturnLine {
    fn from(line: CreateReturnLine) -> Self {
        Self {
            receipt_line_id: line.receipt_line_id,
            reel_id: line.reel_id,
            return_qty: line.return_qty,
            reason: line.reason,
        }
    }
}

async fn require_return_source_scopes(
    s: &AppState,
    auth: &AuthContext,
    receipt_line_ids: &[Uuid],
    warehouse_id: WarehouseId,
) -> Result<(), ApiError> {
    let receipts = s.purchase.list_receipts(s.company.tenant_id).await?;
    for receipt_line_id in receipt_line_ids {
        let receipt = receipts
            .iter()
            .find(|(_, lines)| lines.iter().any(|line| line.id == *receipt_line_id))
            .map(|(receipt, _)| receipt)
            .ok_or_else(|| AppError::NotFound(format!("原收货行 {receipt_line_id}")))?;
        if receipt.organization_id != s.company.organization_id {
            return Err(AppError::NotFound(format!("原收货行 {receipt_line_id}")).into());
        }
        require_object(
            auth,
            "goods_receipt",
            s.company.organization_id,
            Some(receipt.warehouse_id),
            receipt.id,
        )?;
        if receipt.warehouse_id != warehouse_id {
            return Err(AppError::Validation("退货仓库必须与原收货仓库一致".into()).into());
        }
    }
    Ok(())
}

/// POST /api/v1/purchase/returns —— 从已过账收货行创建采购退货草稿。
pub async fn create_return(
    State(s): State<AppState>,
    auth: Auth,
    Json(req): Json<CreateReturnRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::PURCHASE_MANAGE)?;
    require_company_warehouse(&s, &auth.0, "purchase_return", req.warehouse_id).await?;
    let receipt_line_ids = req
        .lines
        .iter()
        .map(|line| line.receipt_line_id)
        .collect::<Vec<_>>();
    require_return_source_scopes(&s, &auth.0, &receipt_line_ids, req.warehouse_id).await?;
    let lines = req.lines.into_iter().map(Into::into).collect();
    let returned = s
        .purchase
        .create_return(
            s.company.tenant_id,
            s.company.organization_id,
            req.warehouse_id,
            lines,
            req.note,
        )
        .await?;
    Ok(Json(purchase_response(to_json(returned)?, &auth.0)))
}

/// GET /api/v1/purchase/returns/{id}
pub async fn get_return(
    State(s): State<AppState>,
    auth: Auth,
    Path(return_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::INVENTORY_VIEW)?;
    require_return_scope(&s, &auth.0, return_id).await?;
    let returned = s
        .purchase
        .get_return(s.company.tenant_id, return_id)
        .await?;
    Ok(Json(purchase_response(to_json(returned)?, &auth.0)))
}

#[derive(Deserialize)]
pub struct UpdateReturnRequest {
    expected_version: i64,
    note: Option<String>,
    lines: Vec<CreateReturnLine>,
}

/// PUT /api/v1/purchase/returns/{id} —— 整单替换草稿退货行并更新备注。
pub async fn update_return(
    State(s): State<AppState>,
    auth: Auth,
    Path(return_id): Path<Uuid>,
    Json(req): Json<UpdateReturnRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::PURCHASE_MANAGE)?;
    let document = require_return_scope(&s, &auth.0, return_id).await?;
    let receipt_line_ids = req
        .lines
        .iter()
        .map(|line| line.receipt_line_id)
        .collect::<Vec<_>>();
    require_return_source_scopes(&s, &auth.0, &receipt_line_ids, document.warehouse_id).await?;
    let lines = req.lines.into_iter().map(Into::into).collect();
    let returned = s
        .purchase
        .update_return(
            s.company.tenant_id,
            return_id,
            lines,
            req.note,
            req.expected_version,
        )
        .await?;
    Ok(Json(purchase_response(to_json(returned)?, &auth.0)))
}

#[derive(Deserialize)]
pub struct ReturnActionRequest {
    expected_version: i64,
}

/// POST /api/v1/purchase/returns/{id}/submit —— 提交审批，状态仍为 draft。
pub async fn submit_return(
    State(s): State<AppState>,
    auth: Auth,
    Path(return_id): Path<Uuid>,
    Json(req): Json<ReturnActionRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::PURCHASE_MANAGE)?;
    require_return_scope(&s, &auth.0, return_id).await?;
    let document = s
        .purchase
        .submit_return_for_approval(
            s.company.tenant_id,
            return_id,
            req.expected_version,
            Some(auth.user_id),
        )
        .await?;
    Ok(Json(purchase_response(to_json(document)?, &auth.0)))
}

/// POST /api/v1/purchase/returns/{id}/approve
pub async fn approve_return(
    State(s): State<AppState>,
    auth: Auth,
    Path(return_id): Path<Uuid>,
    Json(req): Json<ReturnActionRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_purchase_return_post(&auth, "purchase.return.approve")?;
    require_return_scope(&s, &auth.0, return_id).await?;
    let document = s
        .purchase
        .approve_return(
            s.company.tenant_id,
            return_id,
            req.expected_version,
            Some(auth.user_id),
        )
        .await?;
    Ok(Json(purchase_response(to_json(document)?, &auth.0)))
}

/// 采购退货过账同时冲减库存成本与应付，不允许仅有采购权限的操作人执行。
fn require_purchase_return_post(auth: &AuthContext, action: &str) -> Result<(), ApiError> {
    if auth.can(permission::ADMIN_MANAGE)
        || (auth.can(permission::PURCHASE_MANAGE) && auth.can(permission::FINANCE_MANAGE))
    {
        Ok(())
    } else {
        Err(cablepilot_core::AppError::Validation(format!(
            "没有权限：{action}（需要采购与财务管理权限或管理员）"
        ))
        .into())
    }
}

/// POST /api/v1/purchase/returns/{id}/post —— 原子过账，必须携带 Idempotency-Key。
pub async fn post_return(
    State(s): State<AppState>,
    auth: Auth,
    Path(return_id): Path<Uuid>,
    headers: HeaderMap,
    Json(req): Json<ReturnActionRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_purchase_return_post(&auth, "purchase.return.post")?;
    require_return_scope(&s, &auth.0, return_id).await?;
    let key = idempotency_key(&headers)?;
    let result = s
        .purchase
        .post_return(
            s.company.tenant_id,
            return_id,
            req.expected_version,
            &key,
            Some(auth.user_id),
        )
        .await?;
    Ok(Json(purchase_response(to_json(result)?, &auth.0)))
}

/// POST /api/v1/purchase/returns/{id}/cancel
pub async fn cancel_return(
    State(s): State<AppState>,
    auth: Auth,
    Path(return_id): Path<Uuid>,
    Json(req): Json<ReturnActionRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::PURCHASE_MANAGE)?;
    require_return_scope(&s, &auth.0, return_id).await?;
    let document = s
        .purchase
        .cancel_return(
            s.company.tenant_id,
            return_id,
            req.expected_version,
            Some(auth.user_id),
        )
        .await?;
    Ok(Json(purchase_response(to_json(document)?, &auth.0)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::AppState;
    use axum::extract::Extension;
    use axum::response::IntoResponse;
    use cablepilot_core::ai::AiToolRegistry;
    use cablepilot_core::domain::identity::{
        AccessEffect, AuthorizationPolicy, DataScopeRule, FieldPermissionRule, ScopeType,
    };
    use cablepilot_core::domain::ids::new_id;
    use cablepilot_core::domain::inventory::{BalanceKey, InventoryBalance};
    use cablepilot_core::domain::purchase::{GoodsReceipt, GoodsReceiptLine, GoodsReceiptStatus};
    use cablepilot_core::domain::quantity::{Meters, Money};
    use cablepilot_core::domain::reel::QualityStatus;
    use cablepilot_core::export::ExportService;
    use cablepilot_core::repository::Database;
    use cablepilot_core::services::{
        AttachmentService, FinanceService, FulfillmentService, IdentityService, InventoryService,
        PartnerService, PurchaseService, QualityService, SalesService, SetupService,
    };
    use cablepilot_storage::{FileSystemAttachmentStore, SqliteDatabase};
    use serde_json::json;
    use std::sync::Arc;

    fn context(permissions: &[&str]) -> AuthContext {
        AuthContext {
            tenant_id: uuid::Uuid::nil(),
            user_id: uuid::Uuid::nil(),
            display_name: "测试用户".into(),
            permissions: permissions.iter().map(|p| (*p).to_string()).collect(),
            authorization: AuthorizationPolicy::unrestricted(),
            team_ids: Vec::new(),
        }
    }

    fn error_status(error: ApiError) -> axum::http::StatusCode {
        error.into_response().status()
    }

    #[test]
    fn purchase_price_redaction_is_independent_of_finance_amount_access() {
        let mut price_only = context(&[permission::PURCHASE_MANAGE]);
        price_only.authorization.field_permissions = vec![
            FieldPermissionRule {
                field: "finance.amount".into(),
                effect: AccessEffect::Deny,
            },
            FieldPermissionRule {
                field: "purchase_price".into(),
                effect: AccessEffect::Allow,
            },
        ];
        let redacted = purchase_response(
            json!({
                "unit_price": "12.500000",
                "purchase_price": "10.000000",
                "recent_purchase_price": "9.500000",
                "amount": "125.000000"
            }),
            &price_only,
        );
        assert_eq!(redacted["unit_price"], "12.500000");
        assert_eq!(redacted["purchase_price"], "10.000000");
        assert_eq!(redacted["recent_purchase_price"], "9.500000");
        assert!(redacted.get("amount").is_none());
    }

    struct PurchaseRouteTestState {
        state: AppState,
        company: cablepilot_core::domain::master::Company,
        warehouse_id: WarehouseId,
        receipt_id: Uuid,
        receipt_line_id: Uuid,
        _attachments: tempfile::TempDir,
    }

    async fn purchase_route_test_state() -> PurchaseRouteTestState {
        let db = Arc::new(SqliteDatabase::open_in_memory().await.unwrap());
        let setup = SetupService::new(db.clone());
        let company = setup.create_company("采购退货授权测试").await.unwrap();
        let warehouse = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
        let sku = setup
            .create_sku(company.tenant_id, "PR-AUTH-SKU", "退货授权商品", false)
            .await
            .unwrap();
        let mut receipt = GoodsReceipt::new(
            company.tenant_id,
            company.organization_id,
            "GR-AUTH-001".into(),
            None,
            None,
            warehouse.id,
            None,
        );
        receipt.status = GoodsReceiptStatus::Posted;
        let line = GoodsReceiptLine {
            id: new_id(),
            tenant_id: company.tenant_id,
            goods_receipt_id: receipt.id,
            line_no: 1,
            purchase_order_line_id: None,
            sku_id: sku.id,
            reel_code: String::new(),
            lot_code: Some("PR-AUTH-LOT".into()),
            received_length: Meters::positive(Decimal::from(10), "received_length").unwrap(),
            cost_value: Money::new(Decimal::from(100), "cost_value").unwrap(),
            quality_status: QualityStatus::Released,
        };
        let balance = InventoryBalance {
            key: BalanceKey {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                warehouse_id: warehouse.id,
                location_id: None,
                sku_id: sku.id,
                reel_id: None,
                lot_code: line.lot_code.clone(),
                quality_status: QualityStatus::Released.as_code().into(),
            },
            on_hand: Decimal::from(10),
            reserved: Decimal::ZERO,
            blocked: Decimal::ZERO,
            version: 0,
        };
        let mut tx = db.begin().await.unwrap();
        tx.insert_goods_receipt(&receipt, std::slice::from_ref(&line))
            .await
            .unwrap();
        tx.save_balance(&balance).await.unwrap();
        tx.commit().await.unwrap();

        let attachments = tempfile::tempdir().unwrap();
        let attachment_objects = Arc::new(
            FileSystemAttachmentStore::new(attachments.path())
                .await
                .unwrap(),
        );
        let state = AppState {
            company: company.clone(),
            setup,
            inventory: InventoryService::new(db.clone()),
            fulfillment: FulfillmentService::new(db.clone(), InventoryService::new(db.clone())),
            shipments: cablepilot_core::services::ShipmentService::new(db.clone()),
            partners: PartnerService::new(db.clone()),
            purchase: PurchaseService::new(db.clone(), InventoryService::new(db.clone())),
            sales: SalesService::new(db.clone(), InventoryService::new(db.clone())),
            finance: FinanceService::new(db.clone()),
            quality: QualityService::new(db.clone()),
            attachments: AttachmentService::new(db.clone(), attachment_objects),
            upload_slots: Arc::new(tokio::sync::Semaphore::new(2)),
            ai_tools: AiToolRegistry::new(db.clone()),
            export: ExportService::new(db.clone()),
            export_dir: std::env::temp_dir().to_string_lossy().into_owned(),
            identity: IdentityService::new(db),
            bootstrap_token: None,
            bootstrap_context: AuthContext {
                tenant_id: company.tenant_id,
                user_id: Uuid::nil(),
                display_name: "测试管理员".into(),
                permissions: permission::ALL.iter().map(|p| p.to_string()).collect(),
                authorization: AuthorizationPolicy::unrestricted(),
                team_ids: Vec::new(),
            },
        };
        PurchaseRouteTestState {
            state,
            company,
            warehouse_id: warehouse.id,
            receipt_id: receipt.id,
            receipt_line_id: line.id,
            _attachments: attachments,
        }
    }

    fn assert_no_finance_or_cost_fields(value: &serde_json::Value) {
        match value {
            serde_json::Value::Object(object) => {
                for field in [
                    "amount",
                    "settled_amount",
                    "total_amount",
                    "unit_cost",
                    "cost_value",
                    "cost_out",
                    "returned_cost",
                ] {
                    assert!(
                        object.get(field).is_none(),
                        "敏感字段 {field} 泄露：{value}"
                    );
                }
                for child in object.values() {
                    assert_no_finance_or_cost_fields(child);
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    assert_no_finance_or_cost_fields(item);
                }
            }
            _ => {}
        }
    }

    #[tokio::test]
    async fn purchase_return_create_update_check_receipt_scope_and_post_redacts_nested_amounts() {
        let test = purchase_route_test_state().await;
        let source_denied = AuthContext {
            tenant_id: test.company.tenant_id,
            user_id: new_id(),
            display_name: "受限采购".into(),
            permissions: vec![permission::PURCHASE_MANAGE.into()],
            authorization: AuthorizationPolicy {
                team_ids: Vec::new(),
                data_scopes: vec![
                    DataScopeRule::allow("*", ScopeType::Tenant, None),
                    DataScopeRule::deny(
                        "goods_receipt",
                        ScopeType::Explicit,
                        Some(test.receipt_id.to_string()),
                    ),
                ],
                field_permissions: vec![FieldPermissionRule {
                    field: "*".into(),
                    effect: AccessEffect::Allow,
                }],
            },
        };
        let create_request = CreateReturnRequest {
            warehouse_id: test.warehouse_id,
            note: None,
            lines: vec![CreateReturnLine {
                receipt_line_id: test.receipt_line_id,
                reel_id: None,
                return_qty: Decimal::from(4),
                reason: "授权测试".into(),
            }],
        };
        let denied = create_return(
            State(test.state.clone()),
            Extension(source_denied.clone()),
            Json(create_request),
        )
        .await
        .unwrap_err();
        assert_eq!(error_status(denied), axum::http::StatusCode::FORBIDDEN);

        let (document, _) = test
            .state
            .purchase
            .create_return(
                test.company.tenant_id,
                test.company.organization_id,
                test.warehouse_id,
                vec![NewPurchaseReturnLine {
                    receipt_line_id: test.receipt_line_id,
                    reel_id: None,
                    return_qty: Decimal::from(4),
                    reason: "授权测试".into(),
                }],
                None,
            )
            .await
            .unwrap();
        let denied = update_return(
            State(test.state.clone()),
            Extension(source_denied),
            Path(document.id),
            Json(UpdateReturnRequest {
                expected_version: document.version,
                note: None,
                lines: vec![CreateReturnLine {
                    receipt_line_id: test.receipt_line_id,
                    reel_id: None,
                    return_qty: Decimal::from(3),
                    reason: "修改授权测试".into(),
                }],
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(error_status(denied), axum::http::StatusCode::FORBIDDEN);

        test.state
            .purchase
            .submit_return_for_approval(test.company.tenant_id, document.id, document.version, None)
            .await
            .unwrap();
        let approved = test
            .state
            .purchase
            .approve_return(test.company.tenant_id, document.id, document.version, None)
            .await
            .unwrap();
        let redacted_auth = AuthContext {
            tenant_id: test.company.tenant_id,
            user_id: new_id(),
            display_name: "金额成本受限".into(),
            permissions: vec![
                permission::PURCHASE_MANAGE.into(),
                permission::FINANCE_MANAGE.into(),
            ],
            authorization: AuthorizationPolicy {
                team_ids: Vec::new(),
                data_scopes: vec![DataScopeRule::allow("*", ScopeType::Tenant, None)],
                field_permissions: vec![
                    FieldPermissionRule {
                        field: "*".into(),
                        effect: AccessEffect::Allow,
                    },
                    FieldPermissionRule {
                        field: "inventory.cost".into(),
                        effect: AccessEffect::Deny,
                    },
                    FieldPermissionRule {
                        field: "finance.amount".into(),
                        effect: AccessEffect::Deny,
                    },
                ],
            },
        };
        let mut headers = HeaderMap::new();
        headers.insert("idempotency-key", "pr-auth-post".parse().unwrap());
        let response = match post_return(
            State(test.state.clone()),
            Extension(redacted_auth),
            Path(document.id),
            headers,
            Json(ReturnActionRequest {
                expected_version: approved.version,
            }),
        )
        .await
        {
            Ok(response) => response,
            Err(error) => {
                let response = error.into_response();
                let status = response.status();
                let (_, body) = response.into_parts();
                let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
                panic!(
                    "采购退货过账失败 {status}: {}",
                    String::from_utf8_lossy(&bytes)
                );
            }
        };
        assert_no_finance_or_cost_fields(&response.0);
        assert!(response.0["credit_note"].get("amount").is_none());
        assert!(response.0["credit_note"].get("settled_amount").is_none());

        let credit_note = test
            .state
            .finance
            .list_documents(test.company.tenant_id, test.company.organization_id)
            .await
            .unwrap()
            .into_iter()
            .find(|credit| credit.source_document_id == document.id)
            .unwrap();
        assert_eq!(credit_note.amount.value(), Decimal::from(-40));
    }

    #[test]
    fn purchase_return_approval_and_post_require_purchase_and_finance_or_admin() {
        let manager = context(&[permission::PURCHASE_MANAGE, permission::FINANCE_MANAGE]);
        let admin = context(&[permission::ADMIN_MANAGE]);
        let purchase = context(&[permission::PURCHASE_MANAGE]);
        let finance = context(&[permission::FINANCE_MANAGE]);

        for action in ["purchase.return.approve", "purchase.return.post"] {
            assert!(require_purchase_return_post(&manager, action).is_ok());
            assert!(require_purchase_return_post(&admin, action).is_ok());
            for denied in [&purchase, &finance, &context(&[])] {
                let error = require_purchase_return_post(denied, action).unwrap_err();
                assert_eq!(error_status(error), axum::http::StatusCode::FORBIDDEN);
            }
        }
    }

    #[test]
    fn purchase_return_post_idempotency_key_rejects_missing_blank_and_overlong() {
        let missing = HeaderMap::new();
        assert_eq!(
            error_status(idempotency_key(&missing).unwrap_err()),
            axum::http::StatusCode::BAD_REQUEST
        );

        for value in ["", "   ", &"x".repeat(201)] {
            let mut headers = HeaderMap::new();
            headers.insert("idempotency-key", value.parse().unwrap());
            assert_eq!(
                error_status(idempotency_key(&headers).unwrap_err()),
                axum::http::StatusCode::BAD_REQUEST
            );
        }

        let mut headers = HeaderMap::new();
        headers.insert("idempotency-key", " return-post-1 ".parse().unwrap());
        assert_eq!(
            idempotency_key(&headers).unwrap_or_else(|_| panic!("合法幂等键不应失败")),
            "return-post-1"
        );
    }

    #[test]
    fn purchase_return_request_deserializes_source_line_and_decimal_string() {
        let receipt_line_id = new_id();
        let reel_id = new_id();
        let request: CreateReturnRequest = serde_json::from_value(json!({
            "warehouse_id": new_id(),
            "note": null,
            "lines": [{
                "receipt_line_id": receipt_line_id,
                "reel_id": reel_id,
                "return_qty": "12.500000",
                "reason": "质量退货"
            }]
        }))
        .unwrap();
        assert_eq!(request.lines.len(), 1);
        let line: NewPurchaseReturnLine = request.lines.into_iter().next().unwrap().into();
        assert_eq!(line.receipt_line_id, receipt_line_id);
        assert_eq!(line.reel_id, Some(reel_id));
        assert_eq!(line.return_qty, Decimal::new(12500000, 6));
        assert_eq!(line.reason, "质量退货");
    }

    #[test]
    fn purchase_return_requests_reject_missing_or_invalid_fields() {
        assert!(serde_json::from_value::<CreateReturnRequest>(json!({
            "warehouse_id": new_id(),
            "lines": [{"receipt_line_id": new_id(), "return_qty": "1"}]
        }))
        .is_err());
        assert!(serde_json::from_value::<UpdateReturnRequest>(json!({
            "note": null,
            "lines": []
        }))
        .is_err());
        assert!(serde_json::from_value::<ReturnActionRequest>(json!({
            "expected_version": "1"
        }))
        .is_err());
    }
}

/// GET /api/v1/purchase/receipts
pub async fn list_receipts(
    State(s): State<AppState>,
    auth: Auth,
) -> Result<Json<Vec<serde_json::Value>>, ApiError> {
    if !auth.can(permission::INVENTORY_VIEW) && !auth.can(permission::INVENTORY_RECEIVE) {
        return Err(cablepilot_core::AppError::Forbidden("缺少库存查看或入库权限".into()).into());
    }
    let receipts = s
        .purchase
        .list_receipts(s.company.tenant_id)
        .await?
        .into_iter()
        .filter(|(receipt, _)| {
            receipt.organization_id == s.company.organization_id
                && auth.0.allows_object(
                    "goods_receipt",
                    s.company.organization_id,
                    Some(receipt.warehouse_id),
                    None,
                    &[],
                    receipt.id,
                )
        })
        .map(|receipt| to_json(receipt).map(|value| purchase_response(value, &auth.0)))
        .collect::<Result<Vec<_>, ApiError>>()?;
    Ok(Json(receipts))
}

#[derive(Deserialize)]
pub struct CreateReceiptRequest {
    purchase_order_id: Option<Uuid>,
    warehouse_id: Uuid,
    note: Option<String>,
    lines: Vec<CreateReceiptLine>,
}

#[derive(Deserialize)]
pub struct CreateReceiptLine {
    purchase_order_line_id: Option<Uuid>,
    sku_id: Uuid,
    reel_code: String,
    lot_code: Option<String>,
    received_length_m: Decimal,
    cost_value: Decimal,
    quality_status: cablepilot_core::domain::reel::QualityStatus,
}

/// POST /api/v1/purchase/receipts —— 创建收货单（草稿）。
pub async fn create_receipt(
    State(s): State<AppState>,
    auth: Auth,
    Json(req): Json<CreateReceiptRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::INVENTORY_RECEIVE)?;
    require_company_warehouse(&s, &auth.0, "goods_receipt", req.warehouse_id).await?;
    if let Some(order_id) = req.purchase_order_id {
        let order = require_order_scope(&s, &auth.0, order_id).await?;
        if order.warehouse_id != req.warehouse_id {
            return Err(AppError::Validation("收货仓库必须与采购订单仓库一致".into()).into());
        }
    }
    let lines = req
        .lines
        .into_iter()
        .map(|line| NewGoodsReceiptLine {
            purchase_order_line_id: line.purchase_order_line_id,
            sku_id: line.sku_id,
            reel_code: line.reel_code,
            lot_code: line.lot_code,
            received_length: line.received_length_m,
            cost_value: line.cost_value,
            quality_status: line.quality_status,
        })
        .collect();
    let receipt = s
        .purchase
        .create_receipt(
            s.company.tenant_id,
            s.company.organization_id,
            req.purchase_order_id,
            req.warehouse_id,
            lines,
            req.note,
        )
        .await?;
    Ok(Json(purchase_response(to_json(receipt)?, &auth.0)))
}

/// POST /api/v1/purchase/receipts/{id}/post —— 过账：入库 + 订单核销 + 应付形成。
pub async fn post_receipt(
    State(s): State<AppState>,
    auth: Auth,
    Path(receipt_id): Path<Uuid>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::INVENTORY_RECEIVE)?;
    require_receipt_scope(&s, &auth.0, receipt_id).await?;
    let key = idempotency_key(&headers)?;
    let (postings, amount) = s
        .purchase
        .post_receipt(s.company.tenant_id, receipt_id, &key)
        .await?;
    Ok(Json(purchase_response(
        serde_json::json!({
            "posted_lines": postings.len(),
            "total_amount": amount,
        }),
        &auth.0,
    )))
}
