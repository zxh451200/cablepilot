//! AI 只读工具面板：预注册工具、权限检查、参数表单、结果与审计来源说明。

use crate::app::CablePilotApp;
use crate::theme::{self, color};
use crate::workbench::{field, picker_row, section_title};
use cablepilot_core::ai::{AiTool, AiToolResult};
use cablepilot_core::domain::identity::permission;
use gpui_kit::base::Disableable;
use gpui_kit::component::button::*;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::*;
use rust_decimal::Decimal;
use std::str::FromStr;

#[derive(Default)]
pub struct AiForm {
    catalog: Vec<AiTool>,
    catalog_loaded: bool,
    selected_tool: Option<String>,
    reel_prefix: Option<Entity<InputState>>,
    length: Option<Entity<InputState>>,
    quantity: Option<Entity<InputState>>,
    loss: Option<Entity<InputState>>,
    remnant: Option<Entity<InputState>>,
    heuristic: Option<Entity<InputState>>,
    subscriptions: Vec<Subscription>,
    result: Option<AiToolResult>,
    error: Option<String>,
}

impl AiForm {
    fn ensure(&mut self, window: &mut Window, cx: &mut Context<CablePilotApp>) {
        let fields = [
            ("输入盘号或前缀", &mut self.reel_prefix),
            ("每根长度（米）", &mut self.length),
            ("根数", &mut self.quantity),
            ("每次切割损耗（米）", &mut self.loss),
            ("最小可售余料（米）", &mut self.remnant),
            ("best_fit 或 first_fit", &mut self.heuristic),
        ];
        for (placeholder, slot) in fields {
            if slot.is_some() {
                continue;
            }
            let state = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
            let subscription = cx.subscribe(&state, move |_, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            });
            self.subscriptions.push(subscription);
            *slot = Some(state);
        }
    }

    fn parameters(
        &self,
        tool: &str,
        cx: &Context<CablePilotApp>,
    ) -> Result<serde_json::Value, String> {
        match tool {
            "inventory_summary" | "orders_overview" | "finance_overview" => {
                Ok(serde_json::json!({}))
            }
            "reel_lookup" => {
                let prefix = input_text(&self.reel_prefix, cx).trim().to_string();
                if prefix.is_empty() {
                    return Err("请输入盘号或盘号前缀".into());
                }
                Ok(serde_json::json!({ "reel_code_prefix": prefix }))
            }
            "cut_plan_draft" => {
                let length = input_text(&self.length, cx).trim().to_string();
                let quantity = input_text(&self.quantity, cx).trim().to_string();
                let loss = input_text(&self.loss, cx).trim().to_string();
                let remnant = input_text(&self.remnant, cx).trim().to_string();
                let heuristic = input_text(&self.heuristic, cx).trim().to_string();
                parse_cut_parameters(&length, &quantity, &loss, &remnant, &heuristic)
            }
            other => Err(format!("暂不支持工具 {other}")),
        }
    }
}

fn input_text(state: &Option<Entity<InputState>>, cx: &Context<CablePilotApp>) -> String {
    state
        .as_ref()
        .map(|state| state.read(cx).value().to_string())
        .unwrap_or_default()
}

pub fn parse_cut_parameters(
    length: &str,
    quantity: &str,
    loss: &str,
    remnant: &str,
    heuristic: &str,
) -> Result<serde_json::Value, String> {
    let length = Decimal::from_str(length).map_err(|_| "每根长度必须是有效数字".to_string())?;
    if length <= Decimal::ZERO {
        return Err("每根长度必须大于 0".into());
    }
    let quantity = quantity
        .parse::<u64>()
        .map_err(|_| "根数必须是正整数".to_string())?;
    if quantity == 0 {
        return Err("根数必须大于 0".into());
    }
    let loss = parse_optional_decimal(loss, "切割损耗")?;
    let remnant = parse_optional_decimal(remnant, "最小可售余料")?;
    let heuristic = if heuristic.is_empty() {
        "best_fit".to_string()
    } else {
        heuristic.to_string()
    };
    if !matches!(heuristic.as_str(), "best_fit" | "first_fit") {
        return Err("配盘策略只能使用 best_fit 或 first_fit".into());
    }
    let mut params = serde_json::json!({
        "length_m": length.to_string(),
        "quantity": quantity,
        "heuristic": heuristic,
    });
    if let Some(loss) = loss {
        params["loss_per_cut_m"] = serde_json::json!(loss.to_string());
    }
    if let Some(remnant) = remnant {
        params["min_sellable_remnant_m"] = serde_json::json!(remnant.to_string());
    }
    Ok(params)
}

fn parse_optional_decimal(value: &str, label: &str) -> Result<Option<Decimal>, String> {
    if value.is_empty() {
        return Ok(None);
    }
    let value = Decimal::from_str(value).map_err(|_| format!("{label}必须是有效数字"))?;
    if value < Decimal::ZERO {
        return Err(format!("{label}不能小于 0"));
    }
    Ok(Some(value))
}

fn tool_label(name: &str) -> &'static str {
    match name {
        "inventory_summary" => "库存汇总",
        "reel_lookup" => "盘号查询",
        "orders_overview" => "订单汇总",
        "finance_overview" => "财务汇总",
        "cut_plan_draft" => "配盘建议草稿",
        _ => "未知工具",
    }
}

fn permission_label(permission: &str) -> &'static str {
    match permission {
        permission::INVENTORY_VIEW => "查看库存",
        permission::FINANCE_VIEW => "查看财务",
        permission::AI_INVOKE => "调用 AI 工具",
        _ => "业务权限",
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
    wb.ai_form.ensure(window, cx);
    if !wb.ai_form.catalog_loaded {
        let backend = wb.backend.clone();
        let result = wb.runtime.block_on(backend.ai_tools());
        match result {
            Ok(catalog) => wb.ai_form.catalog = catalog,
            Err(error) => wb.ai_form.error = Some(format!("无法加载 AI 工具目录：{error}")),
        }
        wb.ai_form.catalog_loaded = true;
    }

    let access = wb.access.clone();
    let catalog = wb.ai_form.catalog.clone();
    let selected = wb
        .ai_form
        .selected_tool
        .clone()
        .or_else(|| catalog.first().map(|tool| tool.name.clone()));
    if wb.ai_form.selected_tool.is_none() {
        wb.ai_form.selected_tool = selected.clone();
    }
    let selected_tool = selected
        .as_ref()
        .and_then(|name| catalog.iter().find(|tool| &tool.name == name));
    let result = wb.ai_form.result.clone();
    let error = wb.ai_form.error.clone();

    let mut tool_list = div().flex().flex_col().gap_1().w(px(252.)).flex_shrink_0();
    for tool in &catalog {
        let name = tool.name.clone();
        let allowed = tool.read_only && access.can(&tool.required_permission);
        let detail = if !tool.read_only {
            "写工具未开放".to_string()
        } else if !allowed {
            format!("缺少{}权限", permission_label(&tool.required_permission))
        } else {
            tool.description.clone()
        };
        tool_list = tool_list.child(picker_row(
            format!("ai-tool-{}", tool.name),
            tool_label(&tool.name).to_string(),
            detail,
            selected.as_ref() == Some(&tool.name),
            cx,
            move |app, _| {
                let Some(wb) = app.workbench.as_mut() else {
                    return;
                };
                if !wb.ai_form.catalog.iter().any(|tool| {
                    tool.name == name && tool.read_only && wb.access.can(&tool.required_permission)
                }) {
                    wb.ai_form.error = Some("当前账号无权调用此工具".into());
                    return;
                }
                wb.ai_form.selected_tool = Some(name.clone());
                wb.ai_form.result = None;
                wb.ai_form.error = None;
            },
        ));
    }
    if catalog.is_empty() {
        tool_list = tool_list.child(
            div()
                .p_3()
                .text_sm()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("没有可用的 AI 工具"),
        );
    }

    let mut form = div()
        .flex()
        .flex_col()
        .gap_3()
        .p_3()
        .border_1()
        .border_color(color(theme::BORDER))
        .rounded(px(8.))
        .bg(color(theme::SURFACE));
    if let Some(tool) = selected_tool {
        let can_invoke = tool.read_only && access.can(&tool.required_permission);
        form = form
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .font_weight(FontWeight::BOLD)
                            .child(tool_label(&tool.name)),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(color(theme::TEXT_SECONDARY))
                            .child(format!(
                                "只读 · 需要{}",
                                permission_label(&tool.required_permission)
                            )),
                    ),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(color(theme::TEXT_SECONDARY))
                    .child(tool.description.clone()),
            );
        match tool.name.as_str() {
            "reel_lookup" => {
                form = form.child(field(
                    "盘号前缀",
                    wb.ai_form.reel_prefix.as_ref().unwrap(),
                    320.,
                ));
            }
            "cut_plan_draft" => {
                form = form
                    .child(field("每根长度", wb.ai_form.length.as_ref().unwrap(), 150.))
                    .child(field("根数", wb.ai_form.quantity.as_ref().unwrap(), 150.))
                    .child(field("切割损耗", wb.ai_form.loss.as_ref().unwrap(), 150.))
                    .child(field(
                        "最小余料",
                        wb.ai_form.remnant.as_ref().unwrap(),
                        150.,
                    ))
                    .child(field(
                        "配盘策略",
                        wb.ai_form.heuristic.as_ref().unwrap(),
                        180.,
                    ));
            }
            _ => {
                form = form.child(
                    div()
                        .text_sm()
                        .text_color(color(theme::TEXT_SECONDARY))
                        .child("此工具不需要参数，将按当前账号的授权范围汇总数据。"),
                );
            }
        }
        let mut invoke = Button::new("ai-invoke")
            .label("运行只读查询")
            .primary()
            .compact()
            .disabled(!can_invoke);
        if can_invoke {
            invoke = invoke.on_click(cx.listener(move |app, _, _, cx| {
                let Some(wb) = app.workbench.as_mut() else {
                    return;
                };
                let Some(name) = wb.ai_form.selected_tool.clone() else {
                    return;
                };
                let params = match wb.ai_form.parameters(&name, cx) {
                    Ok(params) => params,
                    Err(error) => {
                        wb.ai_form.error = Some(error);
                        cx.notify();
                        return;
                    }
                };
                let backend = wb.backend.clone();
                let runtime = wb.runtime.clone();
                match runtime.block_on(backend.invoke_ai_tool(&name, params)) {
                    Ok(result) => {
                        wb.ai_form.result = Some(result);
                        wb.ai_form.error = None;
                    }
                    Err(error) => {
                        wb.ai_form.result = None;
                        wb.ai_form.error = Some(format!("查询失败：{error}"));
                    }
                }
                cx.notify();
            }));
        }
        form = form.child(div().flex().flex_row().child(invoke));
    }

    let mut result_panel = div()
        .flex()
        .flex_col()
        .gap_2()
        .mt_3()
        .p_3()
        .border_1()
        .border_color(color(theme::BORDER))
        .rounded(px(8.))
        .bg(color(theme::SURFACE));
    if let Some(result) = result {
        let json =
            serde_json::to_string_pretty(&result.data).unwrap_or_else(|_| "结果格式错误".into());
        result_panel = result_panel
            .child(section_title("查询结果"))
            .child(div().font_weight(FontWeight::BOLD).child(result.summary))
            .child(
                div()
                    .max_h(px(300.))
                    .overflow_y_scrollbar()
                    .p_2()
                    .rounded(px(6.))
                    .bg(color(theme::BACKGROUND))
                    .font_family("monospace")
                    .text_xs()
                    .child(json),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(color(theme::TEXT_SECONDARY))
                    .child(format!(
                        "来源：{}业务服务；工具 {}；调用已写入审计。",
                        wb.mode_label, result.tool
                    )),
            );
    } else {
        result_panel = result_panel.child(section_title("查询结果")).child(
            div()
                .py_4()
                .text_sm()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("选择工具并运行查询后，在这里查看结果。"),
        );
    }

    let mut page = div()
        .flex()
        .flex_col()
        .gap_3()
        .p_4()
        .text_size(px(13.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .text_xl()
                        .font_weight(FontWeight::BOLD)
                        .child("AI 只读助手"),
                )
                .child(
                    div()
                        .text_sm()
                        .text_color(color(theme::TEXT_SECONDARY))
                        .child("仅调用预注册业务工具，不执行任意 SQL，不修改库存或财务。"),
                ),
        );
    if let Some(error) = error {
        page = page.child(
            div()
                .p_2()
                .rounded(px(6.))
                .bg(color(theme::WARNING).opacity(0.16))
                .text_color(color(theme::TEXT))
                .text_sm()
                .child(error),
        );
    }
    page.child(
        div()
            .flex()
            .flex_row()
            .gap_3()
            .min_w_0()
            .child(tool_list)
            .child(div().flex_1().min_w_0().child(form).child(result_panel)),
    )
    .into_any_element()
}
