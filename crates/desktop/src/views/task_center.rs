use crate::app::CablePilotApp;
use crate::theme::{self, color};
use crate::workbench::Workbench;
use cablepilot_core::domain::background::{BackgroundJob, BackgroundJobStatus};
use cablepilot_core::domain::import::{ImportJob, ImportStatus, ImportTarget};
use cablepilot_core::AppError;
use gpui_kit::base::Disableable;
use gpui_kit::component::button::*;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::Sizable as _;
use gpui_kit::*;
use std::time::{Duration, Instant};
use uuid::Uuid;

#[derive(Default)]
pub struct TaskCenter {
    pub open: bool,
    imports: Vec<ImportJob>,
    jobs: Vec<BackgroundJob>,
    loading: bool,
    busy: bool,
    error: Option<String>,
    last_refresh: Option<Instant>,
}

#[derive(Clone, Copy)]
enum Action {
    CancelImport(Uuid),
    RetryImport(Uuid),
    CancelJob(Uuid),
    RetryJob(Uuid),
}

impl TaskCenter {
    pub fn active_count(&self, can_import: bool, can_background: bool) -> usize {
        let imports = if can_import {
            self.imports
                .iter()
                .filter(|job| !job.status.is_terminal())
                .count()
        } else {
            0
        };
        let jobs = if can_background {
            self.jobs
                .iter()
                .filter(|job| !job.status.is_terminal())
                .count()
        } else {
            0
        };
        imports + jobs
    }
}

pub fn render(app: &mut CablePilotApp, cx: &mut Context<CablePilotApp>) -> AnyElement {
    let wb = app.workbench.as_mut().expect("工作台未初始化");
    let can_import = wb.access.can("master.sku.manage");
    let can_background = wb.access.can("report.view");
    if !wb.task_center.open || (!can_import && !can_background) {
        return div().into_any_element();
    }
    if should_refresh(wb) {
        start_refresh(wb, cx);
    }
    let center = &mut wb.task_center;
    let imports = center.imports.clone();
    let jobs = center.jobs.clone();
    let loading = center.loading;
    let busy = center.busy;
    let error = center.error.clone();
    let mut panel = div()
        .id("task-center")
        .h(px(260.))
        .min_h(px(180.))
        .max_h(px(400.))
        .flex_shrink_0()
        .w_full()
        .flex()
        .flex_col()
        .gap_2()
        .p_3()
        .bg(color(theme::SURFACE))
        .border_t_1()
        .border_color(color(theme::BORDER))
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .text_size(px(14.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child("任务中心"),
                )
                .child(
                    Button::new("task-center-refresh")
                        .label("刷新")
                        .compact()
                        .ghost()
                        .disabled(loading || busy)
                        .on_click(cx.listener(|app, _, _, cx| {
                            let wb = app.workbench.as_mut().unwrap();
                            if !wb.task_center.busy {
                                wb.task_center.last_refresh = None;
                            }
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("task-center-close")
                        .label("收起")
                        .compact()
                        .ghost()
                        .on_click(cx.listener(|app, _, _, cx| {
                            app.workbench.as_mut().unwrap().task_center.open = false;
                            cx.notify();
                        })),
                ),
        );
    if loading {
        panel = panel.child("正在读取任务…");
    }
    if let Some(error) = error {
        panel = panel.child(
            div()
                .whitespace_normal()
                .text_color(color(theme::WARNING))
                .child(error),
        );
    }
    let mut lists = div()
        .flex_1()
        .min_h_0()
        .w_full()
        .flex()
        .flex_row()
        .gap_3()
        .overflow_hidden();
    if can_import {
        lists = lists.child(task_list(
            "导入任务",
            imports.len(),
            imports
                .into_iter()
                .map(|job| TaskRow {
                    id: job.id,
                    title: job.file_name,
                    status: import_status(job.status).into(),
                    detail: format!(
                        "共 {} 行 · 有效 {} · 已提交 {} · 拒绝 {}",
                        job.total_rows, job.valid_rows, job.committed_rows, job.rejected_rows
                    ),
                    cancel: !job.status.is_terminal() && job.status != ImportStatus::Committing,
                    retry: job.status == ImportStatus::Failed && job.retryable,
                    cancel_action: Action::CancelImport(job.id),
                    retry_action: Action::RetryImport(job.id),
                })
                .collect(),
            busy,
            cx,
        ));
    }
    if can_background {
        lists = lists.child(task_list(
            "后台任务",
            jobs.len(),
            jobs.into_iter()
                .map(|job| TaskRow {
                    id: job.id,
                    title: job.kind,
                    status: job_status(job.status).into(),
                    detail: format!(
                        "尝试 {}/{} · {}",
                        job.attempts,
                        job.max_attempts,
                        job.error_message.as_deref().unwrap_or("等待或处理中")
                    ),
                    cancel: matches!(
                        job.status,
                        BackgroundJobStatus::Queued
                            | BackgroundJobStatus::Running
                            | BackgroundJobStatus::WaitingInput
                    ),
                    retry: job.status == BackgroundJobStatus::Failed
                        && job.next_run_at.is_some()
                        && job.attempts < job.max_attempts,
                    cancel_action: Action::CancelJob(job.id),
                    retry_action: Action::RetryJob(job.id),
                })
                .collect(),
            busy,
            cx,
        ));
    }
    panel = panel.child(lists);
    panel.into_any_element()
}

struct TaskRow {
    id: Uuid,
    title: String,
    status: &'static str,
    detail: String,
    cancel: bool,
    retry: bool,
    cancel_action: Action,
    retry_action: Action,
}

fn task_list(
    title: &'static str,
    count: usize,
    rows: Vec<TaskRow>,
    busy: bool,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let list = div()
        .id(SharedString::from(title))
        .flex_1()
        .min_w_0()
        .min_h_0()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .flex_shrink_0()
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(color(theme::TEXT_SECONDARY))
                .child(format!("{title} ({count})")),
        )
        .child(
            div()
                .flex_1()
                .min_h_0()
                .overflow_y_scrollbar()
                .child(if rows.is_empty() {
                    div()
                        .text_color(color(theme::TEXT_SECONDARY))
                        .child("暂无任务")
                        .into_any_element()
                } else {
                    div()
                        .flex()
                        .flex_col()
                        .children(rows.into_iter().map(|row| task_row(row, busy, cx)))
                        .into_any_element()
                }),
        );
    list.into_any_element()
}

fn task_row(row: TaskRow, busy: bool, cx: &mut Context<CablePilotApp>) -> AnyElement {
    let cancel_action = row.cancel_action;
    let retry_action = row.retry_action;
    div()
        .id(row.id.to_string())
        .w_full()
        .min_w_0()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap_2()
        .py_1()
        .px_2()
        .rounded_sm()
        .bg(color(theme::BACKGROUND))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .child(
                    div()
                        .whitespace_normal()
                        .text_size(px(12.))
                        .child(format!("{} · {}", row.title, row.status)),
                )
                .child(
                    div()
                        .whitespace_normal()
                        .text_size(px(11.))
                        .text_color(color(theme::TEXT_SECONDARY))
                        .child(row.detail),
                ),
        )
        .child(
            Button::new(format!("task-cancel-{}", row.id))
                .label("取消")
                .xsmall()
                .ghost()
                .disabled(busy || !row.cancel)
                .on_click(cx.listener(move |app, _, _, cx| start_action(app, cancel_action, cx))),
        )
        .child(
            Button::new(format!("task-retry-{}", row.id))
                .label("重试")
                .xsmall()
                .ghost()
                .disabled(busy || !row.retry)
                .on_click(cx.listener(move |app, _, _, cx| start_action(app, retry_action, cx))),
        )
        .into_any_element()
}

fn should_refresh(wb: &Workbench) -> bool {
    !wb.task_center.loading
        && !wb.task_center.busy
        && wb
            .task_center
            .last_refresh
            .is_none_or(|last| last.elapsed() >= Duration::from_secs(3))
}

fn start_refresh(wb: &mut Workbench, cx: &mut Context<CablePilotApp>) {
    let backend = wb.backend.clone();
    let runtime = wb.runtime.clone();
    let can_import = wb.access.can("master.sku.manage");
    let can_background = wb.access.can("report.view");
    wb.task_center.loading = true;
    wb.task_center.error = None;
    cx.spawn(async move |view, cx| {
        let result = cx
            .background_spawn(runtime.spawn(async move {
                let imports = if can_import {
                    backend
                        .list_import_jobs(None, Some(ImportTarget::Sku))
                        .await
                } else {
                    Ok(Vec::new())
                };
                let jobs = if can_background {
                    backend.list_background_jobs().await
                } else {
                    Ok(Vec::new())
                };
                (imports, jobs)
            }))
            .await
            .unwrap_or_else(|error| {
                let message = format!("任务读取异常：{error}");
                (
                    Err(AppError::Storage(message.clone())),
                    Err(AppError::Storage(message)),
                )
            });
        let _ = view.update(cx, |app, cx| {
            if let Some(wb) = app.workbench.as_mut() {
                let center = &mut wb.task_center;
                center.loading = false;
                center.last_refresh = Some(Instant::now());
                let mut errors = Vec::new();
                match result.0 {
                    Ok(jobs) => center.imports = jobs,
                    Err(error) => errors.push(format!("导入任务：{error}")),
                }
                match result.1 {
                    Ok(jobs) => center.jobs = jobs,
                    Err(error) => errors.push(format!("后台任务：{error}")),
                }
                center.error = (!errors.is_empty()).then(|| errors.join("；"));
            }
            cx.notify();
            true
        });
    })
    .detach();
}

fn start_action(app: &mut CablePilotApp, action: Action, cx: &mut Context<CablePilotApp>) {
    let wb = app.workbench.as_mut().unwrap();
    if wb.task_center.busy {
        return;
    }
    let backend = wb.backend.clone();
    let runtime = wb.runtime.clone();
    wb.task_center.busy = true;
    wb.task_center.error = None;
    cx.spawn(async move |view, cx| {
        let result = cx
            .background_spawn(runtime.spawn(async move {
                match action {
                    Action::CancelImport(id) => backend.cancel_import(id).await.map(|_| ()),
                    Action::RetryImport(id) => backend.retry_import(id).await.map(|_| ()),
                    Action::CancelJob(id) => backend.cancel_background_job(id).await.map(|_| ()),
                    Action::RetryJob(id) => backend.retry_background_job(id).await.map(|_| ()),
                }
            }))
            .await
            .unwrap_or_else(|error| Err(AppError::Storage(format!("任务操作异常：{error}"))))
            .map(|_| ());
        let _ = view.update(cx, |app, cx| {
            if let Some(wb) = app.workbench.as_mut() {
                wb.task_center.busy = false;
                wb.task_center.last_refresh = None;
                if let Err(error) = result {
                    wb.task_center.error = Some(format!("任务操作失败：{error}"));
                }
            }
            cx.notify();
            true
        });
    })
    .detach();
}

fn import_status(status: ImportStatus) -> &'static str {
    match status {
        ImportStatus::Uploaded => "已上传",
        ImportStatus::Scanning => "扫描中",
        ImportStatus::Mapping => "待映射",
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

fn job_status(status: BackgroundJobStatus) -> &'static str {
    match status {
        BackgroundJobStatus::Queued => "排队中",
        BackgroundJobStatus::Running => "执行中",
        BackgroundJobStatus::CancelRequested => "取消中",
        BackgroundJobStatus::WaitingInput => "等待输入",
        BackgroundJobStatus::Succeeded => "已完成",
        BackgroundJobStatus::Failed => "失败",
        BackgroundJobStatus::Cancelled => "已取消",
    }
}
