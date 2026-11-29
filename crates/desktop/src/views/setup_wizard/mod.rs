//! 首次启动使用方式向导。

pub mod state;
pub mod text;

use crate::app::CablePilotApp;
use crate::theme::{self, color};
use cablepilot_core::domain::deployment::DeploymentMode;
use gpui_kit::assets::IconName;
use gpui_kit::component::button::*;
use gpui_kit::component::Icon;
use gpui_kit::component::Selectable as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use state::WizardStep;
use text::{ComparisonRow, OptionText};

const WIDE_LAYOUT_MIN_WIDTH: f32 = 1040.;

pub fn render(
    app: &CablePilotApp,
    window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> impl IntoElement {
    let step = app.wizard.step;
    let wide = window.viewport_size().width >= px(WIDE_LAYOUT_MIN_WIDTH);
    let content_width = (window.viewport_size().width.as_f32() - 32.).min(1120.);
    let mut page = div()
        .w_full()
        .max_w(px(1120.))
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .gap_3()
        .child(header(step));

    if let Some(error) = &app.error {
        page = page.child(error_banner(error));
    }

    let body = match step {
        WizardStep::Choose => options(app, wide, content_width, cx),
        WizardStep::Confirm => confirmation(app, content_width),
        WizardStep::HelpMeDecide => help_me_decide(app, content_width, cx),
    };

    div()
        .id("setup-wizard")
        .size_full()
        .overflow_hidden()
        .p_4()
        .flex()
        .flex_col()
        .child(
            page.child(
                div()
                    .id("setup-wizard-content")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .pt_2()
                    .pr_1()
                    .child(body),
            )
            .child(footer(app, cx)),
        )
}

fn header(step: WizardStep) -> impl IntoElement {
    let (title, description) = match step {
        WizardStep::Choose => (text::TITLE, text::DESCRIPTION),
        WizardStep::Confirm => (text::CONFIRM_TITLE, text::CONFIRM_DESCRIPTION),
        WizardStep::HelpMeDecide => (text::HELP_TITLE, text::HELP_DESCRIPTION),
    };

    div()
        .flex_shrink_0()
        .flex()
        .flex_row()
        .items_start()
        .gap_4()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_size(px(21.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(color(theme::BRAND))
                        .child(title),
                )
                .child(
                    div()
                        .text_size(px(14.))
                        .font_weight(FontWeight::MEDIUM)
                        .child(description),
                ),
        )
}

fn error_banner(error: &str) -> impl IntoElement {
    div()
        .flex_shrink_0()
        .mt_2()
        .px_3()
        .py_2()
        .text_size(px(13.))
        .border_1()
        .border_color(color(theme::WARNING))
        .bg(color(theme::SURFACE))
        .child(error.to_owned())
}

fn options(
    app: &CablePilotApp,
    wide: bool,
    content_width: f32,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let option_width = if wide {
        (content_width - 16.) / 2.
    } else {
        content_width
    };
    let choice = div()
        .w(px(content_width))
        .flex()
        .gap_4()
        .when(wide, |layout| layout.flex_row().items_stretch())
        .when(!wide, |layout| layout.flex_col())
        .child(option_button(
            &text::SOLO,
            DeploymentMode::Solo,
            app.wizard.selected,
            option_width,
            cx,
        ))
        .child(option_button(
            &text::BUSINESS,
            DeploymentMode::Business,
            app.wizard.selected,
            option_width,
            cx,
        ));

    let mut page = div()
        .w(px(content_width))
        .flex()
        .flex_col()
        .gap_4()
        .child(choice)
        .child(
            div().w_full().flex().justify_center().child(
                Button::new("toggle-wizard-details")
                    .accessibility_id("toggle-wizard-details")
                    .compact()
                    .ghost()
                    .label(if app.wizard.details_expanded {
                        text::HIDE_DETAILS
                    } else {
                        text::SHOW_DETAILS
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.wizard.toggle_details();
                        cx.notify();
                    })),
            ),
        );

    if app.wizard.details_expanded {
        page = page.child(comparison(content_width));
    }
    page.into_any_element()
}

fn option_button(
    option: &'static OptionText,
    mode: DeploymentMode,
    selected: Option<DeploymentMode>,
    option_width: f32,
    cx: &mut Context<CablePilotApp>,
) -> Button {
    let is_selected = selected == Some(mode);
    let id = match mode {
        DeploymentMode::Solo => "choose-solo",
        DeploymentMode::Business => "choose-business",
    };
    let content = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_3()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .child(
                    Icon::new(match mode {
                        DeploymentMode::Solo => IconName::HardDrive,
                        DeploymentMode::Business => IconName::Network,
                    })
                    .text_color(color(theme::BRAND)),
                )
                .child(
                    div()
                        .text_size(px(18.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(color(theme::BRAND))
                        .child(option.title),
                ),
        )
        .child(
            div()
                .text_size(px(14.))
                .font_weight(FontWeight::MEDIUM)
                .child(option.subtitle),
        )
        .child(
            div()
                .pt_2()
                .border_t_1()
                .border_color(color(theme::BORDER))
                .text_size(px(13.))
                .text_color(color(theme::TEXT_SECONDARY))
                .child(option.limitation),
        )
        .child(
            div()
                .text_size(px(13.))
                .font_weight(FontWeight::BOLD)
                .text_color(color(if is_selected {
                    theme::ACCENT
                } else {
                    theme::TEXT_SECONDARY
                }))
                .child(if is_selected {
                    text::SELECTED
                } else {
                    text::SELECT
                }),
        );

    Button::new(id)
        .ghost()
        .w(px(option_width))
        .min_w_0()
        .h_auto()
        .items_start()
        .justify_start()
        .p_4()
        .border_1()
        .when(is_selected, |button| {
            button
                .selected(true)
                .toggled(true)
                .border_color(color(theme::ACCENT))
                .bg(color(theme::BACKGROUND))
        })
        .when(!is_selected, |button| {
            button
                .border_color(color(theme::BORDER))
                .bg(color(theme::SURFACE))
        })
        .accessibility_id(id)
        .accessibility_label(text::accessibility_label(mode, is_selected))
        .child(content)
        .on_click(cx.listener(move |this, _, _, cx| {
            this.wizard.select(mode);
            cx.notify();
        }))
}

fn comparison(content_width: f32) -> gpui::Div {
    let mut table = div()
        .w(px(content_width))
        .flex()
        .flex_col()
        .border_1()
        .border_color(color(theme::BORDER))
        .rounded_sm()
        .overflow_hidden()
        .bg(color(theme::SURFACE))
        .child(
            div()
                .p_3()
                .border_b_1()
                .border_color(color(theme::BORDER))
                .text_size(px(16.))
                .font_weight(FontWeight::BOLD)
                .child(text::COMPARE_TITLE),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .bg(color(theme::BACKGROUND))
                .border_b_1()
                .border_color(color(theme::BORDER))
                .child(comparison_cell("对比项", true, 26.))
                .child(comparison_cell("仅此电脑使用 · Solo", true, 37.))
                .child(comparison_cell("多台电脑/多人协作 · Business", true, 37.)),
        );

    for row in text::COMPARISON {
        table = table.child(comparison_row(&row));
    }
    table
}

fn comparison_row(row: &ComparisonRow) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .items_stretch()
        .border_b_1()
        .border_color(color(theme::BORDER))
        .child(comparison_cell(row.label, true, 26.))
        .child(comparison_cell(row.solo, false, 37.))
        .child(comparison_cell(row.business, false, 37.))
}

fn comparison_cell(value: &str, emphasized: bool, width_percent: f32) -> impl IntoElement {
    div()
        .w(relative(width_percent / 100.))
        .min_w_0()
        .px_3()
        .py_2()
        .border_r_1()
        .border_color(color(theme::BORDER))
        .text_size(px(13.))
        .when(emphasized, |cell| cell.font_weight(FontWeight::BOLD))
        .child(value.to_owned())
}

fn confirmation(app: &CablePilotApp, content_width: f32) -> AnyElement {
    let Some(mode) = app.wizard.selected else {
        return div().into_any_element();
    };
    let option = match mode {
        DeploymentMode::Solo => &text::SOLO,
        DeploymentMode::Business => &text::BUSINESS,
    };

    div()
        .w(px(content_width))
        .flex()
        .flex_col()
        .gap_4()
        .child(
            div()
                .p_5()
                .flex()
                .flex_col()
                .gap_3()
                .border_1()
                .border_color(color(theme::ACCENT))
                .rounded_sm()
                .bg(color(theme::SURFACE))
                .child(
                    div()
                        .text_size(px(20.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(color(theme::BRAND))
                        .child(option.title),
                )
                .child(
                    div()
                        .text_size(px(15.))
                        .font_weight(FontWeight::MEDIUM)
                        .child(text::confirmation(mode)),
                )
                .child(
                    div()
                        .p_3()
                        .border_l_2()
                        .border_color(color(theme::WARNING))
                        .bg(color(theme::BACKGROUND))
                        .text_size(px(14.))
                        .font_weight(FontWeight::BOLD)
                        .child(option.limitation),
                ),
        )
        .into_any_element()
}

fn help_me_decide(
    app: &CablePilotApp,
    content_width: f32,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let answers = [
        app.wizard.answers.second_computer_needs_same_data,
        app.wizard.answers.multiple_sites_share_stock,
        app.wizard.answers.remote_access_needed,
    ];
    let mut panel = div()
        .w(px(content_width))
        .flex()
        .flex_col()
        .border_1()
        .border_color(color(theme::BORDER))
        .bg(color(theme::SURFACE));
    for (i, question) in text::HELP_QUESTIONS.iter().enumerate() {
        panel = panel.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_3()
                .p_3()
                .border_b_1()
                .border_color(color(theme::BORDER))
                .child(div().flex_1().text_size(px(14.)).child(*question))
                .child(answer_buttons(i, answers[i], cx)),
        );
    }

    let recommendation = match app.wizard.answers.recommendation() {
        Some(mode) => text::recommendation(mode),
        None => text::ANSWER_ALL,
    };
    panel
        .child(
            div()
                .p_3()
                .text_size(px(14.))
                .font_weight(FontWeight::MEDIUM)
                .child(recommendation),
        )
        .into_any_element()
}

fn answer_buttons(
    index: usize,
    answer: Option<bool>,
    cx: &mut Context<CablePilotApp>,
) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .gap_1()
        .flex_shrink_0()
        .child(
            Button::new(("help-yes", index))
                .accessibility_id(format!("help-yes-{index}"))
                .accessibility_label(format!("{} 是", text::HELP_QUESTIONS[index]))
                .compact()
                .label("是")
                .toggled(answer == Some(true))
                .when(answer == Some(true), |button| button.primary())
                .when(answer != Some(true), |button| button.ghost())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.wizard.set_answer(index, true);
                    cx.notify();
                })),
        )
        .child(
            Button::new(("help-no", index))
                .accessibility_id(format!("help-no-{index}"))
                .accessibility_label(format!("{} 否", text::HELP_QUESTIONS[index]))
                .compact()
                .label("否")
                .toggled(answer == Some(false))
                .when(answer == Some(false), |button| button.primary())
                .when(answer != Some(false), |button| button.ghost())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.wizard.set_answer(index, false);
                    cx.notify();
                })),
        )
}

fn footer(app: &CablePilotApp, cx: &mut Context<CablePilotApp>) -> impl IntoElement {
    let exit = Button::new("exit-wizard")
        .accessibility_id("exit-wizard")
        .compact()
        .ghost()
        .label(text::EXIT)
        .on_click(|_, _, cx| cx.quit());

    match app.wizard.step {
        WizardStep::Choose => div()
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_3()
            .pt_3()
            .border_t_1()
            .border_color(color(theme::BORDER))
            .child(
                Button::new("help-me-decide")
                    .accessibility_id("help-me-decide")
                    .compact()
                    .ghost()
                    .label(text::HELP)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.wizard.open_help();
                        cx.notify();
                    })),
            )
            .child(exit),
        WizardStep::HelpMeDecide => div()
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_3()
            .pt_3()
            .border_t_1()
            .border_color(color(theme::BORDER))
            .child(
                Button::new("back")
                    .accessibility_id("back")
                    .compact()
                    .ghost()
                    .label(text::BACK)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.wizard.back_to_choose();
                        cx.notify();
                    })),
            )
            .child(exit),
        WizardStep::Confirm => div()
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .justify_end()
            .flex_wrap()
            .gap_2()
            .pt_3()
            .border_t_1()
            .border_color(color(theme::BORDER))
            .child(exit)
            .child(
                Button::new("back")
                    .accessibility_id("back")
                    .compact()
                    .ghost()
                    .label(text::BACK_TO_MODIFY)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.wizard.back_to_choose();
                        cx.notify();
                    })),
            )
            .child(
                Button::new("confirm")
                    .accessibility_id("confirm")
                    .primary()
                    .compact()
                    .label(text::CONFIRM)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.confirm_mode();
                        cx.notify();
                    })),
            ),
    }
}
