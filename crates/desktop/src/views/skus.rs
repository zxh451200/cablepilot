//! 商品资料页：紧凑商品列表、新增表单与版本化编辑 / 启停表单。
//!
//! 商品是入库的前置资料：先在这里建好商品（盘号管理的商品按米计量），才能入库。

use crate::app::CablePilotApp;
use crate::backend::{PendingWrite, SetSkuStatusInput, UpdateSkuInput};
use crate::theme::{self, color};
use crate::views::attachments;
use crate::workbench::{clear, section_title, text_of};
use cablepilot_core::domain::identity::permission;
use cablepilot_core::domain::ids::SkuId;
use cablepilot_core::domain::master::{Sku, SkuStatus};
use cablepilot_core::AppError;
use gpui_kit::base::Disableable;
use gpui_kit::component::button::*;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use std::collections::HashMap;

#[derive(Default)]
pub struct SkuForm {
    code: Option<Entity<InputState>>,
    name: Option<Entity<InputState>>,
    /// 新增商品时的初始选择。新建后第一次 ensure 时翻成 true：
    /// 本软件的主流程是电缆成品按盘号管理，默认值和界面高亮保持一致。
    reel_tracked: bool,
    edit_name: Option<Entity<InputState>>,
    edit_specification: Option<Entity<InputState>>,
    edit_reason: Option<Entity<InputState>>,
    pub(crate) barcode_input: Option<Entity<InputState>>,
    pub(crate) barcodes: Vec<String>,
    pub(crate) barcode_sku: Option<SkuId>,
    pub(crate) barcode_busy: bool,
    /// 所选行的快照。保存成功后推进版本，未保存的草稿不会因刷新而丢失。
    selected: Option<Sku>,
    draft_status: SkuStatus,
    pending_update: PendingWrite<UpdateSkuInput>,
    pending_status: PendingWrite<SetSkuStatusInput>,
    pub(crate) attachments: attachments::AttachmentPanel,
}

impl SkuForm {
    pub fn ensure(&mut self, window: &mut Window, cx: &mut Context<CablePilotApp>) {
        if self.code.is_none() {
            // 第一次进入页面：电缆商品默认按盘号管理。
            self.reel_tracked = true;
            self.code = Some(cx.new(|cx| InputState::new(window, cx).placeholder("如 YJV3X120")));
        }
        if self.name.is_none() {
            self.name =
                Some(cx.new(|cx| {
                    InputState::new(window, cx).placeholder("如 YJV 3×120+1×70 0.6/1kV")
                }));
        }
        if self.edit_name.is_none() {
            self.edit_name = Some(cx.new(|cx| InputState::new(window, cx).placeholder("商品名称")));
        }
        if self.edit_specification.is_none() {
            self.edit_specification =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("规格说明，可留空")));
        }
        if self.edit_reason.is_none() {
            self.edit_reason = Some(
                cx.new(|cx| InputState::new(window, cx).placeholder("修改或启停原因（必填）")),
            );
        }
        if self.barcode_input.is_none() {
            self.barcode_input =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("厂家条码，逗号分隔")));
        }
    }

    fn begin_edit(&mut self, sku: &Sku, window: &mut Window, cx: &mut Context<CablePilotApp>) {
        if self.pending_update.has_request()
            || self.pending_status.has_request()
            || self.attachments.is_blocking()
        {
            return;
        }
        // 再次点击当前行不覆盖尚未保存的输入。
        if self
            .selected
            .as_ref()
            .is_some_and(|selected| selected.id == sku.id)
        {
            return;
        }
        self.selected = Some(sku.clone());
        self.draft_status = sku.status;
        self.pending_update.clear();
        self.pending_status.clear();
        set_text(&self.edit_name, &sku.name, window, cx);
        set_text(
            &self.edit_specification,
            sku.specification.as_deref().unwrap_or_default(),
            window,
            cx,
        );
        set_text(&self.edit_reason, "", window, cx);
        self.barcodes.clear();
        self.barcode_sku = Some(sku.id);
        self.barcode_busy = true;
        set_text(&self.barcode_input, "", window, cx);
    }

    fn cancel_edit(&mut self, window: &mut Window, cx: &mut Context<CablePilotApp>) {
        if self.pending_update.has_request()
            || self.pending_status.has_request()
            || self.attachments.is_blocking()
        {
            return;
        }
        self.pending_update.clear();
        self.pending_status.clear();
        if let Some(sku) = &self.selected {
            self.draft_status = sku.status;
            set_text(&self.edit_name, &sku.name, window, cx);
            set_text(
                &self.edit_specification,
                sku.specification.as_deref().unwrap_or_default(),
                window,
                cx,
            );
        }
        set_text(&self.edit_reason, "", window, cx);
    }
}

pub fn render(
    app: &mut CablePilotApp,
    window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let wb = app.workbench.as_mut().unwrap();
    wb.sku_form.ensure(window, cx);
    let can_manage = wb.access.can(permission::SKU_MANAGE);
    let selected_id = wb.sku_form.selected.as_ref().map(|sku| sku.id);
    let write_pending =
        wb.sku_form.pending_update.has_request() || wb.sku_form.pending_status.has_request();

    // 每个商品的在库盘数，给列表一个真实统计。
    let mut reel_counts: HashMap<SkuId, usize> = HashMap::new();
    for reel in &wb.reels {
        *reel_counts.entry(reel.sku_id).or_default() += 1;
    }

    let header = row(
        [
            "编码",
            "名称",
            "单位",
            "盘号管理",
            "在库盘数",
            "状态",
            "版本",
        ]
        .map(String::from),
        true,
        false,
    )
    .child(table_cell("操作"));
    let mut table = div().w_full().min_w_0().flex().flex_col().child(header);
    for sku in &wb.skus {
        let count = reel_counts.get(&sku.id).copied().unwrap_or(0);
        let sku_id = sku.id;
        let selected = selected_id == Some(sku_id);
        let mut line = row(
            [
                sku.code.clone(),
                sku.name.clone(),
                sku.base_unit_code.clone(),
                if sku.reel_tracked {
                    "是（按盘）"
                } else {
                    "否（按件）"
                }
                .to_string(),
                count.to_string(),
                status_label(sku.status).to_string(),
                sku.version.to_string(),
            ],
            false,
            selected,
        );
        if can_manage {
            line = line.child(table_cell(
                Button::new(format!("sku-edit-{sku_id}"))
                    .label("编辑")
                    .compact()
                    .ghost()
                    .on_click(cx.listener(move |app, _, window, cx| {
                        let wb = app.workbench.as_mut().unwrap();
                        if wb.sku_form.attachments.is_blocking() {
                            wb.set_error("附件正在处理或上传结果待确认，暂不能切换商品。");
                            cx.notify();
                            return;
                        }
                        let Some(sku) = wb.skus.iter().find(|sku| sku.id == sku_id).cloned() else {
                            return;
                        };
                        wb.sku_form.begin_edit(&sku, window, cx);
                        let backend = wb.backend.clone();
                        let runtime = wb.runtime.clone();
                        let window_handle = window.window_handle();
                        cx.spawn(async move |view, cx| {
                            let result = cx
                                .background_spawn(
                                    runtime.spawn(async move {
                                        backend.list_sku_barcodes(sku_id).await
                                    }),
                                )
                                .await
                                .unwrap_or_else(|error| {
                                    Err(AppError::Storage(format!("读取商品条码任务异常：{error}")))
                                });
                            let _ = cx.update_window(window_handle, |_, window, cx| {
                                let _ = view.update(cx, |app, cx| {
                                    let wb = app.workbench.as_mut().unwrap();
                                    if wb.sku_form.barcode_sku != Some(sku_id) {
                                        return;
                                    }
                                    wb.sku_form.barcode_busy = false;
                                    match result {
                                        Ok(barcodes) => {
                                            wb.sku_form.barcodes = barcodes.clone();
                                            set_text(
                                                &wb.sku_form.barcode_input,
                                                &barcodes.join(", "),
                                                window,
                                                cx,
                                            );
                                        }
                                        Err(error) => {
                                            wb.set_error(format!("读取商品条码失败：{error}"))
                                        }
                                    }
                                    cx.notify();
                                });
                            });
                        })
                        .detach();
                        cx.notify();
                    })),
            ));
        } else {
            line = line.child(table_cell(""));
        }
        table = table.child(line);
    }
    if wb.skus.is_empty() {
        table =
            table.child(div().p_2().text_color(color(theme::TEXT_SECONDARY)).child(
                "还没有商品。先在下面新增一个盘号管理的电缆商品，然后去“采购入库”登记盘号。",
            ));
    }

    let selected = wb.sku_form.selected.clone();
    let (Some(edit_name), Some(edit_specification), Some(edit_reason), Some(barcode_input)) = (
        wb.sku_form.edit_name.clone(),
        wb.sku_form.edit_specification.clone(),
        wb.sku_form.edit_reason.clone(),
        wb.sku_form.barcode_input.clone(),
    ) else {
        return table.into_any_element();
    };
    let draft_status = wb.sku_form.draft_status;
    let edit_form = if !can_manage {
        div()
            .mt_3()
            .p_2()
            .text_color(color(theme::TEXT_SECONDARY))
            .child("当前账号可以查看商品，但没有新增、编辑或启停权限。")
            .into_any_element()
    } else if let Some(sku) = selected {
        let attachment_panel = attachments::render(
            wb,
            cablepilot_core::domain::attachment::AttachmentSourceType::ProductSku,
            sku.id,
            cx,
        );
        render_edit_form(
            sku,
            edit_name,
            edit_specification,
            edit_reason,
            barcode_input,
            draft_status,
            write_pending,
            wb.sku_form.barcode_busy,
            wb.sku_form.pending_status.has_request(),
            wb.sku_form.pending_update.has_request(),
            attachment_panel,
            cx,
        )
    } else {
        div()
            .mt_3()
            .p_2()
            .text_color(color(theme::TEXT_SECONDARY))
            .child("选择列表中的“编辑”，填写名称、规格、原因并明确保存；状态变更也需单独保存。")
            .into_any_element()
    };

    let create_form = if can_manage {
        let reel_tracked = wb.sku_form.reel_tracked;
        let (Some(code_state), Some(name_state)) =
            (wb.sku_form.code.clone(), wb.sku_form.name.clone())
        else {
            return div()
                .flex()
                .flex_col()
                .gap_2()
                .child(section_title("商品列表"))
                .child(table)
                .child(edit_form)
                .into_any_element();
        };
        div()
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
            .child(section_title("新增商品"))
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap_4()
                    .child(responsive_field("商品编码", &code_state, 220.))
                    .child(responsive_field("商品名称", &name_state, 380.)),
            )
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .min_w_0()
                            .whitespace_normal()
                            .text_color(color(theme::TEXT_SECONDARY))
                            .child("是否按盘号管理（电缆成品选“是”）"),
                    )
                    .child(
                        Button::new("sku-reel-yes")
                            .label("是")
                            .when(reel_tracked, |b| b.primary())
                            .when(!reel_tracked, |b| b.ghost())
                            .on_click(cx.listener(|app, _, _, cx| {
                                app.workbench.as_mut().unwrap().sku_form.reel_tracked = true;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("sku-reel-no")
                            .label("否")
                            .when(!reel_tracked, |b| b.primary())
                            .when(reel_tracked, |b| b.ghost())
                            .on_click(cx.listener(|app, _, _, cx| {
                                app.workbench.as_mut().unwrap().sku_form.reel_tracked = false;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div().flex().flex_row().gap_2().child(
                    Button::new("sku-create")
                        .primary()
                        .label("保存商品")
                        .on_click(cx.listener(|app, _, window, cx| {
                            let wb = app.workbench.as_mut().unwrap();
                            let code = text_of(&wb.sku_form.code, cx);
                            let name = text_of(&wb.sku_form.name, cx);
                            let reel_tracked = wb.sku_form.reel_tracked;
                            let backend = wb.backend.clone();
                            let result = wb.runtime.block_on(async move {
                                backend
                                    .create_sku(&code, &name, reel_tracked)
                                    .await
                                    .map(|_| ())
                            });
                            crate::workbench::finish_action(wb, "保存商品", result, true);
                            if wb.error.is_none() {
                                clear(&mut wb.sku_form.code, window, cx);
                                clear(&mut wb.sku_form.name, window, cx);
                            }
                            cx.notify();
                        })),
                ),
            )
            .into_any_element()
    } else {
        div().into_any_element()
    };

    let import_panel = crate::views::import::render(wb, window, cx);
    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_2()
        .child(section_title("商品列表"))
        .child(table)
        .child(edit_form)
        .child(create_form)
        .child(import_panel)
        .child(crate::views::opening_stock::render(wb, window, cx))
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_edit_form(
    sku: Sku,
    name: Entity<InputState>,
    specification: Entity<InputState>,
    reason: Entity<InputState>,
    barcode_input: Entity<InputState>,
    draft_status: SkuStatus,
    write_pending: bool,
    barcode_busy: bool,
    pending_status: bool,
    pending_update: bool,
    attachment_panel: AnyElement,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let sku_id = sku.id;
    let version = sku.version;
    let current_status = sku.status;
    let code = sku.code.clone();
    let unit = sku.base_unit_code.clone();
    let reel_tracked = if sku.reel_tracked { "按盘" } else { "按件" };
    let status_changed = draft_status != current_status;
    let active = draft_status == SkuStatus::Active;

    div()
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
        .child(
            div()
                .min_w_0()
                .whitespace_normal()
                .child(section_title(&format!("编辑商品 · {code}")))
        )
        .child(
            div()
                .min_w_0()
                .whitespace_normal()
                .text_color(color(theme::TEXT_SECONDARY))
                .child(format!(
                    "编码：{code} · 单位：{unit} · {reel_tracked}管理（不可修改） · 当前版本：{version}"
                )),
        )
        .child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap_4()
                .child(responsive_field("商品名称", &name, 340.))
                .child(responsive_field("规格说明", &specification, 340.)),
        )
        .child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_col()
                .gap_1()
                .child(responsive_field("厂家条码（逗号分隔，可登记多个）", &barcode_input, 700.))
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .whitespace_normal()
                                .text_size(px(12.))
                                .text_color(color(theme::TEXT_SECONDARY))
                                .child("内部编码始终可扫；厂家条码保存后可由手机扫码入库直接识别。"),
                        )
                        .child(
                            Button::new(format!("sku-save-barcodes-{sku_id}"))
                                .label(if barcode_busy { "正在处理…" } else { "保存条码" })
                                .compact()
                                .primary()
                                .disabled(write_pending || barcode_busy)
                                .on_click(cx.listener(move |app, _, window, cx| {
                                    let wb = app.workbench.as_mut().unwrap();
                                    if wb.sku_form.barcode_sku != Some(sku_id) {
                                        return;
                                    }
                                    let raw = text_of(&wb.sku_form.barcode_input, cx);
                                    let barcodes: Vec<String> = raw
                                        .split([',', '，', '\n', '\t', ' '])
                                        .map(str::trim)
                                        .filter(|value| !value.is_empty())
                                        .map(str::to_string)
                                        .collect();
                                    let backend = wb.backend.clone();
                                    let runtime = wb.runtime.clone();
                                    wb.sku_form.barcode_busy = true;
                                    cx.notify();
                                    let window_handle = window.window_handle();
                                    cx.spawn(async move |view, cx| {
                                        let result = cx
                                            .background_spawn(runtime.spawn(async move {
                                                backend.replace_sku_barcodes(sku_id, barcodes).await
                                            }))
                                            .await
                                            .unwrap_or_else(|error| {
                                                Err(AppError::Storage(format!(
                                                    "保存商品条码任务异常：{error}"
                                                )))
                                            });
                                        let _ = cx.update_window(window_handle, |_, window, cx| {
                                            let _ = view.update(cx, |app, cx| {
                                                let wb = app.workbench.as_mut().unwrap();
                                                if wb.sku_form.barcode_sku != Some(sku_id) {
                                                    return;
                                                }
                                                wb.sku_form.barcode_busy = false;
                                                match result {
                                                    Ok(barcodes) => {
                                                        wb.sku_form.barcodes = barcodes.clone();
                                                        set_text(
                                                            &wb.sku_form.barcode_input,
                                                            &barcodes.join(", "),
                                                            window,
                                                            cx,
                                                        );
                                                        wb.set_notice("商品条码已保存");
                                                    }
                                                    Err(error) => {
                                                        wb.set_error(format!("保存商品条码失败：{error}"))
                                                    }
                                                }
                                                cx.notify();
                                            });
                                        });
                                    })
                                    .detach();
                                })),
                        ),
                ),
        )
        .child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_2()
                .child(div().text_color(color(theme::TEXT_SECONDARY)).child("状态"))
                .child(
                    Button::new(format!("sku-status-active-{sku_id}"))
                        .label("启用")
                        .compact()
                        .toggled(active)
                        .when(active, |b| b.primary())
                        .when(!active, |b| b.ghost())
                        .on_click(cx.listener(|app, _, _, cx| {
                            let wb = app.workbench.as_mut().unwrap();
                            if wb.sku_form.pending_update.has_request()
                                || wb.sku_form.pending_status.has_request()
                            {
                                return;
                            }
                            wb.sku_form.draft_status = SkuStatus::Active;
                            cx.notify();
                        })),
                )
                .child(
                    Button::new(format!("sku-status-inactive-{sku_id}"))
                        .label("停用")
                        .compact()
                        .toggled(!active)
                        .when(!active, |b| b.primary())
                        .when(active, |b| b.ghost())
                        .on_click(cx.listener(|app, _, _, cx| {
                            let wb = app.workbench.as_mut().unwrap();
                            if wb.sku_form.pending_update.has_request()
                                || wb.sku_form.pending_status.has_request()
                            {
                                return;
                            }
                            wb.sku_form.draft_status = SkuStatus::Inactive;
                            cx.notify();
                        })),
                )
                .child(
                    div()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(theme::TEXT_SECONDARY))
                        .child(if status_changed {
                            "状态已选择，点击“保存状态”后生效"
                        } else {
                            "状态未改变"
                        }),
                )
                .child(if status_changed || pending_status {
                    Button::new(format!("sku-save-status-{sku_id}"))
                        .label(if pending_status {
                            "重试原状态请求"
                        } else if active {
                            "保存为启用"
                        } else {
                            "保存为停用"
                        })
                        .compact()
                        .primary()
                        .on_click(cx.listener(move |app, _, window, cx| {
                            let wb = app.workbench.as_mut().unwrap();
                            let Some(current) = wb.sku_form.selected.clone() else {
                                return;
                            };
                            if wb.sku_form.pending_update.has_request()
                                && !wb.sku_form.pending_status.has_request()
                            {
                                wb.set_error("请先重试原资料请求，确认结果后再启停商品。");
                                cx.notify();
                                return;
                            }
                            let pending = wb.sku_form.pending_status.request();
                            let status = pending
                                .as_ref()
                                .map(|input| input.status)
                                .unwrap_or(wb.sku_form.draft_status);
                            let input = if let Some(input) = pending {
                                input
                            } else {
                                if status == current.status {
                                    wb.set_error("状态未改变，无需保存");
                                    cx.notify();
                                    return;
                                }
                                let reason = text_of(&wb.sku_form.edit_reason, cx);
                                if reason.trim().is_empty() {
                                    wb.set_error("启停原因不能为空");
                                    cx.notify();
                                    return;
                                }
                                let input = SetSkuStatusInput {
                                    sku_id: current.id,
                                    status,
                                    reason,
                                    expected_version: current.version,
                                    idempotency_key: String::new(),
                                };
                                wb.sku_form.pending_status.prepare(input)
                            };
                            let backend = wb.backend.clone();
                            let result = wb
                                .runtime
                                .block_on(async move { backend.set_sku_status(input).await });
                            match &result {
                                Ok(updated) => {
                                    wb.sku_form.pending_status.clear();
                                    wb.sku_form.selected = Some(updated.clone());
                                    wb.sku_form.draft_status = updated.status;
                                }
                                Err(AppError::Storage(_)) => {}
                                Err(_) => wb.sku_form.pending_status.clear(),
                            }
                            let unknown = matches!(&result, Err(AppError::Storage(_)));
                            crate::workbench::finish_action(
                                wb,
                                if status == SkuStatus::Active {
                                    "启用商品"
                                } else {
                                    "停用商品"
                                },
                                result.map(|_| ()),
                                true,
                            );
                            if unknown {
                                wb.set_error("商品状态结果尚未确认。请点击“重试原状态请求”。");
                            } else if wb.error.is_none() {
                                clear(&mut wb.sku_form.edit_reason, window, cx);
                            }
                            cx.notify();
                        }))
                        .into_any_element()
                } else {
                    div().into_any_element()
                }),
        )
        .child(responsive_field("修改 / 启停原因", &reason, 520.))
        .child(attachment_panel)
        .child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_2()
                .child(
                    Button::new(format!("sku-save-{sku_id}"))
                        .label(if pending_update {
                            "重试原资料请求"
                        } else {
                            "保存名称和规格"
                        })
                        .primary()
                        .on_click(cx.listener(move |app, _, window, cx| {
                            let wb = app.workbench.as_mut().unwrap();
                            let Some(current) = wb.sku_form.selected.clone() else {
                                return;
                            };
                            if wb.sku_form.pending_status.has_request()
                                && !wb.sku_form.pending_update.has_request()
                            {
                                wb.set_error("请先重试原状态请求，确认结果后再编辑商品。");
                                cx.notify();
                                return;
                            }
                            let pending = wb.sku_form.pending_update.request();
                            let input = if let Some(input) = pending {
                                input
                            } else {
                                let name = text_of(&wb.sku_form.edit_name, cx);
                                if name.trim().is_empty() {
                                    wb.set_error("商品名称不能为空");
                                    cx.notify();
                                    return;
                                }
                                let specification = text_of(&wb.sku_form.edit_specification, cx);
                                let specification = (!specification.trim().is_empty())
                                    .then(|| specification.trim().to_string());
                                let reason = text_of(&wb.sku_form.edit_reason, cx);
                                if reason.trim().is_empty() {
                                    wb.set_error("修改原因不能为空");
                                    cx.notify();
                                    return;
                                }
                                let input = UpdateSkuInput {
                                    sku_id: current.id,
                                    name: name.trim().to_string(),
                                    specification,
                                    reason,
                                    expected_version: current.version,
                                    idempotency_key: String::new(),
                                };
                                wb.sku_form.pending_update.prepare(input)
                            };
                            let backend = wb.backend.clone();
                            let result = wb
                                .runtime
                                .block_on(async move { backend.update_sku(input).await });
                            match &result {
                                Ok(updated) => {
                                    wb.sku_form.pending_update.clear();
                                    wb.sku_form.selected = Some(updated.clone());
                                    wb.sku_form.draft_status = updated.status;
                                }
                                Err(AppError::Storage(_)) => {}
                                Err(_) => wb.sku_form.pending_update.clear(),
                            }
                            let unknown = matches!(&result, Err(AppError::Storage(_)));
                            crate::workbench::finish_action(
                                wb,
                                "保存商品资料",
                                result.map(|_| ()),
                                true,
                            );
                            if unknown {
                                wb.set_error("商品资料结果尚未确认。请点击“重试原资料请求”。");
                            } else if wb.error.is_none() {
                                clear(&mut wb.sku_form.edit_reason, window, cx);
                            }
                            cx.notify();
                        })),
                )
                .child(
                    Button::new(format!("sku-cancel-{sku_id}"))
                        .label(if write_pending { "结果待确认" } else { "取消" })
                        .ghost()
                        .on_click(cx.listener(|app, _, window, cx| {
                            let wb = app.workbench.as_mut().unwrap();
                            if wb.sku_form.pending_update.has_request()
                                || wb.sku_form.pending_status.has_request()
                                || wb.sku_form.attachments.is_blocking()
                            {
                                wb.set_error("上次写入或附件结果尚未确认，不能取消或切换商品。");
                                cx.notify();
                                return;
                            }
                            wb.sku_form.cancel_edit(window, cx);
                            wb.set_notice("已取消商品编辑");
                            cx.notify();
                        })),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(theme::TEXT_SECONDARY))
                        .child(if write_pending {
                            "上次写入结果尚未确认；只能重试原请求。"
                        } else {
                            "取消会恢复所选行的名称、规格和状态。"
                        }),
                ),
        )
        .into_any_element()
}

fn status_label(status: SkuStatus) -> &'static str {
    match status {
        SkuStatus::Active => "启用",
        SkuStatus::Inactive => "停用",
    }
}

pub(crate) fn set_text(
    state: &Option<Entity<InputState>>,
    value: &str,
    window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) {
    if let Some(state) = state {
        state.update(cx, |state, state_cx| {
            state.set_value(value, window, state_cx)
        });
    }
}

fn row(cells: [String; 7], header: bool, selected: bool) -> gpui::Div {
    let mut row = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_row()
        .bg(color(if header || selected {
            theme::BACKGROUND
        } else {
            theme::SURFACE
        }))
        .when(selected, |d| {
            d.border_l_2().border_color(color(theme::ACCENT))
        })
        .when(header, |d| d.font_weight(FontWeight::BOLD));
    for cell in cells {
        row = row.child(table_cell(cell));
    }
    row
}

fn table_cell(child: impl IntoElement) -> impl IntoElement {
    div()
        .flex_1()
        .min_w_0()
        .whitespace_normal()
        .px_2()
        .py_0p5()
        .border_b_1()
        .border_color(color(theme::BORDER))
        .child(child)
}

/// 保留桌面端的最大输入宽度，空间不足时收缩字段并允许所在行换行。
fn responsive_field(
    label: &'static str,
    state: &Entity<InputState>,
    width: f32,
) -> impl IntoElement {
    const LABEL_WIDTH: f32 = 110.;
    const GAP_WIDTH: f32 = 8.;
    let total_width = LABEL_WIDTH + GAP_WIDTH + width;

    div()
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .flex_basis(px(total_width))
        .flex_grow(1.)
        .flex_shrink(1.)
        .min_w_0()
        .max_w(px(total_width))
        .child(
            div()
                .w(px(LABEL_WIDTH))
                .flex_shrink_0()
                .whitespace_normal()
                .text_size(px(12.5))
                .text_right()
                .text_color(color(theme::TEXT_SECONDARY))
                .child(label),
        )
        .child(Input::new(state).flex_1().min_w_0().text_size(px(13.)))
}
