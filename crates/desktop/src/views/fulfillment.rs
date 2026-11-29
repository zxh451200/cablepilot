//! 销售出库履约：按已有销售订单/预留建计划、分配、拣货扫码、独立复核、过账与历史查询。
//!
//! 所有写操作都通过 `WorkspaceBackend` 的履约方法完成；界面不直接访问数据库，
//! 也不构造假数据。写请求保留幂等键，未知结果可原样重试。

use crate::app::{CablePilotApp, Page};
use crate::backend::{
    is_active_reservation, AllocateFulfillmentPlanInput, CancelFulfillmentPlanInput,
    CreateFulfillmentPlanInput, FulfillmentAssignmentInput, FulfillmentPostInput,
    FulfillmentTaskAction, FulfillmentTaskActionInput, NewFulfillmentPlanLineInput, PendingWrite,
    RecordFulfillmentScanInput, ReviseFulfillmentPlanLineInput,
};
use crate::config::{self, SoloOperator};
use crate::theme::{self, color};
use crate::workbench::{clear, field, picker_row, section_title, text_of, Workbench};
use cablepilot_core::domain::fulfillment::{
    FulfillmentPlanStatus, PickScanEvent, PickingTask, PickingTaskStatus, ReviewSnapshot,
    ScanMismatch, ScanResult,
};
use cablepilot_core::domain::identity::permission;
use cablepilot_core::domain::ids::new_id;
use cablepilot_core::domain::reservation::{ReservationStatus, StockReservation};
use cablepilot_core::domain::sales::{SalesOrder, SalesOrderLine};
use cablepilot_core::repository::FulfillmentPlanState;
use cablepilot_core::AppError;
use gpui_kit::assets::IconName;
use gpui_kit::base::Disableable;
use gpui_kit::component::button::*;
use gpui_kit::component::input::InputState;
use gpui_kit::*;
use rust_decimal::Decimal;
use std::str::FromStr;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;
use uuid::Uuid;

#[derive(Default)]
pub struct FulfillmentForm {
    /// 建计划：已选销售订单与预留。
    selected_order: Option<Uuid>,
    selected_reservations: Vec<Uuid>,
    document_no: Option<Entity<InputState>>,
    allocation_rule: Option<Entity<InputState>>,
    algorithm_version: Option<Entity<InputState>>,
    tolerance: Option<Entity<InputState>>,
    /// 当前登录用户（Solo 为本机操作员/复核员）。
    current_user: Option<Uuid>,

    /// 履约计划列表。
    plans: Vec<FulfillmentPlanState>,
    plans_loaded: bool,
    selected_plan: Option<Uuid>,

    /// 计划行修订与计划取消。
    revise_line: Option<Uuid>,
    revise_qty: Option<Entity<InputState>>,
    revise_tolerance: Option<Entity<InputState>>,
    revise_reason: Option<Entity<InputState>>,
    cancel_reason: Option<Entity<InputState>>,

    /// 拣货任务与操作。
    selected_task: Option<Uuid>,
    actual_qty: Option<Entity<InputState>>,
    carrier: Option<Entity<InputState>>,
    tracking_no: Option<Entity<InputState>>,
    reject_reason: Option<Entity<InputState>>,

    /// 扫码表单与事件。
    scan_key: Option<Entity<InputState>>,
    scan_sku: Option<Uuid>,
    scan_reel: Option<Uuid>,
    scan_location: Option<Entity<InputState>>,
    scan_qty: Option<Entity<InputState>>,
    scans: Vec<PickScanEvent>,
    scans_task: Option<Uuid>,

    /// 复核历史展开。
    show_review_history: bool,

    pending_create: PendingWrite<CreateFulfillmentPlanInput>,
    pending_allocate: PendingWrite<AllocateFulfillmentPlanInput>,
    pending_revise: PendingWrite<ReviseFulfillmentPlanLineInput>,
    pending_cancel: PendingWrite<CancelFulfillmentPlanInput>,
    pending_action: PendingWrite<FulfillmentTaskActionInput>,
    pending_post: PendingWrite<FulfillmentPostInput>,
    /// 扫码用自己的 scan_key 做幂等，整份请求原样重试。
    pending_scan: Option<RecordFulfillmentScanInput>,
}

impl FulfillmentForm {
    pub fn ensure(&mut self, window: &mut Window, cx: &mut Context<CablePilotApp>) {
        if self.document_no.is_none() {
            let prefix = format!("FP-{}", &new_id().to_string()[..8]);
            self.document_no = Some(cx.new(|cx| {
                InputState::new(window, cx)
                    .default_value(prefix)
                    .placeholder("履约计划单号")
            }));
        }
        if self.allocation_rule.is_none() {
            self.allocation_rule = Some(cx.new(|cx| {
                InputState::new(window, cx)
                    .default_value("fifo")
                    .placeholder("分配规则，如 fifo")
            }));
        }
        if self.algorithm_version.is_none() {
            self.algorithm_version = Some(cx.new(|cx| {
                InputState::new(window, cx)
                    .default_value("v1")
                    .placeholder("算法版本")
            }));
        }
        if self.tolerance.is_none() {
            self.tolerance = Some(cx.new(|cx| {
                InputState::new(window, cx)
                    .default_value("0.1")
                    .placeholder("允许偏差，如 0.1")
            }));
        }
        if self.revise_qty.is_none() {
            self.revise_qty =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("新计划数量")));
        }
        if self.revise_tolerance.is_none() {
            self.revise_tolerance =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("新公差")));
        }
        if self.revise_reason.is_none() {
            self.revise_reason =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("必须填写修订原因")));
        }
        if self.cancel_reason.is_none() {
            self.cancel_reason =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("必须填写取消原因")));
        }
        if self.actual_qty.is_none() {
            self.actual_qty =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("实测数量")));
        }
        if self.carrier.is_none() {
            self.carrier =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("承运商；留空可清空")));
        }
        if self.tracking_no.is_none() {
            self.tracking_no =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("运单号；留空可清空")));
        }
        if self.reject_reason.is_none() {
            self.reject_reason =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("必须填写驳回原因")));
        }
        if self.scan_key.is_none() {
            self.scan_key =
                Some(cx.new(|cx| {
                    InputState::new(window, cx).placeholder("扫码内容；留空自动生成扫码键")
                }));
        }
        if self.scan_location.is_none() {
            self.scan_location = Some(
                cx.new(|cx| InputState::new(window, cx).placeholder("库位；留空取计划行库位")),
            );
        }
        if self.scan_qty.is_none() {
            self.scan_qty = Some(
                cx.new(|cx| InputState::new(window, cx).placeholder("扫码读数；留空不判定数量")),
            );
        }
    }

    /// 有待确认结果的写操作时禁止切换身份，避免职责分离被绕过。
    pub(crate) fn has_pending_write(&self) -> bool {
        self.pending_create.has_request()
            || self.pending_allocate.has_request()
            || self.pending_revise.has_request()
            || self.pending_cancel.has_request()
            || self.pending_action.has_request()
            || self.pending_post.has_request()
            || self.pending_scan.is_some()
    }

    fn clear_selection(&mut self) {
        self.selected_reservations.clear();
        self.revise_line = None;
        self.selected_task = None;
        self.scans_task = None;
        self.scans.clear();
        self.scan_sku = None;
        self.scan_reel = None;
    }
}

fn unknown_result(error: &AppError) -> bool {
    matches!(error, AppError::Storage(_))
}

fn current_user(wb: &mut Workbench, cx: &mut Context<CablePilotApp>) -> Option<Uuid> {
    if wb.fulfillment_form.current_user.is_none() {
        let backend = wb.backend.clone();
        match wb
            .runtime
            .block_on(async move { backend.current_user_id().await })
        {
            Ok(id) => wb.fulfillment_form.current_user = Some(id),
            Err(error) => {
                wb.set_error(format!("读取当前用户失败：{error}"));
                cx.notify();
            }
        }
    }
    wb.fulfillment_form.current_user
}

fn plan_status_label(status: FulfillmentPlanStatus) -> &'static str {
    match status {
        FulfillmentPlanStatus::Draft => "草稿",
        FulfillmentPlanStatus::Allocated => "已分配",
        FulfillmentPlanStatus::Completed => "已完成",
        FulfillmentPlanStatus::Cancelled => "已取消",
    }
}

fn task_status_label(status: PickingTaskStatus) -> &'static str {
    match status {
        PickingTaskStatus::Pending => "待开始",
        PickingTaskStatus::Picking => "拣货中",
        PickingTaskStatus::Picked => "已拣货",
        PickingTaskStatus::ReviewPending => "待复核",
        PickingTaskStatus::Approved => "已批准",
        PickingTaskStatus::Posted => "已过账",
    }
}

fn mismatch_label(mismatch: ScanMismatch) -> &'static str {
    match mismatch {
        ScanMismatch::WrongSku => "商品不符",
        ScanMismatch::WrongWarehouse => "仓库不符",
        ScanMismatch::WrongReel => "盘号不符",
        ScanMismatch::WrongLocation => "库位不符",
        ScanMismatch::QuantityMismatch => "数量不符",
    }
}

fn scan_result_label(result: ScanResult) -> String {
    match result {
        ScanResult::Matched => "匹配".to_string(),
        ScanResult::Mismatch(mismatch) => format!("错扫：{}", mismatch_label(mismatch)),
    }
}

fn review_status_label(
    status: cablepilot_core::domain::fulfillment::ReviewSnapshotStatus,
) -> &'static str {
    use cablepilot_core::domain::fulfillment::ReviewSnapshotStatus as S;
    match status {
        S::Pending => "待复核",
        S::Approved => "已批准",
        S::Rejected => "已驳回",
        S::Invalidated => "已失效",
    }
}

fn short_id(id: Uuid) -> String {
    id.to_string()[..8].to_string()
}

fn kv_row(label: &str, value: String) -> AnyElement {
    div()
        .flex()
        .flex_row()
        .gap_2()
        .child(
            div()
                .w(px(110.))
                .flex_shrink_0()
                .text_color(color(theme::TEXT_SECONDARY))
                .child(label.to_string()),
        )
        .child(div().child(value))
        .into_any_element()
}

fn can_deliver(order: &SalesOrder) -> bool {
    matches!(
        order.status.as_code(),
        "confirmed" | "partially_allocated" | "allocated" | "partially_delivered"
    ) && !matches!(order.approval_status.as_code(), "pending" | "rejected")
}

fn load_plans(wb: &mut Workbench, cx: &mut Context<CablePilotApp>) {
    let backend = wb.backend.clone();
    match wb
        .runtime
        .block_on(async move { backend.list_fulfillment_plans().await })
    {
        Ok(plans) => {
            wb.fulfillment_form.selected_plan = wb
                .fulfillment_form
                .selected_plan
                .filter(|id| plans.iter().any(|state| state.plan.id == *id));
            if wb.fulfillment_form.selected_plan.is_none() {
                wb.fulfillment_form.clear_selection();
            }
            wb.fulfillment_form.plans = plans;
            wb.fulfillment_form.plans_loaded = true;
        }
        Err(error) if wb.error.is_none() => wb.set_error(format!("加载履约计划失败：{error}")),
        Err(_) => {}
    }
    cx.notify();
}

fn load_scans(wb: &mut Workbench, task_id: Uuid, cx: &mut Context<CablePilotApp>) {
    let backend = wb.backend.clone();
    match wb
        .runtime
        .block_on(async move { backend.list_fulfillment_scans(task_id).await })
    {
        Ok(scans) => {
            wb.fulfillment_form.scans_task = Some(task_id);
            wb.fulfillment_form.scans = scans;
        }
        Err(error) if wb.error.is_none() => wb.set_error(format!("加载扫码事件失败：{error}")),
        Err(_) => {}
    }
    cx.notify();
}

fn selected_state(wb: &Workbench) -> Option<FulfillmentPlanState> {
    let plan_id = wb.fulfillment_form.selected_plan?;
    wb.fulfillment_form
        .plans
        .iter()
        .find(|state| state.plan.id == plan_id)
        .cloned()
}

fn selected_task(wb: &Workbench) -> Option<PickingTask> {
    let task_id = wb.fulfillment_form.selected_task?;
    selected_state(wb)?
        .tasks
        .into_iter()
        .find(|task| task.id == task_id)
}

/// 创建计划成功或失败后的统一处理；未知结果保留幂等键供原样重试。
fn finalize_create(
    wb: &mut Workbench,
    result: Result<FulfillmentPlanState, AppError>,
    cx: &mut Context<CablePilotApp>,
) {
    match result {
        Ok(state) => {
            wb.fulfillment_form.pending_create.clear();
            wb.fulfillment_form.selected_reservations.clear();
            wb.fulfillment_form.selected_plan = Some(state.plan.id);
            wb.fulfillment_form.selected_task = None;
            wb.fulfillment_form.scans_task = None;
            wb.set_notice(format!("履约计划 {} 创建完成", state.plan.document_no));
        }
        Err(error) if unknown_result(&error) => {
            wb.set_error(format!(
                "创建结果未知：{error}。请刷新后重试原操作（将复用同一幂等键）。"
            ));
        }
        Err(error) => {
            wb.fulfillment_form.pending_create.clear();
            wb.set_error(format!("创建履约计划失败：{error}"));
        }
    }
    load_plans(wb, cx);
    cx.notify();
}

fn finalize_write<T>(
    wb: &mut Workbench,
    action: &str,
    result: Result<T, AppError>,
    clear_pending: impl FnOnce(&mut FulfillmentForm),
    cx: &mut Context<CablePilotApp>,
) -> Option<T> {
    match result {
        Ok(value) => {
            clear_pending(&mut wb.fulfillment_form);
            wb.set_notice(format!("{action} 完成"));
            load_plans(wb, cx);
            Some(value)
        }
        Err(error) if unknown_result(&error) => {
            wb.set_error(format!(
                "{action}结果未知：{error}。请刷新后重试原操作（将复用同一幂等键）。"
            ));
            None
        }
        Err(error) => {
            clear_pending(&mut wb.fulfillment_form);
            wb.set_error(format!("{action}失败：{error}"));
            None
        }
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
    wb.fulfillment_form.ensure(window, cx);
    let user = current_user(wb, cx);
    if !wb.fulfillment_form.plans_loaded {
        load_plans(wb, cx);
    }
    let is_solo = wb.backend.is_solo();
    let can_issue = wb.access.can(permission::INVENTORY_ISSUE);
    let operator_label = if is_solo {
        config::current_solo_operator().display_name().to_string()
    } else {
        wb.access.display_name.clone()
    };

    let body = if !can_issue {
        div()
            .p_3()
            .text_color(color(theme::WARNING))
            .child("当前账号没有 inventory.issue 权限，不能使用出库履约。")
            .into_any_element()
    } else {
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(render_create_panel(wb, window, cx))
            .child(section_title("履约计划"))
            .child(render_plan_list(wb, cx))
            .child(render_plan_detail(wb, window, cx, user))
            .child(section_title("拣货任务"))
            .child(render_tasks(wb, window, cx, user))
            .into_any_element()
    };

    let mut header = div()
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .child(div().flex_1().child(section_title("出库履约")))
        .child(
            div()
                .text_xs()
                .text_color(color(theme::TEXT_SECONDARY))
                .child(format!("当前身份：{operator_label}")),
        )
        .child(
            Button::new("fulfillment-refresh")
                .label("刷新")
                .icon(IconName::RefreshCw)
                .ghost()
                .compact()
                .accessibility_label("刷新履约计划")
                .on_click(cx.listener(|app, _, _, cx| {
                    let Some(wb) = app.workbench.as_mut() else {
                        return;
                    };
                    wb.refresh();
                    if wb.error.is_none() {
                        wb.fulfillment_form.plans_loaded = false;
                        load_plans(wb, cx);
                    }
                    cx.notify();
                })),
        );

    if is_solo {
        let current = config::current_solo_operator();
        let next = match current {
            SoloOperator::Operator => SoloOperator::Reviewer,
            SoloOperator::Reviewer => SoloOperator::Operator,
        };
        header = header.child(
            Button::new("fulfillment-switch-operator")
                .label(format!("切换到{}", next.display_name()))
                .icon(IconName::ArrowLeftRight)
                .ghost()
                .compact()
                .accessibility_label(format!("切换到{}", next.display_name()))
                .on_click(cx.listener(move |app, _, _, cx| {
                    let Some(wb) = app.workbench.as_mut() else {
                        return;
                    };
                    if wb.fulfillment_form.has_pending_write() {
                        wb.set_error("存在尚未确认结果的履约操作，请先刷新并重试后再切换身份");
                        cx.notify();
                        return;
                    }
                    if let Err(error) = config::set_solo_operator(next) {
                        wb.set_error(format!("切换本机操作人失败：{error}"));
                        cx.notify();
                        return;
                    }
                    app.open_solo();
                    if matches!(app.page, Page::Workbench) {
                        if let Some(wb) = app.workbench.as_mut() {
                            if wb.error.is_none() {
                                wb.set_notice(format!("已切换为{}", next.display_name()));
                            }
                        }
                    }
                    cx.notify();
                })),
        );
    }

    div()
        .id("fulfillment-workspace")
        .w_full()
        .flex()
        .flex_col()
        .gap_3()
        .p_3()
        .text_size(px(13.))
        .child(header)
        .child(
            div()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("按真实预留建立计划；拣货与复核必须由不同人员完成，Solo 模式可用右上角按钮切换本机身份。"),
        )
        .child(body)
        .into_any_element()
}

fn render_create_panel(
    wb: &mut Workbench,
    _window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let orders: Vec<(SalesOrder, Vec<SalesOrderLine>)> = wb
        .sales_orders
        .iter()
        .filter(|(order, _)| can_deliver(order))
        .cloned()
        .collect();
    if wb
        .fulfillment_form
        .selected_order
        .is_some_and(|id| !orders.iter().any(|(order, _)| order.id == id))
    {
        wb.fulfillment_form.selected_order = None;
        wb.fulfillment_form.selected_reservations.clear();
    }
    let selected_order = wb
        .fulfillment_form
        .selected_order
        .and_then(|id| orders.iter().find(|(order, _)| order.id == id).cloned());

    let mut order_picker = div().flex().flex_col().gap_1();
    if orders.is_empty() {
        order_picker = order_picker.child(
            div()
                .text_color(color(theme::WARNING))
                .child("没有可交付的销售订单（需已确认且审批通过）。"),
        );
    }
    for (order, lines) in &orders {
        let order_id = order.id;
        order_picker = order_picker.child(picker_row(
            SharedString::from(format!("fulfillment-order-{order_id}")),
            order.document_no.clone(),
            format!("{} · {} 行", order.status.as_code(), lines.len()),
            wb.fulfillment_form.selected_order == Some(order_id),
            cx,
            move |app, cx| {
                let Some(wb) = app.workbench.as_mut() else {
                    return;
                };
                if wb.fulfillment_form.selected_order != Some(order_id) {
                    wb.fulfillment_form.selected_reservations.clear();
                }
                wb.fulfillment_form.selected_order = Some(order_id);
                wb.fulfillment_form.pending_create.clear();
                cx.notify();
            },
        ));
    }

    let mut reservation_picker = div().flex().flex_col().gap_1();
    if let Some((order, _)) = &selected_order {
        let order_id = order.id;
        let reservations: Vec<&StockReservation> = wb
            .order_reservations
            .iter()
            .filter(|reservation| {
                reservation.source_document_id == order_id
                    && is_active_reservation(reservation)
                    && reservation.remaining() > Decimal::ZERO
                    && reservation.status == ReservationStatus::Active
            })
            .collect();
        if reservations.is_empty() {
            reservation_picker = reservation_picker.child(
                div()
                    .text_color(color(theme::WARNING))
                    .child("该订单没有仍有效的预留；请先在“预留管理”建立预留。"),
            );
        }
        for reservation in reservations {
            let reservation_id = reservation.id;
            let line_label = wb
                .sales_orders
                .iter()
                .find(|(order, _)| order.id == order_id)
                .and_then(|(_, lines)| {
                    lines
                        .iter()
                        .find(|line| line.id == reservation.source_line_id)
                        .map(|line| format!("第{}行 {}", line.line_no, line.sku_code_snapshot))
                })
                .unwrap_or_else(|| short_id(reservation.source_line_id));
            let reel_label = reservation
                .reel_id
                .and_then(|reel_id| wb.reels.iter().find(|reel| reel.id == reel_id))
                .map(|reel| reel.reel_code.clone())
                .unwrap_or_else(|| "自动分配".to_string());
            let selected = wb
                .fulfillment_form
                .selected_reservations
                .contains(&reservation_id);
            reservation_picker = reservation_picker.child(picker_row(
                SharedString::from(format!("fulfillment-reservation-{reservation_id}")),
                format!("{line_label} · {reel_label}"),
                format!(
                    "预留 {} · 剩余 {} · v{}",
                    reservation.reserved_qty,
                    reservation.remaining(),
                    reservation.version
                ),
                selected,
                cx,
                move |app, cx| {
                    let Some(wb) = app.workbench.as_mut() else {
                        return;
                    };
                    let list = &mut wb.fulfillment_form.selected_reservations;
                    if let Some(index) = list.iter().position(|id| *id == reservation_id) {
                        list.remove(index);
                    } else {
                        list.push(reservation_id);
                    }
                    wb.fulfillment_form.pending_create.clear();
                    cx.notify();
                },
            ));
        }
    } else {
        reservation_picker = reservation_picker.child(
            div()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("请先选择销售订单。"),
        );
    }

    let document_no = wb.fulfillment_form.document_no.clone().unwrap();
    let allocation_rule = wb.fulfillment_form.allocation_rule.clone().unwrap();
    let algorithm_version = wb.fulfillment_form.algorithm_version.clone().unwrap();
    let tolerance = wb.fulfillment_form.tolerance.clone().unwrap();
    let count = wb.fulfillment_form.selected_reservations.len();

    div()
        .flex()
        .flex_col()
        .gap_2()
        .p_2()
        .border_1()
        .border_color(color(theme::BORDER))
        .rounded_sm()
        .child(section_title("从销售订单 / 预留建计划"))
        .child(
            div()
                .flex()
                .flex_row()
                .gap_4()
                .child(
                    div().flex_1().child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(div().font_weight(FontWeight::MEDIUM).child("销售订单"))
                            .child(order_picker),
                    ),
                )
                .child(
                    div().flex_1().child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .font_weight(FontWeight::MEDIUM)
                                    .child("有效预留（可多选）"),
                            )
                            .child(reservation_picker),
                    ),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap_4()
                .child(field("计划单号", &document_no, 170.))
                .child(field("分配规则", &allocation_rule, 120.))
                .child(field("算法版本", &algorithm_version, 100.))
                .child(field("公差", &tolerance, 90.)),
        )
        .child(
            div()
                .text_color(color(theme::TEXT_SECONDARY))
                .child(format!(
                "已选 {count} 条预留；每条预留对应一个计划行，计划数量取预留量，公差按输入值填充。"
            )),
        )
        .child(
            Button::new("fulfillment-create-plan")
                .label("创建履约计划")
                .icon(IconName::Plus)
                .primary()
                .accessibility_label("创建履约计划")
                .disabled(count == 0)
                .on_click(cx.listener(move |app, _, window, cx| {
                    create_plan(app, window, cx);
                })),
        )
        .into_any_element()
}

fn create_plan(app: &mut CablePilotApp, window: &mut Window, cx: &mut Context<CablePilotApp>) {
    let Some(wb) = app.workbench.as_mut() else {
        return;
    };
    let Some(order_id) = wb.fulfillment_form.selected_order else {
        wb.set_error("请先选择销售订单");
        cx.notify();
        return;
    };
    let Some((order, order_lines)) = wb
        .sales_orders
        .iter()
        .find(|(order, _)| order.id == order_id)
        .cloned()
    else {
        wb.set_error("销售订单已变化，请刷新后重试");
        cx.notify();
        return;
    };
    if !can_deliver(&order) {
        wb.set_error("当前销售订单状态不能建立履约计划");
        cx.notify();
        return;
    }
    let selected = wb.fulfillment_form.selected_reservations.clone();
    if selected.is_empty() {
        wb.set_error("请至少选择一条有效预留");
        cx.notify();
        return;
    }
    let Some(assignee) = current_user(wb, cx) else {
        cx.notify();
        return;
    };
    let Some(tolerance) = wb.parse_decimal(&text_of(&wb.fulfillment_form.tolerance, cx), "公差")
    else {
        cx.notify();
        return;
    };
    if tolerance < Decimal::ZERO {
        wb.set_error("公差不能为负数");
        cx.notify();
        return;
    }
    let document_no = text_of(&wb.fulfillment_form.document_no, cx);
    let document_no = if document_no.trim().is_empty() {
        format!("FP-{}", &new_id().to_string()[..8])
    } else {
        document_no.trim().to_string()
    };
    let allocation_rule = text_of(&wb.fulfillment_form.allocation_rule, cx);
    let allocation_rule = if allocation_rule.trim().is_empty() {
        "fifo".to_string()
    } else {
        allocation_rule.trim().to_string()
    };
    let algorithm_version = text_of(&wb.fulfillment_form.algorithm_version, cx);
    let algorithm_version = if algorithm_version.trim().is_empty() {
        "v1".to_string()
    } else {
        algorithm_version.trim().to_string()
    };

    let mut lines = Vec::with_capacity(selected.len());
    for (index, reservation_id) in selected.iter().enumerate() {
        let Some(reservation) = wb.order_reservations.iter().find(|reservation| {
            reservation.id == *reservation_id
                && reservation.source_document_id == order_id
                && is_active_reservation(reservation)
                && reservation.remaining() > Decimal::ZERO
        }) else {
            wb.set_error("所选预留已变化，请刷新后重新选择");
            cx.notify();
            return;
        };
        let Some(order_line) = order_lines
            .iter()
            .find(|line| line.id == reservation.source_line_id)
        else {
            wb.set_error("预留对应的销售订单行不存在");
            cx.notify();
            return;
        };
        let Some(sku) = wb.skus.iter().find(|sku| sku.id == reservation.sku_id) else {
            wb.set_error("预留对应的商品资料不存在");
            cx.notify();
            return;
        };
        if sku.reel_tracked != reservation.reel_id.is_some() {
            wb.set_error("预留的盘号管理方式与商品资料不一致");
            cx.notify();
            return;
        }
        let lot_code = reservation
            .reel_id
            .and_then(|reel_id| wb.reels.iter().find(|reel| reel.id == reel_id))
            .and_then(|reel| reel.lot_code.clone());
        lines.push(NewFulfillmentPlanLineInput {
            line_no: i32::try_from(index + 1).unwrap_or(i32::MAX),
            sales_order_line_id: order_line.id,
            reservation_id: reservation.id,
            sku_id: reservation.sku_id,
            reel_id: reservation.reel_id,
            lot_code,
            location_code: None,
            planned_qty: reservation.reserved_qty,
            tolerance,
            assigned_to: assignee,
        });
    }

    let mut input = CreateFulfillmentPlanInput {
        sales_order_id: order.id,
        customer_id: order.customer_id,
        warehouse_id: order.warehouse_id,
        document_no,
        allocation_rule,
        algorithm_version,
        lines,
        idempotency_key: String::new(),
    };
    input = wb.fulfillment_form.pending_create.prepare(input);
    let backend = wb.backend.clone();
    let result = wb
        .runtime
        .block_on(async move { backend.create_fulfillment_plan(input).await });
    if result.is_ok() {
        clear(&mut wb.fulfillment_form.document_no, window, cx);
    }
    finalize_create(wb, result, cx);
}

fn render_plan_list(wb: &mut Workbench, cx: &mut Context<CablePilotApp>) -> AnyElement {
    let plans = wb.fulfillment_form.plans.clone();
    if plans.is_empty() {
        return div()
            .p_2()
            .text_color(color(theme::TEXT_SECONDARY))
            .child("暂无履约计划。按上方表单从销售订单预留建立计划。")
            .into_any_element();
    }
    let mut list = div().flex().flex_col().gap_1();
    for state in &plans {
        let plan_id = state.plan.id;
        let order_no = wb
            .sales_orders
            .iter()
            .find(|(order, _)| order.id == state.plan.sales_order_id)
            .map(|(order, _)| order.document_no.clone())
            .unwrap_or_else(|| short_id(state.plan.sales_order_id));
        list = list.child(picker_row(
            SharedString::from(format!("fulfillment-plan-{plan_id}")),
            format!(
                "{} · {} · {} 行",
                state.plan.document_no,
                plan_status_label(state.plan.status),
                state.lines.len()
            ),
            format!(
                "订单 {order_no} · {} 个任务 · v{}",
                state.tasks.len(),
                state.plan.version
            ),
            wb.fulfillment_form.selected_plan == Some(plan_id),
            cx,
            move |app, cx| {
                let Some(wb) = app.workbench.as_mut() else {
                    return;
                };
                if wb.fulfillment_form.selected_plan != Some(plan_id) {
                    wb.fulfillment_form.clear_selection();
                }
                wb.fulfillment_form.selected_plan = Some(plan_id);
                cx.notify();
            },
        ));
    }
    list.into_any_element()
}

fn render_plan_detail(
    wb: &mut Workbench,
    _window: &mut Window,
    cx: &mut Context<CablePilotApp>,
    user: Option<Uuid>,
) -> AnyElement {
    let Some(state) = selected_state(wb) else {
        return div().into_any_element();
    };
    let plan_id = state.plan.id;
    let is_draft = state.plan.status == FulfillmentPlanStatus::Draft;
    let is_allocated = state.plan.status == FulfillmentPlanStatus::Allocated;

    let mut lines = div().flex().flex_col().gap_1();
    for line in &state.lines {
        let line_id = line.id;
        let reel_label = line
            .reel_id
            .and_then(|reel_id| wb.reels.iter().find(|reel| reel.id == reel_id))
            .map(|reel| reel.reel_code.clone())
            .unwrap_or_else(|| "自动分配".to_string());
        lines = lines.child(picker_row(
            SharedString::from(format!("fulfillment-line-{line_id}")),
            format!(
                "第{}行 {} · 计划 {}",
                line.line_no, line.sku_code_snapshot, line.planned_qty
            ),
            format!(
                "公差 {} · {reel_label} · 预留 {} · v{}",
                line.tolerance,
                short_id(line.reservation_id),
                line.version
            ),
            wb.fulfillment_form.revise_line == Some(line_id),
            cx,
            move |app, cx| {
                let Some(wb) = app.workbench.as_mut() else {
                    return;
                };
                wb.fulfillment_form.revise_line = Some(line_id);
                cx.notify();
            },
        ));
    }

    let revise_qty = wb.fulfillment_form.revise_qty.clone().unwrap();
    let revise_tolerance = wb.fulfillment_form.revise_tolerance.clone().unwrap();
    let revise_reason = wb.fulfillment_form.revise_reason.clone().unwrap();
    let cancel_reason = wb.fulfillment_form.cancel_reason.clone().unwrap();
    let revise_line = wb.fulfillment_form.revise_line;
    let revise_target = revise_line.and_then(|id| state.lines.iter().find(|line| line.id == id));

    let mut panel = div()
        .flex()
        .flex_col()
        .gap_2()
        .p_2()
        .border_1()
        .border_color(color(theme::BORDER))
        .rounded_sm()
        .child(section_title(&format!(
            "计划详情 · {} · {}",
            state.plan.document_no,
            plan_status_label(state.plan.status)
        )))
        .child(kv_row(
            "分配规则",
            format!(
                "{} / {} · 创建人 {}",
                state.plan.allocation_rule, state.plan.algorithm_version, state.plan.created_by
            ),
        ))
        .child(kv_row(
            "时间",
            format!(
                "创建 {} · 更新 {}",
                state.plan.created_at, state.plan.updated_at
            ),
        ))
        .child(lines);

    if is_draft {
        let can_allocate = user.is_some();
        panel = panel.child(
            Button::new("fulfillment-allocate")
                .label("分配并生成拣货任务")
                .icon(IconName::Check)
                .primary()
                .accessibility_label("分配履约计划并生成拣货任务")
                .disabled(!can_allocate)
                .on_click(cx.listener(move |app, _, _, cx| {
                    allocate_plan(app, cx);
                })),
        );
    } else if !is_allocated {
        panel = panel.child(
            div()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("计划已终态，不能再分配或修订。"),
        );
    }

    if is_allocated {
        if let Some(line) = revise_target {
            let line_id = line.id;
            let expected_line_version = line.version;
            panel = panel
                .child(section_title(&format!("修订计划行 · 第{}行", line.line_no)))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap_4()
                        .child(field("新计划数量", &revise_qty, 130.))
                        .child(field("新公差", &revise_tolerance, 100.))
                        .child(field("修订原因", &revise_reason, 300.)),
                )
                .child(
                    div()
                        .text_color(color(theme::TEXT_SECONDARY))
                        .child("修订会使该行待复核或已批准的快照失效，必须重新提交复核。"),
                )
                .child(
                    Button::new("fulfillment-revise-line")
                        .label("确认修订")
                        .ghost()
                        .accessibility_label("确认修订计划行")
                        .on_click(cx.listener(move |app, _, window, cx| {
                            revise_line_action(
                                app,
                                window,
                                cx,
                                plan_id,
                                line_id,
                                expected_line_version,
                            );
                        })),
                );
        } else {
            panel = panel.child(
                div()
                    .text_color(color(theme::TEXT_SECONDARY))
                    .child("选择上方计划行后可修订数量与公差。"),
            );
        }
    }

    if is_draft || is_allocated {
        let expected_version = state.plan.version;
        panel = panel
            .child(section_title("取消计划"))
            .child(field("取消原因", &cancel_reason, 360.))
            .child(
                Button::new("fulfillment-cancel-plan")
                    .label("取消履约计划")
                    .danger()
                    .ghost()
                    .accessibility_label("取消履约计划")
                    .on_click(cx.listener(move |app, _, window, cx| {
                        cancel_plan_action(app, window, cx, plan_id, expected_version);
                    })),
            );
    }

    panel.into_any_element()
}

fn allocate_plan(app: &mut CablePilotApp, cx: &mut Context<CablePilotApp>) {
    let Some(wb) = app.workbench.as_mut() else {
        return;
    };
    let Some(plan_id) = wb.fulfillment_form.selected_plan else {
        wb.set_error("请先选择履约计划");
        cx.notify();
        return;
    };
    let Some(state) = selected_state(wb) else {
        wb.set_error("履约计划已变化，请刷新后重试");
        cx.notify();
        return;
    };
    if state.plan.status != FulfillmentPlanStatus::Draft {
        wb.set_error("只有草稿计划可以分配");
        cx.notify();
        return;
    }
    let Some(assignee) = current_user(wb, cx) else {
        cx.notify();
        return;
    };
    let assignments = state
        .lines
        .iter()
        .map(|line| FulfillmentAssignmentInput {
            plan_line_id: line.id,
            assigned_to: assignee,
        })
        .collect();
    let mut input = AllocateFulfillmentPlanInput {
        plan_id,
        expected_plan_version: state.plan.version,
        assignments,
        idempotency_key: String::new(),
    };
    input = wb.fulfillment_form.pending_allocate.prepare(input);
    let backend = wb.backend.clone();
    let result = wb
        .runtime
        .block_on(async move { backend.allocate_fulfillment_plan(input).await });
    finalize_write(
        wb,
        "分配履约计划",
        result.map(|_| ()),
        |form| form.pending_allocate.clear(),
        cx,
    );
    cx.notify();
}

fn revise_line_action(
    app: &mut CablePilotApp,
    window: &mut Window,
    cx: &mut Context<CablePilotApp>,
    plan_id: Uuid,
    line_id: Uuid,
    expected_line_version: i64,
) {
    let Some(wb) = app.workbench.as_mut() else {
        return;
    };
    let Some(state) = selected_state(wb) else {
        wb.set_error("履约计划已变化，请刷新后重试");
        cx.notify();
        return;
    };
    let Some(planned_qty) =
        wb.parse_decimal(&text_of(&wb.fulfillment_form.revise_qty, cx), "计划数量")
    else {
        cx.notify();
        return;
    };
    if planned_qty <= Decimal::ZERO {
        wb.set_error("计划数量必须大于 0");
        cx.notify();
        return;
    }
    let Some(tolerance) =
        wb.parse_decimal(&text_of(&wb.fulfillment_form.revise_tolerance, cx), "公差")
    else {
        cx.notify();
        return;
    };
    if tolerance < Decimal::ZERO {
        wb.set_error("公差不能为负数");
        cx.notify();
        return;
    }
    let reason = text_of(&wb.fulfillment_form.revise_reason, cx);
    if reason.trim().is_empty() {
        wb.set_error("修订原因不能为空");
        cx.notify();
        return;
    }
    let mut input = ReviseFulfillmentPlanLineInput {
        plan_id,
        expected_plan_version: state.plan.version,
        plan_line_id: line_id,
        expected_plan_line_version: expected_line_version,
        planned_qty,
        tolerance,
        reason,
        idempotency_key: String::new(),
    };
    input = wb.fulfillment_form.pending_revise.prepare(input);
    let backend = wb.backend.clone();
    let result = wb
        .runtime
        .block_on(async move { backend.revise_fulfillment_plan_line(input).await });
    if result.is_ok() {
        clear(&mut wb.fulfillment_form.revise_reason, window, cx);
        wb.fulfillment_form.revise_line = None;
    }
    finalize_write(
        wb,
        "修订计划行",
        result.map(|_| ()),
        |form| form.pending_revise.clear(),
        cx,
    );
    cx.notify();
}

fn cancel_plan_action(
    app: &mut CablePilotApp,
    window: &mut Window,
    cx: &mut Context<CablePilotApp>,
    plan_id: Uuid,
    expected_version: i64,
) {
    let Some(wb) = app.workbench.as_mut() else {
        return;
    };
    let reason = text_of(&wb.fulfillment_form.cancel_reason, cx);
    if reason.trim().is_empty() {
        wb.set_error("取消原因不能为空");
        cx.notify();
        return;
    }
    let mut input = CancelFulfillmentPlanInput {
        plan_id,
        expected_plan_version: expected_version,
        reason,
        idempotency_key: String::new(),
    };
    input = wb.fulfillment_form.pending_cancel.prepare(input);
    let backend = wb.backend.clone();
    let result = wb
        .runtime
        .block_on(async move { backend.cancel_fulfillment_plan(input).await });
    if result.is_ok() {
        clear(&mut wb.fulfillment_form.cancel_reason, window, cx);
        wb.fulfillment_form.clear_selection();
    }
    finalize_write(
        wb,
        "取消履约计划",
        result.map(|_| ()),
        |form| form.pending_cancel.clear(),
        cx,
    );
    cx.notify();
}

fn render_tasks(
    wb: &mut Workbench,
    window: &mut Window,
    cx: &mut Context<CablePilotApp>,
    user: Option<Uuid>,
) -> AnyElement {
    let Some(state) = selected_state(wb) else {
        return div()
            .p_2()
            .text_color(color(theme::TEXT_SECONDARY))
            .child("请先选择履约计划。")
            .into_any_element();
    };
    if wb
        .fulfillment_form
        .selected_task
        .is_some_and(|id| !state.tasks.iter().any(|task| task.id == id))
    {
        wb.fulfillment_form.selected_task = None;
        wb.fulfillment_form.scans_task = None;
    }
    if state.tasks.is_empty() {
        return div()
            .p_2()
            .text_color(color(theme::TEXT_SECONDARY))
            .child("计划尚未分配，没有拣货任务。")
            .into_any_element();
    }

    let mut list = div().flex().flex_col().gap_1();
    for task in &state.tasks {
        let task_id = task.id;
        let line = state.lines.iter().find(|line| line.id == task.plan_line_id);
        let detail = format!(
            "{} · {} · 计划 {} · 实测 {} · v{}",
            task_status_label(task.status),
            line.map(|line| line.sku_code_snapshot.clone())
                .unwrap_or_else(|| short_id(task.plan_line_id)),
            line.map(|line| line.planned_qty.to_string())
                .unwrap_or_default(),
            task.actual_qty
                .map(|qty| qty.to_string())
                .unwrap_or_else(|| "—".to_string()),
            task.version
        );
        list = list.child(picker_row(
            SharedString::from(format!("fulfillment-task-{task_id}")),
            format!("任务 {}", short_id(task_id)),
            detail,
            wb.fulfillment_form.selected_task == Some(task_id),
            cx,
            move |app, cx| {
                let Some(wb) = app.workbench.as_mut() else {
                    return;
                };
                wb.fulfillment_form.selected_task = Some(task_id);
                wb.fulfillment_form.scan_sku = None;
                wb.fulfillment_form.scan_reel = None;
                cx.notify();
            },
        ));
    }

    let task_id = wb.fulfillment_form.selected_task;
    let detail = if let Some(task_id) = task_id {
        if let Some(task) = state.tasks.iter().find(|task| task.id == task_id) {
            render_task_detail(wb, window, cx, &state, task, user)
        } else {
            div().into_any_element()
        }
    } else {
        div()
            .p_2()
            .text_color(color(theme::TEXT_SECONDARY))
            .child("选择一个拣货任务以执行拣货、扫码、复核或过账。")
            .into_any_element()
    };

    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(list)
        .child(detail)
        .into_any_element()
}

fn render_task_detail(
    wb: &mut Workbench,
    _window: &mut Window,
    cx: &mut Context<CablePilotApp>,
    state: &FulfillmentPlanState,
    task: &PickingTask,
    user: Option<Uuid>,
) -> AnyElement {
    let task_id = task.id;
    let line = state.lines.iter().find(|line| line.id == task.plan_line_id);
    let is_picker = user.is_some_and(|user| task.picked_by == Some(user));
    let can_pick =
        user.is_some_and(|user| task.picked_by == Some(user) || task.assigned_to == user);
    let actual_qty = wb.fulfillment_form.actual_qty.clone().unwrap();
    let carrier = wb.fulfillment_form.carrier.clone().unwrap();
    let tracking_no = wb.fulfillment_form.tracking_no.clone().unwrap();
    let reject_reason = wb.fulfillment_form.reject_reason.clone().unwrap();

    let mut panel = div()
        .flex()
        .flex_col()
        .gap_2()
        .p_2()
        .border_1()
        .border_color(color(theme::BORDER))
        .rounded_sm()
        .child(section_title(&format!(
            "任务 {} · {}",
            short_id(task_id),
            task_status_label(task.status)
        )))
        .child(kv_row(
            "归属",
            format!(
                "计划行 {} · 拣货人 {}",
                line.map(|line| line.line_no.to_string())
                    .unwrap_or_else(|| "—".to_string()),
                task.picked_by
                    .map(|id| id.to_string())
                    .unwrap_or_else(|| "未开始".to_string())
            ),
        ))
        .child(kv_row(
            "数量",
            format!(
                "计划 {} · 实测 {}",
                line.map(|line| line.planned_qty.to_string())
                    .unwrap_or_else(|| "—".to_string()),
                task.actual_qty
                    .map(|qty| qty.to_string())
                    .unwrap_or_else(|| "—".to_string())
            ),
        ))
        .child(kv_row(
            "物流",
            format!(
                "{} · {}",
                task.carrier.clone().unwrap_or_else(|| "未填写".to_string()),
                task.tracking_no
                    .clone()
                    .unwrap_or_else(|| "未填写".to_string())
            ),
        ));

    if matches!(
        task.status,
        PickingTaskStatus::Picking | PickingTaskStatus::Picked
    ) {
        panel = panel
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap_4()
                    .child(field("承运商", &carrier, 190.))
                    .child(field("运单号", &tracking_no, 240.)),
            )
            .child(
                Button::new("fulfillment-task-logistics")
                    .label("保存物流信息")
                    .ghost()
                    .accessibility_label("保存承运商和运单号")
                    .disabled(!can_pick)
                    .on_click(cx.listener(move |app, _, _, cx| {
                        task_action(app, cx, FulfillmentTaskAction::UpdateLogistics);
                    })),
            );
    }

    if let Some(reason) = &task.review_rejection_reason {
        panel = panel.child(
            div()
                .text_color(color(theme::WARNING))
                .child(format!("复核驳回原因：{reason}")),
        );
    }

    match task.status {
        PickingTaskStatus::Pending => {
            panel = panel.child(
                Button::new("fulfillment-task-start")
                    .label("开始拣货")
                    .icon(IconName::Play)
                    .primary()
                    .accessibility_label("开始拣货")
                    .on_click(cx.listener(move |app, _, _, cx| {
                        task_action(app, cx, FulfillmentTaskAction::Start);
                    })),
            );
        }
        PickingTaskStatus::Picking => {
            panel = panel
                .child(render_scan_panel(wb, cx, state, task))
                .child(div().flex().flex_row().flex_wrap().gap_4().child(field(
                    "实测数量 *",
                    &actual_qty,
                    150.,
                )))
                .child(
                    Button::new("fulfillment-task-complete")
                        .label("完成拣货")
                        .icon(IconName::Check)
                        .primary()
                        .accessibility_label("完成拣货")
                        .on_click(cx.listener(move |app, _, _, cx| {
                            task_action(app, cx, FulfillmentTaskAction::CompletePick);
                        })),
                );
        }
        PickingTaskStatus::Picked => {
            panel = panel
                .child(render_scan_panel(wb, cx, state, task))
                .child(div().flex().flex_row().flex_wrap().gap_4().child(field(
                    "修正实测数量 *",
                    &actual_qty,
                    160.,
                )))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap_2()
                        .child(
                            Button::new("fulfillment-task-correct")
                                .label("修正实测值")
                                .ghost()
                                .accessibility_label("修正实测值")
                                .on_click(cx.listener(move |app, _, _, cx| {
                                    task_action(app, cx, FulfillmentTaskAction::CorrectActual);
                                })),
                        )
                        .child(
                            Button::new("fulfillment-task-submit-review")
                                .label("提交复核")
                                .icon(IconName::ArrowRight)
                                .primary()
                                .accessibility_label("提交出库复核")
                                .on_click(cx.listener(move |app, _, _, cx| {
                                    task_action(app, cx, FulfillmentTaskAction::SubmitReview);
                                })),
                        ),
                );
        }
        PickingTaskStatus::ReviewPending => {
            if let Some(snapshot) = state.review_snapshots.iter().find(|snapshot| {
                snapshot.task_id == task_id
                    && snapshot.status
                        == cablepilot_core::domain::fulfillment::ReviewSnapshotStatus::Pending
            }) {
                panel = panel
                    .child(kv_row(
                        "客户 / 订单",
                        format!(
                            "{} · {} · {}",
                            short_id(snapshot.customer_id),
                            snapshot.document_no,
                            short_id(snapshot.sales_order_id)
                        ),
                    ))
                    .child(kv_row(
                        "商品 / 盘号",
                        format!(
                            "{} · {}",
                            line.map(|line| line.sku_code_snapshot.as_str())
                                .unwrap_or("未知商品"),
                            snapshot
                                .reel_id
                                .map(short_id)
                                .unwrap_or_else(|| "—".to_string())
                        ),
                    ))
                    .child(kv_row(
                        "库位 / 物流",
                        format!(
                            "{} · {} · {}",
                            snapshot
                                .location_code
                                .clone()
                                .unwrap_or_else(|| "—".to_string()),
                            snapshot.carrier.clone().unwrap_or_else(|| "—".to_string()),
                            snapshot
                                .tracking_no
                                .clone()
                                .unwrap_or_else(|| "—".to_string())
                        ),
                    ));
            }
            if is_picker {
                panel = panel.child(
                    div()
                        .text_color(color(theme::WARNING))
                        .child("当前身份是拣货人，不能复核自己拣货的任务；请切换到复核员。"),
                );
            }
            panel = panel
                .child(field("驳回原因（驳回时必填）", &reject_reason, 360.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap_2()
                        .child(
                            Button::new("fulfillment-task-approve")
                                .label("批准复核")
                                .icon(IconName::ShieldCheck)
                                .primary()
                                .accessibility_label("批准出库复核")
                                .disabled(is_picker)
                                .on_click(cx.listener(move |app, _, _, cx| {
                                    task_action(app, cx, FulfillmentTaskAction::ApproveReview);
                                })),
                        )
                        .child(
                            Button::new("fulfillment-task-reject")
                                .label("驳回复核")
                                .danger()
                                .ghost()
                                .accessibility_label("驳出库复核")
                                .disabled(is_picker)
                                .on_click(cx.listener(move |app, _, _, cx| {
                                    task_action(app, cx, FulfillmentTaskAction::RejectReview);
                                })),
                        ),
                );
        }
        PickingTaskStatus::Approved => {
            let expected_version = task.version;
            panel = panel.child(
                Button::new("fulfillment-task-post")
                    .label("过账")
                    .icon(IconName::Check)
                    .primary()
                    .accessibility_label("过账拣货任务")
                    .on_click(cx.listener(move |app, _, _, cx| {
                        post_task(app, cx, task_id, expected_version);
                    })),
            );
        }
        PickingTaskStatus::Posted => {
            panel = panel.child(
                div()
                    .text_color(color(theme::TEXT_SECONDARY))
                    .child(format!(
                        "任务已过账：{}",
                        task.posted_at.clone().unwrap_or_default()
                    )),
            );
        }
    }

    panel = panel
        .child(render_scan_events(wb, cx, task_id))
        .child(render_review_history(wb, cx, state, task_id));

    panel.into_any_element()
}

fn render_scan_panel(
    wb: &mut Workbench,
    cx: &mut Context<CablePilotApp>,
    state: &FulfillmentPlanState,
    task: &PickingTask,
) -> AnyElement {
    let task_id = task.id;
    let line = state.lines.iter().find(|line| line.id == task.plan_line_id);
    let Some(line) = line else {
        return div().into_any_element();
    };

    if wb.fulfillment_form.scan_sku.is_none() {
        wb.fulfillment_form.scan_sku = Some(line.sku_id);
        wb.fulfillment_form.scan_reel = line.reel_id;
    }
    let scan_key = wb.fulfillment_form.scan_key.clone().unwrap();
    let scan_location = wb.fulfillment_form.scan_location.clone().unwrap();
    let scan_qty = wb.fulfillment_form.scan_qty.clone().unwrap();
    let scan_sku = wb.fulfillment_form.scan_sku;
    let scan_reel = wb.fulfillment_form.scan_reel;

    let mut reel_picker = div().flex().flex_row().flex_wrap().gap_1();
    if line.reel_id.is_some() {
        let candidates: Vec<_> = wb
            .reels
            .iter()
            .filter(|reel| reel.sku_id == line.sku_id && reel.warehouse_id == line.warehouse_id)
            .collect();
        if candidates.is_empty() {
            reel_picker = reel_picker.child(
                div()
                    .text_color(color(theme::WARNING))
                    .child("没有可选盘号，请刷新盘号库存。"),
            );
        }
        for reel in candidates {
            let reel_id = reel.id;
            let selected = scan_reel == Some(reel_id);
            let mut button = Button::new(SharedString::from(format!(
                "fulfillment-scan-reel-{reel_id}"
            )))
            .label(format!("{} · {} m", reel.reel_code, reel.remaining_length))
            .compact();
            button = if selected {
                button.primary()
            } else {
                button.ghost()
            };
            reel_picker = reel_picker.child(button.on_click(cx.listener(move |app, _, _, cx| {
                if let Some(wb) = app.workbench.as_mut() {
                    wb.fulfillment_form.scan_reel = Some(reel_id);
                    wb.fulfillment_form.pending_scan = None;
                }
                cx.notify();
            })));
        }
    } else {
        reel_picker = reel_picker.child(
            div()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("非盘号商品：不带盘号扫码。"),
        );
    }

    let sku_matches = scan_sku == Some(line.sku_id);
    let reel_matches = scan_reel == line.reel_id;

    div()
        .flex()
        .flex_col()
        .gap_2()
        .p_2()
        .bg(color(theme::SURFACE))
        .rounded_sm()
        .border_1()
        .border_color(color(theme::BORDER))
        .child(section_title("扫码"))
        .child(
            div()
                .text_color(color(theme::TEXT_SECONDARY))
                .child(format!(
                    "计划行：{} {} · 计划 {} · 公差 {} · 库位 {}",
                    line.sku_code_snapshot,
                    line.unit_code,
                    line.planned_qty,
                    line.tolerance,
                    line.location_code
                        .clone()
                        .unwrap_or_else(|| "未指定".to_string())
                )),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap_4()
                .child(field("扫码键 / 条码", &scan_key, 240.))
                .child(field("库位", &scan_location, 120.))
                .child(field("扫码读数", &scan_qty, 120.)),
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
                        .flex_shrink_0()
                        .text_right()
                        .text_size(px(12.5))
                        .text_color(color(theme::TEXT_SECONDARY))
                        .child("商品"),
                )
                .child(
                    Button::new("fulfillment-scan-sku")
                        .label(if sku_matches {
                            format!("{}（与计划行一致）", line.sku_code_snapshot)
                        } else {
                            "与计划行不一致（将错扫）".to_string()
                        })
                        .compact()
                        .disabled(true),
                ),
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
                        .flex_shrink_0()
                        .text_right()
                        .text_size(px(12.5))
                        .text_color(color(theme::TEXT_SECONDARY))
                        .child("盘号"),
                )
                .child(
                    div()
                        .child(if reel_matches {
                            "与计划行一致（默认）".to_string()
                        } else {
                            "与计划行不一致（将错扫）".to_string()
                        })
                        .text_color(if reel_matches {
                            color(theme::TEXT_SECONDARY)
                        } else {
                            color(theme::WARNING)
                        }),
                ),
        )
        .child(reel_picker)
        .child(
            Button::new("fulfillment-scan-record")
                .label("记录扫码")
                .icon(IconName::ScanLine)
                .primary()
                .accessibility_label("记录拣货扫码")
                .on_click(cx.listener(move |app, _, window, cx| {
                    record_scan(app, window, cx, task_id);
                })),
        )
        .into_any_element()
}

fn record_scan(
    app: &mut CablePilotApp,
    window: &mut Window,
    cx: &mut Context<CablePilotApp>,
    task_id: Uuid,
) {
    let Some(wb) = app.workbench.as_mut() else {
        return;
    };
    let Some(state) = selected_state(wb) else {
        wb.set_error("履约计划已变化，请刷新后重试");
        cx.notify();
        return;
    };
    let Some(task) = state.tasks.iter().find(|task| task.id == task_id) else {
        wb.set_error("拣货任务已变化，请刷新后重试");
        cx.notify();
        return;
    };
    if !matches!(
        task.status,
        PickingTaskStatus::Picking | PickingTaskStatus::Picked
    ) {
        wb.set_error("当前任务状态不能扫码");
        cx.notify();
        return;
    }
    let Some(line) = state.lines.iter().find(|line| line.id == task.plan_line_id) else {
        wb.set_error("拣货任务对应的计划行不存在");
        cx.notify();
        return;
    };

    let scan_key_input = text_of(&wb.fulfillment_form.scan_key, cx);
    let scan_key = if scan_key_input.trim().is_empty() {
        new_id().to_string()
    } else {
        scan_key_input.trim().to_string()
    };
    let sku_id = wb.fulfillment_form.scan_sku.unwrap_or(line.sku_id);
    let reel_id = wb.fulfillment_form.scan_reel.or(line.reel_id);
    let location_text = text_of(&wb.fulfillment_form.scan_location, cx);
    let location_code = if location_text.trim().is_empty() {
        line.location_code.clone()
    } else {
        Some(location_text.trim().to_string())
    };
    let observed_qty = {
        let text = text_of(&wb.fulfillment_form.scan_qty, cx);
        if text.trim().is_empty() {
            None
        } else {
            match Decimal::from_str(text.trim()) {
                Ok(value) => Some(value),
                Err(_) => {
                    wb.set_error(format!("扫码读数不是合法数字：{text}"));
                    cx.notify();
                    return;
                }
            }
        }
    };
    let scanned_at = OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_else(|_| new_id().to_string());

    let input = if let Some(pending) = &wb.fulfillment_form.pending_scan {
        if pending.task_id == task_id && pending.scan_key == scan_key {
            pending.clone()
        } else {
            build_scan_input(
                wb,
                task_id,
                scan_key.clone(),
                sku_id,
                line.warehouse_id,
                reel_id,
                location_code,
                observed_qty,
                scanned_at,
            )
        }
    } else {
        build_scan_input(
            wb,
            task_id,
            scan_key.clone(),
            sku_id,
            line.warehouse_id,
            reel_id,
            location_code,
            observed_qty,
            scanned_at,
        )
    };
    wb.fulfillment_form.pending_scan = Some(input.clone());
    let backend = wb.backend.clone();
    let result = wb
        .runtime
        .block_on(async move { backend.record_fulfillment_scan(input).await });
    match result {
        Ok(event) => {
            wb.fulfillment_form.pending_scan = None;
            clear(&mut wb.fulfillment_form.scan_key, window, cx);
            wb.set_notice(format!("扫码已记录：{}", scan_result_label(event.result)));
            load_scans(wb, task_id, cx);
        }
        Err(error) if unknown_result(&error) => {
            wb.set_error(format!(
                "扫码结果未知：{error}。请刷新后重试原扫码（复用 scan_key）。"
            ));
        }
        Err(error) => {
            wb.fulfillment_form.pending_scan = None;
            wb.set_error(format!("记录扫码失败：{error}"));
        }
    }
    cx.notify();
}

#[allow(clippy::too_many_arguments)]
fn build_scan_input(
    _wb: &Workbench,
    task_id: Uuid,
    scan_key: String,
    sku_id: Uuid,
    warehouse_id: Uuid,
    reel_id: Option<Uuid>,
    location_code: Option<String>,
    observed_qty: Option<Decimal>,
    scanned_at: String,
) -> RecordFulfillmentScanInput {
    RecordFulfillmentScanInput {
        task_id,
        scan_key,
        sku_id,
        warehouse_id,
        reel_id,
        location_code,
        observed_qty,
        scanned_at,
    }
}

fn task_action(
    app: &mut CablePilotApp,
    cx: &mut Context<CablePilotApp>,
    action: FulfillmentTaskAction,
) {
    let Some(wb) = app.workbench.as_mut() else {
        return;
    };
    let Some(task_id) = wb.fulfillment_form.selected_task else {
        wb.set_error("请先选择拣货任务");
        cx.notify();
        return;
    };
    let Some(task) = selected_task(wb) else {
        wb.set_error("拣货任务已变化，请刷新后重试");
        cx.notify();
        return;
    };
    let actual_qty = match action {
        FulfillmentTaskAction::CompletePick | FulfillmentTaskAction::CorrectActual => {
            let Some(value) =
                wb.parse_decimal(&text_of(&wb.fulfillment_form.actual_qty, cx), "实测数量")
            else {
                cx.notify();
                return;
            };
            if value <= Decimal::ZERO {
                wb.set_error("实测数量必须大于 0");
                cx.notify();
                return;
            }
            Some(value)
        }
        _ => None,
    };
    let reason = if action == FulfillmentTaskAction::RejectReview {
        let reason = text_of(&wb.fulfillment_form.reject_reason, cx);
        if reason.trim().is_empty() {
            wb.set_error("驳回原因不能为空");
            cx.notify();
            return;
        }
        Some(reason)
    } else {
        None
    };
    let (carrier, tracking_no) = if action == FulfillmentTaskAction::UpdateLogistics {
        let optional = |value: String| {
            let value = value.trim().to_string();
            (!value.is_empty()).then_some(value)
        };
        (
            optional(text_of(&wb.fulfillment_form.carrier, cx)),
            optional(text_of(&wb.fulfillment_form.tracking_no, cx)),
        )
    } else {
        (None, None)
    };
    let mut input = FulfillmentTaskActionInput {
        task_id,
        action,
        expected_task_version: task.version,
        actual_qty,
        reason,
        carrier,
        tracking_no,
        idempotency_key: String::new(),
    };
    input = wb.fulfillment_form.pending_action.prepare(input);
    let backend = wb.backend.clone();
    let result = wb
        .runtime
        .block_on(async move { backend.apply_fulfillment_task_action(input).await });
    if result.is_ok() {
        wb.fulfillment_form.actual_qty = None;
        wb.fulfillment_form.reject_reason = None;
    }
    finalize_write(
        wb,
        "拣货任务操作",
        result.map(|_| ()),
        |form| form.pending_action.clear(),
        cx,
    );
    load_scans(wb, task_id, cx);
    cx.notify();
}

fn post_task(
    app: &mut CablePilotApp,
    cx: &mut Context<CablePilotApp>,
    task_id: Uuid,
    expected_version: i64,
) {
    let Some(wb) = app.workbench.as_mut() else {
        return;
    };
    let Some(task) = selected_task(wb) else {
        wb.set_error("拣货任务已变化，请刷新后重试");
        cx.notify();
        return;
    };
    if task.status != PickingTaskStatus::Approved {
        wb.set_error("只有已批准的复核任务可以过账");
        cx.notify();
        return;
    }
    let mut input = FulfillmentPostInput {
        task_id,
        expected_task_version: expected_version,
        idempotency_key: String::new(),
    };
    input = wb.fulfillment_form.pending_post.prepare(input);
    let backend = wb.backend.clone();
    let result = wb
        .runtime
        .block_on(async move { backend.post_fulfillment_task(input).await });
    match result {
        Ok(posting) => {
            wb.fulfillment_form.pending_post.clear();
            wb.set_notice(format!(
                "过账完成：销售交付单 {} · 应收 {}",
                posting.sales_delivery.document_no,
                posting
                    .receivable_document_id
                    .map(|id| id.to_string())
                    .unwrap_or_else(|| "无".to_string())
            ));
            load_plans(wb, cx);
        }
        Err(error) if unknown_result(&error) => {
            wb.set_error(format!(
                "过账结果未知：{error}。请刷新后重试原操作（将复用同一幂等键）。"
            ));
        }
        Err(error) => {
            wb.fulfillment_form.pending_post.clear();
            wb.set_error(format!("过账失败：{error}"));
        }
    }
    load_scans(wb, task_id, cx);
    cx.notify();
}

fn render_scan_events(
    wb: &mut Workbench,
    cx: &mut Context<CablePilotApp>,
    task_id: Uuid,
) -> AnyElement {
    if wb.fulfillment_form.scans_task != Some(task_id) {
        load_scans(wb, task_id, cx);
    }
    let scans = wb.fulfillment_form.scans.clone();
    let mut panel = div()
        .flex()
        .flex_col()
        .gap_1()
        .child(div().font_weight(FontWeight::BOLD).child("扫码事件"));
    if scans.is_empty() {
        panel = panel.child(
            div()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("暂无扫码事件。开始拣货后扫码记录在此追加。"),
        );
    }
    for event in scans {
        let result = scan_result_label(event.result);
        let result_color = if event.result == ScanResult::Matched {
            theme::TEXT
        } else {
            theme::WARNING
        };
        panel = panel.child(
            div()
                .flex()
                .flex_col()
                .gap_0p5()
                .px_2()
                .py_1()
                .border_b_1()
                .border_color(color(theme::BORDER))
                .child(div().text_color(color(result_color)).child(format!(
                    "{} · {}",
                    short_id(event.id),
                    result
                )))
                .child(
                    div()
                        .text_xs()
                        .text_color(color(theme::TEXT_SECONDARY))
                        .child(format!(
                            "扫码键 {} · 商品 {} · 盘号 {} · 读数 {} · 操作人 {} · {}",
                            event.scan_key,
                            short_id(event.content.sku_id),
                            event
                                .content
                                .reel_id
                                .map(short_id)
                                .unwrap_or_else(|| "—".to_string()),
                            event
                                .content
                                .observed_qty
                                .map(|qty| qty.to_string())
                                .unwrap_or_else(|| "—".to_string()),
                            event.scanned_by,
                            event.scanned_at
                        )),
                ),
        );
    }
    panel.into_any_element()
}

fn render_review_history(
    wb: &mut Workbench,
    cx: &mut Context<CablePilotApp>,
    state: &FulfillmentPlanState,
    task_id: Uuid,
) -> AnyElement {
    let snapshots: Vec<&ReviewSnapshot> = state
        .review_snapshots
        .iter()
        .filter(|snapshot| snapshot.task_id == task_id)
        .collect();
    let expanded = wb.fulfillment_form.show_review_history;
    let mut panel = div().flex().flex_col().gap_1().child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .font_weight(FontWeight::BOLD)
                    .child("复核历史"),
            )
            .child(
                Button::new("fulfillment-toggle-review-history")
                    .label(if expanded { "收起" } else { "展开" })
                    .ghost()
                    .compact()
                    .accessibility_label("展开或收起复核历史")
                    .on_click(cx.listener(|app, _, _, cx| {
                        if let Some(wb) = app.workbench.as_mut() {
                            wb.fulfillment_form.show_review_history =
                                !wb.fulfillment_form.show_review_history;
                        }
                        cx.notify();
                    })),
            ),
    );
    if expanded {
        if snapshots.is_empty() {
            panel = panel.child(
                div()
                    .text_color(color(theme::TEXT_SECONDARY))
                    .child("该任务还没有复核记录。"),
            );
        }
        for snapshot in snapshots {
            panel = panel.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .px_2()
                    .py_1()
                    .border_b_1()
                    .border_color(color(theme::BORDER))
                    .child(format!(
                        "第 {} 版 · {} · 实测 {} / 计划 {} · 计划 v{} 行 v{} 任务 v{}",
                        snapshot.revision,
                        review_status_label(snapshot.status),
                        snapshot.actual_qty,
                        snapshot.planned_qty,
                        snapshot.plan_version,
                        snapshot.plan_line_version,
                        snapshot.task_version
                    ))
                    .child(
                        div()
                            .text_xs()
                            .text_color(color(theme::TEXT_SECONDARY))
                            .child(format!(
                                "承运商 {} · 运单号 {}",
                                snapshot.carrier.clone().unwrap_or_else(|| "—".to_string()),
                                snapshot
                                    .tracking_no
                                    .clone()
                                    .unwrap_or_else(|| "—".to_string())
                            )),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(color(theme::TEXT_SECONDARY))
                            .child(format!(
                                "提交 {} · 复核人 {} · 复核时间 {} · 失效原因 {}",
                                snapshot.captured_at,
                                snapshot
                                    .reviewed_by
                                    .map(|id| id.to_string())
                                    .unwrap_or_else(|| "—".to_string()),
                                snapshot
                                    .reviewed_at
                                    .clone()
                                    .unwrap_or_else(|| "—".to_string()),
                                snapshot.invalidation_reason.clone().unwrap_or_default()
                            )),
                    ),
            );
        }
    }
    panel.into_any_element()
}
