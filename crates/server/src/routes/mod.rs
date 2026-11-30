//! 路由表。所有接口都在 `/api/v1` 下，除健康检查外都需要访问令牌。
//! 新增一组接口：在本目录加一个文件，写好处理函数，再在下面注册。

mod adjust;
mod ai;
mod attachments;
mod cuts;
mod export;
mod finance;
mod fulfillment;
mod health;
mod identity;
mod import;
mod inventory;
mod invoices;
mod jobs;
mod mobile;
mod opening_stock;
mod partners;
mod printing;
mod purchase;
mod quality;
mod reel_assets;
mod reels;
mod sales;
mod shipments;
mod skus;
mod stock_policy;
mod transfers;

use crate::auth::auth_middleware;
use crate::error::ApiError;
use crate::state::AppState;
use axum::routing::{get, post};
use axum::Extension;
use axum::Router;
use cablepilot_core::domain::identity::AuthContext;
use cablepilot_core::domain::ids::{OrganizationId, WarehouseId};
use cablepilot_core::domain::reel::CableReel;
use cablepilot_core::repository::Database;
use cablepilot_core::services::{
    BackgroundService, ImportService, OpeningStockService, OutboxWorker, ReelAssetService,
    StockPlanningService,
};
use cablepilot_core::AppError;
use serde::Serialize;
use serde_json::Value;
use std::sync::Arc;
use uuid::Uuid;

pub use export::ExportJobHandler;

pub(super) fn require_organization(
    auth: &AuthContext,
    resource: &str,
    organization_id: OrganizationId,
) -> Result<(), ApiError> {
    if auth.allows_organization(resource, organization_id) {
        Ok(())
    } else {
        Err(AppError::Forbidden(format!("当前授权范围不含 {resource} 数据")).into())
    }
}

pub(super) fn require_warehouse(
    auth: &AuthContext,
    resource: &str,
    organization_id: OrganizationId,
    warehouse_id: WarehouseId,
) -> Result<(), ApiError> {
    if auth.allows_warehouse(resource, organization_id, warehouse_id) {
        Ok(())
    } else {
        Err(AppError::Forbidden(format!(
            "当前授权范围不含仓库 {warehouse_id} 的 {resource} 数据"
        ))
        .into())
    }
}

pub(super) async fn require_company_warehouse(
    state: &AppState,
    auth: &AuthContext,
    resource: &str,
    warehouse_id: WarehouseId,
) -> Result<(), ApiError> {
    let warehouse = state
        .setup
        .warehouses(state.company.tenant_id)
        .await?
        .into_iter()
        .find(|warehouse| warehouse.id == warehouse_id)
        .ok_or_else(|| AppError::NotFound(format!("仓库 {warehouse_id}")))?;
    if warehouse.organization_id != state.company.organization_id {
        return Err(AppError::NotFound(format!("仓库 {warehouse_id}")).into());
    }
    require_warehouse(auth, resource, state.company.organization_id, warehouse_id)
}

pub(super) async fn require_reel_scope(
    state: &AppState,
    auth: &AuthContext,
    reel_id: Uuid,
) -> Result<CableReel, ApiError> {
    let reel = state
        .inventory
        .list_reels(state.company.tenant_id)
        .await?
        .into_iter()
        .find(|reel| reel.id == reel_id)
        .ok_or_else(|| AppError::NotFound(format!("盘号 {reel_id}")))?;
    require_company_warehouse(state, auth, "reel", reel.warehouse_id).await?;
    require_object(
        auth,
        "reel",
        state.company.organization_id,
        Some(reel.warehouse_id),
        reel.id,
    )?;
    Ok(reel)
}

pub(super) fn require_object(
    auth: &AuthContext,
    resource: &str,
    organization_id: OrganizationId,
    warehouse_id: Option<WarehouseId>,
    object_id: Uuid,
) -> Result<(), ApiError> {
    if auth.allows_object(
        resource,
        organization_id,
        warehouse_id,
        None,
        &[],
        object_id,
    ) {
        Ok(())
    } else {
        Err(AppError::Forbidden(format!("当前授权范围不含 {resource} 对象 {object_id}")).into())
    }
}

/// 带对象所有者与字段范围的对象授权检查；开票等按创建人限定的资源使用。
pub(super) fn require_object_owned(
    auth: &AuthContext,
    resource: &str,
    organization_id: OrganizationId,
    warehouse_id: Option<WarehouseId>,
    owner_id: Option<Uuid>,
    fields: &[String],
    object_id: Uuid,
) -> Result<(), ApiError> {
    if auth.allows_object(
        resource,
        organization_id,
        warehouse_id,
        owner_id,
        fields,
        object_id,
    ) {
        Ok(())
    } else {
        Err(AppError::Forbidden(format!("当前授权范围不含 {resource} 对象 {object_id}")).into())
    }
}

pub(super) fn to_json<T: Serialize>(value: T) -> Result<Value, ApiError> {
    serde_json::to_value(value)
        .map_err(|error| AppError::Storage(format!("响应序列化失败：{error}")).into())
}

/// 递归移除敏感字段，覆盖计划/收货/过账结果中的头行与嵌套快照。
pub(super) fn redact_fields(mut value: Value, fields: &[&str]) -> Value {
    match &mut value {
        Value::Object(object) => {
            for field in fields {
                object.remove(*field);
            }
            for child in object.values_mut() {
                *child = redact_fields(child.take(), fields);
            }
        }
        Value::Array(items) => {
            for child in items {
                *child = redact_fields(child.take(), fields);
            }
        }
        _ => {}
    }
    value
}

pub(super) fn redact_inventory_cost(value: Value, auth: &AuthContext) -> Value {
    if auth.allows_field("inventory.cost") {
        value
    } else {
        redact_fields(
            value,
            &[
                "unit_cost",
                "unit_cost_value",
                "cost_value",
                "cost_out",
                "remaining_cost_value",
                "shipped_cost_value",
                "received_cost_value",
                "difference_cost_value",
                "transferred_cost_value",
                "original_unit_cost",
                "cost_delta",
                "cost_amount",
                "returned_cost",
            ],
        )
    }
}

pub(super) fn redact_purchase_cost(value: Value, auth: &AuthContext) -> Value {
    let value = redact_inventory_cost(value, auth);
    if auth.allows_field("purchase_price") {
        value
    } else {
        redact_fields(
            value,
            &[
                "unit_price",
                "purchase_price",
                "recent_purchase_price",
                "supplier_discount",
            ],
        )
    }
}

const FINANCE_AMOUNT_FIELDS: &[&str] = &[
    "amount",
    "settled_amount",
    "sales_amount",
    "returned_credit",
    "credit_amount",
    "total_amount",
    "outstanding",
    "allocated_amount",
    "remaining_amount",
    "receivable_total",
    "payable_total",
    "overdue_total",
    "issued_amount",
    "released_amount",
    "red_invoiced_amount",
];

pub(super) fn redact_finance_amount(value: Value, auth: &AuthContext) -> Value {
    if auth.allows_field("finance.amount") {
        value
    } else {
        let value = redact_fields(value, FINANCE_AMOUNT_FIELDS);
        redact_fields(value, &["original_unit_price", "unit_price"])
    }
}

pub(super) fn redact_sensitive(value: Value, auth: &AuthContext) -> Value {
    redact_finance_amount(redact_inventory_cost(value, auth), auth)
}

pub(super) fn redact_document_sensitive(value: Value, auth: &AuthContext) -> Value {
    let value = redact_inventory_cost(value, auth);
    if auth.allows_field("finance.amount") {
        value
    } else {
        redact_fields(value, FINANCE_AMOUNT_FIELDS)
    }
}

pub fn router(state: AppState) -> Router {
    build_router(state, None).expect("default storage router must initialize")
}

/// 生产入口显式注入仓储；货架和库位列表需要直接读取仓储契约。
/// 保留 [`router`] 供既有嵌入方使用，新 WMS 路由应使用本函数。
pub fn router_with_database(state: AppState, database: Arc<dyn Database>) -> Router {
    build_router(state, Some(database)).expect("database router must initialize")
}

fn build_router(state: AppState, database: Option<Arc<dyn Database>>) -> Result<Router, AppError> {
    // 除登录外全部要求 Bearer 令牌（会话令牌或引导令牌），并由各路由声明权限点。
    let protected = Router::new()
        .route(
            "/attachments",
            get(attachments::list).post(attachments::upload),
        )
        .route("/attachments/{id}", get(attachments::get))
        .route("/attachments/{id}/download", get(attachments::download))
        .route(
            "/attachments/{id}/verify-hash",
            get(attachments::verify_hash),
        )
        .route("/company", get(skus::get_company))
        .route("/warehouses", get(skus::list_warehouses))
        .route(
            "/warehouses/{warehouse_id}/zones",
            get(inventory::list_zones).post(inventory::create_zone),
        )
        .route(
            "/warehouses/{warehouse_id}/zones/{zone_id}",
            axum::routing::patch(inventory::update_zone),
        )
        .route(
            "/warehouses/{warehouse_id}/zones/{zone_id}/status",
            axum::routing::post(inventory::set_zone_status),
        )
        .route(
            "/warehouses/{warehouse_id}/racks",
            get(inventory::list_racks).post(inventory::create_rack),
        )
        .route(
            "/warehouses/{warehouse_id}/locations",
            get(inventory::list_locations).post(inventory::create_location),
        )
        .route(
            "/reel-location-moves",
            get(inventory::list_moves).post(inventory::create_move),
        )
        .route("/reel-location-moves/{id}", get(inventory::get_move))
        .route("/reel-location-moves/{id}/post", post(inventory::post_move))
        .route("/skus", get(skus::list).post(skus::create))
        .route(
            "/imports",
            get(import::list)
                .post(import::upload)
                .route_layer(import::body_limit()),
        )
        .route("/imports/{id}", get(import::get))
        .route("/imports/{id}/rows", get(import::rows))
        .route("/imports/{id}/mapping", post(import::map))
        .route("/imports/{id}/validate", post(import::validate))
        .route("/imports/{id}/commit", post(import::commit))
        .route("/imports/{id}/cancel", post(import::cancel))
        .route("/imports/{id}/retry", post(import::retry))
        .route(
            "/opening-stock",
            get(opening_stock::list)
                .post(opening_stock::create)
                .route_layer(opening_stock::body_limit()),
        )
        .route("/opening-stock/{id}", get(opening_stock::get))
        .route("/opening-stock/{id}/approve", post(opening_stock::approve))
        .route("/opening-stock/{id}/post", post(opening_stock::post))
        .route("/opening-stock/{id}/cancel", post(opening_stock::cancel))
        .route("/jobs", get(jobs::list))
        .route("/jobs/{id}", get(jobs::get))
        .route("/jobs/{id}/cancel", post(jobs::cancel))
        .route("/jobs/{id}/retry", post(jobs::retry))
        .route("/outbox/stats", get(jobs::outbox_stats))
        .route("/skus/{id}", get(skus::get).patch(skus::update))
        .route("/skus/{id}/status", post(skus::update_status))
        .route(
            "/skus/{id}/stock-levels",
            axum::routing::patch(skus::update_stock_levels),
        )
        .route("/stock-policies", get(stock_policy::list_policies))
        .route(
            "/stock-policies/{warehouse_id}/{sku_id}",
            axum::routing::put(stock_policy::save_policy),
        )
        .route(
            "/stock-planning/{warehouse_id}/{sku_id}/refresh",
            post(stock_policy::refresh),
        )
        .route("/stock-alerts", get(stock_policy::list_alerts))
        .route(
            "/stock-alerts/{warehouse_id}/{sku_id}/acknowledge",
            post(stock_policy::acknowledge_alert),
        )
        .route("/purchase-suggestions", get(stock_policy::list_suggestions))
        .route(
            "/purchase-suggestions/{suggestion_id}/convert",
            post(stock_policy::convert_suggestion),
        )
        .route(
            "/purchase-request-drafts/{draft_id}",
            get(stock_policy::get_purchase_request_draft),
        )
        .route(
            "/skus/{id}/barcodes",
            get(skus::list_barcodes).put(skus::replace_barcodes),
        )
        .route("/mobile/pairings", post(mobile::create_pairing))
        .route("/mobile/devices", get(mobile::list_devices))
        .route(
            "/mobile/devices/{id}",
            axum::routing::delete(mobile::revoke_device),
        )
        .route("/mobile/resolve", get(mobile::resolve_product))
        .route("/partners", get(partners::list).post(partners::create))
        .route(
            "/partners/{id}",
            axum::routing::patch(partners::update_status),
        )
        .route(
            "/partners/{id}/contacts",
            get(partners::list_contacts).post(partners::add_contact),
        )
        .route(
            "/partners/{id}/contacts/{contact_id}",
            axum::routing::delete(partners::remove_contact),
        )
        .route("/reels", get(reels::list))
        .route(
            "/reel-asset-settings",
            get(reel_assets::get_settings).put(reel_assets::update_settings),
        )
        .route(
            "/reel-assets",
            get(reel_assets::list).post(reel_assets::create),
        )
        .route(
            "/reel-assets/partner-options",
            get(reel_assets::list_partner_options),
        )
        .route("/reel-assets/{id}", get(reel_assets::get))
        .route(
            "/reel-assets/{id}/transitions",
            post(reel_assets::transition),
        )
        .route("/reels/receive", post(reels::receive))
        .route("/reels/{id}/cut", post(reels::cut))
        .route("/reels/{id}/issue-whole", post(reels::issue_whole))
        .route("/reels/{id}/transfer", post(reels::transfer))
        .route("/reels/{id}/freeze", post(reels::freeze))
        .route("/reels/{id}/unfreeze", post(reels::unfreeze))
        .route("/reels/{id}/reserve", post(reels::reserve))
        .route(
            "/reels/{id}/release-reservation",
            post(reels::release_reservation),
        )
        .route(
            "/reels/{id}/legacy-reservations",
            get(reels::list_legacy_reservations),
        )
        .route(
            "/reels/{id}/legacy-reservations/{reservation_id}/release",
            post(reels::release_legacy_reservation),
        )
        .route("/reels/{id}/events", get(reels::events))
        .route("/reels/{id}/reconcile", get(reels::reconcile))
        .route("/reels/{id}/adjust", post(adjust::adjust))
        .route(
            "/quality/inspections",
            get(quality::list).post(quality::submit),
        )
        .route("/quality/inspections/{id}", get(quality::get))
        .route("/quality/inspections/{id}/decide", post(quality::decide))
        .route("/transfers", get(transfers::list).post(transfers::create))
        .route("/transfers/{id}", get(transfers::get))
        .route("/transfers/{id}/submit", post(transfers::submit))
        .route("/transfers/{id}/approve", post(transfers::approve))
        .route("/transfers/{id}/ship", post(transfers::ship))
        .route(
            "/transfers/{id}/in-transit",
            post(transfers::mark_in_transit),
        )
        .route("/transfers/{id}/cancel", post(transfers::cancel))
        .route(
            "/transfers/{id}/lines/{line_id}/receive",
            post(transfers::receive_line),
        )
        .route(
            "/transfers/{id}/close-with-difference",
            post(transfers::close),
        )
        .route(
            "/fulfillment/plans",
            get(fulfillment::list_plans).post(fulfillment::create_plan),
        )
        .route("/fulfillment/plans/{id}", get(fulfillment::get_plan))
        .route(
            "/fulfillment/plans/{id}/allocate",
            post(fulfillment::allocate_plan),
        )
        .route(
            "/fulfillment/plans/{id}/revise",
            post(fulfillment::revise_plan_line),
        )
        .route(
            "/fulfillment/plans/{id}/cancel",
            post(fulfillment::cancel_plan),
        )
        .route(
            "/fulfillment/tasks/{id}/start",
            post(fulfillment::start_task),
        )
        .route(
            "/fulfillment/tasks/{id}/logistics",
            post(fulfillment::update_logistics),
        )
        .route(
            "/fulfillment/tasks/{id}/scans",
            get(fulfillment::list_scans).post(fulfillment::record_scan),
        )
        .route(
            "/fulfillment/tasks/{id}/complete-pick",
            post(fulfillment::complete_pick),
        )
        .route(
            "/fulfillment/tasks/{id}/correct-actual",
            post(fulfillment::correct_actual),
        )
        .route(
            "/fulfillment/tasks/{id}/submit-review",
            post(fulfillment::submit_review),
        )
        .route(
            "/fulfillment/tasks/{id}/approve-review",
            post(fulfillment::approve_review),
        )
        .route(
            "/fulfillment/tasks/{id}/reject-review",
            post(fulfillment::reject_review),
        )
        .route("/fulfillment/tasks/{id}/post", post(fulfillment::post_task))
        .route("/cut-plans/propose", post(cuts::propose))
        .route(
            "/purchase/orders",
            get(purchase::list_orders).post(purchase::create_order),
        )
        .route(
            "/purchase/orders/{id}/confirm",
            post(purchase::confirm_order),
        )
        .route("/purchase/orders/{id}/cancel", post(purchase::cancel_order))
        .route(
            "/purchase/receipts",
            get(purchase::list_receipts).post(purchase::create_receipt),
        )
        .route("/purchase/receipts/{id}/post", post(purchase::post_receipt))
        .route(
            "/purchase/returns",
            get(purchase::list_returns).post(purchase::create_return),
        )
        .route(
            "/purchase/returns/{id}",
            get(purchase::get_return).put(purchase::update_return),
        )
        .route(
            "/purchase/returns/{id}/submit",
            post(purchase::submit_return),
        )
        .route(
            "/purchase/returns/{id}/approve",
            post(purchase::approve_return),
        )
        .route("/purchase/returns/{id}/post", post(purchase::post_return))
        .route(
            "/purchase/returns/{id}/cancel",
            post(purchase::cancel_return),
        )
        .route("/quotes", get(sales::list_quotes).post(sales::create_quote))
        .route("/quotes/{id}/submit", post(sales::submit_quote))
        .route("/quotes/{id}/approve", post(sales::approve_quote))
        .route(
            "/quotes/{id}/reject-approval",
            post(sales::reject_quote_approval),
        )
        .route("/quotes/{id}/send", post(sales::send_quote))
        .route("/quotes/{id}/accept", post(sales::accept_quote))
        .route("/quotes/{id}/reject", post(sales::reject_quote))
        .route(
            "/quotes/{id}/convert-to-order",
            post(sales::convert_quote_to_order),
        )
        .route(
            "/sales/orders",
            get(sales::list_orders).post(sales::create_order),
        )
        .route("/sales/orders/{id}/approve", post(sales::approve_order))
        .route(
            "/sales/orders/{id}/reject-approval",
            post(sales::reject_order_approval),
        )
        .route("/sales/orders/{id}/confirm", post(sales::confirm_order))
        .route("/sales/orders/{id}/cancel", post(sales::cancel_order))
        .route("/sales/orders/{id}/close", post(sales::close_order))
        .route(
            "/sales/orders/{id}/reservations",
            get(sales::list_order_reservations).post(sales::reserve_order_line),
        )
        .route(
            "/sales/orders/{id}/reservations/{reservation_id}/release",
            post(sales::release_order_reservation),
        )
        .route(
            "/sales/orders/{id}/lines/{line_id}/deliver",
            post(sales::deliver_line),
        )
        .route(
            "/sales/returns",
            get(sales::list_returns).post(sales::create_return),
        )
        .route("/sales/returns/{id}", get(sales::get_return))
        .route("/sales/deliveries", get(sales::list_deliveries))
        .route("/shipments", get(shipments::list).post(shipments::create))
        .route("/shipments/{id}", get(shipments::get))
        .route(
            "/shipments/{id}/tracking-events",
            post(shipments::record_tracking_event),
        )
        .route("/shipments/{id}/signoff", post(shipments::create_signoff))
        .route(
            "/shipments/{id}/signoff/confirm",
            post(shipments::confirm_signoff),
        )
        .route(
            "/shipments/{id}/exceptions",
            post(shipments::open_exception),
        )
        .route(
            "/shipments/{id}/exceptions/{exception_id}/resolve",
            post(shipments::resolve_exception),
        )
        .route("/shipments/{id}/evidence", post(shipments::link_evidence))
        .route("/sales/returns/{id}/approve", post(sales::approve_return))
        .route("/sales/returns/{id}/reject", post(sales::reject_return))
        .route("/sales/returns/{id}/post", post(sales::post_return))
        .route("/sales/returns/{id}/cancel", post(sales::cancel_return))
        .route("/finance/documents", get(finance::list_documents))
        .route(
            "/finance/documents/{id}/payments",
            post(finance::record_payment),
        )
        .route("/finance/documents/{id}/void", post(finance::void_document))
        .route(
            "/finance/payments",
            get(finance::list_payments).post(finance::record_allocated_payment),
        )
        .route(
            "/finance/payments/{id}/reverse",
            post(finance::reverse_payment),
        )
        .route("/finance/aging", get(finance::aging))
        .route(
            "/invoices/requests",
            get(invoices::list_requests).post(invoices::create_request),
        )
        .route("/invoices/requests/{id}", get(invoices::get_request))
        .route(
            "/invoices/requests/{id}/submit",
            post(invoices::submit_request),
        )
        .route(
            "/invoices/requests/{id}/approve",
            post(invoices::approve_request),
        )
        .route(
            "/invoices/requests/{id}/reject",
            post(invoices::reject_request),
        )
        .route(
            "/invoices/requests/{id}/cancel",
            post(invoices::cancel_request),
        )
        .route(
            "/invoices/requests/{id}/handoffs",
            get(invoices::list_handoffs).post(invoices::queue_handoff),
        )
        .route("/invoices/handoffs/{id}", get(invoices::get_handoff))
        .route(
            "/invoices/handoffs/{id}/start",
            post(invoices::start_handoff),
        )
        .route(
            "/invoices/handoffs/{id}/complete",
            post(invoices::complete_handoff),
        )
        .route(
            "/invoices/handoffs/{id}/reconcile",
            post(invoices::reconcile_handoff),
        )
        .route(
            "/invoices/external-invoices",
            get(invoices::list_external_invoices).post(invoices::create_external_invoice),
        )
        .route(
            "/invoices/external-invoices/{id}",
            get(invoices::get_external_invoice),
        )
        .route(
            "/invoices/external-invoices/{id}/events",
            get(invoices::list_external_invoice_events)
                .post(invoices::record_external_invoice_event),
        )
        .route("/ai/tools", get(ai::list_tools))
        .route("/ai/tools/invoke", post(ai::invoke_tool))
        .route("/ai/provider", get(ai::provider_status))
        .route("/ai/chat", post(ai::chat))
        .route("/ai/knowledge", post(ai::index_knowledge))
        .route("/ai/knowledge/search", get(ai::search_knowledge))
        .route("/ai/grounded-chat", post(ai::grounded_chat))
        .route("/ai/evaluations", post(ai::evaluate))
        .route("/export/skus", get(export::export_skus))
        .route("/export/reels", get(export::export_reels))
        .route("/export/finance", get(export::export_finance))
        .route("/export/jobs", post(export::create_job))
        .route("/print/jobs", get(printing::list).post(printing::prepare))
        .route("/print/jobs/{id}", get(printing::get))
        .route("/print/jobs/{id}/begin", post(printing::begin))
        .route("/print/jobs/{id}/spooled", post(printing::spooled))
        .route("/print/jobs/{id}/fail", post(printing::fail))
        .route("/print/jobs/{id}/exported", post(printing::exported))
        .route("/print/jobs/{id}/retry", post(printing::retry))
        .route("/print/jobs/{id}/cancel", post(printing::cancel))
        .route("/auth/me", get(identity::me))
        .route("/auth/logout", post(identity::logout))
        .route(
            "/roles",
            get(identity::list_roles).post(identity::create_role),
        )
        .route(
            "/roles/{id}",
            get(identity::get_role)
                .put(identity::update_role)
                .delete(identity::delete_role),
        )
        .route("/roles/{id}/audit", get(identity::role_audit))
        .route(
            "/roles/{id}/authorization",
            get(identity::role_authorization).put(identity::replace_role_authorization),
        )
        .route(
            "/authorization/catalog",
            get(identity::authorization_catalog),
        )
        .route(
            "/users",
            get(identity::list_users).post(identity::create_user),
        )
        .route("/users/{id}", get(identity::get_user))
        .route(
            "/users/{id}/status",
            axum::routing::patch(identity::update_user_status),
        )
        .route(
            "/users/{id}/roles",
            axum::routing::put(identity::replace_roles),
        )
        .route("/users/{id}/sessions", get(identity::list_user_sessions))
        .route(
            "/users/{id}/sessions/{session_id}",
            axum::routing::delete(identity::revoke_session),
        )
        .route("/users/{id}/audit", get(identity::user_audit))
        .route(
            "/users/{id}/authorization",
            get(identity::user_authorization).put(identity::replace_user_authorization),
        );
    let health_database = database.clone();
    let protected = if let Some(database) = database {
        // StockPlanningService 与仓储同源注入，避免为兼容既有 AppState 字面量而复制数据库连接。
        let stock_planning = StockPlanningService::new(database.clone());
        let reel_assets = ReelAssetService::new(database.clone());
        let imports = ImportService::new(database.clone());
        let opening_stock = OpeningStockService::new(database.clone());
        let background = BackgroundService::new(database.clone());
        let outbox = OutboxWorker::new(database.clone(), 30, 50);
        let ai_runtime = crate::ai_runtime::AiRuntime::from_environment(
            database.clone(),
            state.attachments.clone(),
        )?;
        protected
            .layer(Extension(ai_runtime))
            .layer(Extension(stock_planning))
            .layer(Extension(reel_assets))
            .layer(Extension(imports))
            .layer(Extension(opening_stock))
            .layer(Extension(background))
            .layer(Extension(outbox))
            .layer(Extension(database))
    } else {
        protected
    };
    let protected = protected.route_layer(axum::middleware::from_fn_with_state(
        state.clone(),
        auth_middleware,
    ));

    let router = Router::new()
        .route("/api/v1/health", get(health::health))
        .route("/api/v1/auth/login", post(identity::login))
        .route(
            "/api/v1/mobile/pairings/redeem",
            post(mobile::redeem_pairing),
        )
        .route("/mobile", get(mobile::mobile_page))
        .route("/mobile/app.js", get(mobile::mobile_script))
        .route("/mobile/manifest.webmanifest", get(mobile::mobile_manifest))
        .route("/mobile/sw.js", get(mobile::mobile_worker))
        .route("/mobile/icon.svg", get(mobile::mobile_icon))
        .route("/mobile/{*path}", get(mobile::not_found))
        .nest("/api/v1", protected)
        .with_state(state);
    Ok(match health_database {
        Some(database) => router.layer(Extension(database)),
        None => router,
    })
}
