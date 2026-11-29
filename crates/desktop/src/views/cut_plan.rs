//! 切割配盘页：输入销售需求，生成分配到具体盘号的切割方案（规格 27），并可按方案执行零切。
//!
//! 方案由 `core::domain::cutting` 的确定性算法生成；执行时逐刀调用库存服务过账，
//! 每一刀独立幂等键，中途失败不会产生半套库存变化之外的额外账。

use crate::app::CablePilotApp;
use crate::theme::{self, color};
use crate::workbench::Workbench;
use crate::workbench::{clear, field, picker_row, section_title, text_of};
use cablepilot_core::domain::cutting::{
    propose_cut_plan, CutDemand, CutPlan, CutPolicy, Heuristic, ReelSnapshot,
};
use cablepilot_core::domain::ids::{new_id, SkuId};
use cablepilot_core::domain::reel::{CableReel, QualityStatus, ReelStatus};
use gpui_kit::component::button::*;
use gpui_kit::component::input::InputState;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use std::str::FromStr;
use uuid::Uuid;

/// 一条需求输入行：要几根、每根多长。
pub struct DemandRow {
    id: Uuid,
    length: Option<Entity<InputState>>,
    quantity: Option<Entity<InputState>>,
}

#[derive(Default)]
pub struct PlanForm {
    sku_filter: Option<SkuId>,
    demands: Vec<DemandRow>,
    loss_per_cut: Option<Entity<InputState>>,
    min_remnant: Option<Entity<InputState>>,
    best_fit: bool,
    plan: Option<CutPlan>,
}

impl PlanForm {
    pub fn ensure(&mut self, window: &mut Window, cx: &mut Context<CablePilotApp>) {
        if self.loss_per_cut.is_none() {
            self.loss_per_cut = Some(cx.new(|cx| InputState::new(window, cx).default_value("0.3")));
        }
        if self.min_remnant.is_none() {
            self.min_remnant = Some(cx.new(|cx| InputState::new(window, cx).default_value("5")));
        }
        if self.demands.is_empty() {
            self.add_demand(window, cx);
        }
    }

    fn add_demand(&mut self, window: &mut Window, cx: &mut Context<CablePilotApp>) {
        let length = Some(cx.new(|cx| InputState::new(window, cx).placeholder("每根长度，如 120")));
        let quantity = Some(cx.new(|cx| InputState::new(window, cx).default_value("1")));
        self.demands.push(DemandRow {
            id: new_id(),
            length,
            quantity,
        });
    }

    fn remove_demand(
        &mut self,
        row_id: Uuid,
        window: &mut Window,
        cx: &mut Context<CablePilotApp>,
    ) {
        if let Some(index) = self.demands.iter().position(|row| row.id == row_id) {
            let row = self.demands.remove(index);
            let mut length = row.length;
            let mut quantity = row.quantity;
            clear(&mut length, window, cx);
            clear(&mut quantity, window, cx);
        }
    }
}

/// 窗口宽度不小于这个值时，输入区和方案区左右并排。
const WIDE_LAYOUT_MIN_WIDTH: f32 = 1100.;

pub fn render(
    app: &mut CablePilotApp,
    window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let wb = app.workbench.as_mut().unwrap();
    wb.plan.ensure(window, cx);
    let wide = window.viewport_size().width >= px(WIDE_LAYOUT_MIN_WIDTH);

    // 商品筛选（只列盘号管理的商品 + “全部”）。
    let mut sku_picker = div().flex().flex_col().gap_1();
    sku_picker = sku_picker.child(picker_row(
        "plan-sku-all",
        "全部商品".to_string(),
        wb.warehouse.name.clone(),
        wb.plan.sku_filter.is_none(),
        cx,
        |app, _| app.workbench.as_mut().unwrap().plan.sku_filter = None,
    ));
    for sku in wb.skus.iter().filter(|s| s.reel_tracked) {
        let sku_id = sku.id;
        let selected = wb.plan.sku_filter == Some(sku_id);
        sku_picker = sku_picker.child(picker_row(
            SharedString::from(format!("plan-sku-{sku_id}")),
            sku.code.clone(),
            sku.name.clone(),
            selected,
            cx,
            move |app, _| app.workbench.as_mut().unwrap().plan.sku_filter = Some(sku_id),
        ));
    }

    // 需求行。
    let mut demand_rows = div().flex().flex_col().gap_2();
    for row in &wb.plan.demands {
        let (Some(length), Some(quantity)) = (row.length.clone(), row.quantity.clone()) else {
            continue;
        };
        let row_id = row.id;
        demand_rows = demand_rows.child(
            div()
                .flex()
                .flex_row()
                .items_end()
                .gap_2()
                .child(field("每根长度（米）", &length, 180.))
                .child(field("数量（根）", &quantity, 120.))
                .child(
                    Button::new(SharedString::from(format!("plan-remove-{row_id}")))
                        .ghost()
                        .label("删除")
                        .on_click(cx.listener(move |app, _, window, cx| {
                            app.workbench
                                .as_mut()
                                .unwrap()
                                .plan
                                .remove_demand(row_id, window, cx);
                            cx.notify();
                        })),
                ),
        );
    }

    let add_row_button = Button::new("plan-add-demand")
        .label("添加需求行")
        .on_click(cx.listener(|app, _, window, cx| {
            app.workbench.as_mut().unwrap().plan.add_demand(window, cx);
            cx.notify();
        }));

    let (Some(loss_state), Some(min_state)) =
        (wb.plan.loss_per_cut.clone(), wb.plan.min_remnant.clone())
    else {
        return div().into_any_element();
    };
    let best_fit = wb.plan.best_fit;

    let generate = Button::new("plan-generate")
        .primary()
        .label("生成配盘方案")
        .on_click(cx.listener(|app, _, _, cx| {
            let wb = app.workbench.as_mut().unwrap();
            generate_plan(wb, cx);
            cx.notify();
        }));

    let policy_card = div()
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
                .child(field("每刀损耗（米）", &loss_state, 160.))
                .child(field("最小可售余料（米）", &min_state, 180.)),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .text_color(color(theme::TEXT_SECONDARY))
                        .child("分配策略"),
                )
                .child(
                    Button::new("plan-bestfit")
                        .label("最佳适配（余料最少）")
                        .when(best_fit, |b| b.primary())
                        .when(!best_fit, |b| b.ghost())
                        .on_click(cx.listener(|app, _, _, cx| {
                            app.workbench.as_mut().unwrap().plan.best_fit = true;
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("plan-fifo")
                        .label("先进先出")
                        .when(!best_fit, |b| b.primary())
                        .when(best_fit, |b| b.ghost())
                        .on_click(cx.listener(|app, _, _, cx| {
                            app.workbench.as_mut().unwrap().plan.best_fit = false;
                            cx.notify();
                        })),
                ),
        )
        .child(generate);

    // 方案展示。
    let plan_view = match wb.plan.plan.clone() {
        Some(plan) => render_plan(app, plan, cx),
        None => div()
            .text_color(color(theme::TEXT_SECONDARY))
            .child("还没有方案。填好需求和参数后点“生成配盘方案”。")
            .into_any_element(),
    };

    // 左栏输入，右栏方案：宽窗口并排，方案不用滚到页面底部就能核对和执行。
    let left = div()
        .flex()
        .flex_col()
        .gap_2()
        .child(section_title("需求商品"))
        .child(sku_picker)
        .child(section_title("销售需求"))
        .child(demand_rows)
        .child(add_row_button)
        .child(section_title("切割参数"))
        .child(policy_card);
    let right = div()
        .flex()
        .flex_col()
        .gap_2()
        .child(section_title("配盘方案"))
        .child(plan_view);

    let columns = if wide {
        div()
            .flex()
            .flex_row()
            .gap_6()
            .items_start()
            .child(div().w(px(560.)).flex_shrink_0().child(left))
            .child(div().flex_1().child(right))
    } else {
        div().flex().flex_col().gap_2().child(left).child(right)
    };

    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(columns)
        .into_any_element()
}

/// 汇总需求并调用确定性算法生成方案。
fn generate_plan(wb: &mut Workbench, cx: &mut Context<CablePilotApp>) {
    // 先把输入框的值都读出来，避免在遍历时同时借 wb。
    let rows: Vec<(Uuid, String, String)> = wb
        .plan
        .demands
        .iter()
        .map(|row| (row.id, text_of(&row.length, cx), text_of(&row.quantity, cx)))
        .collect();
    let mut demands: Vec<CutDemand> = Vec::new();
    for (row_id, length_text, quantity_text) in rows {
        if length_text.trim().is_empty() {
            continue; // 空行跳过
        }
        let Some(length) = wb.parse_decimal(&length_text, "每根长度") else {
            return;
        };
        if quantity_text.trim().is_empty() {
            wb.set_error("数量不能为空");
            return;
        }
        let quantity = match u32::from_str(quantity_text.trim()) {
            Ok(value) => value,
            Err(_) => {
                wb.set_error(format!("数量不是合法的正整数：{quantity_text}"));
                return;
            }
        };
        if quantity == 0 {
            wb.set_error("数量必须大于 0");
            return;
        }
        let length = match cablepilot_core::domain::quantity::Meters::positive(length, "length") {
            Ok(length) => length,
            Err(e) => {
                wb.set_error(format!("每根长度无效：{e}"));
                return;
            }
        };
        demands.push(CutDemand {
            order_line_id: row_id,
            length,
            quantity,
        });
    }
    if demands.is_empty() {
        wb.set_error("请先填写至少一条需求");
        return;
    }

    let Some(loss) = wb.parse_decimal(&text_of(&wb.plan.loss_per_cut, cx), "每刀损耗") else {
        return;
    };
    let Some(min_remnant) = wb.parse_decimal(&text_of(&wb.plan.min_remnant, cx), "最小可售余料")
    else {
        return;
    };
    let loss = match cablepilot_core::domain::quantity::Meters::new(loss, "policy") {
        Ok(loss) => loss,
        Err(e) => {
            wb.set_error(format!("每刀损耗无效：{e}"));
            return;
        }
    };
    let min_remnant = match cablepilot_core::domain::quantity::Meters::new(min_remnant, "policy") {
        Ok(remnant) => remnant,
        Err(e) => {
            wb.set_error(format!("最小可售余料无效：{e}"));
            return;
        }
    };
    let policy = CutPolicy {
        loss_per_cut: loss,
        min_sellable_remnant: min_remnant,
    };
    let heuristic = if wb.plan.best_fit {
        Heuristic::BestFit
    } else {
        Heuristic::FirstFit
    };

    // 候选盘：已放行、可出库状态、按商品筛选。fifo 按盘号 ID（UUIDv7 时间有序）从小到大。
    let sku_filter = wb.plan.sku_filter;
    let mut candidates: Vec<&CableReel> = wb
        .reels
        .iter()
        .filter(|r| r.quality_status == QualityStatus::Released)
        .filter(|r| {
            matches!(
                r.status,
                ReelStatus::Available | ReelStatus::Reserved | ReelStatus::Picking
            )
        })
        .filter(|r| sku_filter.is_none_or(|sku| r.sku_id == sku))
        .collect();
    candidates.sort_by_key(|r| r.id);

    let snapshots: Vec<ReelSnapshot> = candidates
        .iter()
        .enumerate()
        .map(|(index, reel)| ReelSnapshot {
            reel_id: reel.id,
            reel_code: reel.reel_code.clone(),
            available: reel.available_length(),
            location: wb.warehouse.name.clone(),
            fifo_rank: (index + 1) as u32,
        })
        .collect();

    match propose_cut_plan(&demands, &snapshots, policy, heuristic) {
        Ok(plan) => {
            wb.plan.plan = Some(plan);
            wb.error = None;
            wb.notice = Some("已生成配盘方案，请核对后执行".into());
        }
        Err(e) => wb.set_error(format!("生成方案失败：{e}")),
    }
}

/// 展示方案摘要、每一刀的分配和执行按钮。
fn render_plan(
    _app: &mut CablePilotApp,
    plan: CutPlan,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let feasible_text = if plan.feasible {
        "可行：所有需求都已安排"
    } else {
        "不可行：有需求缺库存"
    };
    let summary = div()
        .flex()
        .flex_row()
        .gap_4()
        .flex_wrap()
        .p_3()
        .rounded_sm()
        .bg(color(if plan.feasible {
            theme::BACKGROUND
        } else {
            theme::WARNING
        }))
        .child(div().font_weight(FontWeight::BOLD).child(feasible_text))
        .child(format!("用盘 {} 盘", plan.reel_count))
        .child(format!("拣货库位 {} 个", plan.pick_location_count))
        .child(format!("废料 {} 米", plan.waste_length))
        .child(format!("可售余料 {} 米", plan.reusable_remnant_length));

    let mut table = div().flex().flex_col().child(plan_row(
        ["盘号", "切割长度(米)", "每刀损耗(米)", "切后剩余(米)"].map(String::from),
        true,
    ));
    for allocation in &plan.allocations {
        table = table.child(plan_row(
            [
                allocation.reel_code.clone(),
                allocation.cut_length.to_string(),
                allocation.loss.to_string(),
                allocation.remaining_after.to_string(),
            ],
            false,
        ));
    }
    if plan.allocations.is_empty() {
        table = table.child(
            div()
                .p_2()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("没有可执行的切割分配。"),
        );
    }

    let mut extra = div().flex().flex_col().gap_1();
    for shortage in &plan.shortages {
        extra = extra.child(
            div()
                .text_color(color(theme::TEXT_SECONDARY))
                .child(format!(
                    "缺口：还差 {} 根（{}）",
                    shortage.missing_count, shortage.message
                )),
        );
    }
    for note in &plan.notes {
        extra = extra.child(
            div()
                .text_color(color(theme::TEXT_SECONDARY))
                .child(note.clone()),
        );
    }

    let execute_button = if plan.feasible && !plan.allocations.is_empty() {
        Button::new("plan-execute")
            .primary()
            .label("按方案执行零切")
            .on_click(cx.listener(|app, _, _, cx| {
                let wb = app.workbench.as_mut().unwrap();
                execute_plan(wb);
                cx.notify();
            }))
            .into_any_element()
    } else {
        div().into_any_element()
    };

    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(summary)
        .child(table)
        .child(extra)
        .child(execute_button)
        .into_any_element()
}

/// 按方案逐刀过账。每一刀失败即停止并报告（已过账的刀都是真实库存变化）。
fn execute_plan(wb: &mut Workbench) {
    let Some(plan) = wb.plan.plan.clone() else {
        return;
    };
    let backend = wb.backend.clone();

    let mut executed = 0usize;
    for allocation in &plan.allocations {
        let input = crate::backend::CutInput {
            reel_id: allocation.reel_id,
            planned_length_m: allocation.cut_length.value(),
            actual_length_m: allocation.cut_length.value(),
            loss_length_m: allocation.loss.value(),
            tolerance_m: rust_decimal::Decimal::ZERO,
        };
        let backend = backend.clone();
        match wb
            .runtime
            .block_on(async move { backend.cut_reel(input).await })
        {
            Ok(_) => executed += 1,
            Err(e) => {
                wb.set_error(format!(
                    "执行到第 {} 刀（盘 {}）失败：{e}。前 {} 刀已过账，修正后请重新生成方案并执行剩余部分。",
                    executed + 1,
                    allocation.reel_code,
                    executed
                ));
                wb.refresh();
                return;
            }
        }
    }

    let notice = format!(
        "配盘执行完成：{} 刀全部过账，废料 {} 米，可售余料 {} 米",
        executed, plan.waste_length, plan.reusable_remnant_length
    );
    wb.plan.plan = None;
    wb.refresh();
    wb.set_notice(notice);
}

fn plan_row(cells: [String; 4], header: bool) -> impl IntoElement {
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
