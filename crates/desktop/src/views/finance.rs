//! 财务往来页：账龄查询、跨单收付款分配、收付款流水与整笔冲销。

use crate::app::CablePilotApp;
use crate::backend::{
    PendingWrite, RecordPaymentInput, ReversePaymentInput, VoidFinanceDocumentInput,
};
use crate::theme::{self, color};
use crate::workbench::{field, finish_action, section_title, Workbench};
use cablepilot_core::domain::finance::{
    AgingBucket, FinanceAgingQuery, FinancePayment, FinancePaymentStatus, NewPaymentAllocation,
};
use cablepilot_core::domain::identity::permission;
use cablepilot_core::domain::purchase::{FinanceDirection, FinanceDocument, FinanceStatus};
use gpui_kit::component::button::*;
use gpui_kit::component::input::InputState;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_decimal::Decimal;
use std::collections::BTreeMap;
use time::Date;
use uuid::Uuid;

/// 跨单分配草稿。未知结果保留完整请求与幂等键，重试不会重复收付款。
#[derive(Default)]
pub struct SettleDraft {
    pub document_id: Option<Uuid>,
    pub amount: Option<Entity<InputState>>,
    pub allocations: Vec<NewPaymentAllocation>,
    pub reversal_payment_id: Option<Uuid>,
    pub reversal_reason: Option<Entity<InputState>>,
    pub void_document: Option<FinanceDocument>,
    pub void_reason: Option<Entity<InputState>>,
    pub(crate) pending_payment: PendingWrite<RecordPaymentInput>,
    pub(crate) pending_reversal: PendingWrite<ReversePaymentInput>,
    pub(crate) pending_void: PendingWrite<VoidFinanceDocumentInput>,
    pub aging_as_of: Option<Entity<InputState>>,
    pub due_from: Option<Entity<InputState>>,
    pub due_to: Option<Entity<InputState>>,
    pub aging_direction: Option<FinanceDirection>,
    pub aging_bucket: Option<AgingBucket>,
}

impl SettleDraft {
    pub fn ensure(&mut self, window: &mut Window, cx: &mut Context<CablePilotApp>) {
        if self.amount.is_none() {
            self.amount =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("本次分配金额")));
        }
        if self.reversal_reason.is_none() {
            self.reversal_reason =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("冲销原因（必填）")));
        }
        if self.void_reason.is_none() {
            self.void_reason =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("作废原因（必填）")));
        }
        if self.aging_as_of.is_none() {
            self.aging_as_of = Some(cx.new(|cx| {
                InputState::new(window, cx)
                    .default_value(time::OffsetDateTime::now_utc().date().to_string())
            }));
        }
        if self.due_from.is_none() {
            self.due_from =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("到期日开始 YYYY-MM-DD")));
        }
        if self.due_to.is_none() {
            self.due_to =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("到期日结束 YYYY-MM-DD")));
        }
    }

    fn clear_amount(&mut self, window: &mut Window, cx: &mut Context<CablePilotApp>) {
        if let Some(state) = self.amount.as_ref() {
            state.update(cx, |state, state_cx| state.set_value("", window, state_cx));
        }
    }

    fn reset(&mut self) {
        self.document_id = None;
        self.allocations.clear();
        self.reversal_payment_id = None;
        self.void_document = None;
        self.pending_payment.clear();
        self.pending_reversal.clear();
        self.pending_void.clear();
    }
}

pub fn render(
    app: &mut CablePilotApp,
    window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let wb = app.workbench.as_mut().unwrap();
    wb.settle_form.ensure(window, cx);
    let can_post_payment = wb.access.can(permission::FINANCE_PAYMENT_POST);
    let can_post_reversal = wb.access.can(permission::FINANCE_REVERSAL_POST);
    let can_void_document = wb.access.can(permission::FINANCE_MANAGE);

    let aging_buckets: BTreeMap<Uuid, AgingBucket> = wb
        .finance_aging
        .items
        .iter()
        .map(|item| (item.document.id, item.bucket))
        .collect();
    let partner_names: BTreeMap<Uuid, String> = wb
        .partners
        .iter()
        .map(|partner| (partner.id, partner.display_name.clone()))
        .collect();
    let document_numbers: BTreeMap<Uuid, String> = wb
        .finance_documents
        .iter()
        .map(|document| (document.id, document.document_no.clone()))
        .collect();

    let aging_form = render_aging_form(wb, window, cx);
    let mut document_table = div().flex().flex_col().min_w(px(840.)).child(row(
        vec![
            "单号",
            "方向",
            "伙伴",
            "金额",
            "已结",
            "未结",
            "到期日",
            "账龄",
            "操作",
        ]
        .into_iter()
        .map(String::from)
        .collect(),
        280,
        Vec::new(),
        true,
    ));
    for document in &wb.finance_documents {
        let document_id = document.id;
        let open = can_post_payment
            && matches!(
                document.status,
                FinanceStatus::Open | FinanceStatus::PartiallySettled
            )
            && document.amount.value() > Decimal::ZERO;
        let mut actions = Vec::new();
        if open {
            actions.push(
                Button::new(SharedString::from(format!("fin-allocate-{document_id}")))
                    .ghost()
                    .compact()
                    .label(if document.direction == FinanceDirection::Receivable {
                        "分配收款"
                    } else {
                        "分配付款"
                    })
                    .on_click(cx.listener(move |app, _, window, cx| {
                        let wb = app.workbench.as_mut().unwrap();
                        wb.settle_form.document_id = Some(document_id);
                        wb.settle_form.clear_amount(window, cx);
                        cx.notify();
                    })),
            );
        }
        if can_void_document && document_can_be_voided(document) {
            actions.push(
                Button::new(SharedString::from(format!("fin-void-{document_id}")))
                    .ghost()
                    .danger()
                    .compact()
                    .label("作废")
                    .on_click(cx.listener(move |app, _, window, cx| {
                        let wb = app.workbench.as_mut().unwrap();
                        wb.settle_form.void_document = wb
                            .finance_documents
                            .iter()
                            .find(|document| document.id == document_id)
                            .cloned();
                        if let Some(reason) = wb.settle_form.void_reason.as_ref() {
                            reason.update(cx, |state, state_cx| {
                                state.set_value("", window, state_cx)
                            });
                        }
                        cx.notify();
                    })),
            );
        }
        document_table = document_table.child(row(
            vec![
                document.document_no.clone(),
                direction_text(document.direction).into(),
                document
                    .partner_id
                    .and_then(|id| partner_names.get(&id).cloned())
                    .unwrap_or_else(|| "未指定".into()),
                document.amount.to_string(),
                document.settled_amount.to_string(),
                (document.amount.value() - document.settled_amount.value()).to_string(),
                document.due_date.clone().unwrap_or_else(|| "未设置".into()),
                aging_buckets
                    .get(&document.id)
                    .map(|bucket| bucket.label())
                    .unwrap_or("—")
                    .into(),
                String::new(),
            ],
            280,
            actions,
            false,
        ));
    }
    if wb.finance_documents.is_empty() {
        document_table = document_table.child(
            div()
                .p_2()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("还没有应收应付。采购收货过账形成应付，销售交付过账形成应收。"),
        );
    }

    let void_form = render_void_form(wb, window, cx, can_void_document);
    let allocation_form =
        render_allocation_form(wb, window, cx, &document_numbers, can_post_payment);
    let payment_table = render_payments(wb, window, cx, &document_numbers, can_post_reversal);
    let reversal_form = render_reversal_form(wb, window, cx, can_post_reversal);

    div()
        .flex()
        .flex_col()
        .gap_3()
        .child(section_title("应收应付账龄"))
        .child(
            div()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("轻财务边界：不替代专业总账、法定报表或税务软件。金额按本位币元展示。"),
        )
        .child(aging_form)
        .child(section_title("应收应付与跨单分配"))
        .child(
            div()
                .w_full()
                .min_w_0()
                .overflow_x_scrollbar()
                .id("finance-documents-scroll")
                .child(document_table),
        )
        .child(void_form)
        .child(allocation_form)
        .child(section_title("收付款流水与冲销"))
        .child(payment_table)
        .child(reversal_form)
        .into_any_element()
}

fn render_aging_form(
    wb: &mut Workbench,
    _window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let as_of = wb.settle_form.aging_as_of.clone().unwrap();
    let due_from = wb.settle_form.due_from.clone().unwrap();
    let due_to = wb.settle_form.due_to.clone().unwrap();
    let selected_direction = wb.settle_form.aging_direction;
    let selected_bucket = wb.settle_form.aging_bucket;
    let mut direction_buttons = div().flex().flex_row().gap_1();
    for (direction, label) in [
        (None, "全部方向"),
        (Some(FinanceDirection::Receivable), "应收"),
        (Some(FinanceDirection::Payable), "应付"),
    ] {
        let selected = direction == selected_direction;
        direction_buttons = direction_buttons.child(
            Button::new(SharedString::from(format!(
                "fin-aging-direction-{}",
                direction.map(|value| value.as_code()).unwrap_or("all")
            )))
            .when(!selected, |button| button.ghost())
            .compact()
            .label(label)
            .on_click(cx.listener(move |app, _, _, cx| {
                app.workbench.as_mut().unwrap().settle_form.aging_direction = direction;
                cx.notify();
            })),
        );
    }
    let mut bucket_buttons = div().flex().flex_row().gap_1().flex_wrap();
    for (bucket, label) in [
        (None, "全部区间"),
        (Some(AgingBucket::NotDue), "未到期"),
        (Some(AgingBucket::Days1To30), "1–30 天"),
        (Some(AgingBucket::Days31To60), "31–60 天"),
        (Some(AgingBucket::Days61To90), "61–90 天"),
        (Some(AgingBucket::Over90), "90 天以上"),
        (Some(AgingBucket::Undated), "未设到期日"),
    ] {
        let selected = bucket == selected_bucket;
        bucket_buttons = bucket_buttons.child(
            Button::new(SharedString::from(format!(
                "fin-aging-bucket-{}",
                bucket.map(|value| value.as_code()).unwrap_or("all")
            )))
            .when(!selected, |button| button.ghost())
            .compact()
            .label(label)
            .on_click(cx.listener(move |app, _, _, cx| {
                app.workbench.as_mut().unwrap().settle_form.aging_bucket = bucket;
                cx.notify();
            })),
        );
    }
    let report = wb.finance_aging.clone();
    let mut table = div().flex().flex_col().child(row(
        vec![
            "单号",
            "方向",
            "伙伴",
            "到期日",
            "未结金额",
            "逾期天数",
            "账龄区间",
        ]
        .into_iter()
        .map(String::from)
        .collect(),
        0,
        None,
        true,
    ));
    for item in &report.items {
        table = table.child(row(
            vec![
                item.document.document_no.clone(),
                direction_text(item.document.direction).into(),
                item.document
                    .partner_id
                    .and_then(|id| {
                        wb.partners
                            .iter()
                            .find(|partner| partner.id == id)
                            .map(|partner| partner.display_name.clone())
                    })
                    .unwrap_or_else(|| "未指定".into()),
                item.document
                    .due_date
                    .clone()
                    .unwrap_or_else(|| "未设置".into()),
                item.outstanding.to_string(),
                item.days_overdue
                    .map(|days| days.to_string())
                    .unwrap_or_else(|| "—".into()),
                item.bucket.label().into(),
            ],
            0,
            None,
            false,
        ));
    }
    if report.items.is_empty() {
        table = table.child(
            div()
                .p_2()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("当前筛选条件下没有未核销项目。"),
        );
    }
    div()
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
                .flex()
                .flex_row()
                .gap_2()
                .flex_wrap()
                .child(field("统计时点", &as_of, 150.))
                .child(field("到期日开始", &due_from, 180.))
                .child(field("到期日结束", &due_to, 180.))
                .child(
                    Button::new("fin-aging-query")
                        .primary()
                        .label("查询账龄")
                        .on_click(cx.listener(|app, _, _, cx| {
                            let wb = app.workbench.as_mut().unwrap();
                            let as_of_text = wb
                                .settle_form
                                .aging_as_of
                                .as_ref()
                                .map(|state| state.read(cx).value().to_string())
                                .unwrap_or_default();
                            let Ok(Some(as_of)) = parse_optional_date(&as_of_text, "统计时点", wb)
                            else {
                                cx.notify();
                                return;
                            };
                            let from_text = wb
                                .settle_form
                                .due_from
                                .as_ref()
                                .map(|state| state.read(cx).value().to_string())
                                .unwrap_or_default();
                            let due_from = match parse_optional_date(&from_text, "到期日开始", wb)
                            {
                                Ok(value) => value,
                                Err(_) => {
                                    cx.notify();
                                    return;
                                }
                            };
                            let to_text = wb
                                .settle_form
                                .due_to
                                .as_ref()
                                .map(|state| state.read(cx).value().to_string())
                                .unwrap_or_default();
                            let due_to = match parse_optional_date(&to_text, "到期日结束", wb)
                            {
                                Ok(value) => value,
                                Err(_) => {
                                    cx.notify();
                                    return;
                                }
                            };
                            let query = FinanceAgingQuery {
                                as_of,
                                direction: wb.settle_form.aging_direction,
                                partner_id: None,
                                due_from,
                                due_to,
                                bucket: wb.settle_form.aging_bucket,
                            };
                            let backend = wb.backend.clone();
                            match wb.runtime.block_on(backend.finance_aging(query)) {
                                Ok(report) => {
                                    wb.finance_aging = report;
                                    wb.set_notice("账龄查询完成");
                                }
                                Err(error) => wb.set_error(format!("账龄查询失败：{error}")),
                            }
                            cx.notify();
                        })),
                ),
        )
        .child(direction_buttons)
        .child(bucket_buttons)
        .child(format!(
            "统计时点 {}｜应收未结 {}｜应付未结 {}｜逾期合计 {}",
            report.as_of, report.receivable_total, report.payable_total, report.overdue_total
        ))
        .child(table)
        .into_any_element()
}

fn render_void_form(
    wb: &mut Workbench,
    _window: &mut Window,
    cx: &mut Context<CablePilotApp>,
    can_void_document: bool,
) -> AnyElement {
    if !can_void_document {
        return div().into_any_element();
    }
    let pending = wb.settle_form.pending_void.request();
    let selected = wb.settle_form.void_document.clone();
    let request = pending.clone().or_else(|| {
        selected.as_ref().map(|document| VoidFinanceDocumentInput {
            document_id: document.id,
            expected_version: document.version,
            reason: String::new(),
            idempotency_key: String::new(),
        })
    });
    let Some(request) = request else {
        return div().into_any_element();
    };
    let current = wb
        .finance_documents
        .iter()
        .find(|document| document.id == request.document_id)
        .cloned()
        .or(selected);
    if pending.is_none() {
        let Some(document) = current.as_ref() else {
            return div().into_any_element();
        };
        if !document_can_be_voided(document) {
            return div()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("该单据已变化；已核销、贷项或已作废单据不能作废。")
                .into_any_element();
        }
    }
    let retrying = pending.is_some();
    let reason_control = if let Some(pending) = pending.as_ref() {
        div()
            .flex()
            .flex_col()
            .gap_1()
            .text_color(color(theme::TEXT_SECONDARY))
            .child("上次请求结果未知；重试会保留原版本、原因和幂等键。")
            .child(format!("原作废原因：{}", pending.reason))
            .into_any_element()
    } else {
        let Some(reason_state) = wb.settle_form.void_reason.clone() else {
            return div().into_any_element();
        };
        field("作废原因", &reason_state, 320.).into_any_element()
    };
    let document_label = current
        .as_ref()
        .map(|document| document.document_no.clone())
        .unwrap_or_else(|| request.document_id.to_string());
    div()
        .flex()
        .flex_col()
        .gap_2()
        .mt_2()
        .p_2()
        .bg(color(theme::SURFACE))
        .rounded_sm()
        .border_1()
        .border_color(color(theme::WARNING))
        .child(div().font_weight(FontWeight::BOLD).child(format!(
            "作废财务单据 {document_label}（版本 {}）",
            request.expected_version
        )))
        .child("仅作废未核销的正向单据；不会删除来源单据或收付款历史。")
        .child(reason_control)
        .child(
            div()
                .flex()
                .flex_row()
                .gap_2()
                .child(
                    Button::new("fin-void-go")
                        .danger()
                        .label(if retrying {
                            "重试原作废请求"
                        } else {
                            "确认作废"
                        })
                        .on_click(cx.listener(move |app, _, window, cx| {
                            let wb = app.workbench.as_mut().unwrap();
                            let input = if let Some(pending) = wb.settle_form.pending_void.request()
                            {
                                pending
                            } else {
                                let reason = wb
                                    .settle_form
                                    .void_reason
                                    .as_ref()
                                    .map(|state| state.read(cx).value().to_string())
                                    .unwrap_or_default();
                                if reason.trim().is_empty() {
                                    wb.set_error("作废原因不能为空");
                                    cx.notify();
                                    return;
                                }
                                let input = VoidFinanceDocumentInput {
                                    document_id: request.document_id,
                                    expected_version: request.expected_version,
                                    reason: reason.trim().to_string(),
                                    idempotency_key: String::new(),
                                };
                                wb.settle_form.pending_void.prepare(input)
                            };
                            let backend = wb.backend.clone();
                            match wb.runtime.block_on(backend.void_finance_document(input)) {
                                Ok(_) => {
                                    finish_action(wb, "财务单据作废", Ok(()), true);
                                    wb.settle_form.reset();
                                    if let Some(reason) = wb.settle_form.void_reason.as_ref() {
                                        reason.update(cx, |state, state_cx| {
                                            state.set_value("", window, state_cx)
                                        });
                                    }
                                }
                                Err(error) => wb.set_error(format!("财务单据作废失败：{error}")),
                            }
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("fin-void-cancel")
                        .ghost()
                        .label("取消")
                        .on_click(cx.listener(|app, _, _, cx| {
                            let wb = app.workbench.as_mut().unwrap();
                            wb.settle_form.void_document = None;
                            wb.settle_form.pending_void.clear();
                            cx.notify();
                        })),
                ),
        )
        .into_any_element()
}

fn document_can_be_voided(document: &FinanceDocument) -> bool {
    document.status == FinanceStatus::Open
        && document.amount.value() > Decimal::ZERO
        && document.settled_amount.value() == Decimal::ZERO
}

fn render_allocation_form(
    wb: &mut Workbench,
    _window: &mut Window,
    cx: &mut Context<CablePilotApp>,
    document_numbers: &BTreeMap<Uuid, String>,
    can_post_payment: bool,
) -> AnyElement {
    if !can_post_payment {
        return div()
            .text_color(color(theme::TEXT_SECONDARY))
            .child("当前角色仅可查看财务；分配收付款需要 finance.payment.post 权限。")
            .into_any_element();
    }
    let Some(document_id) = wb.settle_form.document_id else {
        return div()
            .text_color(color(theme::TEXT_SECONDARY))
            .child("点击单据行的“分配收款 / 分配付款”，可把同一笔收付款分配到多张同方向、同伙伴的单据。")
            .into_any_element();
    };
    let Some(document) = wb
        .finance_documents
        .iter()
        .find(|document| document.id == document_id)
        .cloned()
    else {
        wb.settle_form.document_id = None;
        return div().into_any_element();
    };
    let Some(amount_state) = wb.settle_form.amount.clone() else {
        return div().into_any_element();
    };
    let remaining = document.amount.value() - document.settled_amount.value();
    let allocations = wb.settle_form.allocations.clone();
    let mut allocation_lines = div().flex().flex_col().gap_1();
    for (index, allocation) in allocations.iter().enumerate() {
        let allocation_id = allocation.finance_document_id;
        allocation_lines = allocation_lines.child(
            div()
                .flex()
                .flex_row()
                .gap_2()
                .child(format!(
                    "{}：{}",
                    document_numbers
                        .get(&allocation_id)
                        .map(String::as_str)
                        .unwrap_or("未知单据"),
                    allocation.amount
                ))
                .child(
                    Button::new(SharedString::from(format!("fin-remove-allocation-{index}")))
                        .ghost()
                        .compact()
                        .label("移除")
                        .on_click(cx.listener(move |app, _, _, cx| {
                            let wb = app.workbench.as_mut().unwrap();
                            wb.settle_form
                                .allocations
                                .retain(|line| line.finance_document_id != allocation_id);
                            wb.settle_form.pending_payment.clear();
                            cx.notify();
                        })),
                ),
        );
    }
    let total = allocations
        .iter()
        .fold(Decimal::ZERO, |sum, line| sum + line.amount);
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
        .child(div().font_weight(FontWeight::BOLD).child(format!(
            "分配 {}（未结 {}）",
            document.document_no, remaining
        )))
        .child(field("本次金额（元）", &amount_state, 200.))
        .child(
            Button::new("fin-add-allocation")
                .label("加入本笔分配")
                .on_click(cx.listener(move |app, _, window, cx| {
                    let wb = app.workbench.as_mut().unwrap();
                    let amount_text = wb
                        .settle_form
                        .amount
                        .as_ref()
                        .map(|state| state.read(cx).value().to_string())
                        .unwrap_or_default();
                    let Some(amount) = wb.parse_decimal(&amount_text, "分配金额") else {
                        cx.notify();
                        return;
                    };
                    if amount <= Decimal::ZERO || amount > remaining {
                        wb.set_error(format!("分配金额必须大于 0 且不超过未结余额 {remaining}"));
                        cx.notify();
                        return;
                    }
                    if let Some(existing) = wb
                        .settle_form
                        .allocations
                        .iter_mut()
                        .find(|line| line.finance_document_id == document_id)
                    {
                        existing.amount = amount;
                    } else {
                        wb.settle_form.allocations.push(NewPaymentAllocation {
                            finance_document_id: document_id,
                            amount,
                        });
                    }
                    wb.settle_form.pending_payment.clear();
                    wb.settle_form.clear_amount(window, cx);
                    cx.notify();
                })),
        )
        .child(allocation_lines)
        .child(format!("本笔收付款分配合计 {total} 元；方式：银行转账"))
        .child(
            Button::new("fin-pay-go")
                .primary()
                .label("确认收付并跨单核销")
                .on_click(cx.listener(|app, _, window, cx| {
                    let wb = app.workbench.as_mut().unwrap();
                    if wb.settle_form.allocations.is_empty() {
                        wb.set_error("请先加入至少一条单据分配");
                        cx.notify();
                        return;
                    }
                    let mut input = RecordPaymentInput {
                        allocations: wb.settle_form.allocations.clone(),
                        method: "bank".into(),
                        note: None,
                        idempotency_key: String::new(),
                    };
                    input = wb.settle_form.pending_payment.prepare(input);
                    let backend = wb.backend.clone();
                    let result = wb.runtime.block_on(backend.record_allocated_payment(input));
                    match result {
                        Ok(result) => {
                            let count = result.allocations.len();
                            finish_action(
                                wb,
                                &format!("跨单收付款（{count} 条分配）"),
                                Ok(()),
                                true,
                            );
                            wb.settle_form.reset();
                            wb.settle_form.clear_amount(window, cx);
                        }
                        Err(error) => wb.set_error(format!("跨单收付款失败：{error}")),
                    }
                    cx.notify();
                })),
        )
        .into_any_element()
}

fn render_payments(
    wb: &mut Workbench,
    _window: &mut Window,
    cx: &mut Context<CablePilotApp>,
    document_numbers: &BTreeMap<Uuid, String>,
    can_post_reversal: bool,
) -> AnyElement {
    let mut table = div().flex().flex_col().min_w(px(680.)).child(row(
        vec![
            "收付时间",
            "方向",
            "总额",
            "方式",
            "状态",
            "分配明细",
            "操作",
        ]
        .into_iter()
        .map(String::from)
        .collect(),
        1,
        Vec::new(),
        true,
    ));
    for (payment, allocations) in &wb.finance_payments {
        let payment_id = payment.id;
        let allocation_text = allocations
            .iter()
            .map(|line| {
                format!(
                    "{} {}",
                    document_numbers
                        .get(&line.finance_document_id)
                        .map(String::as_str)
                        .unwrap_or("未知单据"),
                    line.amount
                )
            })
            .collect::<Vec<_>>()
            .join("；");
        let can_reverse = can_post_reversal
            && payment.status == FinancePaymentStatus::Posted
            && payment.reversal_of_id.is_none();
        let action = can_reverse.then(|| {
            Button::new(SharedString::from(format!("fin-reverse-{payment_id}")))
                .ghost()
                .compact()
                .label("退款/冲销")
                .on_click(cx.listener(move |app, _, window, cx| {
                    let wb = app.workbench.as_mut().unwrap();
                    wb.settle_form.reversal_payment_id = Some(payment_id);
                    if let Some(reason) = wb.settle_form.reversal_reason.as_ref() {
                        reason.update(cx, |state, state_cx| state.set_value("", window, state_cx));
                    }
                    cx.notify();
                }))
        });
        table = table.child(row(
            vec![
                payment.paid_at.to_string(),
                direction_text(payment.direction).into(),
                payment.amount.to_string(),
                payment.method.clone(),
                payment_status_text(payment).into(),
                allocation_text,
                String::new(),
            ],
            1,
            action.into_iter().collect(),
            false,
        ));
    }
    if wb.finance_payments.is_empty() {
        table = table.child(
            div()
                .p_2()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("还没有收付款流水。"),
        );
    }
    div()
        .w_full()
        .min_w_0()
        .overflow_x_scrollbar()
        .id("finance-payments-scroll")
        .child(table)
        .into_any_element()
}

fn render_reversal_form(
    wb: &mut Workbench,
    _window: &mut Window,
    cx: &mut Context<CablePilotApp>,
    can_post_reversal: bool,
) -> AnyElement {
    if !can_post_reversal {
        return div()
            .text_color(color(theme::TEXT_SECONDARY))
            .child("整笔冲销需要 finance.reversal.post 权限。")
            .into_any_element();
    }
    let Some(payment_id) = wb.settle_form.reversal_payment_id else {
        return div().into_any_element();
    };
    let Some(reason_state) = wb.settle_form.reversal_reason.clone() else {
        return div().into_any_element();
    };
    div()
        .flex()
        .flex_col()
        .gap_2()
        .p_2()
        .bg(color(theme::SURFACE))
        .border_1()
        .border_color(color(theme::ACCENT))
        .child(
            div()
                .font_weight(FontWeight::BOLD)
                .child(format!("整笔冲销流水 {payment_id}")),
        )
        .child("将按原分配新增等额负向流水并恢复各单据余额；当前不支持部分冲销。")
        .child(field("冲销原因", &reason_state, 320.))
        .child(
            Button::new("fin-reverse-go")
                .primary()
                .label("确认整笔退款/冲销")
                .on_click(cx.listener(move |app, _, window, cx| {
                    let wb = app.workbench.as_mut().unwrap();
                    let reason = wb
                        .settle_form
                        .reversal_reason
                        .as_ref()
                        .map(|state| state.read(cx).value().to_string())
                        .unwrap_or_default();
                    if reason.trim().is_empty() {
                        wb.set_error("冲销原因不能为空");
                        cx.notify();
                        return;
                    }
                    let mut input = ReversePaymentInput {
                        payment_id,
                        reason: reason.trim().to_string(),
                        idempotency_key: String::new(),
                    };
                    input = wb.settle_form.pending_reversal.prepare(input);
                    let backend = wb.backend.clone();
                    match wb.runtime.block_on(backend.reverse_payment(input)) {
                        Ok(_) => {
                            finish_action(wb, "整笔退款/冲销", Ok(()), true);
                            wb.settle_form.reset();
                            if let Some(reason) = wb.settle_form.reversal_reason.as_ref() {
                                reason.update(cx, |state, state_cx| {
                                    state.set_value("", window, state_cx)
                                });
                            }
                        }
                        Err(error) => wb.set_error(format!("退款/冲销失败：{error}")),
                    }
                    cx.notify();
                })),
        )
        .into_any_element()
}

fn direction_text(direction: FinanceDirection) -> &'static str {
    match direction {
        FinanceDirection::Receivable => "应收",
        FinanceDirection::Payable => "应付",
    }
}

fn payment_status_text(payment: &FinancePayment) -> &'static str {
    if payment.reversal_of_id.is_some() {
        "冲销流水"
    } else {
        match payment.status {
            FinancePaymentStatus::Posted => "已过账",
            FinancePaymentStatus::Reversed => "已冲销",
        }
    }
}

fn parse_optional_date(
    text: &str,
    field_name: &str,
    wb: &mut Workbench,
) -> Result<Option<Date>, ()> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    match Date::parse(
        text,
        time::macros::format_description!("[year]-[month]-[day]"),
    ) {
        Ok(date) => Ok(Some(date)),
        Err(_) => {
            wb.set_error(format!("{field_name} 必须为 YYYY-MM-DD"));
            Err(())
        }
    }
}

fn row(cells: Vec<String>, action_width: usize, actions: Vec<Button>, header: bool) -> gpui::Div {
    let mut row = div()
        .flex()
        .flex_row()
        .bg(color(if header {
            theme::BACKGROUND
        } else {
            theme::SURFACE
        }))
        .when(header, |div| div.font_weight(FontWeight::BOLD));
    let count = cells.len();
    let mut actions = actions;
    for (index, cell) in cells.into_iter().enumerate() {
        let is_action_cell = index + 1 == count && action_width > 0;
        let cell_div = if is_action_cell {
            div().w(px(action_width as f32)).flex_shrink_0()
        } else {
            div().flex_1().min_w(px(80.))
        };
        let content: AnyElement = if is_action_cell {
            if actions.is_empty() {
                cell.into_any_element()
            } else {
                let mut buttons = div().flex().flex_row().gap_1();
                for action in actions.drain(..) {
                    buttons = buttons.child(action);
                }
                buttons.into_any_element()
            }
        } else {
            cell.into_any_element()
        };
        row = row.child(
            cell_div
                .px_2()
                .py_0p5()
                .border_b_1()
                .border_color(color(theme::BORDER))
                .child(content),
        );
    }
    row
}

#[cfg(test)]
mod tests {
    use super::*;

    fn document(amount: i64, settled: i64, status: FinanceStatus) -> FinanceDocument {
        FinanceDocument {
            id: Uuid::now_v7(),
            tenant_id: Uuid::now_v7(),
            organization_id: Uuid::now_v7(),
            document_no: "FIN-ELIGIBILITY".into(),
            direction: FinanceDirection::Receivable,
            partner_id: None,
            source_document_type: "sales_order".into(),
            source_document_id: Uuid::now_v7(),
            amount: Money::new(Decimal::from(amount), "amount").unwrap(),
            settled_amount: Money::new(Decimal::from(settled), "settled").unwrap(),
            status,
            due_date: None,
            version: 1,
        }
    }

    #[test]
    fn void_action_only_offers_positive_fully_unsettled_open_documents() {
        assert!(document_can_be_voided(&document(
            100,
            0,
            FinanceStatus::Open
        )));
        assert!(!document_can_be_voided(&document(
            100,
            1,
            FinanceStatus::PartiallySettled
        )));
        assert!(!document_can_be_voided(&document(
            100,
            100,
            FinanceStatus::Settled
        )));
        assert!(!document_can_be_voided(&document(
            -100,
            0,
            FinanceStatus::Open
        )));
        assert!(!document_can_be_voided(&document(
            100,
            0,
            FinanceStatus::Void
        )));
    }
}
