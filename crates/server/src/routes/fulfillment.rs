//! 销售出库履约：分配计划、拣货扫码、独立复核与库存/销售原子过账。
//!
//! 所有写入口由服务端填充租户、组织与操作人；幂等键来自请求头，
//! 扫码接口的幂等键来自 body 的 scan_key。

use crate::auth::{idempotency_key, Auth};
use crate::error::ApiError;
use crate::routes::{
    redact_sensitive, require_company_warehouse, require_object, require_reel_scope, to_json,
};
use crate::state::AppState;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::Json;
use cablepilot_core::domain::fulfillment::{PickScanCommand, PickScanContent, PickScanEvent};
use cablepilot_core::domain::identity::{permission, AuthContext, UserStatus};
use cablepilot_core::domain::ids::{
    DocumentId, OrganizationId, PartnerId, ReelId, SkuId, TenantId, UserId, WarehouseId,
};
use cablepilot_core::repository::FulfillmentPlanState;
use cablepilot_core::services::fulfillment::{
    AllocateFulfillmentPlanCommand, CancelFulfillmentPlanCommand, CompleteFulfillmentPickCommand,
    CreateFulfillmentPlanCommand, FulfillmentPlanCommand, FulfillmentTaskAssignment,
    FulfillmentTaskCommand, NewFulfillmentPlanLine, RecordFulfillmentScanCommand,
    RejectFulfillmentReviewCommand, ReviseFulfillmentPlanLineCommand,
    UpdateFulfillmentLogisticsCommand,
};
use cablepilot_core::services::identity::IdentityService;
use cablepilot_core::services::sales::SalesService;
use cablepilot_core::AppError;
use rust_decimal::Decimal;
use serde::Deserialize;

async fn require_sales_order_scope(
    sales: &SalesService,
    tenant_id: TenantId,
    organization_id: OrganizationId,
    auth: &AuthContext,
    order_id: DocumentId,
) -> Result<(), ApiError> {
    let order = sales
        .list_orders(tenant_id)
        .await?
        .into_iter()
        .find_map(|(order, _)| (order.id == order_id).then_some(order))
        .ok_or_else(|| AppError::NotFound(format!("销售订单 {order_id}")))?;
    if order.organization_id != organization_id {
        return Err(AppError::NotFound(format!("销售订单 {order_id}")).into());
    }
    require_object(
        auth,
        "sales_order",
        organization_id,
        Some(order.warehouse_id),
        order.id,
    )
}

async fn require_plan_scope(
    s: &AppState,
    auth: &AuthContext,
    plan_id: DocumentId,
) -> Result<FulfillmentPlanState, ApiError> {
    let state = s
        .fulfillment
        .get_plan(s.company.tenant_id, s.company.organization_id, plan_id)
        .await?;
    let warehouse = s
        .setup
        .warehouses(s.company.tenant_id)
        .await?
        .into_iter()
        .find(|warehouse| warehouse.id == state.plan.warehouse_id)
        .ok_or_else(|| AppError::NotFound(format!("仓库 {}", state.plan.warehouse_id)))?;
    if warehouse.organization_id != s.company.organization_id {
        return Err(AppError::NotFound(format!("仓库 {}", state.plan.warehouse_id)).into());
    }
    require_object(
        auth,
        "fulfillment_plan",
        s.company.organization_id,
        Some(state.plan.warehouse_id),
        state.plan.id,
    )?;
    Ok(state)
}

async fn require_task_scope(
    s: &AppState,
    auth: &AuthContext,
    task_id: DocumentId,
) -> Result<FulfillmentPlanState, ApiError> {
    let task = s
        .fulfillment
        .get_task(s.company.tenant_id, s.company.organization_id, task_id)
        .await?;
    let state = require_plan_scope(s, auth, task.plan_id).await?;
    require_object(
        auth,
        "fulfillment_task",
        s.company.organization_id,
        Some(state.plan.warehouse_id),
        task.id,
    )?;
    Ok(state)
}

fn plan_response(
    state: FulfillmentPlanState,
    auth: &AuthContext,
) -> Result<Json<serde_json::Value>, ApiError> {
    Ok(Json(redact_sensitive(to_json(state)?, auth)))
}

fn plan_command(
    s: &AppState,
    auth: &Auth,
    plan_id: DocumentId,
    expected_plan_version: i64,
    key: String,
) -> FulfillmentPlanCommand {
    FulfillmentPlanCommand {
        tenant_id: s.company.tenant_id,
        organization_id: s.company.organization_id,
        plan_id,
        expected_plan_version,
        actor_user_id: auth.user_id,
        idempotency_key: key,
    }
}

fn task_command(
    s: &AppState,
    auth: &Auth,
    task_id: DocumentId,
    expected_task_version: i64,
    key: String,
) -> FulfillmentTaskCommand {
    FulfillmentTaskCommand {
        tenant_id: s.company.tenant_id,
        organization_id: s.company.organization_id,
        task_id,
        expected_task_version,
        actor_user_id: auth.user_id,
        idempotency_key: key,
    }
}

/// GET /api/v1/fulfillment/plans
pub async fn list_plans(
    State(s): State<AppState>,
    auth: Auth,
) -> Result<Json<Vec<serde_json::Value>>, ApiError> {
    auth.require(permission::INVENTORY_VIEW)?;
    let plans = s
        .fulfillment
        .list_plans(s.company.tenant_id, s.company.organization_id)
        .await?
        .into_iter()
        .filter(|state| {
            auth.0.allows_object(
                "fulfillment_plan",
                s.company.organization_id,
                Some(state.plan.warehouse_id),
                None,
                &[],
                state.plan.id,
            )
        })
        .map(|state| to_json(state).map(|value| redact_sensitive(value, &auth.0)))
        .collect::<Result<Vec<_>, ApiError>>()?;
    Ok(Json(plans))
}

/// GET /api/v1/fulfillment/plans/{id}
pub async fn get_plan(
    State(s): State<AppState>,
    auth: Auth,
    Path(plan_id): Path<DocumentId>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::INVENTORY_VIEW)?;
    let state = require_plan_scope(&s, &auth.0, plan_id).await?;
    plan_response(state, &auth.0)
}

#[derive(Deserialize)]
pub struct NewPlanLineRequest {
    pub line_no: i32,
    pub sales_order_line_id: DocumentId,
    pub reservation_id: DocumentId,
    pub sku_id: SkuId,
    pub reel_id: Option<ReelId>,
    pub lot_code: Option<String>,
    pub location_code: Option<String>,
    pub planned_qty: Decimal,
    pub tolerance: Decimal,
    pub assigned_to: UserId,
}

#[derive(Deserialize)]
pub struct CreatePlanRequest {
    pub sales_order_id: DocumentId,
    pub customer_id: PartnerId,
    pub warehouse_id: WarehouseId,
    pub document_no: String,
    pub allocation_rule: String,
    pub algorithm_version: String,
    pub lines: Vec<NewPlanLineRequest>,
}

/// POST /api/v1/fulfillment/plans
pub async fn create_plan(
    State(s): State<AppState>,
    auth: Auth,
    headers: HeaderMap,
    Json(req): Json<CreatePlanRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::SALES_MANAGE)?;
    require_sales_order_scope(
        &s.sales,
        s.company.tenant_id,
        s.company.organization_id,
        &auth.0,
        req.sales_order_id,
    )
    .await?;
    require_company_warehouse(&s, &auth.0, "fulfillment_plan", req.warehouse_id).await?;
    for line in &req.lines {
        if let Some(reel_id) = line.reel_id {
            let reel = require_reel_scope(&s, &auth.0, reel_id).await?;
            if reel.warehouse_id != req.warehouse_id {
                return Err(AppError::Validation("计划盘号必须属于目标仓库".into()).into());
            }
        }
    }
    let command = CreateFulfillmentPlanCommand {
        tenant_id: s.company.tenant_id,
        organization_id: s.company.organization_id,
        sales_order_id: req.sales_order_id,
        customer_id: req.customer_id,
        warehouse_id: req.warehouse_id,
        document_no: req.document_no,
        allocation_rule: req.allocation_rule,
        algorithm_version: req.algorithm_version,
        created_by: auth.user_id,
        lines: req
            .lines
            .into_iter()
            .map(|line| NewFulfillmentPlanLine {
                line_no: line.line_no,
                sales_order_line_id: line.sales_order_line_id,
                reservation_id: line.reservation_id,
                sku_id: line.sku_id,
                reel_id: line.reel_id,
                lot_code: line.lot_code,
                location_code: line.location_code,
                planned_qty: line.planned_qty,
                tolerance: line.tolerance,
                assigned_to: line.assigned_to,
            })
            .collect(),
        idempotency_key: idempotency_key(&headers)?,
    };
    plan_response(s.fulfillment.create_plan(command).await?, &auth.0)
}

#[derive(Deserialize)]
pub struct TaskAssignmentRequest {
    pub plan_line_id: DocumentId,
    pub assigned_to: UserId,
}

#[derive(Deserialize)]
pub struct AllocatePlanRequest {
    pub expected_plan_version: i64,
    pub assignments: Vec<TaskAssignmentRequest>,
}

async fn require_picker(
    identity: &IdentityService,
    tenant_id: TenantId,
    user_id: UserId,
) -> Result<(), ApiError> {
    let user = identity.get_user(tenant_id, user_id).await?;
    if user.status != UserStatus::Active {
        return Err(AppError::Forbidden(format!("拣货人 {user_id} 当前不是启用状态")).into());
    }
    if !user.can(permission::INVENTORY_ISSUE) {
        return Err(AppError::Forbidden(format!(
            "拣货人 {user_id} 缺少出库权限 {}",
            permission::INVENTORY_ISSUE
        ))
        .into());
    }
    Ok(())
}

/// POST /api/v1/fulfillment/plans/{id}/allocate
pub async fn allocate_plan(
    State(s): State<AppState>,
    auth: Auth,
    Path(plan_id): Path<DocumentId>,
    headers: HeaderMap,
    Json(req): Json<AllocatePlanRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::SALES_MANAGE)?;
    require_plan_scope(&s, &auth.0, plan_id).await?;
    for assignment in &req.assignments {
        require_picker(&s.identity, s.company.tenant_id, assignment.assigned_to).await?;
    }
    let command = AllocateFulfillmentPlanCommand {
        plan: plan_command(
            &s,
            &auth,
            plan_id,
            req.expected_plan_version,
            idempotency_key(&headers)?,
        ),
        assignments: req
            .assignments
            .into_iter()
            .map(|assignment| FulfillmentTaskAssignment {
                plan_line_id: assignment.plan_line_id,
                assigned_to: assignment.assigned_to,
            })
            .collect(),
    };
    plan_response(s.fulfillment.allocate_plan(command).await?, &auth.0)
}

#[derive(Deserialize)]
pub struct RevisePlanLineRequest {
    pub expected_plan_version: i64,
    pub plan_line_id: DocumentId,
    pub expected_plan_line_version: i64,
    pub planned_qty: Decimal,
    pub tolerance: Decimal,
    pub reason: String,
}

/// POST /api/v1/fulfillment/plans/{id}/revise
pub async fn revise_plan_line(
    State(s): State<AppState>,
    auth: Auth,
    Path(plan_id): Path<DocumentId>,
    headers: HeaderMap,
    Json(req): Json<RevisePlanLineRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::SALES_MANAGE)?;
    require_plan_scope(&s, &auth.0, plan_id).await?;
    let command = ReviseFulfillmentPlanLineCommand {
        plan: plan_command(
            &s,
            &auth,
            plan_id,
            req.expected_plan_version,
            idempotency_key(&headers)?,
        ),
        plan_line_id: req.plan_line_id,
        expected_plan_line_version: req.expected_plan_line_version,
        planned_qty: req.planned_qty,
        tolerance: req.tolerance,
        reason: req.reason,
    };
    plan_response(s.fulfillment.revise_plan_line(command).await?, &auth.0)
}

#[derive(Deserialize)]
pub struct CancelPlanRequest {
    pub expected_plan_version: i64,
    pub reason: String,
}

/// POST /api/v1/fulfillment/plans/{id}/cancel
pub async fn cancel_plan(
    State(s): State<AppState>,
    auth: Auth,
    Path(plan_id): Path<DocumentId>,
    headers: HeaderMap,
    Json(req): Json<CancelPlanRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::SALES_MANAGE)?;
    require_plan_scope(&s, &auth.0, plan_id).await?;
    let command = CancelFulfillmentPlanCommand {
        plan: plan_command(
            &s,
            &auth,
            plan_id,
            req.expected_plan_version,
            idempotency_key(&headers)?,
        ),
        reason: req.reason,
    };
    plan_response(s.fulfillment.cancel_plan(command).await?, &auth.0)
}

#[derive(Deserialize)]
pub struct TaskVersionRequest {
    pub expected_task_version: i64,
}

/// POST /api/v1/fulfillment/tasks/{id}/start
pub async fn start_task(
    State(s): State<AppState>,
    auth: Auth,
    Path(task_id): Path<DocumentId>,
    headers: HeaderMap,
    Json(req): Json<TaskVersionRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::INVENTORY_ISSUE)?;
    require_task_scope(&s, &auth.0, task_id).await?;
    let command = task_command(
        &s,
        &auth,
        task_id,
        req.expected_task_version,
        idempotency_key(&headers)?,
    );
    plan_response(s.fulfillment.start_task(command).await?, &auth.0)
}

#[derive(Deserialize)]
pub struct UpdateLogisticsRequest {
    pub expected_task_version: i64,
    pub carrier: Option<String>,
    pub tracking_no: Option<String>,
}

/// POST /api/v1/fulfillment/tasks/{id}/logistics
pub async fn update_logistics(
    State(s): State<AppState>,
    auth: Auth,
    Path(task_id): Path<DocumentId>,
    headers: HeaderMap,
    Json(req): Json<UpdateLogisticsRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::INVENTORY_ISSUE)?;
    require_task_scope(&s, &auth.0, task_id).await?;
    let command = UpdateFulfillmentLogisticsCommand {
        task: task_command(
            &s,
            &auth,
            task_id,
            req.expected_task_version,
            idempotency_key(&headers)?,
        ),
        carrier: req.carrier,
        tracking_no: req.tracking_no,
    };
    plan_response(s.fulfillment.update_logistics(command).await?, &auth.0)
}

/// GET /api/v1/fulfillment/tasks/{id}/scans
pub async fn list_scans(
    State(s): State<AppState>,
    auth: Auth,
    Path(task_id): Path<DocumentId>,
) -> Result<Json<Vec<PickScanEvent>>, ApiError> {
    auth.require(permission::INVENTORY_VIEW)?;
    require_task_scope(&s, &auth.0, task_id).await?;
    Ok(Json(
        s.fulfillment
            .list_scans(s.company.tenant_id, s.company.organization_id, task_id)
            .await?,
    ))
}

#[derive(Deserialize)]
pub struct ScanContentRequest {
    pub sku_id: SkuId,
    pub warehouse_id: WarehouseId,
    pub reel_id: Option<ReelId>,
    pub location_code: Option<String>,
    pub observed_qty: Option<Decimal>,
}

#[derive(Deserialize)]
pub struct RecordScanRequest {
    pub scan_key: String,
    pub content: ScanContentRequest,
    pub scanned_at: String,
}

/// POST /api/v1/fulfillment/tasks/{id}/scans —— scan_key 即幂等键，不读取 HeaderMap。
pub async fn record_scan(
    State(s): State<AppState>,
    auth: Auth,
    Path(task_id): Path<DocumentId>,
    Json(req): Json<RecordScanRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::INVENTORY_ISSUE)?;
    let plan = require_task_scope(&s, &auth.0, task_id).await?;
    if req.content.warehouse_id != plan.plan.warehouse_id {
        return Err(AppError::Validation("扫码仓库必须与履约计划仓库一致".into()).into());
    }
    if let Some(reel_id) = req.content.reel_id {
        let reel = require_reel_scope(&s, &auth.0, reel_id).await?;
        if reel.warehouse_id != req.content.warehouse_id {
            return Err(AppError::Validation("扫码盘号必须属于履约仓库".into()).into());
        }
    }
    let command = RecordFulfillmentScanCommand {
        tenant_id: s.company.tenant_id,
        organization_id: s.company.organization_id,
        task_id,
        scan: PickScanCommand {
            scan_key: req.scan_key,
            content: PickScanContent {
                sku_id: req.content.sku_id,
                warehouse_id: req.content.warehouse_id,
                reel_id: req.content.reel_id,
                location_code: req.content.location_code,
                observed_qty: req.content.observed_qty,
            },
            scanned_by: auth.user_id,
            scanned_at: req.scanned_at,
        },
    };
    let event = s.fulfillment.record_scan(command).await?;
    Ok(Json(redact_sensitive(to_json(event)?, &auth.0)))
}

#[derive(Deserialize)]
pub struct CompletePickRequest {
    pub expected_task_version: i64,
    pub actual_qty: Decimal,
}

fn complete_pick_command(
    s: &AppState,
    auth: &Auth,
    task_id: DocumentId,
    req: CompletePickRequest,
    key: String,
) -> CompleteFulfillmentPickCommand {
    CompleteFulfillmentPickCommand {
        task: task_command(s, auth, task_id, req.expected_task_version, key),
        actual_qty: req.actual_qty,
    }
}

/// POST /api/v1/fulfillment/tasks/{id}/complete-pick
pub async fn complete_pick(
    State(s): State<AppState>,
    auth: Auth,
    Path(task_id): Path<DocumentId>,
    headers: HeaderMap,
    Json(req): Json<CompletePickRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::INVENTORY_ISSUE)?;
    require_task_scope(&s, &auth.0, task_id).await?;
    let command = complete_pick_command(&s, &auth, task_id, req, idempotency_key(&headers)?);
    plan_response(s.fulfillment.complete_pick(command).await?, &auth.0)
}

/// POST /api/v1/fulfillment/tasks/{id}/correct-actual
pub async fn correct_actual(
    State(s): State<AppState>,
    auth: Auth,
    Path(task_id): Path<DocumentId>,
    headers: HeaderMap,
    Json(req): Json<CompletePickRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::INVENTORY_ISSUE)?;
    require_task_scope(&s, &auth.0, task_id).await?;
    let command = complete_pick_command(&s, &auth, task_id, req, idempotency_key(&headers)?);
    plan_response(s.fulfillment.correct_actual(command).await?, &auth.0)
}

/// POST /api/v1/fulfillment/tasks/{id}/submit-review
pub async fn submit_review(
    State(s): State<AppState>,
    auth: Auth,
    Path(task_id): Path<DocumentId>,
    headers: HeaderMap,
    Json(req): Json<TaskVersionRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::INVENTORY_ISSUE)?;
    require_task_scope(&s, &auth.0, task_id).await?;
    let command = task_command(
        &s,
        &auth,
        task_id,
        req.expected_task_version,
        idempotency_key(&headers)?,
    );
    plan_response(s.fulfillment.submit_review(command).await?, &auth.0)
}

/// POST /api/v1/fulfillment/tasks/{id}/approve-review
pub async fn approve_review(
    State(s): State<AppState>,
    auth: Auth,
    Path(task_id): Path<DocumentId>,
    headers: HeaderMap,
    Json(req): Json<TaskVersionRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::QUALITY_APPROVE)?;
    require_task_scope(&s, &auth.0, task_id).await?;
    let command = task_command(
        &s,
        &auth,
        task_id,
        req.expected_task_version,
        idempotency_key(&headers)?,
    );
    plan_response(s.fulfillment.approve_review(command).await?, &auth.0)
}

#[derive(Deserialize)]
pub struct RejectReviewRequest {
    pub expected_task_version: i64,
    pub reason: String,
}

/// POST /api/v1/fulfillment/tasks/{id}/reject-review
pub async fn reject_review(
    State(s): State<AppState>,
    auth: Auth,
    Path(task_id): Path<DocumentId>,
    headers: HeaderMap,
    Json(req): Json<RejectReviewRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::QUALITY_APPROVE)?;
    require_task_scope(&s, &auth.0, task_id).await?;
    let command = RejectFulfillmentReviewCommand {
        task: task_command(
            &s,
            &auth,
            task_id,
            req.expected_task_version,
            idempotency_key(&headers)?,
        ),
        reason: req.reason,
    };
    plan_response(s.fulfillment.reject_review(command).await?, &auth.0)
}

/// POST /api/v1/fulfillment/tasks/{id}/post
pub async fn post_task(
    State(s): State<AppState>,
    auth: Auth,
    Path(task_id): Path<DocumentId>,
    headers: HeaderMap,
    Json(req): Json<TaskVersionRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::SALES_MANAGE)?;
    require_task_scope(&s, &auth.0, task_id).await?;
    let command = task_command(
        &s,
        &auth,
        task_id,
        req.expected_task_version,
        idempotency_key(&headers)?,
    );
    let result = s.fulfillment.post_task(command).await?;
    Ok(Json(redact_sensitive(to_json(result)?, &auth.0)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use cablepilot_core::domain::identity::{
        AccessEffect, AuthorizationPolicy, DataScopeRule, FieldPermissionRule, NewUser, ScopeType,
        UserStatus,
    };
    use cablepilot_core::domain::ids::new_id;
    use cablepilot_core::domain::partner::PartnerType;
    use cablepilot_core::domain::sales::{ApprovalStatus, SalesOrder, SalesOrderStatus};
    use cablepilot_core::repository::Database;
    use cablepilot_core::services::{
        IdentityService, InventoryService, PartnerService, SalesService, SetupService,
    };
    use cablepilot_storage::SqliteDatabase;
    use std::sync::Arc;

    fn error_status(error: ApiError) -> axum::http::StatusCode {
        use axum::response::IntoResponse;
        error.into_response().status()
    }

    #[tokio::test]
    async fn fulfillment_create_checks_source_order_object_and_actual_warehouse_scope() {
        let db = Arc::new(SqliteDatabase::open_in_memory().await.unwrap());
        let setup = SetupService::new(db.clone());
        let company = setup.create_company("履约来源授权测试").await.unwrap();
        let warehouse = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
        let customer = PartnerService::new(db.clone())
            .create_partner(
                company.tenant_id,
                "FUL-AUTH-CUST",
                PartnerType::Customer,
                "履约授权测试客户",
                "客户",
                None,
                None,
                None,
                0,
                rust_decimal::Decimal::ZERO,
            )
            .await
            .unwrap();
        let order = SalesOrder {
            id: new_id(),
            tenant_id: company.tenant_id,
            organization_id: company.organization_id,
            document_no: "SO-AUTH-001".into(),
            customer_id: customer.id,
            warehouse_id: warehouse.id,
            document_date: "2026-01-01".into(),
            status: SalesOrderStatus::Draft,
            approval_status: ApprovalStatus::NotRequired,
            owner_user_id: None,
            team_id: None,
            note: None,
            version: 1,
        };
        let mut tx = db.begin().await.unwrap();
        tx.insert_sales_order(&order, &[]).await.unwrap();
        tx.commit().await.unwrap();
        let sales = SalesService::new(
            db,
            InventoryService::new(Arc::new(SqliteDatabase::open_in_memory().await.unwrap())),
        );
        let auth = |data_scopes| AuthContext {
            tenant_id: company.tenant_id,
            user_id: new_id(),
            display_name: "受限销售".into(),
            permissions: vec![permission::SALES_MANAGE.into()],
            team_ids: Vec::new(),
            authorization: AuthorizationPolicy {
                data_scopes,
                field_permissions: vec![FieldPermissionRule {
                    field: "*".into(),
                    effect: AccessEffect::Allow,
                }],
            },
        };
        require_sales_order_scope(
            &sales,
            company.tenant_id,
            company.organization_id,
            &auth(vec![DataScopeRule::allow("*", ScopeType::Tenant, None)]),
            order.id,
        )
        .await
        .unwrap_or_else(|_| panic!("可见销售订单应通过范围校验"));
        for scopes in [
            vec![
                DataScopeRule::allow("*", ScopeType::Tenant, None),
                DataScopeRule::deny(
                    "sales_order",
                    ScopeType::Explicit,
                    Some(order.id.to_string()),
                ),
            ],
            vec![
                DataScopeRule::allow("*", ScopeType::Tenant, None),
                DataScopeRule::deny(
                    "sales_order",
                    ScopeType::Warehouse,
                    Some(warehouse.id.to_string()),
                ),
            ],
        ] {
            let error = require_sales_order_scope(
                &sales,
                company.tenant_id,
                company.organization_id,
                &auth(scopes),
                order.id,
            )
            .await
            .unwrap_err();
            assert_eq!(error_status(error), axum::http::StatusCode::FORBIDDEN);
        }
    }

    #[tokio::test]
    async fn allocate_picker_must_be_active_current_tenant_member_with_issue_permission() {
        let db = Arc::new(SqliteDatabase::open_in_memory().await.unwrap());
        let setup = SetupService::new(db.clone());
        let company = setup.create_company("拣货人授权测试").await.unwrap();
        let identity = IdentityService::new(db);
        identity
            .seed_default_roles(company.tenant_id)
            .await
            .unwrap();
        let admin = identity
            .create_user(
                company.tenant_id,
                NewUser {
                    login_name: "picker-auth-admin".into(),
                    display_name: "管理员".into(),
                    password: None,
                },
                &["admin"],
            )
            .await
            .unwrap();
        let picker = identity
            .create_user(
                company.tenant_id,
                NewUser {
                    login_name: "picker-auth-active".into(),
                    display_name: "启用拣货员".into(),
                    password: None,
                },
                &["warehouse"],
            )
            .await
            .unwrap();
        let sales = identity
            .create_user(
                company.tenant_id,
                NewUser {
                    login_name: "picker-auth-sales".into(),
                    display_name: "无出库权限".into(),
                    password: None,
                },
                &["sales"],
            )
            .await
            .unwrap();
        let locked = identity
            .create_user(
                company.tenant_id,
                NewUser {
                    login_name: "picker-auth-locked".into(),
                    display_name: "锁定拣货员".into(),
                    password: None,
                },
                &["warehouse"],
            )
            .await
            .unwrap();
        let locked_user = identity
            .get_user(company.tenant_id, locked.id)
            .await
            .unwrap();
        identity
            .update_user_status(
                company.tenant_id,
                admin.id,
                locked.id,
                UserStatus::Locked,
                locked_user.version,
            )
            .await
            .unwrap();

        require_picker(&identity, company.tenant_id, picker.id)
            .await
            .unwrap_or_else(|_| panic!("启用且有出库权限的拣货人应通过校验"));
        for (user_id, expected) in [
            (sales.id, axum::http::StatusCode::FORBIDDEN),
            (locked.id, axum::http::StatusCode::FORBIDDEN),
            (new_id(), axum::http::StatusCode::NOT_FOUND),
        ] {
            let error = require_picker(&identity, company.tenant_id, user_id)
                .await
                .unwrap_err();
            assert_eq!(error_status(error), expected);
        }
    }

    #[test]
    fn fulfillment_write_redaction_removes_nested_delivery_amounts_and_costs() {
        let auth = AuthContext {
            tenant_id: new_id(),
            user_id: new_id(),
            display_name: "字段受限".into(),
            permissions: Vec::new(),
            team_ids: Vec::new(),
            authorization: AuthorizationPolicy {
                data_scopes: Vec::new(),
                field_permissions: vec![
                    cablepilot_core::domain::identity::FieldPermissionRule {
                        field: "*".into(),
                        effect: cablepilot_core::domain::identity::AccessEffect::Allow,
                    },
                    cablepilot_core::domain::identity::FieldPermissionRule {
                        field: "inventory.cost".into(),
                        effect: cablepilot_core::domain::identity::AccessEffect::Deny,
                    },
                    cablepilot_core::domain::identity::FieldPermissionRule {
                        field: "finance.amount".into(),
                        effect: cablepilot_core::domain::identity::AccessEffect::Deny,
                    },
                ],
            },
        };
        let value = serde_json::json!({
            "state": {"lines": [{"unit_cost": "10", "planned_qty": "2"}]},
            "sales_delivery_line": {
                "unit_cost": "10",
                "cost_amount": "20",
                "unit_price": "15",
                "sales_amount": "30",
                "delivered_qty": "2"
            }
        });
        let redacted = redact_sensitive(value, &auth);
        assert!(redacted["state"]["lines"][0].get("unit_cost").is_none());
        assert_eq!(redacted["state"]["lines"][0]["planned_qty"], "2");
        for field in ["unit_cost", "cost_amount", "unit_price", "sales_amount"] {
            assert!(redacted["sales_delivery_line"].get(field).is_none());
        }
        assert_eq!(redacted["sales_delivery_line"]["delivered_qty"], "2");
    }
}
