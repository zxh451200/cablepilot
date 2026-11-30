//! 采购管理页：采购订单（建单 → 确认/取消）+ 收货单（建单 → 过账）（规格 3.6、23.1、23.2）。
//!
//! 面向盘号管理商品：订单行 = 盘数 × 每盘预计长度 × 每盘成本；
//! 收货行 = 一盘（盘号、实际长度、成本、质检状态），过账时逐盘入库并形成应付。

use crate::app::CablePilotApp;
use crate::theme::{self, color};
use crate::views::attachments;
use crate::workbench::{field, section_title};
use cablepilot_core::domain::partner::PartnerType;
use cablepilot_core::domain::purchase::{GoodsReceiptStatus, PurchaseOrderStatus};
use cablepilot_core::domain::reel::QualityStatus;
use gpui_kit::component::button::*;
use gpui_kit::component::input::InputState;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use uuid::Uuid;

/// 收货输入行（草稿，界面里编辑）。
struct ReceiptDraftLine {
    id: Uuid,
    po_line_id: Option<Uuid>,
    sku_id: Option<Uuid>,
    reel_code: Option<Entity<InputState>>,
    length: Option<Entity<InputState>>,
    cost: Option<Entity<InputState>>,
}

#[derive(Default)]
pub struct PurchaseForm {
    /// 建单行：商品 / 盘数 / 每盘长度 / 每盘成本。
    order_lines: Vec<OrderDraftLine>,
    /// 建单选中的供应商。
    supplier_id: Option<Uuid>,
    /// 选中的订单（建收货单用）。
    selected_order: Option<Uuid>,
    /// 附件面板独立选择，避免收货表单清除附件待重试请求。
    attachment_order: Option<Uuid>,
    pub(crate) attachment_receipt: Option<Uuid>,
    /// 收货草稿行。
    receipt_lines: Vec<ReceiptDraftLine>,
    pub(crate) attachments: crate::views::attachments::AttachmentPanel,
    pub(crate) receipt_attachments: crate::views::attachments::AttachmentPanel,
}

struct OrderDraftLine {
    id: Uuid,
    sku_id: Option<Uuid>,
    reel_count: Option<Entity<InputState>>,
    length: Option<Entity<InputState>>,
    cost: Option<Entity<InputState>>,
}

impl PurchaseForm {
    pub fn ensure(&mut self, window: &mut Window, cx: &mut Context<CablePilotApp>) {
        if self.order_lines.is_empty() {
            self.add_order_line(window, cx);
        }
    }

    fn add_order_line(&mut self, window: &mut Window, cx: &mut Context<CablePilotApp>) {
        let reel_count = Some(cx.new(|cx| InputState::new(window, cx).default_value("1")));
        let length = Some(cx.new(|cx| InputState::new(window, cx).placeholder("每盘长度，如 300")));
        let cost = Some(cx.new(|cx| InputState::new(window, cx).placeholder("每盘成本，如 3600")));
        self.order_lines.push(OrderDraftLine {
            id: uuid::Uuid::now_v7(),
            sku_id: None,
            reel_count,
            length,
            cost,
        });
    }

    fn ensure_receipt_lines(&mut self, window: &mut Window, cx: &mut Context<CablePilotApp>) {
        if self.receipt_lines.is_empty() {
            self.add_receipt_line(window, cx);
        }
    }

    fn add_receipt_line(&mut self, window: &mut Window, cx: &mut Context<CablePilotApp>) {
        let reel_code = Some(cx.new(|cx| InputState::new(window, cx).placeholder("盘号")));
        let length = Some(cx.new(|cx| InputState::new(window, cx).placeholder("实际长度，如 300")));
        let cost = Some(cx.new(|cx| InputState::new(window, cx).placeholder("成本，如 3600")));
        self.receipt_lines.push(ReceiptDraftLine {
            id: uuid::Uuid::now_v7(),
            po_line_id: None,
            sku_id: None,
            reel_code,
            length,
            cost,
        });
    }

    /// 建单成功后清空表单。
    fn reset_order_form(&mut self, window: &mut Window, cx: &mut Context<CablePilotApp>) {
        for line in self.order_lines.drain(..) {
            for entity in [line.reel_count, line.length, line.cost]
                .into_iter()
                .flatten()
            {
                entity.update(cx, |s, s_cx| s.set_value("", window, s_cx));
            }
        }
        self.supplier_id = None;
        self.selected_order = None;
    }
}

pub fn render(
    app: &mut CablePilotApp,
    window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let wb = app.workbench.as_mut().unwrap();
    wb.purchase_form.ensure(window, cx);

    let suppliers: Vec<cablepilot_core::domain::partner::BusinessPartner> = wb
        .partners
        .iter()
        .filter(|p| {
            matches!(p.partner_type, PartnerType::Supplier | PartnerType::Both)
                && p.status.as_code() == "active"
        })
        .cloned()
        .collect();

    // ---- 订单列表 ----
    let mut order_table = div().w_full().min_w_0().flex().flex_col().child(order_row(
        ["单号", "状态", "供应商", "日期", "操作"].map(String::from),
        true,
        None,
    ));
    for (order, lines) in &wb.purchase_orders {
        let supplier = wb
            .partners
            .iter()
            .find(|p| p.id == order.supplier_id)
            .map(|p| p.display_name.clone())
            .unwrap_or_default();
        let status_text = match order.status {
            PurchaseOrderStatus::Draft => "草稿",
            PurchaseOrderStatus::Confirmed => "已确认",
            PurchaseOrderStatus::PartiallyReceived => "部分到货",
            PurchaseOrderStatus::Completed => "已收齐",
            PurchaseOrderStatus::Closed => "已关闭",
            PurchaseOrderStatus::Cancelled => "已取消",
        };
        let order_id = order.id;
        let version = order.version;
        let line_count = lines.len();
        let attachment_selected = wb.purchase_form.attachment_order == Some(order_id);
        let mut actions = div().flex().flex_row().flex_wrap().gap_1();
        actions = actions.child(action_button(
            format!("po-attachments-{order_id}"),
            if attachment_selected {
                "收起附件"
            } else {
                "附件"
            },
            cx,
            move |app, cx| {
                let wb = app.workbench.as_mut().unwrap();
                let form = &mut wb.purchase_form;
                if !attachments::select_attachment_source(
                    &mut form.attachments,
                    &mut form.attachment_order,
                    order_id,
                ) {
                    wb.set_error("附件正在处理或上传结果待确认，暂不能切换采购订单。");
                }
                cx.notify();
            },
        ));
        if order.status == PurchaseOrderStatus::Draft {
            actions = actions
                .child(action_button(
                    format!("po-confirm-{order_id}"),
                    "确认",
                    cx,
                    move |app, cx| {
                        let wb = app.workbench.as_mut().unwrap();
                        let backend = wb.backend.clone();
                        let result = wb.runtime.block_on(async move {
                            backend.confirm_purchase_order(order_id, version).await
                        });
                        crate::workbench::finish_action(
                            wb,
                            "确认采购订单",
                            result.map(|_| ()),
                            true,
                        );
                        cx.notify();
                    },
                ))
                .child(action_button(
                    format!("po-cancel-{order_id}"),
                    "取消",
                    cx,
                    move |app, cx| {
                        let wb = app.workbench.as_mut().unwrap();
                        let backend = wb.backend.clone();
                        let result = wb.runtime.block_on(async move {
                            backend.cancel_purchase_order(order_id, version).await
                        });
                        crate::workbench::finish_action(
                            wb,
                            "取消采购订单",
                            result.map(|_| ()),
                            true,
                        );
                        cx.notify();
                    },
                ));
        }
        if order.status.is_receivable() {
            actions = actions.child(action_button(
                format!("po-receive-{order_id}"),
                "去收货",
                cx,
                move |app, cx| {
                    let wb = app.workbench.as_mut().unwrap();
                    wb.purchase_form.selected_order = Some(order_id);
                    // 预填一行收货草稿
                    cx.notify();
                },
            ));
        }
        order_table = order_table.child(order_row(
            [
                order.document_no.clone(),
                format!("{status_text} · {line_count} 行"),
                supplier,
                order.document_date.clone(),
                String::new(),
            ],
            false,
            Some(actions.into_any_element()),
        ));
    }
    if wb.purchase_orders.is_empty() {
        order_table = order_table.child(empty_hint("还没有采购订单。在下面建单：选供应商、填行（商品 / 盘数 / 每盘长度 / 每盘成本），确认后就可以分批收货。"));
    }

    let selected_purchase_order = wb.purchase_form.attachment_order.and_then(|selected_id| {
        wb.purchase_orders
            .iter()
            .find(|(order, _)| order.id == selected_id)
            .map(|(order, _)| (order.document_no.clone(), order.id))
    });
    let selected_order_attachments = if let Some((document_no, order_id)) = selected_purchase_order
    {
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(section_title(&format!("采购订单附件 · {document_no}")))
            .child(attachments::render(
                wb,
                cablepilot_core::domain::attachment::AttachmentSourceType::PurchaseOrder,
                order_id,
                cx,
            ))
            .into_any_element()
    } else {
        div().into_any_element()
    };

    // ---- 建单表单 ----
    let create_order = render_order_form(wb, &suppliers, window, cx);

    // ---- 收货单列表 ----
    let mut receipt_table = div().w_full().min_w_0().flex().flex_col().child(order_row(
        ["单号", "状态", "行数", "过账", ""].map(String::from),
        true,
        None,
    ));
    for (receipt, lines) in &wb.goods_receipts {
        let receipt_id = receipt.id;
        let status_text = match receipt.status {
            GoodsReceiptStatus::Draft => "草稿",
            GoodsReceiptStatus::Posted => "已过账",
        };
        let attachment_selected = wb.purchase_form.attachment_receipt == Some(receipt_id);
        let mut actions = div().flex().flex_row().flex_wrap().gap_1();
        actions = actions.child(action_button(
            format!("gr-attachments-{receipt_id}"),
            if attachment_selected {
                "收起附件"
            } else {
                "附件"
            },
            cx,
            move |app, cx| {
                let wb = app.workbench.as_mut().unwrap();
                let form = &mut wb.purchase_form;
                if !attachments::select_attachment_source(
                    &mut form.receipt_attachments,
                    &mut form.attachment_receipt,
                    receipt_id,
                ) {
                    wb.set_error("附件正在处理或上传结果待确认，暂不能切换收货单。");
                }
                cx.notify();
            },
        ));
        if receipt.status == GoodsReceiptStatus::Draft {
            actions = actions.child(action_button(
                format!("gr-post-{receipt_id}"),
                "过账入库",
                cx,
                move |app, cx| {
                    let wb = app.workbench.as_mut().unwrap();
                    let backend = wb.backend.clone();
                    let result = wb
                        .runtime
                        .block_on(async move { backend.post_goods_receipt(receipt_id).await });
                    match result {
                        Ok(outcome) => {
                            crate::workbench::finish_action(
                                wb,
                                &format!(
                                    "收货过账完成：{} 盘入库，应付 {} 元",
                                    outcome.posted_lines, outcome.total_amount
                                ),
                                Ok(()),
                                true,
                            );
                        }
                        Err(e) => wb.set_error(format!("过账失败：{e}")),
                    }
                    cx.notify();
                },
            ));
        }
        receipt_table = receipt_table.child(order_row(
            [
                receipt.document_no.clone(),
                status_text.to_string(),
                format!("{} 行", lines.len()),
                String::new(),
                String::new(),
            ],
            false,
            Some(actions.into_any_element()),
        ));
    }
    if wb.goods_receipts.is_empty() {
        receipt_table = receipt_table.child(empty_hint(
            "还没有收货单。选中一张已确认的采购订单后按“去收货”，或直接现货收货。",
        ));
    }

    let selected_goods_receipt = wb.purchase_form.attachment_receipt.and_then(|receipt_id| {
        wb.goods_receipts
            .iter()
            .find(|(receipt, _)| receipt.id == receipt_id)
            .map(|(receipt, _)| receipt.clone())
    });
    let selected_receipt_attachments = if let Some(receipt) = selected_goods_receipt {
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(section_title(&format!(
                "收货单附件 · {}",
                receipt.document_no
            )))
            .child(attachments::render(
                wb,
                cablepilot_core::domain::attachment::AttachmentSourceType::GoodsReceipt,
                receipt.id,
                cx,
            ))
            .into_any_element()
    } else {
        div().into_any_element()
    };

    // ---- 收货表单（选中订单后出现）----
    let receipt_form = render_receipt_form(wb, window, cx);

    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_2()
        .child(section_title("采购订单"))
        .child(order_table)
        .child(selected_order_attachments)
        .child(create_order)
        .child(section_title("收货单"))
        .child(receipt_table)
        .child(selected_receipt_attachments)
        .child(receipt_form)
        .into_any_element()
}

/// 建单表单：供应商 + 多行明细。
fn render_order_form(
    wb: &mut crate::workbench::Workbench,
    suppliers: &[cablepilot_core::domain::partner::BusinessPartner],
    _window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let mut supplier_picker = div().flex().flex_col().gap_1();
    if suppliers.is_empty() {
        supplier_picker = supplier_picker.child(
            div()
                .text_color(color(theme::WARNING))
                .child("还没有供应商。请先到“客户供应商”新增一个供应商。"),
        );
    }
    for supplier in suppliers {
        let supplier_id = supplier.id;
        let selected = wb.purchase_form.selected_order == Some(supplier_id);
        supplier_picker = supplier_picker.child(crate::workbench::picker_row(
            SharedString::from(format!("po-supplier-{supplier_id}")),
            format!("{} ({})", supplier.display_name, supplier.partner_code),
            String::new(),
            selected,
            cx,
            move |app, _| {
                let wb = app.workbench.as_mut().unwrap();
                wb.purchase_form.supplier_id = Some(supplier_id);
            },
        ));
    }

    // 明细行
    let mut line_rows = div().w_full().min_w_0().flex().flex_col().gap_2();
    let skus: Vec<cablepilot_core::domain::master::Sku> =
        wb.skus.iter().filter(|s| s.reel_tracked).cloned().collect();
    let order_lines_count = wb.purchase_form.order_lines.len();
    for line in wb.purchase_form.order_lines.iter_mut() {
        let (Some(reel_count), Some(length), Some(cost)) = (
            line.reel_count.clone(),
            line.length.clone(),
            line.cost.clone(),
        ) else {
            continue;
        };
        let line_id = line.id;
        let mut sku_buttons = div().flex().flex_row().gap_1().flex_wrap();
        for sku in &skus {
            let sku_id = sku.id;
            let selected = line.sku_id == Some(sku_id);
            sku_buttons = sku_buttons.child(
                Button::new(SharedString::from(format!(
                    "po-line-sku-{}-{sku_id}",
                    line.id
                )))
                .label(sku.code.clone())
                .when(selected, |b| b.primary())
                .when(!selected, |b| b.ghost())
                .compact()
                .on_click(cx.listener(move |app, _, _, cx| {
                    let wb = app.workbench.as_mut().unwrap();
                    if let Some(line) = wb
                        .purchase_form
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
                .w_full()
                .min_w_0()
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
                        .w_full()
                        .min_w_0()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap_4()
                        .child(field("盘数", &reel_count, 120.))
                        .child(field("每盘长度（米）", &length, 180.))
                        .child(field("每盘成本（元）", &cost, 180.))
                        .when(order_lines_count > 1, |d| {
                            d.child(
                                div().pb_4().child(
                                    Button::new(SharedString::from(format!(
                                        "po-line-remove-{line_id}"
                                    )))
                                    .ghost()
                                    .compact()
                                    .label("删除行")
                                    .on_click(cx.listener(move |app, _, window, cx| {
                                        let wb = app.workbench.as_mut().unwrap();
                                        if let Some(pos) = wb
                                            .purchase_form
                                            .order_lines
                                            .iter()
                                            .position(|l| l.id == line_id)
                                        {
                                            let mut removed =
                                                wb.purchase_form.order_lines.remove(pos);
                                            for entity in [
                                                &mut removed.reel_count,
                                                &mut removed.length,
                                                &mut removed.cost,
                                            ]
                                            .into_iter()
                                            .flatten()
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

    let create_form = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_2()
        .mt_2()
        .p_2()
        .bg(color(theme::SURFACE))
        .rounded_sm()
        .border_1()
        .border_color(color(theme::BORDER))
        .child(section_title("新建采购订单"))
        .child(section_title("选择供应商"))
        .child(supplier_picker)
        .child(section_title("订单明细"))
        .child(line_rows)
        .child(
            Button::new("po-add-line")
                .label("添加明细行")
                .on_click(cx.listener(|app, _, window, cx| {
                    app.workbench
                        .as_mut()
                        .unwrap()
                        .purchase_form
                        .add_order_line(window, cx);
                    cx.notify();
                })),
        )
        .child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap_2()
                .child(
                    Button::new("po-create")
                        .primary()
                        .label("保存采购订单（草稿）")
                        .on_click(cx.listener(|app, _, window, cx| {
                            let wb = app.workbench.as_mut().unwrap();
                            let Some(supplier_id) = wb.purchase_form.supplier_id else {
                                wb.set_error("请先选择供应商");
                                cx.notify();
                                return;
                            };
                            // 先读出输入框文本，避免在遍历时同时借 wb。
                            let draft: Vec<(Option<Uuid>, String, String, String)> = wb
                                .purchase_form
                                .order_lines
                                .iter()
                                .map(|line| {
                                    (
                                        line.sku_id,
                                        crate::workbench::text_of(&line.reel_count, cx),
                                        crate::workbench::text_of(&line.length, cx),
                                        crate::workbench::text_of(&line.cost, cx),
                                    )
                                })
                                .collect();
                            let mut lines = Vec::new();
                            for (sku_id, reel_count_text, length_text, cost_text) in draft {
                                let Some(sku_id) = sku_id else {
                                    wb.set_error("每个明细行都要选择商品");
                                    cx.notify();
                                    return;
                                };
                                let Some(reel_count) = wb.parse_decimal(&reel_count_text, "盘数")
                                else {
                                    cx.notify();
                                    return;
                                };
                                let Some(length) = wb.parse_decimal(&length_text, "每盘长度")
                                else {
                                    cx.notify();
                                    return;
                                };
                                let Some(cost) = wb.parse_decimal(&cost_text, "每盘成本")
                                else {
                                    cx.notify();
                                    return;
                                };
                                if reel_count <= rust_decimal::Decimal::ZERO
                                    || reel_count > rust_decimal::Decimal::from(u32::MAX)
                                    || reel_count.fract() != rust_decimal::Decimal::ZERO
                                {
                                    wb.set_error("盘数必须是 1 到 4294967295 之间的整数");
                                    cx.notify();
                                    return;
                                }
                                lines.push(crate::backend::CreateOrderLineInput {
                                    sku_id,
                                    reel_count: u32::try_from(reel_count).expect("盘数已校验"),
                                    expected_length_m: length,
                                    unit_cost: cost,
                                });
                            }
                            let input = crate::backend::CreateOrderInput {
                                supplier_id,
                                lines,
                                note: None,
                            };
                            let backend = wb.backend.clone();
                            let result = wb.runtime.block_on(async move {
                                backend.create_purchase_order(input).await
                            });
                            crate::workbench::finish_action(
                                wb,
                                "保存采购订单",
                                result.map(|_| ()),
                                true,
                            );
                            if wb.error.is_none() {
                                wb.purchase_form.reset_order_form(window, cx);
                            }
                            cx.notify();
                        })),
                ),
        );

    create_form.into_any_element()
}

/// 收货表单：选中订单 → 逐行填盘号 → 保存草稿。
fn render_receipt_form(
    wb: &mut crate::workbench::Workbench,
    window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    wb.purchase_form.ensure_receipt_lines(window, cx);

    let Some(selected_order_id) = wb.purchase_form.selected_order else {
        return div()
            .text_color(color(theme::TEXT_SECONDARY))
            .child("选中一张已确认的采购订单后，在这里登记收货。")
            .into_any_element();
    };
    let Some((order, order_lines)) = wb
        .purchase_orders
        .iter()
        .find(|(o, _)| o.id == selected_order_id)
        .cloned()
    else {
        return div().into_any_element();
    };

    let mut line_rows = div().flex().flex_col().gap_2();
    for line_index in 0..wb.purchase_form.receipt_lines.len() {
        let po_line_options: Vec<(Uuid, String, Uuid, bool)> = order_lines
            .iter()
            .map(|l| {
                (
                    l.id,
                    format!(
                        "第{}行 {} ×{}盘 已收{}",
                        l.line_no, l.sku_code_snapshot, l.reel_count, l.received_reels
                    ),
                    l.sku_id,
                    l.received_reels < l.reel_count,
                )
            })
            .collect();
        let Some(line) = wb.purchase_form.receipt_lines.get_mut(line_index) else {
            continue;
        };
        let (Some(reel_code), Some(length), Some(cost)) = (
            line.reel_code.clone(),
            line.length.clone(),
            line.cost.clone(),
        ) else {
            continue;
        };
        let line_id = line.id;
        // 订单行选择按钮
        let mut po_line_buttons = div().flex().flex_row().gap_1().flex_wrap();
        for (po_line_id, label, sku_id, can_receive) in po_line_options.into_iter() {
            let selected = line.po_line_id == Some(po_line_id);
            let button = Button::new(SharedString::from(format!(
                "gr-line-po-{}-{po_line_id}",
                line.id
            )))
            .label(label.clone())
            .compact()
            .when(selected, |b| b.primary())
            .when(!selected, |b| b.ghost());
            if !can_receive {
                // 已收满的订单行：只展示，不响应点击。
                po_line_buttons = po_line_buttons.child(button);
                continue;
            }
            po_line_buttons =
                po_line_buttons.child(button.on_click(cx.listener(move |app, _, _, cx| {
                    let wb = app.workbench.as_mut().unwrap();
                    if let Some(line) = wb
                        .purchase_form
                        .receipt_lines
                        .iter_mut()
                        .find(|l| l.id == line_id)
                    {
                        line.po_line_id = Some(po_line_id);
                        line.sku_id = Some(sku_id);
                    }
                    cx.notify();
                })));
        }
        line_rows = line_rows.child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_col()
                .gap_2()
                .p_3()
                .rounded_sm()
                .border_1()
                .border_color(color(theme::BORDER))
                .child(po_line_buttons)
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap_4()
                        .child(field("盘号 *", &reel_code, 180.))
                        .child(field("实际长度（米）*", &length, 180.))
                        .child(field("成本（元）*", &cost, 180.)),
                ),
        );
    }

    let form = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_2()
        .mt_2()
        .p_2()
        .bg(color(theme::SURFACE))
        .rounded_sm()
        .border_1()
        .border_color(color(theme::ACCENT))
        .child(section_title("登记收货"))
        .child(
            div()
                .font_weight(FontWeight::BOLD)
                .child(format!("采购订单 {}", order.document_no)),
        )
        .child(line_rows)
        .child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap_2()
                .child(
                    Button::new("gr-add-line")
                        .label("添加收货行")
                        .on_click(cx.listener(|app, _, window, cx| {
                            app.workbench
                                .as_mut()
                                .unwrap()
                                .purchase_form
                                .add_receipt_line(window, cx);
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("gr-save")
                        .primary()
                        .label("保存收货单（草稿）")
                        .on_click(cx.listener(|app, _, _, cx| {
                            let wb = app.workbench.as_mut().unwrap();
                            // 先读出输入框文本，避免在遍历时同时借 wb。
                            #[allow(clippy::type_complexity)]
                            let draft: Vec<(
                                Option<Uuid>,
                                Option<Uuid>,
                                String,
                                String,
                                String,
                            )> = wb
                                .purchase_form
                                .receipt_lines
                                .iter()
                                .map(|line| {
                                    (
                                        line.po_line_id,
                                        line.sku_id,
                                        crate::workbench::text_of(&line.reel_code, cx),
                                        crate::workbench::text_of(&line.length, cx),
                                        crate::workbench::text_of(&line.cost, cx),
                                    )
                                })
                                .collect();
                            let mut lines = Vec::new();
                            for (po_line_id, sku_id, reel_code, length_text, cost_text) in draft {
                                let Some(po_line_id) = po_line_id else {
                                    wb.set_error("每个收货行都要选择对应的订单行");
                                    cx.notify();
                                    return;
                                };
                                let Some(sku_id) = sku_id else {
                                    wb.set_error("收货行缺少商品");
                                    cx.notify();
                                    return;
                                };
                                if reel_code.trim().is_empty() {
                                    wb.set_error("盘号不能为空");
                                    cx.notify();
                                    return;
                                }
                                let Some(length) = wb.parse_decimal(&length_text, "实际长度")
                                else {
                                    cx.notify();
                                    return;
                                };
                                let Some(cost) = wb.parse_decimal(&cost_text, "成本") else {
                                    cx.notify();
                                    return;
                                };
                                lines.push(crate::backend::CreateReceiptLineInput {
                                    purchase_order_line_id: Some(po_line_id),
                                    sku_id,
                                    reel_code: reel_code.trim().to_string(),
                                    lot_code: None,
                                    received_length_m: length,
                                    cost_value: cost,
                                    quality_status: QualityStatus::Released,
                                });
                            }
                            let input = crate::backend::CreateReceiptInput {
                                purchase_order_id: wb.purchase_form.selected_order,
                                lines,
                                note: None,
                            };
                            let backend = wb.backend.clone();
                            let result = wb
                                .runtime
                                .block_on(async move { backend.create_goods_receipt(input).await });
                            crate::workbench::finish_action(
                                wb,
                                "保存收货单",
                                result.map(|_| ()),
                                true,
                            );
                            if wb.error.is_none() {
                                wb.purchase_form.receipt_lines.clear();
                                wb.purchase_form.selected_order = None;
                            }
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("gr-cancel-form")
                        .label("收起")
                        .on_click(cx.listener(|app, _, _, cx| {
                            app.workbench.as_mut().unwrap().purchase_form.selected_order = None;
                            cx.notify();
                        })),
                ),
        );

    form.into_any_element()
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

fn empty_hint(text: &'static str) -> impl IntoElement {
    div()
        .p_2()
        .text_color(color(theme::TEXT_SECONDARY))
        .child(text)
}

fn order_row(cells: [String; 5], header: bool, actions: Option<AnyElement>) -> AnyElement {
    let mut row = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_row()
        .bg(color(if header {
            theme::BACKGROUND
        } else {
            theme::SURFACE
        }))
        .when(header, |d| d.font_weight(FontWeight::BOLD));
    let [document, status, partner, date, action] = cells;
    for cell in [document, status, partner, date] {
        row = row.child(
            div()
                .flex_1()
                .min_w_0()
                .whitespace_normal()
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
