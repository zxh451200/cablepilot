//! 真实销售订单预留：选订单和订单行 → 选盘或自动分配 → 预留 → 逐条释放。

use crate::app::CablePilotApp;
use crate::backend::{
    is_active_reservation, ReleaseLegacyReservationInput, ReleaseReservationInput,
    ReserveOrderLineInput, SetReelFrozenInput, TransferReelInput, WorkspaceAccess,
};
use crate::theme::{self, color};
use crate::workbench::{clear, field, picker_row, section_title, text_of};
use cablepilot_core::domain::identity::permission;
use cablepilot_core::domain::ids::{new_id, ReelId};
use cablepilot_core::domain::reel::{CableReel, QualityStatus, ReelStatus};
use cablepilot_core::domain::reservation::StockReservation;
use cablepilot_core::domain::sales::{SalesOrder, SalesOrderLine};
use cablepilot_core::AppError;
use gpui_kit::component::button::*;
use gpui_kit::component::input::InputState;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_decimal::Decimal;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReelInventoryAction {
    Transfer,
    Freeze,
}

#[derive(Clone)]
enum PendingInventoryAction {
    Transfer(TransferReelInput),
    Freeze(SetReelFrozenInput),
}

#[derive(Default)]
pub struct ReserveForm {
    pub selected_order: Option<Uuid>,
    pub selected_line: Option<Uuid>,
    pub selected_reel: Option<ReelId>,
    /// 从盘号表格进入的库存动作；None 表示传统销售预留选择。
    pub(crate) inventory_action: Option<ReelInventoryAction>,
    pending_inventory: Option<PendingInventoryAction>,
    transfer_to_warehouse: Option<Uuid>,
    transfer_reason: Option<Entity<InputState>>,
    freeze_reason: Option<Entity<InputState>>,
    length: Option<Entity<InputState>>,
    allocation_rule: Option<Entity<InputState>>,
    release: Option<ReleaseSelection>,
    release_quantity: Option<Entity<InputState>>,
    release_reason: Option<Entity<InputState>>,
    /// 管理员独立选择的历史盘号；不依赖当前销售订单行，避免无订单时无法清理。
    legacy_selected_reel: Option<ReelId>,
    /// 当前已加载历史无主预留的盘号；加载失败也保留盘号，避免反复请求或误报空列表。
    legacy_reel_id: Option<ReelId>,
    legacy_reservations: Vec<StockReservation>,
    legacy_error: Option<String>,
    legacy_release: Option<LegacyReleaseSelection>,
    legacy_release_pending: Option<ReleaseLegacyReservationInput>,
    legacy_release_quantity: Option<Entity<InputState>>,
    legacy_release_reason: Option<Entity<InputState>>,
}

#[derive(Clone, Copy)]
struct ReleaseSelection {
    order_id: Uuid,
    reservation_id: Uuid,
}

#[derive(Clone, Copy)]
struct LegacyReleaseSelection {
    reel_id: ReelId,
    reservation_id: Uuid,
}

impl ReserveForm {
    pub(crate) fn has_pending_inventory(&self) -> bool {
        self.pending_inventory.is_some()
    }

    fn legacy_target_reel(&self) -> Option<ReelId> {
        self.legacy_selected_reel
    }

    pub fn ensure(&mut self, window: &mut Window, cx: &mut Context<CablePilotApp>) {
        if self.transfer_reason.is_none() {
            self.transfer_reason =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("必须填写移库原因")));
        }
        if self.freeze_reason.is_none() {
            self.freeze_reason = Some(
                cx.new(|cx| InputState::new(window, cx).placeholder("必须填写冻结或解冻原因")),
            );
        }
        if self.length.is_none() {
            self.length = Some(
                cx.new(|cx| InputState::new(window, cx).placeholder("默认取订单行的可预留余额")),
            );
        }
        if self.allocation_rule.is_none() {
            self.allocation_rule = Some(cx.new(|cx| {
                InputState::new(window, cx)
                    .default_value("fifo")
                    .placeholder("fifo")
            }));
        }
        if self.release_quantity.is_none() {
            self.release_quantity =
                Some(cx.new(|cx| {
                    InputState::new(window, cx).placeholder("默认释放该预留的全部剩余长度")
                }));
        }
        if self.release_reason.is_none() {
            self.release_reason =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("填写释放原因")));
        }
        if self.legacy_release_quantity.is_none() {
            self.legacy_release_quantity = Some(cx.new(|cx| {
                InputState::new(window, cx).placeholder("默认释放该历史预留的全部剩余长度")
            }));
        }
        if self.legacy_release_reason.is_none() {
            self.legacy_release_reason =
                Some(cx.new(|cx| {
                    InputState::new(window, cx).placeholder("必须填写历史无主预留释放原因")
                }));
        }
    }
}

fn can_manage_legacy(access: &WorkspaceAccess) -> bool {
    access.can(permission::ADMIN_MANAGE)
}

fn legacy_list_message(error: Option<&str>, count: usize) -> String {
    if let Some(error) = error {
        format!("历史无主预留加载失败：{error}。当前列表不可用，不能视为没有记录。")
    } else if count == 0 {
        "该盘号暂无仍有效的历史无主预留。".into()
    } else {
        format!("该盘号有 {count} 条仍有效的历史无主预留。")
    }
}

fn reload_legacy_reservations(
    wb: &mut crate::workbench::Workbench,
    _cx: &mut Context<CablePilotApp>,
) {
    if !can_manage_legacy(&wb.access) {
        wb.reserve.legacy_reel_id = None;
        wb.reserve.legacy_reservations.clear();
        wb.reserve.legacy_error = None;
        wb.reserve.legacy_release = None;
        wb.reserve.legacy_release_pending = None;
        return;
    }
    let Some(reel_id) = wb.reserve.legacy_target_reel() else {
        wb.reserve.legacy_reel_id = None;
        wb.reserve.legacy_reservations.clear();
        wb.reserve.legacy_error = None;
        wb.reserve.legacy_release = None;
        wb.reserve.legacy_release_pending = None;
        return;
    };
    if wb.reserve.legacy_release_pending.is_some() {
        wb.set_error("上次历史预留释放结果尚未确认，请先重试原操作");
        return;
    }
    if wb.reserve.legacy_reel_id == Some(reel_id) {
        return;
    }

    wb.reserve.legacy_reel_id = Some(reel_id);
    wb.reserve.legacy_reservations.clear();
    wb.reserve.legacy_error = None;
    wb.reserve.legacy_release = None;
    let backend = wb.backend.clone();
    match wb
        .runtime
        .block_on(async move { backend.list_legacy_reservations(reel_id).await })
    {
        Ok(reservations) => wb.reserve.legacy_reservations = reservations,
        Err(error) => {
            wb.reserve.legacy_error = Some(format!("{error}"));
        }
    }
}

/// 能设置预留的盘：已放行 + 状态可用/预留/拣货中。
fn reservable(reel: &CableReel) -> bool {
    reel.quality_status == QualityStatus::Released
        && matches!(
            reel.status,
            ReelStatus::Available | ReelStatus::Reserved | ReelStatus::Picking
        )
}

fn can_reserve(order: &SalesOrder) -> bool {
    matches!(
        order.status.as_code(),
        "confirmed" | "partially_allocated" | "allocated" | "partially_delivered"
    )
}

/// 有效预留只取仍处于 Active 的剩余量；已核销/已释放不再占用订单需求。
pub(crate) fn effective_reserved_qty(
    reservations: &[StockReservation],
    order_id: Uuid,
    line_id: Uuid,
) -> Decimal {
    reservations
        .iter()
        .filter(|reservation| {
            reservation.source_document_id == order_id
                && reservation.source_line_id == line_id
                && is_active_reservation(reservation)
        })
        .map(StockReservation::remaining)
        .sum()
}

/// 销售订单行摘要：有效预留、累计已核销、累计已释放。
pub(crate) fn reservation_summary(
    reservations: &[StockReservation],
    order_id: Uuid,
    line_id: Uuid,
) -> (Decimal, Decimal, Decimal) {
    let mut effective = Decimal::ZERO;
    let mut fulfilled = Decimal::ZERO;
    let mut released = Decimal::ZERO;
    for reservation in reservations.iter().filter(|reservation| {
        reservation.source_document_id == order_id && reservation.source_line_id == line_id
    }) {
        if is_active_reservation(reservation) {
            effective += reservation.remaining();
        }
        fulfilled += reservation.fulfilled_qty;
        released += reservation.released_qty;
    }
    (effective, fulfilled, released)
}

fn line_balance(line: &SalesOrderLine, reserved: Decimal) -> Decimal {
    line.ordered_qty.value() - line.delivered_qty.value() - reserved
}

fn select_line(
    app: &mut CablePilotApp,
    line_id: Uuid,
    window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) {
    let Some(wb) = app.workbench.as_mut() else {
        return;
    };
    let Some(order_id) = wb.reserve.selected_order else {
        wb.set_error("请先选择销售订单");
        return;
    };
    let Some((_, lines)) = wb
        .sales_orders
        .iter()
        .find(|(order, _)| order.id == order_id)
    else {
        wb.set_error("订单已变化，请刷新后重试");
        return;
    };
    let Some(line) = lines.iter().find(|line| line.id == line_id) else {
        wb.set_error("订单行已变化，请刷新后重试");
        return;
    };
    let reserved = effective_reserved_qty(&wb.order_reservations, order_id, line_id);
    let quantity = line_balance(line, reserved).max(Decimal::ZERO);
    wb.reserve.selected_line = Some(line_id);
    wb.reserve.selected_reel = None;
    wb.reserve.inventory_action = None;
    if let Some(state) = wb.reserve.length.as_ref() {
        state.update(cx, |state, state_cx| {
            state.set_value(quantity.to_string(), window, state_cx);
        });
    }
}

fn begin_release(
    app: &mut CablePilotApp,
    order_id: Uuid,
    reservation_id: Uuid,
    window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) {
    let Some(wb) = app.workbench.as_mut() else {
        return;
    };
    let Some(reservation) = wb.order_reservations.iter().find(|reservation| {
        reservation.id == reservation_id && reservation.source_document_id == order_id
    }) else {
        wb.set_error("预留已变化，请刷新后重试");
        return;
    };
    if !is_active_reservation(reservation) || reservation.remaining() <= Decimal::ZERO {
        wb.set_error("该预留没有可释放的剩余长度");
        return;
    }
    let remaining = reservation.remaining();
    wb.reserve.release = Some(ReleaseSelection {
        order_id,
        reservation_id,
    });
    if let Some(state) = wb.reserve.release_quantity.as_ref() {
        state.update(cx, |state, state_cx| {
            state.set_value(remaining.to_string(), window, state_cx);
        });
    }
    if let Some(state) = wb.reserve.release_reason.as_ref() {
        state.update(cx, |state, state_cx| state.set_value("", window, state_cx));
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
    wb.reserve.ensure(window, cx);
    let inventory_panel = render_inventory_panel(wb, cx);

    let eligible_orders: Vec<(SalesOrder, Vec<SalesOrderLine>)> = wb
        .sales_orders
        .iter()
        .filter(|(order, _)| can_reserve(order))
        .cloned()
        .collect();
    if wb
        .reserve
        .selected_order
        .is_some_and(|id| !eligible_orders.iter().any(|(order, _)| order.id == id))
    {
        wb.reserve.selected_order = None;
        wb.reserve.selected_line = None;
        if wb.reserve.inventory_action.is_none() {
            wb.reserve.selected_reel = None;
        }
    }
    let selected_order = wb
        .reserve
        .selected_order
        .and_then(|id| eligible_orders.iter().find(|(order, _)| order.id == id))
        .cloned();
    let selected_line = selected_order.as_ref().and_then(|(order, lines)| {
        wb.reserve
            .selected_line
            .and_then(|line_id| lines.iter().find(|line| line.id == line_id))
            .filter(|line| {
                let reserved = effective_reserved_qty(&wb.order_reservations, order.id, line.id);
                line_balance(line, reserved) > Decimal::ZERO
            })
            .cloned()
    });
    if wb.reserve.selected_line.is_some() && selected_line.is_none() {
        wb.reserve.selected_line = None;
        if wb.reserve.inventory_action.is_none() {
            wb.reserve.selected_reel = None;
        }
    }
    let selected_sku = selected_line
        .as_ref()
        .and_then(|line| wb.skus.iter().find(|sku| sku.id == line.sku_id))
        .cloned();
    let reel_tracked = selected_sku.as_ref().is_some_and(|sku| sku.reel_tracked);
    let candidate_reels: Vec<CableReel> = selected_line
        .as_ref()
        .and_then(|line| selected_order.as_ref().map(|(order, _)| (line, order)))
        .map(|(line, order)| {
            wb.reels
                .iter()
                .filter(|reel| {
                    reel.sku_id == line.sku_id
                        && reel.warehouse_id == order.warehouse_id
                        && reservable(reel)
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    if wb.reserve.inventory_action.is_none()
        && wb
            .reserve
            .selected_reel
            .is_some_and(|id| !candidate_reels.iter().any(|reel| reel.id == id))
    {
        wb.reserve.selected_reel = None;
    }

    let mut order_picker = div().flex().flex_col().gap_1();
    if eligible_orders.is_empty() {
        order_picker = order_picker.child(
            div()
                .text_color(color(theme::WARNING))
                .child("没有可预留的销售订单（需要已确认、已分配或部分交付）。"),
        );
    }
    for (order, lines) in &eligible_orders {
        let order_id = order.id;
        let selected = wb.reserve.selected_order == Some(order_id);
        order_picker = order_picker.child(picker_row(
            SharedString::from(format!("reserve-order-{order_id}")),
            order.document_no.clone(),
            format!("{} · {} 行", order.status.as_code(), lines.len()),
            selected,
            cx,
            move |app, _| {
                let Some(wb) = app.workbench.as_mut() else {
                    return;
                };
                wb.reserve.selected_order = Some(order_id);
                wb.reserve.selected_line = None;
                wb.reserve.selected_reel = None;
                wb.reserve.inventory_action = None;
                wb.reserve.release = None;
            },
        ));
    }

    let mut line_picker = div().flex().flex_row().gap_1().flex_wrap();
    if let Some((order, lines)) = &selected_order {
        for line in lines {
            let reserved = effective_reserved_qty(&wb.order_reservations, order.id, line.id);
            let balance = line_balance(line, reserved);
            if balance <= Decimal::ZERO {
                continue;
            }
            let line_id = line.id;
            let selected = wb.reserve.selected_line == Some(line_id);
            let mut button = Button::new(SharedString::from(format!("reserve-line-{line_id}")))
                .label(format!(
                    "第{}行 {} · 可预留 {} {}",
                    line.line_no, line.sku_code_snapshot, balance, line.base_unit_code
                ))
                .compact();
            button = if selected {
                button.primary()
            } else {
                button.ghost()
            };
            line_picker = line_picker.child(button.on_click(
                cx.listener(move |app, _, window, cx| select_line(app, line_id, window, cx)),
            ));
        }
    }

    let mut reel_picker = div().flex().flex_col().gap_1();
    if selected_line.is_none() {
        reel_picker = reel_picker.child(
            div()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("请先选择销售订单和订单行。"),
        );
    } else if reel_tracked {
        if candidate_reels.is_empty() {
            reel_picker = reel_picker.child(
                div()
                    .text_color(color(theme::WARNING))
                    .child("该商品和仓库没有已放行的可预留盘号。"),
            );
        }
        for reel in &candidate_reels {
            let reel_id = reel.id;
            let selected = wb.reserve.selected_reel == Some(reel_id);
            reel_picker = reel_picker.child(picker_row(
                SharedString::from(format!("reserve-reel-{reel_id}")),
                reel.reel_code.clone(),
                format!(
                    "剩余 {} 米 · 已预留 {} 米 · 可用 {} 米",
                    reel.remaining_length,
                    reel.reserved_length,
                    reel.available_length()
                ),
                selected,
                cx,
                move |app, _| {
                    if let Some(wb) = app.workbench.as_mut() {
                        wb.reserve.selected_reel = Some(reel_id);
                        wb.reserve.inventory_action = None;
                    }
                },
            ));
        }
    } else {
        reel_picker = reel_picker.child(
            div()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("非盘号商品不选盘号，由服务端按分配规则预留库存。"),
        );
    }

    let summary = match (&selected_order, &selected_line) {
        (Some((order, _)), Some(line)) => {
            let reserved = effective_reserved_qty(&wb.order_reservations, order.id, line.id);
            format!(
                "{} · 第{}行 {}：订购 {}，已交付 {}，有效预留 {}，本次最多 {} {}",
                order.document_no,
                line.line_no,
                line.sku_code_snapshot,
                line.ordered_qty.value(),
                line.delivered_qty.value(),
                reserved,
                line_balance(line, reserved),
                line.base_unit_code
            )
        }
        _ => "选择订单行后显示可预留余额。".to_string(),
    };
    let length = wb.reserve.length.clone();
    let allocation_rule = wb.reserve.allocation_rule.clone();
    let (Some(length), Some(allocation_rule)) = (length, allocation_rule) else {
        return div().into_any_element();
    };
    let reserve_form = div()
        .flex()
        .flex_col()
        .gap_2()
        .p_2()
        .bg(color(theme::SURFACE))
        .rounded_sm()
        .border_1()
        .border_color(color(theme::BORDER))
        .child(
            div()
                .text_color(color(theme::TEXT_SECONDARY))
                .child(summary),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .gap_4()
                .child(field("预留长度 *", &length, 160.))
                .child(field("分配规则 *", &allocation_rule, 160.)),
        )
        .child(
            div()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("盘号商品必须选盘；非盘号商品传 null。实际可分配量由服务端最终校验。"),
        )
        .child(
            Button::new("reserve-order-line-apply")
                .primary()
                .label("确认预留")
                .on_click(cx.listener(|app, _, _, cx| {
                    let Some(wb) = app.workbench.as_mut() else {
                        return;
                    };
                    let (Some(order_id), Some(line_id)) =
                        (wb.reserve.selected_order, wb.reserve.selected_line)
                    else {
                        wb.set_error("请先选择销售订单和订单行");
                        cx.notify();
                        return;
                    };
                    let Some((order, lines)) = wb
                        .sales_orders
                        .iter()
                        .find(|(order, _)| order.id == order_id)
                        .cloned()
                    else {
                        wb.set_error("订单已变化，请刷新后重试");
                        cx.notify();
                        return;
                    };
                    if !can_reserve(&order) {
                        wb.set_error("当前订单状态不能预留");
                        cx.notify();
                        return;
                    }
                    let Some(line) = lines.iter().find(|line| line.id == line_id) else {
                        wb.set_error("订单行已变化，请刷新后重试");
                        cx.notify();
                        return;
                    };
                    let reserved =
                        effective_reserved_qty(&wb.order_reservations, order_id, line_id);
                    let balance = line_balance(line, reserved);
                    let Some(quantity) =
                        wb.parse_decimal(&text_of(&wb.reserve.length, cx), "预留长度")
                    else {
                        cx.notify();
                        return;
                    };
                    if quantity <= Decimal::ZERO {
                        wb.set_error("预留长度必须大于 0");
                        cx.notify();
                        return;
                    }
                    if quantity > balance {
                        wb.set_error(format!("预留长度不能超过可预留余额 {balance}"));
                        cx.notify();
                        return;
                    }
                    let Some(sku) = wb.skus.iter().find(|sku| sku.id == line.sku_id) else {
                        wb.set_error("订单行商品资料缺失，请刷新后重试");
                        cx.notify();
                        return;
                    };
                    let reel_id = if sku.reel_tracked {
                        let Some(reel_id) = wb.reserve.selected_reel else {
                            wb.set_error("盘号商品必须选择盘号");
                            cx.notify();
                            return;
                        };
                        let Some(reel) = wb.reels.iter().find(|reel| reel.id == reel_id) else {
                            wb.set_error("所选盘号已变化，请刷新后重试");
                            cx.notify();
                            return;
                        };
                        if reel.sku_id != line.sku_id
                            || reel.warehouse_id != order.warehouse_id
                            || !reservable(reel)
                        {
                            wb.set_error("所选盘号不匹配商品/仓库或当前不可预留");
                            cx.notify();
                            return;
                        }
                        if quantity > reel.available_length().value() {
                            wb.set_error(format!(
                                "预留长度不能超过盘号可用长度 {}",
                                reel.available_length()
                            ));
                            cx.notify();
                            return;
                        }
                        Some(reel_id)
                    } else {
                        None
                    };
                    let allocation_rule = text_of(&wb.reserve.allocation_rule, cx);
                    if allocation_rule.trim().is_empty() {
                        wb.set_error("分配规则不能为空");
                        cx.notify();
                        return;
                    }
                    let input = ReserveOrderLineInput {
                        order_id,
                        line_id,
                        reel_id,
                        quantity,
                        allocation_rule,
                    };
                    let backend = wb.backend.clone();
                    let result = wb
                        .runtime
                        .block_on(async move { backend.reserve_order_line(input).await });
                    match result {
                        Ok(reservation) => crate::workbench::finish_action(
                            wb,
                            &format!(
                                "预留完成：剩余 {} {}",
                                reservation.remaining(),
                                line.base_unit_code
                            ),
                            Ok(()),
                            true,
                        ),
                        Err(error) => wb.set_error(format!("预留失败：{error}")),
                    }
                    cx.notify();
                })),
        );

    let reservation_table = render_reservations(wb, window, cx);
    let legacy_panel = if can_manage_legacy(&wb.access) {
        reload_legacy_reservations(wb, cx);
        render_legacy_reservations(wb, window, cx)
    } else {
        div().into_any_element()
    };

    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(inventory_panel)
        .when(wb.access.can(permission::SALES_MANAGE), |view| {
            view.child(section_title("选择销售订单"))
                .child(order_picker)
                .child(section_title("选择订单行"))
                .child(line_picker)
                .child(section_title("选择盘号 / 自动分配"))
                .child(reel_picker)
                .child(section_title("创建预留"))
                .child(reserve_form)
                .child(section_title("订单预留明细与释放"))
                .child(reservation_table)
        })
        .when(can_manage_legacy(&wb.access), |view| {
            view.child(section_title("历史无主预留（仅管理员）"))
                .child(legacy_panel)
        })
        .into_any_element()
}

fn render_inventory_panel(
    wb: &mut crate::workbench::Workbench,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let Some(action) = wb.reserve.inventory_action else {
        return div().into_any_element();
    };
    let Some(reel_id) = wb.reserve.selected_reel else {
        return div()
            .p_2()
            .text_color(color(theme::WARNING))
            .child("请先选择盘号。")
            .into_any_element();
    };
    let reel = wb.reels.iter().find(|reel| reel.id == reel_id).cloned();
    let can_adjust = wb.access.can(permission::INVENTORY_ADJUST);
    let source_name = reel
        .as_ref()
        .and_then(|reel| {
            wb.warehouses
                .iter()
                .find(|warehouse| warehouse.id == reel.warehouse_id)
        })
        .map(|warehouse| format!("{} · {}", warehouse.code, warehouse.name))
        .unwrap_or_else(|| {
            reel.as_ref()
                .map(|reel| reel.warehouse_id.to_string())
                .unwrap_or_default()
        });
    let reel_summary = reel.as_ref().map(|reel| {
        format!(
            "{} · {} · 当前版本 {} · 来源仓 {}",
            reel.reel_code,
            reel.status.as_code(),
            reel.version,
            source_name
        )
    });

    let mut panel = div()
        .flex()
        .flex_col()
        .gap_2()
        .p_2()
        .bg(color(theme::SURFACE))
        .rounded_sm()
        .border_1()
        .border_color(color(theme::BORDER))
        .child(section_title(match action {
            ReelInventoryAction::Transfer => "盘号移库",
            ReelInventoryAction::Freeze => "盘号冻结 / 解冻",
        }));
    if let Some(summary) = reel_summary {
        panel = panel.child(
            div()
                .text_color(color(theme::TEXT_SECONDARY))
                .child(summary),
        );
    } else {
        panel = panel.child(
            div()
                .text_color(color(theme::WARNING))
                .child("所选盘号已不在当前列表中，请刷新后重试。"),
        );
    }
    if !can_adjust {
        panel = panel.child(
            div()
                .text_color(color(theme::WARNING))
                .child("此操作需要 inventory.adjust 权限。"),
        );
    }

    match action {
        ReelInventoryAction::Transfer => {
            let destinations: Vec<_> = wb
                .warehouses
                .iter()
                .filter(|warehouse| {
                    reel.as_ref().is_none_or(|reel| {
                        warehouse.id != reel.warehouse_id
                            && warehouse.tenant_id == reel.tenant_id
                            && warehouse.organization_id == wb.company.organization_id
                    })
                })
                .cloned()
                .collect();
            let mut warehouse_picker = div().flex().flex_row().flex_wrap().gap_1();
            if destinations.is_empty() {
                warehouse_picker = warehouse_picker.child(
                    div()
                        .text_color(color(theme::TEXT_SECONDARY))
                        .child("没有可选目的仓。"),
                );
            }
            for warehouse in destinations {
                let warehouse_id = warehouse.id;
                let selected = wb.reserve.transfer_to_warehouse == Some(warehouse_id);
                let mut button = Button::new(SharedString::from(format!(
                    "transfer-warehouse-{warehouse_id}"
                )))
                .label(format!("{} · {}", warehouse.code, warehouse.name))
                .compact();
                button = if selected {
                    button.primary()
                } else {
                    button.ghost()
                };
                warehouse_picker =
                    warehouse_picker.child(button.on_click(cx.listener(move |app, _, _, cx| {
                        if let Some(wb) = app.workbench.as_mut() {
                            wb.reserve.transfer_to_warehouse = Some(warehouse_id);
                        }
                        cx.notify();
                    })));
            }
            if let Some(reason) = wb.reserve.transfer_reason.clone() {
                panel = panel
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
                                    .text_size(px(12.5))
                                    .text_right()
                                    .text_color(color(theme::TEXT_SECONDARY))
                                    .child("目的仓 *"),
                            )
                            .child(warehouse_picker),
                    )
                    .child(field("移库原因 *", &reason, 300.))
                    .child(
                        Button::new("reel-transfer-apply")
                            .primary()
                            .label("确认移库")
                            .on_click(cx.listener(move |app, _, window, cx| {
                                apply_transfer(app, window, cx);
                                cx.notify();
                            })),
                    );
            }
        }
        ReelInventoryAction::Freeze => {
            let frozen = reel
                .as_ref()
                .is_some_and(|reel| reel.status == ReelStatus::Frozen);
            if let Some(reason) = wb.reserve.freeze_reason.clone() {
                panel = panel
                    .child(field(
                        if frozen {
                            "解冻原因 *"
                        } else {
                            "冻结原因 *"
                        },
                        &reason,
                        300.,
                    ))
                    .child(
                        div()
                            .text_color(color(theme::TEXT_SECONDARY))
                            .child("不可用状态由核心服务校验并拒绝；版本冲突时请刷新后重试。"),
                    )
                    .child(
                        Button::new("reel-freeze-apply")
                            .primary()
                            .label(if frozen { "解冻" } else { "冻结" })
                            .on_click(cx.listener(move |app, _, window, cx| {
                                apply_freeze(app, window, cx);
                                cx.notify();
                            })),
                    );
            }
        }
    }
    panel.into_any_element()
}

fn unknown_inventory_result(error: &AppError) -> bool {
    matches!(error, AppError::Storage(_))
}

fn finish_inventory_action(
    wb: &mut crate::workbench::Workbench,
    action: &str,
    result: Result<(), AppError>,
    window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) {
    match result {
        Ok(()) => {
            wb.reserve.pending_inventory = None;
            crate::workbench::finish_action(wb, action, Ok(()), true);
            clear(&mut wb.reserve.transfer_reason, window, cx);
            clear(&mut wb.reserve.freeze_reason, window, cx);
            wb.reserve.transfer_to_warehouse = None;
        }
        Err(error) if unknown_inventory_result(&error) => wb.set_error(format!(
            "{action}结果未知：{error}。请先刷新确认盘号状态，再重试；将重放原请求。"
        )),
        Err(error) => {
            wb.reserve.pending_inventory = None;
            wb.set_error(format!("{action}失败：{error}"));
        }
    }
}

fn apply_transfer(app: &mut CablePilotApp, window: &mut Window, cx: &mut Context<CablePilotApp>) {
    let Some(wb) = app.workbench.as_mut() else {
        return;
    };
    if !wb.access.can(permission::INVENTORY_ADJUST) {
        wb.set_error("移库失败：此操作需要 inventory.adjust 权限");
        return;
    }
    let input = match wb.reserve.pending_inventory.clone() {
        Some(PendingInventoryAction::Transfer(input)) => input,
        Some(_) => {
            wb.set_error("上次库存操作结果尚未确认，请先刷新并重试原操作");
            return;
        }
        None => {
            let Some(reel_id) = wb.reserve.selected_reel else {
                wb.set_error("移库失败：请先选择盘号");
                return;
            };
            let Some(reel) = wb.reels.iter().find(|reel| reel.id == reel_id).cloned() else {
                wb.set_error("移库失败：所选盘号已变化，请刷新后重试");
                return;
            };
            let reason = text_of(&wb.reserve.transfer_reason, cx);
            if reason.trim().is_empty() {
                wb.set_error("移库失败：移库原因不能为空");
                return;
            }
            let Some(to_warehouse_id) = wb.reserve.transfer_to_warehouse else {
                wb.set_error("移库失败：请选择目的仓");
                return;
            };
            if to_warehouse_id == reel.warehouse_id {
                wb.set_error("移库失败：目的仓不能与来源仓相同");
                return;
            }
            if !wb.warehouses.iter().any(|warehouse| {
                warehouse.id == to_warehouse_id
                    && warehouse.tenant_id == reel.tenant_id
                    && warehouse.organization_id == wb.company.organization_id
            }) {
                wb.set_error("移库失败：目的仓已变化或不属于当前组织，请刷新后重试");
                return;
            }
            let input = TransferReelInput {
                reel_id,
                operation_id: new_id(),
                from_warehouse_id: reel.warehouse_id,
                to_warehouse_id,
                reason: reason.trim().to_string(),
                expected_version: reel.version,
                idempotency_key: new_id().to_string(),
            };
            wb.reserve.pending_inventory = Some(PendingInventoryAction::Transfer(input.clone()));
            input
        }
    };
    wb.reserve.selected_reel = Some(input.reel_id);
    wb.reserve.inventory_action = Some(ReelInventoryAction::Transfer);
    let backend = wb.backend.clone();
    let result = wb
        .runtime
        .block_on(async move { backend.transfer_reel(input).await });
    finish_inventory_action(wb, "移库", result.map(|_| ()), window, cx);
}

fn apply_freeze(app: &mut CablePilotApp, window: &mut Window, cx: &mut Context<CablePilotApp>) {
    let Some(wb) = app.workbench.as_mut() else {
        return;
    };
    if !wb.access.can(permission::INVENTORY_ADJUST) {
        wb.set_error("冻结/解冻失败：此操作需要 inventory.adjust 权限");
        return;
    }
    let input = match wb.reserve.pending_inventory.clone() {
        Some(PendingInventoryAction::Freeze(input)) => input,
        Some(_) => {
            wb.set_error("上次库存操作结果尚未确认，请先刷新并重试原操作");
            return;
        }
        None => {
            let Some(reel_id) = wb.reserve.selected_reel else {
                wb.set_error("冻结/解冻失败：请先选择盘号");
                return;
            };
            let Some(reel) = wb.reels.iter().find(|reel| reel.id == reel_id).cloned() else {
                wb.set_error("冻结/解冻失败：所选盘号已变化，请刷新后重试");
                return;
            };
            let reason = text_of(&wb.reserve.freeze_reason, cx);
            if reason.trim().is_empty() {
                wb.set_error("冻结/解冻失败：原因不能为空");
                return;
            }
            let input = SetReelFrozenInput {
                reel_id,
                operation_id: new_id(),
                frozen: reel.status != ReelStatus::Frozen,
                reason: reason.trim().to_string(),
                expected_version: reel.version,
                idempotency_key: new_id().to_string(),
            };
            wb.reserve.pending_inventory = Some(PendingInventoryAction::Freeze(input.clone()));
            input
        }
    };
    wb.reserve.selected_reel = Some(input.reel_id);
    wb.reserve.inventory_action = Some(ReelInventoryAction::Freeze);
    let action = if input.frozen { "冻结" } else { "解冻" };
    let backend = wb.backend.clone();
    let result = wb
        .runtime
        .block_on(async move { backend.set_reel_frozen(input).await });
    finish_inventory_action(wb, action, result.map(|_| ()), window, cx);
}

fn render_reservations(
    wb: &mut crate::workbench::Workbench,
    _window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let headers = [
        "销售订单",
        "订单行",
        "盘号",
        "预留 / 核销 / 释放",
        "剩余",
        "状态",
    ];
    let mut table = div()
        .flex()
        .flex_col()
        .min_w(px(910.))
        .child(reservation_row(headers.map(String::from), true, None));
    if wb.order_reservations.is_empty() {
        table = table.child(
            div()
                .p_2()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("暂无订单预留。创建预留后，在这里查看和释放。"),
        );
    }
    for reservation in &wb.order_reservations {
        let order_no = wb
            .sales_orders
            .iter()
            .find(|(order, _)| order.id == reservation.source_document_id)
            .map(|(order, _)| order.document_no.clone())
            .unwrap_or_else(|| reservation.source_document_id.to_string());
        let line_label = wb
            .sales_orders
            .iter()
            .find(|(order, _)| order.id == reservation.source_document_id)
            .and_then(|(_, lines)| {
                lines
                    .iter()
                    .find(|line| line.id == reservation.source_line_id)
                    .map(|line| format!("第{}行 {}", line.line_no, line.sku_code_snapshot))
            })
            .unwrap_or_else(|| reservation.source_line_id.to_string());
        let reel_label = reservation
            .reel_id
            .and_then(|reel_id| wb.reels.iter().find(|reel| reel.id == reel_id))
            .map(|reel| reel.reel_code.clone())
            .unwrap_or_else(|| "自动分配".to_string());
        let active = is_active_reservation(reservation) && reservation.remaining() > Decimal::ZERO;
        let action = if active {
            let order_id = reservation.source_document_id;
            let reservation_id = reservation.id;
            Some(
                Button::new(SharedString::from(format!(
                    "release-order-reservation-{reservation_id}"
                )))
                .ghost()
                .compact()
                .label("释放剩余")
                .on_click(cx.listener(move |app, _, window, cx| {
                    begin_release(app, order_id, reservation_id, window, cx);
                    cx.notify();
                })),
            )
        } else {
            None
        };
        table = table.child(reservation_row(
            [
                order_no,
                line_label,
                reel_label,
                format!(
                    "{} / {} / {}",
                    reservation.reserved_qty, reservation.fulfilled_qty, reservation.released_qty
                ),
                reservation.remaining().to_string(),
                reservation_status_label(&reservation.status).to_string(),
            ],
            false,
            action,
        ));
    }

    let mut release_form = div().flex().flex_col().gap_2();
    if let Some(selection) = wb.reserve.release {
        let reservation = wb.order_reservations.iter().find(|reservation| {
            reservation.id == selection.reservation_id
                && reservation.source_document_id == selection.order_id
                && is_active_reservation(reservation)
        });
        if let Some(reservation) = reservation {
            let remaining = reservation.remaining();
            let order_id = selection.order_id;
            let reservation_id = selection.reservation_id;
            let quantity = wb.reserve.release_quantity.clone();
            let reason = wb.reserve.release_reason.clone();
            if let (Some(quantity), Some(reason)) = (quantity, reason) {
                release_form = release_form
                    .child(
                        div()
                            .font_weight(FontWeight::BOLD)
                            .child(format!("释放预留（最多 {remaining} 米）")),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap_4()
                            .child(field("释放长度 *", &quantity, 160.))
                            .child(field("释放原因 *", &reason, 240.)),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap_2()
                            .child(
                                Button::new("release-order-reservation-apply")
                                    .primary()
                                    .label("确认释放")
                                    .on_click(cx.listener(move |app, _, window, cx| {
                                        let Some(wb) = app.workbench.as_mut() else {
                                            return;
                                        };
                                        let Some(reservation) =
                                            wb.order_reservations.iter().find(|reservation| {
                                                reservation.id == reservation_id
                                                    && reservation.source_document_id == order_id
                                                    && is_active_reservation(reservation)
                                            })
                                        else {
                                            wb.set_error("预留已变化，请刷新后重试");
                                            cx.notify();
                                            return;
                                        };
                                        let remaining = reservation.remaining();
                                        let Some(quantity) = wb.parse_decimal(
                                            &text_of(&wb.reserve.release_quantity, cx),
                                            "释放长度",
                                        ) else {
                                            cx.notify();
                                            return;
                                        };
                                        if quantity <= Decimal::ZERO || quantity > remaining {
                                            wb.set_error(format!(
                                                "释放长度必须大于 0 且不超过 {remaining}"
                                            ));
                                            cx.notify();
                                            return;
                                        }
                                        let reason = text_of(&wb.reserve.release_reason, cx);
                                        if reason.trim().is_empty() {
                                            wb.set_error("释放原因不能为空");
                                            cx.notify();
                                            return;
                                        }
                                        let input = ReleaseReservationInput {
                                            order_id,
                                            reservation_id,
                                            quantity,
                                            reason,
                                        };
                                        let backend = wb.backend.clone();
                                        let result = wb.runtime.block_on(async move {
                                            backend.release_order_reservation(input).await
                                        });
                                        match result {
                                            Ok(_) => {
                                                crate::workbench::finish_action(
                                                    wb,
                                                    "释放订单预留",
                                                    Ok(()),
                                                    true,
                                                );
                                                wb.reserve.release = None;
                                                if let Some(state) =
                                                    wb.reserve.release_quantity.as_ref()
                                                {
                                                    state.update(cx, |state, state_cx| {
                                                        state.set_value("", window, state_cx)
                                                    });
                                                }
                                                if let Some(state) =
                                                    wb.reserve.release_reason.as_ref()
                                                {
                                                    state.update(cx, |state, state_cx| {
                                                        state.set_value("", window, state_cx)
                                                    });
                                                }
                                            }
                                            Err(error) => {
                                                wb.set_error(format!("释放预留失败：{error}"))
                                            }
                                        }
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("release-order-reservation-cancel")
                                    .ghost()
                                    .label("取消")
                                    .on_click(cx.listener(|app, _, _, cx| {
                                        if let Some(wb) = app.workbench.as_mut() {
                                            wb.reserve.release = None;
                                        }
                                        cx.notify();
                                    })),
                            ),
                    );
            }
        } else {
            release_form = release_form.child(
                div()
                    .text_color(color(theme::WARNING))
                    .child("所选预留已变化，请刷新后重新选择。"),
            );
        }
    }

    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(div().overflow_x_scrollbar().child(table))
        .child(release_form)
        .into_any_element()
}

fn render_legacy_reservations(
    wb: &mut crate::workbench::Workbench,
    _window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let headers = [
        "预留 ID",
        "原订单占位 ID",
        "原订单行占位 ID",
        "盘号",
        "剩余",
        "状态",
    ];
    let mut legacy_reel_picker = div().flex().flex_col().gap_1();
    if wb.reels.is_empty() {
        legacy_reel_picker = legacy_reel_picker.child(
            div()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("没有可检查的盘号。"),
        );
    }
    for reel in &wb.reels {
        let reel_id = reel.id;
        let selected = wb.reserve.legacy_selected_reel == Some(reel_id);
        legacy_reel_picker = legacy_reel_picker.child(picker_row(
            SharedString::from(format!("legacy-reservation-reel-{reel_id}")),
            reel.reel_code.clone(),
            format!(
                "剩余 {} 米 · 已预留 {} 米",
                reel.remaining_length, reel.reserved_length
            ),
            selected,
            cx,
            move |app, _| {
                let Some(wb) = app.workbench.as_mut() else {
                    return;
                };
                wb.reserve.legacy_selected_reel = Some(reel_id);
                wb.reserve.legacy_reel_id = None;
            },
        ));
    }
    let mut table = div()
        .flex()
        .flex_col()
        .min_w(px(910.))
        .child(reservation_row(headers.map(String::from), true, None));
    let message = legacy_list_message(
        wb.reserve.legacy_error.as_deref(),
        wb.reserve.legacy_reservations.len(),
    );
    if wb.reserve.legacy_selected_reel.is_none() {
        table = table.child(
            div()
                .p_2()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("选择历史盘号后查看该盘号的历史无主预留。"),
        );
    } else if wb.reserve.legacy_error.is_some() {
        table = table
            .child(div().p_2().text_color(color(theme::WARNING)).child(message))
            .child(
                Button::new("legacy-reservations-retry")
                    .ghost()
                    .compact()
                    .label("重新加载")
                    .on_click(cx.listener(|app, _, _, cx| {
                        if let Some(wb) = app.workbench.as_mut() {
                            wb.reserve.legacy_reel_id = None;
                            reload_legacy_reservations(wb, cx);
                        }
                        cx.notify();
                    })),
            );
    } else if wb.reserve.legacy_reservations.is_empty() {
        table = table.child(
            div()
                .p_2()
                .text_color(color(theme::TEXT_SECONDARY))
                .child(message),
        );
    }
    for reservation in &wb.reserve.legacy_reservations {
        let reel_label = reservation
            .reel_id
            .and_then(|reel_id| wb.reels.iter().find(|reel| reel.id == reel_id))
            .map(|reel| reel.reel_code.clone())
            .unwrap_or_else(|| reservation.reel_id.unwrap().to_string());
        let reservation_id = reservation.id;
        let reel_id = reservation.reel_id.unwrap();
        let active = is_active_reservation(reservation) && reservation.remaining() > Decimal::ZERO;
        let action = active.then(|| {
            Button::new(SharedString::from(format!(
                "release-legacy-reservation-{reservation_id}"
            )))
            .ghost()
            .compact()
            .label("释放剩余")
            .on_click(cx.listener(move |app, _, window, cx| {
                let Some(wb) = app.workbench.as_mut() else {
                    return;
                };
                if !can_manage_legacy(&wb.access) {
                    wb.set_error("只有管理员可以释放历史无主预留");
                    cx.notify();
                    return;
                }
                if wb.reserve.legacy_release_pending.is_some() {
                    wb.set_error("上次历史预留释放结果尚未确认，请先重试原操作");
                    cx.notify();
                    return;
                }
                let Some(reservation) = wb.reserve.legacy_reservations.iter().find(|reservation| {
                    reservation.id == reservation_id && reservation.reel_id == Some(reel_id)
                }) else {
                    wb.set_error("历史预留已变化，请重新加载后重试");
                    cx.notify();
                    return;
                };
                if !is_active_reservation(reservation) || reservation.remaining() <= Decimal::ZERO {
                    wb.set_error("该历史预留没有可释放的剩余长度");
                    cx.notify();
                    return;
                }
                let remaining = reservation.remaining();
                wb.reserve.legacy_release = Some(LegacyReleaseSelection {
                    reel_id,
                    reservation_id,
                });
                wb.reserve.legacy_release_pending = None;
                if let Some(state) = wb.reserve.legacy_release_quantity.as_ref() {
                    state.update(cx, |state, state_cx| {
                        state.set_value(remaining.to_string(), window, state_cx);
                    });
                }
                if let Some(state) = wb.reserve.legacy_release_reason.as_ref() {
                    state.update(cx, |state, state_cx| state.set_value("", window, state_cx));
                }
                cx.notify();
            }))
        });
        table = table.child(reservation_row(
            [
                reservation.id.to_string(),
                reservation.source_document_id.to_string(),
                reservation.source_line_id.to_string(),
                reel_label,
                reservation.remaining().to_string(),
                reservation_status_label(&reservation.status).to_string(),
            ],
            false,
            action,
        ));
    }

    let mut release_form = div().flex().flex_col().gap_2();
    if let Some(selection) = wb.reserve.legacy_release {
        let pending = wb.reserve.legacy_release_pending.clone();
        let reservation = wb
            .reserve
            .legacy_reservations
            .iter()
            .find(|reservation| {
                reservation.id == selection.reservation_id
                    && reservation.reel_id == Some(selection.reel_id)
                    && is_active_reservation(reservation)
            })
            .cloned();
        if pending.is_some() || reservation.is_some() {
            let quantity = wb.reserve.legacy_release_quantity.clone();
            let reason = wb.reserve.legacy_release_reason.clone();
            if let (Some(quantity), Some(reason)) = (quantity, reason) {
                let retrying = pending.is_some();
                let title = if retrying {
                    "历史预留释放结果尚未确认".to_string()
                } else {
                    format!(
                        "释放历史无主预留 {}（最多 {} 米）",
                        selection.reservation_id,
                        reservation.as_ref().unwrap().remaining()
                    )
                };
                release_form = release_form
                    .child(div().font_weight(FontWeight::BOLD).child(title))
                    .when(!retrying, |view| {
                        view.child(
                            div()
                                .flex()
                                .flex_row()
                                .gap_4()
                                .child(field("释放长度 *", &quantity, 160.))
                                .child(field("释放原因 *", &reason, 280.)),
                        )
                    })
                    .when(retrying, |view| {
                        if let Some(input) = pending.as_ref() {
                            view.child(div().child(format!(
                                "原请求：{} 米；原因：{}。重试将使用原幂等键。",
                                input.quantity, input.reason
                            )))
                        } else {
                            view
                        }
                    })
                    .child(
                        div()
                            .text_color(color(theme::WARNING))
                            .child("释放会记录管理员、来源预留、盘号、数量和原因。"),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap_2()
                            .child(
                                Button::new("release-legacy-reservation-apply")
                                    .primary()
                                    .label(if retrying {
                                        "重试释放历史预留"
                                    } else {
                                        "确认释放历史预留"
                                    })
                                    .on_click(cx.listener(move |app, _, window, cx| {
                                        let Some(wb) = app.workbench.as_mut() else {
                                            return;
                                        };
                                        if !can_manage_legacy(&wb.access) {
                                            wb.set_error("只有管理员可以释放历史无主预留");
                                            cx.notify();
                                            return;
                                        }
                                        if wb.reserve.legacy_selected_reel != Some(selection.reel_id) {
                                            wb.set_error("所选历史盘号已变化，请重新选择");
                                            cx.notify();
                                            return;
                                        }
                                        let input = if let Some(input) =
                                            wb.reserve.legacy_release_pending.clone()
                                        {
                                            input
                                        } else {
                                            let Some(reservation) = wb.reserve.legacy_reservations.iter().find(|reservation| {
                                                reservation.id == selection.reservation_id
                                                    && reservation.reel_id == Some(selection.reel_id)
                                                    && is_active_reservation(reservation)
                                            }) else {
                                                wb.set_error("历史预留已变化，请重新加载后重试");
                                                cx.notify();
                                                return;
                                            };
                                            let remaining = reservation.remaining();
                                            let Some(quantity) = wb.parse_decimal(
                                                &text_of(&wb.reserve.legacy_release_quantity, cx),
                                                "释放长度",
                                            ) else {
                                                cx.notify();
                                                return;
                                            };
                                            if quantity <= Decimal::ZERO || quantity > remaining {
                                                wb.set_error(format!(
                                                    "释放长度必须大于 0 且不超过 {remaining}"
                                                ));
                                                cx.notify();
                                                return;
                                            }
                                            let reason = text_of(&wb.reserve.legacy_release_reason, cx);
                                            if reason.trim().is_empty() {
                                                wb.set_error("释放原因不能为空");
                                                cx.notify();
                                                return;
                                            }
                                            ReleaseLegacyReservationInput {
                                                reel_id: selection.reel_id,
                                                reservation_id: selection.reservation_id,
                                                quantity,
                                                reason,
                                                idempotency_key: new_id().to_string(),
                                            }
                                        };
                                        wb.reserve.legacy_release_pending = Some(input.clone());
                                        let backend = wb.backend.clone();
                                        let result = wb.runtime.block_on(async move {
                                            backend.release_legacy_reservation(input).await
                                        });
                                        let unknown = matches!(&result, Err(AppError::Storage(_)));
                                        let succeeded = result.is_ok();
                                        if !unknown {
                                            wb.reserve.legacy_release_pending = None;
                                        }
                                        crate::workbench::finish_action(
                                            wb,
                                            "释放历史无主预留",
                                            result.map(|_| ()),
                                            true,
                                        );
                                        if succeeded {
                                            wb.reserve.legacy_release = None;
                                            wb.reserve.legacy_reel_id = None;
                                            if let Some(state) =
                                                wb.reserve.legacy_release_quantity.as_ref()
                                            {
                                                state.update(cx, |state, state_cx| {
                                                    state.set_value("", window, state_cx)
                                                });
                                            }
                                            if let Some(state) =
                                                wb.reserve.legacy_release_reason.as_ref()
                                            {
                                                state.update(cx, |state, state_cx| {
                                                    state.set_value("", window, state_cx)
                                                });
                                            }
                                            reload_legacy_reservations(wb, cx);
                                        } else if unknown {
                                            wb.set_error(
                                                "历史预留释放结果尚未确认。请刷新后重试，将重放原请求。",
                                            );
                                        }
                                        cx.notify();
                                    })),
                            )
                            .when(!retrying, |view| {
                                view.child(
                                    Button::new("release-legacy-reservation-cancel")
                                        .ghost()
                                        .label("取消")
                                        .on_click(cx.listener(|app, _, _, cx| {
                                            if let Some(wb) = app.workbench.as_mut() {
                                                wb.reserve.legacy_release = None;
                                                wb.reserve.legacy_release_pending = None;
                                            }
                                            cx.notify();
                                        })),
                                )
                            }),
                    );
            }
        } else {
            release_form = release_form.child(
                div()
                    .text_color(color(theme::WARNING))
                    .child("所选历史预留已变化，请重新加载后选择。"),
            );
        }
    }

    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(div().font_weight(FontWeight::BOLD).child("选择历史盘号"))
        .child(legacy_reel_picker)
        .child(div().overflow_x_scrollbar().child(table))
        .child(release_form)
        .into_any_element()
}

fn reservation_status_label(
    status: &cablepilot_core::domain::reservation::ReservationStatus,
) -> &'static str {
    match status.as_code() {
        "active" => "有效",
        "fulfilled" => "已核销",
        "released" => "已释放",
        _ => "其他",
    }
}

fn reservation_row(cells: [String; 6], header: bool, action: Option<Button>) -> AnyElement {
    let mut row = div()
        .flex()
        .flex_row()
        .bg(color(if header {
            theme::BACKGROUND
        } else {
            theme::SURFACE
        }))
        .when(header, |div| div.font_weight(FontWeight::BOLD));
    for (index, cell) in cells.into_iter().enumerate() {
        row = row.child(
            div()
                .w(px(match index {
                    0 => 150.,
                    1 => 160.,
                    2 => 130.,
                    3 => 190.,
                    4 => 80.,
                    _ => 90.,
                }))
                .flex_shrink_0()
                .px_2()
                .py_0p5()
                .border_b_1()
                .border_color(color(theme::BORDER))
                .child(cell),
        );
    }
    let action_cell = div()
        .w(px(110.))
        .flex_shrink_0()
        .px_2()
        .py_0p5()
        .border_b_1()
        .border_color(color(theme::BORDER));
    row = if let Some(action) = action {
        row.child(action_cell.child(action))
    } else {
        row.child(action_cell.child(if header { "操作" } else { "—" }))
    };
    row.into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[::core::prelude::v1::test]
    fn legacy_management_visibility_requires_admin_permission() {
        let sales = WorkspaceAccess {
            display_name: "销售".into(),
            permissions: vec![permission::SALES_MANAGE.into()],
            unavailable_modules: Vec::new(),
            reel_asset_amounts_redacted: false,
        };
        let admin = WorkspaceAccess {
            display_name: "管理员".into(),
            permissions: vec![permission::ADMIN_MANAGE.into()],
            unavailable_modules: Vec::new(),
            reel_asset_amounts_redacted: false,
        };
        assert!(!can_manage_legacy(&sales));
        assert!(can_manage_legacy(&admin));
        assert!(can_manage_legacy(&WorkspaceAccess::solo()));
    }

    #[::core::prelude::v1::test]
    fn legacy_load_failure_is_never_rendered_as_an_empty_list() {
        let empty = legacy_list_message(None, 0);
        assert!(empty.contains("暂无"));
        let failed = legacy_list_message(Some("连接超时"), 0);
        assert!(failed.contains("加载失败"));
        assert!(failed.contains("不能视为没有记录"));
        assert_ne!(failed, empty);
    }
}
