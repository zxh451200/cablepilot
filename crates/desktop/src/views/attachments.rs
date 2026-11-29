//! 商品附件面板：传统紧凑列表，所有文件读取、网络请求和写盘都在后台执行。

use crate::app::CablePilotApp;
use crate::backend::{PendingWrite, UploadAttachmentInput};
use crate::theme::{self, color};
use crate::workbench::{section_title, Workbench};
use cablepilot_core::domain::attachment::{Attachment, AttachmentSourceType, AttachmentVisibility};
use cablepilot_core::services::attachment::AttachmentHashVerification;
use cablepilot_core::AppError;
use gpui_kit::base::Disableable;
use gpui_kit::component::button::*;
use gpui_kit::*;
use std::collections::HashMap;
use uuid::Uuid;

#[derive(Clone)]
enum PanelMessage {
    Info(String),
    Error(String),
}

#[derive(Default)]
pub struct AttachmentPanel {
    source_id: Option<Uuid>,
    items: Vec<Attachment>,
    loading: bool,
    busy: bool,
    pending_upload: PendingWrite<UploadAttachmentInput>,
    verifications: HashMap<Uuid, AttachmentHashVerification>,
    message: Option<PanelMessage>,
    generation: u64,
}

impl AttachmentPanel {
    pub fn is_blocking(&self) -> bool {
        self.busy || self.pending_upload.has_request()
    }

    fn reset_for(&mut self, source_id: Uuid) {
        self.generation = self.generation.wrapping_add(1);
        self.source_id = Some(source_id);
        self.items.clear();
        self.loading = true;
        self.busy = true;
        self.pending_upload.clear();
        self.verifications.clear();
        self.message = None;
    }

    fn is_current(&self, source_id: Uuid, generation: u64) -> bool {
        self.source_id == Some(source_id) && self.generation == generation
    }

    fn finish_load(
        &mut self,
        source_id: Uuid,
        generation: u64,
        result: Result<Vec<Attachment>, AppError>,
    ) {
        if !self.is_current(source_id, generation) {
            return;
        }
        self.loading = false;
        self.busy = false;
        match result {
            Ok(items) => {
                self.items = items;
                self.message = None;
            }
            Err(error) => {
                self.message = Some(PanelMessage::Error(format!("附件列表加载失败：{error}")))
            }
        }
    }

    fn finish_upload(
        &mut self,
        source_id: Uuid,
        generation: u64,
        result: Result<Attachment, AppError>,
    ) {
        if !self.is_current(source_id, generation) {
            return;
        }
        self.busy = false;
        match result {
            Ok(attachment) => {
                self.pending_upload.clear();
                if let Some(existing) = self.items.iter_mut().find(|item| item.id == attachment.id)
                {
                    *existing = attachment.clone();
                } else {
                    self.items.push(attachment.clone());
                }
                self.items.sort_by_key(|item| item.created_at);
                self.message = Some(PanelMessage::Info(format!(
                    "附件已上传：{}",
                    attachment.original_name
                )));
            }
            Err(AppError::Storage(error)) => {
                // 请求可能已被服务端提交。完整字节和幂等键留在 pending_upload，只能重试原请求。
                self.message = Some(PanelMessage::Error(format!(
                    "附件上传结果尚未确认（{error}）。请点击“重试原上传请求”，不要重新选择文件。"
                )));
            }
            Err(error) => {
                // 403 / 404 / 409 / 422 及 core 校验错误都是明确结果，不保留未知请求。
                self.pending_upload.clear();
                self.message = Some(PanelMessage::Error(format!("附件上传失败：{error}")));
            }
        }
    }

    fn finish_busy_error(
        &mut self,
        source_id: Uuid,
        generation: u64,
        action: &str,
        error: AppError,
    ) {
        if !self.is_current(source_id, generation) {
            return;
        }
        self.busy = false;
        self.message = Some(PanelMessage::Error(format!("{action}失败：{error}")));
    }
}

pub fn render(wb: &mut Workbench, source_id: Uuid, cx: &mut Context<CablePilotApp>) -> AnyElement {
    let needs_initial_load = wb.sku_form.attachments.source_id != Some(source_id);
    let (generation, items, busy, loading, pending, message, verifications) = {
        let panel = &mut wb.sku_form.attachments;
        if needs_initial_load {
            panel.reset_for(source_id);
        }
        (
            panel.generation,
            panel.items.clone(),
            panel.busy,
            panel.loading,
            panel.pending_upload.request(),
            panel.message.clone(),
            panel.verifications.clone(),
        )
    };
    if needs_initial_load {
        start_load(wb, source_id, generation, cx);
    }

    let mut root = div()
        .flex()
        .flex_col()
        .gap_1()
        .mt_2()
        .p_2()
        .bg(color(theme::BACKGROUND))
        .rounded_sm()
        .border_1()
        .border_color(color(theme::BORDER))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .child(section_title("附件"))
                .child(
                    div()
                        .text_xs()
                        .text_color(color(theme::TEXT_SECONDARY))
                        .child(format!("{} 个 · 组织内可见 · 单个最大 25 MiB", items.len())),
                )
                .child(
                    Button::new(format!("sku-attachments-refresh-{source_id}"))
                        .label("刷新附件")
                        .compact()
                        .ghost()
                        .disabled(busy)
                        .on_click(cx.listener(move |app, _, _, cx| {
                            let wb = app.workbench.as_mut().unwrap();
                            let panel = &wb.sku_form.attachments;
                            if panel.busy || !panel.is_current(source_id, generation) {
                                return;
                            }
                            start_load(wb, source_id, generation, cx);
                            cx.notify();
                        })),
                ),
        );

    root = root.child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .child(
                Button::new(format!("sku-attachment-upload-{source_id}"))
                    .label(if busy {
                        "正在处理附件"
                    } else if pending.is_some() {
                        "重试原上传请求"
                    } else {
                        "选择文件上传"
                    })
                    .compact()
                    .primary()
                    .disabled(busy)
                    .on_click(cx.listener(move |app, _, _, cx| {
                        let wb = app.workbench.as_mut().unwrap();
                        let panel = &wb.sku_form.attachments;
                        if panel.busy || !panel.is_current(source_id, generation) {
                            return;
                        }
                        if let Some(request) = panel.pending_upload.request() {
                            start_upload(app, request, source_id, generation, cx);
                        } else {
                            choose_and_upload(app, source_id, generation, cx);
                        }
                    })),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(color(theme::TEXT_SECONDARY))
                    .child(
                        "支持 PDF、PNG、JPG、WebP、XLSX、CSV、TXT；文件类型和内容由服务端校验。",
                    ),
            ),
    );

    if loading {
        root = root.child(
            div()
                .py_1()
                .text_xs()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("正在加载附件…"),
        );
    } else if items.is_empty() {
        root = root.child(
            div()
                .py_1()
                .text_xs()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("还没有附件。选择文件后可上传图纸、报表或其他商品资料。"),
        );
    }

    for attachment in items {
        let attachment_id = attachment.id;
        let expected_hash = attachment.sha256.clone();
        let verification = verifications.get(&attachment_id).cloned();
        let line = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .py_1()
            .border_b_1()
            .border_color(color(theme::BORDER))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(attachment.original_name.clone())
                    .child(
                        div()
                            .text_xs()
                            .text_color(color(theme::TEXT_SECONDARY))
                            .child(format!(
                                "{} · {} · SHA-256 {}",
                                attachment.mime_type,
                                readable_size(attachment.size_bytes),
                                attachment.sha256
                            )),
                    ),
            )
            .child(
                Button::new(format!("sku-attachment-download-{attachment_id}"))
                    .label("下载另存")
                    .compact()
                    .ghost()
                    .disabled(busy)
                    .on_click(cx.listener(move |app, _, _, cx| {
                        let wb = app.workbench.as_mut().unwrap();
                        let panel = &wb.sku_form.attachments;
                        if panel.busy || !panel.is_current(source_id, generation) {
                            return;
                        }
                        start_download(app, attachment.clone(), source_id, generation, cx);
                    })),
            )
            .child(
                Button::new(format!("sku-attachment-verify-{attachment_id}"))
                    .label("核验 SHA-256")
                    .compact()
                    .ghost()
                    .disabled(busy)
                    .on_click(cx.listener(move |app, _, _, cx| {
                        let wb = app.workbench.as_mut().unwrap();
                        let panel = &wb.sku_form.attachments;
                        if panel.busy || !panel.is_current(source_id, generation) {
                            return;
                        }
                        start_verification(
                            app,
                            attachment_id,
                            expected_hash.clone(),
                            source_id,
                            generation,
                            cx,
                        );
                    })),
            );
        root = root.child(line);
        if let Some(result) = verification {
            root = root.child(
                div()
                    .pl_2()
                    .pb_1()
                    .text_xs()
                    .text_color(color(if result.matches {
                        theme::TEXT_SECONDARY
                    } else {
                        theme::WARNING
                    }))
                    .child(if result.matches {
                        format!("核验通过：{}", result.actual_sha256)
                    } else {
                        format!(
                            "核验不匹配：期望 {}，实际 {}",
                            result.expected_sha256, result.actual_sha256
                        )
                    }),
            );
        }
    }

    if let Some(message) = message {
        root = root.child(
            div()
                .pt_1()
                .text_xs()
                .text_color(color(match &message {
                    PanelMessage::Info(_) => theme::TEXT_SECONDARY,
                    PanelMessage::Error(_) => theme::WARNING,
                }))
                .child(match message {
                    PanelMessage::Info(text) | PanelMessage::Error(text) => text,
                }),
        );
    }
    root.into_any_element()
}

fn start_load(
    wb: &mut Workbench,
    source_id: Uuid,
    generation: u64,
    cx: &mut Context<CablePilotApp>,
) {
    let panel = &mut wb.sku_form.attachments;
    panel.loading = true;
    panel.busy = true;
    panel.message = None;
    let backend = wb.backend.clone();
    let runtime = wb.runtime.clone();
    cx.spawn(async move |view, cx| {
        let result = cx
            .background_spawn(runtime.spawn(async move {
                backend
                    .list_attachments(AttachmentSourceType::ProductSku, source_id)
                    .await
            }))
            .await
            .unwrap_or_else(|error| Err(AppError::Storage(format!("附件任务异常：{error}"))));
        let _ = view.update(cx, |app, cx| {
            if let Some(wb) = app.workbench.as_mut() {
                wb.sku_form
                    .attachments
                    .finish_load(source_id, generation, result);
            }
            cx.notify();
            true
        });
    })
    .detach();
}

fn choose_and_upload(
    app: &mut CablePilotApp,
    source_id: Uuid,
    generation: u64,
    cx: &mut Context<CablePilotApp>,
) {
    let wb = app.workbench.as_mut().unwrap();
    wb.sku_form.attachments.busy = true;
    wb.sku_form.attachments.message = None;
    let backend = wb.backend.clone();
    let runtime = wb.runtime.clone();
    cx.notify();
    cx.spawn(async move |view, cx| {
        let picked = rfd::AsyncFileDialog::new()
            .set_title("选择要上传到当前商品的附件")
            .add_filter(
                "支持的附件",
                &["pdf", "png", "jpg", "jpeg", "webp", "xlsx", "csv", "txt"],
            )
            .add_filter("所有文件", &["*"])
            .pick_file()
            .await;
        let Some(picked) = picked else {
            let _ = view.update(cx, |app, cx| {
                if let Some(wb) = app.workbench.as_mut() {
                    let panel = &mut wb.sku_form.attachments;
                    if panel.is_current(source_id, generation) {
                        panel.busy = false;
                    }
                }
                cx.notify();
                true
            });
            return;
        };
        let path = picked.path().to_path_buf();
        let original_name = match path.file_name().and_then(|name| name.to_str()) {
            Some(name) => name.to_string(),
            None => {
                let _ = view.update(cx, |app, cx| {
                    if let Some(wb) = app.workbench.as_mut() {
                        wb.sku_form.attachments.finish_busy_error(
                            source_id,
                            generation,
                            "读取附件",
                            AppError::Validation("文件名不是有效 UTF-8".into()),
                        );
                    }
                    cx.notify();
                    true
                });
                return;
            }
        };
        let read = cx
            .background_spawn(runtime.spawn(async move {
                tokio::fs::read(path)
                    .await
                    .map_err(|error| AppError::Storage(format!("读取附件失败：{error}")))
            }))
            .await
            .unwrap_or_else(|error| Err(AppError::Storage(format!("附件读取任务异常：{error}"))));
        let content = match read {
            Ok(content) => content,
            Err(error) => {
                let _ = view.update(cx, |app, cx| {
                    if let Some(wb) = app.workbench.as_mut() {
                        wb.sku_form.attachments.finish_busy_error(
                            source_id,
                            generation,
                            "读取附件",
                            error,
                        );
                    }
                    cx.notify();
                    true
                });
                return;
            }
        };
        let declared_mime = match mime_for_name(&original_name) {
            Some(mime) => mime,
            None => {
                // 对话框过滤只是便利；不受支持的类型仍由 core 给出权威校验原因。
                let error = cablepilot_core::domain::attachment::validate_attachment_file(
                    &original_name,
                    "",
                    &content,
                )
                .err()
                .unwrap_or_else(|| {
                    cablepilot_core::domain::DomainError::AttachmentValidation(
                        "附件扩展名不在允许列表".into(),
                    )
                });
                let _ = view.update(cx, |app, cx| {
                    if let Some(wb) = app.workbench.as_mut() {
                        wb.sku_form.attachments.finish_busy_error(
                            source_id,
                            generation,
                            "附件校验",
                            AppError::Domain(error),
                        );
                    }
                    cx.notify();
                    true
                });
                return;
            }
        };
        let request = UploadAttachmentInput {
            source_type: AttachmentSourceType::ProductSku,
            source_id,
            original_name,
            declared_mime: declared_mime.to_string(),
            visibility: AttachmentVisibility::Organization,
            idempotency_key: String::new(),
            content,
        };
        let prepared = view.update(cx, |app, cx| {
            let wb = app.workbench.as_mut().unwrap();
            let panel = &mut wb.sku_form.attachments;
            let prepared = if panel.is_current(source_id, generation) {
                Some(panel.pending_upload.prepare(request))
            } else {
                None
            };
            cx.notify();
            prepared
        });
        let Some(prepared) = prepared.ok().flatten() else {
            return;
        };
        let result = cx
            .background_spawn(
                runtime.spawn(async move { backend.upload_attachment(prepared).await }),
            )
            .await
            .unwrap_or_else(|error| Err(AppError::Storage(format!("附件上传任务异常：{error}"))));
        let _ = view.update(cx, |app, cx| {
            if let Some(wb) = app.workbench.as_mut() {
                wb.sku_form
                    .attachments
                    .finish_upload(source_id, generation, result);
            }
            cx.notify();
            true
        });
    })
    .detach();
}

fn start_upload(
    app: &mut CablePilotApp,
    request: UploadAttachmentInput,
    source_id: Uuid,
    generation: u64,
    cx: &mut Context<CablePilotApp>,
) {
    let wb = app.workbench.as_mut().unwrap();
    wb.sku_form.attachments.busy = true;
    wb.sku_form.attachments.message = None;
    let backend = wb.backend.clone();
    let runtime = wb.runtime.clone();
    cx.notify();
    cx.spawn(async move |view, cx| {
        let result = cx
            .background_spawn(
                runtime.spawn(async move { backend.upload_attachment(request).await }),
            )
            .await
            .unwrap_or_else(|error| Err(AppError::Storage(format!("附件上传任务异常：{error}"))));
        let _ = view.update(cx, |app, cx| {
            if let Some(wb) = app.workbench.as_mut() {
                wb.sku_form
                    .attachments
                    .finish_upload(source_id, generation, result);
            }
            cx.notify();
            true
        });
    })
    .detach();
}

fn start_download(
    app: &mut CablePilotApp,
    attachment: Attachment,
    source_id: Uuid,
    generation: u64,
    cx: &mut Context<CablePilotApp>,
) {
    let wb = app.workbench.as_mut().unwrap();
    wb.sku_form.attachments.busy = true;
    wb.sku_form.attachments.message = None;
    let backend = wb.backend.clone();
    let runtime = wb.runtime.clone();
    let attachment_id = attachment.id;
    cx.notify();
    cx.spawn(async move |view, cx| {
        let downloaded = cx
            .background_spawn(
                runtime.spawn(async move { backend.download_attachment(attachment_id).await }),
            )
            .await
            .unwrap_or_else(|error| Err(AppError::Storage(format!("附件下载任务异常：{error}"))));
        let download = match downloaded {
            Ok(download) => download,
            Err(error) => {
                let _ = view.update(cx, |app, cx| {
                    if let Some(wb) = app.workbench.as_mut() {
                        wb.sku_form.attachments.finish_busy_error(
                            source_id,
                            generation,
                            "附件下载",
                            error,
                        );
                    }
                    cx.notify();
                    true
                });
                return;
            }
        };
        let extension = download
            .attachment
            .original_name
            .rsplit_once('.')
            .map(|(_, extension)| extension.to_ascii_lowercase())
            .unwrap_or_default();
        let target = rfd::AsyncFileDialog::new()
            .set_title("附件另存为")
            .set_file_name(&download.attachment.original_name)
            .add_filter("附件", &[extension])
            .save_file()
            .await;
        let Some(target) = target else {
            let _ = view.update(cx, |app, cx| {
                if let Some(wb) = app.workbench.as_mut() {
                    let panel = &mut wb.sku_form.attachments;
                    if panel.is_current(source_id, generation) {
                        panel.busy = false;
                        panel.message = Some(PanelMessage::Info("已取消附件另存".into()));
                    }
                }
                cx.notify();
                true
            });
            return;
        };
        let file_name = target.file_name();
        let write = cx
            .background_spawn(runtime.spawn(async move {
                target
                    .write(&download.bytes)
                    .await
                    .map_err(|error| AppError::Storage(format!("写入附件失败：{error}")))
            }))
            .await
            .unwrap_or_else(|error| Err(AppError::Storage(format!("附件写入任务异常：{error}"))));
        let _ = view.update(cx, |app, cx| {
            if let Some(wb) = app.workbench.as_mut() {
                let panel = &mut wb.sku_form.attachments;
                if panel.is_current(source_id, generation) {
                    panel.busy = false;
                    panel.message = Some(match write {
                        Ok(()) => PanelMessage::Info(format!("附件已另存：{file_name}")),
                        Err(error) => PanelMessage::Error(format!("附件另存失败：{error}")),
                    });
                }
            }
            cx.notify();
            true
        });
    })
    .detach();
}

#[allow(clippy::too_many_arguments)]
fn start_verification(
    app: &mut CablePilotApp,
    attachment_id: Uuid,
    expected_hash: String,
    source_id: Uuid,
    generation: u64,
    cx: &mut Context<CablePilotApp>,
) {
    let wb = app.workbench.as_mut().unwrap();
    wb.sku_form.attachments.busy = true;
    wb.sku_form.attachments.message = None;
    let backend = wb.backend.clone();
    let runtime = wb.runtime.clone();
    cx.notify();
    cx.spawn(async move |view, cx| {
        let expected = expected_hash.clone();
        let result = cx
            .background_spawn(runtime.spawn(async move {
                backend
                    .verify_attachment_hash(attachment_id, Some(&expected))
                    .await
            }))
            .await
            .unwrap_or_else(|error| Err(AppError::Storage(format!("附件核验任务异常：{error}"))));
        let _ = view.update(cx, |app, cx| {
            if let Some(wb) = app.workbench.as_mut() {
                let panel = &mut wb.sku_form.attachments;
                if panel.is_current(source_id, generation) {
                    panel.busy = false;
                    match result {
                        Ok(verification) => {
                            let matches = verification.matches;
                            panel.message = Some(if matches {
                                PanelMessage::Info("附件 SHA-256 核验通过".into())
                            } else {
                                PanelMessage::Error("附件 SHA-256 核验不匹配".into())
                            });
                            panel.verifications.insert(attachment_id, verification);
                        }
                        Err(error) => {
                            panel.message = Some(PanelMessage::Error(format!(
                                "附件 SHA-256 核验失败：{error}"
                            )))
                        }
                    }
                }
            }
            cx.notify();
            true
        });
    })
    .detach();
}

fn mime_for_name(name: &str) -> Option<&'static str> {
    let extension = name.rsplit_once('.')?.1.to_ascii_lowercase();
    match extension.as_str() {
        "pdf" => Some("application/pdf"),
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "xlsx" => Some("application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"),
        "csv" => Some("text/csv"),
        "txt" => Some("text/plain"),
        _ => None,
    }
}

fn readable_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.)
    } else {
        format!("{:.1} MiB", bytes as f64 / (1024. * 1024.))
    }
}
