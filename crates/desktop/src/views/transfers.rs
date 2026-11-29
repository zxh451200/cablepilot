//! 仓库调拨单：创建、审批、发出、按行收货和显式差异关闭。

use crate::app::CablePilotApp;
use crate::backend::{
    in_transit_by_unit, reel_can_transfer, CloseTransferInput, CreateTransferInput,
    CreateTransferLineInput, PendingWrite, ReceiveTransferLineInput, TransferOrderAction,
    TransferOrderActionInput,
};
use crate::theme::{self, color};
use crate::workbench::{
    clear, field, finish_action, picker_row, section_title, text_of, Workbench,
};
use cablepilot_core::domain::inventory::{TransferOrderLine, TransferOrderStatus};
use cablepilot_core::domain::master::Sku;
use cablepilot_core::domain::reel::QualityStatus;
use cablepilot_core::services::inventory::TransferOrderResult;
use gpui_kit::component::button::*;
use gpui_kit::component::input::InputState;
use gpui_kit::*;
use rust_decimal::Decimal;
use std::str::FromStr;
use uuid::Uuid;

#[derive(Default)]
pub struct TransfersForm {
    from_warehouse: Option<Uuid>,
    to_warehouse: Option<Uuid>,
    selected_sku: Option<Uuid>,
    selected_reel: Option<cablepilot_core::domain::ids::ReelId>,
    draft_lines: Vec<CreateTransferLineInput>,
    selected_order: Option<Uuid>,
    note: Option<Entity<InputState>>,
    lot_code: Option<Entity<InputState>>,
    quantity: Option<Entity<InputState>>,
    unit_cost: Option<Entity<InputState>>,
    receive_quantity: Option<Entity<InputState>>,
    close_reason: Option<Entity<InputState>>,
    pending_close: Option<Uuid>,
    pending_create: PendingWrite<CreateTransferInput>,
    pending_action: PendingWrite<TransferOrderActionInput>,
    pending_receive: PendingWrite<ReceiveTransferLineInput>,
    pending_close_write: PendingWrite<CloseTransferInput>,
}

impl TransfersForm {
    pub fn ensure(&mut self, window: &mut Window, cx: &mut Context<CablePilotApp>) {
        if self.note.is_none() {
            self.note =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("调拨备注（可选）")));
        }
        if self.lot_code.is_none() {
            self.lot_code = Some(
                cx.new(|cx| InputState::new(window, cx).placeholder("非盘号商品批次（可选）")),
            );
        }
        if self.quantity.is_none() {
            self.quantity = Some(cx.new(|cx| InputState::new(window, cx).placeholder("调拨数量")));
        }
        if self.unit_cost.is_none() {
            self.unit_cost =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("非盘号商品单位成本")));
        }
        if self.receive_quantity.is_none() {
            self.receive_quantity =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("本次实收数量")));
        }
        if self.close_reason.is_none() {
            self.close_reason =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("必须填写差异原因")));
        }
    }
}

fn reload(wb: &mut Workbench) {
    wb.refresh();
    if wb.error.is_none() {
        wb.transfers_form.selected_order = wb.transfers_form.selected_order.filter(|id| {
            wb.transfer_orders
                .iter()
                .any(|result| result.order.id == *id)
        });
        if wb.transfers_form.selected_order.is_none() {
            wb.transfers_form.pending_close = None;
        }
    }
}

fn decimal(text: &str, label: &str) -> Result<Decimal, String> {
    let value = Decimal::from_str(text.trim()).map_err(|_| format!("{label}不是合法数字"))?;
    if value <= Decimal::ZERO {
        return Err(format!("{label}必须大于 0"));
    }
    Ok(value)
}

pub fn render(
    app: &mut CablePilotApp,
    window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let Some(wb) = app.workbench.as_mut() else {
        return div().into_any_element();
    };
    wb.transfers_form.ensure(window, cx);
    let warehouses = wb.warehouses.clone();
    let skus = wb.skus.clone();
    let reels = wb.reels.clone();
    let orders = wb.transfer_orders.clone();
    let selected_sku = wb
        .transfers_form
        .selected_sku
        .and_then(|id| skus.iter().find(|sku| sku.id == id).cloned());
    let candidate_reels = selected_sku.as_ref().map_or_else(Vec::new, |sku| {
        reels
            .iter()
            .filter(|reel| {
                reel.sku_id == sku.id
                    && reel_can_transfer(
                        reel,
                        wb.transfers_form.from_warehouse,
                        &wb.order_reservations,
                    )
            })
            .cloned()
            .collect::<Vec<_>>()
    });
    if selected_sku.as_ref().is_some_and(|sku| sku.reel_tracked)
        && wb
            .transfers_form
            .selected_reel
            .is_some_and(|id| !candidate_reels.iter().any(|reel| reel.id == id))
    {
        wb.transfers_form.selected_reel = None;
    }
    let selected_order = wb
        .transfers_form
        .selected_order
        .and_then(|id| orders.iter().find(|result| result.order.id == id).cloned());

    div()
        .id("warehouse-transfers")
        .w_full()
        .flex()
        .flex_col()
        .gap_3()
        .p_3()
        .text_size(px(13.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .child(div().flex_1().child(section_title("仓库调拨")))
                .child(
                    Button::new("transfers-refresh")
                        .label("刷新")
                        .icon(gpui_kit::assets::IconName::RefreshCw)
                        .ghost()
                        .compact()
                        .on_click(cx.listener(|app, _, _, cx| {
                            let Some(wb) = app.workbench.as_mut() else {
                                return;
                            };
                            reload(wb);
                            cx.notify();
                        })),
                ),
        )
        .child(render_create(wb, &warehouses, &skus, &candidate_reels, cx))
        .child(section_title("调拨单与在途数量"))
        .child(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .children(orders.iter().map(|result| {
                    let order_id = result.order.id;
                    render_order_summary(
                        result.clone(),
                        wb.transfers_form.selected_order == Some(order_id),
                        cx,
                        move |app, cx| {
                            let Some(wb) = app.workbench.as_mut() else {
                                return;
                            };
                            wb.transfers_form.selected_order = Some(order_id);
                            wb.transfers_form.pending_close = None;
                            cx.notify();
                        },
                    )
                })),
        )
        .child(selected_order.map_or_else(
            || {
                div()
                    .child("选择一张调拨单查看明细与操作。")
                    .into_any_element()
            },
            |result| render_details(wb, result, cx),
        ))
        .into_any_element()
}

fn render_create(
    wb: &mut Workbench,
    warehouses: &[cablepilot_core::domain::master::Warehouse],
    skus: &[Sku],
    reels: &[cablepilot_core::domain::reel::CableReel],
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let form = &wb.transfers_form;
    let note = form.note.clone().unwrap();
    let lot = form.lot_code.clone().unwrap();
    let quantity = form.quantity.clone().unwrap();
    let unit_cost = form.unit_cost.clone().unwrap();
    let draft_lines = form.draft_lines.clone();
    let selected_sku = form.selected_sku;
    let selected_reel = form.selected_reel;
    div()
        .flex()
        .flex_col()
        .gap_2()
        .p_3()
        .border_1()
        .border_color(color(theme::BORDER))
        .rounded_sm()
        .child(section_title("新建调拨单"))
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap_2()
                .child(div().child("发出仓"))
                .children(warehouses.iter().map(|warehouse| {
                    let id = warehouse.id;
                    picker_row(
                        format!("transfer-from-{id}"),
                        format!("{} · {}", warehouse.code, warehouse.name),
                        String::new(),
                        form.from_warehouse == Some(id),
                        cx,
                        move |app, cx| {
                            let Some(wb) = app.workbench.as_mut() else {
                                return;
                            };
                            if wb.transfers_form.from_warehouse != Some(id) {
                                wb.transfers_form.draft_lines.clear();
                                wb.transfers_form.pending_create.clear();
                            }
                            wb.transfers_form.from_warehouse = Some(id);
                            wb.transfers_form.selected_reel = None;
                            cx.notify();
                        },
                    )
                }))
                .child(div().child("目的仓"))
                .children(warehouses.iter().map(|warehouse| {
                    let id = warehouse.id;
                    picker_row(
                        format!("transfer-to-{id}"),
                        format!("{} · {}", warehouse.code, warehouse.name),
                        String::new(),
                        form.to_warehouse == Some(id),
                        cx,
                        move |app, cx| {
                            let Some(wb) = app.workbench.as_mut() else {
                                return;
                            };
                            wb.transfers_form.to_warehouse = Some(id);
                            cx.notify();
                        },
                    )
                })),
        )
        .child(field("备注", &note, 420.))
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap_2()
                .child(div().child("商品"))
                .children(skus.iter().map(|sku| {
                    let id = sku.id;
                    picker_row(
                        format!("transfer-sku-{id}"),
                        sku.code.clone(),
                        sku.name.clone(),
                        selected_sku == Some(id),
                        cx,
                        move |app, cx| {
                            let Some(wb) = app.workbench.as_mut() else {
                                return;
                            };
                            wb.transfers_form.selected_sku = Some(id);
                            wb.transfers_form.selected_reel = None;
                            cx.notify();
                        },
                    )
                })),
        )
        .child(
            if selected_sku.is_some_and(|id| {
                skus.iter()
                    .find(|sku| sku.id == id)
                    .is_some_and(|sku| sku.reel_tracked)
            }) {
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child("选择可调拨盘号（整盘，实际发出剩余长度）")
                    .children(reels.iter().map(|reel| {
                        let id = reel.id;
                        picker_row(
                            format!("transfer-reel-{id}"),
                            reel.reel_code.clone(),
                            format!(
                                "{} {} · {} · 剩余成本 {}",
                                reel.remaining_length,
                                reel.status.as_code(),
                                reel.quality_status.as_code(),
                                reel.remaining_cost_value
                            ),
                            selected_reel == Some(id),
                            cx,
                            move |app, cx| {
                                let Some(wb) = app.workbench.as_mut() else {
                                    return;
                                };
                                wb.transfers_form.selected_reel = Some(id);
                                cx.notify();
                            },
                        )
                    }))
                    .into_any_element()
            } else {
                div()
                    .flex()
                    .flex_row()
                    .gap_2()
                    .child(field("批次", &lot, 150.))
                    .child(field("数量", &quantity, 130.))
                    .child(field("单位成本", &unit_cost, 140.))
                    .into_any_element()
            },
        )
        .child(
            Button::new("transfer-add-line")
                .label("加入本单")
                .compact()
                .on_click(cx.listener(move |app, _, window, cx| {
                    let Some(wb) = app.workbench.as_mut() else {
                        return;
                    };
                    let Some(sku_id) = wb.transfers_form.selected_sku else {
                        wb.set_error("请先选择商品");
                        cx.notify();
                        return;
                    };
                    let Some(sku) = wb.skus.iter().find(|sku| sku.id == sku_id).cloned() else {
                        wb.set_error("商品已变化，请刷新");
                        cx.notify();
                        return;
                    };
                    let reel = if sku.reel_tracked {
                        let Some(reel_id) = wb.transfers_form.selected_reel else {
                            wb.set_error("请选择要整盘调拨的盘号");
                            cx.notify();
                            return;
                        };
                        let Some(reel) = wb.reels.iter().find(|reel| reel.id == reel_id).cloned()
                        else {
                            wb.set_error("盘号已变化，请刷新");
                            cx.notify();
                            return;
                        };
                        if reel.sku_id != sku_id
                            || !reel_can_transfer(
                                &reel,
                                wb.transfers_form.from_warehouse,
                                &wb.order_reservations,
                            )
                        {
                            wb.set_error("盘号已被预留或不再满足整盘调拨条件，请刷新后重新选择");
                            cx.notify();
                            return;
                        }
                        Some(reel)
                    } else {
                        None
                    };
                    let lot_code = reel
                        .as_ref()
                        .map(|reel| reel.lot_code.clone())
                        .unwrap_or_else(|| {
                            let entered = text_of(&wb.transfers_form.lot_code, cx);
                            (!entered.trim().is_empty()).then_some(entered)
                        });
                    let quantity = if let Some(reel) = &reel {
                        reel.remaining_length.value()
                    } else {
                        match decimal(&text_of(&wb.transfers_form.quantity, cx), "调拨数量") {
                            Ok(value) => value,
                            Err(error) => {
                                wb.set_error(error);
                                cx.notify();
                                return;
                            }
                        }
                    };
                    let unit_cost = if reel.is_some() {
                        Decimal::ZERO
                    } else {
                        match decimal(&text_of(&wb.transfers_form.unit_cost, cx), "单位成本") {
                            Ok(value) => value,
                            Err(error) => {
                                wb.set_error(error);
                                cx.notify();
                                return;
                            }
                        }
                    };
                    if wb.transfers_form.draft_lines.iter().any(|line| {
                        line.sku_id == sku_id
                            && line.reel_id == reel.as_ref().map(|reel| reel.id)
                            && line.lot_code == lot_code
                    }) {
                        wb.set_error("相同商品、盘号或批次的调拨行不能重复");
                        cx.notify();
                        return;
                    }
                    wb.transfers_form.draft_lines.push(CreateTransferLineInput {
                        line_no: wb.transfers_form.draft_lines.len() as i32 + 1,
                        sku_id,
                        reel_id: reel.as_ref().map(|reel| reel.id),
                        lot_code,
                        quality_status: reel
                            .as_ref()
                            .map_or(QualityStatus::Released, |reel| reel.quality_status),
                        quantity,
                        unit_cost_value: unit_cost,
                    });
                    clear(&mut wb.transfers_form.quantity, window, cx);
                    clear(&mut wb.transfers_form.unit_cost, window, cx);
                    clear(&mut wb.transfers_form.lot_code, window, cx);
                    cx.notify();
                })),
        )
        .child(if draft_lines.is_empty() {
            div().child("尚未添加调拨行。").into_any_element()
        } else {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .children(draft_lines.iter().map(|line| {
                    let line_no = line.line_no;
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(format!(
                            "{}. SKU {} · {} {} · {}",
                            line_no,
                            line.sku_id,
                            line.quantity,
                            line.reel_id
                                .map_or_else(|| "批次商品".into(), |id| format!("盘号 {id}")),
                            line.quality_status.as_code()
                        ))
                        .child(
                            Button::new(format!("transfer-remove-{line_no}"))
                                .label("移除")
                                .ghost()
                                .compact()
                                .on_click(cx.listener(move |app, _, _, cx| {
                                    let Some(wb) = app.workbench.as_mut() else {
                                        return;
                                    };
                                    if let Some(position) = wb
                                        .transfers_form
                                        .draft_lines
                                        .iter()
                                        .position(|line| line.line_no == line_no)
                                    {
                                        wb.transfers_form.draft_lines.remove(position);
                                    }
                                    for (index, line) in
                                        wb.transfers_form.draft_lines.iter_mut().enumerate()
                                    {
                                        line.line_no = index as i32 + 1;
                                    }
                                    cx.notify();
                                })),
                        )
                        .into_any_element()
                }))
                .into_any_element()
        })
        .child(
            Button::new("transfer-create")
                .label("创建调拨草稿")
                .primary()
                .on_click(cx.listener(move |app, _, window, cx| {
                    let Some(wb) = app.workbench.as_mut() else {
                        return;
                    };
                    if wb
                        .transfer_orders
                        .iter()
                        .any(|result| result.order.status == TransferOrderStatus::Draft)
                    {
                        wb.set_error("已有草稿调拨单，请先完成或取消该单");
                        cx.notify();
                        return;
                    }
                    let Some(from) = wb.transfers_form.from_warehouse else {
                        wb.set_error("请选择发出仓");
                        cx.notify();
                        return;
                    };
                    let Some(to) = wb.transfers_form.to_warehouse else {
                        wb.set_error("请选择目的仓");
                        cx.notify();
                        return;
                    };
                    if from == to {
                        wb.set_error("发出仓与目的仓不能相同");
                        cx.notify();
                        return;
                    }
                    if wb.transfers_form.draft_lines.is_empty() {
                        wb.set_error("请至少添加一行调拨商品");
                        cx.notify();
                        return;
                    }
                    let mut input = CreateTransferInput {
                        from_warehouse_id: from,
                        to_warehouse_id: to,
                        note: Some(text_of(&wb.transfers_form.note, cx)),
                        lines: wb.transfers_form.draft_lines.clone(),
                        idempotency_key: String::new(),
                    };
                    input = wb.transfers_form.pending_create.prepare(input);
                    let backend = wb.backend.clone();
                    let result = wb
                        .runtime
                        .block_on(async move { backend.create_transfer_order(input).await });
                    if result.is_ok() {
                        wb.transfers_form.pending_create.clear();
                        wb.transfers_form.draft_lines.clear();
                        clear(&mut wb.transfers_form.note, window, cx);
                    }
                    finish_action(wb, "创建调拨单", result.map(|_| ()), true);
                    cx.notify();
                })),
        )
        .into_any_element()
}

fn render_order_summary(
    result: TransferOrderResult,
    selected: bool,
    cx: &mut Context<CablePilotApp>,
    on_click: impl Fn(&mut CablePilotApp, &mut Context<CablePilotApp>) + 'static,
) -> impl IntoElement {
    let order = &result.order;
    let id = order.id;
    picker_row(
        format!("transfer-order-{id}"),
        order.document_no.clone(),
        format!(
            "{} · {} 行 · 在途 {}",
            order.status.as_code(),
            result.lines.len(),
            in_transit_by_unit(&result.lines)
        ),
        selected,
        cx,
        on_click,
    )
}

fn render_details(
    wb: &mut Workbench,
    result: TransferOrderResult,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let order = result.order.clone();
    let lines = result.lines.clone();
    let status = order.status;
    let receive_quantity = wb.transfers_form.receive_quantity.clone().unwrap();
    let close_reason = wb.transfers_form.close_reason.clone().unwrap();
    let pending_close = wb.transfers_form.pending_close == Some(order.id);
    div()
        .flex()
        .flex_col()
        .gap_2()
        .p_3()
        .border_1()
        .border_color(color(theme::BORDER))
        .rounded_sm()
        .child(section_title(&format!(
            "{} · {}",
            order.document_no,
            status.as_code()
        )))
        .child(format!(
            "版本 {} · {} → {}",
            order.version, order.from_warehouse_id, order.to_warehouse_id
        ))
        .children(
            lines.iter().map(|line| {
                render_line(order.id, status, line.clone(), receive_quantity.clone(), cx)
            }),
        )
        .child(render_actions(order.clone(), cx))
        .child(
            if matches!(
                status,
                TransferOrderStatus::Shipped
                    | TransferOrderStatus::InTransit
                    | TransferOrderStatus::PartiallyReceived
                    | TransferOrderStatus::Received
            ) {
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(field("差异关闭原因", &close_reason, 420.))
                    .child(
                        div().text_color(color(theme::WARNING)).child(
                            "差异关闭会把所有未收在途数量作为报损冲销，不会自动恢复到发出仓。",
                        ),
                    )
                    .child(if pending_close {
                        Button::new("transfer-close-confirm")
                            .label("确认冲销全部未收数量并关闭")
                            .danger()
                            .on_click(cx.listener(move |app, _, window, cx| {
                                let Some(wb) = app.workbench.as_mut() else {
                                    return;
                                };
                                let reason = text_of(&wb.transfers_form.close_reason, cx);
                                if reason.trim().is_empty() {
                                    wb.set_error("差异关闭原因不能为空");
                                    cx.notify();
                                    return;
                                }
                                let mut input = CloseTransferInput {
                                    transfer_order_id: order.id,
                                    reason,
                                    expected_version: order.version,
                                    idempotency_key: String::new(),
                                };
                                input = wb.transfers_form.pending_close_write.prepare(input);
                                let backend = wb.backend.clone();
                                let result = wb.runtime.block_on(async move {
                                    backend.close_transfer_order(input).await
                                });
                                if result.is_ok() {
                                    wb.transfers_form.pending_close_write.clear();
                                    wb.transfers_form.pending_close = None;
                                    clear(&mut wb.transfers_form.close_reason, window, cx);
                                }
                                finish_action(wb, "差异关闭调拨单", result.map(|_| ()), true);
                                cx.notify();
                            }))
                            .into_any_element()
                    } else {
                        Button::new("transfer-close-start")
                            .label("申请差异关闭")
                            .ghost()
                            .on_click(cx.listener(move |app, _, _, cx| {
                                let Some(wb) = app.workbench.as_mut() else {
                                    return;
                                };
                                wb.transfers_form.pending_close = Some(order.id);
                                cx.notify();
                            }))
                            .into_any_element()
                    })
                    .into_any_element()
            } else {
                div().into_any_element()
            },
        )
        .into_any_element()
}

fn render_line(
    order_id: Uuid,
    status: TransferOrderStatus,
    line: TransferOrderLine,
    quantity_input: Entity<InputState>,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let remaining = line.remaining_in_transit();
    div()
        .flex()
        .flex_col()
        .gap_1()
        .p_2()
        .bg(color(theme::SURFACE))
        .rounded_sm()
        .child(format!(
            "行 {} · {} · 计划 {} · 已发 {} · 已收 {} · 在途 {}",
            line.line_no,
            line.sku_code_snapshot,
            line.planned_qty,
            line.shipped_qty,
            line.received_qty,
            remaining
        ))
        .child(if status.can_receive() && remaining > Decimal::ZERO {
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .child(field("本次实收", &quantity_input, 140.))
                .child(
                    Button::new(format!("transfer-receive-{}", line.id))
                        .label("确认收货")
                        .primary()
                        .compact()
                        .on_click(cx.listener(move |app, _, _, cx| {
                            let Some(wb) = app.workbench.as_mut() else {
                                return;
                            };
                            let received_qty = match decimal(
                                &text_of(&wb.transfers_form.receive_quantity, cx),
                                "实收数量",
                            ) {
                                Ok(value) => value,
                                Err(error) => {
                                    wb.set_error(error);
                                    cx.notify();
                                    return;
                                }
                            };
                            if received_qty > remaining {
                                wb.set_error("实收数量超过剩余在途数量");
                                cx.notify();
                                return;
                            }
                            let expected_version = wb
                                .transfer_orders
                                .iter()
                                .find(|result| result.order.id == order_id)
                                .map(|result| result.order.version)
                                .unwrap_or_default();
                            if expected_version == 0 {
                                wb.set_error("调拨单版本已失效，请刷新");
                                cx.notify();
                                return;
                            }
                            let mut input = ReceiveTransferLineInput {
                                transfer_order_id: order_id,
                                line_id: line.id,
                                received_qty,
                                expected_version,
                                idempotency_key: String::new(),
                            };
                            input = wb.transfers_form.pending_receive.prepare(input);
                            let backend = wb.backend.clone();
                            let result = wb.runtime.block_on(async move {
                                backend.receive_transfer_line(input).await
                            });
                            if result.is_ok() {
                                wb.transfers_form.pending_receive.clear();
                            }
                            finish_action(wb, "调拨收货", result.map(|_| ()), true);
                            cx.notify();
                        })),
                )
                .into_any_element()
        } else {
            div().into_any_element()
        })
        .into_any_element()
}

fn render_actions(
    order: cablepilot_core::domain::inventory::TransferOrder,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let actions: Vec<(TransferOrderAction, &str)> = match order.status {
        TransferOrderStatus::Draft => vec![
            (TransferOrderAction::Submit, "提交审批"),
            (TransferOrderAction::Cancel, "取消草稿"),
        ],
        TransferOrderStatus::Submitted => vec![(TransferOrderAction::Approve, "批准调拨")],
        TransferOrderStatus::Approved => vec![(TransferOrderAction::Ship, "确认发出")],
        TransferOrderStatus::Shipped => vec![(TransferOrderAction::InTransit, "确认在途")],
        _ => Vec::new(),
    };
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .gap_2()
        .children(actions.into_iter().map(|(operation, label)| {
            let id = order.id;
            let version = order.version;
            Button::new(format!("transfer-action-{}-{}", id, label))
                .label(label)
                .compact()
                .on_click(cx.listener(move |app, _, _, cx| {
                    let Some(wb) = app.workbench.as_mut() else {
                        return;
                    };
                    let mut input = TransferOrderActionInput {
                        transfer_order_id: id,
                        operation,
                        expected_version: version,
                        idempotency_key: String::new(),
                    };
                    input = wb.transfers_form.pending_action.prepare(input);
                    let backend = wb.backend.clone();
                    let result = wb
                        .runtime
                        .block_on(async move { backend.apply_transfer_order_action(input).await });
                    if result.is_ok() {
                        wb.transfers_form.pending_action.clear();
                    }
                    finish_action(wb, label, result.map(|_| ()), true);
                    cx.notify();
                }))
        }))
        .into_any_element()
}
