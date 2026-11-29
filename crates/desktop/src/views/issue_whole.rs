//! 整盘出库页：整盘剩余长度一次性出库（规格 24.3 整盘出库）。
//!
//! 有预留长度的盘不能整盘出库；出库后剩余成本全部转出，不可直接撤销。

use crate::app::CablePilotApp;
use crate::theme::{self, color};
use crate::workbench::{picker_row, section_title};
use cablepilot_core::domain::ids::ReelId;
use cablepilot_core::domain::reel::{CableReel, QualityStatus, ReelStatus};
use gpui_kit::component::button::*;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

#[derive(Default)]
pub struct IssueForm {
    pub selected_reel: Option<ReelId>,
}

fn issuable(reel: &CableReel) -> bool {
    reel.quality_status == QualityStatus::Released
        && matches!(reel.status, ReelStatus::Available | ReelStatus::Picking)
}

pub fn render(
    app: &mut CablePilotApp,
    _window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let wb = app.workbench.as_mut().unwrap();

    if wb.issue.selected_reel.is_none() {
        wb.issue.selected_reel = wb.reels.iter().find(|r| issuable(r)).map(|r| r.id);
    }

    let mut reel_picker = div().flex().flex_col().gap_1();
    let candidates: Vec<&CableReel> = wb.reels.iter().filter(|r| issuable(r)).collect();
    if candidates.is_empty() {
        reel_picker = reel_picker.child(
            div()
                .text_color(color(theme::WARNING))
                .child("没有可整盘出库的盘号（需要已放行且长度大于 0）。"),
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
            "剩余 {} 米 · 成本 {}",
            reel.remaining_length, reel.remaining_cost_value
        );
        let selected = wb.issue.selected_reel == Some(reel_id);
        reel_picker = reel_picker.child(picker_row(
            SharedString::from(format!("issue-reel-{reel_id}")),
            format!("{} · {}", reel.reel_code, sku_name),
            detail,
            selected,
            cx,
            move |app, _| app.workbench.as_mut().unwrap().issue.selected_reel = Some(reel_id),
        ));
    }

    let selected = wb
        .reels
        .iter()
        .find(|r| Some(r.id) == wb.issue.selected_reel)
        .cloned();

    // 有预留的盘不能整盘出库，直接在界面上说明原因。
    let warning = match &selected {
        Some(reel) if !reel.reserved_length.is_zero() => Some(format!(
            "这盘有 {} 米预留长度，必须先取消预留才能整盘出库。",
            reel.reserved_length
        )),
        _ => None,
    };

    let confirm = match &selected {
        Some(reel) => {
            let reel_id = reel.id;
            let reel_code = reel.reel_code.clone();
            let remaining = reel.remaining_length;
            let cost = reel.remaining_cost_value;
            div()
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .p_3()
                        .rounded_sm()
                        .border_1()
                        .border_color(color(theme::WARNING))
                        .child(format!(
                            "整盘出库会把 {} 的全部剩余 {} 米一次性出库，剩余成本 {} 全部转出。此操作不可直接修改，只能用反向单据冲销。",
                            reel_code, remaining, cost
                        )),
                )
                .child(
                    Button::new("issue-whole-confirm")
                        .danger()
                        .label("确认整盘出库")
                        .on_click(cx.listener(move |app, _, _, cx| {
                            let wb = app.workbench.as_mut().unwrap();
                            let backend = wb.backend.clone();
                            let result = wb.runtime.block_on(async move { backend.issue_whole_reel(reel_id).await });
                            match result {
                                Ok(posting) => {
                                    crate::workbench::finish_action(
                                        wb,
                                        &format!(
                                            "整盘出库完成：盘 {}，交付 {} 米，转出成本 {}",
                                            reel_code, posting.delivered_m, posting.cost_out
                                        ),
                                        Ok(()),
                                        true,
                                    );
                                    wb.issue.selected_reel = None;
                                }
                                Err(e) => wb.set_error(format!("整盘出库失败：{e}")),
                            }
                            cx.notify();
                        })),
                )
                .into_any_element()
        }
        None => div().child("请先选择盘号。").into_any_element(),
    };

    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(section_title("选择盘号"))
        .child(reel_picker)
        .child(section_title("确认整盘出库"))
        .when_some(warning, |d, text| {
            d.child(
                div()
                    .p_3()
                    .rounded_sm()
                    .bg(color(theme::WARNING))
                    .child(text),
            )
        })
        .child(confirm)
        .into_any_element()
}
