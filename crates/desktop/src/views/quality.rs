//! 盘号质量检查：提交冻结、独立审批、放行、驳回或报废。

use crate::app::CablePilotApp;
use crate::backend::{
    quality_submission_blocked, DecideQualityInput, PendingWrite, SubmitQualityInput,
};
use crate::theme::{self, color};
use crate::views::attachments;
use crate::workbench::{
    clear, field, finish_action, picker_row, section_title, text_of, Workbench,
};
use cablepilot_core::domain::identity::permission;
use cablepilot_core::domain::ids::ReelId;
use cablepilot_core::domain::quality::{
    QualityDecision, QualityInspection, QualityInspectionStatus, ScrapDisposition,
};
use cablepilot_core::domain::reel::CableReel;
use gpui_kit::component::button::*;
use gpui_kit::component::input::InputState;
use gpui_kit::*;
use uuid::Uuid;

#[derive(Default)]
pub struct QualityForm {
    selected_reel: Option<ReelId>,
    inspections: Vec<QualityInspection>,
    selected_inspection: Option<Uuid>,
    submit_reason: Option<Entity<InputState>>,
    decision_reason: Option<Entity<InputState>>,
    pending_decision: Option<(Uuid, QualityDecision)>,
    scrap_disposition: Option<ScrapDisposition>,
    pending_submit: PendingWrite<SubmitQualityInput>,
    pending_approval: PendingWrite<DecideQualityInput>,
    pub(crate) attachments: attachments::AttachmentPanel,
}

impl QualityForm {
    pub(crate) fn has_pending_write(&self) -> bool {
        self.pending_submit.has_request() || self.pending_approval.has_request()
    }

    pub fn ensure(&mut self, window: &mut Window, cx: &mut Context<CablePilotApp>) {
        if self.submit_reason.is_none() {
            self.submit_reason =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("提交质检原因（必填）")));
        }
        if self.decision_reason.is_none() {
            self.decision_reason =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("审批结论原因（必填）")));
        }
    }
}

fn status_label(status: QualityInspectionStatus) -> &'static str {
    match status {
        QualityInspectionStatus::PendingApproval => "待审批",
        QualityInspectionStatus::Released => "已放行",
        QualityInspectionStatus::Scrapped => "已报废",
        QualityInspectionStatus::Rejected => "已驳回",
    }
}

fn disposition_label(disposition: ScrapDisposition) -> &'static str {
    match disposition {
        ScrapDisposition::CutAndDestroyed => "剪断销毁",
        ScrapDisposition::ReturnedToSupplier => "退回供应商",
        ScrapDisposition::Recycled => "回收处理",
        ScrapDisposition::Other => "其他（在审批原因中说明）",
    }
}

fn load_inspections(wb: &mut Workbench, cx: &mut Context<CablePilotApp>) {
    let Some(reel_id) = wb.quality_form.selected_reel else {
        wb.quality_form.inspections.clear();
        wb.quality_form.selected_inspection = None;
        return;
    };
    let backend = wb.backend.clone();
    match wb
        .runtime
        .block_on(async move { backend.list_quality_inspections(reel_id).await })
    {
        Ok(inspections) => {
            wb.quality_form.selected_inspection = wb
                .quality_form
                .selected_inspection
                .filter(|id| inspections.iter().any(|inspection| inspection.id == *id))
                .or_else(|| {
                    inspections
                        .iter()
                        .rev()
                        .find(|inspection| {
                            inspection.status == QualityInspectionStatus::PendingApproval
                        })
                        .map(|inspection| inspection.id)
                });
            wb.quality_form.inspections = inspections;
        }
        Err(error) => wb.set_error(format!("加载质检记录失败：{error}")),
    }
    cx.notify();
}

fn reload(wb: &mut Workbench, cx: &mut Context<CablePilotApp>) {
    wb.refresh();
    if wb.error.is_none() {
        if wb
            .quality_form
            .selected_reel
            .is_some_and(|id| !wb.reels.iter().any(|reel| reel.id == id))
        {
            wb.quality_form.selected_reel = None;
            wb.quality_form.inspections.clear();
            wb.quality_form.selected_inspection = None;
            wb.quality_form.pending_decision = None;
            wb.quality_form.scrap_disposition = None;
            wb.quality_form.pending_submit.clear();
            wb.quality_form.pending_approval.clear();
        } else {
            load_inspections(wb, cx);
        }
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
    wb.quality_form.ensure(window, cx);
    let reels = wb.reels.clone();
    let inspections = wb.quality_form.inspections.clone();
    let selected_reel = wb
        .quality_form
        .selected_reel
        .and_then(|id| reels.iter().find(|reel| reel.id == id).cloned());
    let selected_inspection = wb.quality_form.selected_inspection.and_then(|id| {
        inspections
            .iter()
            .find(|inspection| inspection.id == id)
            .cloned()
    });

    div()
        .id("quality-inspections")
        .w_full()
        .flex()
        .flex_col()
        .gap_3()
        .p_3()
        .text_size(px(13.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .child(div().flex_1().child(section_title("质量检查")))
                .child(
                    Button::new("quality-refresh")
                        .label("刷新")
                        .icon(gpui_kit::assets::IconName::RefreshCw)
                        .ghost()
                        .compact()
                        .on_click(cx.listener(|app, _, _, cx| {
                            let Some(wb) = app.workbench.as_mut() else {
                                return;
                            };
                            reload(wb, cx);
                            cx.notify();
                        })),
                ),
        )
        .child(
            div()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("提交后盘号立即质量冻结；审批人必须与提交人不同，终态记录不可修改。"),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .p_3()
                .border_1()
                .border_color(color(theme::BORDER))
                .rounded_sm()
                .child(section_title("选择盘号"))
                .child(if reels.is_empty() {
                    div().child("暂无可检查盘号。").into_any_element()
                } else {
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .children(reels.iter().map(|reel| {
                            let id = reel.id;
                            picker_row(
                                format!("quality-reel-{id}"),
                                reel.reel_code.clone(),
                                format!(
                                    "{} · {} · {} m · v{}",
                                    reel.warehouse_id,
                                    reel.quality_status.as_code(),
                                    reel.remaining_length,
                                    reel.version
                                ),
                                wb.quality_form.selected_reel == Some(id),
                                cx,
                                move |app, cx| {
                                    let Some(wb) = app.workbench.as_mut() else {
                                        return;
                                    };
                                    if wb.quality_form.attachments.is_blocking() {
                                        wb.set_error(
                                            "附件正在处理或上传结果待确认，暂不能切换盘号。",
                                        );
                                        cx.notify();
                                        return;
                                    }
                                    if wb.quality_form.selected_reel != Some(id) {
                                        wb.quality_form.pending_submit.clear();
                                        wb.quality_form.pending_approval.clear();
                                    }
                                    wb.quality_form.selected_reel = Some(id);
                                    wb.quality_form.selected_inspection = None;
                                    wb.quality_form.pending_decision = None;
                                    wb.quality_form.scrap_disposition = None;
                                    load_inspections(wb, cx);
                                },
                            )
                        }))
                        .into_any_element()
                }),
        )
        .child(selected_reel.map_or_else(
            || {
                div()
                    .child("请选择一盘电缆提交检查或处理待审批记录。")
                    .into_any_element()
            },
            |reel| render_reel(wb, reel, inspections, selected_inspection, window, cx),
        ))
        .into_any_element()
}

fn render_reel(
    wb: &mut Workbench,
    reel: CableReel,
    inspections: Vec<QualityInspection>,
    selected_inspection: Option<QualityInspection>,
    window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let reel_id = reel.id;
    let submit_reason = wb.quality_form.submit_reason.clone().unwrap();
    let decision_reason = wb.quality_form.decision_reason.clone().unwrap();
    let has_pending = inspections
        .iter()
        .any(|inspection| inspection.status == QualityInspectionStatus::PendingApproval);
    let can_submit = wb.access.can(permission::INVENTORY_RECEIVE)
        && !has_pending
        && quality_submission_blocked(&reel).is_none();
    div()
        .flex()
        .flex_col()
        .gap_3()
        .child(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .p_3()
                .border_1()
                .border_color(color(theme::BORDER))
                .rounded_sm()
                .child(section_title(&format!("提交质量检查 · {}", reel.reel_code)))
                .child(format!(
                    "当前质量：{} · 库存状态：{} · 版本：{}",
                    reel.quality_status.as_code(),
                    reel.status.as_code(),
                    reel.version
                ))
                .child(field("质检原因", &submit_reason, 520.))
                .child(if can_submit {
                    Button::new(format!("quality-submit-{reel_id}"))
                        .label("提交检查并冻结盘号")
                        .primary()
                        .on_click(cx.listener(move |app, _, window, cx| {
                            let Some(wb) = app.workbench.as_mut() else {
                                return;
                            };
                            let reason = text_of(&wb.quality_form.submit_reason, cx);
                            if reason.trim().is_empty() {
                                wb.set_error("质检原因不能为空");
                                cx.notify();
                                return;
                            }
                            let Some(current) =
                                wb.reels.iter().find(|current| current.id == reel_id)
                            else {
                                wb.set_error("盘号已不存在，请刷新");
                                cx.notify();
                                return;
                            };
                            let mut input = SubmitQualityInput {
                                reel_id,
                                reason,
                                expected_reel_version: current.version,
                                idempotency_key: String::new(),
                            };
                            input = wb.quality_form.pending_submit.prepare(input);
                            let backend = wb.backend.clone();
                            let result = wb.runtime.block_on(async move {
                                backend.submit_quality_inspection(input).await
                            });
                            if result.is_ok() {
                                wb.quality_form.pending_submit.clear();
                                clear(&mut wb.quality_form.submit_reason, window, cx);
                            }
                            finish_action(wb, "提交质量检查", result.map(|_| ()), true);
                            load_inspections(wb, cx);
                            cx.notify();
                        }))
                        .into_any_element()
                } else {
                    div()
                        .text_color(color(theme::TEXT_SECONDARY))
                        .child(if has_pending {
                            "待审批期间不能重复提交。"
                        } else {
                            quality_submission_blocked(&reel)
                                .unwrap_or("当前账号没有质检提交权限。")
                        })
                        .into_any_element()
                }),
        )
        .child(section_title("检查记录"))
        .child(if inspections.is_empty() {
            div().child("该盘号暂无质检记录。").into_any_element()
        } else {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .children(inspections.iter().map(|inspection| {
                    let id = inspection.id;
                    picker_row(
                        format!("quality-inspection-{id}"),
                        format!(
                            "{} · {}",
                            inspection
                                .submitted_at
                                .format(&time::format_description::well_known::Rfc3339)
                                .unwrap_or_default(),
                            status_label(inspection.status)
                        ),
                        inspection.reason.clone(),
                        wb.quality_form.selected_inspection == Some(id),
                        cx,
                        move |app, cx| {
                            let Some(wb) = app.workbench.as_mut() else {
                                return;
                            };
                            if wb.quality_form.selected_inspection != Some(id)
                                && wb.quality_form.attachments.is_blocking()
                            {
                                wb.set_error("附件正在处理或上传结果待确认，暂不能切换质检记录。");
                                cx.notify();
                                return;
                            }
                            wb.quality_form.selected_inspection = Some(id);
                            wb.quality_form.pending_decision = None;
                            wb.quality_form.scrap_disposition = None;
                            cx.notify();
                        },
                    )
                }))
                .into_any_element()
        })
        .child(selected_inspection.map_or_else(
            || div().into_any_element(),
            |inspection| render_decision(wb, reel.id, inspection, decision_reason, window, cx),
        ))
        .into_any_element()
}

fn render_decision(
    wb: &mut Workbench,
    reel_id: ReelId,
    inspection: QualityInspection,
    reason_input: Entity<InputState>,
    _window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let pending = inspection.status == QualityInspectionStatus::PendingApproval;
    let inspection_id = inspection.id;
    let confirmation =
        wb.quality_form.pending_decision == Some((inspection_id, QualityDecision::Scrap));
    let selected_disposition = wb.quality_form.scrap_disposition;
    div()
        .flex()
        .flex_col()
        .gap_2()
        .p_3()
        .border_1()
        .border_color(color(theme::BORDER))
        .rounded_sm()
        .child(section_title(&format!(
            "检查详情 · {}",
            status_label(inspection.status)
        )))
        .child(format!(
            "检查单：{inspection_id} · 版本：{}",
            inspection.version
        ))
        .child(format!(
            "提交人：{} · 提交原因：{}",
            inspection.submitted_by, inspection.reason
        ))
        .child(if let Some(reason) = &inspection.decision_reason {
            div()
                .child(format!(
                    "审批人：{} · 结论原因：{}",
                    inspection.approved_by.unwrap(),
                    reason
                ))
                .child(if let Some(disposition) = inspection.scrap_disposition {
                    format!("实物处理方式：{}", disposition_label(disposition))
                } else {
                    String::new()
                })
                .into_any_element()
        } else {
            div().into_any_element()
        })
        .child(section_title("检查附件"))
        .child(attachments::render(
            wb,
            cablepilot_core::domain::attachment::AttachmentSourceType::QualityInspection,
            inspection_id,
            cx,
        ))
        .child(if pending && wb.access.can(permission::QUALITY_APPROVE) {
            div()
                .flex()
                .flex_col()
                .gap_2()
                .child(field("审批原因", &reason_input, 520.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap_2()
                        .child(decision_button(
                            reel_id,
                            inspection.clone(),
                            QualityDecision::Release,
                            cx,
                        ))
                        .child(decision_button(
                            reel_id,
                            inspection.clone(),
                            QualityDecision::Reject,
                            cx,
                        ))
                        .child(
                            Button::new(format!("quality-scrap-{inspection_id}"))
                                .label("申请报废")
                                .danger()
                                .ghost()
                                .on_click(cx.listener(move |app, _, _, cx| {
                                    let Some(wb) = app.workbench.as_mut() else {
                                        return;
                                    };
                                    wb.quality_form.pending_decision =
                                        Some((inspection_id, QualityDecision::Scrap));
                                    cx.notify();
                                })),
                        ),
                )
                .child(if confirmation {
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .text_color(color(theme::WARNING))
                        .child("报废会清空盘号剩余长度和成本，并冲销库存余额；此操作不可撤销。")
                        .child(div().text_color(color(theme::TEXT)).child("实物处理方式"))
                        .children(
                            [
                                ScrapDisposition::CutAndDestroyed,
                                ScrapDisposition::ReturnedToSupplier,
                                ScrapDisposition::Recycled,
                                ScrapDisposition::Other,
                            ]
                            .into_iter()
                            .map(|disposition| {
                                picker_row(
                                    format!("quality-disposition-{}", disposition.as_code()),
                                    disposition_label(disposition).to_string(),
                                    String::new(),
                                    selected_disposition == Some(disposition),
                                    cx,
                                    move |app, cx| {
                                        let Some(wb) = app.workbench.as_mut() else {
                                            return;
                                        };
                                        wb.quality_form.scrap_disposition = Some(disposition);
                                        cx.notify();
                                    },
                                )
                            }),
                        )
                        .child(decision_button(
                            reel_id,
                            inspection.clone(),
                            QualityDecision::Scrap,
                            cx,
                        ))
                        .into_any_element()
                } else {
                    div().into_any_element()
                })
                .into_any_element()
        } else if pending {
            div()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("当前账号没有质量审批权限。")
                .into_any_element()
        } else {
            div()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("终态记录不可修改。")
                .into_any_element()
        })
        .into_any_element()
}

fn decision_button(
    reel_id: ReelId,
    inspection: QualityInspection,
    decision: QualityDecision,
    cx: &mut Context<CablePilotApp>,
) -> Button {
    let inspection_id = inspection.id;
    let label = match decision {
        QualityDecision::Release => "确认放行",
        QualityDecision::Reject => "确认驳回",
        QualityDecision::Scrap => "确认冲销并报废",
    };
    let mut button = Button::new(format!(
        "quality-decide-{inspection_id}-{}",
        decision.as_code()
    ))
    .label(label)
    .on_click(cx.listener(move |app, _, window, cx| {
        let Some(wb) = app.workbench.as_mut() else {
            return;
        };
        let reason = text_of(&wb.quality_form.decision_reason, cx);
        if reason.trim().is_empty() {
            wb.set_error("审批原因不能为空");
            cx.notify();
            return;
        }
        let scrap_disposition = if decision == QualityDecision::Scrap {
            let Some(disposition) = wb.quality_form.scrap_disposition else {
                wb.set_error("请选择报废实物处理方式");
                cx.notify();
                return;
            };
            Some(disposition)
        } else {
            None
        };
        let Some(reel) = wb.reels.iter().find(|reel| reel.id == reel_id) else {
            wb.set_error("盘号已不存在，请刷新");
            cx.notify();
            return;
        };
        let mut input = DecideQualityInput {
            inspection_id,
            decision,
            reason,
            scrap_disposition,
            expected_inspection_version: inspection.version,
            expected_reel_version: reel.version,
            idempotency_key: String::new(),
        };
        input = wb.quality_form.pending_approval.prepare(input);
        let backend = wb.backend.clone();
        let result = wb
            .runtime
            .block_on(async move { backend.decide_quality_inspection(input).await });
        if result.is_ok() {
            wb.quality_form.pending_approval.clear();
            wb.quality_form.pending_decision = None;
            wb.quality_form.scrap_disposition = None;
            clear(&mut wb.quality_form.decision_reason, window, cx);
        }
        finish_action(wb, "质量审批", result.map(|_| ()), true);
        load_inspections(wb, cx);
        cx.notify();
    }));
    if decision == QualityDecision::Scrap {
        button = button.danger();
    } else {
        button = button.primary();
    }
    button
}
