//! 销售开单页（规格 9.2.C 销售开单是最重要页面）：
//! 选客户 → 填明细（商品 / 数量 / 单价）→ 建单 → 确认（含信用额度检查）→ 交付。
//!
//! 盘号管理商品交付用零切 / 整盘（选盘）；非盘号商品按数量出库。

use crate::app::CablePilotApp;
use crate::theme::{self, color};
use crate::views::attachments;
use crate::views::reserve::reservation_summary;
use crate::workbench::{field, section_title, text_of};
use cablepilot_core::domain::partner::PartnerType;
use cablepilot_core::domain::quantity::SCALE as QUANTITY_SCALE;
use cablepilot_core::domain::reel::{QualityStatus, ReelStatus};
use cablepilot_core::domain::sales::{ApprovalStatus, DeliveryMode, SalesOrderStatus};
use gpui_kit::component::button::*;
use gpui_kit::component::input::InputState;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_decimal::Decimal;
use std::str::FromStr as _;
use uuid::Uuid;

#[derive(Clone, Copy, PartialEq, Eq)]
enum DeliverKind {
    Cut,
    WholeReel,
    Quantity,
}

/// 交付草稿：选订单行 + 方式 + 盘。
#[derive(Clone)]
struct DeliverDraft {
    line_id: Option<Uuid>,
    kind: DeliverKind,
    reel_id: Option<Uuid>,
    actual: Option<Entity<InputState>>,
    loss: Option<Entity<InputState>>,
    quantity: Option<Entity<InputState>>,
    pending: Option<PendingDelivery>,
}

#[derive(Clone)]
struct PendingDelivery {
    mode: DeliveryMode,
    idempotency_key: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OrderActionKind {
    Cancel,
    Close,
}

#[derive(Clone, Copy)]
struct OrderActionDraft {
    order_id: Uuid,
    kind: OrderActionKind,
}

#[derive(Default)]
pub struct SalesForm {
    customer_id: Option<Uuid>,
    team_id: Option<Entity<InputState>>,
    order_lines: Vec<OrderLineDraft>,
    selected_order: Option<Uuid>,
    /// 附件面板独立选择，避免交付/取消表单清除附件待重试请求。
    attachment_order: Option<Uuid>,
    deliver: Option<DeliverDraft>,
    order_action: Option<OrderActionDraft>,
    action_reason: Option<Entity<InputState>>,
    pub(crate) attachments: crate::views::attachments::AttachmentPanel,
}

struct OrderLineDraft {
    id: Uuid,
    sku_id: Option<Uuid>,
    qty: Option<Entity<InputState>>,
    price: Option<Entity<InputState>>,
}

impl SalesForm {
    fn ensure_action_reason(&mut self, window: &mut Window, cx: &mut Context<CablePilotApp>) {
        if self.action_reason.is_none() {
            self.action_reason = Some(cx.new(|cx| {
                InputState::new(window, cx).placeholder("部分交付后的取消/关闭必须填写原因")
            }));
        }
    }

    fn add_line(&mut self, window: &mut Window, cx: &mut Context<CablePilotApp>) {
        let qty = Some(cx.new(|cx| InputState::new(window, cx).placeholder("数量（米或件）")));
        let price = Some(cx.new(|cx| InputState::new(window, cx).placeholder("单价，如 18")));
        self.order_lines.push(OrderLineDraft {
            id: uuid::Uuid::now_v7(),
            sku_id: None,
            qty,
            price,
        });
    }

    fn ensure_deliver(&mut self, window: &mut Window, cx: &mut Context<CablePilotApp>) {
        if self.deliver.is_some() {
            return;
        }
        let actual = Some(cx.new(|cx| InputState::new(window, cx)));
        let loss = Some(cx.new(|cx| InputState::new(window, cx).default_value("0.3")));
        let quantity = Some(cx.new(|cx| InputState::new(window, cx)));
        self.deliver = Some(DeliverDraft {
            line_id: None,
            kind: DeliverKind::Cut,
            reel_id: None,
            actual,
            loss,
            quantity,
            pending: None,
        });
    }
}

pub fn render(
    app: &mut CablePilotApp,
    window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let wb = app.workbench.as_mut().unwrap();
    wb.sales_form.ensure_action_reason(window, cx);
    if wb.sales_form.team_id.is_none() {
        wb.sales_form.team_id =
            Some(cx.new(|cx| InputState::new(window, cx).placeholder("团队 ID，可留空")));
    }
    wb.sales_form.ensure_deliver(window, cx);
    if wb.sales_form.order_lines.is_empty() {
        wb.sales_form.add_line(window, cx);
    }

    let customers: Vec<cablepilot_core::domain::partner::BusinessPartner> = wb
        .partners
        .iter()
        .filter(|p| {
            matches!(p.partner_type, PartnerType::Customer | PartnerType::Both)
                && p.status.as_code() == "active"
        })
        .cloned()
        .collect();

    // ---- 审批待办：与全部订单列表分开，审批通过后仍需单独确认订单。 ----
    let mut pending_table = div().flex().flex_col().child(order_row(
        ["单号", "客户 / 金额", "日期", "版本", "操作"].map(String::from),
        true,
        None,
    ));
    let mut pending_count = 0usize;
    for (order, lines) in &wb.sales_orders {
        if order.approval_status != ApprovalStatus::Pending {
            continue;
        }
        pending_count += 1;
        let order_id = order.id;
        let version = order.version;
        let customer = wb
            .partners
            .iter()
            .find(|partner| partner.id == order.customer_id)
            .map(|partner| partner.display_name.clone())
            .unwrap_or_default();
        let total: Decimal = lines
            .iter()
            .map(|line| line.ordered_qty.value() * line.unit_price.value())
            .sum();
        let actions = div()
            .flex()
            .flex_row()
            .gap_1()
            .child(approval_button(
                format!("so-approve-{order_id}"),
                "通过",
                false,
                cx,
                move |app, cx| {
                    let wb = app.workbench.as_mut().unwrap();
                    let backend = wb.backend.clone();
                    let result = wb.runtime.block_on(async move {
                        backend.approve_sales_order(order_id, version).await
                    });
                    crate::workbench::finish_action(
                        wb,
                        "销售订单审批通过",
                        result.map(|_| ()),
                        true,
                    );
                    cx.notify();
                },
            ))
            .child(approval_button(
                format!("so-reject-approval-{order_id}"),
                "驳回",
                true,
                cx,
                move |app, cx| {
                    let wb = app.workbench.as_mut().unwrap();
                    let backend = wb.backend.clone();
                    let result = wb.runtime.block_on(async move {
                        backend.reject_sales_order_approval(order_id, version).await
                    });
                    crate::workbench::finish_action(
                        wb,
                        "销售订单审批驳回",
                        result.map(|_| ()),
                        true,
                    );
                    cx.notify();
                },
            ));
        pending_table = pending_table.child(order_row(
            [
                order.document_no.clone(),
                format!("{customer} · {total} 元"),
                order.document_date.clone(),
                format!("v{version}"),
                String::new(),
            ],
            false,
            Some(actions.into_any_element()),
        ));
    }
    if pending_count == 0 {
        pending_table = pending_table.child(
            div()
                .p_2()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("暂无待审批销售订单。"),
        );
    }

    // ---- 订单列表 ----
    let mut order_table = div().flex().flex_col().child(order_row(
        ["单号", "状态", "客户", "日期", "操作"].map(String::from),
        true,
        None,
    ));
    for (order, lines) in &wb.sales_orders {
        let customer = wb
            .partners
            .iter()
            .find(|p| p.id == order.customer_id)
            .map(|p| p.display_name.clone())
            .unwrap_or_default();
        let status_text = match order.status {
            SalesOrderStatus::Draft => "草稿",
            SalesOrderStatus::Confirmed => "已确认",
            SalesOrderStatus::PartiallyAllocated => "部分分配",
            SalesOrderStatus::Allocated => "已分配",
            SalesOrderStatus::PartiallyDelivered => "部分交付",
            SalesOrderStatus::Delivered => "已交付",
            SalesOrderStatus::Closed => "已关闭",
            SalesOrderStatus::Cancelled => "已取消",
        };
        let approval_text = match order.approval_status {
            ApprovalStatus::NotRequired => "",
            ApprovalStatus::Pending => " · 待审批",
            ApprovalStatus::Approved => " · 已审批",
            ApprovalStatus::Rejected => " · 审批驳回",
        };
        let order_id = order.id;
        let version = order.version;
        let has_delivered = lines
            .iter()
            .any(|line| line.delivered_qty.value() > Decimal::ZERO);
        let mut actions = div().flex().flex_row().gap_1();
        actions = actions.child(action_button(
            format!("so-attachments-{order_id}"),
            "附件",
            cx,
            move |app, cx| {
                let wb = app.workbench.as_mut().unwrap();
                if wb.sales_form.attachments.is_blocking()
                    && wb.sales_form.attachment_order != Some(order_id)
                {
                    wb.set_error("附件正在处理或上传结果待确认，暂不能切换销售订单。");
                    cx.notify();
                    return;
                }
                wb.sales_form.attachment_order = Some(order_id);
                cx.notify();
            },
        ));
        if order.status == SalesOrderStatus::Draft
            && !matches!(
                order.approval_status,
                ApprovalStatus::Pending | ApprovalStatus::Rejected
            )
        {
            actions = actions.child(action_button(
                format!("so-confirm-{order_id}"),
                "确认",
                cx,
                move |app, cx| {
                    let wb = app.workbench.as_mut().unwrap();
                    let backend = wb.backend.clone();
                    let result = wb.runtime.block_on(async move {
                        backend.confirm_sales_order(order_id, version).await
                    });
                    crate::workbench::finish_action(wb, "确认销售订单", result.map(|_| ()), true);
                    cx.notify();
                },
            ));
        }
        if can_cancel(order) {
            actions = actions.child(action_button(
                format!("so-cancel-{order_id}"),
                "取消",
                cx,
                move |app, cx| {
                    if has_delivered {
                        open_order_action(app, order_id, OrderActionKind::Cancel, cx);
                        cx.notify();
                        return;
                    }
                    let wb = app.workbench.as_mut().unwrap();
                    let backend = wb.backend.clone();
                    let result = wb.runtime.block_on(async move {
                        backend.cancel_sales_order(order_id, version).await
                    });
                    crate::workbench::finish_action(wb, "取消销售订单", result.map(|_| ()), true);
                    cx.notify();
                },
            ));
        }
        if order.status.is_deliverable() {
            actions = actions.child(action_button(
                format!("so-deliver-{order_id}"),
                "交付",
                cx,
                move |app, cx| {
                    let wb = app.workbench.as_mut().unwrap();
                    wb.sales_form.selected_order = Some(order_id);
                    cx.notify();
                },
            ));
        }
        if order.status.is_deliverable() {
            actions = actions.child(action_button(
                format!("so-close-{order_id}"),
                "关闭",
                cx,
                move |app, cx| {
                    open_order_action(app, order_id, OrderActionKind::Close, cx);
                    cx.notify();
                },
            ));
        }
        let mut line_details = div().flex().flex_col();
        for line in lines {
            let (reserved, fulfilled, released) =
                reservation_summary(&wb.order_reservations, order.id, line.id);
            line_details = line_details.child(
                div()
                    .flex()
                    .flex_row()
                    .gap_4()
                    .px_2()
                    .py_0p5()
                    .border_b_1()
                    .border_color(color(theme::BORDER))
                    .text_color(color(theme::TEXT_SECONDARY))
                    .child(format!(
                        "第{}行 {} · 订购 {} / 已交付 {} {}",
                        line.line_no,
                        line.sku_code_snapshot,
                        line.ordered_qty.value(),
                        line.delivered_qty.value(),
                        line.base_unit_code
                    ))
                    .child(format!(
                        "有效预留 {reserved} · 已核销 {fulfilled} · 已释放 {released}"
                    )),
            );
        }
        order_table = order_table.child(
            div()
                .flex()
                .flex_col()
                .bg(color(theme::SURFACE))
                .child(order_row(
                    [
                        order.document_no.clone(),
                        format!("{status_text}{approval_text} · {} 行", lines.len()),
                        customer,
                        order.document_date.clone(),
                        String::new(),
                    ],
                    false,
                    Some(actions.into_any_element()),
                ))
                .child(line_details),
        );
    }
    if wb.sales_orders.is_empty() {
        order_table = order_table.child(
            div()
                .p_2()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("还没有销售订单。在下面开单：选客户、填明细、确认后交付。"),
        );
    }

    // ---- 取消 / 关闭原因表单 ----
    let order_action_form = render_order_action_form(wb, window, cx);

    let selected_sales_order = wb.sales_form.attachment_order.and_then(|selected_id| {
        wb.sales_orders
            .iter()
            .find(|(order, _)| order.id == selected_id)
            .map(|(order, _)| (order.document_no.clone(), order.id))
    });
    let selected_order_attachments = if let Some((document_no, order_id)) = selected_sales_order {
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(section_title(&format!("销售订单附件 · {document_no}")))
            .child(attachments::render(
                wb,
                cablepilot_core::domain::attachment::AttachmentSourceType::SalesOrder,
                order_id,
                cx,
            ))
            .into_any_element()
    } else {
        div().into_any_element()
    };

    // ---- 建单表单 ----
    let create_form = render_create_form(wb, &customers, window, cx);

    // ---- 交付表单 ----
    let deliver_form = render_deliver_form(wb, cx);

    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(section_title("销售审批待办"))
        .child(pending_table)
        .child(section_title("销售订单"))
        .child(order_table)
        .child(selected_order_attachments)
        .child(order_action_form)
        .child(create_form)
        .child(section_title("交付"))
        .child(deliver_form)
        .into_any_element()
}

fn can_cancel(order: &cablepilot_core::domain::sales::SalesOrder) -> bool {
    matches!(
        order.status,
        SalesOrderStatus::Draft
            | SalesOrderStatus::Confirmed
            | SalesOrderStatus::PartiallyAllocated
            | SalesOrderStatus::Allocated
            | SalesOrderStatus::PartiallyDelivered
    )
}

fn open_order_action(
    app: &mut CablePilotApp,
    order_id: Uuid,
    kind: OrderActionKind,
    _cx: &mut Context<CablePilotApp>,
) {
    let Some(wb) = app.workbench.as_mut() else {
        return;
    };
    if !wb
        .sales_orders
        .iter()
        .any(|(order, _)| order.id == order_id)
    {
        wb.set_error("订单已变化，请刷新后重试");
        return;
    }
    wb.sales_form.order_action = Some(OrderActionDraft { order_id, kind });
}

fn render_order_action_form(
    wb: &mut crate::workbench::Workbench,
    _window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let Some(action) = wb.sales_form.order_action else {
        return div().into_any_element();
    };
    let Some((order, lines)) = wb
        .sales_orders
        .iter()
        .find(|(order, _)| order.id == action.order_id)
        .cloned()
    else {
        return div()
            .text_color(color(theme::WARNING))
            .child("所选订单已变化，请刷新后重试。")
            .into_any_element();
    };
    let has_delivered = lines
        .iter()
        .any(|line| line.delivered_qty.value() > Decimal::ZERO);
    let reason_required = match action.kind {
        OrderActionKind::Cancel => has_delivered,
        OrderActionKind::Close => has_delivered,
    };
    let title = match action.kind {
        OrderActionKind::Cancel => "取消销售订单",
        OrderActionKind::Close => "关闭销售订单",
    };
    let Some(reason_state) = wb.sales_form.action_reason.clone() else {
        return div().into_any_element();
    };
    div()
        .flex()
        .flex_col()
        .gap_2()
        .mt_2()
        .p_2()
        .bg(color(theme::SURFACE))
        .rounded_sm()
        .border_1()
        .border_color(color(theme::ACCENT))
        .child(
            div()
                .font_weight(FontWeight::BOLD)
                .child(format!("{title} {}", order.document_no)),
        )
        .child(field("原因", &reason_state, 320.))
        .child(
            div()
                .text_color(color(theme::TEXT_SECONDARY))
                .child(if reason_required {
                    "该订单已有交付数量，必须填写原因；服务端会释放剩余预留。"
                } else {
                    "可填写原因；服务端会校验当前状态并释放剩余预留。"
                }),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .gap_2()
                .child(
                    Button::new("so-order-action-confirm")
                        .primary()
                        .label(if action.kind == OrderActionKind::Cancel {
                            "确认取消"
                        } else {
                            "确认关闭"
                        })
                        .on_click(cx.listener(move |app, _, window, cx| {
                            let Some(wb) = app.workbench.as_mut() else {
                                return;
                            };
                            let Some(action) = wb.sales_form.order_action else {
                                return;
                            };
                            let reason = text_of(&wb.sales_form.action_reason, cx);
                            if reason_required && reason.trim().is_empty() {
                                wb.set_error("已有交付的订单取消/关闭必须填写原因");
                                cx.notify();
                                return;
                            }
                            let Some((order, lines)) = wb
                                .sales_orders
                                .iter()
                                .find(|(order, _)| order.id == action.order_id)
                                .cloned()
                            else {
                                wb.set_error("订单已变化，请刷新后重试");
                                cx.notify();
                                return;
                            };
                            let backend = wb.backend.clone();
                            let result = match action.kind {
                                OrderActionKind::Cancel => {
                                    if !can_cancel(&order) {
                                        Err(cablepilot_core::AppError::Validation(
                                            "当前订单状态不能取消".into(),
                                        ))
                                    } else {
                                        wb.runtime.block_on(async move {
                                            backend
                                                .cancel_sales_order_with_reason(
                                                    order.id,
                                                    order.version,
                                                    reason,
                                                )
                                                .await
                                        })
                                    }
                                }
                                OrderActionKind::Close => {
                                    if !order.status.is_deliverable() {
                                        Err(cablepilot_core::AppError::Validation(
                                            "当前订单状态不能关闭".into(),
                                        ))
                                    } else {
                                        let delivered = lines
                                            .iter()
                                            .map(|line| line.delivered_qty.value())
                                            .sum::<Decimal>();
                                        if delivered > Decimal::ZERO && reason.trim().is_empty() {
                                            Err(cablepilot_core::AppError::Validation(
                                                "部分交付后关闭订单必须填写原因".into(),
                                            ))
                                        } else {
                                            wb.runtime.block_on(async move {
                                                backend
                                                    .close_sales_order_with_reason(
                                                        order.id,
                                                        order.version,
                                                        reason,
                                                    )
                                                    .await
                                            })
                                        }
                                    }
                                }
                            };
                            crate::workbench::finish_action(wb, title, result.map(|_| ()), true);
                            if wb.error.is_none() {
                                wb.sales_form.order_action = None;
                                if let Some(state) = wb.sales_form.action_reason.as_ref() {
                                    state.update(cx, |state, state_cx| {
                                        state.set_value("", window, state_cx)
                                    });
                                }
                            }
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("so-order-action-cancel")
                        .ghost()
                        .label("取消")
                        .on_click(cx.listener(|app, _, window, cx| {
                            let Some(wb) = app.workbench.as_mut() else {
                                return;
                            };
                            wb.sales_form.order_action = None;
                            if let Some(state) = wb.sales_form.action_reason.as_ref() {
                                state.update(cx, |state, state_cx| {
                                    state.set_value("", window, state_cx)
                                });
                            }
                            cx.notify();
                        })),
                ),
        )
        .into_any_element()
}

fn render_create_form(
    wb: &mut crate::workbench::Workbench,
    customers: &[cablepilot_core::domain::partner::BusinessPartner],
    _window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let mut customer_picker = div().flex().flex_col().gap_1();
    if customers.is_empty() {
        customer_picker = customer_picker.child(
            div()
                .text_color(color(theme::WARNING))
                .child("还没有客户。请先到“客户供应商”新增一个客户。"),
        );
    }
    for customer in customers {
        let customer_id = customer.id;
        let selected = wb.sales_form.customer_id == Some(customer_id);
        customer_picker = customer_picker.child(crate::workbench::picker_row(
            SharedString::from(format!("so-customer-{customer_id}")),
            format!("{} ({})", customer.display_name, customer.partner_code),
            format!(
                "账期 {} 天 · 额度 {}",
                customer.payment_term_days, customer.credit_limit
            ),
            selected,
            cx,
            move |app, _| {
                app.workbench.as_mut().unwrap().sales_form.customer_id = Some(customer_id);
            },
        ));
    }

    let skus: Vec<cablepilot_core::domain::master::Sku> = wb.skus.clone();
    let mut line_rows = div().flex().flex_col().gap_2();
    let line_count = wb.sales_form.order_lines.len();
    for line in wb.sales_form.order_lines.iter_mut() {
        let (Some(qty), Some(price)) = (line.qty.clone(), line.price.clone()) else {
            continue;
        };
        let line_id = line.id;
        let mut sku_buttons = div().flex().flex_row().gap_1().flex_wrap();
        for sku in &skus {
            let sku_id = sku.id;
            let selected = line.sku_id == Some(sku_id);
            sku_buttons = sku_buttons.child(
                Button::new(SharedString::from(format!(
                    "so-line-sku-{}-{sku_id}",
                    line.id
                )))
                .label(sku.code.clone())
                .compact()
                .when(selected, |b| b.primary())
                .when(!selected, |b| b.ghost())
                .on_click(cx.listener(move |app, _, _, cx| {
                    let wb = app.workbench.as_mut().unwrap();
                    if let Some(line) = wb
                        .sales_form
                        .order_lines
                        .iter_mut()
                        .find(|l| l.id == line_id)
                    {
                        line.sku_id = Some(sku_id);
                    }
                    cx.notify();
                })),
            );
        }
        line_rows = line_rows.child(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .p_3()
                .rounded_sm()
                .border_1()
                .border_color(color(theme::BORDER))
                .child(sku_buttons)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap_4()
                        .child(field("数量", &qty, 160.))
                        .child(field("单价（元）", &price, 160.))
                        .when(line_count > 1, |d| {
                            d.child(
                                div().pb_4().child(
                                    Button::new(SharedString::from(format!(
                                        "so-line-remove-{line_id}"
                                    )))
                                    .ghost()
                                    .compact()
                                    .label("删除行")
                                    .on_click(cx.listener(move |app, _, window, cx| {
                                        let wb = app.workbench.as_mut().unwrap();
                                        if let Some(pos) = wb
                                            .sales_form
                                            .order_lines
                                            .iter()
                                            .position(|l| l.id == line_id)
                                        {
                                            let removed = wb.sales_form.order_lines.remove(pos);
                                            for entity in
                                                [removed.qty, removed.price].into_iter().flatten()
                                            {
                                                entity.update(cx, |s, s_cx| {
                                                    s.set_value("", window, s_cx)
                                                });
                                            }
                                        }
                                        cx.notify();
                                    })),
                                ),
                            )
                        }),
                ),
        );
    }

    let team_id = wb.sales_form.team_id.clone().unwrap();
    div()
        .flex()
        .flex_col()
        .gap_2()
        .mt_2()
        .p_2()
        .bg(color(theme::SURFACE))
        .rounded_sm()
        .border_1()
        .border_color(color(theme::BORDER))
        .child(section_title("新建销售订单"))
        .child(section_title("选择客户"))
        .child(customer_picker)
        .child(field("团队 ID", &team_id, 280.))
        .child(section_title("订单明细"))
        .child(line_rows)
        .child(
            Button::new("so-add-line")
                .label("添加明细行")
                .on_click(cx.listener(|app, _, window, cx| {
                    app.workbench
                        .as_mut()
                        .unwrap()
                        .sales_form
                        .add_line(window, cx);
                    cx.notify();
                })),
        )
        .child(
            div().flex().flex_row().gap_2().child(
                Button::new("so-create")
                    .primary()
                    .label("保存销售订单（草稿）")
                    .on_click(cx.listener(|app, _, window, cx| {
                        let wb = app.workbench.as_mut().unwrap();
                        let Some(customer_id) = wb.sales_form.customer_id else {
                            wb.set_error("请先选择客户");
                            cx.notify();
                            return;
                        };
                        let draft: Vec<(Option<uuid::Uuid>, String, String)> = wb
                            .sales_form
                            .order_lines
                            .iter()
                            .map(|line| {
                                (
                                    line.sku_id,
                                    crate::workbench::text_of(&line.qty, cx),
                                    crate::workbench::text_of(&line.price, cx),
                                )
                            })
                            .collect();
                        let mut lines = Vec::new();
                        for (sku_id, qty_text, price_text) in draft {
                            let Some(sku_id) = sku_id else {
                                wb.set_error("每个明细行都要选择商品");
                                cx.notify();
                                return;
                            };
                            let Some(qty) = wb.parse_decimal(&qty_text, "数量") else {
                                cx.notify();
                                return;
                            };
                            let Some(price) = wb.parse_decimal(&price_text, "单价") else {
                                cx.notify();
                                return;
                            };
                            lines.push(crate::backend::CreateSalesOrderLineInput {
                                sku_id,
                                ordered_qty: qty,
                                unit_price: price,
                            });
                        }
                        let input = crate::backend::CreateSalesOrderInput {
                            customer_id,
                            team_id: None,
                            lines,
                            note: None,
                        };
                        let backend = wb.backend.clone();
                        let result = wb
                            .runtime
                            .block_on(async move { backend.create_sales_order(input).await });
                        crate::workbench::finish_action(
                            wb,
                            "保存销售订单",
                            result.map(|_| ()),
                            true,
                        );
                        if wb.error.is_none() {
                            for line in wb.sales_form.order_lines.drain(..) {
                                for entity in [line.qty, line.price].into_iter().flatten() {
                                    entity.update(cx, |s, s_cx| s.set_value("", window, s_cx));
                                }
                            }
                            wb.sales_form.customer_id = None;
                        }
                        cx.notify();
                    })),
            ),
        )
        .into_any_element()
}

fn render_deliver_form(
    wb: &mut crate::workbench::Workbench,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let Some(selected_order_id) = wb.sales_form.selected_order else {
        return div()
            .text_color(color(theme::TEXT_SECONDARY))
            .child("选中一张已确认的销售订单后，在这里逐行交付。")
            .into_any_element();
    };
    let Some((order, lines)) = wb
        .sales_orders
        .iter()
        .find(|(o, _)| o.id == selected_order_id)
        .cloned()
    else {
        return div().into_any_element();
    };

    let deliver = wb.sales_form.deliver.as_mut().unwrap();
    let selected_line = lines
        .iter()
        .find(|line| deliver.line_id == Some(line.id))
        .cloned();
    let selected_sku = selected_line
        .as_ref()
        .and_then(|line| wb.skus.iter().find(|sku| sku.id == line.sku_id))
        .cloned();
    let reel_tracked = selected_sku.as_ref().is_some_and(|sku| sku.reel_tracked);
    let kind = deliver.kind;
    let remaining = selected_line
        .as_ref()
        .map(|line| line.ordered_qty.value() - line.delivered_qty.value())
        .unwrap_or_default();

    // 可交付行。
    let mut line_buttons = div().flex().flex_row().gap_1().flex_wrap();
    for line in &lines {
        let remaining = line.ordered_qty.value() - line.delivered_qty.value();
        if remaining <= Decimal::ZERO {
            continue;
        }
        let label = format!(
            "第{}行 {} 剩{} {}",
            line.line_no, line.sku_code_snapshot, remaining, line.base_unit_code
        );
        let line_id = line.id;
        let selected = deliver.line_id == Some(line_id);
        let mut button = Button::new(SharedString::from(format!("so-dl-{line_id}")))
            .label(label)
            .compact();
        button = if selected {
            button.primary()
        } else {
            button.ghost()
        };
        line_buttons =
            line_buttons.child(button.on_click(cx.listener(move |app, _, window, cx| {
                let wb = app.workbench.as_mut().unwrap();
                if wb
                    .sales_form
                    .deliver
                    .as_ref()
                    .is_some_and(|draft| draft.pending.is_some())
                {
                    wb.set_error("上次交付结果尚未确认，请先刷新并重试交付");
                    cx.notify();
                    return;
                }
                let remaining = wb
                    .sales_orders
                    .iter()
                    .find(|(order, _)| order.id == wb.sales_form.selected_order.unwrap_or_default())
                    .and_then(|(_, lines)| lines.iter().find(|line| line.id == line_id))
                    .map(|line| line.ordered_qty.value() - line.delivered_qty.value())
                    .unwrap_or_default();
                let reel_tracked = wb
                    .sales_orders
                    .iter()
                    .find(|(order, _)| order.id == wb.sales_form.selected_order.unwrap_or_default())
                    .and_then(|(_, lines)| lines.iter().find(|line| line.id == line_id))
                    .and_then(|line| wb.skus.iter().find(|sku| sku.id == line.sku_id))
                    .is_some_and(|sku| sku.reel_tracked);
                if let Some(deliver) = wb.sales_form.deliver.as_mut() {
                    deliver.line_id = Some(line_id);
                    deliver.kind = if reel_tracked {
                        DeliverKind::Cut
                    } else {
                        DeliverKind::Quantity
                    };
                    deliver.reel_id = None;
                    if let Some(actual) = deliver.actual.as_ref() {
                        actual.update(cx, |state, state_cx| {
                            state.set_value(remaining.to_string(), window, state_cx);
                        });
                    }
                    if let Some(quantity) = deliver.quantity.as_ref() {
                        quantity.update(cx, |state, state_cx| {
                            state.set_value(remaining.to_string(), window, state_cx);
                        });
                    }
                }
                cx.notify();
            })));
    }

    // 候选盘只显示当前订单行、当前仓库中已放行的盘号。
    let mut reel_buttons = div().flex().flex_row().gap_1().flex_wrap();
    let issuable_reels: Vec<cablepilot_core::domain::reel::CableReel> =
        wb.reels
            .iter()
            .filter(|r| {
                selected_line.as_ref().is_some_and(|line| {
                    r.sku_id == line.sku_id && r.warehouse_id == order.warehouse_id
                }) && r.quality_status == QualityStatus::Released
                    && (kind != DeliverKind::WholeReel || r.remaining_length.value() <= remaining)
                    && matches!(
                        r.status,
                        ReelStatus::Available | ReelStatus::Reserved | ReelStatus::Picking
                    )
            })
            .cloned()
            .collect();
    for reel in &issuable_reels {
        let reel_id = reel.id;
        let selected = deliver.reel_id == Some(reel_id);
        let mut button = Button::new(SharedString::from(format!("so-reel-{reel_id}")))
            .label(format!(
                "{} 剩{}米 / 可用{}米",
                reel.reel_code,
                reel.remaining_length,
                reel.available_length()
            ))
            .compact();
        button = if selected {
            button.primary()
        } else {
            button.ghost()
        };
        reel_buttons = reel_buttons.child(button.on_click(cx.listener(move |app, _, _, cx| {
            let wb = app.workbench.as_mut().unwrap();
            if let Some(deliver) = wb.sales_form.deliver.as_mut() {
                deliver.reel_id = Some(reel_id);
            }
            cx.notify();
        })));
    }

    let actual_state = deliver.actual.clone();
    let loss_state = deliver.loss.clone();
    let quantity_state = deliver.quantity.clone();

    let mut form = div()
        .flex()
        .flex_col()
        .gap_2()
        .mt_2()
        .p_2()
        .bg(color(theme::SURFACE))
        .rounded_sm()
        .border_1()
        .border_color(color(theme::ACCENT))
        .child(
            div()
                .font_weight(FontWeight::BOLD)
                .child(format!("交付销售订单 {}", order.document_no)),
        )
        .child(
            div()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("1. 选择要交付的订单行"),
        )
        .child(line_buttons)
        .child(
            div()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("2. 选择交付方式"),
        )
        .child(if selected_line.is_none() {
            div()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("请先选择订单行。")
                .into_any_element()
        } else if reel_tracked {
            div()
                .flex()
                .flex_row()
                .gap_2()
                .child(
                    Button::new("so-mode-cut")
                        .label("零切（可分批）")
                        .when(kind == DeliverKind::Cut, |b| b.primary())
                        .when(kind != DeliverKind::Cut, |b| b.ghost())
                        .on_click(cx.listener(|app, _, _, cx| {
                            app.workbench
                                .as_mut()
                                .unwrap()
                                .sales_form
                                .deliver
                                .as_mut()
                                .unwrap()
                                .kind = DeliverKind::Cut;
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("so-mode-whole")
                        .label("整盘出库")
                        .when(kind == DeliverKind::WholeReel, |b| b.primary())
                        .when(kind != DeliverKind::WholeReel, |b| b.ghost())
                        .on_click(cx.listener(|app, _, _, cx| {
                            app.workbench
                                .as_mut()
                                .unwrap()
                                .sales_form
                                .deliver
                                .as_mut()
                                .unwrap()
                                .kind = DeliverKind::WholeReel;
                            cx.notify();
                        })),
                )
                .into_any_element()
        } else {
            div()
                .flex()
                .flex_row()
                .gap_2()
                .child(
                    Button::new("so-mode-quantity")
                        .label("按数量出库")
                        .primary()
                        .on_click(cx.listener(|app, _, _, cx| {
                            app.workbench
                                .as_mut()
                                .unwrap()
                                .sales_form
                                .deliver
                                .as_mut()
                                .unwrap()
                                .kind = DeliverKind::Quantity;
                            cx.notify();
                        })),
                )
                .into_any_element()
        })
        .child(if reel_tracked {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_color(color(theme::TEXT_SECONDARY))
                        .child("3. 选择盘号"),
                )
                .child(reel_buttons)
                .into_any_element()
        } else {
            div()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("非盘号商品从订单仓库按数量扣减库存。")
                .into_any_element()
        });

    if kind == DeliverKind::Cut {
        if let (Some(actual_state), Some(loss_state)) = (actual_state, loss_state) {
            form = form.child(
                div()
                    .flex()
                    .flex_row()
                    .gap_4()
                    .child(field("本次交付（米）", &actual_state, 160.))
                    .child(field("损耗（米）", &loss_state, 160.)),
            );
        }
    } else if kind == DeliverKind::Quantity {
        if let Some(quantity_state) = quantity_state {
            form = form.child(field("本次交付（米或件）", &quantity_state, 200.));
        }
    }

    form = form.child(
        div().flex().flex_row().gap_2().child(
            Button::new("so-deliver-go")
                .primary()
                .danger()
                .label("确认交付并过账")
                .on_click(cx.listener(|app, _, _, cx| {
                    let wb = app.workbench.as_mut().unwrap();
                    let Some(deliver) = wb.sales_form.deliver.as_ref().cloned() else {
                        return;
                    };
                    let (Some(order_id), Some(line_id)) =
                        (wb.sales_form.selected_order, deliver.line_id)
                    else {
                        wb.set_error("请先选择订单和订单行");
                        cx.notify();
                        return;
                    };
                    let (mode, idempotency_key) = if let Some(pending) = deliver.pending.clone() {
                        (pending.mode, pending.idempotency_key)
                    } else {
                        let kind = deliver.kind;
                        let reel_id = deliver.reel_id;
                        let actual_text = crate::workbench::text_of(&deliver.actual, cx);
                        let loss_text = crate::workbench::text_of(&deliver.loss, cx);
                        let quantity_text = crate::workbench::text_of(&deliver.quantity, cx);
                        let Some((_, lines)) =
                            wb.sales_orders.iter().find(|(o, _)| o.id == order_id)
                        else {
                            wb.set_error("订单已变化，请刷新后重试");
                            cx.notify();
                            return;
                        };
                        let Some(line) = lines.iter().find(|line| line.id == line_id) else {
                            wb.set_error("订单行已变化，请刷新后重试");
                            cx.notify();
                            return;
                        };
                        let remaining = line.ordered_qty.value() - line.delivered_qty.value();
                        if remaining <= Decimal::ZERO {
                            wb.set_error("该订单行已完成交付");
                            cx.notify();
                            return;
                        }
                        let mode = match kind {
                            DeliverKind::Cut => {
                                let Some(reel_id) = reel_id else {
                                    wb.set_error("零切需要选择盘号");
                                    cx.notify();
                                    return;
                                };
                                let actual = match parse_delivery_quantity(&actual_text, remaining)
                                {
                                    Ok(actual) => actual,
                                    Err(message) => {
                                        wb.set_error(message);
                                        cx.notify();
                                        return;
                                    }
                                };
                                let loss = match parse_delivery_loss(&loss_text) {
                                    Ok(loss) => loss,
                                    Err(message) => {
                                        wb.set_error(message);
                                        cx.notify();
                                        return;
                                    }
                                };
                                DeliveryMode::Cut {
                                    reel_id,
                                    planned: actual,
                                    actual,
                                    loss,
                                    tolerance: Decimal::from_str("0.5").unwrap_or_default(),
                                }
                            }
                            DeliverKind::WholeReel => {
                                let Some(reel_id) = reel_id else {
                                    wb.set_error("整盘出库需要选择盘号");
                                    cx.notify();
                                    return;
                                };
                                let Some(reel) = wb.reels.iter().find(|reel| reel.id == reel_id)
                                else {
                                    wb.set_error("盘号数据已变化，请刷新后重试");
                                    cx.notify();
                                    return;
                                };
                                if reel.remaining_length.value() > remaining {
                                    wb.set_error(format!(
                                        "整盘剩余长度不能超过订单剩余需求 {remaining}"
                                    ));
                                    cx.notify();
                                    return;
                                }
                                DeliveryMode::WholeReel { reel_id }
                            }
                            DeliverKind::Quantity => {
                                let requested =
                                    match parse_delivery_quantity(&quantity_text, remaining) {
                                        Ok(requested) => requested,
                                        Err(message) => {
                                            wb.set_error(message);
                                            cx.notify();
                                            return;
                                        }
                                    };
                                DeliveryMode::QuantityRequested { requested }
                            }
                        };
                        let idempotency_key = Uuid::now_v7().to_string();
                        if let Some(draft) = wb.sales_form.deliver.as_mut() {
                            draft.pending = Some(PendingDelivery {
                                mode: mode.clone(),
                                idempotency_key: idempotency_key.clone(),
                            });
                        }
                        (mode, idempotency_key)
                    };
                    let input = crate::backend::DeliverLineInput {
                        order_id,
                        line_id,
                        mode,
                        idempotency_key,
                    };
                    let backend = wb.backend.clone();
                    let result = wb
                        .runtime
                        .block_on(async move { backend.deliver_sales_line(input).await });
                    match result {
                        Ok((delivered, amount)) => {
                            crate::workbench::finish_action(
                                wb,
                                &format!("交付完成：交付 {} ，金额 {} 元", delivered, amount),
                                Ok(()),
                                true,
                            );
                            wb.sales_form.deliver = None;
                            wb.sales_form.selected_order = None;
                        }
                        Err(e) => {
                            let rejected = matches!(
                                &e,
                                cablepilot_core::AppError::Validation(_)
                                    | cablepilot_core::AppError::NotFound(_)
                                    | cablepilot_core::AppError::Conflict(_)
                                    | cablepilot_core::AppError::Forbidden(_)
                                    | cablepilot_core::AppError::Domain(_)
                            );
                            if rejected {
                                wb.set_error(format!("交付失败：{e}"));
                                if let Some(draft) = wb.sales_form.deliver.as_mut() {
                                    draft.pending = None;
                                }
                            } else {
                                wb.set_error(format!(
                                    "交付结果尚未确认：{e}。请刷新后重试，将重放原请求。"
                                ));
                            }
                        }
                    }
                    cx.notify();
                })),
        ),
    );

    form.into_any_element()
}

fn parse_delivery_quantity(text: &str, remaining: Decimal) -> Result<Decimal, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("本次交付数量不能为空".into());
    }
    let requested =
        Decimal::from_str(text).map_err(|_| "本次交付数量不是合法的数字".to_string())?;
    if requested <= Decimal::ZERO {
        return Err("本次交付数量必须大于 0".into());
    }
    if requested.normalize().scale() > QUANTITY_SCALE {
        return Err(format!("本次交付数量最多保留 {QUANTITY_SCALE} 位小数"));
    }
    if requested > remaining {
        return Err(format!("本次交付不能超过剩余需求 {remaining}"));
    }
    Ok(requested.normalize())
}

fn parse_delivery_loss(text: &str) -> Result<Decimal, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("损耗不能为空".into());
    }
    let loss = Decimal::from_str(text).map_err(|_| "损耗不是合法的数字".to_string())?;
    if loss < Decimal::ZERO {
        return Err("损耗不能小于 0".into());
    }
    if loss.normalize().scale() > QUANTITY_SCALE {
        return Err(format!("损耗最多保留 {QUANTITY_SCALE} 位小数"));
    }
    Ok(loss.normalize())
}

fn action_button(
    id: String,
    label: &'static str,
    cx: &mut Context<CablePilotApp>,
    on_click: impl Fn(&mut CablePilotApp, &mut Context<CablePilotApp>) + 'static,
) -> Button {
    Button::new(SharedString::from(id))
        .ghost()
        .compact()
        .label(label)
        .on_click(cx.listener(move |app, _, _, cx| {
            on_click(app, cx);
        }))
}

fn approval_button(
    id: String,
    label: &'static str,
    reject: bool,
    cx: &mut Context<CablePilotApp>,
    on_click: impl Fn(&mut CablePilotApp, &mut Context<CablePilotApp>) + 'static,
) -> Button {
    Button::new(SharedString::from(id))
        .ghost()
        .compact()
        .label(label)
        .when(reject, |button| button.danger())
        .on_click(cx.listener(move |app, _, _, cx| {
            on_click(app, cx);
        }))
}

fn order_row(cells: [String; 5], header: bool, actions: Option<AnyElement>) -> AnyElement {
    let mut row = div()
        .flex()
        .flex_row()
        .bg(color(if header {
            theme::BACKGROUND
        } else {
            theme::SURFACE
        }))
        .when(header, |d| d.font_weight(FontWeight::BOLD));
    let [document, status, customer, date, action] = cells;
    for cell in [document, status, customer, date] {
        row = row.child(
            div()
                .flex_1()
                .min_w_0()
                .px_2()
                .py_0p5()
                .border_b_1()
                .border_color(color(theme::BORDER))
                .child(cell),
        );
    }
    row = row.child(
        div()
            .w(px(220.))
            .flex_shrink_0()
            .px_2()
            .py_0p5()
            .border_b_1()
            .border_color(color(theme::BORDER))
            .child(action)
            .children(actions),
    );
    row.into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[::core::prelude::v1::test]
    fn delivery_quantity_validates_partial_and_full_amounts() {
        let remaining = Decimal::new(1000, 1);
        assert_eq!(
            parse_delivery_quantity(" 30.500 ", remaining),
            Ok(Decimal::new(305, 1))
        );
        assert_eq!(
            parse_delivery_quantity("100", remaining),
            Ok(Decimal::new(100, 0))
        );
        assert!(parse_delivery_quantity("", remaining)
            .unwrap_err()
            .contains("不能为空"));
        assert!(parse_delivery_quantity("abc", remaining)
            .unwrap_err()
            .contains("合法的数字"));
        assert!(parse_delivery_quantity("0", remaining)
            .unwrap_err()
            .contains("大于 0"));
        assert!(parse_delivery_quantity("-1", remaining)
            .unwrap_err()
            .contains("大于 0"));
        assert!(parse_delivery_quantity("100.0000001", remaining)
            .unwrap_err()
            .contains("最多保留"));
        assert!(parse_delivery_quantity("100.1", remaining)
            .unwrap_err()
            .contains("剩余需求"));
    }

    #[::core::prelude::v1::test]
    fn delivery_loss_validates_precision_and_sign() {
        assert_eq!(parse_delivery_loss(" 0.300000 "), Ok(Decimal::new(3, 1)));
        assert_eq!(parse_delivery_loss("0"), Ok(Decimal::ZERO));
        assert!(parse_delivery_loss("").unwrap_err().contains("不能为空"));
        assert!(parse_delivery_loss("abc")
            .unwrap_err()
            .contains("合法的数字"));
        assert!(parse_delivery_loss("-0.1").unwrap_err().contains("小于 0"));
        assert!(parse_delivery_loss("0.0000001")
            .unwrap_err()
            .contains("最多保留"));
    }
}
