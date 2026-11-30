//! 采购入库页：登记一盘新电缆（规格 24.3 采购入库）。
//!
//! 只能入“盘号管理”的商品；同一幂等键重复提交不会产生第二盘。

use crate::app::CablePilotApp;
use crate::theme::{self, color};
use crate::views::attachments;
use crate::workbench::{clear, field, picker_row, section_title, text_of};
use cablepilot_core::domain::attachment::AttachmentSourceType;
use cablepilot_core::domain::ids::SkuId;
use cablepilot_core::domain::purchase::GoodsReceiptStatus;
use cablepilot_core::domain::reel::QualityStatus;
use gpui_kit::component::button::*;
use gpui_kit::component::input::InputState;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

pub struct ReceiveForm {
    pub sku_id: Option<SkuId>,
    pub reel_code: Option<Entity<InputState>>,
    pub lot_code: Option<Entity<InputState>>,
    pub length_m: Option<Entity<InputState>>,
    pub cost_value: Option<Entity<InputState>>,
    pub quality: QualityStatus,
}

impl Default for ReceiveForm {
    // 默认质检状态 = 已放行：小商户最常见的流程是到货即可用；待检场景在界面上可以切换。
    fn default() -> Self {
        Self {
            sku_id: None,
            reel_code: None,
            lot_code: None,
            length_m: None,
            cost_value: None,
            quality: QualityStatus::Released,
        }
    }
}

impl ReceiveForm {
    pub fn ensure(&mut self, window: &mut Window, cx: &mut Context<CablePilotApp>) {
        if self.reel_code.is_none() {
            self.reel_code =
                Some(cx.new(|cx| {
                    InputState::new(window, cx).placeholder("盘身上的盘号，如 R-2024-0001")
                }));
        }
        if self.lot_code.is_none() {
            self.lot_code =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("可留空，如 L-2024-08")));
        }
        if self.length_m.is_none() {
            self.length_m = Some(cx.new(|cx| InputState::new(window, cx).placeholder("如 300")));
        }
        if self.cost_value.is_none() {
            self.cost_value =
                Some(cx.new(|cx| {
                    InputState::new(window, cx).placeholder("这盘的采购总成本，如 3600")
                }));
        }
    }
}

pub fn render(
    app: &mut CablePilotApp,
    window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let wb = app.workbench.as_mut().unwrap();
    wb.receive.ensure(window, cx);

    // 可选商品：只列盘号管理的商品。没选过就默认选第一个，减少一次点击。
    let reel_skus: Vec<&cablepilot_core::domain::master::Sku> =
        wb.skus.iter().filter(|s| s.reel_tracked).collect();
    if wb.receive.sku_id.is_none() {
        wb.receive.sku_id = reel_skus.first().map(|sku| sku.id);
    }

    let mut sku_picker = div().flex().flex_col().gap_1();
    if reel_skus.is_empty() {
        sku_picker = sku_picker.child(
            div()
                .text_color(color(theme::WARNING))
                .child("还没有盘号管理的商品。请先到“商品资料”新增一个电缆商品。"),
        );
    }
    for sku in &reel_skus {
        let sku_id = sku.id;
        let selected = wb.receive.sku_id == Some(sku_id);
        sku_picker = sku_picker.child(picker_row(
            SharedString::from(format!("receive-sku-{sku_id}")),
            sku.code.clone(),
            sku.name.clone(),
            selected,
            cx,
            move |app, _| app.workbench.as_mut().unwrap().receive.sku_id = Some(sku_id),
        ));
    }

    let quality = wb.receive.quality;
    let quality_buttons = div()
        .flex()
        .flex_row()
        .gap_2()
        .items_center()
        .child(
            div()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("质检状态"),
        )
        .child(quality_button(
            "quality-released",
            "已放行",
            QualityStatus::Released,
            quality,
            cx,
        ))
        .child(quality_button(
            "quality-pending",
            "待检",
            QualityStatus::Pending,
            quality,
            cx,
        ))
        .child(quality_button(
            "quality-quarantined",
            "隔离",
            QualityStatus::Quarantined,
            quality,
            cx,
        ))
        .child(quality_button(
            "quality-rejected",
            "拒收",
            QualityStatus::Rejected,
            quality,
            cx,
        ));

    let hint = div().text_color(color(theme::TEXT_SECONDARY)).child(
        "说明：只有“已放行”的盘会直接进入可用状态；其它质检状态的盘入库后处于隔离状态，不能出库。",
    );

    let mut receipt_table = div().w_full().min_w_0().flex().flex_col().child(
        div()
            .w_full()
            .flex()
            .flex_row()
            .bg(color(theme::BACKGROUND))
            .font_weight(FontWeight::BOLD)
            .child(div().flex_1().px_2().py_0p5().child("收货单"))
            .child(div().px_2().py_0p5().child("操作")),
    );
    for (receipt, lines) in &wb.goods_receipts {
        let receipt_id = receipt.id;
        let selected = wb.purchase_form.attachment_receipt == Some(receipt_id);
        let status = match receipt.status {
            GoodsReceiptStatus::Draft => "草稿",
            GoodsReceiptStatus::Posted => "已过账",
        };
        let button = Button::new(SharedString::from(format!(
            "receive-gr-attachments-{receipt_id}"
        )))
        .ghost()
        .compact()
        .label(if selected { "收起附件" } else { "附件" })
        .on_click(cx.listener(move |app, _, _, cx| {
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
        }));
        receipt_table = receipt_table.child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .bg(color(theme::SURFACE))
                .border_b_1()
                .border_color(color(theme::BORDER))
                .child(div().flex_1().min_w_0().px_2().py_0p5().child(format!(
                    "{} · {status} · {} 行",
                    receipt.document_no,
                    lines.len()
                )))
                .child(div().px_2().py_0p5().child(button)),
        );
    }
    if wb.goods_receipts.is_empty() {
        receipt_table = receipt_table.child(
            div()
                .p_2()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("还没有采购收货单可关联附件。"),
        );
    }
    let selected_receipt_attachments = wb.purchase_form.attachment_receipt.and_then(|receipt_id| {
        wb.goods_receipts
            .iter()
            .find(|(receipt, _)| receipt.id == receipt_id)
            .map(|(receipt, _)| (receipt.document_no.clone(), receipt.id))
    });
    let selected_receipt_attachments =
        if let Some((document_no, receipt_id)) = selected_receipt_attachments {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(section_title(&format!("收货单附件 · {document_no}")))
                .child(attachments::render(
                    wb,
                    AttachmentSourceType::GoodsReceipt,
                    receipt_id,
                    cx,
                ))
                .into_any_element()
        } else {
            div().into_any_element()
        };
    let receipt_attachment_section = div()
        .flex()
        .flex_col()
        .gap_1()
        .child(section_title("采购收货附件"))
        .child(receipt_table)
        .child(selected_receipt_attachments);

    let (Some(reel_code), Some(lot_code), Some(length_m), Some(cost_value)) = (
        wb.receive.reel_code.clone(),
        wb.receive.lot_code.clone(),
        wb.receive.length_m.clone(),
        wb.receive.cost_value.clone(),
    ) else {
        return div().into_any_element();
    };

    let submit = Button::new("receive-submit")
        .primary()
        .label("确认入库")
        .on_click(cx.listener(|app, _, window, cx| {
            let wb = app.workbench.as_mut().unwrap();
            let Some(sku_id) = wb.receive.sku_id else {
                wb.set_error("请先选择商品");
                cx.notify();
                return;
            };
            let reel_code = text_of(&wb.receive.reel_code, cx);
            let lot_text = text_of(&wb.receive.lot_code, cx);
            let lot_code = match lot_text.trim().is_empty() {
                true => None,
                false => Some(lot_text.trim().to_string()),
            };
            let Some(length_m) = wb.parse_decimal(&text_of(&wb.receive.length_m, cx), "长度")
            else {
                cx.notify();
                return;
            };
            let Some(cost_value) = wb.parse_decimal(&text_of(&wb.receive.cost_value, cx), "成本")
            else {
                cx.notify();
                return;
            };

            let input = crate::backend::ReceiveInput {
                sku_id,
                reel_code,
                lot_code,
                length_m,
                cost_value,
                quality_status: wb.receive.quality,
            };
            let backend = wb.backend.clone();
            let result = wb
                .runtime
                .block_on(async move { backend.receive_reel(input).await });
            match result {
                Ok(posting) => {
                    let code = posting.reel.reel_code.clone();
                    let remaining = posting.reel.remaining_length;
                    crate::workbench::finish_action(
                        wb,
                        &format!("入库完成：盘 {code}，剩余 {remaining} 米"),
                        Ok(()),
                        true,
                    );
                    clear(&mut wb.receive.reel_code, window, cx);
                    clear(&mut wb.receive.lot_code, window, cx);
                    clear(&mut wb.receive.length_m, window, cx);
                    clear(&mut wb.receive.cost_value, window, cx);
                }
                Err(e) => wb.set_error(format!("入库失败：{e}")),
            }
            cx.notify();
        }));

    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(section_title("选择商品"))
        .child(sku_picker)
        .child(section_title("盘号信息"))
        .child(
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
                        .gap_4()
                        .child(field("盘号 *", &reel_code, 220.))
                        .child(field("批次", &lot_code, 200.)),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap_4()
                        .child(field("整盘长度（米）*", &length_m, 180.))
                        .child(field("整盘成本（元）*", &cost_value, 180.)),
                )
                .child(quality_buttons)
                .child(hint)
                .child(submit),
        )
        .child(receipt_attachment_section)
        .into_any_element()
}

fn quality_button(
    id: &'static str,
    label: &'static str,
    status: QualityStatus,
    current: QualityStatus,
    cx: &mut Context<CablePilotApp>,
) -> Button {
    let selected = current == status;
    Button::new(id)
        .label(label)
        .when(selected, |b| b.primary())
        .when(!selected, |b| b.ghost())
        .on_click(cx.listener(move |app, _, _, cx| {
            app.workbench.as_mut().unwrap().receive.quality = status;
            cx.notify();
        }))
}
