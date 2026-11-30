//! 原生打印中心：冻结快照、版式预览、PDF 导出和 Windows 后台打印。

use crate::app::CablePilotApp;
use crate::backend::WorkspaceAccess;
use crate::printing::{self, RenderedDocument, FONT_FAMILY, FONT_SHA256};
use crate::theme::{self, color};
use crate::workbench::{field, picker_row, section_title, Workbench};
use cablepilot_core::domain::identity::permission;
use cablepilot_core::domain::master::{Sku, Warehouse};
use cablepilot_core::domain::print::{
    PrintFailure, PrintJob, PrintJobStatus, PrintMargins, PrintOrientation, PrintPrinter,
    PrintSourceType,
};
use cablepilot_core::domain::sales::{SalesDelivery, SalesDeliveryLine};
use cablepilot_core::services::printing::PreparePrintCommand;
use cablepilot_core::AppError;
use gpui_kit::base::Disableable;
use gpui_kit::component::button::*;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use uuid::Uuid;

pub struct PrintingForm {
    source_type: PrintSourceType,
    selected_document: Option<Uuid>,
    selected_printer: Option<String>,
    printers: Vec<PrintPrinter>,
    printers_loaded: bool,
    deliveries: Option<Vec<(SalesDelivery, Vec<SalesDeliveryLine>)>>,
    deliveries_loading: bool,
    paper: Paper,
    orientation: PrintOrientation,
    margin: Option<Entity<InputState>>,
    copies: Option<Entity<InputState>>,
    terminal: Option<Entity<InputState>>,
    subscriptions: Vec<Subscription>,
    job: Option<PrintJob>,
    rendered: Option<RenderedDocument>,
    busy: bool,
    message: Option<PanelMessage>,
    generation: u64,
}

impl Default for PrintingForm {
    fn default() -> Self {
        Self {
            source_type: PrintSourceType::SalesOrder,
            selected_document: None,
            selected_printer: None,
            printers: Vec::new(),
            printers_loaded: false,
            deliveries: None,
            deliveries_loading: false,
            paper: Paper::A4,
            orientation: PrintOrientation::Portrait,
            margin: None,
            copies: None,
            terminal: None,
            subscriptions: Vec::new(),
            job: None,
            rendered: None,
            busy: false,
            message: None,
            generation: 0,
        }
    }
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Paper {
    #[default]
    A4,
    A5,
}

#[derive(Clone)]
enum PanelMessage {
    Info(String),
    Error(String),
}

const FIRST_RELEASE_SOURCES: [PrintSourceType; 10] = [
    PrintSourceType::SalesQuote,
    PrintSourceType::SalesOrder,
    PrintSourceType::PurchaseOrder,
    PrintSourceType::GoodsReceipt,
    PrintSourceType::SalesDelivery,
    PrintSourceType::TransferOrder,
    PrintSourceType::StockCount,
    PrintSourceType::PartnerStatement,
    PrintSourceType::Reel,
    PrintSourceType::QualityInspection,
];

fn source_label(source_type: PrintSourceType) -> &'static str {
    match source_type {
        PrintSourceType::SalesQuote => "销售报价",
        PrintSourceType::SalesOrder => "销售订单",
        PrintSourceType::PurchaseOrder => "采购订单",
        PrintSourceType::GoodsReceipt => "收货单",
        PrintSourceType::SalesDelivery => "销售出库单",
        PrintSourceType::QualityInspection => "质量检验单",
        PrintSourceType::Reel => "电缆盘",
        PrintSourceType::TransferOrder => "仓库调拨单",
        PrintSourceType::StockCount => "库存盘点单",
        PrintSourceType::PartnerStatement => "往来对账单",
    }
}

fn source_available(access: &WorkspaceAccess, source_type: PrintSourceType) -> bool {
    let (required, module): (&[&str], &str) = match source_type {
        PrintSourceType::SalesQuote => (&[permission::SALES_MANAGE], "quotes"),
        PrintSourceType::SalesOrder => (&[permission::SALES_MANAGE], "sales"),
        PrintSourceType::PurchaseOrder => (&[permission::PURCHASE_MANAGE], "purchase"),
        PrintSourceType::GoodsReceipt => (
            &[permission::INVENTORY_RECEIVE, permission::INVENTORY_VIEW],
            "reels",
        ),
        PrintSourceType::SalesDelivery => (&[permission::SALES_MANAGE], "sales"),
        PrintSourceType::TransferOrder => (
            &[permission::INVENTORY_ADJUST, permission::INVENTORY_VIEW],
            "transfers",
        ),
        PrintSourceType::StockCount => (
            &[permission::INVENTORY_ADJUST, permission::INVENTORY_VIEW],
            "warehouses",
        ),
        PrintSourceType::PartnerStatement => (&[permission::FINANCE_VIEW], "partners"),
        PrintSourceType::Reel | PrintSourceType::QualityInspection => {
            (&[permission::INVENTORY_VIEW], "reels")
        }
    };
    access.can(permission::PRINT_DOCUMENT)
        && required.iter().all(|required| access.can(required))
        && !access
            .unavailable_modules
            .iter()
            .any(|unavailable| unavailable == module)
}

fn signoff_hint(source_type: PrintSourceType) -> &'static str {
    match source_type {
        PrintSourceType::SalesOrder => "打印件含客户签收栏；实际交付以物流签收记录为准。",
        PrintSourceType::PurchaseOrder => "打印件含供应商签收栏；实际到货以收货单为准。",
        PrintSourceType::GoodsReceipt => "打印件含收货确认栏；实际入库以过账记录为准。",
        PrintSourceType::SalesDelivery => "打印件含客户签收栏；实际交付以物流签收记录为准。",
        PrintSourceType::TransferOrder => "打印件含调入/调出确认栏；实际调拨以库存流水为准。",
        PrintSourceType::StockCount => "打印件含盘点复核栏；实际库存以盘点结果为准。",
        PrintSourceType::PartnerStatement => "打印件含往来对账确认栏；实际结算以财务核销记录为准。",
        PrintSourceType::Reel => "打印件含盘号复核栏；实际库存以当前盘台账为准。",
        PrintSourceType::SalesQuote => "打印件含客户确认栏；实际成交以销售订单为准。",
        PrintSourceType::QualityInspection => {
            "打印件含检验与审批记录；实际质量结论以系统中的审批记录为准。"
        }
    }
}

impl PrintingForm {
    fn ensure(&mut self, window: &mut Window, cx: &mut Context<CablePilotApp>) {
        for (placeholder, default, slot) in [
            ("页边距（毫米）", "12", &mut self.margin),
            ("打印份数", "1", &mut self.copies),
            ("终端标识", "LOCAL", &mut self.terminal),
        ] {
            if slot.is_some() {
                continue;
            }
            let state = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(placeholder)
                    .default_value(default)
            });
            let subscription = cx.subscribe(&state, move |_, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            });
            self.subscriptions.push(subscription);
            *slot = Some(state);
        }
    }

    pub(crate) fn invalidate(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.deliveries = None;
        self.deliveries_loading = false;
        self.job = None;
        self.rendered = None;
        self.message = None;
    }
}

fn input_text(state: &Option<Entity<InputState>>, cx: &Context<CablePilotApp>) -> String {
    state
        .as_ref()
        .map(|state| state.read(cx).value().to_string())
        .unwrap_or_default()
}

fn command(
    form: &PrintingForm,
    cx: &Context<CablePilotApp>,
) -> Result<cablepilot_core::domain::print::PrintCommand, String> {
    let margin = input_text(&form.margin, cx)
        .trim()
        .parse::<u32>()
        .map_err(|_| "页边距必须是整数".to_string())?;
    if !(5..=30).contains(&margin) {
        return Err("页边距必须在 5–30 毫米之间".into());
    }
    let copies = input_text(&form.copies, cx)
        .trim()
        .parse::<u16>()
        .map_err(|_| "打印份数必须是整数".to_string())?;
    if !(1..=99).contains(&copies) {
        return Err("打印份数必须在 1–99 之间".into());
    }
    let terminal = input_text(&form.terminal, cx);
    if terminal.trim().is_empty()
        || terminal.trim() != terminal
        || terminal.chars().any(char::is_control)
    {
        return Err("终端标识不能为空，且不能包含首尾空白或控制字符".into());
    }
    let paper = match form.paper {
        Paper::A4 => printing::a4(),
        Paper::A5 => printing::a5(),
    };
    Ok(cablepilot_core::domain::print::PrintCommand {
        paper,
        orientation: form.orientation,
        margins: PrintMargins {
            top_mm: margin,
            right_mm: margin,
            bottom_mm: margin,
            left_mm: margin,
        },
        copies,
        font_family: FONT_FAMILY.into(),
        font_sha256: FONT_SHA256.into(),
        logo_sha256: None,
    })
}

fn selected_printer(form: &PrintingForm) -> Result<PrintPrinter, String> {
    form.selected_printer
        .as_ref()
        .and_then(|id| {
            form.printers
                .iter()
                .find(|printer| &printer.printer_id == id)
        })
        .cloned()
        .ok_or_else(|| "请选择一台可用的 Windows 打印机".to_string())
}

fn load_printers(app: &mut CablePilotApp, cx: &mut Context<CablePilotApp>) {
    let Some(wb) = app.workbench.as_mut() else {
        return;
    };
    if wb.printing_form.printers_loaded || wb.printing_form.busy {
        return;
    }
    wb.printing_form.printers_loaded = true;
    let runtime = wb.runtime.clone();
    cx.spawn(async move |view, cx| {
        let result = cx
            .background_spawn(runtime.spawn(async {
                let printers = printing::list_printers()?;
                let default = printing::default_printer().ok().flatten();
                Ok::<_, AppError>((printers, default))
            }))
            .await
            .unwrap_or_else(|error| Err(AppError::Storage(format!("打印机枚举任务异常：{error}"))));
        let _ = view.update(cx, |app, cx| {
            if let Some(wb) = app.workbench.as_mut() {
                let form = &mut wb.printing_form;
                match result {
                    Ok((printers, default)) => {
                        if form.selected_printer.is_none() {
                            form.selected_printer = default
                                .or_else(|| printers.first().cloned())
                                .map(|printer| printer.printer_id);
                        }
                        form.printers = printers;
                    }
                    Err(error) => {
                        form.message = Some(PanelMessage::Error(format!("无法枚举打印机：{error}")))
                    }
                }
            }
            cx.notify();
            true
        });
    })
    .detach();
}

fn load_deliveries(app: &mut CablePilotApp, cx: &mut Context<CablePilotApp>) {
    let Some(wb) = app.workbench.as_mut() else {
        return;
    };
    if !source_available(&wb.access, PrintSourceType::SalesDelivery)
        || wb.printing_form.deliveries.is_some()
        || wb.printing_form.deliveries_loading
    {
        return;
    }
    let backend = wb.backend.clone();
    let runtime = wb.runtime.clone();
    let workspace_id = wb.workspace_id;
    let generation = wb.printing_form.generation;
    wb.printing_form.deliveries_loading = true;
    cx.notify();
    cx.spawn(async move |view, cx| {
        let result = cx
            .background_spawn(
                runtime.spawn(async move { backend.list_sales_deliveries(None).await }),
            )
            .await
            .unwrap_or_else(|error| {
                Err(AppError::Storage(format!(
                    "销售出库单加载任务异常：{error}"
                )))
            });
        let _ = view.update(cx, |app, cx| {
            let Some(wb) = app.workbench.as_mut() else {
                return true;
            };
            if wb.workspace_id != workspace_id
                || wb.printing_form.generation != generation
                || wb.printing_form.source_type != PrintSourceType::SalesDelivery
            {
                return true;
            }
            let form = &mut wb.printing_form;
            form.deliveries_loading = false;
            match result {
                Ok(deliveries) => form.deliveries = Some(deliveries),
                Err(error) => {
                    form.message = Some(PanelMessage::Error(format!(
                        "无法加载销售出库单：{error}；请重新选择此来源重试。"
                    )));
                }
            }
            cx.notify();
            true
        });
    })
    .detach();
}

fn prepare_preview(app: &mut CablePilotApp, cx: &mut Context<CablePilotApp>) {
    let Some(wb) = app.workbench.as_mut() else {
        return;
    };
    if wb.printing_form.busy {
        return;
    }
    let source_type = wb.printing_form.source_type;
    let source_name = source_label(source_type);
    if !source_available(&wb.access, source_type) {
        wb.printing_form.message = Some(PanelMessage::Error(format!(
            "当前账号无权读取或打印{source_name}"
        )));
        return;
    }
    let Some(document_id) = wb.printing_form.selected_document else {
        wb.printing_form.message = Some(PanelMessage::Error(format!("请先选择{source_name}")));
        return;
    };
    let source_version = source_version(wb, source_type, document_id);
    let Some(source_version) = source_version else {
        wb.printing_form.message = Some(PanelMessage::Error(format!(
            "所选{source_name}已变化，请刷新工作区"
        )));
        return;
    };
    let print_command = match command(&wb.printing_form, cx) {
        Ok(value) => value,
        Err(error) => {
            wb.printing_form.message = Some(PanelMessage::Error(error));
            return;
        }
    };
    let terminal = input_text(&wb.printing_form.terminal, cx);
    let backend = wb.backend.clone();
    let runtime = wb.runtime.clone();
    wb.printing_form.busy = true;
    wb.printing_form.invalidate();
    let generation = wb.printing_form.generation;
    cx.notify();
    cx.spawn(async move |view, cx| {
        let result = cx
            .background_spawn(runtime.spawn(async move {
                let job = backend
                    .prepare_print(PreparePrintCommand {
                        source_type,
                        source_id: document_id,
                        source_version,
                        command: print_command,
                        terminal_id: terminal,
                    })
                    .await?;
                let rendered = printing::render_snapshot(job.snapshot())?;
                Ok::<_, AppError>((job, rendered))
            }))
            .await
            .unwrap_or_else(|error| Err(AppError::Storage(format!("打印预览任务异常：{error}"))));
        let _ = view.update(cx, |app, cx| {
            if let Some(wb) = app.workbench.as_mut() {
                let form = &mut wb.printing_form;
                if form.generation != generation {
                    return true;
                }
                form.busy = false;
                match result {
                    Ok((job, rendered)) => {
                        form.message = Some(PanelMessage::Info(format!(
                            "已冻结快照并生成 {} 页 PDF",
                            rendered.pages.len()
                        )));
                        form.job = Some(job);
                        form.rendered = Some(rendered);
                    }
                    Err(error) => {
                        form.message =
                            Some(PanelMessage::Error(format!("生成打印预览失败：{error}")))
                    }
                }
            }
            cx.notify();
            true
        });
    })
    .detach();
}

fn export_pdf(app: &mut CablePilotApp, cx: &mut Context<CablePilotApp>) {
    let Some(wb) = app.workbench.as_mut() else {
        return;
    };
    if wb.printing_form.busy {
        return;
    }
    let (Some(job), Some(rendered)) = (&wb.printing_form.job, &wb.printing_form.rendered) else {
        wb.printing_form.message = Some(PanelMessage::Error("请先生成打印预览".into()));
        return;
    };
    let job = job.clone();
    let rendered = rendered.clone();
    let backend = wb.backend.clone();
    let runtime = wb.runtime.clone();
    let generation = wb.printing_form.generation;
    let source_type = job.snapshot().document.source_type;
    let source_name = source_label(source_type);
    let document_path = match source_type {
        PrintSourceType::SalesOrder => "/order/document_no",
        PrintSourceType::Reel => "/reel/reel_code",
        _ => "/document/document_no",
    };
    let file_name = job
        .snapshot()
        .redacted_dto
        .pointer(document_path)
        .and_then(serde_json::Value::as_str)
        .unwrap_or(source_name)
        .to_string();
    wb.printing_form.busy = true;
    wb.printing_form.message = None;
    cx.notify();
    cx.spawn(async move |view, cx| {
        let target = rfd::AsyncFileDialog::new()
            .set_title(format!("导出并打开{source_name}打印 PDF"))
            .set_file_name(format!("{file_name}.pdf"))
            .add_filter("PDF 文档", &["pdf"])
            .save_file()
            .await;
        let Some(target) = target else {
            let _ = view.update(cx, |app, cx| {
                if let Some(wb) = app.workbench.as_mut() {
                    if wb.printing_form.generation == generation {
                        wb.printing_form.busy = false;
                        wb.printing_form.message =
                            Some(PanelMessage::Info("已取消 PDF 导出".into()));
                    }
                }
                cx.notify();
                true
            });
            return;
        };
        let file_name = target.file_name();
        let path = target.path().to_path_buf();
        let bytes = rendered.pdf.clone();
        let write = cx
            .background_spawn(runtime.spawn(async move {
                target
                    .write(&bytes)
                    .await
                    .map_err(|error| AppError::Storage(format!("写入 PDF 失败：{error}")))
            }))
            .await
            .unwrap_or_else(|error| Err(AppError::Storage(format!("PDF 写入任务异常：{error}"))));
        let write = match write {
            Ok(()) => Ok(()),
            Err(error) => Err(error),
        };
        if write.is_ok() {
            let job_id = job.id;
            let version = job.version;
            let hash = rendered.sha256.clone();
            let audit =
                cx.background_spawn(runtime.spawn(async move {
                    backend.record_print_export(job_id, version, hash).await
                }))
                .await
                .unwrap_or_else(|error| {
                    Err(AppError::Storage(format!("导出审计任务异常：{error}")))
                });
            let _ = cx
                .background_spawn(runtime.spawn(async move {
                    let _ = std::process::Command::new("explorer.exe")
                        .arg(&path)
                        .spawn();
                }))
                .await;
            let _ = view.update(cx, |app, cx| {
                if let Some(wb) = app.workbench.as_mut() {
                    if wb.printing_form.generation == generation {
                        wb.printing_form.busy = false;
                        wb.printing_form.message = Some(if audit.is_ok() {
                            PanelMessage::Info(format!("PDF 已导出并打开：{file_name}"))
                        } else {
                            PanelMessage::Error(format!(
                                "PDF 已保存，但导出审计失败：{}",
                                audit.err().unwrap()
                            ))
                        });
                    }
                }
                cx.notify();
                true
            });
            return;
        }
        let _ = view.update(cx, |app, cx| {
            if let Some(wb) = app.workbench.as_mut() {
                if wb.printing_form.generation == generation {
                    wb.printing_form.busy = false;
                    wb.printing_form.message =
                        Some(PanelMessage::Error(format!("{}", write.err().unwrap())));
                }
            }
            cx.notify();
            true
        });
    })
    .detach();
}

fn submit_print(app: &mut CablePilotApp, cx: &mut Context<CablePilotApp>) {
    let Some(wb) = app.workbench.as_mut() else {
        return;
    };
    if wb.printing_form.busy {
        return;
    }
    let printer = match selected_printer(&wb.printing_form) {
        Ok(printer) => printer,
        Err(error) => {
            wb.printing_form.message = Some(PanelMessage::Error(error));
            return;
        }
    };
    let (Some(job), Some(rendered)) = (&wb.printing_form.job, &wb.printing_form.rendered) else {
        wb.printing_form.message = Some(PanelMessage::Error("请先生成打印预览".into()));
        return;
    };
    let job = job.clone();
    let rendered = rendered.clone();
    let form_job_id = job.id;
    let backend = wb.backend.clone();
    let backend_for_latest = backend.clone();
    let runtime = wb.runtime.clone();
    let generation = wb.printing_form.generation;
    wb.printing_form.busy = true;
    wb.printing_form.message = Some(PanelMessage::Info("正在提交到 Windows 打印后台…".into()));
    cx.notify();
    cx.spawn(async move |view, cx| {
        let result = cx
            .background_spawn(runtime.spawn(async move {
                let job_id = job.id;
                let version = job.version;
                let started = match job.status {
                    PrintJobStatus::Prepared => {
                        backend
                            .begin_print_job(job_id, version, printer.clone())
                            .await?
                    }
                    PrintJobStatus::Failed => {
                        backend
                            .retry_print_job(job_id, version, printer.clone())
                            .await?
                    }
                    status => {
                        return Err(AppError::Validation(format!(
                            "状态 {status:?} 不能提交打印"
                        )));
                    }
                };
                let render_result = printing::print_rendered(&started, &rendered, &printer);
                match render_result {
                    Ok(()) => {
                        backend
                            .spool_print_job(
                                job_id,
                                started.version,
                                rendered.pages.len() as u32,
                                rendered.sha256.clone(),
                            )
                            .await
                    }
                    Err(error) => {
                        let failure = PrintFailure {
                            code: "DEVICE_SUBMIT_FAILED".into(),
                            message: error.to_string(),
                            pages: None,
                            output_sha256: None,
                        };
                        backend
                            .fail_print_job(job_id, started.version, failure)
                            .await?;
                        Err(error)
                    }
                }
            }))
            .await
            .unwrap_or_else(|error| Err(AppError::Storage(format!("设备打印任务异常：{error}"))));
        let latest = if result.is_err() {
            cx.background_spawn(
                runtime.spawn(async move { backend_for_latest.get_print_job(form_job_id).await }),
            )
            .await
            .ok()
            .and_then(|result| result.ok())
        } else {
            None
        };
        let _ = view.update(cx, |app, cx| {
            if let Some(wb) = app.workbench.as_mut() {
                let form = &mut wb.printing_form;
                if form.generation != generation {
                    return true;
                }
                form.busy = false;
                match result {
                    Ok(job) => {
                        form.message = Some(PanelMessage::Info(
                            "已进入 Windows 打印后台；这不代表纸张已打印成功".into(),
                        ));
                        form.job = Some(job);
                    }
                    Err(error) => {
                        if let Some(job) = latest {
                            form.job = Some(job);
                        }
                        form.message = Some(PanelMessage::Error(format!("打印提交失败：{error}")));
                    }
                }
            }
            cx.notify();
            true
        });
    })
    .detach();
}

fn cancel_job(app: &mut CablePilotApp, cx: &mut Context<CablePilotApp>) {
    let Some(wb) = app.workbench.as_mut() else {
        return;
    };
    let Some(job) = wb.printing_form.job.clone() else {
        return;
    };
    let backend = wb.backend.clone();
    let runtime = wb.runtime.clone();
    let generation = wb.printing_form.generation;
    wb.printing_form.busy = true;
    cx.spawn(async move |view, cx| {
        let result = cx
            .background_spawn(
                runtime.spawn(async move { backend.cancel_print_job(job.id, job.version).await }),
            )
            .await
            .unwrap_or_else(|error| Err(AppError::Storage(format!("取消打印任务异常：{error}"))));
        let _ = view.update(cx, |app, cx| {
            if let Some(wb) = app.workbench.as_mut() {
                let form = &mut wb.printing_form;
                if form.generation != generation {
                    return true;
                }
                form.busy = false;
                match result {
                    Ok(job) => {
                        form.message = Some(PanelMessage::Info("打印任务已取消".into()));
                        form.job = Some(job);
                    }
                    Err(error) => {
                        form.message = Some(PanelMessage::Error(format!("取消失败：{error}")))
                    }
                }
            }
            cx.notify();
            true
        });
    })
    .detach();
}

pub fn render(
    app: &mut CablePilotApp,
    window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    {
        let Some(wb) = app.workbench.as_mut() else {
            return div().into_any_element();
        };
        wb.printing_form.ensure(window, cx);
    }
    load_printers(app, cx);
    let mut source_data_available;
    let source_type;
    {
        let Some(wb) = app.workbench.as_mut() else {
            return div().into_any_element();
        };
        source_data_available = source_available(&wb.access, wb.printing_form.source_type);
        if !wb.printing_form.busy && !source_data_available {
            if let Some(available) = FIRST_RELEASE_SOURCES
                .into_iter()
                .find(|source_type| source_available(&wb.access, *source_type))
            {
                wb.printing_form.source_type = available;
                wb.printing_form.selected_document = None;
                wb.printing_form.invalidate();
                source_data_available = true;
            }
        }
        source_type = wb.printing_form.source_type;
    }
    if source_type == PrintSourceType::SalesDelivery {
        load_deliveries(app, cx);
    }
    let Some(wb) = app.workbench.as_mut() else {
        return div().into_any_element();
    };
    let source_name = source_label(source_type);
    let documents: Vec<(Uuid, String, String)> = if source_data_available {
        document_entries(wb, source_type)
    } else {
        Vec::new()
    };
    let document_ids: Vec<Uuid> = documents.iter().map(|(id, _, _)| *id).collect();
    {
        let form = &mut wb.printing_form;
        if !form.busy {
            if form
                .selected_document
                .is_some_and(|id| !document_ids.contains(&id))
            {
                form.selected_document = None;
                form.invalidate();
            }
            if form.selected_document.is_none() {
                form.selected_document = document_ids.first().copied();
            }
        }
    }
    let form = &wb.printing_form;
    let selected_document = form.selected_document;
    let selected_job = form.job.clone();
    let rendered = form.rendered.clone();
    let printers = form.printers.clone();
    let selected_printer = form.selected_printer.clone();
    let paper = form.paper;
    let orientation = form.orientation;
    let busy = form.busy;
    let message = form.message.clone();
    let margin = form.margin.as_ref().unwrap();
    let copies = form.copies.as_ref().unwrap();
    let terminal = form.terminal.as_ref().unwrap();

    let mut root = div()
        .flex()
        .flex_col()
        .gap_3()
        .w_full()
        .max_w(px(1320.))
        .child(section_title("打印中心"));
    root = root.child(
        div()
            .flex()
            .flex_wrap()
            .gap_2()
            .text_sm()
            .text_color(color(theme::TEXT_SECONDARY))
            .child("单据先按当前账号权限脱敏并冻结，再生成中文 PDF 或提交 Windows 打印后台。"),
    );

    let mut left = div().flex().flex_col().gap_3().w(px(330.)).flex_shrink_0();
    left = left.child(section_title("1. 选择单据来源"));
    let mut source_choices = div().flex().flex_wrap().gap_1();
    for source in FIRST_RELEASE_SOURCES {
        let available = source_available(&wb.access, source);
        let label = source_label(source);
        let mut button = Button::new(format!("print-source-{}", source.as_code()))
            .label(label)
            .w(px(156.))
            .compact()
            .disabled(busy || !available);
        button = if source == source_type {
            button.primary()
        } else {
            button.ghost()
        };
        source_choices =
            source_choices.child(button.on_click(cx.listener(move |app, _, _, cx| {
                if let Some(wb) = app.workbench.as_mut() {
                    if wb.printing_form.busy || !source_available(&wb.access, source) {
                        return;
                    }
                    if wb.printing_form.source_type != source {
                        wb.printing_form.source_type = source;
                        wb.printing_form.selected_document = None;
                        wb.printing_form.invalidate();
                    }
                }
                if source == PrintSourceType::SalesDelivery {
                    load_deliveries(app, cx);
                }
            })));
    }
    left = left
        .child(source_choices)
        .child(section_title(format!("2. 选择{source_name}")));
    let mut document_list = div()
        .flex()
        .flex_col()
        .gap_1()
        .max_h(px(240.))
        .overflow_y_scrollbar();
    if documents.is_empty() {
        let empty = if source_data_available {
            empty_hint(source_type, form.deliveries_loading)
        } else {
            "当前账号无权读取或打印此来源，或对应模块不可用。".to_string()
        };
        document_list = document_list.child(
            div()
                .p_3()
                .text_sm()
                .text_color(color(theme::TEXT_SECONDARY))
                .child(empty),
        );
    }
    for (id, document_no, detail) in documents {
        document_list = document_list.child(picker_row(
            format!("print-document-{id}"),
            document_no,
            detail,
            selected_document == Some(id),
            cx,
            move |app, _| {
                if let Some(wb) = app.workbench.as_mut() {
                    if wb.printing_form.busy {
                        return;
                    }
                    wb.printing_form.selected_document = Some(id);
                    wb.printing_form.invalidate();
                }
            },
        ));
    }
    left = left.child(document_list).child(
        div()
            .text_xs()
            .text_color(color(theme::TEXT_SECONDARY))
            .child(signoff_hint(source_type)),
    );
    left = left.child(
        Button::new("prepare-print-preview")
            .label(if busy {
                "正在处理…".to_string()
            } else {
                format!("生成{source_name}打印预览")
            })
            .primary()
            .w_full()
            .disabled(busy || !source_data_available || selected_document.is_none())
            .on_click(cx.listener(|app, _, _, cx| prepare_preview(app, cx))),
    );
    left = left.child(section_title("3. 打印设置"));
    let mut choices = div().flex().flex_col().gap_1();
    for (value, label) in [(Paper::A4, "A4 纸"), (Paper::A5, "A5 纸")] {
        choices = choices.child(picker_row(
            format!("print-paper-{label}"),
            label.into(),
            String::new(),
            paper == value,
            cx,
            move |app, _| {
                if let Some(wb) = app.workbench.as_mut() {
                    if !wb.printing_form.busy {
                        wb.printing_form.paper = value;
                        wb.printing_form.invalidate();
                    }
                }
            },
        ));
    }
    for (value, label) in [
        (PrintOrientation::Portrait, "纵向"),
        (PrintOrientation::Landscape, "横向"),
    ] {
        choices = choices.child(picker_row(
            format!("print-orientation-{label}"),
            label.into(),
            String::new(),
            orientation == value,
            cx,
            move |app, _| {
                if let Some(wb) = app.workbench.as_mut() {
                    if !wb.printing_form.busy {
                        wb.printing_form.orientation = value;
                        wb.printing_form.invalidate();
                    }
                }
            },
        ));
    }
    left = left
        .child(choices)
        .child(field("页边距（毫米）", margin, 100.))
        .child(field("打印份数", copies, 100.))
        .child(field("终端标识", terminal, 170.))
        .child(
            div()
                .text_xs()
                .text_color(color(theme::TEXT_SECONDARY))
                .child(format!("内嵌字体：{FONT_FAMILY} · SHA-256 {FONT_SHA256}")),
        );
    left = left.child(section_title("4. 选择打印机"));
    let mut printer_list = div()
        .flex()
        .flex_col()
        .gap_1()
        .max_h(px(150.))
        .overflow_y_scrollbar();
    if printers.is_empty() {
        printer_list = printer_list.child(
            div()
                .p_2()
                .text_sm()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("正在读取 Windows 打印机；PDF 导出不需要打印机。"),
        );
    }
    for printer in &printers {
        let id = printer.printer_id.clone();
        printer_list = printer_list.child(picker_row(
            format!("print-device-{id}"),
            printer.printer_id.clone(),
            printer.driver_name.clone(),
            selected_printer.as_ref() == Some(&id),
            cx,
            move |app, _| {
                if let Some(wb) = app.workbench.as_mut() {
                    wb.printing_form.selected_printer = Some(id.clone());
                }
            },
        ));
    }
    left = left.child(printer_list);

    let mut right = div().flex().flex_col().gap_3().flex_1().min_w_0();
    right = right.child(section_title("版式与内容预览"));
    if let Some(rendered) = rendered {
        let mut actions = div().flex().flex_wrap().gap_2();
        actions = actions.child(
            Button::new("export-print-pdf")
                .label("导出并打开 PDF")
                .secondary()
                .disabled(busy)
                .on_click(cx.listener(|app, _, _, cx| export_pdf(app, cx))),
        );
        if let Some(job) = &selected_job {
            let can_submit = matches!(
                job.status,
                PrintJobStatus::Prepared | PrintJobStatus::Failed
            );
            actions = actions.child(
                Button::new("submit-native-print")
                    .label(if job.status == PrintJobStatus::Failed {
                        "重试打印"
                    } else {
                        "提交打印"
                    })
                    .primary()
                    .disabled(busy || !can_submit || printers.is_empty())
                    .on_click(cx.listener(|app, _, _, cx| submit_print(app, cx))),
            );
            if matches!(
                job.status,
                PrintJobStatus::Prepared | PrintJobStatus::Failed
            ) {
                actions = actions.child(
                    Button::new("cancel-print-job")
                        .label("取消任务")
                        .ghost()
                        .disabled(busy)
                        .on_click(cx.listener(|app, _, _, cx| cancel_job(app, cx))),
                );
            }
        }
        right = right.child(actions);
        let mut sheet = div()
            .flex()
            .flex_col()
            .gap_2()
            .p_4()
            .border_1()
            .border_color(color(theme::BORDER))
            .rounded(px(4.))
            .bg(color(theme::SURFACE));
        for (page_index, page) in rendered.pages.iter().enumerate() {
            sheet = sheet.child(
                div()
                    .flex()
                    .flex_row()
                    .justify_between()
                    .border_b_1()
                    .border_color(color(theme::BORDER))
                    .pb_1()
                    .mb_1()
                    .text_xs()
                    .text_color(color(theme::TEXT_SECONDARY))
                    .child(format!(
                        "第 {} / {} 页",
                        page_index + 1,
                        rendered.pages.len()
                    ))
                    .child(format!("{:.0} × {:.0} mm", page.width_mm, page.height_mm)),
            );
            for text in &page.texts {
                sheet = sheet.child(
                    div()
                        .flex()
                        .flex_row()
                        .gap_3()
                        .text_size(px((text.size_pt * 96. / 72.).clamp(9., 24.)))
                        .when(text.bold, |this| this.font_weight(FontWeight::BOLD))
                        .child(
                            div()
                                .w(px(44.))
                                .flex_shrink_0()
                                .text_xs()
                                .text_color(color(theme::TEXT_SECONDARY))
                                .child(format!("{:.0} mm", text.x_mm)),
                        )
                        .child(div().min_w_0().child(text.text.clone())),
                );
            }
        }
        sheet = sheet.child(
            div()
                .text_xs()
                .text_color(color(theme::TEXT_SECONDARY))
                .child(format!("PDF SHA-256：{}", rendered.sha256)),
        );
        right = right.child(sheet);
    } else {
        right = right.child(
            div()
                .min_h(px(320.))
                .flex()
                .items_center()
                .justify_center()
                .border_1()
                .border_color(color(theme::BORDER))
                .rounded(px(4.))
                .text_color(color(theme::TEXT_SECONDARY))
                .child(format!(
                    "选择{source_name}和版式后，点击“生成打印预览”。预览只展示冻结快照，不会直接打印。"
                )),
        );
    }
    if let Some(job) = selected_job {
        right = right.child(section_title("任务与审计状态"));
        right = right.child(
            div()
                .flex()
                .flex_wrap()
                .gap_3()
                .p_2()
                .text_sm()
                .border_1()
                .border_color(color(theme::BORDER))
                .child(format!("状态：{:?}", job.status))
                .child(format!("版本：v{}", job.version))
                .child(format!("快照：{}", &job.snapshot().canonical_sha256[..12]))
                .child(format!("尝试：{} 次", job.attempts().len())),
        );
        if let Some(error) = job
            .attempts()
            .last()
            .and_then(|attempt| attempt.error.as_ref())
        {
            right = right.child(
                div()
                    .text_sm()
                    .text_color(color(theme::WARNING))
                    .child(format!("{}：{}", error.code, error.message)),
            );
        }
    }
    if let Some(message) = message {
        right = right.child(
            div()
                .p_2()
                .rounded_sm()
                .text_sm()
                .text_color(color(match &message {
                    PanelMessage::Info(_) => theme::TEXT_SECONDARY,
                    PanelMessage::Error(_) => theme::WARNING,
                }))
                .child(match message {
                    PanelMessage::Info(text) | PanelMessage::Error(text) => text,
                }),
        );
    }
    root = root.child(
        div()
            .flex()
            .flex_wrap()
            .items_start()
            .gap_4()
            .child(left)
            .child(right),
    );
    root.into_any_element()
}

fn source_version(wb: &Workbench, source_type: PrintSourceType, document_id: Uuid) -> Option<i64> {
    match source_type {
        PrintSourceType::SalesOrder => wb
            .sales_orders
            .iter()
            .find(|(order, _)| order.id == document_id)
            .map(|(order, _)| order.version),
        PrintSourceType::PurchaseOrder => wb
            .purchase_orders
            .iter()
            .find(|(order, _)| order.id == document_id)
            .map(|(order, _)| order.version),
        PrintSourceType::GoodsReceipt => wb
            .goods_receipts
            .iter()
            .find(|(receipt, _)| receipt.id == document_id)
            .map(|(receipt, _)| receipt.version),
        PrintSourceType::SalesDelivery => wb
            .printing_form
            .deliveries
            .as_ref()
            .and_then(|deliveries| {
                deliveries
                    .iter()
                    .find(|(delivery, _)| delivery.id == document_id)
            })
            .map(|(delivery, _)| delivery.version),
        PrintSourceType::TransferOrder => wb
            .transfer_orders
            .iter()
            .find(|result| result.order.id == document_id)
            .map(|result| result.order.version),
        PrintSourceType::StockCount => wb
            .warehouses
            .iter()
            .any(|warehouse| warehouse.id == document_id)
            .then_some(1),
        PrintSourceType::PartnerStatement => wb
            .partners
            .iter()
            .any(|partner| partner.id == document_id)
            .then_some(1),
        PrintSourceType::Reel => wb
            .reels
            .iter()
            .find(|reel| reel.id == document_id)
            .map(|reel| reel.version),
        PrintSourceType::SalesQuote => wb
            .sales_quotes
            .iter()
            .find(|(quote, _)| quote.id == document_id)
            .map(|(quote, _)| quote.version),
        PrintSourceType::QualityInspection => wb
            .quality_inspections
            .iter()
            .find(|inspection| inspection.id == document_id)
            .map(|inspection| inspection.version),
    }
}

fn document_entries(wb: &Workbench, source_type: PrintSourceType) -> Vec<(Uuid, String, String)> {
    match source_type {
        PrintSourceType::SalesQuote => wb
            .sales_quotes
            .iter()
            .map(|(quote, lines)| {
                (
                    quote.id,
                    quote.document_no.clone(),
                    format!(
                        "{} · {} 行 · v{}",
                        partner_name(&wb.partners, Some(quote.customer_id), "未知客户"),
                        lines.len(),
                        quote.version
                    ),
                )
            })
            .collect(),
        PrintSourceType::SalesOrder => wb
            .sales_orders
            .iter()
            .map(|(order, lines)| {
                (
                    order.id,
                    order.document_no.clone(),
                    format!(
                        "{} · {} 行 · v{}",
                        partner_name(&wb.partners, Some(order.customer_id), "未知客户"),
                        lines.len(),
                        order.version
                    ),
                )
            })
            .collect(),
        PrintSourceType::PurchaseOrder => wb
            .purchase_orders
            .iter()
            .map(|(order, lines)| {
                (
                    order.id,
                    order.document_no.clone(),
                    format!(
                        "{} · {} 行 · v{}",
                        partner_name(&wb.partners, Some(order.supplier_id), "未知供应商"),
                        lines.len(),
                        order.version
                    ),
                )
            })
            .collect(),
        PrintSourceType::GoodsReceipt => wb
            .goods_receipts
            .iter()
            .map(|(receipt, lines)| {
                (
                    receipt.id,
                    receipt.document_no.clone(),
                    format!(
                        "{} · {} · {} 行 · v{}",
                        partner_name(&wb.partners, receipt.supplier_id, "未指定供应商"),
                        warehouse_name(&wb.warehouses, receipt.warehouse_id),
                        lines.len(),
                        receipt.version
                    ),
                )
            })
            .collect(),
        PrintSourceType::SalesDelivery => wb
            .printing_form
            .deliveries
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(|(delivery, lines)| {
                (
                    delivery.id,
                    delivery.document_no.clone(),
                    format!(
                        "{} · {} · {} 行 · v{}",
                        partner_name(&wb.partners, Some(delivery.customer_id), "未知客户"),
                        warehouse_name(&wb.warehouses, delivery.warehouse_id),
                        lines.len(),
                        delivery.version
                    ),
                )
            })
            .collect(),
        PrintSourceType::TransferOrder => wb
            .transfer_orders
            .iter()
            .map(|result| {
                (
                    result.order.id,
                    result.order.document_no.clone(),
                    format!(
                        "{} → {} · {} 行 · v{}",
                        warehouse_name(&wb.warehouses, result.order.from_warehouse_id),
                        warehouse_name(&wb.warehouses, result.order.to_warehouse_id),
                        result.lines.len(),
                        result.order.version
                    ),
                )
            })
            .collect(),
        PrintSourceType::StockCount => wb
            .warehouses
            .iter()
            .map(|warehouse| {
                let reel_count = wb
                    .reels
                    .iter()
                    .filter(|reel| reel.warehouse_id == warehouse.id)
                    .count();
                (
                    warehouse.id,
                    format!("{} · {}", warehouse.code, warehouse.name),
                    format!("{reel_count} 盘库存 · v1"),
                )
            })
            .collect(),
        PrintSourceType::PartnerStatement => wb
            .partners
            .iter()
            .map(|partner| {
                let documents: Vec<_> = wb
                    .finance_documents
                    .iter()
                    .filter(|document| document.partner_id == Some(partner.id))
                    .collect();
                let outstanding = documents
                    .iter()
                    .map(|document| document.amount.value() - document.settled_amount.value())
                    .sum::<rust_decimal::Decimal>();
                (
                    partner.id,
                    partner.display_name.clone(),
                    format!("{} 张往来单 · 未结 {outstanding} · v1", documents.len()),
                )
            })
            .collect(),
        PrintSourceType::Reel => wb
            .reels
            .iter()
            .map(|reel| {
                (
                    reel.id,
                    reel.reel_code.clone(),
                    format!(
                        "{} · {} · 余 {} m · v{}",
                        warehouse_name(&wb.warehouses, reel.warehouse_id),
                        sku_label(&wb.skus, reel.sku_id),
                        reel.remaining_length.value(),
                        reel.version
                    ),
                )
            })
            .collect(),
        PrintSourceType::QualityInspection => wb
            .quality_inspections
            .iter()
            .map(|inspection| {
                let reel_code = wb
                    .reels
                    .iter()
                    .find(|reel| reel.id == inspection.reel_id)
                    .map(|reel| reel.reel_code.clone())
                    .unwrap_or_else(|| "未知盘号".into());
                let status = match inspection.status {
                    cablepilot_core::domain::quality::QualityInspectionStatus::PendingApproval => {
                        "待审批"
                    }
                    cablepilot_core::domain::quality::QualityInspectionStatus::Released => "已放行",
                    cablepilot_core::domain::quality::QualityInspectionStatus::Scrapped => "已报废",
                    cablepilot_core::domain::quality::QualityInspectionStatus::Rejected => "已驳回",
                };
                (
                    inspection.id,
                    format!("QI-{}", inspection.id),
                    format!("{reel_code} · {status} · v{}", inspection.version),
                )
            })
            .collect(),
    }
}

fn empty_hint(source_type: PrintSourceType, deliveries_loading: bool) -> String {
    match source_type {
        PrintSourceType::SalesOrder => "没有可打印的销售订单，请先在销售管理中创建并审核。".into(),
        PrintSourceType::PurchaseOrder => {
            "没有可打印的采购订单，请先在采购管理中创建并确认。".into()
        }
        PrintSourceType::GoodsReceipt => "没有可打印的收货单，请先在采购管理中完成收货。".into(),
        PrintSourceType::SalesDelivery if deliveries_loading => "正在加载销售出库单…".into(),
        PrintSourceType::SalesDelivery => {
            "没有可打印的销售出库单，请先在销售管理中完成交付。".into()
        }
        PrintSourceType::TransferOrder => "没有可打印的调拨单，请先在移库管理中创建调拨单。".into(),
        PrintSourceType::StockCount => "没有可打印的仓库，请先初始化仓库。".into(),
        PrintSourceType::PartnerStatement => {
            "没有可打印的往来伙伴，请先在基础资料中创建伙伴。".into()
        }
        PrintSourceType::Reel => "没有可打印的电缆盘，请先在库存管理中创建盘号。".into(),
        PrintSourceType::SalesQuote => "没有可打印的销售报价，请先在报价管理中创建。".into(),
        PrintSourceType::QualityInspection => {
            "没有可打印的质量检验单，请先在质量管理中提交检查。".into()
        }
    }
}

fn warehouse_name(warehouses: &[Warehouse], id: Uuid) -> String {
    warehouses
        .iter()
        .find(|warehouse| warehouse.id == id)
        .map(|warehouse| format!("{} · {}", warehouse.code, warehouse.name))
        .unwrap_or_else(|| "未知仓库".into())
}

fn sku_label(skus: &[Sku], id: Uuid) -> String {
    skus.iter()
        .find(|sku| sku.id == id)
        .map(|sku| format!("{} · {}", sku.code, sku.name))
        .unwrap_or_else(|| "未知商品".into())
}

fn partner_name(
    partners: &[cablepilot_core::domain::partner::BusinessPartner],
    id: Option<Uuid>,
    unknown: &str,
) -> String {
    id.and_then(|id| partners.iter().find(|partner| partner.id == id))
        .map(|partner| partner.display_name.clone())
        .unwrap_or_else(|| unknown.into())
}

#[cfg(test)]
mod tests {
    use super::{source_available, PrintSourceType, WorkspaceAccess};
    use cablepilot_core::domain::identity::permission;

    fn access(permissions: &[&str], unavailable_modules: &[&str]) -> WorkspaceAccess {
        WorkspaceAccess {
            display_name: "测试用户".into(),
            permissions: permissions.iter().map(|value| (*value).into()).collect(),
            unavailable_modules: unavailable_modules
                .iter()
                .map(|value| (*value).into())
                .collect(),
            reel_asset_amounts_redacted: false,
        }
    }

    #[test]
    fn statement_printing_does_not_depend_on_finance_module() {
        let access = access(
            &[permission::PRINT_DOCUMENT, permission::FINANCE_VIEW],
            &["finance"],
        );
        assert!(source_available(&access, PrintSourceType::PartnerStatement));
        assert!(!source_available(&access, PrintSourceType::SalesOrder));
    }

    #[test]
    fn receipt_printing_follows_inventory_data_access() {
        let permissions = &[
            permission::PRINT_DOCUMENT,
            permission::INVENTORY_RECEIVE,
            permission::INVENTORY_VIEW,
        ];
        assert!(source_available(
            &access(permissions, &["purchase"]),
            PrintSourceType::GoodsReceipt
        ));
        assert!(!source_available(
            &access(permissions, &["reels"]),
            PrintSourceType::GoodsReceipt
        ));
    }
}
