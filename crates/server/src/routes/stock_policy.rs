//! #57 安全库存：仓库补货策略、告警 episode、采购建议与采购申请草稿。
//!
//! 租户、组织和操作人只从服务端认证上下文注入；SKU 阈值仍由独立 SKU 维护接口
//! 负责。规划响应复用既有 warehouse / sku / reel 数据范围与成本、采购价脱敏。

use crate::auth::{idempotency_key, Auth};
use crate::error::ApiError;
use crate::routes::{redact_purchase_cost, require_company_warehouse, require_object, to_json};
use crate::state::AppState;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::Extension;
use axum::Json;
use cablepilot_core::domain::identity::{permission, AuthContext};
use cablepilot_core::domain::ids::{DocumentId, SkuId, WarehouseId};
use cablepilot_core::domain::master::Sku;
use cablepilot_core::domain::reel::CableReel;
use cablepilot_core::domain::stock_policy::StockAlertStatus;
use cablepilot_core::domain::DomainError;
use cablepilot_core::services::stock_policy::{
    AcknowledgeStockAlertCommand, ConvertPurchaseSuggestionCommand, RefreshStockPlanningCommand,
    SaveStockPolicyCommand, StockPlanningService, StockRefreshResult,
};
use cablepilot_core::AppError;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::OffsetDateTime;

const WAREHOUSE_RESOURCE: &str = "warehouse";

fn response<T: Serialize>(value: T, auth: &AuthContext) -> Result<Json<Value>, ApiError> {
    Ok(Json(redact_purchase_cost(to_json(value)?, auth)))
}

/// 仓库策略、告警和建议都复用既有资源目录，不引入未登记的授权资源。
fn dimension_allowed(
    auth: &AuthContext,
    organization_id: cablepilot_core::domain::ids::OrganizationId,
    warehouse_id: WarehouseId,
    sku_id: SkuId,
) -> bool {
    auth.allows_warehouse(WAREHOUSE_RESOURCE, organization_id, warehouse_id)
        && auth.allows_object(
            WAREHOUSE_RESOURCE,
            organization_id,
            Some(warehouse_id),
            None,
            &[],
            warehouse_id,
        )
        && auth.allows_object("sku", organization_id, None, None, &[], sku_id)
}

fn reel_evidence_allowed(
    auth: &AuthContext,
    organization_id: cablepilot_core::domain::ids::OrganizationId,
    sku: &Sku,
    warehouse_id: WarehouseId,
    reels: &[CableReel],
) -> bool {
    if !sku.reel_tracked {
        return true;
    }
    auth.allows_warehouse("reel", organization_id, warehouse_id)
        && reels
            .iter()
            .filter(|reel| reel.warehouse_id == warehouse_id && reel.sku_id == sku.id)
            .all(|reel| {
                auth.allows_object(
                    "reel",
                    organization_id,
                    Some(warehouse_id),
                    None,
                    &[],
                    reel.id,
                )
            })
}

async fn require_dimension_scope(
    state: &AppState,
    auth: &AuthContext,
    warehouse_id: WarehouseId,
    sku_id: SkuId,
    inventory_evidence: bool,
) -> Result<Sku, ApiError> {
    require_company_warehouse(state, auth, WAREHOUSE_RESOURCE, warehouse_id).await?;
    require_object(
        auth,
        WAREHOUSE_RESOURCE,
        state.company.organization_id,
        Some(warehouse_id),
        warehouse_id,
    )?;
    let sku = state.setup.get_sku(state.company.tenant_id, sku_id).await?;
    require_object(auth, "sku", state.company.organization_id, None, sku.id)?;
    if inventory_evidence && sku.reel_tracked {
        let reels = state.inventory.list_reels(state.company.tenant_id).await?;
        if !reel_evidence_allowed(
            auth,
            state.company.organization_id,
            &sku,
            warehouse_id,
            &reels,
        ) {
            return Err(AppError::Forbidden(format!(
                "当前授权范围不含仓库 {warehouse_id} 的盘号库存证据"
            ))
            .into());
        }
    }
    Ok(sku)
}

fn require_planning_write(auth: &AuthContext) -> Result<(), ApiError> {
    if auth.can(permission::INVENTORY_ADJUST) || auth.can(permission::PURCHASE_MANAGE) {
        Ok(())
    } else {
        Err(AppError::Validation(
            "没有权限：inventory.adjust 或 purchase.order.manage（需要管理员分配角色）".into(),
        )
        .into())
    }
}

/// 核心用 BalanceInvariant 表达确认 CAS；HTTP 边界必须映射为 409，而不是 500。
fn planning_error(error: AppError, acknowledging: bool) -> ApiError {
    match &error {
        AppError::NotFound(detail) if acknowledging && detail.contains("告警 episode 不存在") => {
            AppError::Conflict(detail.clone()).into()
        }
        AppError::Domain(DomainError::BalanceInvariant(detail))
            if acknowledging
                && (detail.contains("CAS 失败")
                    || detail.contains("只有 open 告警可以确认")
                    || detail.contains("episode 编号必须大于 0")) =>
        {
            AppError::Conflict(detail.clone()).into()
        }
        _ => error.into(),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavePolicyRequest {
    target_stock: Decimal,
    min_order_qty: Decimal,
    order_multiple: Decimal,
    lead_time_days: u32,
    enabled: bool,
    #[serde(default)]
    expected_version: Option<i64>,
    reason: String,
}

/// PUT /api/v1/stock-policies/{warehouse_id}/{sku_id}
pub async fn save_policy(
    State(state): State<AppState>,
    auth: Auth,
    Extension(planning): Extension<StockPlanningService>,
    Path((warehouse_id, sku_id)): Path<(WarehouseId, SkuId)>,
    headers: HeaderMap,
    Json(request): Json<SavePolicyRequest>,
) -> Result<Json<Value>, ApiError> {
    auth.require(permission::PURCHASE_MANAGE)?;
    require_dimension_scope(&state, &auth.0, warehouse_id, sku_id, true).await?;
    let policy = planning
        .save_policy(SaveStockPolicyCommand {
            tenant_id: state.company.tenant_id,
            organization_id: state.company.organization_id,
            warehouse_id,
            sku_id,
            target_stock: request.target_stock,
            min_order_qty: request.min_order_qty,
            order_multiple: request.order_multiple,
            lead_time_days: request.lead_time_days,
            enabled: request.enabled,
            expected_version: request.expected_version,
            actor_user_id: auth.user_id,
            reason: request.reason,
            idempotency_key: idempotency_key(&headers)?,
        })
        .await
        .map_err(|error| planning_error(error, false))?;
    response(policy, &auth.0)
}

/// GET /api/v1/stock-policies
pub async fn list_policies(
    State(state): State<AppState>,
    auth: Auth,
    Extension(planning): Extension<StockPlanningService>,
) -> Result<Json<Vec<Value>>, ApiError> {
    auth.require(permission::INVENTORY_VIEW)?;
    let warehouses = state.setup.warehouses(state.company.tenant_id).await?;
    let skus = state.setup.skus(state.company.tenant_id).await?;
    let reels = state.inventory.list_reels(state.company.tenant_id).await?;
    let mut values = Vec::new();
    for policy in planning
        .list_policies(state.company.tenant_id, state.company.organization_id)
        .await?
    {
        let Some(warehouse) = warehouses
            .iter()
            .find(|warehouse| warehouse.id == policy.warehouse_id)
        else {
            continue;
        };
        let Some(sku) = skus.iter().find(|sku| sku.id == policy.sku_id) else {
            continue;
        };
        if warehouse.organization_id != state.company.organization_id
            || !dimension_allowed(
                &auth.0,
                state.company.organization_id,
                policy.warehouse_id,
                policy.sku_id,
            )
            || !reel_evidence_allowed(
                &auth.0,
                state.company.organization_id,
                sku,
                policy.warehouse_id,
                &reels,
            )
        {
            continue;
        }
        values.push(redact_purchase_cost(to_json(policy)?, &auth.0));
    }
    Ok(Json(values))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefreshRequest {
    #[serde(with = "time::serde::rfc3339")]
    as_of: OffsetDateTime,
}

/// POST /api/v1/stock-planning/{warehouse_id}/{sku_id}/refresh
pub async fn refresh(
    State(state): State<AppState>,
    auth: Auth,
    Extension(planning): Extension<StockPlanningService>,
    Path((warehouse_id, sku_id)): Path<(WarehouseId, SkuId)>,
    headers: HeaderMap,
    Json(request): Json<RefreshRequest>,
) -> Result<Json<Value>, ApiError> {
    require_planning_write(&auth.0)?;
    require_dimension_scope(&state, &auth.0, warehouse_id, sku_id, true).await?;
    let result: StockRefreshResult = planning
        .refresh(RefreshStockPlanningCommand {
            tenant_id: state.company.tenant_id,
            organization_id: state.company.organization_id,
            warehouse_id,
            sku_id,
            as_of: request.as_of,
            actor_user_id: auth.user_id,
            idempotency_key: idempotency_key(&headers)?,
        })
        .await
        .map_err(|error| planning_error(error, false))?;
    response(result, &auth.0)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AlertListQuery {
    status: Option<StockAlertStatus>,
    warehouse_id: Option<WarehouseId>,
    sku_id: Option<SkuId>,
}

/// GET /api/v1/stock-alerts?status=open
pub async fn list_alerts(
    State(state): State<AppState>,
    auth: Auth,
    Extension(planning): Extension<StockPlanningService>,
    Query(query): Query<AlertListQuery>,
) -> Result<Json<Vec<Value>>, ApiError> {
    auth.require(permission::INVENTORY_VIEW)?;
    let warehouses = state.setup.warehouses(state.company.tenant_id).await?;
    let skus = state.setup.skus(state.company.tenant_id).await?;
    let reels = state.inventory.list_reels(state.company.tenant_id).await?;
    let mut values = Vec::new();
    for alert in planning
        .list_alerts(
            state.company.tenant_id,
            state.company.organization_id,
            query.status,
        )
        .await?
    {
        if query
            .warehouse_id
            .is_some_and(|id| id != alert.warehouse_id)
            || query.sku_id.is_some_and(|id| id != alert.sku_id)
        {
            continue;
        }
        let Some(warehouse) = warehouses
            .iter()
            .find(|warehouse| warehouse.id == alert.warehouse_id)
        else {
            continue;
        };
        let Some(sku) = skus.iter().find(|sku| sku.id == alert.sku_id) else {
            continue;
        };
        if warehouse.organization_id != state.company.organization_id
            || !dimension_allowed(
                &auth.0,
                state.company.organization_id,
                alert.warehouse_id,
                alert.sku_id,
            )
            || !reel_evidence_allowed(
                &auth.0,
                state.company.organization_id,
                sku,
                alert.warehouse_id,
                &reels,
            )
        {
            continue;
        }
        values.push(redact_purchase_cost(to_json(alert)?, &auth.0));
    }
    Ok(Json(values))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcknowledgeRequest {
    expected_episode_no: i64,
    expected_policy_version: i64,
    #[serde(with = "time::serde::rfc3339")]
    acknowledged_at: OffsetDateTime,
}

/// POST /api/v1/stock-alerts/{warehouse_id}/{sku_id}/acknowledge
pub async fn acknowledge_alert(
    State(state): State<AppState>,
    auth: Auth,
    Extension(planning): Extension<StockPlanningService>,
    Path((warehouse_id, sku_id)): Path<(WarehouseId, SkuId)>,
    headers: HeaderMap,
    Json(request): Json<AcknowledgeRequest>,
) -> Result<Json<Value>, ApiError> {
    require_planning_write(&auth.0)?;
    require_dimension_scope(&state, &auth.0, warehouse_id, sku_id, true).await?;
    let alert = planning
        .acknowledge_alert(AcknowledgeStockAlertCommand {
            tenant_id: state.company.tenant_id,
            organization_id: state.company.organization_id,
            warehouse_id,
            sku_id,
            expected_episode_no: request.expected_episode_no,
            expected_policy_version: request.expected_policy_version,
            acknowledged_at: request.acknowledged_at,
            actor_user_id: auth.user_id,
            idempotency_key: idempotency_key(&headers)?,
        })
        .await
        .map_err(|error| planning_error(error, true))?;
    response(alert, &auth.0)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SuggestionListQuery {
    warehouse_id: Option<WarehouseId>,
    sku_id: Option<SkuId>,
}

/// GET /api/v1/purchase-suggestions
pub async fn list_suggestions(
    State(state): State<AppState>,
    auth: Auth,
    Extension(planning): Extension<StockPlanningService>,
    Query(query): Query<SuggestionListQuery>,
) -> Result<Json<Vec<Value>>, ApiError> {
    auth.require(permission::INVENTORY_VIEW)?;
    let warehouses = state.setup.warehouses(state.company.tenant_id).await?;
    let skus = state.setup.skus(state.company.tenant_id).await?;
    let reels = state.inventory.list_reels(state.company.tenant_id).await?;
    let mut values = Vec::new();
    for suggestion in planning
        .list_suggestions(state.company.tenant_id, state.company.organization_id)
        .await?
    {
        if query
            .warehouse_id
            .is_some_and(|id| id != suggestion.warehouse_id)
            || query.sku_id.is_some_and(|id| id != suggestion.sku_id)
        {
            continue;
        }
        let Some(warehouse) = warehouses
            .iter()
            .find(|warehouse| warehouse.id == suggestion.warehouse_id)
        else {
            continue;
        };
        let Some(sku) = skus.iter().find(|sku| sku.id == suggestion.sku_id) else {
            continue;
        };
        if warehouse.organization_id != state.company.organization_id
            || !dimension_allowed(
                &auth.0,
                state.company.organization_id,
                suggestion.warehouse_id,
                suggestion.sku_id,
            )
            || !reel_evidence_allowed(
                &auth.0,
                state.company.organization_id,
                sku,
                suggestion.warehouse_id,
                &reels,
            )
        {
            continue;
        }
        values.push(redact_purchase_cost(to_json(suggestion)?, &auth.0));
    }
    Ok(Json(values))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConvertSuggestionRequest {
    warehouse_id: WarehouseId,
    sku_id: SkuId,
    supplier_id: Option<cablepilot_core::domain::ids::PartnerId>,
    note: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    converted_at: OffsetDateTime,
}

/// POST /api/v1/purchase-suggestions/{suggestion_id}/convert
pub async fn convert_suggestion(
    State(state): State<AppState>,
    auth: Auth,
    Extension(planning): Extension<StockPlanningService>,
    Path(suggestion_id): Path<DocumentId>,
    headers: HeaderMap,
    Json(request): Json<ConvertSuggestionRequest>,
) -> Result<Json<Value>, ApiError> {
    auth.require(permission::PURCHASE_MANAGE)?;
    require_dimension_scope(&state, &auth.0, request.warehouse_id, request.sku_id, true).await?;
    let suggestions = planning
        .list_suggestions(state.company.tenant_id, state.company.organization_id)
        .await?;
    let suggestion = suggestions
        .iter()
        .find(|suggestion| suggestion.id == suggestion_id)
        .ok_or_else(|| AppError::NotFound(format!("采购建议 {suggestion_id}")))?;
    if suggestion.warehouse_id != request.warehouse_id || suggestion.sku_id != request.sku_id {
        return Err(AppError::NotFound(format!("采购建议 {suggestion_id}")).into());
    }
    if let Some(supplier_id) = request.supplier_id {
        require_object(
            &auth.0,
            "partner",
            state.company.organization_id,
            None,
            supplier_id,
        )?;
    }
    let draft = planning
        .convert_to_purchase_request_draft(ConvertPurchaseSuggestionCommand {
            tenant_id: state.company.tenant_id,
            organization_id: state.company.organization_id,
            warehouse_id: request.warehouse_id,
            sku_id: request.sku_id,
            suggestion_id,
            supplier_id: request.supplier_id,
            note: request.note,
            converted_at: request.converted_at,
            actor_user_id: auth.user_id,
            idempotency_key: idempotency_key(&headers)?,
        })
        .await
        .map_err(|error| planning_error(error, false))?;
    response(draft, &auth.0)
}

/// GET /api/v1/purchase-request-drafts/{draft_id}
pub async fn get_purchase_request_draft(
    State(state): State<AppState>,
    auth: Auth,
    Extension(planning): Extension<StockPlanningService>,
    Path(draft_id): Path<DocumentId>,
) -> Result<Json<Value>, ApiError> {
    auth.require(permission::INVENTORY_VIEW)?;
    let draft = planning
        .get_purchase_request_draft(
            state.company.tenant_id,
            state.company.organization_id,
            draft_id,
        )
        .await?;
    require_dimension_scope(&state, &auth.0, draft.warehouse_id, draft.sku_id, true).await?;
    response(draft, &auth.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cablepilot_core::domain::identity::{
        AccessEffect, AuthorizationPolicy, DataScopeRule, FieldPermissionRule, ScopeType,
    };
    use cablepilot_core::domain::ids::new_id;
    use serde_json::json;

    #[test]
    fn planning_responses_recursively_redact_cost_and_purchase_price() {
        let auth = AuthContext {
            tenant_id: new_id(),
            user_id: new_id(),
            display_name: "受限用户".into(),
            permissions: vec![permission::INVENTORY_VIEW.into()],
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
                        field: "purchase_price".into(),
                        effect: AccessEffect::Deny,
                    },
                ],
            },
        };
        let value = response(
            json!({
                "snapshot": { "unit_cost": "123.45", "on_hand": "8" },
                "lines": [{ "unit_price": "9.99", "quantity": "2" }]
            }),
            &auth,
        )
        .unwrap()
        .0;
        assert_eq!(value["snapshot"]["on_hand"], "8");
        assert_eq!(value["lines"][0]["quantity"], "2");
        assert!(value["snapshot"].get("unit_cost").is_none());
        assert!(value["lines"][0].get("unit_price").is_none());
    }

    #[test]
    fn acknowledge_cas_errors_map_to_conflict() {
        for detail in [
            "告警 episode 已变化，确认 CAS 失败",
            "告警策略版本已变化，确认 CAS 失败",
            "只有 open 告警可以确认",
        ] {
            let error = planning_error(
                AppError::Domain(DomainError::BalanceInvariant(detail.into())),
                true,
            );
            assert_eq!(error.status, axum::http::StatusCode::CONFLICT);
        }
        let missing = planning_error(AppError::NotFound("告警 episode 不存在".into()), true);
        assert_eq!(missing.status, axum::http::StatusCode::CONFLICT);
    }
}
