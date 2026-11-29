use crate::app::CablePilotApp;
use crate::backend::UploadImportInput;
use crate::theme::{self, color};
use crate::views::skus::set_text;
use crate::workbench::{section_title, text_of, Workbench};
use cablepilot_core::domain::import::{
    ImportJob, ImportMapping, ImportRow, ImportRowStatus, ImportStatus, ImportTarget,
};
use cablepilot_core::AppError;
use gpui_kit::base::Disableable;
use gpui_kit::component::button::*;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use std::collections::BTreeMap;
use uuid::Uuid;

#[derive(Default)]
pub struct ImportPanel {
    jobs: Vec<ImportJob>,
    selected: Option<ImportJob>,
    rows: Vec<ImportRow>,
    loaded: bool,
    loading: bool,
    busy: bool,
    pending_upload: Option<UploadImportInput>,
    message: Option<String>,
    mapping_job: Option<Uuid>,
    code_header: Option<Entity<InputState>>,
    name_header: Option<Entity<InputState>>,
    tracked_header: Option<Entity<InputState>>,
}

#[derive(Clone, Copy)]
enum JobAction {
    Validate,
    Commit,
    Cancel,
    Retry,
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
        let panel = &mut wb.import_panel;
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
    let panel = &mut wb.import_panel;
    let selected = panel.selected.clone();
    if let Some(job) = &selected {
        if panel.mapping_job != Some(job.id) {
            panel.mapping_job = Some(job.id);
            set_text(&panel.code_header, &job.mapping.columns["code"], window, cx);
            set_text(&panel.name_header, &job.mapping.columns["name"], window, cx);
            set_text(
                &panel.tracked_header,
                &job.mapping.columns["reel_tracked"],
                window,
                cx,
            );
        }
    }
    let jobs = panel.jobs.clone();
    let rows = panel.rows.clone();
    let busy = panel.busy;
    let loading = panel.loading;
    let pending = panel.pending_upload.is_some();
    let message = panel.message.clone();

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
        .child(section_title("Excel / CSV 商品导入"))
        .child(
            div()
                .w_full()
                .min_w_0()
                .whitespace_normal()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("模板列：商品编码、商品名称、盘号管理。单文件最大 10 MiB、1 万行；先预览校验，再明确提交。提交按每批最多 500 行独立事务执行。"),
        );
    root = root.child(
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap_2()
            .child(
                Button::new("import-refresh")
                    .label("刷新任务")
                    .compact()
                    .ghost()
                    .disabled(busy || loading)
                    .on_click(cx.listener(|app, _, _, cx| {
                        let wb = app.workbench.as_mut().unwrap();
                        if wb.import_panel.busy || wb.import_panel.loading {
                            return;
                        }
                        wb.import_panel.loading = true;
                        start_list(wb, cx);
                        cx.notify();
                    })),
            )
            .child(
                Button::new("import-upload")
                    .label(if pending {
                        "重试原导入上传"
                    } else {
                        "选择 CSV / XLSX"
                    })
                    .compact()
                    .primary()
                    .disabled(busy)
                    .on_click(cx.listener(|app, _, _, cx| {
                        let wb = app.workbench.as_mut().unwrap();
                        if wb.import_panel.busy {
                            return;
                        }
                        if let Some(request) = wb.import_panel.pending_upload.clone() {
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
        root = root.child("正在读取导入任务…");
    } else if jobs.is_empty() {
        root = root.child(
            div()
                .py_1()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("还没有导入任务。"),
        );
    }
    for job in jobs {
        let job_id = job.id;
        let selected = selected.as_ref().is_some_and(|item| item.id == job_id);
        let summary = format!(
            "{} · {} · 共 {} 行 / 有效 {} / 已提交 {} / 拒绝 {}",
            job.file_name,
            status_label(job.status),
            job.total_rows,
            job.valid_rows,
            job.committed_rows,
            job.rejected_rows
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
                .when(selected, |view| view.bg(color(theme::BACKGROUND)))
                .child(div().flex_1().min_w_0().whitespace_normal().child(summary))
                .child(
                    Button::new(format!("import-select-{job_id}"))
                        .label("查看明细")
                        .compact()
                        .ghost()
                        .disabled(busy)
                        .on_click(cx.listener(move |app, _, _, cx| {
                            let wb = app.workbench.as_mut().unwrap();
                            if wb.import_panel.busy {
                                return;
                            }
                            wb.import_panel.busy = true;
                            wb.import_panel.message = None;
                            start_select(app, job_id, cx);
                            cx.notify();
                        })),
                ),
        );
    }
    if let Some(job) = selected {
        root = root.child(render_detail(wb, job, rows, busy, cx));
    }
    root.into_any_element()
}

impl ImportPanel {
    fn ensure(&mut self, window: &mut Window, cx: &mut Context<CablePilotApp>) {
        if self.code_header.is_none() {
            self.code_header =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("商品编码")));
        }
        if self.name_header.is_none() {
            self.name_header =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("商品名称")));
        }
        if self.tracked_header.is_none() {
            self.tracked_header =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("盘号管理")));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_detail(
    wb: &mut Workbench,
    job: ImportJob,
    rows: Vec<ImportRow>,
    busy: bool,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let job_id = job.id;
    let can_map = job.status == ImportStatus::PreviewReady;
    let can_validate = job.status == ImportStatus::PreviewReady;
    let can_commit = job.status == ImportStatus::ReadyToCommit;
    let can_cancel = !job.status.is_terminal() && job.status != ImportStatus::Committing;
    let can_retry = job.status == ImportStatus::Failed && job.retryable;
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
        .child(section_title(&format!("导入明细 · {}", job.file_name)))
        .child(
            div()
                .whitespace_normal()
                .text_color(color(theme::TEXT_SECONDARY))
                .child(format!(
                    "状态：{} · 版本：{} · 批次：{}",
                    status_label(job.status),
                    job.version,
                    job.batch_id
                )),
        );
    if let Some(error) = job.error_message {
        detail = detail.child(
            div()
                .whitespace_normal()
                .text_color(color(theme::WARNING))
                .child(format!("{}：{error}", job.error_code.unwrap_or_default())),
        );
    }
    if can_map {
        let code = wb.import_panel.code_header.clone().unwrap();
        let name = wb.import_panel.name_header.clone().unwrap();
        let tracked = wb.import_panel.tracked_header.clone().unwrap();
        detail = detail.child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap_2()
                .child(mapping_field("商品编码源列", &code))
                .child(mapping_field("商品名称源列", &name))
                .child(mapping_field("盘号管理源列", &tracked))
                .child(
                    Button::new(format!("import-map-{job_id}"))
                        .label("应用列映射")
                        .compact()
                        .ghost()
                        .disabled(busy)
                        .on_click(cx.listener(move |app, _, window, cx| {
                            let wb = app.workbench.as_mut().unwrap();
                            let mapping = ImportMapping {
                                template_version: 1,
                                columns: BTreeMap::from([
                                    ("code".into(), text_of(&wb.import_panel.code_header, cx)),
                                    ("name".into(), text_of(&wb.import_panel.name_header, cx)),
                                    (
                                        "reel_tracked".into(),
                                        text_of(&wb.import_panel.tracked_header, cx),
                                    ),
                                ]),
                            };
                            start_mapping(app, job_id, mapping, window, cx);
                        })),
                ),
        );
    }
    detail = detail.child(
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap_2()
            .child(
                Button::new(format!("import-validate-{job_id}"))
                    .label("校验预览")
                    .compact()
                    .primary()
                    .disabled(busy || !can_validate)
                    .on_click(cx.listener(move |app, _, _, cx| {
                        start_action(app, job_id, JobAction::Validate, cx)
                    })),
            )
            .child(
                Button::new(format!("import-commit-{job_id}"))
                    .label("确认提交")
                    .compact()
                    .primary()
                    .disabled(busy || !can_commit)
                    .on_click(cx.listener(move |app, _, _, cx| {
                        start_action(app, job_id, JobAction::Commit, cx)
                    })),
            )
            .child(
                Button::new(format!("import-cancel-{job_id}"))
                    .label("取消任务")
                    .compact()
                    .ghost()
                    .disabled(busy || !can_cancel)
                    .on_click(cx.listener(move |app, _, _, cx| {
                        start_action(app, job_id, JobAction::Cancel, cx)
                    })),
            )
            .child(
                Button::new(format!("import-retry-{job_id}"))
                    .label("重试任务")
                    .compact()
                    .ghost()
                    .disabled(busy || !can_retry)
                    .on_click(cx.listener(move |app, _, _, cx| {
                        start_action(app, job_id, JobAction::Retry, cx)
                    })),
            ),
    );
    if rows.is_empty() {
        detail = detail.child(
            div()
                .py_1()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("完成扫描或校验后可查看逐行结果。"),
        );
    }
    for row in rows.into_iter().take(200) {
        let issues = row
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
                    "第 {} 行 · {} · {}",
                    row.row_no,
                    row_label(row.status),
                    if row.business_key.is_empty() {
                        "未识别编码"
                    } else {
                        &row.business_key
                    }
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
    detail.into_any_element()
}

fn mapping_field(label: &'static str, state: &Entity<InputState>) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .gap_0p5()
        .min_w(px(150.))
        .flex_1()
        .child(
            div()
                .text_xs()
                .text_color(color(theme::TEXT_SECONDARY))
                .child(label),
        )
        .child(Input::new(state).min_w_0())
}

fn start_list(wb: &mut Workbench, cx: &mut Context<CablePilotApp>) {
    let backend = wb.backend.clone();
    let runtime = wb.runtime.clone();
    cx.spawn(async move |view, cx| {
        let result = cx
            .background_spawn(runtime.spawn(async move {
                backend
                    .list_import_jobs(None, Some(ImportTarget::Sku))
                    .await
            }))
            .await
            .unwrap_or_else(|error| Err(AppError::Storage(format!("导入列表任务异常：{error}"))));
        let _ = view.update(cx, |app, cx| {
            if let Some(wb) = app.workbench.as_mut() {
                wb.import_panel.loading = false;
                match result {
                    Ok(jobs) => {
                        wb.import_panel.jobs = jobs;
                        wb.import_panel.loaded = true;
                        wb.import_panel.message = None;
                    }
                    Err(error) => {
                        wb.import_panel.message = Some(format!("导入列表加载失败：{error}"))
                    }
                }
            }
            cx.notify();
            true
        });
    })
    .detach();
}

fn start_select(app: &mut CablePilotApp, job_id: Uuid, cx: &mut Context<CablePilotApp>) {
    let wb = app.workbench.as_mut().unwrap();
    let backend = wb.backend.clone();
    let runtime = wb.runtime.clone();
    cx.spawn(async move |view, cx| {
        let result = cx
            .background_spawn(runtime.spawn(async move {
                let job = backend.get_import_job(job_id).await?;
                let rows = backend.list_import_rows(job_id, 200, 0).await?;
                Ok::<_, AppError>((job, rows))
            }))
            .await
            .unwrap_or_else(|error| Err(AppError::Storage(format!("导入明细任务异常：{error}"))));
        let _ = view.update(cx, |app, cx| {
            if let Some(wb) = app.workbench.as_mut() {
                wb.import_panel.busy = false;
                match result {
                    Ok((job, rows)) => {
                        wb.import_panel.selected = Some(job);
                        wb.import_panel.rows = rows;
                        wb.import_panel.message = None;
                    }
                    Err(error) => {
                        wb.import_panel.message = Some(format!("导入明细加载失败：{error}"))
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
    let backend = wb.backend.clone();
    let runtime = wb.runtime.clone();
    wb.import_panel.busy = true;
    wb.import_panel.message = None;
    cx.notify();
    cx.spawn(async move |view, cx| {
        let picked = rfd::AsyncFileDialog::new()
            .set_title("选择商品导入文件")
            .add_filter("Excel / CSV", &["csv", "xlsx"])
            .pick_file()
            .await;
        let Some(picked) = picked else {
            let _ = view.update(cx, |app, cx| {
                if let Some(wb) = app.workbench.as_mut() {
                    wb.import_panel.busy = false;
                }
                cx.notify();
                true
            });
            return;
        };
        let path = picked.path().to_path_buf();
        let file_name = match path.file_name().and_then(|name| name.to_str()) {
            Some(name) => name.to_string(),
            None => {
                let _ = view.update(cx, |app, cx| {
                    if let Some(wb) = app.workbench.as_mut() {
                        wb.import_panel.busy = false;
                        wb.import_panel.message = Some("导入文件名不是有效 UTF-8".into());
                    }
                    cx.notify();
                    true
                });
                return;
            }
        };
        let declared_mime = if file_name.to_ascii_lowercase().ends_with(".csv") {
            "text/csv"
        } else if file_name.to_ascii_lowercase().ends_with(".xlsx") {
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
        } else {
            ""
        };
        let read_path = path.clone();
        let read = cx
            .background_spawn(runtime.spawn(async move {
                tokio::fs::read(read_path)
                    .await
                    .map_err(|error| AppError::Storage(format!("读取导入文件失败：{error}")))
            }))
            .await
            .unwrap_or_else(|error| Err(AppError::Storage(format!("导入读取任务异常：{error}"))));
        let content = match read {
            Ok(content) => content,
            Err(error) => {
                let _ = view.update(cx, |app, cx| {
                    if let Some(wb) = app.workbench.as_mut() {
                        wb.import_panel.busy = false;
                        wb.import_panel.message = Some(error.to_string());
                    }
                    cx.notify();
                    true
                });
                return;
            }
        };
        let request = UploadImportInput {
            target_type: ImportTarget::Sku,
            file_name,
            declared_mime: declared_mime.into(),
            idempotency_key: cablepilot_core::domain::ids::new_id().to_string(),
            content,
        };
        let prepared = view.update(cx, |app, cx| {
            let wb = app.workbench.as_mut().unwrap();
            wb.import_panel.pending_upload = Some(request.clone());
            cx.notify();
            request
        });
        let Some(prepared) = prepared.ok() else {
            return;
        };
        let result = cx
            .background_spawn(runtime.spawn(async move { backend.upload_import(prepared).await }))
            .await
            .unwrap_or_else(|error| Err(AppError::Storage(format!("导入上传任务异常：{error}"))));
        let _ = view.update(cx, |app, cx| {
            if let Some(wb) = app.workbench.as_mut() {
                wb.import_panel.busy = false;
                match result {
                    Ok(job) => {
                        wb.import_panel.pending_upload = None;
                        wb.import_panel.selected = Some(job.clone());
                        wb.import_panel.rows.clear();
                        wb.import_panel.jobs.retain(|item| item.id != job.id);
                        wb.import_panel.jobs.insert(0, job);
                        wb.import_panel.message = Some("文件已上传，正在后台扫描。".into());
                    }
                    Err(error) => wb.import_panel.message = Some(format!("导入上传失败：{error}")),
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
    request: UploadImportInput,
    cx: &mut Context<CablePilotApp>,
) {
    let wb = app.workbench.as_mut().unwrap();
    let backend = wb.backend.clone();
    let runtime = wb.runtime.clone();
    wb.import_panel.busy = true;
    wb.import_panel.message = None;
    cx.spawn(async move |view, cx| {
        let result = cx
            .background_spawn(runtime.spawn(async move { backend.upload_import(request).await }))
            .await
            .unwrap_or_else(|error| Err(AppError::Storage(format!("导入上传任务异常：{error}"))));
        let _ = view.update(cx, |app, cx| {
            if let Some(wb) = app.workbench.as_mut() {
                wb.import_panel.busy = false;
                match result {
                    Ok(job) => {
                        wb.import_panel.pending_upload = None;
                        wb.import_panel.selected = Some(job.clone());
                        wb.import_panel.rows.clear();
                        wb.import_panel.jobs.retain(|item| item.id != job.id);
                        wb.import_panel.jobs.insert(0, job);
                        wb.import_panel.message = Some("文件已上传，正在后台扫描。".into());
                    }
                    Err(error) => wb.import_panel.message = Some(format!("导入上传失败：{error}")),
                }
            }
            cx.notify();
            true
        });
    })
    .detach();
}

fn start_mapping(
    app: &mut CablePilotApp,
    job_id: Uuid,
    mapping: ImportMapping,
    _window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) {
    let wb = app.workbench.as_mut().unwrap();
    let backend = wb.backend.clone();
    let runtime = wb.runtime.clone();
    wb.import_panel.busy = true;
    cx.spawn(async move |view, cx| {
        let result = cx
            .background_spawn(
                runtime.spawn(async move { backend.map_import(job_id, mapping).await }),
            )
            .await
            .unwrap_or_else(|error| Err(AppError::Storage(format!("导入映射任务异常：{error}"))));
        let _ = view.update(cx, |app, cx| {
            if let Some(wb) = app.workbench.as_mut() {
                wb.import_panel.busy = false;
                finish_job_result(wb, result);
            }
            cx.notify();
            true
        });
    })
    .detach();
}

fn start_action(
    app: &mut CablePilotApp,
    job_id: Uuid,
    action: JobAction,
    cx: &mut Context<CablePilotApp>,
) {
    let wb = app.workbench.as_mut().unwrap();
    let backend = wb.backend.clone();
    let runtime = wb.runtime.clone();
    wb.import_panel.busy = true;
    wb.import_panel.message = None;
    cx.spawn(async move |view, cx| {
        let result = cx
            .background_spawn(runtime.spawn(async move {
                match action {
                    JobAction::Validate => backend.validate_import(job_id).await,
                    JobAction::Commit => backend.commit_import(job_id).await,
                    JobAction::Cancel => backend.cancel_import(job_id).await,
                    JobAction::Retry => backend.retry_import(job_id).await,
                }
            }))
            .await
            .unwrap_or_else(|error| Err(AppError::Storage(format!("导入操作任务异常：{error}"))));
        let _ = view.update(cx, |app, cx| {
            if let Some(wb) = app.workbench.as_mut() {
                wb.import_panel.busy = false;
                finish_job_result(wb, result);
                if matches!(action, JobAction::Commit)
                    && wb.import_panel.selected.as_ref().is_some_and(|job| {
                        job.status == ImportStatus::Completed
                            || job.status == ImportStatus::PartiallyRejected
                    })
                {
                    wb.refresh();
                }
            }
            cx.notify();
            true
        });
    })
    .detach();
}

fn finish_job_result(wb: &mut Workbench, result: Result<ImportJob, AppError>) {
    match result {
        Ok(job) => {
            if let Some(index) = wb
                .import_panel
                .jobs
                .iter()
                .position(|item| item.id == job.id)
            {
                wb.import_panel.jobs[index] = job.clone();
            }
            wb.import_panel.selected = Some(job);
            wb.import_panel.message = None;
        }
        Err(error) => wb.import_panel.message = Some(format!("导入操作失败：{error}")),
    }
}

fn status_label(status: ImportStatus) -> &'static str {
    match status {
        ImportStatus::Uploaded => "已上传",
        ImportStatus::Scanning => "扫描中",
        ImportStatus::Mapping => "映射中",
        ImportStatus::PreviewReady => "待校验",
        ImportStatus::Validating => "校验中",
        ImportStatus::ReadyToCommit => "待提交",
        ImportStatus::Committing => "提交中",
        ImportStatus::Completed => "已完成",
        ImportStatus::Failed => "失败",
        ImportStatus::Cancelled => "已取消",
        ImportStatus::PartiallyRejected => "部分拒绝",
    }
}

fn row_label(status: ImportRowStatus) -> &'static str {
    match status {
        ImportRowStatus::Pending => "待校验",
        ImportRowStatus::Valid => "有效",
        ImportRowStatus::Invalid => "无效",
        ImportRowStatus::Duplicate => "重复",
        ImportRowStatus::Committed => "已提交",
        ImportRowStatus::Rejected => "已拒绝",
    }
}
