//! 客户与供应商页：伙伴列表（筛选、冻结/解冻）+ 新建表单（规格 3.4）。
//!
//! 被冻结的伙伴不能开新单；编辑其他资料通过后续版本的伙伴详情页完成。

use crate::app::CablePilotApp;
use crate::theme::{self, color};
use crate::views::attachments;
use crate::workbench::{field, section_title};
use cablepilot_core::domain::partner::{BusinessPartner, PartnerStatus, PartnerType};
use gpui_kit::component::button::*;
use gpui_kit::component::input::InputState;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use uuid::Uuid;

pub struct PartnerForm {
    code: Option<Entity<InputState>>,
    legal_name: Option<Entity<InputState>>,
    display_name: Option<Entity<InputState>>,
    phone: Option<Entity<InputState>>,
    payment_term_days: Option<Entity<InputState>>,
    credit_limit: Option<Entity<InputState>>,
    partner_type: PartnerType,
    attachment_partner: Option<Uuid>,
    pub(crate) attachments: attachments::AttachmentPanel,
}

impl Default for PartnerForm {
    fn default() -> Self {
        Self {
            code: None,
            legal_name: None,
            display_name: None,
            phone: None,
            payment_term_days: None,
            credit_limit: None,
            partner_type: PartnerType::Customer,
            attachment_partner: None,
            attachments: attachments::AttachmentPanel::default(),
        }
    }
}

impl PartnerForm {
    pub fn ensure(&mut self, window: &mut Window, cx: &mut Context<CablePilotApp>) {
        if self.code.is_none() {
            self.code = Some(
                cx.new(|cx| InputState::new(window, cx).placeholder("如 CUST-001 / SUPP-001")),
            );
        }
        if self.legal_name.is_none() {
            self.legal_name =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("工商注册全称")));
        }
        if self.display_name.is_none() {
            self.display_name =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("界面显示的简称")));
        }
        if self.phone.is_none() {
            self.phone = Some(cx.new(|cx| InputState::new(window, cx).placeholder("可留空")));
        }
        if self.payment_term_days.is_none() {
            self.payment_term_days =
                Some(cx.new(|cx| InputState::new(window, cx).default_value("0")));
        }
        if self.credit_limit.is_none() {
            self.credit_limit = Some(cx.new(|cx| InputState::new(window, cx).default_value("0")));
        }
    }
}

pub fn render(
    app: &mut CablePilotApp,
    window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let wb = app.workbench.as_mut().unwrap();
    wb.partner_form.ensure(window, cx);

    // 类型筛选 + 列表。
    let filter = wb.partner_form.partner_type;
    let partners: Vec<&BusinessPartner> = wb
        .partners
        .iter()
        .filter(|p| match filter {
            PartnerType::Customer => {
                matches!(p.partner_type, PartnerType::Customer | PartnerType::Both)
            }
            PartnerType::Supplier => {
                matches!(p.partner_type, PartnerType::Supplier | PartnerType::Both)
            }
            PartnerType::Both => true,
        })
        .collect();

    let mut table = div().w_full().min_w_0().flex().flex_col().child(row(
        [
            "编码",
            "类型",
            "显示名",
            "工商全称",
            "电话",
            "账期(天)",
            "信用额度",
            "状态",
            "操作",
        ]
        .map(String::from),
        true,
        false,
        None,
    ));
    for partner in partners {
        let partner_id = partner.id;
        let version = partner.version;
        let blocked = partner.status == PartnerStatus::Blocked;
        let attachment_selected = wb.partner_form.attachment_partner == Some(partner_id);
        let cells = [
            partner.partner_code.clone(),
            partner.partner_type.as_code().to_string(),
            partner.display_name.clone(),
            partner.legal_name.clone(),
            partner.phone.clone().unwrap_or_default(),
            partner.payment_term_days.to_string(),
            partner.credit_limit.to_string(),
            partner.status.as_code().to_string(),
            String::new(),
        ];
        let toggle_label = if blocked { "解冻" } else { "冻结" };
        let action = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap_1()
            .child(
                Button::new(SharedString::from(format!(
                    "partner-attachments-{partner_id}"
                )))
                .ghost()
                .compact()
                .label(if attachment_selected {
                    "收起附件"
                } else {
                    "附件"
                })
                .on_click(cx.listener(move |app, _, _, cx| {
                    let wb = app.workbench.as_mut().unwrap();
                    let form = &mut wb.partner_form;
                    if !attachments::select_attachment_source(
                        &mut form.attachments,
                        &mut form.attachment_partner,
                        partner_id,
                    ) {
                        wb.set_error("附件正在处理或上传结果待确认，暂不能切换业务伙伴。");
                    }
                    cx.notify();
                })),
            )
            .child(
                Button::new(SharedString::from(format!("partner-toggle-{partner_id}")))
                    .ghost()
                    .compact()
                    .label(toggle_label)
                    .on_click(cx.listener(move |app, _, _, cx| {
                        let wb = app.workbench.as_mut().unwrap();
                        let backend = wb.backend.clone();
                        let result = wb.runtime.block_on(async move {
                            backend
                                .set_partner_status(partner_id, !blocked, version)
                                .await
                        });
                        crate::workbench::finish_action(
                            wb,
                            if blocked {
                                "解冻伙伴"
                            } else {
                                "冻结伙伴"
                            },
                            result.map(|_| ()),
                            true,
                        );
                        cx.notify();
                    })),
            );
        let line = row(
            cells,
            false,
            attachment_selected,
            Some(action.into_any_element()),
        );
        table = table.child(line);
    }
    if wb.partners.is_empty() {
        table = table.child(
            div()
                .p_2()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("还没有客户或供应商。先在下面新建，然后就可以在采购 / 销售单据里选择。"),
        );
    }

    let selected_partner = wb
        .partner_form
        .attachment_partner
        .and_then(|partner_id| wb.partners.iter().find(|partner| partner.id == partner_id))
        .cloned();
    let selected_partner_attachments = if let Some(partner) = selected_partner {
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(section_title(&format!(
                "业务伙伴附件 · {} ({})",
                partner.display_name, partner.partner_code
            )))
            .child(attachments::render(
                wb,
                cablepilot_core::domain::attachment::AttachmentSourceType::BusinessPartner,
                partner.id,
                cx,
            ))
            .into_any_element()
    } else {
        div().into_any_element()
    };

    let form = &wb.partner_form;
    let (Some(code), Some(legal_name), Some(display_name), Some(phone)) = (
        form.code.clone(),
        form.legal_name.clone(),
        form.display_name.clone(),
        form.phone.clone(),
    ) else {
        return div().into_any_element();
    };
    let (Some(payment_term_days), Some(credit_limit)) =
        (form.payment_term_days.clone(), form.credit_limit.clone())
    else {
        return div().into_any_element();
    };
    let partner_type = form.partner_type;

    let type_buttons = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap_2()
        .child(
            div()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("伙伴类型"),
        )
        .child(type_button(
            "partner-customer",
            "客户",
            PartnerType::Customer,
            partner_type,
            cx,
        ))
        .child(type_button(
            "partner-supplier",
            "供应商",
            PartnerType::Supplier,
            partner_type,
            cx,
        ))
        .child(type_button(
            "partner-both",
            "两者",
            PartnerType::Both,
            partner_type,
            cx,
        ));

    let filter_buttons = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap_2()
        .child(div().text_color(color(theme::TEXT_SECONDARY)).child("筛选"))
        .child(filter_button("partner-filter-all", "全部", None, cx))
        .child(filter_button(
            "partner-filter-customer",
            "客户",
            Some(PartnerType::Customer),
            cx,
        ))
        .child(filter_button(
            "partner-filter-supplier",
            "供应商",
            Some(PartnerType::Supplier),
            cx,
        ));

    let create = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_2()
        .mt_3()
        .p_2()
        .bg(color(theme::SURFACE))
        .rounded_sm()
        .border_1()
        .border_color(color(theme::BORDER))
        .child(section_title("新建业务伙伴"))
        .child(type_buttons)
        .child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap_4()
                .child(field("伙伴编码 *", &code, 180.))
                .child(field("工商全称 *", &legal_name, 320.))
                .child(field("显示名称 *", &display_name, 240.)),
        )
        .child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap_4()
                .child(field("电话", &phone, 200.))
                .child(field("账期（天）", &payment_term_days, 140.))
                .child(field("信用额度（元，0 不控制）", &credit_limit, 200.)),
        )
        .child(
            div().flex().flex_row().gap_2().child(
                Button::new("partner-create")
                    .primary()
                    .label("保存伙伴")
                    .on_click(cx.listener(|app, _, window, cx| {
                        let wb = app.workbench.as_mut().unwrap();
                        let code = text_of(&wb.partner_form.code, cx);
                        let legal_name = text_of(&wb.partner_form.legal_name, cx);
                        let display_name = text_of(&wb.partner_form.display_name, cx);
                        let phone_text = text_of(&wb.partner_form.phone, cx);
                        let phone = match phone_text.trim().is_empty() {
                            true => None,
                            false => Some(phone_text.trim().to_string()),
                        };
                        let partner_type = wb.partner_form.partner_type;
                        let Some(payment_term_days) = wb.parse_decimal(
                            &text_of(&wb.partner_form.payment_term_days, cx),
                            "账期",
                        ) else {
                            cx.notify();
                            return;
                        };
                        let Some(credit_limit) = wb
                            .parse_decimal(&text_of(&wb.partner_form.credit_limit, cx), "信用额度")
                        else {
                            cx.notify();
                            return;
                        };
                        let input = crate::backend::CreatePartnerInput {
                            partner_code: code,
                            partner_type,
                            legal_name,
                            display_name,
                            phone,
                            email: None,
                            payment_term_days: match u32::try_from(payment_term_days) {
                                Ok(days) => days,
                                Err(_) => {
                                    wb.set_error("账期不能是负数");
                                    cx.notify();
                                    return;
                                }
                            },
                            credit_limit,
                        };
                        let backend = wb.backend.clone();
                        let result = wb
                            .runtime
                            .block_on(async move { backend.create_partner(input).await });
                        crate::workbench::finish_action(wb, "保存伙伴", result.map(|_| ()), true);
                        if wb.error.is_none() {
                            clear_all(&mut wb.partner_form, window, cx);
                        }
                        cx.notify();
                    })),
            ),
        );

    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_2()
        .child(section_title("客户与供应商"))
        .child(filter_buttons)
        .child(table)
        .child(selected_partner_attachments)
        .child(create)
        .into_any_element()
}

fn type_button(
    id: &'static str,
    label: &'static str,
    value: PartnerType,
    current: PartnerType,
    cx: &mut Context<CablePilotApp>,
) -> Button {
    let selected = current == value;
    Button::new(id)
        .label(label)
        .when(selected, |b| b.primary())
        .when(!selected, |b| b.ghost())
        .on_click(cx.listener(move |app, _, _, cx| {
            app.workbench.as_mut().unwrap().partner_form.partner_type = value;
            cx.notify();
        }))
}

fn filter_button(
    id: &'static str,
    label: &'static str,
    value: Option<PartnerType>,
    cx: &mut Context<CablePilotApp>,
) -> Button {
    Button::new(id)
        .label(label)
        .ghost()
        .on_click(cx.listener(move |app, _, _, cx| {
            app.workbench.as_mut().unwrap().partner_form.partner_type =
                value.unwrap_or(PartnerType::Both);
            cx.notify();
        }))
}

fn text_of(state: &Option<Entity<InputState>>, cx: &Context<CablePilotApp>) -> String {
    match state {
        Some(state) => state.read(cx).value().to_string(),
        None => String::new(),
    }
}

fn clear_all(form: &mut PartnerForm, window: &mut Window, cx: &mut Context<CablePilotApp>) {
    for entity in [
        &mut form.code,
        &mut form.legal_name,
        &mut form.display_name,
        &mut form.phone,
        &mut form.payment_term_days,
        &mut form.credit_limit,
    ]
    .into_iter()
    .flatten()
    {
        entity.update(cx, |s, s_cx| s.set_value("", window, s_cx));
    }
    form.partner_type = PartnerType::Customer;
}

fn row(cells: [String; 9], header: bool, selected: bool, action: Option<AnyElement>) -> AnyElement {
    let action_label = cells[8].clone();
    let mut row = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_row()
        .bg(color(if header {
            theme::BACKGROUND
        } else if selected {
            theme::SURFACE_MUTED
        } else {
            theme::SURFACE
        }))
        .when(header, |d| d.font_weight(FontWeight::BOLD));
    for cell in cells.into_iter().take(8) {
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
    row.child(
        div()
            .w(px(150.))
            .flex_shrink_0()
            .whitespace_normal()
            .px_2()
            .py_0p5()
            .border_b_1()
            .border_color(color(theme::BORDER))
            .when(header, |d| d.child(action_label))
            .children(action),
    )
    .into_any_element()
}
