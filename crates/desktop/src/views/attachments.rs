//! 通用业务附件面板：传统紧凑列表，所有文件读取、网络请求和写盘都在后台执行。

use crate::app::CablePilotApp;
use crate::backend::{PendingWrite, UploadAttachmentInput, WorkspaceAccess};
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
    source_type: Option<AttachmentSourceType>,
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

    pub(crate) fn clear(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.source_type = None;
        self.source_id = None;
        self.items.clear();
        self.loading = false;
        self.busy = false;
        self.pending_upload.clear();
        self.verifications.clear();
        self.message = None;
    }

    fn reset_for(&mut self, source_type: AttachmentSourceType, source_id: Uuid) {
        self.generation = self.generation.wrapping_add(1);
        self.source_type = Some(source_type);
        self.source_id = Some(source_id);
        self.items.clear();
        self.loading = true;
        self.busy = true;
        self.pending_upload.clear();
        self.verifications.clear();
        self.message = None;
    }

    fn is_current(
        &self,
        source_type: AttachmentSourceType,
        source_id: Uuid,
        generation: u64,
    ) -> bool {
        self.source_type == Some(source_type)
            && self.source_id == Some(source_id)
            && self.generation == generation
    }

    fn finish_load(
        &mut self,
        source_type: AttachmentSourceType,
        source_id: Uuid,
        generation: u64,
        result: Result<Vec<Attachment>, AppError>,
    ) {
        if !self.is_current(source_type, source_id, generation) {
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
        source_type: AttachmentSourceType,
        source_id: Uuid,
        generation: u64,
        result: Result<Attachment, AppError>,
    ) {
        if !self.is_current(source_type, source_id, generation) {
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
        source_type: AttachmentSourceType,
        source_id: Uuid,
        generation: u64,
        action: &str,
        error: AppError,
    ) {
        if !self.is_current(source_type, source_id, generation) {
            return;
        }
        self.busy = false;
        self.message = Some(PanelMessage::Error(format!("{action}失败：{error}")));
    }
}

/// 切换或收起通用附件面板。存在进行中的请求时不允许丢弃当前来源。
pub(crate) fn select_attachment_source(
    panel: &mut AttachmentPanel,
    selected: &mut Option<Uuid>,
    source_id: Uuid,
) -> bool {
    if panel.is_blocking() {
        return false;
    }
    let next = if *selected == Some(source_id) {
        None
    } else {
        Some(source_id)
    };
    panel.clear();
    *selected = next;
    true
}

fn attachment_access(access: &WorkspaceAccess, source_type: AttachmentSourceType) -> (bool, bool) {
    (
        access.can(source_type.read_permission()),
        access.can(source_type.write_permission()),
    )
}

pub fn render(
    wb: &mut Workbench,
    source_type: AttachmentSourceType,
    source_id: Uuid,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let (can_read, can_upload) = attachment_access(&wb.access, source_type);
    if !can_read {
        return div()
            .mt_2()
            .p_2()
            .text_xs()
            .text_color(color(theme::TEXT_SECONDARY))
            .child("当前账号没有查看此类业务附件的权限。")
            .into_any_element();
    }
    let Some(panel) = wb.attachment_panel_mut(source_type) else {
        return div()
            .mt_2()
            .p_2()
            .text_xs()
            .text_color(color(theme::TEXT_SECONDARY))
            .child("销售交付附件请在物流签收页的“异常凭证”中管理。")
            .into_any_element();
    };
    let needs_initial_load =
        panel.source_type != Some(source_type) || panel.source_id != Some(source_id);
    let (generation, items, busy, loading, pending, message, verifications) = {
        if needs_initial_load {
            panel.reset_for(source_type, source_id);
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
        start_load(wb, source_type, source_id, generation, cx);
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
        .child(render_header(
            source_type,
            source_id,
            items.len(),
            busy,
            pending.is_some(),
            generation,
            cx,
        ))
        .child(render_actions(
            source_type,
            source_id,
            busy,
            pending.is_some(),
            can_upload,
            generation,
            cx,
        ));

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
                .child("还没有附件。选择文件后可上传图纸、报表或其他业务资料。"),
        );
    }

    for attachment in items {
        let attachment_id = attachment.id;
        let verification = verifications.get(&attachment_id).cloned();
        root = root.child(render_attachment_row(
            attachment,
            source_type,
            source_id,
            busy,
            generation,
            cx,
        ));
        if let Some(result) = verification {
            root = root.child(render_verification(result));
        }
    }

    if let Some(message) = message {
        root = root.child(render_message(message));
    }
    root.into_any_element()
}

fn render_header(
    source_type: AttachmentSourceType,
    source_id: Uuid,
    count: usize,
    busy: bool,
    has_pending: bool,
    generation: u64,
    cx: &mut Context<CablePilotApp>,
) -> Div {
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
                .child(format!("{} 个 · 组织内可见 · 单个最大 25 MiB", count)),
        )
        .child(
            Button::new(format!(
                "attachment-refresh-{}-{source_id}",
                source_type.as_code()
            ))
            .label("刷新附件")
            .compact()
            .ghost()
            .disabled(busy || has_pending)
            .on_click(cx.listener(move |app, _, _, cx| {
                let wb = app.workbench.as_mut().unwrap();
                let Some(panel) = wb.attachment_panel_mut(source_type) else {
                    return;
                };
                if panel.busy
                    || panel.pending_upload.has_request()
                    || !panel.is_current(source_type, source_id, generation)
                {
                    return;
                }
                start_load(wb, source_type, source_id, generation, cx);
                cx.notify();
            })),
        )
}

fn render_actions(
    source_type: AttachmentSourceType,
    source_id: Uuid,
    busy: bool,
    has_pending: bool,
    can_upload: bool,
    generation: u64,
    cx: &mut Context<CablePilotApp>,
) -> Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .child(
            Button::new(format!(
                "attachment-upload-{}-{source_id}",
                source_type.as_code()
            ))
            .label(if !can_upload {
                "仅可查看附件"
            } else if busy {
                "正在处理附件"
            } else if has_pending {
                "重试原上传请求"
            } else {
                "选择文件上传"
            })
            .compact()
            .primary()
            .disabled(busy || !can_upload)
            .on_click(cx.listener(move |app, _, _, cx| {
                if !app
                    .workbench
                    .as_ref()
                    .is_some_and(|wb| wb.access.can(source_type.write_permission()))
                {
                    return;
                }
                let wb = app.workbench.as_mut().unwrap();
                let Some(panel) = wb.attachment_panel_mut(source_type) else {
                    return;
                };
                if panel.busy || !panel.is_current(source_type, source_id, generation) {
                    return;
                }
                if let Some(request) = panel.pending_upload.request() {
                    start_upload(app, request, source_type, source_id, generation, cx);
                } else {
                    choose_and_upload(app, source_type, source_id, generation, cx);
                }
            })),
        )
        .child(
            div()
                .text_xs()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("支持 PDF、PNG、JPG、WebP、XLSX、CSV、TXT；文件类型和内容由服务端校验。"),
        )
}

fn render_attachment_row(
    attachment: Attachment,
    source_type: AttachmentSourceType,
    source_id: Uuid,
    busy: bool,
    generation: u64,
    cx: &mut Context<CablePilotApp>,
) -> Div {
    let attachment_id = attachment.id;
    let expected_hash = attachment.sha256.clone();
    div()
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
            Button::new(format!("attachment-download-{attachment_id}"))
                .label("下载另存")
                .compact()
                .ghost()
                .disabled(busy)
                .on_click(cx.listener(move |app, _, _, cx| {
                    let wb = app.workbench.as_mut().unwrap();
                    let Some(panel) = wb.attachment_panel_mut(source_type) else {
                        return;
                    };
                    if panel.busy || !panel.is_current(source_type, source_id, generation) {
                        return;
                    }
                    start_download(
                        app,
                        attachment.clone(),
                        source_type,
                        source_id,
                        generation,
                        cx,
                    );
                })),
        )
        .child(
            Button::new(format!("attachment-verify-{attachment_id}"))
                .label("核验 SHA-256")
                .compact()
                .ghost()
                .disabled(busy)
                .on_click(cx.listener(move |app, _, _, cx| {
                    let wb = app.workbench.as_mut().unwrap();
                    let Some(panel) = wb.attachment_panel_mut(source_type) else {
                        return;
                    };
                    if panel.busy || !panel.is_current(source_type, source_id, generation) {
                        return;
                    }
                    start_verification(
                        app,
                        attachment_id,
                        expected_hash.clone(),
                        source_type,
                        source_id,
                        generation,
                        cx,
                    );
                })),
        )
}

fn render_verification(result: AttachmentHashVerification) -> Div {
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
        })
}

fn render_message(message: PanelMessage) -> Div {
    div()
        .pt_1()
        .text_xs()
        .text_color(color(match &message {
            PanelMessage::Info(_) => theme::TEXT_SECONDARY,
            PanelMessage::Error(_) => theme::WARNING,
        }))
        .child(match message {
            PanelMessage::Info(text) | PanelMessage::Error(text) => text,
        })
}

fn start_load(
    wb: &mut Workbench,
    source_type: AttachmentSourceType,
    source_id: Uuid,
    generation: u64,
    cx: &mut Context<CablePilotApp>,
) {
    let Some(panel) = wb.attachment_panel_mut(source_type) else {
        return;
    };
    panel.loading = true;
    panel.busy = true;
    panel.message = None;
    let backend = wb.backend.clone();
    let runtime = wb.runtime.clone();
    cx.spawn(async move |view, cx| {
        let result = cx
            .background_spawn(
                runtime
                    .spawn(async move { backend.list_attachments(source_type, source_id).await }),
            )
            .await
            .unwrap_or_else(|error| Err(AppError::Storage(format!("附件任务异常：{error}"))));
        let _ = view.update(cx, |app, cx| {
            if let Some(wb) = app.workbench.as_mut() {
                if let Some(panel) = wb.attachment_panel_mut(source_type) {
                    panel.finish_load(source_type, source_id, generation, result);
                }
            }
            cx.notify();
            true
        });
    })
    .detach();
}

fn choose_and_upload(
    app: &mut CablePilotApp,
    source_type: AttachmentSourceType,
    source_id: Uuid,
    generation: u64,
    cx: &mut Context<CablePilotApp>,
) {
    let wb = app.workbench.as_mut().unwrap();
    let Some(panel) = wb.attachment_panel_mut(source_type) else {
        return;
    };
    panel.busy = true;
    panel.message = None;
    let backend = wb.backend.clone();
    let runtime = wb.runtime.clone();
    cx.notify();
    cx.spawn(async move |view, cx| {
        let picked = rfd::AsyncFileDialog::new()
            .set_title("选择要上传到当前业务的附件")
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
                    let Some(panel) = wb.attachment_panel_mut(source_type) else {
                        return true;
                    };
                    if panel.is_current(source_type, source_id, generation) {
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
                        if let Some(panel) = wb.attachment_panel_mut(source_type) {
                            panel.finish_busy_error(
                                source_type,
                                source_id,
                                generation,
                                "读取附件",
                                AppError::Validation("文件名不是有效 UTF-8".into()),
                            );
                        }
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
                        if let Some(panel) = wb.attachment_panel_mut(source_type) {
                            panel.finish_busy_error(
                                source_type,
                                source_id,
                                generation,
                                "读取附件",
                                error,
                            );
                        }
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
                        if let Some(panel) = wb.attachment_panel_mut(source_type) {
                            panel.finish_busy_error(
                                source_type,
                                source_id,
                                generation,
                                "附件校验",
                                AppError::Domain(error),
                            );
                        }
                    }
                    cx.notify();
                    true
                });
                return;
            }
        };
        let request = UploadAttachmentInput {
            source_type,
            source_id,
            original_name,
            declared_mime: declared_mime.to_string(),
            visibility: AttachmentVisibility::Organization,
            idempotency_key: String::new(),
            content,
        };
        let prepared = view.update(cx, |app, cx| {
            let wb = app.workbench.as_mut().unwrap();
            let Some(panel) = wb.attachment_panel_mut(source_type) else {
                return Ok(None);
            };
            let prepared = if panel.is_current(source_type, source_id, generation) {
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
                if let Some(panel) = wb.attachment_panel_mut(source_type) {
                    panel.finish_upload(source_type, source_id, generation, result);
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
    request: UploadAttachmentInput,
    source_type: AttachmentSourceType,
    source_id: Uuid,
    generation: u64,
    cx: &mut Context<CablePilotApp>,
) {
    let wb = app.workbench.as_mut().unwrap();
    let Some(panel) = wb.attachment_panel_mut(source_type) else {
        return;
    };
    panel.busy = true;
    panel.message = None;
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
                if let Some(panel) = wb.attachment_panel_mut(source_type) {
                    panel.finish_upload(source_type, source_id, generation, result);
                }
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
    source_type: AttachmentSourceType,
    source_id: Uuid,
    generation: u64,
    cx: &mut Context<CablePilotApp>,
) {
    let wb = app.workbench.as_mut().unwrap();
    let Some(panel) = wb.attachment_panel_mut(source_type) else {
        return;
    };
    panel.busy = true;
    panel.message = None;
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
                        if let Some(panel) = wb.attachment_panel_mut(source_type) {
                            panel.finish_busy_error(
                                source_type,
                                source_id,
                                generation,
                                "附件下载",
                                error,
                            );
                        }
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
                    let Some(panel) = wb.attachment_panel_mut(source_type) else {
                        return true;
                    };
                    if panel.is_current(source_type, source_id, generation) {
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
                let Some(panel) = wb.attachment_panel_mut(source_type) else {
                    return true;
                };
                if panel.is_current(source_type, source_id, generation) {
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
    source_type: AttachmentSourceType,
    source_id: Uuid,
    generation: u64,
    cx: &mut Context<CablePilotApp>,
) {
    let wb = app.workbench.as_mut().unwrap();
    let Some(panel) = wb.attachment_panel_mut(source_type) else {
        return;
    };
    panel.busy = true;
    panel.message = None;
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
                let Some(panel) = wb.attachment_panel_mut(source_type) else {
                    return true;
                };
                if panel.is_current(source_type, source_id, generation) {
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

#[cfg(test)]
mod tests {
    use super::{attachment_access, select_attachment_source, AttachmentPanel, PanelMessage};
    use crate::backend::{UploadAttachmentInput, WorkspaceAccess};
    use cablepilot_core::domain::attachment::{
        Attachment, AttachmentSourceType, AttachmentVisibility,
    };
    use cablepilot_core::domain::identity::permission;
    use cablepilot_core::AppError;
    use uuid::Uuid;

    fn request(source_type: AttachmentSourceType, source_id: Uuid) -> UploadAttachmentInput {
        UploadAttachmentInput {
            source_type,
            source_id,
            original_name: "order.pdf".into(),
            declared_mime: "application/pdf".into(),
            visibility: AttachmentVisibility::Organization,
            idempotency_key: String::new(),
            content: b"%PDF-1.7\nunknown-result".to_vec(),
        }
    }

    fn attachment(source_type: AttachmentSourceType, source_id: Uuid) -> Attachment {
        serde_json::from_value(serde_json::json!({
            "id": Uuid::new_v4(),
            "tenant_id": Uuid::new_v4(),
            "organization_id": Uuid::new_v4(),
            "source_type": source_type,
            "source_id": source_id,
            "original_name": "order.pdf",
            "object_key": format!("objects/{}", Uuid::new_v4().simple()),
            "sha256": "0".repeat(64),
            "size_bytes": 20,
            "mime_type": "application/pdf",
            "acl": {"visibility": "organization", "read_permission": source_type.read_permission()},
            "created_by": Uuid::new_v4(),
            "created_at": "2026-01-01T00:00:00Z",
        }))
        .unwrap()
    }

    #[test]
    fn unknown_upload_keeps_exact_request_for_idempotent_retry() {
        let source_type = AttachmentSourceType::SalesOrder;
        let source_id = Uuid::new_v4();
        let mut panel = AttachmentPanel::default();
        panel.reset_for(source_type, source_id);
        let generation = panel.generation;
        let prepared = panel
            .pending_upload
            .prepare(request(source_type, source_id));
        let pending = panel.pending_upload.request().unwrap();

        panel.finish_upload(
            source_type,
            source_id,
            generation,
            Err(AppError::Storage("response lost".into())),
        );

        assert!(!panel.busy);
        assert_eq!(panel.pending_upload.request(), Some(pending));
        let retried = panel
            .pending_upload
            .prepare(request(source_type, source_id));
        assert_eq!(prepared.idempotency_key, retried.idempotency_key);
        assert_eq!(prepared.content, retried.content);
        assert!(matches!(panel.message, Some(PanelMessage::Error(_))));

        panel.finish_upload(
            source_type,
            source_id,
            generation,
            Ok(attachment(source_type, source_id)),
        );
        assert!(!panel.pending_upload.has_request());
        assert_eq!(panel.items.len(), 1);
    }

    #[test]
    fn definite_upload_error_and_source_switch_clear_unknown_request() {
        let source_id = Uuid::new_v4();
        let mut panel = AttachmentPanel::default();
        panel.reset_for(AttachmentSourceType::PurchaseOrder, source_id);
        let generation = panel.generation;
        panel
            .pending_upload
            .prepare(request(AttachmentSourceType::PurchaseOrder, source_id));
        panel.finish_upload(
            AttachmentSourceType::PurchaseOrder,
            source_id,
            generation,
            Err(AppError::Forbidden("denied".into())),
        );
        assert!(!panel.pending_upload.has_request());

        panel
            .pending_upload
            .prepare(request(AttachmentSourceType::PurchaseOrder, source_id));
        panel.reset_for(AttachmentSourceType::SalesOrder, source_id);
        assert!(!panel.pending_upload.has_request());
        assert!(panel.items.is_empty());
    }

    #[test]
    fn validation_upload_error_clears_unknown_request() {
        let source_type = AttachmentSourceType::GoodsReceipt;
        let source_id = Uuid::new_v4();
        let mut panel = AttachmentPanel::default();
        panel.reset_for(source_type, source_id);
        let generation = panel.generation;
        panel
            .pending_upload
            .prepare(request(source_type, source_id));

        panel.finish_upload(
            source_type,
            source_id,
            generation,
            Err(AppError::Validation("附件超过大小上限".into())),
        );

        assert!(!panel.busy);
        assert!(!panel.pending_upload.has_request());
        assert!(matches!(panel.message, Some(PanelMessage::Error(_))));
    }

    #[test]
    fn stale_completion_cannot_overwrite_another_source_with_the_same_id() {
        let source_id = Uuid::new_v4();
        let mut panel = AttachmentPanel::default();
        panel.reset_for(AttachmentSourceType::SalesOrder, source_id);
        let stale_generation = panel.generation;
        panel.reset_for(AttachmentSourceType::PurchaseOrder, source_id);
        let current = panel.generation;

        panel.finish_load(
            AttachmentSourceType::SalesOrder,
            source_id,
            stale_generation,
            Ok(vec![attachment(
                AttachmentSourceType::SalesOrder,
                source_id,
            )]),
        );
        assert!(panel.items.is_empty());
        assert!(panel.loading && panel.busy);

        panel.finish_load(
            AttachmentSourceType::PurchaseOrder,
            source_id,
            current,
            Ok(vec![attachment(
                AttachmentSourceType::PurchaseOrder,
                source_id,
            )]),
        );
        assert_eq!(panel.items.len(), 1);
        assert_eq!(
            panel.items[0].source_type,
            AttachmentSourceType::PurchaseOrder
        );
        assert!(!panel.loading && !panel.busy);
    }

    #[test]
    fn newly_wired_detail_sources_switch_safely_with_the_same_object_id() {
        let source_id = Uuid::new_v4();
        let mut panel = AttachmentPanel::default();
        panel.reset_for(AttachmentSourceType::BusinessPartner, source_id);
        let stale_generation = panel.generation;
        for source_type in [
            AttachmentSourceType::SalesQuote,
            AttachmentSourceType::GoodsReceipt,
            AttachmentSourceType::QualityInspection,
        ] {
            panel.reset_for(source_type, source_id);
        }
        let current_generation = panel.generation;

        panel.finish_load(
            AttachmentSourceType::BusinessPartner,
            source_id,
            stale_generation,
            Ok(vec![attachment(
                AttachmentSourceType::BusinessPartner,
                source_id,
            )]),
        );
        assert!(panel.items.is_empty());
        assert!(panel.loading && panel.busy);

        panel.finish_load(
            AttachmentSourceType::QualityInspection,
            source_id,
            current_generation,
            Ok(vec![attachment(
                AttachmentSourceType::QualityInspection,
                source_id,
            )]),
        );
        assert_eq!(panel.items.len(), 1);
        assert_eq!(
            panel.items[0].source_type,
            AttachmentSourceType::QualityInspection
        );
    }

    #[test]
    fn attachment_selection_toggles_clear_and_blocks_busy_navigation() {
        let first = Uuid::new_v4();
        let second = Uuid::new_v4();
        let mut panel = AttachmentPanel::default();
        let mut selected = None;

        assert!(select_attachment_source(&mut panel, &mut selected, first));
        assert_eq!(selected, Some(first));
        panel.busy = true;
        assert!(!select_attachment_source(&mut panel, &mut selected, second));
        assert_eq!(selected, Some(first));

        panel.busy = false;
        panel
            .pending_upload
            .prepare(request(AttachmentSourceType::BusinessPartner, first));
        assert!(!select_attachment_source(&mut panel, &mut selected, second));
        assert_eq!(selected, Some(first));
        assert!(panel.pending_upload.has_request());

        panel.pending_upload.clear();
        assert!(select_attachment_source(&mut panel, &mut selected, first));
        assert_eq!(selected, None);
        assert!(panel.source_type.is_none());
        assert!(panel.items.is_empty());
        assert!(!panel.is_blocking());
    }

    #[test]
    fn quality_attachments_allow_inventory_view_but_require_adjust_to_upload() {
        let access = WorkspaceAccess {
            display_name: "质检查看员".into(),
            permissions: vec![permission::INVENTORY_VIEW.into()],
            unavailable_modules: Vec::new(),
            reel_asset_amounts_redacted: false,
        };
        assert_eq!(
            attachment_access(&access, AttachmentSourceType::QualityInspection),
            (true, false)
        );

        let mut adjuster = access;
        adjuster
            .permissions
            .push(permission::INVENTORY_ADJUST.into());
        assert_eq!(
            attachment_access(&adjuster, AttachmentSourceType::QualityInspection),
            (true, true)
        );
    }
}
