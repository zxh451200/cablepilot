//! 零切出库页：从一盘上切下一段卖给客户（规格 24.4）。
//!
//! 公差是“实切和计划允许的偏差”；超出公差时服务会拒绝过账，需要核对后重录。

use crate::app::CablePilotApp;
use crate::theme::{self, color};
use crate::workbench::{field, picker_row, section_title, text_of};
use cablepilot_core::domain::ids::ReelId;
use cablepilot_core::domain::reel::{CableReel, QualityStatus, ReelStatus};
use gpui_kit::component::button::*;
use gpui_kit::component::input::InputState;
use gpui_kit::*;

#[derive(Default)]
pub struct CutForm {
    pub selected_reel: Option<ReelId>,
    planned: Option<Entity<InputState>>,
    actual: Option<Entity<InputState>>,
    loss: Option<Entity<InputState>>,
    tolerance: Option<Entity<InputState>>,
}

impl CutForm {
    pub fn ensure(&mut self, window: &mut Window, cx: &mut Context<CablePilotApp>) {
        if self.planned.is_none() {
            self.planned =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("计划切出长度，如 120")));
        }
        if self.actual.is_none() {
            self.actual = Some(
                cx.new(|cx| InputState::new(window, cx).placeholder("实际交付长度，如 120.2")),
            );
        }
        if self.loss.is_none() {
            self.loss =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("端头/锯缝损耗，如 0.3")));
        }
        if self.tolerance.is_none() {
            self.tolerance = Some(cx.new(|cx| InputState::new(window, cx).default_value("0.5")));
        }
    }
}

/// 能出库的盘：已放行 + 状态可用/预留/拣货中。
fn issuable(reel: &CableReel) -> bool {
    reel.quality_status == QualityStatus::Released
        && matches!(
            reel.status,
            ReelStatus::Available | ReelStatus::Reserved | ReelStatus::Picking
        )
}

pub fn render(
    app: &mut CablePilotApp,
    window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let wb = app.workbench.as_mut().unwrap();
    wb.cut.ensure(window, cx);

    // 没选过就默认选第一盘可切的。
    if wb.cut.selected_reel.is_none() {
        wb.cut.selected_reel = wb.reels.iter().find(|r| issuable(r)).map(|r| r.id);
    }

    let mut reel_picker = div().flex().flex_col().gap_1();
    let candidates: Vec<&CableReel> = wb.reels.iter().filter(|r| issuable(r)).collect();
    if candidates.is_empty() {
        reel_picker = reel_picker.child(
            div()
                .text_color(color(theme::WARNING))
                .child("没有可出库的盘号（需要已放行且长度大于 0）。"),
        );
    }
    for reel in &candidates {
        let reel_id = reel.id;
        let sku_name = wb
            .skus
            .iter()
            .find(|s| s.id == reel.sku_id)
            .map(|s| s.code.clone())
            .unwrap_or_default();
        let detail = format!(
            "剩余 {} 米 · 可用 {} 米",
            reel.remaining_length,
            reel.available_length()
        );
        let selected = wb.cut.selected_reel == Some(reel_id);
        reel_picker = reel_picker.child(picker_row(
            SharedString::from(format!("cut-reel-{reel_id}")),
            format!("{} · {}", reel.reel_code, sku_name),
            detail,
            selected,
            cx,
            move |app, _| app.workbench.as_mut().unwrap().cut.selected_reel = Some(reel_id),
        ));
    }

    let selected = wb
        .reels
        .iter()
        .find(|r| Some(r.id) == wb.cut.selected_reel)
        .cloned();
    let selected_summary = match &selected {
        Some(reel) => {
            let sku_name = wb
                .skus
                .iter()
                .find(|s| s.id == reel.sku_id)
                .map(|s| s.name.clone())
                .unwrap_or_default();
            format!(
                "已选 {}（{}）：剩余 {} 米，可用 {} 米",
                reel.reel_code,
                sku_name,
                reel.remaining_length,
                reel.available_length()
            )
        }
        None => "未选择盘号".to_string(),
    };

    let (Some(planned), Some(actual), Some(loss), Some(tolerance)) = (
        wb.cut.planned.clone(),
        wb.cut.actual.clone(),
        wb.cut.loss.clone(),
        wb.cut.tolerance.clone(),
    ) else {
        return div().into_any_element();
    };

    let submit = Button::new("cut-submit")
        .primary()
        .label("确认零切出库")
        .on_click(cx.listener(|app, _, _, cx| {
            let wb = app.workbench.as_mut().unwrap();
            let Some(reel_id) = wb.cut.selected_reel else {
                wb.set_error("请先选择盘号");
                cx.notify();
                return;
            };
            let Some(planned) = wb.parse_decimal(&text_of(&wb.cut.planned, cx), "计划长度")
            else {
                cx.notify();
                return;
            };
            let Some(actual) = wb.parse_decimal(&text_of(&wb.cut.actual, cx), "实际长度")
            else {
                cx.notify();
                return;
            };
            let Some(loss) = wb.parse_decimal(&text_of(&wb.cut.loss, cx), "损耗") else {
                cx.notify();
                return;
            };
            let Some(tolerance) = wb.parse_decimal(&text_of(&wb.cut.tolerance, cx), "公差")
            else {
                cx.notify();
                return;
            };
            let input = crate::backend::CutInput {
                reel_id,
                planned_length_m: planned,
                actual_length_m: actual,
                loss_length_m: loss,
                tolerance_m: tolerance,
            };
            let backend = wb.backend.clone();
            let result = wb
                .runtime
                .block_on(async move { backend.cut_reel(input).await });
            match result {
                Ok(posting) => {
                    crate::workbench::finish_action(
                        wb,
                        &format!(
                            "零切完成：交付 {} 米，损耗 {} 米，转出成本 {}，盘上剩 {} 米",
                            posting.delivered_m,
                            posting.loss_m,
                            posting.cost_out,
                            posting.reel.remaining_length
                        ),
                        Ok(()),
                        true,
                    );
                }
                Err(e) => wb.set_error(format!("零切失败：{e}")),
            }
            cx.notify();
        }));

    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(section_title("选择盘号"))
        .child(reel_picker)
        .child(section_title("切割信息"))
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
                        .text_color(color(theme::TEXT_SECONDARY))
                        .child(selected_summary),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap_4()
                        .child(field("计划长度（米）*", &planned, 180.))
                        .child(field("实际长度（米）*", &actual, 180.)),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap_4()
                        .child(field("损耗（米）", &loss, 180.))
                        .child(field("公差（米）", &tolerance, 180.)),
                )
                .child(div().text_color(color(theme::TEXT_SECONDARY)).child(
                    "实切和计划的偏差超过公差时不会过账；扣减 = 实际 + 损耗，成本按长度比例转出。",
                ))
                .child(submit),
        )
        .into_any_element()
}
