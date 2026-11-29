use crate::app::CablePilotApp;
use crate::backend::CreateOpeningStockInput;
use crate::theme::{self, color};
use crate::workbench::{section_title, text_of, Workbench};
use cablepilot_core::domain::opening_stock::{
    OpeningStockBatch, OpeningStockLineStatus, OpeningStockStatus,
};
use cablepilot_core::services::opening_stock::OpeningStockState;
use cablepilot_core::AppError;
use gpui_kit::base::Disableable;
use gpui_kit::component::button::*;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use uuid::Uuid;

#[derive(Default)]
pub struct OpeningStockPanel {
    batches: Vec<OpeningStockBatch>,
    selected: Option<OpeningStockState>,
    loaded: bool,
    loading: bool,
    busy: bool,
    pending_upload: Option<CreateOpeningStockInput>,
    reason: Option<Entity<InputState>>,
    message: Option<String>,
}

#[derive(Clone, Copy)]
enum Action {
    Approve,
    Post,
    Cancel,
}

pub fn render(
    wb: &mut Workbench,
    window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    if !wb.access.can("master.sku.manage") {
        return div().into_any_element();
    }
    let should_list = {
        let panel = &mut wb.opening_stock;
        panel.ensure(window, cx);
        if !panel.loaded && !panel.loading {
            panel.loading = true;
            true
        } else {
            false
        }
    };
    if should_list {
        start_list(wb, cx);
    }
    let panel = &wb.opening_stock;
    let batches = panel.batches.clone();
    let selected = panel.selected.clone();
    let reason = panel.reason.clone().unwrap();
    let busy = panel.busy;
    let loading = panel.loading;
    let pending = panel.pending_upload.is_some();
    let message = panel.message.clone();
    let can_adjust = wb.access.can("inventory.adjust");
    let solo = wb.mode_label == "仅此电脑使用";
    let mut root = div()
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
        .child(section_title("受控期初库存"))
        .child(
            div()
                .w_full()
                .min_w_0()
                .whitespace_normal()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("模板列：sku_code、warehouse_code、location_code、reel_code、lot_code、quantity、cost_value、quality_status。录入后必须由另一用户审批，并由审批人过账。"),
        )
        .child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_xs()
                        .text_color(color(theme::TEXT_SECONDARY))
                        .child("期初建账原因"),
                )
                .child(Input::new(&reason).min_w_0()),
        );
    root = root.child(
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap_2()
            .child(
                Button::new("opening-refresh")
                    .label("刷新期初单")
                    .compact()
                    .ghost()
                    .disabled(busy || loading)
                    .on_click(cx.listener(|app, _, _, cx| {
                        let wb = app.workbench.as_mut().unwrap();
                        if wb.opening_stock.busy || wb.opening_stock.loading {
                            return;
                        }
                        wb.opening_stock.loading = true;
                        start_list(wb, cx);
                        cx.notify();
                    })),
            )
            .child(
                Button::new("opening-upload")
                    .label(if pending {
                        "重试原期初上传"
                    } else {
                        "选择 CSV / XLSX"
                    })
                    .compact()
                    .primary()
                    .disabled(busy)
                    .on_click(cx.listener(|app, _, _, cx| {
                        let wb = app.workbench.as_mut().unwrap();
                        if wb.opening_stock.busy {
                            return;
                        }
                        if let Some(request) = wb.opening_stock.pending_upload.clone() {
                            start_upload(app, request, cx);
                        } else {
                            choose_and_upload(app, cx);
                        }
                    })),
            ),
    );
    if let Some(message) = message {
        root = root.child(
            div()
                .w_full()
                .min_w_0()
                .whitespace_normal()
                .text_color(color(theme::TEXT_SECONDARY))
                .child(message),
        );
    }
    if loading {
        root = root.child("正在读取期初单…");
    } else if batches.is_empty() {
        root = root.child(
            div()
                .py_1()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("还没有期初库存单。"),
        );
    }
    for batch in batches {
        let batch_id = batch.id;
        let is_selected = selected
            .as_ref()
            .is_some_and(|state| state.batch.id == batch_id);
        let summary = format!(
            "{} · {} · 共 {} 行 / 有效 {} / 错误 {} / 数量 {} / 成本 {}",
            batch.file_name,
            status_label(batch.status),
            batch.total_rows,
            batch.valid_rows,
            batch.invalid_rows,
            batch.total_quantity,
            batch.total_cost,
        );
        root = root.child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_2()
                .py_1()
                .px_2()
                .border_b_1()
                .border_color(color(theme::BORDER))
                .when(is_selected, |view| view.bg(color(theme::BACKGROUND)))
                .child(div().flex_1().min_w_0().whitespace_normal().child(summary))
                .child(
                    Button::new(format!("opening-select-{batch_id}"))
                        .label("查看明细")
                        .compact()
                        .ghost()
                        .disabled(busy)
                        .on_click(cx.listener(move |app, _, _, cx| {
                            let wb = app.workbench.as_mut().unwrap();
                            if wb.opening_stock.busy {
                                return;
                            }
                            wb.opening_stock.busy = true;
                            wb.opening_stock.message = None;
                            start_select(app, batch_id, cx);
                            cx.notify();
                        })),
                ),
        );
    }
    if let Some(state) = selected {
        root = root.child(render_detail(state, busy, can_adjust, solo, cx));
    }
    root.into_any_element()
}

impl OpeningStockPanel {
    fn ensure(&mut self, window: &mut Window, cx: &mut Context<CablePilotApp>) {
        if self.reason.is_none() {
            self.reason = Some(
                cx.new(|cx| InputState::new(window, cx).placeholder("例如：系统上线期初建账")),
            );
        }
    }
}

fn render_detail(
    state: OpeningStockState,
    busy: bool,
    can_adjust: bool,
    solo: bool,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let batch = &state.batch;
    let batch_id = batch.id;
    let version = batch.version;
    let status = batch.status;
    let invalid = state
        .lines
        .iter()
        .filter(|line| line.status == OpeningStockLineStatus::Invalid)
        .count();
    let mut detail = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_2()
        .mt_2()
        .p_2()
        .bg(color(theme::BACKGROUND))
        .rounded_sm()
        .child(section_title(&format!("期初明细 · {}", batch.file_name)))
        .child(
            div()
                .whitespace_normal()
                .text_color(color(theme::TEXT_SECONDARY))
                .child(format!(
                    "状态：{} · 版本：{} · 原因：{} · 文件哈希：{}",
                    status_label(status),
                    version,
                    batch.reason,
                    batch.file_sha256,
                )),
        )
        .child(
            div()
                .whitespace_normal()
                .text_color(color(theme::TEXT_SECONDARY))
                .child(format!(
                    "总行数 {} · 有效 {} · 错误 {} · 盘号 {} · 数量 {} · 成本 {}",
                    batch.total_rows,
                    batch.valid_rows,
                    invalid,
                    batch.total_reels,
                    batch.total_quantity,
                    batch.total_cost,
                )),
        );
    if status == OpeningStockStatus::Draft {
        detail = detail.child(
            div()
                .whitespace_normal()
                .text_color(color(theme::TEXT_SECONDARY))
                .child(if solo {
                    "本机操作员录入；审批和过账使用独立的本机复核员身份。"
                } else {
                    "请由另一名具备库存调整权限的用户审批并过账。"
                }),
        );
    }
    detail = detail.child(
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap_2()
            .child(
                Button::new(format!("opening-approve-{batch_id}"))
                    .label(if solo { "复核员审批" } else { "审批" })
                    .compact()
                    .primary()
                    .disabled(
                        busy || !can_adjust || status != OpeningStockStatus::Draft || invalid > 0,
                    )
                    .on_click(cx.listener(move |app, _, _, cx| {
                        start_action(app, batch_id, version, Action::Approve, cx)
                    })),
            )
            .child(
                Button::new(format!("opening-post-{batch_id}"))
                    .label(if solo {
                        "复核员过账"
                    } else {
                        "确认过账"
                    })
                    .compact()
                    .primary()
                    .disabled(busy || !can_adjust || status != OpeningStockStatus::Approved)
                    .on_click(cx.listener(move |app, _, _, cx| {
                        start_action(app, batch_id, version, Action::Post, cx)
                    })),
            )
            .child(
                Button::new(format!("opening-cancel-{batch_id}"))
                    .label("取消草稿")
                    .compact()
                    .ghost()
                    .disabled(busy || status != OpeningStockStatus::Draft)
                    .on_click(cx.listener(move |app, _, _, cx| {
                        start_action(app, batch_id, version, Action::Cancel, cx)
                    })),
            ),
    );
    for line in state.lines.iter().take(200) {
        let issues = line
            .errors
            .iter()
            .map(|error| {
                format!(
                    "{}：{}（{}）",
                    error.column, error.message, error.suggestion
                )
            })
            .collect::<Vec<_>>()
            .join("；");
        detail = detail.child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_col()
                .gap_0p5()
                .py_1()
                .px_2()
                .border_b_1()
                .border_color(color(theme::BORDER))
                .child(format!(
                    "第 {} 行 · {} · 数量 {} · 成本 {} · 盘号 {}",
                    line.row_no,
                    if line.status == OpeningStockLineStatus::Valid {
                        "有效"
                    } else {
                        "错误"
                    },
                    line.quantity,
                    line.cost_value,
                    line.reel_code.as_deref().unwrap_or("—"),
                ))
                .when(!issues.is_empty(), |view| {
                    view.child(
                        div()
                            .whitespace_normal()
                            .text_color(color(theme::WARNING))
                            .child(issues),
                    )
                }),
        );
    }
    if state.lines.len() > 200 {
        detail = detail.child(
            div()
                .text_color(color(theme::TEXT_SECONDARY))
                .child(format!("仅显示前 200 行，共 {} 行。", state.lines.len())),
        );
    }
    detail.into_any_element()
}

fn status_label(status: OpeningStockStatus) -> &'static str {
    match status {
        OpeningStockStatus::Draft => "草稿",
        OpeningStockStatus::Approved => "已审批",
        OpeningStockStatus::Posted => "已过账",
        OpeningStockStatus::Cancelled => "已取消",
    }
}

fn start_list(wb: &mut Workbench, cx: &mut Context<CablePilotApp>) {
    let backend = wb.backend.clone();
    let runtime = wb.runtime.clone();
    cx.spawn(async move |view, cx| {
        let result = cx
            .background_spawn(runtime.spawn(async move { backend.list_opening_stock().await }))
            .await
            .unwrap_or_else(|error| Err(AppError::Storage(format!("期初列表任务异常：{error}"))));
        let _ = view.update(cx, |app, cx| {
            if let Some(wb) = app.workbench.as_mut() {
                wb.opening_stock.loading = false;
                match result {
                    Ok(batches) => {
                        wb.opening_stock.batches = batches;
                        wb.opening_stock.loaded = true;
                        wb.opening_stock.message = None;
                    }
                    Err(error) => {
                        wb.opening_stock.message = Some(format!("期初列表加载失败：{error}"))
                    }
                }
            }
            cx.notify();
            true
        });
    })
    .detach();
}

fn start_select(app: &mut CablePilotApp, batch_id: Uuid, cx: &mut Context<CablePilotApp>) {
    let wb = app.workbench.as_mut().unwrap();
    let backend = wb.backend.clone();
    let runtime = wb.runtime.clone();
    cx.spawn(async move |view, cx| {
        let result = cx
            .background_spawn(
                runtime.spawn(async move { backend.get_opening_stock(batch_id).await }),
            )
            .await
            .unwrap_or_else(|error| Err(AppError::Storage(format!("期初明细任务异常：{error}"))));
        let _ = view.update(cx, |app, cx| {
            if let Some(wb) = app.workbench.as_mut() {
                wb.opening_stock.busy = false;
                match result {
                    Ok(state) => {
                        wb.opening_stock.selected = Some(state);
                        wb.opening_stock.message = None;
                    }
                    Err(error) => {
                        wb.opening_stock.message = Some(format!("期初明细加载失败：{error}"))
                    }
                }
            }
            cx.notify();
            true
        });
    })
    .detach();
}

fn choose_and_upload(app: &mut CablePilotApp, cx: &mut Context<CablePilotApp>) {
    let wb = app.workbench.as_mut().unwrap();
    let reason = text_of(&wb.opening_stock.reason, cx).trim().to_string();
    if reason.is_empty() {
        wb.opening_stock.message = Some("请先填写期初建账原因。".into());
        cx.notify();
        return;
    }
    let backend = wb.backend.clone();
    let runtime = wb.runtime.clone();
    wb.opening_stock.busy = true;
    wb.opening_stock.message = None;
    cx.notify();
    cx.spawn(async move |view, cx| {
        let picked = rfd::AsyncFileDialog::new()
            .set_title("选择期初库存文件")
            .add_filter("Excel / CSV", &["csv", "xlsx"])
            .pick_file()
            .await;
        let Some(picked) = picked else {
            let _ = view.update(cx, |app, cx| {
                if let Some(wb) = app.workbench.as_mut() {
                    wb.opening_stock.busy = false;
                }
                cx.notify();
                true
            });
            return;
        };
        let path = picked.path().to_path_buf();
        let Some(file_name) = path
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_string)
        else {
            let _ = view.update(cx, |app, cx| {
                if let Some(wb) = app.workbench.as_mut() {
                    wb.opening_stock.busy = false;
                    wb.opening_stock.message = Some("期初文件名不是有效 UTF-8".into());
                }
                cx.notify();
                true
            });
            return;
        };
        let lower = file_name.to_ascii_lowercase();
        let declared_mime = if lower.ends_with(".csv") {
            "text/csv"
        } else if lower.ends_with(".xlsx") {
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
        } else {
            ""
        };
        let read_path = path.clone();
        let read = cx
            .background_spawn(runtime.spawn(async move {
                tokio::fs::read(read_path)
                    .await
                    .map_err(|error| AppError::Storage(format!("读取期初文件失败：{error}")))
            }))
            .await
            .unwrap_or_else(|error| Err(AppError::Storage(format!("期初读取任务异常：{error}"))));
        let content = match read {
            Ok(content) => content,
            Err(error) => {
                let _ = view.update(cx, |app, cx| {
                    if let Some(wb) = app.workbench.as_mut() {
                        wb.opening_stock.busy = false;
                        wb.opening_stock.message = Some(error.to_string());
                    }
                    cx.notify();
                    true
                });
                return;
            }
        };
        let request = CreateOpeningStockInput {
            file_name,
            declared_mime: declared_mime.into(),
            idempotency_key: cablepilot_core::domain::ids::new_id().to_string(),
            content,
            reason,
        };
        let prepared = view.update(cx, |app, cx| {
            let wb = app.workbench.as_mut().unwrap();
            wb.opening_stock.pending_upload = Some(request.clone());
            cx.notify();
            request
        });
        let Some(prepared) = prepared.ok() else {
            return;
        };
        let result = cx
            .background_spawn(
                runtime.spawn(async move { backend.create_opening_stock(prepared).await }),
            )
            .await
            .unwrap_or_else(|error| Err(AppError::Storage(format!("期初上传任务异常：{error}"))));
        let _ = view.update(cx, |app, cx| {
            if let Some(wb) = app.workbench.as_mut() {
                wb.opening_stock.busy = false;
                match result {
                    Ok(state) => {
                        wb.opening_stock.pending_upload = None;
                        wb.opening_stock
                            .batches
                            .retain(|item| item.id != state.batch.id);
                        wb.opening_stock.batches.insert(0, state.batch.clone());
                        wb.opening_stock.selected = Some(state);
                        wb.opening_stock.message =
                            Some("期初单已创建，请检查逐行校验结果。".into());
                    }
                    Err(error) => wb.opening_stock.message = Some(format!("期初上传失败：{error}")),
                }
            }
            cx.notify();
            true
        });
    })
    .detach();
}

fn start_upload(
    app: &mut CablePilotApp,
    request: CreateOpeningStockInput,
    cx: &mut Context<CablePilotApp>,
) {
    let wb = app.workbench.as_mut().unwrap();
    let backend = wb.backend.clone();
    let runtime = wb.runtime.clone();
    wb.opening_stock.busy = true;
    wb.opening_stock.message = None;
    cx.notify();
    cx.spawn(async move |view, cx| {
        let result = cx
            .background_spawn(
                runtime.spawn(async move { backend.create_opening_stock(request).await }),
            )
            .await
            .unwrap_or_else(|error| Err(AppError::Storage(format!("期初上传任务异常：{error}"))));
        let _ = view.update(cx, |app, cx| {
            if let Some(wb) = app.workbench.as_mut() {
                wb.opening_stock.busy = false;
                match result {
                    Ok(state) => {
                        wb.opening_stock.pending_upload = None;
                        wb.opening_stock
                            .batches
                            .retain(|item| item.id != state.batch.id);
                        wb.opening_stock.batches.insert(0, state.batch.clone());
                        wb.opening_stock.selected = Some(state);
                        wb.opening_stock.message = Some("期初单已创建。".into());
                    }
                    Err(error) => wb.opening_stock.message = Some(format!("期初上传失败：{error}")),
                }
            }
            cx.notify();
            true
        });
    })
    .detach();
}

fn start_action(
    app: &mut CablePilotApp,
    batch_id: Uuid,
    version: i64,
    action: Action,
    cx: &mut Context<CablePilotApp>,
) {
    let wb = app.workbench.as_mut().unwrap();
    let backend = wb.backend.clone();
    let runtime = wb.runtime.clone();
    wb.opening_stock.busy = true;
    wb.opening_stock.message = None;
    cx.notify();
    cx.spawn(async move |view, cx| {
        let result = cx
            .background_spawn(runtime.spawn(async move {
                match action {
                    Action::Approve => backend.approve_opening_stock(batch_id, version).await,
                    Action::Post => backend.post_opening_stock(batch_id, version).await,
                    Action::Cancel => backend.cancel_opening_stock(batch_id, version).await,
                }
            }))
            .await
            .unwrap_or_else(|error| Err(AppError::Storage(format!("期初操作任务异常：{error}"))));
        let _ = view.update(cx, |app, cx| {
            if let Some(wb) = app.workbench.as_mut() {
                wb.opening_stock.busy = false;
                match result {
                    Ok(state) => {
                        wb.opening_stock
                            .batches
                            .retain(|item| item.id != state.batch.id);
                        wb.opening_stock.batches.insert(0, state.batch.clone());
                        wb.opening_stock.message = Some(match action {
                            Action::Approve => "期初单已审批，必须由审批人过账。".into(),
                            Action::Post => "期初库存已原子过账。".into(),
                            Action::Cancel => "期初草稿已取消。".into(),
                        });
                        wb.opening_stock.selected = Some(state);
                    }
                    Err(error) => wb.opening_stock.message = Some(format!("期初操作失败：{error}")),
                }
            }
            cx.notify();
            true
        });
    })
    .detach();
}
