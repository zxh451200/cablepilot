//! 安全库存桌面闭环：仓库 + SKU 策略、规划刷新、告警确认与采购申请草稿。
//!
//! 页面只通过 WorkspaceBackend；Solo 直调 StockPlanningService，Business 走真实 HTTP。
//! 所有写操作保留完整请求与幂等键，未知结果只能重试原请求。

use crate::app::CablePilotApp;
use crate::backend::{
    AcknowledgeStockAlertInput, ConvertPurchaseSuggestionInput, PendingWrite,
    RefreshStockPlanningInput, RetryableRequest, SaveStockPolicyInput,
};
use crate::theme::{self, color};
use crate::workbench::{picker_row, section_title, text_of, Workbench};
use cablepilot_core::domain::identity::permission;
use cablepilot_core::domain::partner::PartnerType;
use cablepilot_core::domain::stock_policy::{
    PurchaseRequestDraft, PurchaseSuggestion, PurchaseSuggestionStatus, StockAlert,
    StockAlertStatus, StockPolicy,
};
use cablepilot_core::services::stock_policy::StockRefreshResult;
use cablepilot_core::AppError;
use gpui_kit::base::Disableable;
use gpui_kit::component::button::*;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;
use rust_decimal::Decimal;
use time::OffsetDateTime;
use uuid::Uuid;

type Dimension = (Uuid, Uuid);

#[derive(Clone, PartialEq)]
struct PolicyDraft {
    target_stock: String,
    min_order_qty: String,
    order_multiple: String,
    lead_time_days: String,
    enabled: bool,
}

#[derive(Default)]
pub struct StockPolicyForm {
    loaded: bool,
    policies: Vec<StockPolicy>,
    alerts: Vec<StockAlert>,
    suggestions: Vec<PurchaseSuggestion>,
    pub warehouse_id: Option<Uuid>,
    pub sku_id: Option<Uuid>,
    selected_alert: Option<Uuid>,
    selected_suggestion: Option<Uuid>,
    selected_supplier: Option<Uuid>,
    form_dimension: Option<Dimension>,
    form_policy_version: Option<i64>,
    form_baseline: Option<PolicyDraft>,
    policy_enabled: bool,
    last_result: Option<StockRefreshResult>,
    last_result_dimension: Option<Dimension>,
    last_draft: Option<PurchaseRequestDraft>,
    last_draft_dimension: Option<Dimension>,
    last_draft_suggestion: Option<Uuid>,
    target_stock: Option<Entity<InputState>>,
    min_order_qty: Option<Entity<InputState>>,
    order_multiple: Option<Entity<InputState>>,
    lead_time_days: Option<Entity<InputState>>,
    reason: Option<Entity<InputState>>,
    convert_note: Option<Entity<InputState>>,
    pending_save: PendingWrite<SaveStockPolicyInput>,
    pending_refresh: PendingWrite<RefreshStockPlanningInput>,
    pending_ack: PendingWrite<AcknowledgeStockAlertInput>,
    pending_convert: PendingWrite<ConvertPurchaseSuggestionInput>,
}

impl StockPolicyForm {
    pub fn invalidate(&mut self) {
        self.loaded = false;
        self.last_result = None;
        self.last_result_dimension = None;
        self.last_draft = None;
        self.last_draft_dimension = None;
        self.last_draft_suggestion = None;
    }

    pub fn ensure(&mut self, window: &mut Window, cx: &mut Context<CablePilotApp>) {
        if self.target_stock.is_none() {
            self.target_stock =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("目标库存，如 100")));
        }
        if self.min_order_qty.is_none() {
            self.min_order_qty = Some(cx.new(|cx| InputState::new(window, cx).default_value("0")));
        }
        if self.order_multiple.is_none() {
            self.order_multiple = Some(cx.new(|cx| InputState::new(window, cx).default_value("1")));
        }
        if self.lead_time_days.is_none() {
            self.lead_time_days = Some(cx.new(|cx| InputState::new(window, cx).default_value("7")));
        }
        if self.reason.is_none() {
            self.reason =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("必填策略变更原因")));
        }
        if self.convert_note.is_none() {
            self.convert_note =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("可选采购申请备注")));
        }
    }

    fn has_pending(&self) -> bool {
        self.pending_save.has_request()
            || self.pending_refresh.has_request()
            || self.pending_ack.has_request()
            || self.pending_convert.has_request()
    }
}

pub fn render(
    app: &mut CablePilotApp,
    window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let Some(wb) = app.workbench.as_mut() else {
        return div().into_any_element();
    };
    wb.stock_form.ensure(window, cx);
    if !wb.stock_form.loaded {
        refresh_stock_data(wb);
    }
    if wb.stock_form.warehouse_id.is_none() {
        wb.stock_form.warehouse_id = Some(wb.warehouse.id);
    }
    if wb.stock_form.sku_id.is_none() {
        wb.stock_form.sku_id = wb.skus.first().map(|sku| sku.id);
    }
    reconcile_selection(wb);
    sync_policy_form_if_needed(wb, window, cx);

    let left = render_left(wb, cx);
    let right = render_right(wb, window, cx);
    div()
        .id("stock-policy-workspace")
        .w_full()
        .h_full()
        .min_h_0()
        .flex()
        .flex_row()
        .gap_2()
        .p_2()
        .text_size(px(13.))
        .child(left)
        .child(right)
        .into_any_element()
}

fn refresh_stock_data(wb: &mut Workbench) {
    wb.stock_form.loaded = true;
    let backend = wb.backend.clone();
    match wb
        .runtime
        .block_on(async move { backend.list_stock_policies().await })
    {
        Ok(policies) => wb.stock_form.policies = policies,
        Err(error) => wb.set_error(format!("加载补货策略失败：{error}")),
    }
    let backend = wb.backend.clone();
    match wb
        .runtime
        .block_on(async move { backend.list_stock_alerts(None).await })
    {
        Ok(alerts) => wb.stock_form.alerts = alerts,
        Err(error) => wb.set_error(format!("加载安全库存告警失败：{error}")),
    }
    let backend = wb.backend.clone();
    match wb
        .runtime
        .block_on(async move { backend.list_purchase_suggestions().await })
    {
        Ok(suggestions) => wb.stock_form.suggestions = suggestions,
        Err(error) => wb.set_error(format!("加载采购建议失败：{error}")),
    }
}

fn reload_after_success(wb: &mut Workbench, notice: &str) {
    wb.error = None;
    refresh_stock_data(wb);
    if wb.error.is_none() {
        wb.set_notice(notice);
    }
}

fn report_write_error(wb: &mut Workbench, action: &str, error: AppError) {
    match error {
        AppError::Conflict(message) => {
            refresh_stock_data(wb);
            wb.set_error(format!("{action}版本冲突：{message}；已刷新，请核对后重试"));
        }
        AppError::Storage(message) => wb.set_error(format!(
            "{action}结果未确认（{message}）；请点击原操作按钮重试，系统会复用幂等键"
        )),
        error => wb.set_error(format!("{action}失败：{error}")),
    }
}

fn saved_or_prepare<T: RetryableRequest>(pending: &mut PendingWrite<T>, request: T) -> T {
    if let Some(saved) = pending.request() {
        saved
    } else {
        pending.prepare(request)
    }
}

fn can_plan(wb: &Workbench) -> bool {
    wb.access.can(permission::INVENTORY_ADJUST) || wb.access.can(permission::PURCHASE_MANAGE)
}

fn can_purchase(wb: &Workbench) -> bool {
    wb.access.can(permission::PURCHASE_MANAGE)
}

fn selected_dimension(wb: &Workbench) -> Option<Dimension> {
    Some((wb.stock_form.warehouse_id?, wb.stock_form.sku_id?))
}

fn current_policy(wb: &Workbench, dimension: Dimension) -> Option<&StockPolicy> {
    wb.stock_form
        .policies
        .iter()
        .find(|policy| policy.warehouse_id == dimension.0 && policy.sku_id == dimension.1)
}

fn ordered_alerts(alerts: &[StockAlert]) -> Vec<StockAlert> {
    let mut values = alerts.to_vec();
    values.sort_by(|left, right| {
        status_rank(left.status)
            .cmp(&status_rank(right.status))
            .then_with(|| right.last_detected_at.cmp(&left.last_detected_at))
            .then_with(|| right.episode_no.cmp(&left.episode_no))
    });
    values
}

fn status_rank(status: StockAlertStatus) -> u8 {
    match status {
        StockAlertStatus::Open => 0,
        StockAlertStatus::Acknowledged => 1,
        StockAlertStatus::Resolved => 2,
    }
}

fn ordered_suggestions(suggestions: &[PurchaseSuggestion]) -> Vec<PurchaseSuggestion> {
    let mut values = suggestions.to_vec();
    values.sort_by(|left, right| {
        suggestion_rank(left.status)
            .cmp(&suggestion_rank(right.status))
            .then_with(|| right.updated_at.cmp(&left.updated_at))
            .then_with(|| right.version.cmp(&left.version))
    });
    values
}

fn suggestion_rank(status: PurchaseSuggestionStatus) -> u8 {
    match status {
        PurchaseSuggestionStatus::Open => 0,
        PurchaseSuggestionStatus::Converted => 1,
        PurchaseSuggestionStatus::Dismissed => 2,
    }
}

fn reconcile_selection(wb: &mut Workbench) {
    let Some(dimension) = selected_dimension(wb) else {
        wb.stock_form.selected_alert = None;
        wb.stock_form.selected_suggestion = None;
        return;
    };
    if wb.stock_form.selected_alert.is_none_or(|id| {
        !wb.stock_form
            .alerts
            .iter()
            .any(|alert| alert.id == id && (alert.warehouse_id, alert.sku_id) == dimension)
    }) {
        wb.stock_form.selected_alert = ordered_alerts(&wb.stock_form.alerts)
            .into_iter()
            .find(|alert| (alert.warehouse_id, alert.sku_id) == dimension)
            .map(|alert| alert.id);
    }
    if wb.stock_form.selected_suggestion.is_none_or(|id| {
        !wb.stock_form.suggestions.iter().any(|suggestion| {
            suggestion.id == id && (suggestion.warehouse_id, suggestion.sku_id) == dimension
        })
    }) {
        wb.stock_form.selected_suggestion = ordered_suggestions(&wb.stock_form.suggestions)
            .into_iter()
            .find(|suggestion| (suggestion.warehouse_id, suggestion.sku_id) == dimension)
            .map(|suggestion| suggestion.id);
    }
    if wb.stock_form.selected_supplier.is_some_and(|id| {
        !wb.partners.iter().any(|partner| {
            partner.id == id
                && matches!(
                    partner.partner_type,
                    PartnerType::Supplier | PartnerType::Both
                )
                && partner.status.as_code() == "active"
        })
    }) {
        wb.stock_form.selected_supplier = None;
    }
    if wb
        .stock_form
        .last_result_dimension
        .is_some_and(|result_dimension| result_dimension != dimension)
    {
        wb.stock_form.last_result = None;
        wb.stock_form.last_result_dimension = None;
    }
    if wb
        .stock_form
        .last_draft_dimension
        .is_some_and(|draft_dimension| draft_dimension != dimension)
    {
        wb.stock_form.last_draft = None;
        wb.stock_form.last_draft_dimension = None;
        wb.stock_form.last_draft_suggestion = None;
    }
}

fn read_policy_draft(wb: &Workbench, cx: &Context<CablePilotApp>) -> PolicyDraft {
    PolicyDraft {
        target_stock: text_of(&wb.stock_form.target_stock, cx),
        min_order_qty: text_of(&wb.stock_form.min_order_qty, cx),
        order_multiple: text_of(&wb.stock_form.order_multiple, cx),
        lead_time_days: text_of(&wb.stock_form.lead_time_days, cx),
        enabled: wb.stock_form.policy_enabled,
    }
}

fn policy_form_dirty(wb: &Workbench, cx: &Context<CablePilotApp>) -> bool {
    wb.stock_form
        .form_baseline
        .as_ref()
        .is_some_and(|baseline| &read_policy_draft(wb, cx) != baseline)
}

fn sync_policy_form_if_needed(
    wb: &mut Workbench,
    window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) {
    let Some(dimension) = selected_dimension(wb) else {
        return;
    };
    let version = current_policy(wb, dimension).map(|policy| policy.version);
    if wb.stock_form.form_dimension != Some(dimension)
        || (wb.stock_form.form_policy_version != version
            && !policy_form_dirty(wb, cx)
            && !wb.stock_form.pending_save.has_request())
    {
        sync_policy_form(wb, window, cx);
    }
}

fn sync_policy_form(wb: &mut Workbench, window: &mut Window, cx: &mut Context<CablePilotApp>) {
    let Some(dimension) = selected_dimension(wb) else {
        return;
    };
    let policy = current_policy(wb, dimension).cloned();
    let sku = wb.skus.iter().find(|sku| sku.id == dimension.1);
    let draft = PolicyDraft {
        target_stock: policy
            .as_ref()
            .map(|policy| policy.target_stock.normalize().to_string())
            .or_else(|| sku.map(|sku| sku.safety_stock.normalize().to_string()))
            .unwrap_or_else(|| "0".into()),
        min_order_qty: policy
            .as_ref()
            .map(|policy| policy.min_order_qty.normalize().to_string())
            .unwrap_or_else(|| "0".into()),
        order_multiple: policy
            .as_ref()
            .map(|policy| policy.order_multiple.normalize().to_string())
            .unwrap_or_else(|| "1".into()),
        lead_time_days: policy
            .as_ref()
            .map(|policy| policy.lead_time_days.to_string())
            .unwrap_or_else(|| "7".into()),
        enabled: policy.as_ref().map_or(true, |policy| policy.enabled),
    };
    set_input(
        &mut wb.stock_form.target_stock,
        &draft.target_stock,
        window,
        cx,
    );
    set_input(
        &mut wb.stock_form.min_order_qty,
        &draft.min_order_qty,
        window,
        cx,
    );
    set_input(
        &mut wb.stock_form.order_multiple,
        &draft.order_multiple,
        window,
        cx,
    );
    set_input(
        &mut wb.stock_form.lead_time_days,
        &draft.lead_time_days,
        window,
        cx,
    );
    set_input(&mut wb.stock_form.reason, "", window, cx);
    wb.stock_form.policy_enabled = draft.enabled;
    wb.stock_form.form_dimension = Some(dimension);
    wb.stock_form.form_policy_version = policy.map(|policy| policy.version);
    wb.stock_form.form_baseline = Some(draft);
}

fn set_input(
    state: &mut Option<Entity<InputState>>,
    value: &str,
    window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) {
    if let Some(state) = state {
        state.update(cx, |state, state_cx| {
            state.set_value(value, window, state_cx)
        });
    }
}

fn build_save_input(
    wb: &mut Workbench,
    cx: &Context<CablePilotApp>,
) -> Result<SaveStockPolicyInput, String> {
    let dimension = selected_dimension(wb).ok_or_else(|| "请先选择仓库和商品".to_string())?;
    let target_stock = wb
        .parse_decimal(&text_of(&wb.stock_form.target_stock, cx), "目标库存")
        .ok_or_else(|| "目标库存无效".to_string())?;
    let min_order_qty = wb
        .parse_decimal(&text_of(&wb.stock_form.min_order_qty, cx), "最小起订量")
        .ok_or_else(|| "最小起订量无效".to_string())?;
    let order_multiple = wb
        .parse_decimal(&text_of(&wb.stock_form.order_multiple, cx), "订货倍数")
        .ok_or_else(|| "订货倍数无效".to_string())?;
    if target_stock < Decimal::ZERO || min_order_qty < Decimal::ZERO {
        return Err("目标库存和最小起订量不能为负数".into());
    }
    if order_multiple <= Decimal::ZERO {
        return Err("订货倍数必须大于 0".into());
    }
    let lead_time_days = text_of(&wb.stock_form.lead_time_days, cx)
        .trim()
        .parse::<u32>()
        .map_err(|_| "采购提前期必须是非负整数".to_string())?;
    let reason = text_of(&wb.stock_form.reason, cx);
    if reason.trim().is_empty() {
        return Err("策略变更原因不能为空".into());
    }
    Ok(SaveStockPolicyInput {
        warehouse_id: dimension.0,
        sku_id: dimension.1,
        target_stock,
        min_order_qty,
        order_multiple,
        lead_time_days,
        enabled: wb.stock_form.policy_enabled,
        expected_version: current_policy(wb, dimension).map(|policy| policy.version),
        reason: reason.trim().into(),
        idempotency_key: String::new(),
    })
}

fn pane(width: f32) -> Div {
    div()
        .w(px(width))
        .flex_shrink_0()
        .min_h_0()
        .flex()
        .flex_col()
        .border_1()
        .border_color(color(theme::BORDER))
        .bg(color(theme::SURFACE))
        .overflow_hidden()
}

fn render_left(wb: &mut Workbench, cx: &mut Context<CablePilotApp>) -> AnyElement {
    let warehouse_id = wb.stock_form.warehouse_id;
    let sku_id = wb.stock_form.sku_id;
    let alerts = ordered_alerts(&wb.stock_form.alerts);
    let suggestions = ordered_suggestions(&wb.stock_form.suggestions);
    let selected_alert = wb.stock_form.selected_alert;
    let selected_suggestion = wb.stock_form.selected_suggestion;
    let pending = wb.stock_form.has_pending();

    pane(360.)
        .child(
            div()
                .flex_shrink_0()
                .p_2()
                .border_b_1()
                .border_color(color(theme::BORDER))
                .child(section_title("仓库 / 商品 / 预警 / 建议")),
        )
        .child(
            div()
                .flex_1()
                .min_h_0()
                .overflow_y_scrollbar()
                .p_2()
                .flex()
                .flex_col()
                .gap_2()
                .child(div().text_color(color(theme::TEXT_SECONDARY)).child("仓库"))
                .children(wb.warehouses.iter().map(|warehouse| {
                    let id = warehouse.id;
                    let target_sku = wb.skus.first().map(|sku| sku.id);
                    picker_row(
                        format!("stock-warehouse-{id}"),
                        format!("{} · {}", warehouse.code, warehouse.name),
                        String::new(),
                        warehouse_id == Some(id),
                        cx,
                        move |app, _cx| {
                            let Some(wb) = app.workbench.as_mut() else {
                                return;
                            };
                            if wb.stock_form.has_pending() {
                                wb.set_error("存在结果待确认的写请求；请先重试原请求");
                                return;
                            }
                            wb.stock_form.warehouse_id = Some(id);
                            wb.stock_form.sku_id = target_sku;
                            wb.stock_form.selected_supplier = None;
                        },
                    )
                }))
                .child(
                    div()
                        .text_color(color(theme::TEXT_SECONDARY))
                        .child("商品（安全库存由商品资料维护）"),
                )
                .child(
                    div()
                        .max_h(px(190.))
                        .overflow_y_scrollbar()
                        .flex()
                        .flex_col()
                        .children(wb.skus.iter().map(|sku| {
                            let id = sku.id;
                            picker_row(
                                format!("stock-sku-{id}"),
                                sku.code.clone(),
                                format!("{} · 安全 {}", sku.name, sku.safety_stock.normalize()),
                                sku_id == Some(id),
                                cx,
                                move |app, _cx| {
                                    let Some(wb) = app.workbench.as_mut() else {
                                        return;
                                    };
                                    if wb.stock_form.warehouse_id.is_none() {
                                        return;
                                    };
                                    if wb.stock_form.has_pending() {
                                        wb.set_error("存在结果待确认的写请求；请先重试原请求");
                                        return;
                                    }
                                    wb.stock_form.sku_id = Some(id);
                                    wb.stock_form.selected_supplier = None;
                                },
                            )
                        })),
                )
                .child(
                    div()
                        .border_t_1()
                        .border_color(color(theme::BORDER))
                        .child(section_title("安全库存告警")),
                )
                .child(
                    div()
                        .max_h(px(190.))
                        .overflow_y_scrollbar()
                        .flex()
                        .flex_col()
                        .children(alerts.iter().map(|alert| {
                            let id = alert.id;
                            picker_row(
                                format!("stock-alert-{id}"),
                                format!(
                                    "episode {} · {}",
                                    alert.episode_no,
                                    alert_label(alert.status)
                                ),
                                format!(
                                    "{} · 策略 v{} · 可用 {} / 安全 {}",
                                    dimension_label(wb, alert.warehouse_id, alert.sku_id),
                                    alert.policy_version,
                                    alert.inventory_snapshot.available().unwrap_or_default(),
                                    alert.threshold_stock.normalize()
                                ),
                                selected_alert == Some(id),
                                cx,
                                move |app, cx| {
                                    let Some(wb) = app.workbench.as_mut() else {
                                        return;
                                    };
                                    if wb.stock_form.has_pending() {
                                        wb.set_error("存在结果待确认的写请求；请先重试原请求");
                                        return;
                                    }
                                    wb.stock_form.selected_alert = Some(id);
                                    let Some(alert) = wb
                                        .stock_form
                                        .alerts
                                        .iter()
                                        .find(|alert| alert.id == id)
                                        .cloned()
                                    else {
                                        return;
                                    };
                                    wb.stock_form.warehouse_id = Some(alert.warehouse_id);
                                    wb.stock_form.sku_id = Some(alert.sku_id);
                                    wb.stock_form.selected_supplier = None;
                                    cx.notify();
                                },
                            )
                        })),
                )
                .child(if alerts.is_empty() {
                    div()
                        .text_color(color(theme::TEXT_SECONDARY))
                        .child("暂无告警")
                        .into_any_element()
                } else {
                    div().into_any_element()
                })
                .child(
                    div()
                        .border_t_1()
                        .border_color(color(theme::BORDER))
                        .child(section_title("采购建议")),
                )
                .children(suggestions.iter().map(|suggestion| {
                    let id = suggestion.id;
                    picker_row(
                        format!("stock-suggestion-{id}"),
                        format!(
                            "{} {}",
                            suggestion.assessment.suggested_qty.normalize(),
                            suggestion.inventory_snapshot.unit
                        ),
                        format!(
                            "{} · {} · v{}",
                            dimension_label(wb, suggestion.warehouse_id, suggestion.sku_id),
                            suggestion_label(suggestion.status),
                            suggestion.version
                        ),
                        selected_suggestion == Some(id),
                        cx,
                        move |app, cx| {
                            let Some(wb) = app.workbench.as_mut() else {
                                return;
                            };
                            if wb.stock_form.has_pending() {
                                wb.set_error("存在结果待确认的写请求；请先重试原请求");
                                return;
                            }
                            let Some(suggestion) = wb
                                .stock_form
                                .suggestions
                                .iter()
                                .find(|suggestion| suggestion.id == id)
                                .cloned()
                            else {
                                return;
                            };
                            wb.stock_form.selected_suggestion = Some(id);
                            wb.stock_form.warehouse_id = Some(suggestion.warehouse_id);
                            wb.stock_form.sku_id = Some(suggestion.sku_id);
                            wb.stock_form.selected_supplier = None;
                            cx.notify();
                        },
                    )
                }))
                .child(if suggestions.is_empty() {
                    div()
                        .text_color(color(theme::TEXT_SECONDARY))
                        .child("暂无采购建议")
                        .into_any_element()
                } else {
                    div().into_any_element()
                })
                .child(if pending {
                    div()
                        .text_color(color(theme::WARNING))
                        .child("有写请求结果待确认；切换选择已锁定。")
                        .into_any_element()
                } else {
                    div().into_any_element()
                }),
        )
        .into_any_element()
}

fn render_right(
    wb: &mut Workbench,
    window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    div()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .flex()
        .flex_col()
        .border_1()
        .border_color(color(theme::BORDER))
        .bg(color(theme::SURFACE))
        .overflow_hidden()
        .child(
            div()
                .flex_shrink_0()
                .p_2()
                .border_b_1()
                .border_color(color(theme::BORDER))
                .child(section_title("补货策略与库存计划")),
        )
        .child(
            div()
                .flex_1()
                .min_h_0()
                .overflow_y_scrollbar()
                .p_2()
                .flex()
                .flex_col()
                .gap_2()
                .child(render_dimension_toolbar(wb, cx))
                .child(render_policy(wb, window, cx))
                .child(render_plan(wb))
                .child(render_alert(wb, cx))
                .child(render_suggestion(wb, window, cx))
                .child(render_draft(wb)),
        )
        .into_any_element()
}

fn render_dimension_toolbar(wb: &mut Workbench, cx: &mut Context<CablePilotApp>) -> AnyElement {
    let dimension = selected_dimension(wb);
    let sku = dimension.and_then(|(_, sku_id)| wb.skus.iter().find(|sku| sku.id == sku_id));
    let policy_version = dimension
        .and_then(|dimension| current_policy(wb, dimension))
        .map(|policy| policy.version);
    let can_refresh = dimension.is_some()
        && can_plan(wb)
        && (!wb.stock_form.has_pending() || wb.stock_form.pending_refresh.has_request());
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap_2()
        .child(div().flex_1().min_w_0().child(match dimension {
            Some((warehouse_id, sku_id)) => format!(
                "{} · {} · 安全库存 {}{}",
                dimension_label(wb, warehouse_id, sku_id),
                sku.map_or("—", |sku| sku.base_unit_code.as_str()),
                sku.map_or(Decimal::ZERO, |sku| sku.safety_stock),
                policy_version.map_or_else(String::new, |version| format!(" · 策略 v{version}"))
            ),
            None => "请选择仓库和商品".into(),
        }))
        .child(
            Button::new("stock-reload")
                .label("重载列表")
                .compact()
                .ghost()
                .on_click(cx.listener(|app, _, _, cx| {
                    let Some(wb) = app.workbench.as_mut() else {
                        return;
                    };
                    refresh_stock_data(wb);
                    cx.notify();
                })),
        )
        .child(
            Button::new("stock-refresh-plan")
                .label("刷新库存计划")
                .compact()
                .disabled(!can_refresh)
                .on_click(cx.listener(|app, _, _, cx| {
                    let Some(wb) = app.workbench.as_mut() else {
                        return;
                    };
                    if !can_plan(wb) {
                        wb.set_error("当前账号无权刷新库存计划");
                        return;
                    }
                    let Some(dimension) = selected_dimension(wb) else {
                        wb.set_error("请先选择仓库和商品");
                        return;
                    };
                    let now = OffsetDateTime::now_utc();
                    let as_of = wb
                        .stock_form
                        .alerts
                        .iter()
                        .filter(|alert| (alert.warehouse_id, alert.sku_id) == dimension)
                        .map(|alert| alert.last_detected_at)
                        .chain(
                            wb.stock_form
                                .suggestions
                                .iter()
                                .filter(|suggestion| {
                                    (suggestion.warehouse_id, suggestion.sku_id) == dimension
                                })
                                .map(|suggestion| suggestion.updated_at),
                        )
                        .fold(now, |latest, observed| latest.max(observed));
                    let input = RefreshStockPlanningInput {
                        warehouse_id: dimension.0,
                        sku_id: dimension.1,
                        as_of,
                        idempotency_key: String::new(),
                    };
                    let input = saved_or_prepare(&mut wb.stock_form.pending_refresh, input);
                    let backend = wb.backend.clone();
                    let result = wb
                        .runtime
                        .block_on(async move { backend.refresh_stock_planning(input).await });
                    match result {
                        Ok(result) => {
                            wb.stock_form.pending_refresh.clear();
                            wb.stock_form.last_result_dimension = Some(dimension);
                            wb.stock_form.last_result = Some(result.clone());
                            if let Some(alert) = result.alert {
                                wb.stock_form.selected_alert = Some(alert.id);
                            }
                            if let Some(suggestion) = result.suggestion {
                                wb.stock_form.selected_suggestion = Some(suggestion.id);
                            }
                            reload_after_success(wb, "库存计划已刷新");
                        }
                        Err(error) => {
                            if !matches!(&error, AppError::Storage(_)) {
                                wb.stock_form.pending_refresh.clear();
                            }
                            report_write_error(wb, "刷新库存计划", error)
                        }
                    }
                    cx.notify();
                })),
        )
        .into_any_element()
}

fn render_policy(
    wb: &mut Workbench,
    _window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let dimension = selected_dimension(wb);
    let locked = wb.stock_form.pending_save.has_request();
    let can_save = dimension.is_some()
        && can_purchase(wb)
        && (!wb.stock_form.has_pending() || wb.stock_form.pending_save.has_request());
    let target_stock = wb.stock_form.target_stock.clone().unwrap();
    let min_order_qty = wb.stock_form.min_order_qty.clone().unwrap();
    let order_multiple = wb.stock_form.order_multiple.clone().unwrap();
    let lead_time_days = wb.stock_form.lead_time_days.clone().unwrap();
    let reason = wb.stock_form.reason.clone().unwrap();
    let enabled = wb.stock_form.policy_enabled;
    let retry = locked;

    div()
        .flex()
        .flex_col()
        .gap_2()
        .border_t_1()
        .border_color(color(theme::BORDER))
        .child(section_title("仓库补货策略"))
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap_2()
                .child(policy_field("目标库存*", &target_stock, 110., locked))
                .child(policy_field("最小起订量", &min_order_qty, 100., locked))
                .child(policy_field("订货倍数*", &order_multiple, 90., locked))
                .child(policy_field("提前期(天)", &lead_time_days, 80., locked)),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .w(px(110.))
                        .text_right()
                        .text_color(color(theme::TEXT_SECONDARY))
                        .child("规划状态"),
                )
                .child(
                    Button::new("stock-policy-enabled")
                        .label("启用")
                        .compact()
                        .when(enabled, |button| button.primary())
                        .disabled(!can_purchase(wb) || locked)
                        .on_click(cx.listener(|app, _, _, cx| {
                            let Some(wb) = app.workbench.as_mut() else {
                                return;
                            };
                            if !can_purchase(wb) || wb.stock_form.pending_save.has_request() {
                                return;
                            }
                            wb.stock_form.policy_enabled = true;
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("stock-policy-disabled")
                        .label("停用")
                        .compact()
                        .when(!enabled, |button| button.primary())
                        .disabled(!can_purchase(wb) || locked)
                        .on_click(cx.listener(|app, _, _, cx| {
                            let Some(wb) = app.workbench.as_mut() else {
                                return;
                            };
                            if !can_purchase(wb) || wb.stock_form.pending_save.has_request() {
                                return;
                            }
                            wb.stock_form.policy_enabled = false;
                            cx.notify();
                        })),
                )
                .child(
                    div()
                        .flex_1()
                        .text_color(color(theme::TEXT_SECONDARY))
                        .child("安全库存阈值在商品资料中维护。"),
                ),
        )
        .child(policy_field("变更原因*", &reason, 360., locked))
        .child(
            Button::new("stock-save-policy")
                .label(if retry {
                    "重试原保存请求"
                } else {
                    "保存补货策略"
                })
                .compact()
                .disabled(!can_save)
                .on_click(cx.listener(move |app, _, window, cx| {
                    let Some(wb) = app.workbench.as_mut() else {
                        return;
                    };
                    if !can_purchase(wb) {
                        wb.set_error("当前账号无权管理补货策略");
                        return;
                    }
                    let input = match build_save_input(wb, cx) {
                        Ok(input) => input,
                        Err(message) => {
                            wb.set_error(message);
                            return;
                        }
                    };
                    let input = saved_or_prepare(&mut wb.stock_form.pending_save, input);
                    let backend = wb.backend.clone();
                    let result = wb
                        .runtime
                        .block_on(async move { backend.save_stock_policy(input).await });
                    match result {
                        Ok(_) => {
                            wb.stock_form.pending_save.clear();
                            reload_after_success(wb, "补货策略已保存");
                            sync_policy_form(wb, window, cx);
                        }
                        Err(error) => {
                            let conflict = matches!(&error, AppError::Conflict(_));
                            if !matches!(&error, AppError::Storage(_)) {
                                wb.stock_form.pending_save.clear();
                            }
                            report_write_error(wb, "保存补货策略", error);
                            if conflict {
                                sync_policy_form(wb, window, cx);
                            }
                        }
                    }
                    cx.notify();
                })),
        )
        .into_any_element()
}

fn policy_field(
    label: &'static str,
    state: &Entity<InputState>,
    width: f32,
    disabled: bool,
) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .child(
            div()
                .w(px(110.))
                .flex_shrink_0()
                .text_size(px(12.5))
                .text_right()
                .text_color(color(theme::TEXT_SECONDARY))
                .child(label),
        )
        .child(
            Input::new(state)
                .w(px(width))
                .text_size(px(13.))
                .disabled(disabled),
        )
}

fn render_plan(wb: &Workbench) -> AnyElement {
    let dimension = selected_dimension(wb);
    let result = dimension.and_then(|dimension| {
        wb.stock_form
            .last_result_dimension
            .filter(|source| *source == dimension)
            .and_then(|_| wb.stock_form.last_result.as_ref())
    });
    div()
        .flex()
        .flex_col()
        .gap_1()
        .border_t_1()
        .border_color(color(theme::BORDER))
        .child(section_title("库存计划证据"))
        .child(if let Some(result) = result {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(format!(
                    "在库 {} · 预留 {} · 冻结 {} · 可用 {}",
                    result.snapshot.on_hand.normalize(),
                    result.snapshot.reserved.normalize(),
                    result.snapshot.blocked.normalize(),
                    result.assessment.available.normalize()
                ))
                .child(format!(
                    "在途调拨 {} · 未结采购 {} · 来货 {} · 建议 {}",
                    result.snapshot.in_transit_transfer.normalize(),
                    result.snapshot.purchase_open.normalize(),
                    result.assessment.incoming.normalize(),
                    result.assessment.suggested_qty.normalize()
                ))
                .child(format!(
                    "目标 {} · 安全 {} · 缺口 {} · 策略 v{} · 快照 {}",
                    result.assessment.target_stock.normalize(),
                    result.assessment.safety_stock.normalize(),
                    result.assessment.shortage.normalize(),
                    result.assessment.policy_version,
                    result.snapshot.as_of
                ))
                .child(
                    div()
                        .text_color(if result.assessment.safety_stock_reached {
                            color(theme::WARNING)
                        } else {
                            color(theme::TEXT_SECONDARY)
                        })
                        .child(if result.assessment.safety_stock_reached {
                            "可用 ≤ 安全库存：告警成立"
                        } else {
                            "可用 > 安全库存：满足解除条件"
                        }),
                )
                .into_any_element()
        } else {
            div()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("选择仓库 + 商品后刷新库存计划。")
                .into_any_element()
        })
        .into_any_element()
}

fn render_alert(wb: &mut Workbench, cx: &mut Context<CablePilotApp>) -> AnyElement {
    let selected_id = wb.stock_form.selected_alert;
    let alert = selected_id.and_then(|id| {
        wb.stock_form
            .alerts
            .iter()
            .find(|alert| alert.id == id)
            .cloned()
    });
    let retry = wb.stock_form.pending_ack.has_request();
    let can_ack = can_plan(wb)
        && (!wb.stock_form.has_pending() || retry)
        && (retry
            || alert
                .as_ref()
                .is_some_and(|alert| alert.status == StockAlertStatus::Open));
    div()
        .flex()
        .flex_col()
        .gap_2()
        .border_t_1()
        .border_color(color(theme::BORDER))
        .child(section_title("告警确认"))
        .child(if let Some(alert) = alert {
            let alert_id = alert.id;
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(format!(
                    "episode {} · 策略 v{} · {} · 阈值 {} · 可用 {}",
                    alert.episode_no,
                    alert.policy_version,
                    alert_label(alert.status),
                    alert.threshold_stock.normalize(),
                    alert.inventory_snapshot.available().unwrap_or_default()
                ))
                .child(
                    div()
                        .text_color(color(theme::TEXT_SECONDARY))
                        .child(format!(
                            "最后检测 {} · 可用 = 在库 - 预留 - 冻结",
                            alert.last_detected_at
                        )),
                )
                .child(
                    Button::new("stock-ack-alert")
                        .label(if retry {
                            "重试原确认请求"
                        } else {
                            "按 episode + 策略版本确认"
                        })
                        .compact()
                        .disabled(!can_ack)
                        .on_click(cx.listener(move |app, _, _, cx| {
                            let Some(wb) = app.workbench.as_mut() else {
                                return;
                            };
                            if !can_plan(wb) {
                                wb.set_error("当前账号无权确认安全库存告警");
                                return;
                            }
                            let input = if let Some(input) = wb.stock_form.pending_ack.request() {
                                input
                            } else {
                                let Some(alert) = wb
                                    .stock_form
                                    .alerts
                                    .iter()
                                    .find(|alert| alert.id == alert_id)
                                    .cloned()
                                else {
                                    wb.set_error("告警已不存在，请重载列表");
                                    return;
                                };
                                if alert.status != StockAlertStatus::Open {
                                    wb.set_error("只有 open 告警可以确认");
                                    return;
                                }
                                let input = AcknowledgeStockAlertInput {
                                    warehouse_id: alert.warehouse_id,
                                    sku_id: alert.sku_id,
                                    expected_episode_no: alert.episode_no,
                                    expected_policy_version: alert.policy_version,
                                    acknowledged_at: OffsetDateTime::now_utc()
                                        .max(alert.last_detected_at),
                                    idempotency_key: String::new(),
                                };
                                saved_or_prepare(&mut wb.stock_form.pending_ack, input)
                            };
                            let backend = wb.backend.clone();
                            let result = wb.runtime.block_on(async move {
                                backend.acknowledge_stock_alert(input).await
                            });
                            match result {
                                Ok(_) => {
                                    wb.stock_form.pending_ack.clear();
                                    reload_after_success(wb, "告警已确认；库存未改变");
                                }
                                Err(error) => {
                                    if !matches!(&error, AppError::Storage(_)) {
                                        wb.stock_form.pending_ack.clear();
                                    }
                                    report_write_error(wb, "确认告警", error)
                                }
                            }
                            cx.notify();
                        })),
                )
                .into_any_element()
        } else {
            div()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("当前维度暂无告警。")
                .into_any_element()
        })
        .into_any_element()
}

fn render_suggestion(
    wb: &mut Workbench,
    _window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let selected_id = wb.stock_form.selected_suggestion;
    let suggestion = selected_id.and_then(|id| {
        wb.stock_form
            .suggestions
            .iter()
            .find(|suggestion| suggestion.id == id)
            .cloned()
    });
    let retry = wb.stock_form.pending_convert.has_request();
    let convert_locked = retry;
    let can_convert = can_purchase(wb)
        && (!wb.stock_form.has_pending() || retry)
        && (retry
            || suggestion.as_ref().is_some_and(|suggestion| {
                suggestion.status == PurchaseSuggestionStatus::Open && suggestion.draft_id.is_none()
            }));
    let suppliers = wb
        .partners
        .iter()
        .filter(|partner| {
            matches!(
                partner.partner_type,
                PartnerType::Supplier | PartnerType::Both
            ) && partner.status.as_code() == "active"
        })
        .cloned()
        .collect::<Vec<_>>();
    let selected_supplier = wb.stock_form.selected_supplier;
    let note = wb.stock_form.convert_note.clone().unwrap();

    div()
        .flex()
        .flex_col()
        .gap_2()
        .border_t_1()
        .border_color(color(theme::BORDER))
        .child(section_title("采购建议与申请草稿"))
        .child(if let Some(suggestion) = suggestion {
            let suggestion_id = suggestion.id;
            let draft_id = suggestion.draft_id;
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(format!(
                    "建议 {} {} · {} · v{} · 策略 v{}",
                    suggestion.assessment.suggested_qty.normalize(),
                    suggestion.inventory_snapshot.unit,
                    suggestion_label(suggestion.status),
                    suggestion.version,
                    suggestion.assessment.policy_version
                ))
                .child(format!(
                    "可用 {} · 来货 {} · 缺口 {} · 提前期 {} 天",
                    suggestion.assessment.available.normalize(),
                    suggestion.assessment.incoming.normalize(),
                    suggestion.assessment.shortage.normalize(),
                    suggestion.assessment.lead_time_days
                ))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .w(px(110.))
                                .text_right()
                                .text_color(color(theme::TEXT_SECONDARY))
                                .child("供应商(可选)"),
                        )
                        .child(
                            Button::new("stock-no-supplier")
                                .label("不指定")
                                .compact()
                                .when(selected_supplier.is_none(), |button| button.primary())
                                .disabled(!can_purchase(wb) || convert_locked)
                                .on_click(cx.listener(|app, _, _, cx| {
                                    let Some(wb) = app.workbench.as_mut() else {
                                        return;
                                    };
                                    if !can_purchase(wb)
                                        || wb.stock_form.pending_convert.has_request()
                                    {
                                        return;
                                    }
                                    wb.stock_form.selected_supplier = None;
                                    cx.notify();
                                })),
                        )
                        .children(suppliers.iter().map(|supplier| {
                            let id = supplier.id;
                            picker_row(
                                format!("stock-supplier-{id}"),
                                supplier.display_name.clone(),
                                supplier.partner_code.clone(),
                                selected_supplier == Some(id),
                                cx,
                                move |app, cx| {
                                    let Some(wb) = app.workbench.as_mut() else {
                                        return;
                                    };
                                    if !can_purchase(wb)
                                        || wb.stock_form.pending_convert.has_request()
                                    {
                                        return;
                                    }
                                    wb.stock_form.selected_supplier = Some(id);
                                    cx.notify();
                                },
                            )
                        })),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .w(px(110.))
                                .text_right()
                                .text_color(color(theme::TEXT_SECONDARY))
                                .child("申请备注"),
                        )
                        .child(
                            Input::new(&note)
                                .w(px(360.))
                                .text_size(px(13.))
                                .disabled(convert_locked),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap_2()
                        .child(
                            Button::new("stock-convert-suggestion")
                                .label(if retry {
                                    "重试原转换请求"
                                } else {
                                    "转为采购申请草稿"
                                })
                                .compact()
                                .disabled(!can_convert)
                                .on_click(cx.listener(move |app, _, window, cx| {
                                    let Some(wb) = app.workbench.as_mut() else {
                                        return;
                                    };
                                    if !can_purchase(wb) {
                                        wb.set_error("当前账号无权转换采购建议");
                                        return;
                                    }
                                    let input = if let Some(input) =
                                        wb.stock_form.pending_convert.request()
                                    {
                                        input
                                    } else {
                                        let Some(suggestion) = wb
                                            .stock_form
                                            .suggestions
                                            .iter()
                                            .find(|suggestion| suggestion.id == suggestion_id)
                                            .cloned()
                                        else {
                                            wb.set_error("采购建议已不存在，请重载列表");
                                            return;
                                        };
                                        if suggestion.status != PurchaseSuggestionStatus::Open
                                            || suggestion.draft_id.is_some()
                                        {
                                            wb.set_error("只有未转换的 open 建议可以生成申请草稿");
                                            return;
                                        }
                                        let note = text_of(&wb.stock_form.convert_note, cx);
                                        let input = ConvertPurchaseSuggestionInput {
                                            warehouse_id: suggestion.warehouse_id,
                                            sku_id: suggestion.sku_id,
                                            suggestion_id: suggestion.id,
                                            supplier_id: wb.stock_form.selected_supplier,
                                            note: (!note.trim().is_empty())
                                                .then(|| note.trim().into()),
                                            converted_at: OffsetDateTime::now_utc()
                                                .max(suggestion.updated_at),
                                            idempotency_key: String::new(),
                                        };
                                        saved_or_prepare(&mut wb.stock_form.pending_convert, input)
                                    };
                                    let backend = wb.backend.clone();
                                    let result = wb.runtime.block_on(async move {
                                        backend.convert_purchase_suggestion(input).await
                                    });
                                    match result {
                                        Ok(draft) => {
                                            wb.stock_form.pending_convert.clear();
                                            wb.stock_form.last_draft_suggestion =
                                                Some(suggestion_id);
                                            wb.stock_form.last_draft_dimension =
                                                Some((draft.warehouse_id, draft.sku_id));
                                            wb.stock_form.last_draft = Some(draft);
                                            wb.stock_form.selected_supplier = None;
                                            set_input(
                                                &mut wb.stock_form.convert_note,
                                                "",
                                                window,
                                                cx,
                                            );
                                            reload_after_success(
                                                wb,
                                                "已生成采购申请草稿；未创建采购订单",
                                            );
                                        }
                                        Err(error) => {
                                            if !matches!(&error, AppError::Storage(_)) {
                                                wb.stock_form.pending_convert.clear();
                                            }
                                            report_write_error(wb, "转换采购建议", error)
                                        }
                                    }
                                    cx.notify();
                                })),
                        )
                        .child(if draft_id.is_some() {
                            let draft_id = draft_id.unwrap();
                            Button::new("stock-view-draft")
                                .label("读取申请草稿")
                                .compact()
                                .ghost()
                                .on_click(cx.listener(move |app, _, _, cx| {
                                    let Some(wb) = app.workbench.as_mut() else {
                                        return;
                                    };
                                    let backend = wb.backend.clone();
                                    match wb.runtime.block_on(async move {
                                        backend.get_purchase_request_draft(draft_id).await
                                    }) {
                                        Ok(draft) => {
                                            wb.stock_form.last_draft_suggestion =
                                                Some(suggestion_id);
                                            wb.stock_form.last_draft_dimension =
                                                Some((draft.warehouse_id, draft.sku_id));
                                            wb.stock_form.last_draft = Some(draft);
                                            wb.set_notice("采购申请草稿已读取");
                                        }
                                        Err(error) => {
                                            wb.set_error(format!("读取采购申请草稿失败：{error}"))
                                        }
                                    }
                                    cx.notify();
                                }))
                                .into_any_element()
                        } else {
                            div().into_any_element()
                        }),
                )
                .into_any_element()
        } else {
            div()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("当前维度暂无采购建议。")
                .into_any_element()
        })
        .into_any_element()
}

fn render_draft(wb: &Workbench) -> AnyElement {
    let dimension = selected_dimension(wb);
    let draft = wb.stock_form.last_draft.as_ref().filter(|draft| {
        dimension == wb.stock_form.last_draft_dimension
            && wb.stock_form.selected_suggestion == Some(draft.source_suggestion_id)
            && wb.stock_form.last_draft_suggestion == Some(draft.source_suggestion_id)
    });
    div()
        .flex()
        .flex_col()
        .gap_1()
        .border_t_1()
        .border_color(color(theme::BORDER))
        .child(section_title("采购申请草稿结果"))
        .child(if let Some(draft) = draft {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(format!(
                    "{} · {} · {} {} · v{}",
                    draft.document_no,
                    draft.status.as_code(),
                    draft.quantity.normalize(),
                    draft.unit,
                    draft.version
                ))
                .child(format!(
                    "来源建议 {} · 需求日期 {}",
                    draft.source_suggestion_id,
                    draft.need_by_date.as_deref().unwrap_or("—")
                ))
                .child(
                    div()
                        .text_color(color(theme::TEXT_SECONDARY))
                        .child("仅采购申请草稿；未创建采购订单，未通知供应商。"),
                )
                .into_any_element()
        } else {
            div()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("转换后可在此读取草稿结果。")
                .into_any_element()
        })
        .into_any_element()
}

fn dimension_label(wb: &Workbench, warehouse_id: Uuid, sku_id: Uuid) -> String {
    let warehouse = wb
        .warehouses
        .iter()
        .find(|warehouse| warehouse.id == warehouse_id)
        .map(|warehouse| warehouse.code.clone())
        .unwrap_or_else(|| short_id(warehouse_id));
    let sku = wb
        .skus
        .iter()
        .find(|sku| sku.id == sku_id)
        .map(|sku| sku.code.clone())
        .unwrap_or_else(|| short_id(sku_id));
    format!("{warehouse} / {sku}")
}

fn short_id(id: Uuid) -> String {
    let text = id.to_string();
    text.get(..8).unwrap_or(&text).to_string()
}

fn alert_label(status: StockAlertStatus) -> &'static str {
    match status {
        StockAlertStatus::Open => "待确认",
        StockAlertStatus::Acknowledged => "已确认",
        StockAlertStatus::Resolved => "已解除",
    }
}

fn suggestion_label(status: PurchaseSuggestionStatus) -> &'static str {
    match status {
        PurchaseSuggestionStatus::Open => "待转换",
        PurchaseSuggestionStatus::Converted => "已转草稿",
        PurchaseSuggestionStatus::Dismissed => "已关闭",
    }
}

#[cfg(test)]
mod tests {
    use super::{alert_label, suggestion_label};
    use cablepilot_core::domain::stock_policy::{PurchaseSuggestionStatus, StockAlertStatus};

    #[test]
    fn stock_statuses_use_compact_desktop_labels() {
        assert_eq!(alert_label(StockAlertStatus::Open), "待确认");
        assert_eq!(alert_label(StockAlertStatus::Resolved), "已解除");
        assert_eq!(suggestion_label(PurchaseSuggestionStatus::Open), "待转换");
        assert_eq!(
            suggestion_label(PurchaseSuggestionStatus::Converted),
            "已转草稿"
        );
    }
}
