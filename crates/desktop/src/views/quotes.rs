//! 销售报价页：建报价草稿 → 提交审批 → 审批通过 / 驳回 → 发送 → 客户反馈 → 转销售订单。

use crate::app::CablePilotApp;
use crate::theme::{self, color};
use crate::views::attachments;
use crate::workbench::{field, section_title};
use cablepilot_core::domain::partner::PartnerType;
use cablepilot_core::domain::quote::QuoteStatus;
use gpui_kit::component::button::*;
use gpui_kit::component::input::InputState;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use uuid::Uuid;

#[derive(Default)]
pub struct QuotesForm {
    customer_id: Option<Uuid>,
    lines: Vec<QuoteLineDraft>,
    valid_until: Option<Entity<InputState>>,
    team_id: Option<Entity<InputState>>,
    note: Option<Entity<InputState>>,
    attachment_quote: Option<Uuid>,
    pub(crate) attachments: attachments::AttachmentPanel,
}

struct QuoteLineDraft {
    id: Uuid,
    sku_id: Option<Uuid>,
    qty: Option<Entity<InputState>>,
    price: Option<Entity<InputState>>,
}

impl QuotesForm {
    fn ensure(&mut self, window: &mut Window, cx: &mut Context<CablePilotApp>) {
        if self.valid_until.is_none() {
            self.valid_until =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("YYYY-MM-DD，可留空")));
        }
        if self.team_id.is_none() {
            self.team_id =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("团队 ID，可留空")));
        }
        if self.note.is_none() {
            self.note =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("报价备注，可留空")));
        }
        if self.lines.is_empty() {
            self.add_line(window, cx);
        }
    }

    fn add_line(&mut self, window: &mut Window, cx: &mut Context<CablePilotApp>) {
        let qty = Some(cx.new(|cx| InputState::new(window, cx).placeholder("数量（米或件）")));
        let price = Some(cx.new(|cx| InputState::new(window, cx).placeholder("单价，如 18")));
        self.lines.push(QuoteLineDraft {
            id: Uuid::now_v7(),
            sku_id: None,
            qty,
            price,
        });
    }

    fn reset(&mut self, window: &mut Window, cx: &mut Context<CablePilotApp>) {
        for line in self.lines.drain(..) {
            for entity in [line.qty, line.price].into_iter().flatten() {
                entity.update(cx, |state, state_cx| state.set_value("", window, state_cx));
            }
        }
        self.customer_id = None;
        for entity in [&self.valid_until, &self.team_id, &self.note]
            .into_iter()
            .flatten()
        {
            entity.update(cx, |state, state_cx| state.set_value("", window, state_cx));
        }
    }
}

pub fn render(
    app: &mut CablePilotApp,
    window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let wb = app.workbench.as_mut().unwrap();
    wb.quote_form.ensure(window, cx);

    let customers: Vec<cablepilot_core::domain::partner::BusinessPartner> = wb
        .partners
        .iter()
        .filter(|partner| {
            matches!(
                partner.partner_type,
                PartnerType::Customer | PartnerType::Both
            ) && partner.status.as_code() == "active"
        })
        .cloned()
        .collect();

    // 待办只展示待审批报价，审批动作与全部报价列表分开，避免同一单据重复操作。
    let mut pending_table = div().flex().flex_col().child(quote_row(
        ["单号", "客户 / 金额", "日期", "版本", "操作"].map(String::from),
        true,
        None,
    ));
    let mut pending_count = 0usize;
    for (quote, lines) in &wb.sales_quotes {
        if quote.status != QuoteStatus::PendingApproval {
            continue;
        }
        pending_count += 1;
        let quote_id = quote.id;
        let version = quote.version;
        let customer = wb
            .partners
            .iter()
            .find(|partner| partner.id == quote.customer_id)
            .map(|partner| partner.display_name.clone())
            .unwrap_or_default();
        let actions = div()
            .flex()
            .flex_row()
            .gap_1()
            .child(approval_button(
                format!("quote-approve-{quote_id}"),
                "通过",
                false,
                cx,
                move |app, cx| {
                    let wb = app.workbench.as_mut().unwrap();
                    let backend = wb.backend.clone();
                    let result = wb
                        .runtime
                        .block_on(async move { backend.approve_quote(quote_id, version).await });
                    crate::workbench::finish_action(wb, "报价审批通过", result.map(|_| ()), true);
                    cx.notify();
                },
            ))
            .child(approval_button(
                format!("quote-reject-approval-{quote_id}"),
                "审批驳回",
                true,
                cx,
                move |app, cx| {
                    let wb = app.workbench.as_mut().unwrap();
                    let backend = wb.backend.clone();
                    let result = wb.runtime.block_on(async move {
                        backend.reject_quote_approval(quote_id, version).await
                    });
                    crate::workbench::finish_action(wb, "报价审批驳回", result.map(|_| ()), true);
                    cx.notify();
                },
            ));
        pending_table = pending_table.child(quote_row(
            [
                quote.document_no.clone(),
                format!("{customer} · {} 元", quote_total(lines)),
                quote.document_date.clone(),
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
                .child("暂无待审批报价。"),
        );
    }

    let mut quote_table = div().flex().flex_col().child(quote_row(
        ["单号", "状态 / 金额", "客户", "日期", "操作"].map(String::from),
        true,
        None,
    ));
    for (quote, lines) in &wb.sales_quotes {
        let customer = wb
            .partners
            .iter()
            .find(|partner| partner.id == quote.customer_id)
            .map(|partner| partner.display_name.clone())
            .unwrap_or_default();
        let quote_id = quote.id;
        let attachment_selected = wb.quote_form.attachment_quote == Some(quote_id);
        let mut actions = div().flex().flex_row().flex_wrap().gap_1();
        actions = actions.child(action_button(
            format!("quote-attachments-{quote_id}"),
            if attachment_selected {
                "收起附件"
            } else {
                "附件"
            },
            cx,
            move |app, cx| {
                let wb = app.workbench.as_mut().unwrap();
                let form = &mut wb.quote_form;
                if !attachments::select_attachment_source(
                    &mut form.attachments,
                    &mut form.attachment_quote,
                    quote_id,
                ) {
                    wb.set_error("附件正在处理或上传结果待确认，暂不能切换销售报价。");
                }
                cx.notify();
            },
        ));
        if quote.status == QuoteStatus::Draft {
            let quote_id = quote.id;
            let version = quote.version;
            actions = actions.child(action_button(
                format!("quote-submit-{quote_id}"),
                "提交审批",
                cx,
                move |app, cx| {
                    let wb = app.workbench.as_mut().unwrap();
                    let backend = wb.backend.clone();
                    let result = wb
                        .runtime
                        .block_on(async move { backend.submit_quote(quote_id, version).await });
                    crate::workbench::finish_action(wb, "提交报价审批", result.map(|_| ()), true);
                    cx.notify();
                },
            ));
        }
        if quote.status == QuoteStatus::Approved {
            let quote_id = quote.id;
            let version = quote.version;
            actions = actions.child(action_button(
                format!("quote-send-{quote_id}"),
                "发送报价",
                cx,
                move |app, cx| {
                    let wb = app.workbench.as_mut().unwrap();
                    let backend = wb.backend.clone();
                    let result = wb
                        .runtime
                        .block_on(async move { backend.send_quote(quote_id, version).await });
                    crate::workbench::finish_action(wb, "发送报价", result.map(|_| ()), true);
                    cx.notify();
                },
            ));
        }
        if quote.status == QuoteStatus::Sent {
            let quote_id = quote.id;
            let version = quote.version;
            actions = actions
                .child(action_button(
                    format!("quote-accept-{quote_id}"),
                    "客户接受",
                    cx,
                    move |app, cx| {
                        let wb = app.workbench.as_mut().unwrap();
                        let backend = wb.backend.clone();
                        let result = wb
                            .runtime
                            .block_on(async move { backend.accept_quote(quote_id, version).await });
                        crate::workbench::finish_action(
                            wb,
                            "客户接受报价",
                            result.map(|_| ()),
                            true,
                        );
                        cx.notify();
                    },
                ))
                .child(approval_button(
                    format!("quote-reject-{quote_id}"),
                    "客户拒绝",
                    true,
                    cx,
                    move |app, cx| {
                        let wb = app.workbench.as_mut().unwrap();
                        let backend = wb.backend.clone();
                        let result = wb
                            .runtime
                            .block_on(async move { backend.reject_quote(quote_id, version).await });
                        crate::workbench::finish_action(
                            wb,
                            "客户拒绝报价",
                            result.map(|_| ()),
                            true,
                        );
                        cx.notify();
                    },
                ));
        }
        if quote.status == QuoteStatus::Accepted {
            let quote_id = quote.id;
            actions = actions.child(action_button(
                format!("quote-convert-{quote_id}"),
                "转销售订单",
                cx,
                move |app, cx| {
                    let wb = app.workbench.as_mut().unwrap();
                    let backend = wb.backend.clone();
                    let result = wb
                        .runtime
                        .block_on(async move { backend.convert_quote_to_order(quote_id).await });
                    crate::workbench::finish_action(wb, "报价转销售订单", result.map(|_| ()), true);
                    cx.notify();
                },
            ));
        }
        quote_table = quote_table.child(quote_row(
            [
                quote.document_no.clone(),
                format!(
                    "{} · {} 元",
                    quote_status_text(quote.status),
                    quote_total(lines)
                ),
                customer,
                quote.document_date.clone(),
                String::new(),
            ],
            false,
            Some(actions.into_any_element()),
        ));
    }
    if wb.sales_quotes.is_empty() {
        quote_table = quote_table.child(
            div()
                .p_2()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("还没有销售报价。在下面新建报价草稿并提交审批。"),
        );
    }

    let selected_quote = wb.quote_form.attachment_quote.and_then(|quote_id| {
        wb.sales_quotes
            .iter()
            .find(|(quote, _)| quote.id == quote_id)
            .map(|(quote, _)| quote.clone())
    });
    let selected_quote_attachments = if let Some(quote) = selected_quote {
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(section_title(&format!(
                "销售报价附件 · {}",
                quote.document_no
            )))
            .child(attachments::render(
                wb,
                cablepilot_core::domain::attachment::AttachmentSourceType::SalesQuote,
                quote.id,
                cx,
            ))
            .into_any_element()
    } else {
        div().into_any_element()
    };

    let create_form = render_create_form(wb, &customers, window, cx);
    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(section_title("报价审批待办"))
        .child(pending_table)
        .child(section_title("全部报价"))
        .child(quote_table)
        .child(selected_quote_attachments)
        .child(create_form)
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
        let selected = wb.quote_form.customer_id == Some(customer_id);
        customer_picker = customer_picker.child(crate::workbench::picker_row(
            SharedString::from(format!("quote-customer-{customer_id}")),
            format!("{} ({})", customer.display_name, customer.partner_code),
            format!("账期 {} 天", customer.payment_term_days),
            selected,
            cx,
            move |app, _| {
                app.workbench.as_mut().unwrap().quote_form.customer_id = Some(customer_id);
            },
        ));
    }

    let skus = wb.skus.clone();
    let mut line_rows = div().flex().flex_col().gap_2();
    let line_count = wb.quote_form.lines.len();
    for line in wb.quote_form.lines.iter_mut() {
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
                    "quote-line-sku-{line_id}-{sku_id}"
                )))
                .label(sku.code.clone())
                .compact()
                .when(selected, |button| button.primary())
                .when(!selected, |button| button.ghost())
                .on_click(cx.listener(move |app, _, _, cx| {
                    let wb = app.workbench.as_mut().unwrap();
                    if let Some(line) = wb
                        .quote_form
                        .lines
                        .iter_mut()
                        .find(|line| line.id == line_id)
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
                        .when(line_count > 1, |parent| {
                            parent.child(
                                div().pb_4().child(
                                    Button::new(SharedString::from(format!(
                                        "quote-line-remove-{line_id}"
                                    )))
                                    .ghost()
                                    .compact()
                                    .label("删除行")
                                    .on_click(cx.listener(move |app, _, window, cx| {
                                        let wb = app.workbench.as_mut().unwrap();
                                        if let Some(position) = wb
                                            .quote_form
                                            .lines
                                            .iter()
                                            .position(|line| line.id == line_id)
                                        {
                                            let removed = wb.quote_form.lines.remove(position);
                                            for entity in
                                                [removed.qty, removed.price].into_iter().flatten()
                                            {
                                                entity.update(cx, |state, state_cx| {
                                                    state.set_value("", window, state_cx)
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

    let valid_until = wb.quote_form.valid_until.clone().unwrap();
    let team_id = wb.quote_form.team_id.clone().unwrap();
    let note = wb.quote_form.note.clone().unwrap();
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
        .child(section_title("新建销售报价"))
        .child(section_title("选择客户"))
        .child(customer_picker)
        .child(section_title("报价明细"))
        .child(line_rows)
        .child(
            Button::new("quote-add-line")
                .label("添加明细行")
                .on_click(cx.listener(|app, _, window, cx| {
                    app.workbench
                        .as_mut()
                        .unwrap()
                        .quote_form
                        .add_line(window, cx);
                    cx.notify();
                })),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .gap_4()
                .child(field("有效期", &valid_until, 200.))
                .child(field("团队 ID", &team_id, 280.))
                .child(field("备注", &note, 280.)),
        )
        .child(
            div().flex().flex_row().gap_2().child(
                Button::new("quote-create")
                    .primary()
                    .label("保存报价（草稿）")
                    .on_click(cx.listener(|app, _, window, cx| {
                        let wb = app.workbench.as_mut().unwrap();
                        let Some(customer_id) = wb.quote_form.customer_id else {
                            wb.set_error("请先选择客户");
                            cx.notify();
                            return;
                        };
                        let draft: Vec<(Option<Uuid>, String, String)> = wb
                            .quote_form
                            .lines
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
                            lines.push(crate::backend::CreateQuoteLineInput {
                                sku_id,
                                quoted_qty: qty,
                                unit_price: price,
                            });
                        }
                        let valid_until = crate::workbench::text_of(&wb.quote_form.valid_until, cx);
                        let note = crate::workbench::text_of(&wb.quote_form.note, cx);
                        let input = crate::backend::CreateQuoteInput {
                            customer_id,
                            team_id: None,
                            lines,
                            valid_until: (!valid_until.trim().is_empty())
                                .then(|| valid_until.trim().to_string()),
                            note: (!note.trim().is_empty()).then(|| note.trim().to_string()),
                        };
                        let backend = wb.backend.clone();
                        let result = wb
                            .runtime
                            .block_on(async move { backend.create_quote(input).await });
                        crate::workbench::finish_action(
                            wb,
                            "保存销售报价",
                            result.map(|_| ()),
                            true,
                        );
                        if wb.error.is_none() {
                            wb.quote_form.reset(window, cx);
                        }
                        cx.notify();
                    })),
            ),
        )
        .into_any_element()
}

fn quote_total(lines: &[cablepilot_core::domain::quote::SalesQuoteLine]) -> rust_decimal::Decimal {
    lines
        .iter()
        .map(|line| line.quoted_qty.value() * line.unit_price.value())
        .sum()
}

fn quote_status_text(status: QuoteStatus) -> &'static str {
    match status {
        QuoteStatus::Draft => "草稿",
        QuoteStatus::PendingApproval => "待审批",
        QuoteStatus::Approved => "已审批",
        QuoteStatus::Sent => "已发送",
        QuoteStatus::Accepted => "客户已接受",
        QuoteStatus::Converted => "已转销售订单",
        QuoteStatus::Rejected => "已拒绝 / 已驳回",
        QuoteStatus::Expired => "已过期",
    }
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

fn quote_row(cells: [String; 5], header: bool, actions: Option<AnyElement>) -> AnyElement {
    let mut row = div()
        .flex()
        .flex_row()
        .bg(color(if header {
            theme::BACKGROUND
        } else {
            theme::SURFACE
        }))
        .when(header, |div| div.font_weight(FontWeight::BOLD));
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
            .w(px(300.))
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
