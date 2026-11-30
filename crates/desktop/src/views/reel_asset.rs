//! 盘具资产：紧凑的列表 / 明细分栏，借还、遗失、报废与押金均走后端服务。

use crate::app::CablePilotApp;
use crate::backend::{
    CreateReelAssetInput, PendingWrite, ReelAssetPartnerOption, TransitionReelAssetInput,
    UpdateReelAssetSettingsInput,
};
use crate::theme::{self, color};
use crate::workbench::{
    clear, field, finish_action, picker_row, section_title, text_of, Workbench,
};
use cablepilot_core::domain::identity::permission;
use cablepilot_core::domain::partner::PartnerStatus;
use cablepilot_core::domain::reel_asset::{
    ReelAssetAction, ReelAssetEventKind, ReelAssetState, ReelAssetStatus,
};
use cablepilot_core::AppError;
use gpui_kit::base::Disableable;
use gpui_kit::component::button::*;
use gpui_kit::component::input::InputState;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_decimal::Decimal;
use std::str::FromStr;
use uuid::Uuid;

#[derive(Default)]
pub struct ReelAssetsForm {
    pub(crate) selected_asset: Option<Uuid>,
    pub(crate) detail: Option<ReelAssetState>,
    selected_owner: Option<Uuid>,
    selected_loan_partner: Option<Uuid>,
    asset_code: Option<Entity<InputState>>,
    specification: Option<Entity<InputState>>,
    deposit_amount: Option<Entity<InputState>>,
    reason: Option<Entity<InputState>>,
    pending_create: PendingWrite<CreateReelAssetInput>,
    pending_transition: PendingWrite<TransitionReelAssetInput>,
    pub(crate) pending_settings: PendingWrite<UpdateReelAssetSettingsInput>,
    pub(crate) unknown_write: Option<&'static str>,
}

impl ReelAssetsForm {
    pub fn ensure(&mut self, window: &mut Window, cx: &mut Context<CablePilotApp>) {
        if self.asset_code.is_none() {
            self.asset_code =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("盘具编码，如 DRUM-001")));
        }
        if self.specification.is_none() {
            self.specification =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("规格（可选）")));
        }
        if self.deposit_amount.is_none() {
            self.deposit_amount =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("押金标准，默认 0")));
        }
        if self.reason.is_none() {
            self.reason =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("遗失 / 报废原因")));
        }
    }

    pub(crate) fn invalidate(&mut self, assets: &[ReelAssetState]) {
        if self
            .selected_asset
            .is_some_and(|id| !assets.iter().any(|state| state.asset.id == id))
        {
            self.selected_asset = None;
            self.detail = None;
        } else if let Some(id) = self.selected_asset {
            self.detail = assets.iter().find(|state| state.asset.id == id).cloned();
        }
    }
}

pub(crate) fn status_label(status: ReelAssetStatus) -> &'static str {
    match status {
        ReelAssetStatus::Available => "可用",
        ReelAssetStatus::Lent => "借出",
        ReelAssetStatus::Lost => "遗失",
        ReelAssetStatus::Scrapped => "已报废",
    }
}

fn event_label(kind: ReelAssetEventKind) -> &'static str {
    match kind {
        ReelAssetEventKind::Created => "新建",
        ReelAssetEventKind::Lent => "借出",
        ReelAssetEventKind::Returned => "归还",
        ReelAssetEventKind::Lost => "遗失",
        ReelAssetEventKind::Scrapped => "报废",
        ReelAssetEventKind::DepositReceived => "收取押金",
        ReelAssetEventKind::DepositRefunded => "退还押金",
        ReelAssetEventKind::DepositForfeited => "没收押金",
    }
}

fn action_allowed(status: ReelAssetStatus, action: ReelAssetAction) -> bool {
    match action {
        ReelAssetAction::Lend => status == ReelAssetStatus::Available,
        ReelAssetAction::Return => status == ReelAssetStatus::Lent,
        ReelAssetAction::Lose => status == ReelAssetStatus::Lent,
        ReelAssetAction::Scrap => {
            matches!(status, ReelAssetStatus::Available | ReelAssetStatus::Lent)
        }
    }
}

fn action_inputs_allowed(
    status: ReelAssetStatus,
    action: ReelAssetAction,
    has_partner: bool,
    reason: &str,
) -> bool {
    action_allowed(status, action)
        && match action {
            ReelAssetAction::Lend => has_partner,
            ReelAssetAction::Lose | ReelAssetAction::Scrap => !reason.trim().is_empty(),
            ReelAssetAction::Return => true,
        }
}

fn action_conditions_allowed(
    enabled: bool,
    can_adjust: bool,
    has_unknown_write: bool,
    state: Option<&ReelAssetState>,
    action: ReelAssetAction,
    has_partner: bool,
    reason: &str,
) -> bool {
    can_adjust
        && !has_unknown_write
        && state.is_some_and(|state| {
            (enabled
                || (state.asset.status == ReelAssetStatus::Lent
                    && matches!(
                        action,
                        ReelAssetAction::Return | ReelAssetAction::Lose | ReelAssetAction::Scrap
                    )))
                && action_inputs_allowed(state.asset.status, action, has_partner, reason)
        })
}

fn action_enabled(
    wb: &Workbench,
    state: Option<&ReelAssetState>,
    action: ReelAssetAction,
    has_partner: bool,
    reason: &str,
) -> bool {
    action_conditions_allowed(
        wb.reel_asset_settings.reel_asset_lending,
        wb.access.can(permission::INVENTORY_ADJUST),
        wb.reel_asset_form.unknown_write.is_some(),
        state,
        action,
        has_partner,
        reason,
    )
}

fn partner_label(
    partners: &[cablepilot_core::domain::partner::BusinessPartner],
    options: &[ReelAssetPartnerOption],
    id: Uuid,
) -> String {
    partners
        .iter()
        .find(|partner| partner.id == id)
        .map(|partner| format!("{} · {}", partner.partner_code, partner.display_name))
        .or_else(|| {
            options
                .iter()
                .find(|partner| partner.id == id)
                .map(|partner| format!("{} · {}", partner.partner_code, partner.display_name))
        })
        .unwrap_or_else(|| id.to_string())
}

fn borrower_label(
    state: &ReelAssetState,
    partners: &[cablepilot_core::domain::partner::BusinessPartner],
    options: &[ReelAssetPartnerOption],
) -> String {
    state
        .events
        .iter()
        .rev()
        .find(|event| event.kind == ReelAssetEventKind::Lent)
        .and_then(|event| event.partner_id)
        .map(|id| partner_label(partners, options, id))
        .unwrap_or_else(|| "—".into())
}

fn panel(title: &'static str) -> Div {
    div()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_2()
        .p_2()
        .border_1()
        .border_color(color(theme::BORDER))
        .rounded_sm()
        .child(section_title(title))
}

fn partner_picker(
    partners: &[ReelAssetPartnerOption],
    prefix: &'static str,
    selected: Option<Uuid>,
    disabled: bool,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let active: Vec<_> = partners
        .iter()
        .filter(|partner| partner.status == PartnerStatus::Active)
        .collect();
    let mut picker = div().flex().flex_row().flex_wrap().gap_1().child(
        picker_row(
            format!("{prefix}-none"),
            "不指定".into(),
            String::new(),
            selected.is_none(),
            cx,
            move |app, cx| {
                let Some(wb) = app.workbench.as_mut() else {
                    return;
                };
                if prefix == "reel-asset-owner" {
                    wb.reel_asset_form.selected_owner = None;
                } else {
                    wb.reel_asset_form.selected_loan_partner = None;
                }
                cx.notify();
            },
        )
        .when(disabled, |button| button.disabled(true))
        .w(px(92.)),
    );
    for partner in active {
        let id = partner.id;
        picker = picker.child(
            picker_row(
                format!("{prefix}-{id}"),
                partner.partner_code.clone(),
                partner.display_name.clone(),
                selected == Some(id),
                cx,
                move |app, cx| {
                    let Some(wb) = app.workbench.as_mut() else {
                        return;
                    };
                    if prefix == "reel-asset-owner" {
                        wb.reel_asset_form.selected_owner = Some(id);
                    } else {
                        wb.reel_asset_form.selected_loan_partner = Some(id);
                    }
                    cx.notify();
                },
            )
            .when(disabled, |button| button.disabled(true)),
        );
    }
    picker.into_any_element()
}

fn submit_create(wb: &mut Workbench, window: &mut Window, cx: &mut Context<CablePilotApp>) {
    if !wb.access.can(permission::INVENTORY_ADJUST) {
        wb.set_error("当前账号无权新建盘具资产");
        return;
    }
    if wb.access.reel_asset_amounts_redacted {
        wb.set_error("当前账号无权查看或填写押金金额");
        return;
    }
    if !wb.reel_asset_settings.reel_asset_lending {
        wb.set_error("请先在系统设置中启用盘具借还与押金");
        return;
    }
    if wb.reel_asset_form.unknown_write.is_some() {
        wb.set_error("请先重试上一笔结果未知的盘具写请求");
        return;
    }
    let code = text_of(&wb.reel_asset_form.asset_code, cx);
    let specification = text_of(&wb.reel_asset_form.specification, cx);
    let deposit_text = text_of(&wb.reel_asset_form.deposit_amount, cx);
    let deposit_amount = if deposit_text.trim().is_empty() {
        Decimal::ZERO
    } else {
        match Decimal::from_str(deposit_text.trim()) {
            Ok(value) if value >= Decimal::ZERO => value,
            _ => {
                wb.set_error("押金标准必须是非负数字");
                return;
            }
        }
    };
    if code.trim().is_empty() {
        wb.set_error("盘具编码不能为空");
        return;
    }
    let mut input = CreateReelAssetInput {
        asset_code: code.trim().into(),
        specification: (!specification.trim().is_empty()).then_some(specification),
        owner_partner_id: wb.reel_asset_form.selected_owner,
        deposit_amount,
        idempotency_key: String::new(),
    };
    input = wb.reel_asset_form.pending_create.prepare(input);
    let request = input.clone();
    let backend = wb.backend.clone();
    let result = wb
        .runtime
        .block_on(async move { backend.create_reel_asset(input).await });
    match result {
        Ok(state) => {
            wb.reel_asset_form.pending_create.clear();
            wb.reel_asset_form.unknown_write = None;
            wb.reel_asset_form.selected_asset = Some(state.asset.id);
            wb.reel_asset_form.detail = Some(state);
            clear(&mut wb.reel_asset_form.asset_code, window, cx);
            clear(&mut wb.reel_asset_form.specification, window, cx);
            clear(&mut wb.reel_asset_form.deposit_amount, window, cx);
            finish_action(wb, "新建盘具", Ok(()), true);
        }
        Err(AppError::Storage(error)) => {
            wb.reel_asset_form.pending_create.prepare(request);
            wb.reel_asset_form.unknown_write = Some("create");
            wb.set_error(format!(
                "新建盘具结果未知（{error}）。请重试原请求，不要修改表单。"
            ));
        }
        Err(error) => {
            wb.reel_asset_form.pending_create.clear();
            wb.reel_asset_form.unknown_write = None;
            wb.set_error(format!("新建盘具失败：{error}"));
        }
    }
    cx.notify();
}

fn submit_transition(wb: &mut Workbench, action: ReelAssetAction, cx: &mut Context<CablePilotApp>) {
    if !wb.access.can(permission::INVENTORY_ADJUST) {
        wb.set_error("当前账号无权变更盘具借还状态");
        return;
    }
    if wb.access.reel_asset_amounts_redacted {
        wb.set_error("当前账号无权查看或变更押金金额");
        return;
    }
    let Some(state) = wb.reel_asset_form.detail.clone() else {
        wb.set_error("请先选择盘具资产");
        return;
    };
    if !wb.reel_asset_settings.reel_asset_lending
        && !(state.asset.status == ReelAssetStatus::Lent
            && matches!(
                action,
                ReelAssetAction::Return | ReelAssetAction::Lose | ReelAssetAction::Scrap
            ))
    {
        wb.set_error("请先在系统设置中启用盘具借还与押金");
        return;
    }
    if !action_allowed(state.asset.status, action) {
        wb.set_error("盘具当前状态不允许此操作，请刷新后重试");
        return;
    }
    let partner_id = if action == ReelAssetAction::Lend {
        wb.reel_asset_form.selected_loan_partner
    } else {
        None
    };
    if action == ReelAssetAction::Lend && partner_id.is_none() {
        wb.set_error("借出盘具必须选择往来单位");
        return;
    }
    let mut input = TransitionReelAssetInput {
        asset_id: state.asset.id,
        action,
        partner_id,
        reason: None,
        expected_version: state.asset.version,
        idempotency_key: String::new(),
    };
    if matches!(action, ReelAssetAction::Lose | ReelAssetAction::Scrap) {
        let reason = text_of(&wb.reel_asset_form.reason, cx).trim().to_string();
        if reason.is_empty() {
            wb.set_error("遗失或报废盘具必须填写原因");
            return;
        }
        input.reason = Some(reason);
    }
    input = wb.reel_asset_form.pending_transition.prepare(input);
    let request = input.clone();
    let backend = wb.backend.clone();
    let result = wb
        .runtime
        .block_on(async move { backend.transition_reel_asset(input).await });
    match result {
        Ok(updated) => {
            wb.reel_asset_form.pending_transition.clear();
            wb.reel_asset_form.unknown_write = None;
            wb.reel_asset_form.selected_asset = Some(updated.asset.id);
            wb.reel_asset_form.detail = Some(updated);
            finish_action(wb, "盘具状态变更", Ok(()), true);
        }
        Err(AppError::Storage(error)) => {
            wb.reel_asset_form.pending_transition.prepare(request);
            wb.reel_asset_form.unknown_write = Some("transition");
            wb.set_error(format!(
                "盘具状态变更结果未知（{error}）。请重试原请求，不要修改选择。"
            ));
        }
        Err(error) => {
            wb.reel_asset_form.pending_transition.clear();
            wb.reel_asset_form.unknown_write = None;
            wb.set_error(format!("盘具状态变更失败：{error}"));
        }
    }
}

pub(crate) fn toggle_settings_from_ui(app: &mut CablePilotApp, cx: &mut Context<CablePilotApp>) {
    let Some(wb) = app.workbench.as_mut() else {
        return;
    };
    if !wb.access.can(permission::ADMIN_MANAGE) {
        wb.set_error("当前账号无权修改盘具借还开关");
        return;
    }
    if wb.reel_asset_form.unknown_write.is_some() {
        wb.set_error("请先重试上一笔结果未知的盘具写请求");
        return;
    }
    let pending_request = wb.reel_asset_form.pending_settings.request();
    let enabled = pending_request
        .as_ref()
        .map(|request| request.reel_asset_lending)
        .unwrap_or(!wb.reel_asset_settings.reel_asset_lending);
    let mut input = pending_request.unwrap_or_else(|| UpdateReelAssetSettingsInput {
        reel_asset_lending: enabled,
        expected_version: wb.reel_asset_settings.expected_version,
        idempotency_key: String::new(),
    });
    input = wb.reel_asset_form.pending_settings.prepare(input);
    let backend = wb.backend.clone();
    let result = wb
        .runtime
        .block_on(async move { backend.update_reel_asset_settings(input).await });
    match result {
        Ok(_) => {
            wb.reel_asset_form.pending_settings.clear();
            finish_action(wb, "保存盘具借还开关", Ok(()), true);
        }
        Err(AppError::Storage(error)) => {
            wb.reel_asset_form.unknown_write = Some("settings");
            wb.set_error(format!(
                "盘具借还开关保存结果未知（{error}）。请重试原请求，不要重复切换。"
            ));
        }
        Err(error) => {
            wb.reel_asset_form.pending_settings.clear();
            wb.set_error(format!("保存盘具借还开关失败：{error}"));
        }
    }
    cx.notify();
}

pub fn render(
    app: &mut CablePilotApp,
    window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let Some(wb) = app.workbench.as_mut() else {
        return div().into_any_element();
    };
    wb.reel_asset_form.ensure(window, cx);
    wb.reel_asset_form.invalidate(&wb.reel_assets);
    let enabled = wb.reel_asset_settings.reel_asset_lending;
    let can_adjust = wb.access.can(permission::INVENTORY_ADJUST);
    let can_view_amounts = !wb.access.reel_asset_amounts_redacted;
    let assets = wb.reel_assets.clone();
    let partners = wb.partners.clone();
    let partner_options = wb.reel_asset_partner_options.clone();
    let selected = wb.reel_asset_form.selected_asset;
    let detail = wb.reel_asset_form.detail.clone();
    let reason = text_of(&wb.reel_asset_form.reason, cx);
    let has_pending = wb.reel_asset_form.unknown_write.is_some();
    div()
        .id("reel-assets")
        .w_full()
        .flex()
        .flex_col()
        .gap_2()
        .p_2()
        .text_size(px(13.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .child(div().flex_1().child(section_title("盘具借还与押金")))
                .child(
                    div()
                        .text_xs()
                        .text_color(color(theme::TEXT_SECONDARY))
                        .child(format!(
                            "共 {} 个 · 可用 {} · 借出 {}{}",
                            assets.len(),
                            assets
                                .iter()
                                .filter(|state| state.asset.status == ReelAssetStatus::Available)
                                .count(),
                            assets
                                .iter()
                                .filter(|state| state.asset.status == ReelAssetStatus::Lent)
                                .count(),
                            if can_view_amounts {
                                format!(
                                    " · 押金余额 {}",
                                    assets.iter().fold(Decimal::ZERO, |total, state| {
                                        total + state.deposit.balance.value()
                                    }),
                                )
                            } else {
                                " · 押金金额已隐藏".into()
                            },
                        )),
                )
                .child(
                    Button::new("reel-assets-refresh")
                        .label("刷新")
                        .icon(gpui_kit::assets::IconName::RefreshCw)
                        .ghost()
                        .compact()
                        .disabled(has_pending)
                        .on_click(cx.listener(|app, _, _, cx| {
                            let Some(wb) = app.workbench.as_mut() else {
                                return;
                            };
                            wb.refresh();
                            cx.notify();
                        })),
                ),
        )
        .child(if enabled {
            div().into_any_element()
        } else if assets
            .iter()
            .any(|state| state.asset.status == ReelAssetStatus::Lent)
        {
            div()
                .p_2()
                .border_1()
                .border_color(color(theme::BORDER))
                .text_color(color(theme::TEXT_SECONDARY))
                .child("借还已停用，现有借出盘具仍可归还、遗失或报废结算。")
                .into_any_element()
        } else {
            div()
                .p_2()
                .border_1()
                .border_color(color(theme::BORDER))
                .text_color(color(theme::TEXT_SECONDARY))
                .child("盘具借还与押金默认关闭，请管理员在“系统设置”中启用。")
                .into_any_element()
        })
        .child(if has_pending {
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .p_2()
                .border_1()
                .border_color(color(theme::WARNING))
                .child(
                    div()
                        .flex_1()
                        .text_color(color(theme::WARNING))
                        .child("上一笔写请求结果未知，其他盘具操作已锁定。"),
                )
                .child(
                    Button::new("reel-assets-retry")
                        .label("重试原请求")
                        .compact()
                        .on_click(cx.listener(|app, _, window, cx| {
                            let Some(wb) = app.workbench.as_mut() else {
                                return;
                            };
                            match wb.reel_asset_form.unknown_write {
                                Some("create") => {
                                    if let Some(request) =
                                        wb.reel_asset_form.pending_create.request()
                                    {
                                        let backend = wb.backend.clone();
                                        let result = wb.runtime.block_on(async move {
                                            backend.create_reel_asset(request).await
                                        });
                                        match result {
                                            Ok(state) => {
                                                wb.reel_asset_form.pending_create.clear();
                                                wb.reel_asset_form.unknown_write = None;
                                                wb.reel_asset_form.selected_asset =
                                                    Some(state.asset.id);
                                                wb.reel_asset_form.detail = Some(state);
                                                clear(
                                                    &mut wb.reel_asset_form.asset_code,
                                                    window,
                                                    cx,
                                                );
                                                clear(
                                                    &mut wb.reel_asset_form.specification,
                                                    window,
                                                    cx,
                                                );
                                                clear(
                                                    &mut wb.reel_asset_form.deposit_amount,
                                                    window,
                                                    cx,
                                                );
                                                finish_action(wb, "重试新建盘具", Ok(()), true);
                                            }
                                            Err(AppError::Storage(error)) => wb.set_error(format!(
                                                "重试新建盘具结果仍未知：{error}"
                                            )),
                                            Err(error) => {
                                                wb.reel_asset_form.pending_create.clear();
                                                wb.reel_asset_form.unknown_write = None;
                                                wb.set_error(format!("重试新建盘具失败：{error}"));
                                            }
                                        }
                                    }
                                }
                                Some("transition") => {
                                    if let Some(request) =
                                        wb.reel_asset_form.pending_transition.request()
                                    {
                                        let backend = wb.backend.clone();
                                        let result = wb.runtime.block_on(async move {
                                            backend.transition_reel_asset(request).await
                                        });
                                        match result {
                                            Ok(state) => {
                                                wb.reel_asset_form.pending_transition.clear();
                                                wb.reel_asset_form.unknown_write = None;
                                                wb.reel_asset_form.selected_asset =
                                                    Some(state.asset.id);
                                                wb.reel_asset_form.detail = Some(state);
                                                finish_action(wb, "重试盘具状态变更", Ok(()), true);
                                            }
                                            Err(AppError::Storage(error)) => wb.set_error(format!(
                                                "重试盘具状态变更结果仍未知：{error}"
                                            )),
                                            Err(error) => {
                                                wb.reel_asset_form.pending_transition.clear();
                                                wb.reel_asset_form.unknown_write = None;
                                                wb.set_error(format!(
                                                    "重试盘具状态变更失败：{error}"
                                                ));
                                            }
                                        }
                                    }
                                }
                                Some("settings") => {
                                    if let Some(request) =
                                        wb.reel_asset_form.pending_settings.request()
                                    {
                                        let backend = wb.backend.clone();
                                        let result = wb.runtime.block_on(async move {
                                            backend.update_reel_asset_settings(request).await
                                        });
                                        match result {
                                            Ok(_) => {
                                                wb.reel_asset_form.pending_settings.clear();
                                                wb.reel_asset_form.unknown_write = None;
                                                finish_action(
                                                    wb,
                                                    "重试保存盘具借还开关",
                                                    Ok(()),
                                                    true,
                                                );
                                            }
                                            Err(AppError::Storage(error)) => wb.set_error(format!(
                                                "重试保存盘具借还开关结果仍未知：{error}"
                                            )),
                                            Err(error) => {
                                                wb.reel_asset_form.pending_settings.clear();
                                                wb.reel_asset_form.unknown_write = None;
                                                wb.set_error(format!(
                                                    "重试保存盘具借还开关失败：{error}"
                                                ));
                                            }
                                        }
                                    }
                                }
                                _ => {}
                            }
                            cx.notify();
                        })),
                )
                .into_any_element()
        } else {
            div().into_any_element()
        })
        .child(
            div()
                .flex()
                .flex_row()
                .gap_2()
                .items_start()
                .child(render_list(
                    &assets,
                    &partners,
                    &partner_options,
                    can_view_amounts,
                    selected,
                    cx,
                ))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(render_detail(
                            wb,
                            detail,
                            &partners,
                            &partner_options,
                            can_view_amounts,
                            &reason,
                            can_adjust,
                            cx,
                        ))
                        .child(if enabled && can_view_amounts {
                            render_create(wb, &partner_options, can_adjust, has_pending, cx)
                        } else {
                            div().into_any_element()
                        }),
                ),
        )
        .into_any_element()
}

fn render_list(
    assets: &[ReelAssetState],
    partners: &[cablepilot_core::domain::partner::BusinessPartner],
    partner_options: &[ReelAssetPartnerOption],
    can_view_amounts: bool,
    selected: Option<Uuid>,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let mut ordered = assets.to_vec();
    ordered.sort_by(|left, right| {
        right
            .asset
            .updated_at
            .cmp(&left.asset.updated_at)
            .then_with(|| left.asset.asset_code.cmp(&right.asset.asset_code))
    });
    panel("资产列表")
        .w(px(350.))
        .flex_shrink_0()
        .child(
            div()
                .max_h(px(560.))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap_1()
                .children(ordered.iter().map(|state| {
                    let id = state.asset.id;
                    let owner = state
                        .asset
                        .owner_partner_id
                        .map(|id| partner_label(partners, partner_options, id))
                        .unwrap_or_else(|| "本企业".into());
                    picker_row(
                        format!("reel-asset-{id}"),
                        state.asset.asset_code.clone(),
                        format!(
                            "{} · {} · {}{}",
                            state.asset.specification.as_deref().unwrap_or("—"),
                            owner,
                            status_label(state.asset.status),
                            if can_view_amounts {
                                format!(" · 押金余额 {}", state.deposit.balance)
                            } else {
                                String::new()
                            },
                        ),
                        selected == Some(id),
                        cx,
                        move |app, cx| {
                            let Some(wb) = app.workbench.as_mut() else {
                                return;
                            };
                            if wb.reel_asset_form.unknown_write.is_some() {
                                wb.set_error("请先处理结果未知的盘具写请求");
                                return;
                            }
                            wb.reel_asset_form.selected_asset = Some(id);
                            wb.reel_asset_form.selected_loan_partner = None;
                            let backend = wb.backend.clone();
                            let result = wb
                                .runtime
                                .block_on(async move { backend.get_reel_asset(id).await });
                            match result {
                                Ok(state) => wb.reel_asset_form.detail = Some(state),
                                Err(error) => {
                                    wb.reel_asset_form.detail = None;
                                    wb.set_error(format!("读取盘具详情失败：{error}"));
                                }
                            }
                            cx.notify();
                        },
                    )
                }))
                .child(if assets.is_empty() {
                    div()
                        .text_color(color(theme::TEXT_SECONDARY))
                        .child("暂无盘具资产。")
                        .into_any_element()
                } else {
                    div().into_any_element()
                }),
        )
        .into_any_element()
}

fn info(label: &'static str, value: impl Into<String>) -> AnyElement {
    div()
        .flex()
        .flex_row()
        .gap_2()
        .py_0p5()
        .child(
            div()
                .w(px(88.))
                .flex_shrink_0()
                .text_color(color(theme::TEXT_SECONDARY))
                .child(label),
        )
        .child(div().flex_1().min_w_0().child(value.into()))
        .into_any_element()
}

fn render_detail(
    wb: &mut Workbench,
    detail: Option<ReelAssetState>,
    partners: &[cablepilot_core::domain::partner::BusinessPartner],
    partner_options: &[ReelAssetPartnerOption],
    can_view_amounts: bool,
    reason: &str,
    can_adjust: bool,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let Some(state) = detail else {
        return panel("资产详情")
            .child(
                div()
                    .text_color(color(theme::TEXT_SECONDARY))
                    .child("选择左侧盘具查看状态、押金和流水。"),
            )
            .into_any_element();
    };
    let asset = &state.asset;
    let owner = asset
        .owner_partner_id
        .map(|id| partner_label(partners, partner_options, id))
        .unwrap_or_else(|| "本企业".into());
    let status = asset.status;
    let loan_partner = wb.reel_asset_form.selected_loan_partner;
    let selected = wb.reel_asset_form.selected_asset;
    let pending = wb.reel_asset_form.unknown_write.is_some();
    let actions = [
        (ReelAssetAction::Lend, "借出", false),
        (ReelAssetAction::Return, "归还", false),
        (ReelAssetAction::Lose, "遗失", true),
        (ReelAssetAction::Scrap, "报废", true),
    ];
    panel("资产详情")
        .child(if can_view_amounts {
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap_4()
                .child(info("编码", asset.asset_code.clone()))
                .child(info(
                    "规格",
                    asset.specification.clone().unwrap_or_else(|| "—".into()),
                ))
                .child(info("所有权单位", owner))
                .child(info(
                    "状态",
                    format!("{}（v{}）", status_label(status), asset.version),
                ))
                .child(info("押金标准", asset.deposit_amount.to_string()))
                .child(info("押金余额", state.deposit.balance.to_string()))
                .child(info(
                    "当前借入单位",
                    if status == ReelAssetStatus::Lent {
                        borrower_label(&state, partners, partner_options)
                    } else {
                        "—".into()
                    },
                ))
                .into_any_element()
        } else {
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap_4()
                .child(info("编码", asset.asset_code.clone()))
                .child(info(
                    "规格",
                    asset.specification.clone().unwrap_or_else(|| "—".into()),
                ))
                .child(info(
                    "状态",
                    format!("{}（v{}）", status_label(status), asset.version),
                ))
                .child(info("押金金额", "已隐藏".into()))
                .into_any_element()
        })
        .child(if can_view_amounts {
            div()
                .text_xs()
                .text_color(color(theme::TEXT_SECONDARY))
                .child(format!(
                    "押金累计：收取 {} · 已退 {} · 没收 {}",
                    state.deposit.received_total,
                    state.deposit.refunded_total,
                    state.deposit.forfeited_total
                ))
                .into_any_element()
        } else {
            div()
                .text_xs()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("押金金额已按字段权限隐藏。")
                .into_any_element()
        })
        .child(
            if status == ReelAssetStatus::Available && can_view_amounts {
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_color(color(theme::TEXT_SECONDARY))
                            .child("借入往来单位"),
                    )
                    .child(partner_picker(
                        partner_options,
                        "reel-asset-loan",
                        loan_partner,
                        !can_adjust || pending,
                        cx,
                    ))
                    .into_any_element()
            } else {
                div().into_any_element()
            },
        )
        .child(
            if matches!(status, ReelAssetStatus::Lent | ReelAssetStatus::Available) {
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(field(
                        "遗失 / 报废原因",
                        wb.reel_asset_form.reason.as_ref().unwrap(),
                        260.,
                    ))
                    .into_any_element()
            } else {
                div().into_any_element()
            },
        )
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap_2()
                .children(actions.into_iter().map(|(action, label, needs_reason)| {
                    let enabled = can_view_amounts
                        && action_enabled(wb, Some(&state), action, loan_partner.is_some(), reason);
                    let mut button = Button::new(format!(
                        "reel-asset-action-{}",
                        action.event_kind().as_code()
                    ))
                    .label(label)
                    .compact()
                    .disabled(!enabled)
                    .on_click(cx.listener(move |app, _, _, cx| {
                        let Some(wb) = app.workbench.as_mut() else {
                            return;
                        };
                        if wb.reel_asset_form.selected_asset != selected {
                            wb.set_error("盘具选择已变化，请刷新后重试");
                            return;
                        }
                        submit_transition(wb, action, cx);
                        cx.notify();
                    }));
                    if needs_reason {
                        button = button.ghost();
                    }
                    button
                }))
                .child(
                    div()
                        .text_xs()
                        .text_color(color(theme::TEXT_SECONDARY))
                        .child(if can_adjust {
                            "遗失 / 报废会没收当前押金；归还会全额退还。"
                        } else {
                            "当前账号仅可查看。"
                        }),
                ),
        )
        .child(render_events(&state, can_view_amounts))
        .into_any_element()
}

fn render_events(state: &ReelAssetState, can_view_amounts: bool) -> AnyElement {
    let mut events = state.events.clone();
    events.sort_by_key(|event| std::cmp::Reverse(event.occurred_at));
    div()
        .border_t_1()
        .border_color(color(theme::BORDER))
        .pt_1()
        .child(section_title("资产与押金流水"))
        .child(
            div()
                .max_h(px(150.))
                .overflow_y_scroll()
                .children(events.iter().map(|event| {
                    div()
                        .flex()
                        .flex_row()
                        .gap_2()
                        .py_0p5()
                        .border_b_1()
                        .border_color(color(theme::BORDER))
                        .child(
                            div()
                                .w(px(90.))
                                .flex_shrink_0()
                                .child(event_label(event.kind)),
                        )
                        .child(div().w(px(90.)).flex_shrink_0().child(if can_view_amounts {
                            event.amount.to_string()
                        } else {
                            "已隐藏".into()
                        }))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_color(color(theme::TEXT_SECONDARY))
                                .child(event.reason.clone().unwrap_or_else(|| "—".into())),
                        )
                        .child(
                            div()
                                .w(px(155.))
                                .flex_shrink_0()
                                .text_xs()
                                .text_color(color(theme::TEXT_SECONDARY))
                                .child(
                                    event
                                        .occurred_at
                                        .format(&time::format_description::well_known::Rfc3339)
                                        .unwrap_or_default(),
                                ),
                        )
                }))
                .child(if events.is_empty() {
                    div()
                        .text_color(color(theme::TEXT_SECONDARY))
                        .child("暂无流水。")
                        .into_any_element()
                } else {
                    div().into_any_element()
                }),
        )
        .into_any_element()
}

fn render_create(
    wb: &mut Workbench,
    partners: &[ReelAssetPartnerOption],
    can_adjust: bool,
    has_pending: bool,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let code = wb.reel_asset_form.asset_code.clone().unwrap();
    let specification = wb.reel_asset_form.specification.clone().unwrap();
    let deposit = wb.reel_asset_form.deposit_amount.clone().unwrap();
    let owner = wb.reel_asset_form.selected_owner;
    panel("新建盘具")
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap_2()
                .child(field("盘具编码*", &code, 170.))
                .child(field("规格", &specification, 170.))
                .child(field("押金标准", &deposit, 130.)),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .w(px(110.))
                        .text_right()
                        .text_color(color(theme::TEXT_SECONDARY))
                        .child("所有权单位"),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .max_h(px(74.))
                        .overflow_y_scroll()
                        .child(partner_picker(
                            partners,
                            "reel-asset-owner",
                            owner,
                            !can_adjust || has_pending,
                            cx,
                        )),
                )
                .child(
                    Button::new("reel-asset-create")
                        .label("新建盘具")
                        .primary()
                        .compact()
                        .disabled(!can_adjust || has_pending)
                        .on_click(cx.listener(move |app, _, window, cx| {
                            let Some(wb) = app.workbench.as_mut() else {
                                return;
                            };
                            submit_create(wb, window, cx);
                        })),
                ),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::{action_allowed, action_conditions_allowed, action_inputs_allowed, status_label};
    use cablepilot_core::domain::quantity::Money;
    use cablepilot_core::domain::reel_asset::{
        ReelAsset, ReelAssetAction, ReelAssetDeposit, ReelAssetState, ReelAssetStatus,
    };

    #[test]
    fn reel_asset_status_labels_and_actions_follow_the_lifecycle() {
        assert_eq!(status_label(ReelAssetStatus::Available), "可用");
        assert_eq!(status_label(ReelAssetStatus::Lent), "借出");
        assert_eq!(status_label(ReelAssetStatus::Lost), "遗失");
        assert_eq!(status_label(ReelAssetStatus::Scrapped), "已报废");
        assert!(action_allowed(
            ReelAssetStatus::Available,
            ReelAssetAction::Lend
        ));
        assert!(action_allowed(
            ReelAssetStatus::Lent,
            ReelAssetAction::Return
        ));
        assert!(action_allowed(ReelAssetStatus::Lent, ReelAssetAction::Lose));
        assert!(action_allowed(
            ReelAssetStatus::Lent,
            ReelAssetAction::Scrap
        ));
        assert!(!action_allowed(
            ReelAssetStatus::Lost,
            ReelAssetAction::Scrap
        ));
        assert!(!action_allowed(
            ReelAssetStatus::Scrapped,
            ReelAssetAction::Return
        ));
    }

    #[test]
    fn reel_asset_buttons_require_enabled_permission_and_action_inputs() {
        assert!(!action_conditions_allowed(
            true,
            true,
            false,
            None,
            ReelAssetAction::Return,
            false,
            ""
        ));

        let asset = ReelAsset::new(
            uuid::Uuid::new_v4(),
            uuid::Uuid::new_v4(),
            "DRUM-TEST",
            None,
            None,
            Money::new(Decimal::from(50), "deposit_amount").unwrap(),
        )
        .unwrap();
        let state = ReelAssetState {
            deposit: ReelAssetDeposit::empty(asset.id),
            asset,
            events: Vec::new(),
        };
        assert!(action_conditions_allowed(
            true,
            true,
            false,
            Some(&state),
            ReelAssetAction::Lend,
            true,
            ""
        ));
        for (enabled, can_adjust, unknown_write) in [
            (false, true, false),
            (true, false, false),
            (true, true, true),
        ] {
            assert!(!action_conditions_allowed(
                enabled,
                can_adjust,
                unknown_write,
                Some(&state),
                ReelAssetAction::Lend,
                true,
                ""
            ));
        }
        assert!(!action_conditions_allowed(
            true,
            true,
            false,
            Some(&state),
            ReelAssetAction::Lend,
            false,
            ""
        ));
        let mut lent = state;
        lent.asset.status = ReelAssetStatus::Lent;
        assert!(action_conditions_allowed(
            false,
            true,
            false,
            Some(&lent),
            ReelAssetAction::Return,
            false,
            ""
        ));
        assert!(!action_conditions_allowed(
            false,
            true,
            false,
            Some(&lent),
            ReelAssetAction::Lend,
            true,
            ""
        ));

        assert!(!action_inputs_allowed(
            ReelAssetStatus::Available,
            ReelAssetAction::Lend,
            false,
            ""
        ));
        assert!(action_inputs_allowed(
            ReelAssetStatus::Available,
            ReelAssetAction::Lend,
            true,
            ""
        ));
        assert!(!action_inputs_allowed(
            ReelAssetStatus::Lent,
            ReelAssetAction::Lose,
            false,
            "  "
        ));
        assert!(action_inputs_allowed(
            ReelAssetStatus::Lent,
            ReelAssetAction::Lose,
            false,
            "搬运损坏"
        ));
        assert!(action_inputs_allowed(
            ReelAssetStatus::Lent,
            ReelAssetAction::Return,
            false,
            ""
        ));
        assert!(!action_inputs_allowed(
            ReelAssetStatus::Available,
            ReelAssetAction::Return,
            false,
            ""
        ));
    }
}
