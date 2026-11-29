//! 采购与销售退货：从真实来源行建单、审批、过账并刷新库存与财务结果。

use crate::app::CablePilotApp;
use crate::backend::{
    CreatePurchaseReturnInput, CreateSalesReturnInput, PendingWrite, PostPurchaseReturnInput,
    PostSalesReturnInput, PurchaseReturnAction, PurchaseReturnActionInput, PurchaseReturnLineInput,
    SalesReturnAction, SalesReturnActionInput, SalesReturnLineInput, UpdatePurchaseReturnInput,
};
use crate::theme::{self, color};
use crate::workbench::{
    clear, field, finish_action, picker_row, section_title, text_of, Tab, Workbench,
};
use cablepilot_core::domain::identity::permission;
use cablepilot_core::domain::partner::PartnerType;
use cablepilot_core::domain::purchase::{
    GoodsReceiptStatus, PurchaseReturn, PurchaseReturnLine, PurchaseReturnStatus,
};
use cablepilot_core::domain::sales::{
    SalesDelivery, SalesDeliveryLine, SalesReturn, SalesReturnLine, SalesReturnStatus,
};
use gpui_kit::component::button::*;
use gpui_kit::component::input::InputState;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::InteractiveElement as _;
use gpui_kit::*;
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReturnKind {
    #[default]
    Purchase,
    Sales,
}

#[derive(Clone, Copy)]
struct EditingReturn {
    id: Uuid,
    version: i64,
    line_id: Uuid,
}

#[derive(Default)]
pub struct ReturnsForm {
    kind: ReturnKind,
    loaded: bool,
    purchase_returns: Vec<(PurchaseReturn, Vec<PurchaseReturnLine>)>,
    sales_returns: Vec<(SalesReturn, Vec<SalesReturnLine>)>,
    deliveries: Vec<(SalesDelivery, Vec<SalesDeliveryLine>)>,
    receipt_line_id: Option<Uuid>,
    delivery_line_id: Option<Uuid>,
    customer_id: Option<Uuid>,
    editing: Option<EditingReturn>,
    quantity: Option<Entity<InputState>>,
    reason: Option<Entity<InputState>>,
    note: Option<Entity<InputState>>,
    pending_purchase_post: PendingWrite<PostPurchaseReturnInput>,
    pending_sales_post: PendingWrite<PostSalesReturnInput>,
}

impl ReturnsForm {
    pub fn ensure(&mut self, window: &mut Window, cx: &mut Context<CablePilotApp>) {
        if self.quantity.is_none() {
            self.quantity =
                Some(cx.new(|cx| {
                    InputState::new(window, cx).placeholder("退货数量（米），必须大于 0")
                }));
        }
        if self.reason.is_none() {
            self.reason =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("退货原因（必填）")));
        }
        if self.note.is_none() {
            self.note = Some(cx.new(|cx| InputState::new(window, cx).placeholder("备注（可选）")));
        }
    }
}

fn reset_form(form: &mut ReturnsForm, window: &mut Window, cx: &mut Context<CablePilotApp>) {
    form.receipt_line_id = None;
    form.delivery_line_id = None;
    form.customer_id = None;
    form.editing = None;
    clear(&mut form.quantity, window, cx);
    clear(&mut form.reason, window, cx);
    clear(&mut form.note, window, cx);
}

pub fn load(wb: &mut Workbench, cx: &mut Context<CablePilotApp>) {
    let backend = wb.backend.clone();
    let can_purchase = wb.access.can(permission::PURCHASE_MANAGE);
    let can_sales = wb.access.can(permission::SALES_MANAGE);
    let result = wb.runtime.block_on(async move {
        let purchase_returns = if can_purchase {
            backend.list_purchase_returns().await?
        } else {
            Vec::new()
        };
        let sales_returns = if can_sales {
            backend.list_sales_returns().await?
        } else {
            Vec::new()
        };
        let deliveries = if can_sales {
            backend.list_sales_deliveries(None).await?
        } else {
            Vec::new()
        };
        Ok::<_, cablepilot_core::AppError>((purchase_returns, sales_returns, deliveries))
    });
    match result {
        Ok((purchase_returns, sales_returns, deliveries)) => {
            wb.returns_form.purchase_returns = purchase_returns;
            wb.returns_form.sales_returns = sales_returns;
            wb.returns_form.deliveries = deliveries;
            wb.returns_form.loaded = true;
        }
        Err(error) => wb.set_error(format!("加载退货数据失败：{error}")),
    }
    cx.notify();
}

pub fn reload(wb: &mut Workbench, cx: &mut Context<CablePilotApp>) {
    wb.refresh();
    if wb.error.is_none() {
        load(wb, cx);
    }
}

fn can_approve(wb: &Workbench) -> bool {
    wb.access.can(permission::ADMIN_MANAGE)
        || (wb.access.can(permission::FINANCE_MANAGE)
            && (wb.access.can(permission::PURCHASE_MANAGE)
                || wb.access.can(permission::SALES_MANAGE)))
}

fn run_purchase_action(
    wb: &mut Workbench,
    id: Uuid,
    version: i64,
    action: PurchaseReturnAction,
    cx: &mut Context<CablePilotApp>,
) {
    let backend = wb.backend.clone();
    let result = wb.runtime.block_on(async move {
        backend
            .apply_purchase_return_action(PurchaseReturnActionInput {
                return_id: id,
                action,
                expected_version: version,
            })
            .await
            .map(|_| ())
    });
    finish_action(wb, "处理采购退货", result, true);
    if wb.error.is_none() {
        reload(wb, cx);
    }
    cx.notify();
}

fn run_sales_action(
    wb: &mut Workbench,
    id: Uuid,
    version: i64,
    action: SalesReturnAction,
    cx: &mut Context<CablePilotApp>,
) {
    let reason = if action == SalesReturnAction::Reject {
        let reason = text_of(&wb.returns_form.reason, cx);
        if reason.trim().is_empty() {
            wb.set_error("拒收销售退货必须填写原因");
            cx.notify();
            return;
        }
        Some(reason)
    } else {
        None
    };
    let backend = wb.backend.clone();
    let result = wb.runtime.block_on(async move {
        backend
            .apply_sales_return_action(SalesReturnActionInput {
                return_id: id,
                action,
                expected_version: version,
                reason,
            })
            .await
            .map(|_| ())
    });
    finish_action(wb, "处理销售退货", result, true);
    if wb.error.is_none() {
        reload(wb, cx);
    }
    cx.notify();
}

fn purchase_reel_id(wb: &Workbench, receipt_line_id: Uuid) -> Result<Option<Uuid>, String> {
    let line = wb
        .goods_receipts
        .iter()
        .flat_map(|(_, lines)| lines)
        .find(|line| line.id == receipt_line_id)
        .ok_or_else(|| "原收货行已变化，请刷新".to_string())?;
    let sku = wb
        .skus
        .iter()
        .find(|sku| sku.id == line.sku_id)
        .ok_or_else(|| "原收货商品不存在".to_string())?;
    if !sku.reel_tracked {
        return Ok(None);
    }
    wb.reels
        .iter()
        .find(|reel| reel.reel_code == line.reel_code && reel.sku_id == line.sku_id)
        .map(|reel| Some(reel.id))
        .ok_or_else(|| format!("原盘号 {} 已不存在，不能退货", line.reel_code))
}

fn submit_form(wb: &mut Workbench, window: &mut Window, cx: &mut Context<CablePilotApp>) {
    let kind = wb.returns_form.kind;
    let editing = wb.returns_form.editing;
    let quantity = text_of(&wb.returns_form.quantity, cx);
    let reason = text_of(&wb.returns_form.reason, cx);
    let note = text_of(&wb.returns_form.note, cx);
    let note = (!note.trim().is_empty()).then_some(note);
    let Some(quantity) = wb.parse_decimal(&quantity, "退货数量") else {
        cx.notify();
        return;
    };
    if reason.trim().is_empty() {
        wb.set_error("退货原因不能为空");
        cx.notify();
        return;
    }
    let backend = wb.backend.clone();
    let warehouse_id = wb.warehouse.id;
    let result = match kind {
        ReturnKind::Purchase => {
            let Some(source_id) = wb.returns_form.receipt_line_id else {
                wb.set_error("请选择已过账且已放行的原收货行");
                cx.notify();
                return;
            };
            let reel_id = match purchase_reel_id(wb, source_id) {
                Ok(reel_id) => reel_id,
                Err(error) => {
                    wb.set_error(error);
                    cx.notify();
                    return;
                }
            };
            let lines = if let Some(editing) = editing {
                let Some((_, existing_lines)) = wb
                    .returns_form
                    .purchase_returns
                    .iter()
                    .find(|(document, _)| document.id == editing.id)
                else {
                    wb.set_error("原退货草稿已变化，请刷新后重试");
                    cx.notify();
                    return;
                };
                let Some(position) = existing_lines
                    .iter()
                    .position(|line| line.id == editing.line_id)
                else {
                    wb.set_error("原退货行已变化，请刷新后重试");
                    cx.notify();
                    return;
                };
                let mut lines: Vec<PurchaseReturnLineInput> = existing_lines
                    .iter()
                    .map(|line| PurchaseReturnLineInput {
                        receipt_line_id: line.receipt_line_id,
                        reel_id: line.reel_id,
                        return_qty: line.return_qty.value(),
                        reason: line.reason.clone(),
                    })
                    .collect();
                lines[position] = PurchaseReturnLineInput {
                    receipt_line_id: source_id,
                    reel_id,
                    return_qty: quantity,
                    reason,
                };
                lines
            } else {
                vec![PurchaseReturnLineInput {
                    receipt_line_id: source_id,
                    reel_id,
                    return_qty: quantity,
                    reason,
                }]
            };
            wb.runtime.block_on(async move {
                if let Some(editing) = editing {
                    backend
                        .update_purchase_return(UpdatePurchaseReturnInput {
                            return_id: editing.id,
                            lines,
                            note,
                            expected_version: editing.version,
                        })
                        .await
                } else {
                    backend
                        .create_purchase_return(CreatePurchaseReturnInput {
                            warehouse_id,
                            lines,
                            note,
                        })
                        .await
                }
                .map(|_| ())
            })
        }
        ReturnKind::Sales => {
            let Some(customer_id) = wb.returns_form.customer_id else {
                wb.set_error("请选择退货客户");
                cx.notify();
                return;
            };
            let Some(source_id) = wb.returns_form.delivery_line_id else {
                wb.set_error("请选择原交付行");
                cx.notify();
                return;
            };
            let lines = vec![SalesReturnLineInput {
                delivery_line_id: source_id,
                return_qty: quantity,
                reason,
            }];
            wb.runtime.block_on(async move {
                if editing.is_some() {
                    return Err(cablepilot_core::AppError::Validation(
                        "销售退货草稿不可编辑，请取消后重新建单".into(),
                    ));
                }
                backend
                    .create_sales_return(CreateSalesReturnInput {
                        customer_id,
                        warehouse_id,
                        lines,
                        note,
                    })
                    .await
                    .map(|_| ())
            })
        }
    };
    finish_action(wb, "保存退货草稿", result, true);
    if wb.error.is_none() {
        reset_form(&mut wb.returns_form, window, cx);
        reload(wb, cx);
    }
    cx.notify();
}

pub fn render(
    app: &mut CablePilotApp,
    window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let Some(wb) = app.workbench.as_mut() else {
        return div().into_any_element();
    };
    wb.returns_form.ensure(window, cx);
    if !wb.returns_form.loaded {
        load(wb, cx);
    }
    render_loaded(wb, window, cx)
}

fn render_loaded(
    wb: &mut Workbench,
    window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let kind = wb.returns_form.kind;
    let purchase_returns = wb.returns_form.purchase_returns.clone();
    let sales_returns = wb.returns_form.sales_returns.clone();
    let can_save =
        wb.access.can(permission::PURCHASE_MANAGE) || wb.access.can(permission::SALES_MANAGE);

    div()
        .id("returns-workspace")
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_2()
        .pb_4()
        .text_size(px(13.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .child(div().flex_1().child(section_title("退货管理")))
                .child(
                    Button::new("returns-refresh")
                        .label("刷新")
                        .icon(gpui_kit::assets::IconName::RefreshCw)
                        .ghost()
                        .compact()
                        .on_click(cx.listener(|app, _, _, cx| {
                            let Some(wb) = app.workbench.as_mut() else {
                                return;
                            };
                            reload(wb, cx);
                        })),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .child(kind_button(
                    "returns-kind-purchase",
                    "采购退货",
                    kind == ReturnKind::Purchase,
                    cx,
                    |app, window, cx| {
                        let Some(wb) = app.workbench.as_mut() else {
                            return;
                        };
                        wb.returns_form.kind = ReturnKind::Purchase;
                        reset_form(&mut wb.returns_form, window, cx);
                    },
                ))
                .child(kind_button(
                    "returns-kind-sales",
                    "销售退货",
                    kind == ReturnKind::Sales,
                    cx,
                    |app, window, cx| {
                        let Some(wb) = app.workbench.as_mut() else {
                            return;
                        };
                        wb.returns_form.kind = ReturnKind::Sales;
                        reset_form(&mut wb.returns_form, window, cx);
                    },
                ))
                .child(
                    div()
                        .flex_1()
                        .text_xs()
                        .text_color(color(theme::TEXT_SECONDARY))
                        .child("采购退货冲减库存与原应付；销售退货恢复原成本并进入待检，同时形成应收贷项。金额由原单据快照计算。"),
                ),
        )
        .child(render_form(wb, window, cx, can_save))
        .child(if kind == ReturnKind::Purchase {
            render_purchase_returns(wb, &purchase_returns, cx)
        } else {
            render_sales_returns(wb, &sales_returns, cx)
        })
        .into_any_element()
}

fn render_form(
    wb: &mut Workbench,
    _window: &mut Window,
    cx: &mut Context<CablePilotApp>,
    can_save: bool,
) -> AnyElement {
    let kind = wb.returns_form.kind;
    let editing = wb.returns_form.editing;
    let quantity = wb.returns_form.quantity.clone().unwrap();
    let reason = wb.returns_form.reason.clone().unwrap();
    let note = wb.returns_form.note.clone().unwrap();
    let receipts = wb.goods_receipts.clone();
    let reels = wb.reels.clone();
    let skus = wb.skus.clone();
    let partners = wb.partners.clone();
    let deliveries = wb.returns_form.deliveries.clone();
    let save_button = Button::new("returns-save")
        .label(if editing.is_some() {
            "保存草稿修改"
        } else {
            "创建退货草稿"
        })
        .primary()
        .compact()
        .w(px(176.))
        .on_click(cx.listener(move |app, _, window, cx| {
            let Some(wb) = app.workbench.as_mut() else {
                return;
            };
            if !can_save {
                wb.set_error("没有退货管理权限");
                cx.notify();
                return;
            }
            submit_form(wb, window, cx);
        }));
    let mut content = div()
        .flex()
        .flex_col()
        .gap_2()
        .p_2()
        .border_1()
        .border_color(color(theme::BORDER))
        .rounded_sm()
        .bg(color(theme::SURFACE))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .child(div().flex_1().child(section_title(if editing.is_some() {
                    "编辑采购退货草稿"
                } else if kind == ReturnKind::Purchase {
                    "新建采购退货"
                } else {
                    "新建销售退货"
                })))
                .child(save_button),
        );

    if kind == ReturnKind::Sales {
        let customers = partners
            .iter()
            .filter(|partner| {
                matches!(
                    partner.partner_type,
                    PartnerType::Customer | PartnerType::Both
                ) && partner.status.as_code() == "active"
            })
            .collect::<Vec<_>>();
        content = content
            .child(
                div()
                    .text_size(px(12.))
                    .font_weight(FontWeight::MEDIUM)
                    .child("退货客户"),
            )
            .child(
                div()
                    .id("returns-customer-source")
                    .min_h(px(40.))
                    .max_h(px(144.))
                    .overflow_y_scroll()
                    .border_1()
                    .border_color(color(theme::BORDER))
                    .rounded_sm()
                    .bg(color(theme::BACKGROUND))
                    .when(customers.is_empty(), |this| {
                        this.p_2().child(empty_hint(
                            "暂无可用客户。请先在「客户与供应商」新建并启用客户。",
                            Some(("去客户资料", "returns-goto-partners", Tab::Partners)),
                            cx,
                        ))
                    })
                    .children(customers.iter().map(|partner| {
                        let id = partner.id;
                        picker_row(
                            format!("returns-customer-{id}"),
                            partner.display_name.clone(),
                            partner.partner_code.clone(),
                            wb.returns_form.customer_id == Some(id),
                            cx,
                            move |app, _| {
                                let Some(wb) = app.workbench.as_mut() else {
                                    return;
                                };
                                wb.returns_form.customer_id = Some(id);
                                wb.returns_form.delivery_line_id = None;
                            },
                        )
                    })),
            );

        let delivery_lines = deliveries
            .iter()
            .flat_map(|(delivery, lines)| lines.iter().map(move |line| (delivery, line)))
            .filter(|(delivery, line)| {
                wb.returns_form.customer_id == Some(delivery.customer_id)
                    && line.remaining_returnable() > rust_decimal::Decimal::ZERO
            })
            .collect::<Vec<_>>();
        let delivery_empty = if wb.returns_form.customer_id.is_none() {
            empty_hint("请先选择退货客户，再选择原交付行。", None, cx)
        } else {
            empty_hint(
                "该客户暂无可退的已过账发货行。请先在「销售管理」完成发货过账。",
                Some(("去销售管理", "returns-goto-sales", Tab::Sales)),
                cx,
            )
        };
        content = content
            .child(
                div()
                    .text_size(px(12.))
                    .font_weight(FontWeight::MEDIUM)
                    .child("原交付行（显示剩余可退数量）"),
            )
            .child(
                div()
                    .id("returns-delivery-source")
                    .min_h(px(40.))
                    .max_h(px(168.))
                    .overflow_y_scroll()
                    .border_1()
                    .border_color(color(theme::BORDER))
                    .rounded_sm()
                    .bg(color(theme::BACKGROUND))
                    .when(delivery_lines.is_empty(), |this| {
                        this.p_2().child(delivery_empty)
                    })
                    .children(delivery_lines.into_iter().map(|(delivery, line)| {
                        let id = line.id;
                        picker_row(
                            format!("returns-delivery-{id}"),
                            format!("{} · 行 {}", delivery.document_no, line.line_no),
                            format!(
                                "已交 {} · 已退 {} · 可退 {}",
                                line.delivered_qty,
                                line.returned_qty,
                                line.remaining_returnable()
                            ),
                            wb.returns_form.delivery_line_id == Some(id),
                            cx,
                            move |app, _| {
                                let Some(wb) = app.workbench.as_mut() else {
                                    return;
                                };
                                wb.returns_form.delivery_line_id = Some(id);
                            },
                        )
                    })),
            );
    } else {
        let receipt_lines = receipts
            .iter()
            .filter(|(receipt, _)| receipt.status == GoodsReceiptStatus::Posted)
            .flat_map(|(receipt, lines)| {
                lines
                    .iter()
                    .map(move |line| (receipt.document_no.clone(), line))
            })
            .filter(|(_, line)| line.quality_status.as_code() == "released")
            .collect::<Vec<_>>();
        content = content
            .child(
                div()
                    .text_size(px(12.))
                    .font_weight(FontWeight::MEDIUM)
                    .child("原收货行（仅已过账且质量放行）"),
            )
            .child(
                div()
                    .id("returns-receipt-source")
                    .min_h(px(40.))
                    .max_h(px(168.))
                    .overflow_y_scroll()
                    .border_1()
                    .border_color(color(theme::BORDER))
                    .rounded_sm()
                    .bg(color(theme::BACKGROUND))
                    .when(receipt_lines.is_empty(), |this| {
                        this.p_2().child(empty_hint(
                            "暂无可退货的已放行收货行。请先在「采购入库」完成收货、过账和质量放行。",
                            Some((
                                "去采购入库",
                                "returns-goto-receive",
                                Tab::Receive,
                            )),
                            cx,
                        ))
                    })
                    .children(receipt_lines.into_iter().map(|(receipt_no, line)| {
                        let id = line.id;
                        let reel = reels
                            .iter()
                            .find(|reel| reel.reel_code == line.reel_code)
                            .map(|reel| reel.id);
                        let sku_name = skus
                            .iter()
                            .find(|sku| sku.id == line.sku_id)
                            .map(|sku| sku.name.clone())
                            .unwrap_or_default();
                        let reel_code = line.reel_code.clone();
                        picker_row(
                            format!("returns-receipt-{id}"),
                            format!("{} · 行 {} · {}", receipt_no, line.line_no, reel_code),
                            format!(
                                "{} · 原收 {} · 成本 {}",
                                sku_name, line.received_length, line.cost_value
                            ),
                            wb.returns_form.receipt_line_id == Some(id),
                            cx,
                            move |app, _| {
                                let Some(wb) = app.workbench.as_mut() else {
                                    return;
                                };
                                wb.returns_form.receipt_line_id = Some(id);
                                if reel.is_none() {
                                    wb.set_error(format!("原盘号 {} 已不存在", reel_code));
                                }
                            },
                        )
                    })),
            );
    }

    content = content
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap_3()
                .child(field("退货数量", &quantity, 180.))
                .child(field("退货原因", &reason, 300.)),
        )
        .child(field("备注", &note, 480.));
    content.into_any_element()
}

fn render_purchase_returns(
    wb: &mut Workbench,
    returns: &[(PurchaseReturn, Vec<PurchaseReturnLine>)],
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let mut table = div()
        .flex()
        .flex_col()
        .border_1()
        .border_color(color(theme::BORDER))
        .rounded_sm()
        .overflow_hidden()
        .bg(color(theme::SURFACE))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .px_2()
                .py_1()
                .border_b_1()
                .border_color(color(theme::BORDER))
                .child(
                    div()
                        .flex_1()
                        .font_weight(FontWeight::BOLD)
                        .child("采购退货单"),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(color(theme::TEXT_SECONDARY))
                        .child(format!("{} 单", returns.len())),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .bg(color(theme::BACKGROUND))
                .text_color(color(theme::TEXT_SECONDARY))
                .text_xs()
                .border_b_1()
                .border_color(color(theme::BORDER))
                .child(div().w(px(210.)).px_2().py_1().child("单号 / 状态"))
                .child(div().w(px(170.)).px_2().py_1().child("退货金额"))
                .child(div().flex_1().px_2().py_1().child("操作")),
        );
    for (document, lines) in returns {
        let id = document.id;
        let version = document.version;
        let status = document.status;
        let amount: rust_decimal::Decimal = lines.iter().map(|line| line.cost_value.value()).sum();
        let mut actions = div().flex().flex_row().flex_wrap().gap_1();
        if status == PurchaseReturnStatus::Draft && wb.access.can(permission::PURCHASE_MANAGE) {
            let edit_line = lines.first().cloned();
            let edit_source_id = edit_line.as_ref().map(|line| line.receipt_line_id);
            let edit_quantity = edit_line.as_ref().map(|line| line.return_qty.to_string());
            let edit_reason = edit_line.as_ref().map(|line| line.reason.clone());
            let edit_note = document.note.clone().unwrap_or_default();
            actions =
                actions
                    .child(action_button(
                        format!("pr-submit-{id}"),
                        "提交审批",
                        cx,
                        move |app, cx| {
                            let Some(wb) = app.workbench.as_mut() else {
                                return;
                            };
                            run_purchase_action(wb, id, version, PurchaseReturnAction::Submit, cx);
                        },
                    ))
                    .child(action_button(
                        format!("pr-cancel-{id}"),
                        "取消",
                        cx,
                        move |app, cx| {
                            let Some(wb) = app.workbench.as_mut() else {
                                return;
                            };
                            run_purchase_action(wb, id, version, PurchaseReturnAction::Cancel, cx);
                        },
                    ))
                    .child(action_button_with_window(
                        format!("pr-edit-{id}"),
                        "编辑",
                        cx,
                        move |app, window, cx| {
                            let Some(wb) = app.workbench.as_mut() else {
                                return;
                            };
                            let (Some(source_id), Some(edit_quantity), Some(edit_reason)) =
                                (edit_source_id, edit_quantity.as_ref(), edit_reason.as_ref())
                            else {
                                wb.set_error("退货单没有可编辑行");
                                cx.notify();
                                return;
                            };
                            wb.returns_form.kind = ReturnKind::Purchase;
                            wb.returns_form.editing = Some(EditingReturn {
                                id,
                                version,
                                line_id: edit_line.as_ref().unwrap().id,
                            });
                            wb.returns_form.receipt_line_id = Some(source_id);
                            wb.returns_form.quantity.as_ref().unwrap().update(
                                cx,
                                |state, state_cx| {
                                    state.set_value(edit_quantity.clone(), window, state_cx);
                                },
                            );
                            wb.returns_form.reason.as_ref().unwrap().update(
                                cx,
                                |state, state_cx| {
                                    state.set_value(edit_reason.clone(), window, state_cx);
                                },
                            );
                            wb.returns_form
                                .note
                                .as_ref()
                                .unwrap()
                                .update(cx, |state, state_cx| {
                                    state.set_value(edit_note.clone(), window, state_cx);
                                });
                            cx.notify();
                        },
                    ));
        }
        if status == PurchaseReturnStatus::Draft && can_approve(wb) {
            actions = actions.child(action_button(
                format!("pr-approve-{id}"),
                "批准",
                cx,
                move |app, cx| {
                    let Some(wb) = app.workbench.as_mut() else {
                        return;
                    };
                    run_purchase_action(wb, id, version, PurchaseReturnAction::Approve, cx);
                },
            ));
        }
        if status == PurchaseReturnStatus::Approved && can_approve(wb) {
            actions = actions.child(action_button(
                format!("pr-post-{id}"),
                "过账",
                cx,
                move |app, cx| {
                    let Some(wb) = app.workbench.as_mut() else {
                        return;
                    };
                    let mut input = PostPurchaseReturnInput {
                        return_id: id,
                        expected_version: version,
                        idempotency_key: String::new(),
                    };
                    input = wb.returns_form.pending_purchase_post.prepare(input);
                    let backend = wb.backend.clone();
                    let result = wb.runtime.block_on(async move {
                        backend
                            .post_purchase_return(input)
                            .await
                            .map(|result| result.total_amount)
                    });
                    let amount = result.as_ref().ok().copied();
                    finish_action(wb, "过账采购退货", result.map(|_| ()), true);
                    if wb.error.is_none() {
                        wb.set_notice(format!(
                            "采购退货已过账，应付贷项 {} 元",
                            amount.unwrap_or_default()
                        ));
                        wb.returns_form.pending_purchase_post.clear();
                        reload(wb, cx);
                    }
                    cx.notify();
                },
            ));
        }
        table = table.child(
            div()
                .flex()
                .flex_row()
                .border_b_1()
                .border_color(color(theme::BORDER))
                .child(div().w(px(210.)).px_2().py_1().child(format!(
                    "{} · {} · v{}",
                    document.document_no,
                    purchase_status_label(status),
                    version
                )))
                .child(
                    div()
                        .w(px(170.))
                        .px_2()
                        .py_1()
                        .child(format!("{amount} 元 · {} 行", lines.len())),
                )
                .child(div().flex_1().px_2().py_1().child(actions)),
        );
    }
    if returns.is_empty() {
        table = table.child(
            div()
                .px_3()
                .py_4()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("暂无采购退货单。选择上方原收货行后可创建草稿。"),
        );
    }
    table.into_any_element()
}

fn render_sales_returns(
    wb: &mut Workbench,
    returns: &[(SalesReturn, Vec<SalesReturnLine>)],
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let mut table = div()
        .flex()
        .flex_col()
        .border_1()
        .border_color(color(theme::BORDER))
        .rounded_sm()
        .overflow_hidden()
        .bg(color(theme::SURFACE))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .px_2()
                .py_1()
                .border_b_1()
                .border_color(color(theme::BORDER))
                .child(
                    div()
                        .flex_1()
                        .font_weight(FontWeight::BOLD)
                        .child("销售退货单"),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(color(theme::TEXT_SECONDARY))
                        .child(format!("{} 单", returns.len())),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .bg(color(theme::BACKGROUND))
                .text_color(color(theme::TEXT_SECONDARY))
                .text_xs()
                .border_b_1()
                .border_color(color(theme::BORDER))
                .child(div().w(px(210.)).px_2().py_1().child("单号 / 状态"))
                .child(div().w(px(170.)).px_2().py_1().child("应收贷项"))
                .child(div().flex_1().px_2().py_1().child("操作")),
        );
    for (document, lines) in returns {
        let id = document.id;
        let version = document.version;
        let status = document.status;
        let amount: rust_decimal::Decimal =
            lines.iter().map(|line| line.credit_amount.value()).sum();
        let mut actions = div().flex().flex_row().flex_wrap().gap_1();
        if matches!(
            status,
            SalesReturnStatus::Draft | SalesReturnStatus::Approved
        ) {
            if status == SalesReturnStatus::Draft {
                actions = actions.child(action_button(
                    format!("sr-cancel-{id}"),
                    "取消",
                    cx,
                    move |app, cx| {
                        let Some(wb) = app.workbench.as_mut() else {
                            return;
                        };
                        run_sales_action(wb, id, version, SalesReturnAction::Cancel, cx);
                    },
                ));
            }
            if can_approve(wb) {
                actions = actions
                    .child(action_button(
                        format!("sr-reject-{id}"),
                        "拒收",
                        cx,
                        move |app, cx| {
                            let Some(wb) = app.workbench.as_mut() else {
                                return;
                            };
                            run_sales_action(wb, id, version, SalesReturnAction::Reject, cx);
                        },
                    ))
                    .child(action_button(
                        format!("sr-approve-{id}"),
                        "批准",
                        cx,
                        move |app, cx| {
                            let Some(wb) = app.workbench.as_mut() else {
                                return;
                            };
                            run_sales_action(wb, id, version, SalesReturnAction::Approve, cx);
                        },
                    ));
            }
        }
        if status == SalesReturnStatus::Approved && can_approve(wb) {
            actions = actions.child(action_button(
                format!("sr-post-{id}"),
                "过账入待检",
                cx,
                move |app, cx| {
                    let Some(wb) = app.workbench.as_mut() else {
                        return;
                    };
                    let mut input = PostSalesReturnInput {
                        return_id: id,
                        expected_version: version,
                        idempotency_key: String::new(),
                    };
                    input = wb.returns_form.pending_sales_post.prepare(input);
                    let backend = wb.backend.clone();
                    let result = wb.runtime.block_on(async move {
                        backend.post_sales_return(input).await.map(|_| ())
                    });
                    finish_action(wb, "过账销售退货", result, true);
                    if wb.error.is_none() {
                        wb.returns_form.pending_sales_post.clear();
                        reload(wb, cx);
                    }
                    cx.notify();
                },
            ));
        }
        let returned_reels = lines
            .iter()
            .filter_map(|line| line.returned_reel_id)
            .collect::<Vec<_>>();
        let returned_reels_text = if returned_reels.is_empty() {
            "尚未生成".to_string()
        } else {
            returned_reels
                .iter()
                .filter_map(|id| {
                    wb.reels
                        .iter()
                        .find(|reel| reel.id == *id)
                        .map(|reel| reel.reel_code.clone())
                })
                .collect::<Vec<_>>()
                .join(", ")
        };
        let returned_reels_text = if returned_reels_text.is_empty() {
            "盘号信息未加载".to_string()
        } else {
            returned_reels_text
        };
        table = table.child(
            div()
                .flex()
                .flex_col()
                .border_b_1()
                .border_color(color(theme::BORDER))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .child(div().w(px(210.)).px_2().py_1().child(format!(
                            "{} · {} · v{}",
                            document.document_no,
                            sales_status_label(status),
                            version
                        )))
                        .child(
                            div()
                                .w(px(170.))
                                .px_2()
                                .py_1()
                                .child(format!("{amount} 元 · {} 行", lines.len())),
                        )
                        .child(div().flex_1().px_2().py_1().child(actions)),
                )
                .child(
                    div()
                        .px_2()
                        .pb_1()
                        .text_color(color(theme::TEXT_SECONDARY))
                        .child(format!("待检子盘：{returned_reels_text}")),
                ),
        );
    }
    if returns.is_empty() {
        table = table.child(
            div()
                .px_3()
                .py_4()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("暂无销售退货单。选择客户与原交付行后可创建草稿。"),
        );
    }
    table.into_any_element()
}

fn purchase_status_label(status: PurchaseReturnStatus) -> &'static str {
    match status {
        PurchaseReturnStatus::Draft => "草稿",
        PurchaseReturnStatus::Approved => "已批准",
        PurchaseReturnStatus::Posted => "已过账",
        PurchaseReturnStatus::Cancelled => "已取消",
    }
}

fn sales_status_label(status: SalesReturnStatus) -> &'static str {
    match status {
        SalesReturnStatus::Draft => "草稿",
        SalesReturnStatus::Approved => "已批准",
        SalesReturnStatus::Posted => "已入待检",
        SalesReturnStatus::Released => "已放行",
        SalesReturnStatus::Restocked => "已回库",
        SalesReturnStatus::Rejected => "已拒收",
        SalesReturnStatus::Scrapped => "已报废",
        SalesReturnStatus::ReturnedToCustomer => "已退回客户",
        SalesReturnStatus::Cancelled => "已取消",
    }
}

fn empty_hint(
    message: &'static str,
    action: Option<(&'static str, &'static str, Tab)>,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let mut row = div().flex().flex_row().items_center().gap_2().child(
        div()
            .flex_1()
            .text_xs()
            .text_color(color(theme::TEXT_SECONDARY))
            .child(message),
    );
    if let Some((label, id, tab)) = action {
        row = row.child(
            Button::new(id)
                .label(label)
                .ghost()
                .compact()
                .on_click(cx.listener(move |app, _, _, cx| {
                    app.open_tab(tab);
                    cx.notify();
                })),
        );
    }
    row.into_any_element()
}

fn kind_button(
    id: &'static str,
    label: &'static str,
    selected: bool,
    cx: &mut Context<CablePilotApp>,
    on_click: impl Fn(&mut CablePilotApp, &mut Window, &mut Context<CablePilotApp>) + 'static,
) -> impl IntoElement {
    let mut button = Button::new(id).label(label).compact();
    button = if selected {
        button.primary()
    } else {
        button.ghost()
    };
    button.on_click(cx.listener(move |app, _, window, cx| on_click(app, window, cx)))
}

fn action_button(
    id: String,
    label: &'static str,
    cx: &mut Context<CablePilotApp>,
    on_click: impl Fn(&mut CablePilotApp, &mut Context<CablePilotApp>) + 'static,
) -> impl IntoElement {
    Button::new(id)
        .label(label)
        .compact()
        .ghost()
        .on_click(cx.listener(move |app, _, _, cx| on_click(app, cx)))
}

fn action_button_with_window(
    id: String,
    label: &'static str,
    cx: &mut Context<CablePilotApp>,
    on_click: impl Fn(&mut CablePilotApp, &mut Window, &mut Context<CablePilotApp>) + 'static,
) -> impl IntoElement {
    Button::new(id)
        .label(label)
        .compact()
        .ghost()
        .on_click(cx.listener(move |app, _, window, cx| on_click(app, window, cx)))
}
