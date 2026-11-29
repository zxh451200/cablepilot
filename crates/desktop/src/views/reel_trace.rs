//! 盘号追溯、盘点调整与对账页（规格 23.8、24.5）。
//!
//! 盘点调整按实测剩余长度过账；对账是只读操作，不会修改任何数据。

use crate::app::CablePilotApp;
use crate::theme::{self, color};
use crate::workbench::{clear, field, picker_row, section_title, text_of};
use cablepilot_core::domain::ids::ReelId;
use cablepilot_core::domain::reel::CableReel;
use cablepilot_core::repository::ReelEvent;
use cablepilot_core::services::inventory::ReelReconciliation;
use gpui_kit::component::button::*;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_decimal::Decimal;
use time::format_description::well_known::Rfc3339;

#[derive(Default)]
pub struct TraceForm {
    pub selected_reel: Option<ReelId>,
    pub events: Option<Vec<ReelEvent>>,
    pub reconciliation: Option<ReelReconciliation>,
    counted_length: Option<Entity<InputState>>,
    reason: Option<Entity<InputState>>,
    _counted_subscription: Option<Subscription>,
}

impl TraceForm {
    pub fn ensure(&mut self, window: &mut Window, cx: &mut Context<CablePilotApp>) {
        if self.counted_length.is_none() {
            let counted_length =
                cx.new(|cx| InputState::new(window, cx).placeholder("现场实测剩余，0 表示无剩余"));
            let view = cx.weak_entity();
            let subscription =
                cx.subscribe(&counted_length, move |_, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        let _ = view.update(cx, |_, cx| cx.notify());
                    }
                });
            self.counted_length = Some(counted_length);
            self._counted_subscription = Some(subscription);
        }
        if self.reason.is_none() {
            self.reason =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("必填，如 月末实盘复核")));
        }
    }
}

pub fn render(
    app: &mut CablePilotApp,
    window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let Some(wb) = app.workbench.as_mut() else {
        return div().into_any_element();
    };
    wb.trace.ensure(window, cx);

    let mut reel_picker = div().flex().flex_col().gap_1();
    if wb.reels.is_empty() {
        reel_picker = reel_picker.child(
            div()
                .text_color(color(theme::WARNING))
                .child("还没有盘号。"),
        );
    }
    for reel in &wb.reels {
        let reel_id = reel.id;
        let detail = format!(
            "剩余 {} 米 · 库位 {} · {}",
            reel.remaining_length,
            crate::views::reel_table::reel_location_label(reel, &wb.warehouse_locations),
            status_text(reel)
        );
        let selected = wb.trace.selected_reel == Some(reel_id);
        reel_picker = reel_picker.child(picker_row(
            SharedString::from(format!("trace-reel-{reel_id}")),
            reel.reel_code.clone(),
            detail,
            selected,
            cx,
            move |app, _| {
                let Some(wb) = app.workbench.as_mut() else {
                    return;
                };
                wb.trace.selected_reel = Some(reel_id);
                wb.trace.events = None;
                wb.trace.reconciliation = None;
            },
        ));
    }

    let selected = wb
        .reels
        .iter()
        .find(|reel| Some(reel.id) == wb.trace.selected_reel)
        .cloned();
    let counted_text = text_of(&wb.trace.counted_length, cx);
    let difference_hint = selected.as_ref().and_then(|reel| {
        let text = counted_text.trim();
        if text.is_empty() {
            return None;
        }
        Some(match parse_counted_length(text) {
            Ok(counted) => difference_hint(reel.remaining_length.value(), counted),
            Err(message) => message.to_string(),
        })
    });
    let (Some(counted_length), Some(reason)) =
        (wb.trace.counted_length.clone(), wb.trace.reason.clone())
    else {
        return div().into_any_element();
    };

    let adjustment_form = match selected {
        Some(reel) => div()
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
                    .child(format!(
                        "已选 {}：账面剩余 {} 米",
                        reel.reel_code, reel.remaining_length
                    )),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap_4()
                    .child(field("实测长度（米）*", &counted_length, 160.))
                    .child(field("调整原因*", &reason, 300.)),
            )
            .when_some(difference_hint, |this, hint| {
                this.child(
                    div()
                        .p_2()
                        .bg(color(theme::WARNING))
                        .font_weight(FontWeight::BOLD)
                        .child(hint),
                )
            })
            .child(
                Button::new("trace-adjust-submit")
                    .danger()
                    .label("确认盘点调整")
                    .on_click(cx.listener(|app, _, window, cx| {
                        let Some(wb) = app.workbench.as_mut() else {
                            return;
                        };
                        let Some(reel_id) = wb.trace.selected_reel else {
                            wb.set_error("请先选择盘号");
                            cx.notify();
                            return;
                        };
                        let Some(reel) = wb.reels.iter().find(|reel| reel.id == reel_id).cloned()
                        else {
                            wb.set_error("所选盘号已不存在，请重新选择");
                            cx.notify();
                            return;
                        };
                        let counted_text = text_of(&wb.trace.counted_length, cx);
                        let counted = match parse_counted_length(&counted_text) {
                            Ok(counted) => counted,
                            Err(message) => {
                                wb.set_error(message);
                                cx.notify();
                                return;
                            }
                        };
                        let reason = text_of(&wb.trace.reason, cx);
                        let reason = reason.trim();
                        if reason.is_empty() {
                            wb.set_error("调整原因不能为空");
                            cx.notify();
                            return;
                        }

                        let book_length = reel.remaining_length.value();
                        let delta = counted - book_length;
                        let backend = wb.backend.clone();
                        let result = wb.runtime.block_on(async move {
                            backend
                                .adjust_reel(reel_id, counted, reason.to_string())
                                .await
                        });
                        match result {
                            Ok(_) => {
                                wb.error = None;
                                wb.refresh();
                                wb.trace.events = None;
                                wb.trace.reconciliation = None;

                                let backend = wb.backend.clone();
                                let history = wb
                                    .runtime
                                    .block_on(async move { backend.reel_history(reel_id).await });
                                match history {
                                    Ok(events) => wb.trace.events = Some(events),
                                    Err(e) => wb.set_error(format!("刷新盘号事件失败：{e}")),
                                }

                                let backend = wb.backend.clone();
                                let reconciliation = wb
                                    .runtime
                                    .block_on(async move { backend.reconcile_reel(reel_id).await });
                                match reconciliation {
                                    Ok(reconciliation) => {
                                        wb.trace.reconciliation = Some(reconciliation);
                                    }
                                    Err(e) if wb.error.is_none() => {
                                        wb.set_error(format!("刷新对账结果失败：{e}"))
                                    }
                                    Err(_) => {}
                                }

                                let notice =
                                    adjustment_notice(&reel.reel_code, book_length, counted, delta);
                                if wb.error.is_none() {
                                    wb.set_notice(notice);
                                } else if let Some(error) = wb.error.clone() {
                                    wb.set_error(format!("{notice}；但{error}"));
                                }
                                clear(&mut wb.trace.counted_length, window, cx);
                                clear(&mut wb.trace.reason, window, cx);
                            }
                            Err(e) => wb.set_error(format!("盘点调整失败：{e}")),
                        }
                        cx.notify();
                    })),
            )
            .into_any_element(),
        None => div()
            .text_color(color(theme::TEXT_SECONDARY))
            .child("请先选择盘号，再录入实测长度和调整原因。")
            .into_any_element(),
    };

    let query_buttons = div()
        .flex()
        .flex_row()
        .gap_2()
        .child(
            Button::new("trace-query")
                .primary()
                .label("查询盘号事件")
                .on_click(cx.listener(|app, _, _, cx| {
                    let Some(wb) = app.workbench.as_mut() else {
                        return;
                    };
                    let Some(reel_id) = wb.trace.selected_reel else {
                        wb.set_error("请先选择盘号");
                        cx.notify();
                        return;
                    };
                    let backend = wb.backend.clone();
                    let result = wb
                        .runtime
                        .block_on(async move { backend.reel_history(reel_id).await });
                    match result {
                        Ok(events) => {
                            wb.trace.events = Some(events);
                            wb.trace.reconciliation = None;
                            wb.error = None;
                            wb.notice = None;
                        }
                        Err(e) => wb.set_error(format!("查询失败：{e}")),
                    }
                    cx.notify();
                })),
        )
        .child(
            Button::new("trace-reconcile")
                .label("对账校验")
                .on_click(cx.listener(|app, _, _, cx| {
                    let Some(wb) = app.workbench.as_mut() else {
                        return;
                    };
                    let Some(reel_id) = wb.trace.selected_reel else {
                        wb.set_error("请先选择盘号");
                        cx.notify();
                        return;
                    };
                    let backend = wb.backend.clone();
                    let result = wb
                        .runtime
                        .block_on(async move { backend.reconcile_reel(reel_id).await });
                    match result {
                        Ok(reconciliation) => {
                            wb.trace.reconciliation = Some(reconciliation);
                            wb.trace.events = None;
                            wb.error = None;
                            wb.notice = None;
                        }
                        Err(e) => wb.set_error(format!("对账失败：{e}")),
                    }
                    cx.notify();
                })),
        );

    let events_view = match &wb.trace.events {
        Some(events) => render_events(events),
        None => div().into_any_element(),
    };
    let reconcile_view = match &wb.trace.reconciliation {
        Some(reconciliation) => render_reconciliation(reconciliation),
        None => div().into_any_element(),
    };

    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(section_title("盘点调整"))
        .child(adjustment_form)
        .child(section_title("选择盘号"))
        .child(reel_picker)
        .child(query_buttons)
        .child(events_view)
        .child(reconcile_view)
        .into_any_element()
}

fn parse_counted_length(text: &str) -> Result<Decimal, &'static str> {
    let text = text.trim();
    if text.is_empty() {
        return Err("实测长度不能为空");
    }
    let counted = text
        .parse::<Decimal>()
        .map_err(|_| "实测长度不是合法的数字")?;
    if counted < Decimal::ZERO {
        return Err("实测长度不能小于 0");
    }
    Ok(counted)
}

fn difference_hint(book_length: Decimal, counted: Decimal) -> String {
    let delta = counted - book_length;
    if delta.is_zero() {
        return format!(
            "提交前提示：实测与账面一致，差异 0 米（{} 米 → {} 米），仅记录盘点原因。",
            book_length.normalize(),
            counted.normalize()
        );
    }
    if delta > Decimal::ZERO {
        format!(
            "提交前提示：盘盈 {} 米（账面 {} 米 → 实测 {} 米）。",
            delta.normalize(),
            book_length.normalize(),
            counted.normalize()
        )
    } else {
        format!(
            "提交前提示：盘亏 {} 米（账面 {} 米 → 实测 {} 米）。",
            (-delta).normalize(),
            book_length.normalize(),
            counted.normalize()
        )
    }
}

fn adjustment_notice(
    reel_code: &str,
    book_length: Decimal,
    counted: Decimal,
    delta: Decimal,
) -> String {
    if delta.is_zero() {
        format!(
            "盘点完成：盘 {} 无长度差异（0 米），实测 {} 米。",
            reel_code,
            counted.normalize()
        )
    } else if delta > Decimal::ZERO {
        format!(
            "盘点完成：盘 {} 盘盈 {} 米（账面 {} 米 → 实测 {} 米）。",
            reel_code,
            delta.normalize(),
            book_length.normalize(),
            counted.normalize()
        )
    } else {
        format!(
            "盘点完成：盘 {} 盘亏 {} 米（账面 {} 米 → 实测 {} 米）。",
            reel_code,
            (-delta).normalize(),
            book_length.normalize(),
            counted.normalize()
        )
    }
}

fn status_text(reel: &CableReel) -> String {
    let quality = match reel.quality_status {
        cablepilot_core::domain::reel::QualityStatus::Released => "已放行",
        cablepilot_core::domain::reel::QualityStatus::Pending => "待检",
        cablepilot_core::domain::reel::QualityStatus::Quarantined => "隔离",
        cablepilot_core::domain::reel::QualityStatus::Rejected => "拒收",
    };
    format!("质检 {quality}")
}

fn event_type_text(event_type: &str) -> &'static str {
    match event_type {
        "received" => "入库",
        "cut" => "零切",
        "issued_whole" => "整盘出库",
        "adjusted" => "盘点调整",
        _other => "其它",
    }
}

fn render_events(events: &[ReelEvent]) -> AnyElement {
    let mut table = div().flex().flex_col().child(event_row(
        ["时间", "事件", "长度变化(米)", "损耗(米)", "来源单据"].map(String::from),
        true,
    ));
    for event in events {
        table = table.child(event_row(
            [
                event.occurred_at.format(&Rfc3339).unwrap_or_default(),
                event_type_text(&event.event_type).to_string(),
                event.length_delta_m.to_string(),
                event.loss_length_m.to_string(),
                event.source_document_type.clone(),
            ],
            false,
        ));
    }
    if events.is_empty() {
        table = table.child(
            div()
                .p_2()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("这个盘还没有事件。"),
        );
    }

    div()
        .flex()
        .flex_col()
        .gap_2()
        .mt_2()
        .child(section_title("盘号事件"))
        .child(table)
        .into_any_element()
}

fn render_reconciliation(r: &ReelReconciliation) -> AnyElement {
    let verdict = if r.consistent {
        div()
            .font_weight(FontWeight::BOLD)
            .text_color(color(theme::ACCENT))
            .child("对账一致：四处数据完全吻合")
    } else {
        div()
            .font_weight(FontWeight::BOLD)
            .bg(color(theme::WARNING))
            .child("对账不一致，请检查数据")
    };

    div()
        .flex()
        .flex_col()
        .gap_2()
        .mt_2()
        .p_3()
        .rounded_sm()
        .border_1()
        .border_color(color(theme::BORDER))
        .child(section_title("对账结果"))
        .child(verdict)
        .child(format!("当前记录剩余：{} 米", r.recorded_remaining_m))
        .child(format!("按盘号事件重算：{} 米", r.rebuilt_from_events_m))
        .child(format!("按库存流水重算：{} 米", r.rebuilt_from_ledger_m))
        .child(format!("余额投影：{} 米", r.balance_on_hand))
        .into_any_element()
}

fn event_row(cells: [String; 5], header: bool) -> impl IntoElement {
    let mut row = div()
        .flex()
        .flex_row()
        .bg(color(if header {
            theme::BACKGROUND
        } else {
            theme::SURFACE
        }))
        .when(header, |d| d.font_weight(FontWeight::BOLD));
    for cell in cells {
        row = row.child(
            div()
                .flex_1()
                .px_2()
                .py_0p5()
                .border_b_1()
                .border_color(color(theme::BORDER))
                .child(cell),
        );
    }
    row
}

#[cfg(test)]
mod tests {
    use super::*;

    #[::core::prelude::v1::test]
    fn counted_length_accepts_zero_and_rejects_invalid_values() {
        assert_eq!(parse_counted_length(" 0 "), Ok(Decimal::ZERO));
        assert_eq!(parse_counted_length("12.5"), Ok(Decimal::new(125, 1)));
        assert!(parse_counted_length("").is_err());
        assert!(parse_counted_length("abc").is_err());
        assert!(parse_counted_length("-0.1").is_err());
    }

    #[::core::prelude::v1::test]
    fn difference_hint_identifies_gain_loss_and_match() {
        assert!(difference_hint(Decimal::new(100, 0), Decimal::new(120, 0)).contains("盘盈 20 米"));
        assert!(difference_hint(Decimal::new(100, 0), Decimal::ZERO).contains("盘亏 100 米"));
        assert!(difference_hint(Decimal::new(100, 0), Decimal::new(100, 0)).contains("差异 0 米"));
    }
}
