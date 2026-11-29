//! 开票管理：申请、供应商交接、外部票与事件均走真实 WorkspaceBackend。
//! 采用紧凑的主从布局；未知交接结果必须先留存证据并对账，才能取消或重试。

use crate::app::CablePilotApp;
use crate::backend::{
    CompleteInvoiceHandoffInput, CreateExternalInvoiceInput, CreateInvoiceRequestInput,
    CreateInvoiceRequestSourceInput, InvoiceHandoffActionInput, InvoiceRequestActionInput,
    InvoiceRequestReasonInput, PendingWrite, QueueInvoiceHandoffInput,
    ReconcileInvoiceHandoffInput, RecordExternalInvoiceEventInput,
};
use crate::theme::{self, color};
use crate::workbench::{picker_row, section_title, text_of, Workbench};
use cablepilot_core::domain::identity::permission;
use cablepilot_core::domain::ids::{new_id, DocumentId};
use cablepilot_core::domain::invoice::{
    ExternalInvoice, ExternalInvoiceEvent, ExternalInvoiceEventKind, ExternalInvoiceStatus,
    InvoiceHandoffOutcome, InvoiceHandoffStatus, InvoiceRequestKind, InvoiceRequestSourceType,
    InvoiceRequestStatus,
};
use cablepilot_core::domain::quantity::Money;
use cablepilot_core::domain::sales::SalesOrderStatus;
use cablepilot_core::repository::{InvoiceHandoffState, InvoiceRequestState};
use cablepilot_core::services::invoice::{
    InvoiceHandoffReconciliationOutcome, InvoiceRequestDetail,
};
use cablepilot_core::AppError;
use gpui_kit::assets::IconName;
use gpui_kit::base::Disableable;
use gpui_kit::component::button::*;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_decimal::Decimal;
use std::collections::BTreeSet;
use std::str::FromStr;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum InvoiceFocus {
    #[default]
    Request,
    External,
}

pub struct InvoicesForm {
    loaded: bool,
    requests: Vec<InvoiceRequestState>,
    selected_request: Option<DocumentId>,
    detail: Option<InvoiceRequestDetail>,
    detail_source: Option<DocumentId>,
    external_invoices: Vec<ExternalInvoice>,
    selected_external: Option<DocumentId>,
    events: Vec<ExternalInvoiceEvent>,
    event_source: Option<DocumentId>,
    focus: InvoiceFocus,
    selected_handoff: Option<DocumentId>,
    /// 当前会话已确认“供应商未建票”的 unknown 交接；服务端仍保留不可变未知历史。
    reconciled_handoffs: BTreeSet<DocumentId>,

    show_create: bool,
    request_kind: InvoiceRequestKind,
    source_type: InvoiceRequestSourceType,
    selected_sales_order: Option<DocumentId>,
    handoff_outcome: InvoiceHandoffOutcome,
    event_kind: ExternalInvoiceEventKind,
    document_no: Option<Entity<InputState>>,
    source_document_id: Option<Entity<InputState>>,
    source_amount: Option<Entity<InputState>>,
    amount: Option<Entity<InputState>>,
    currency: Option<Entity<InputState>>,
    original_invoice_id: Option<Entity<InputState>>,
    reason: Option<Entity<InputState>>,
    provider: Option<Entity<InputState>>,
    handoff_amount: Option<Entity<InputState>>,
    provider_reference: Option<Entity<InputState>>,
    handoff_external_id: Option<Entity<InputState>>,
    failure_code: Option<Entity<InputState>>,
    evidence: Option<Entity<InputState>>,
    external_invoice_id: Option<Entity<InputState>>,
    invoice_no: Option<Entity<InputState>>,
    event_id: Option<Entity<InputState>>,
    event_sequence: Option<Entity<InputState>>,
    event_amount: Option<Entity<InputState>>,
    event_currency: Option<Entity<InputState>>,
    event_occurred_at: Option<Entity<InputState>>,
    filter: Option<Entity<InputState>>,

    pending_create: PendingWrite<CreateInvoiceRequestInput>,
    pending_submit: PendingWrite<InvoiceRequestActionInput>,
    pending_approve: PendingWrite<InvoiceRequestActionInput>,
    pending_reject: PendingWrite<InvoiceRequestReasonInput>,
    pending_cancel: PendingWrite<InvoiceRequestReasonInput>,
    pending_queue: PendingWrite<QueueInvoiceHandoffInput>,
    pending_start: PendingWrite<InvoiceHandoffActionInput>,
    pending_complete: PendingWrite<CompleteInvoiceHandoffInput>,
    pending_reconcile: PendingWrite<ReconcileInvoiceHandoffInput>,
    pending_external: PendingWrite<CreateExternalInvoiceInput>,
    pending_event: PendingWrite<RecordExternalInvoiceEventInput>,
}

impl Default for InvoicesForm {
    fn default() -> Self {
        Self {
            loaded: false,
            requests: Vec::new(),
            selected_request: None,
            detail: None,
            detail_source: None,
            external_invoices: Vec::new(),
            selected_external: None,
            events: Vec::new(),
            event_source: None,
            focus: InvoiceFocus::Request,
            selected_handoff: None,
            reconciled_handoffs: BTreeSet::new(),
            show_create: false,
            request_kind: InvoiceRequestKind::Normal,
            source_type: InvoiceRequestSourceType::SalesOrder,
            selected_sales_order: None,
            handoff_outcome: InvoiceHandoffOutcome::Accepted,
            event_kind: ExternalInvoiceEventKind::Issued,
            document_no: None,
            source_document_id: None,
            source_amount: None,
            amount: None,
            currency: None,
            original_invoice_id: None,
            reason: None,
            provider: None,
            handoff_amount: None,
            provider_reference: None,
            handoff_external_id: None,
            failure_code: None,
            evidence: None,
            external_invoice_id: None,
            invoice_no: None,
            event_id: None,
            event_sequence: None,
            event_amount: None,
            event_currency: None,
            event_occurred_at: None,
            filter: None,
            pending_create: PendingWrite::default(),
            pending_submit: PendingWrite::default(),
            pending_approve: PendingWrite::default(),
            pending_reject: PendingWrite::default(),
            pending_cancel: PendingWrite::default(),
            pending_queue: PendingWrite::default(),
            pending_start: PendingWrite::default(),
            pending_complete: PendingWrite::default(),
            pending_reconcile: PendingWrite::default(),
            pending_external: PendingWrite::default(),
            pending_event: PendingWrite::default(),
        }
    }
}

impl InvoicesForm {
    pub fn invalidate(&mut self) {
        self.loaded = false;
        self.detail_source = None;
        self.event_source = None;
    }

    pub fn ensure(&mut self, window: &mut Window, cx: &mut Context<CablePilotApp>) {
        if self.document_no.is_none() {
            let document_no = new_id().simple().to_string();
            self.document_no = Some(cx.new(|cx| {
                InputState::new(window, cx)
                    .default_value(format!("INV-{}", &document_no[..8]))
                    .placeholder("开票申请单号")
            }));
        }
        if self.source_document_id.is_none() {
            self.source_document_id =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("来源单据 UUID")));
        }
        if self.source_amount.is_none() {
            self.source_amount =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("来源承诺金额")));
        }
        if self.amount.is_none() {
            self.amount = Some(cx.new(|cx| InputState::new(window, cx).placeholder("申请金额")));
        }
        if self.currency.is_none() {
            self.currency = Some(cx.new(|cx| {
                InputState::new(window, cx)
                    .default_value("CNY")
                    .placeholder("三位币种代码")
            }));
        }
        if self.original_invoice_id.is_none() {
            self.original_invoice_id =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("红冲原外部票 UUID")));
        }
        if self.reason.is_none() {
            self.reason =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("驳回/取消原因（必填）")));
        }
        if self.provider.is_none() {
            self.provider = Some(cx.new(|cx| {
                InputState::new(window, cx)
                    .default_value("manual-provider")
                    .placeholder("供应商代码")
            }));
        }
        if self.handoff_amount.is_none() {
            self.handoff_amount =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("本次交接金额")));
        }
        if self.provider_reference.is_none() {
            self.provider_reference =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("供应商受理号（可选）")));
        }
        if self.handoff_external_id.is_none() {
            self.handoff_external_id = Some(
                cx.new(|cx| InputState::new(window, cx).placeholder("受理结果中的外部票 UUID")),
            );
        }
        if self.failure_code.is_none() {
            self.failure_code = Some(
                cx.new(|cx| InputState::new(window, cx).placeholder("拒绝/未知失败码（必填）")),
            );
        }
        if self.evidence.is_none() {
            self.evidence = Some(cx.new(|cx| {
                InputState::new(window, cx).placeholder("供应商未建票的对账证据（必填）")
            }));
        }
        if self.external_invoice_id.is_none() {
            self.external_invoice_id = Some(cx.new(|cx| {
                InputState::new(window, cx)
                    .default_value(new_id().to_string())
                    .placeholder("外部票 UUID")
            }));
        }
        if self.invoice_no.is_none() {
            self.invoice_no =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("供应商发票号")));
        }
        if self.event_id.is_none() {
            self.event_id =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("供应商事件 ID")));
        }
        if self.event_sequence.is_none() {
            self.event_sequence = Some(cx.new(|cx| InputState::new(window, cx).default_value("1")));
        }
        if self.event_amount.is_none() {
            self.event_amount =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("事件金额")));
        }
        if self.event_currency.is_none() {
            self.event_currency = Some(cx.new(|cx| {
                InputState::new(window, cx)
                    .default_value("CNY")
                    .placeholder("三位币种代码")
            }));
        }
        if self.event_occurred_at.is_none() {
            self.event_occurred_at = Some(cx.new(|cx| {
                InputState::new(window, cx)
                    .default_value(now_text())
                    .placeholder("事件发生时间（RFC3339）")
            }));
        }
        if self.filter.is_none() {
            self.filter = Some(
                cx.new(|cx| InputState::new(window, cx).placeholder("筛选单号、供应商或状态")),
            );
        }
    }
}

fn now_text() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_default()
}

fn optional_text(value: String) -> Option<String> {
    let value = value.trim().to_string();
    (!value.is_empty()).then_some(value)
}

fn request_status_label(status: InvoiceRequestStatus) -> &'static str {
    match status {
        InvoiceRequestStatus::Draft => "草稿",
        InvoiceRequestStatus::Submitted => "待审批",
        InvoiceRequestStatus::Approved => "已审批",
        InvoiceRequestStatus::HandoffPending => "待交接",
        InvoiceRequestStatus::PartiallyIssued => "部分开票",
        InvoiceRequestStatus::Issued => "已开票",
        InvoiceRequestStatus::Rejected => "已驳回",
        InvoiceRequestStatus::Cancelled => "已取消",
    }
}

fn handoff_status_label(status: InvoiceHandoffStatus) -> &'static str {
    match status {
        InvoiceHandoffStatus::Queued => "排队中",
        InvoiceHandoffStatus::Sending => "发送中",
        InvoiceHandoffStatus::Accepted => "已受理",
        InvoiceHandoffStatus::Rejected => "已拒绝",
        InvoiceHandoffStatus::Unknown => "结果未知",
    }
}

fn external_status_label(status: ExternalInvoiceStatus) -> &'static str {
    match status {
        ExternalInvoiceStatus::Pending => "待开具",
        ExternalInvoiceStatus::Issued => "已开具",
        ExternalInvoiceStatus::Voided => "已作废",
        ExternalInvoiceStatus::RedInvoiced => "已红冲",
    }
}

fn kind_label(kind: InvoiceRequestKind) -> &'static str {
    match kind {
        InvoiceRequestKind::Normal => "正向票",
        InvoiceRequestKind::Credit => "红冲票",
    }
}

fn source_type_label(kind: InvoiceRequestSourceType) -> &'static str {
    match kind {
        InvoiceRequestSourceType::SalesOrder => "销售订单",
        InvoiceRequestSourceType::SalesDelivery => "销售交付",
        InvoiceRequestSourceType::SalesReturn => "销售退货",
        InvoiceRequestSourceType::FinanceDocument => "财务单据",
        InvoiceRequestSourceType::GoodsReceipt => "采购收货",
        InvoiceRequestSourceType::PurchaseReturn => "采购退货",
        InvoiceRequestSourceType::ExternalInvoice => "外部发票",
    }
}

fn event_kind_label(kind: ExternalInvoiceEventKind) -> &'static str {
    match kind {
        ExternalInvoiceEventKind::Issued => "开具",
        ExternalInvoiceEventKind::Voided => "作废",
        ExternalInvoiceEventKind::RedInvoiced => "红冲",
    }
}

fn next_source_type(kind: InvoiceRequestSourceType) -> InvoiceRequestSourceType {
    match kind {
        InvoiceRequestSourceType::SalesOrder => InvoiceRequestSourceType::SalesDelivery,
        InvoiceRequestSourceType::SalesDelivery => InvoiceRequestSourceType::SalesReturn,
        InvoiceRequestSourceType::SalesReturn => InvoiceRequestSourceType::FinanceDocument,
        InvoiceRequestSourceType::FinanceDocument => InvoiceRequestSourceType::GoodsReceipt,
        InvoiceRequestSourceType::GoodsReceipt => InvoiceRequestSourceType::PurchaseReturn,
        InvoiceRequestSourceType::PurchaseReturn => InvoiceRequestSourceType::ExternalInvoice,
        InvoiceRequestSourceType::ExternalInvoice => InvoiceRequestSourceType::SalesOrder,
    }
}

fn parse_uuid(wb: &mut Workbench, text: String, field: &str) -> Option<DocumentId> {
    match DocumentId::parse_str(text.trim()) {
        Ok(id) => Some(id),
        Err(_) => {
            wb.set_error(format!("{field}不是合法 UUID"));
            None
        }
    }
}

fn parse_money(wb: &mut Workbench, text: String, field: &str) -> Option<Money> {
    match Decimal::from_str(text.trim()) {
        Ok(value) => match Money::new(value, "invoice.amount") {
            Ok(money) => Some(money),
            Err(error) => {
                wb.set_error(format!("{field}不合法：{error}"));
                None
            }
        },
        Err(_) => {
            wb.set_error(format!("{field}不是合法金额"));
            None
        }
    }
}

fn sales_order_total(lines: &[cablepilot_core::domain::sales::SalesOrderLine]) -> Money {
    lines.iter().fold(Money::ZERO, |total, line| {
        total + Money::rounded(line.unit_price.value() * line.ordered_qty.value())
    })
}

fn eligible_sales_order(
    order: &cablepilot_core::domain::sales::SalesOrder,
    lines: &[cablepilot_core::domain::sales::SalesOrderLine],
) -> bool {
    !lines.is_empty()
        && matches!(
            order.status,
            SalesOrderStatus::Confirmed
                | SalesOrderStatus::PartiallyAllocated
                | SalesOrderStatus::Allocated
                | SalesOrderStatus::PartiallyDelivered
                | SalesOrderStatus::Delivered
                | SalesOrderStatus::Closed
        )
        && matches!(
            order.approval_status,
            cablepilot_core::domain::sales::ApprovalStatus::NotRequired
                | cablepilot_core::domain::sales::ApprovalStatus::Approved
        )
}

fn accepted_external_id(handoff: &InvoiceHandoffState) -> Option<DocumentId> {
    handoff
        .handoff
        .attempts
        .last()
        .and_then(|attempt| attempt.external_invoice_id)
}

fn request_block_reason(
    detail: &InvoiceRequestDetail,
    reconciled: &BTreeSet<DocumentId>,
    queue: bool,
) -> Option<String> {
    for handoff in &detail.handoffs {
        match handoff.handoff.status {
            InvoiceHandoffStatus::Unknown
                if !reconciled.contains(&handoff.handoff.id) && !handoff.reconciled =>
            {
                return Some(format!(
                    "交接 {} 结果未知，申请已冻结；请先填写证据并对账",
                    handoff.handoff.id
                ));
            }
            InvoiceHandoffStatus::Queued | InvoiceHandoffStatus::Sending => {
                return Some("存在未结束的交接，请先开始或完成当前交接".into());
            }
            InvoiceHandoffStatus::Accepted => {
                let accepted_id = accepted_external_id(handoff);
                let projected = accepted_id
                    .is_some_and(|id| detail.request.request.issued_invoice_ids.contains(&id));
                if !projected {
                    return Some("已受理交接必须先建立外部票并记录开具事件".into());
                }
                if queue {
                    let pending = accepted_id.is_some_and(|id| {
                        detail.external_invoices.iter().any(|invoice| {
                            invoice.id == id && invoice.status == ExternalInvoiceStatus::Pending
                        })
                    });
                    if pending {
                        return Some("已受理交接的外部票仍待开具，请先记录开具事件".into());
                    }
                }
            }
            InvoiceHandoffStatus::Unknown | InvoiceHandoffStatus::Rejected => {}
        }
    }
    None
}

fn refresh_invoice_data(wb: &mut Workbench) {
    let backend = wb.backend.clone();
    wb.invoice_form.loaded = false;
    wb.invoice_form.detail_source = None;
    wb.invoice_form.event_source = None;
    wb.error = None;
    match wb
        .runtime
        .block_on(async move { backend.list_invoice_requests().await })
    {
        Ok(requests) => wb.invoice_form.requests = requests,
        Err(error) => wb.set_error(format!("加载开票申请失败：{error}")),
    }
    let backend = wb.backend.clone();
    match wb
        .runtime
        .block_on(async move { backend.list_external_invoices(None).await })
    {
        Ok(invoices) => wb.invoice_form.external_invoices = invoices,
        Err(error) => wb.set_error(format!("加载外部发票失败：{error}")),
    }
    wb.invoice_form.loaded = true;
}

fn report_error(wb: &mut Workbench, action: &str, error: AppError) {
    match error {
        AppError::Conflict(message) => {
            refresh_invoice_data(wb);
            wb.set_error(format!("{action}版本冲突：{message}；已刷新，请核对后重试"));
        }
        AppError::Storage(message) => {
            wb.set_error(format!(
                "{action}结果未确认（{message}）；请点击原操作按钮重试，系统会复用幂等键"
            ));
        }
        error => wb.set_error(format!("{action}失败：{error}")),
    }
}

fn report_success(wb: &mut Workbench, action: &str) {
    refresh_invoice_data(wb);
    if wb.error.is_none() {
        wb.set_notice(format!("{action}完成"));
    }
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

fn compact_table(headers: &[&str], rows: Vec<Vec<String>>) -> AnyElement {
    let min_width = (headers.len() as f32 * 120.).max(240.);
    let viewport = div().w_full().min_w_0().overflow_x_scrollbar();
    let mut table = div()
        .w_full()
        .min_w(px(min_width))
        .flex()
        .flex_col()
        .border_1()
        .border_color(color(theme::BORDER));
    table = table.child(
        div()
            .flex()
            .flex_row()
            .bg(color(theme::SURFACE_MUTED))
            .children(headers.iter().map(|header| {
                let header = SharedString::from(*header);
                div()
                    .flex_1()
                    .min_w_0()
                    .whitespace_normal()
                    .px_2()
                    .py_1()
                    .text_xs()
                    .text_color(color(theme::TEXT_SECONDARY))
                    .child(header)
            })),
    );
    if rows.is_empty() {
        return viewport
            .child(
                table.child(
                    div()
                        .px_2()
                        .py_1()
                        .text_xs()
                        .text_color(color(theme::TEXT_SECONDARY))
                        .child("暂无记录"),
                ),
            )
            .into_any_element();
    }
    for row in rows {
        table = table.child(
            div()
                .flex()
                .flex_row()
                .border_b_1()
                .border_color(color(theme::BORDER))
                .children(row.into_iter().map(|value| {
                    div()
                        .flex_1()
                        .min_w_0()
                        .whitespace_normal()
                        .px_2()
                        .py_1()
                        .text_sm()
                        .child(value)
                })),
        );
    }
    viewport.child(table).into_any_element()
}

pub fn render(
    app: &mut CablePilotApp,
    window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let wb = app.workbench.as_mut().expect("工作台未初始化");
    wb.invoice_form.ensure(window, cx);
    if !wb.invoice_form.loaded {
        refresh_invoice_data(wb);
    }
    if wb.invoice_form.selected_request.is_none()
        || !wb
            .invoice_form
            .requests
            .iter()
            .any(|state| Some(state.request.id) == wb.invoice_form.selected_request)
    {
        wb.invoice_form.selected_request = wb
            .invoice_form
            .requests
            .first()
            .map(|state| state.request.id);
        wb.invoice_form.detail_source = None;
    }
    if wb.invoice_form.selected_external.is_none()
        || !wb
            .invoice_form
            .external_invoices
            .iter()
            .any(|invoice| Some(invoice.id) == wb.invoice_form.selected_external)
    {
        wb.invoice_form.selected_external = wb
            .invoice_form
            .external_invoices
            .first()
            .map(|invoice| invoice.id);
        wb.invoice_form.event_source = None;
    }
    if let Some(request_id) = wb.invoice_form.selected_request {
        if wb.invoice_form.detail_source != Some(request_id) {
            let backend = wb.backend.clone();
            match wb
                .runtime
                .block_on(async move { backend.get_invoice_request(request_id).await })
            {
                Ok(detail) => {
                    wb.invoice_form.detail = Some(detail);
                    wb.invoice_form.detail_source = Some(request_id);
                }
                Err(error) => wb.set_error(format!("加载开票申请详情失败：{error}")),
            }
        }
        if !wb
            .invoice_form
            .detail
            .as_ref()
            .is_some_and(|detail| detail.request.request.id == request_id)
        {
            wb.invoice_form.detail = None;
        }
        if !wb.invoice_form.detail.as_ref().is_some_and(|detail| {
            detail
                .handoffs
                .iter()
                .any(|handoff| Some(handoff.handoff.id) == wb.invoice_form.selected_handoff)
        }) {
            wb.invoice_form.selected_handoff = wb
                .invoice_form
                .detail
                .as_ref()
                .and_then(|detail| detail.handoffs.first().map(|handoff| handoff.handoff.id));
        }
    }
    if let Some(invoice_id) = wb.invoice_form.selected_external {
        if wb.invoice_form.event_source != Some(invoice_id) {
            let backend = wb.backend.clone();
            match wb
                .runtime
                .block_on(async move { backend.list_external_invoice_events(invoice_id).await })
            {
                Ok(events) => {
                    wb.invoice_form.events = events;
                    wb.invoice_form.event_source = Some(invoice_id);
                }
                Err(error) => wb.set_error(format!("加载外部票事件失败：{error}")),
            }
        }
    }

    let can_write = wb.access.can(permission::FINANCE_MANAGE);
    let request_count = wb.invoice_form.requests.len();
    let external_count = wb.invoice_form.external_invoices.len();
    let mut toolbar = div()
        .w_full()
        .h(px(34.))
        .flex_shrink_0()
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .px_2()
        .border_b_1()
        .border_color(color(theme::BORDER))
        .child(
            div()
                .flex_1()
                .text_xs()
                .text_color(color(theme::TEXT_SECONDARY))
                .child(format!(
                    "申请 {request_count} · 外部票 {external_count} · 写操作需财务管理权限"
                )),
        )
        .child(
            Button::new("invoices-refresh")
                .label("刷新")
                .icon(IconName::RefreshCw)
                .compact()
                .ghost()
                .on_click(cx.listener(|app, _, _, cx| {
                    let wb = app.workbench.as_mut().unwrap();
                    wb.invoice_form.loaded = false;
                    wb.invoice_form.detail_source = None;
                    wb.invoice_form.event_source = None;
                    cx.notify();
                })),
        )
        .child(
            Button::new("invoices-new")
                .label("新建申请")
                .icon(IconName::Plus)
                .compact()
                .primary()
                .disabled(!can_write)
                .on_click(cx.listener(|app, _, _, cx| {
                    let wb = app.workbench.as_mut().unwrap();
                    if !wb.access.can(permission::FINANCE_MANAGE) {
                        wb.set_error("新建开票申请需要财务管理权限");
                        cx.notify();
                        return;
                    }
                    wb.invoice_form.show_create = !wb.invoice_form.show_create;
                    cx.notify();
                })),
        );

    let create_panel = if wb.invoice_form.show_create {
        toolbar = toolbar.child(
            div()
                .text_xs()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("来源金额合计必须等于申请金额"),
        );
        render_create_panel(wb, window, cx)
    } else {
        div().into_any_element()
    };
    let master = render_master(wb, cx);
    let detail = match wb.invoice_form.focus {
        InvoiceFocus::Request => wb
            .invoice_form
            .detail
            .clone()
            .map(|detail| render_request_detail(wb, &detail, window, cx))
            .unwrap_or_else(|| {
                div()
                    .p_2()
                    .text_color(color(theme::TEXT_SECONDARY))
                    .child("选择左侧申请查看明细。")
                    .into_any_element()
            }),
        InvoiceFocus::External => wb
            .invoice_form
            .selected_external
            .and_then(|id| {
                wb.invoice_form
                    .external_invoices
                    .iter()
                    .find(|invoice| invoice.id == id)
                    .cloned()
            })
            .map(|invoice| render_external_detail(wb, &invoice, window, cx))
            .unwrap_or_else(|| {
                div()
                    .p_2()
                    .text_color(color(theme::TEXT_SECONDARY))
                    .child("选择左侧外部票查看事件。")
                    .into_any_element()
            }),
    };

    div()
        .size_full()
        .min_w_0()
        .flex()
        .flex_col()
        .bg(color(theme::SURFACE))
        .child(toolbar)
        .child(create_panel)
        .child(
            div()
                .w_full()
                .min_w_0()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_row()
                .child(master)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_y_scrollbar()
                        .child(detail),
                ),
        )
        .into_any_element()
}

fn render_master(wb: &mut Workbench, cx: &mut Context<CablePilotApp>) -> AnyElement {
    let filter = wb.invoice_form.filter.clone().unwrap();
    let query = filter.read(cx).value().to_lowercase();
    let mut requests = div().flex().flex_col().gap_0p5();
    let mut request_count = 0;
    for state in &wb.invoice_form.requests {
        let request = &state.request;
        if !query.is_empty()
            && !format!(
                "{} {} {} {}",
                request.document_no,
                request_status_label(request.status),
                kind_label(request.kind),
                request.id
            )
            .to_lowercase()
            .contains(&query)
        {
            continue;
        }
        request_count += 1;
        let id = request.id;
        requests = requests.child(picker_row(
            SharedString::from(format!("invoice-request-{id}")),
            request.document_no.clone(),
            format!(
                "{} · {} {} · v{}",
                request_status_label(request.status),
                request.amount,
                request.currency,
                request.version
            ),
            wb.invoice_form.focus == InvoiceFocus::Request
                && wb.invoice_form.selected_request == Some(id),
            cx,
            move |app, cx| {
                let wb = app.workbench.as_mut().unwrap();
                wb.invoice_form.focus = InvoiceFocus::Request;
                wb.invoice_form.selected_request = Some(id);
                wb.invoice_form.selected_handoff = None;
                cx.notify();
            },
        ));
    }
    if request_count == 0 {
        requests = requests.child(
            div()
                .px_2()
                .py_1()
                .text_xs()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("暂无符合条件的申请"),
        );
    }

    let mut externals = div().flex().flex_col().gap_0p5();
    let mut external_count = 0;
    for invoice in &wb.invoice_form.external_invoices {
        if !query.is_empty()
            && !format!(
                "{} {} {} {}",
                invoice.invoice_no,
                invoice.provider,
                external_status_label(invoice.status),
                invoice.id
            )
            .to_lowercase()
            .contains(&query)
        {
            continue;
        }
        external_count += 1;
        let id = invoice.id;
        let request_id = invoice.request_id;
        externals = externals.child(picker_row(
            SharedString::from(format!("external-invoice-{id}")),
            invoice.invoice_no.clone(),
            format!(
                "{} · {} {} · {}",
                invoice.provider,
                invoice.amount,
                invoice.currency,
                external_status_label(invoice.status)
            ),
            wb.invoice_form.focus == InvoiceFocus::External
                && wb.invoice_form.selected_external == Some(id),
            cx,
            move |app, cx| {
                let wb = app.workbench.as_mut().unwrap();
                wb.invoice_form.focus = InvoiceFocus::External;
                wb.invoice_form.selected_external = Some(id);
                wb.invoice_form.selected_request = Some(request_id);
                wb.invoice_form.detail_source = None;
                cx.notify();
            },
        ));
    }
    if external_count == 0 {
        externals = externals.child(
            div()
                .px_2()
                .py_1()
                .text_xs()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("暂无符合条件的外部票"),
        );
    }

    div()
        .w(px(390.))
        .max_w(relative(0.40))
        .min_w(px(240.))
        .flex_shrink(1.)
        .flex()
        .flex_col()
        .border_r_1()
        .border_color(color(theme::BORDER))
        .child(
            div()
                .w_full()
                .min_w_0()
                .p_1()
                .border_b_1()
                .border_color(color(theme::BORDER))
                .child(
                    Input::new(&filter)
                        .w_full()
                        .h(px(26.))
                        .text_sm()
                        .cleanable(true)
                        .aria_label("筛选开票申请和外部票"),
                ),
        )
        .child(
            div()
                .w_full()
                .min_w_0()
                .flex_1()
                .min_h_0()
                .overflow_scrollbar()
                .child(section_title("开票申请"))
                .child(requests)
                .child(div().h(px(4.)))
                .child(section_title("外部发票"))
                .child(externals),
        )
        .into_any_element()
}

fn render_create_panel(
    wb: &mut Workbench,
    _window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let can_write = wb.access.can(permission::FINANCE_MANAGE);
    let document_no = wb.invoice_form.document_no.clone().unwrap();
    let source_document_id = wb.invoice_form.source_document_id.clone().unwrap();
    let source_amount = wb.invoice_form.source_amount.clone().unwrap();
    let amount = wb.invoice_form.amount.clone().unwrap();
    let currency = wb.invoice_form.currency.clone().unwrap();
    let original_invoice_id = wb.invoice_form.original_invoice_id.clone().unwrap();
    let retry = wb.invoice_form.pending_create.has_request();
    let request_kind = wb.invoice_form.request_kind;
    let source_type = wb.invoice_form.source_type;

    let mut source_picker = div()
        .flex()
        .flex_col()
        .gap_0p5()
        .max_h(px(180.))
        .overflow_y_scrollbar();
    let mut source_order_count = 0;
    if source_type == InvoiceRequestSourceType::SalesOrder
        && request_kind == InvoiceRequestKind::Normal
    {
        for (order, lines) in &wb.sales_orders {
            if !eligible_sales_order(order, lines) {
                continue;
            }
            source_order_count += 1;
            let id = order.id;
            let total = sales_order_total(lines);
            source_picker = source_picker.child(picker_row(
                SharedString::from(format!("invoice-source-order-{id}")),
                order.document_no.clone(),
                format!(
                    "{} {} · {} 行",
                    total,
                    currency.read(cx).value(),
                    lines.len()
                ),
                wb.invoice_form.selected_sales_order == Some(id),
                cx,
                move |app, cx| {
                    let wb = app.workbench.as_mut().unwrap();
                    wb.invoice_form.selected_sales_order = Some(id);
                    wb.invoice_form.pending_create.clear();
                    cx.notify();
                },
            ));
        }
        if source_order_count == 0 {
            source_picker = source_picker.child(
                div()
                    .text_xs()
                    .text_color(color(theme::TEXT_SECONDARY))
                    .child("没有已确认且审批通过的销售订单"),
            );
        }
    } else {
        source_picker =
            source_picker.child(responsive_field("来源单据 ID", &source_document_id, 310.));
    }

    let mut root = div()
        .w_full()
        .min_w_0()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .gap_2()
        .p_2()
        .border_b_1()
        .border_color(color(theme::BORDER))
        .bg(color(theme::SURFACE_MUTED))
        .child(section_title("新建开票申请"))
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .w_full()
                .min_w_0()
                .items_center()
                .gap_2()
                .child(
                    Button::new("invoice-kind-normal")
                        .label("正向票")
                        .compact()
                        .when(request_kind == InvoiceRequestKind::Normal, |button| {
                            button.primary()
                        })
                        .on_click(cx.listener(|app, _, _, cx| {
                            let wb = app.workbench.as_mut().unwrap();
                            wb.invoice_form.request_kind = InvoiceRequestKind::Normal;
                            wb.invoice_form.pending_create.clear();
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("invoice-kind-credit")
                        .label("红冲票")
                        .compact()
                        .when(request_kind == InvoiceRequestKind::Credit, |button| {
                            button.primary()
                        })
                        .on_click(cx.listener(|app, _, _, cx| {
                            let wb = app.workbench.as_mut().unwrap();
                            wb.invoice_form.request_kind = InvoiceRequestKind::Credit;
                            wb.invoice_form.source_type = InvoiceRequestSourceType::ExternalInvoice;
                            wb.invoice_form.pending_create.clear();
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("invoice-source-type")
                        .label(format!("来源类型：{}", source_type_label(source_type)))
                        .compact()
                        .on_click(cx.listener(|app, _, _, cx| {
                            let wb = app.workbench.as_mut().unwrap();
                            if wb.invoice_form.request_kind == InvoiceRequestKind::Normal {
                                wb.invoice_form.source_type =
                                    next_source_type(wb.invoice_form.source_type);
                                wb.invoice_form.selected_sales_order = None;
                                wb.invoice_form.pending_create.clear();
                            }
                            cx.notify();
                        })),
                ),
        )
        .child(source_picker)
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .w_full()
                .min_w_0()
                .items_center()
                .gap_3()
                .child(responsive_field("申请单号", &document_no, 160.))
                .child(responsive_field("来源金额", &source_amount, 110.))
                .child(responsive_field("申请金额", &amount, 110.))
                .child(responsive_field("币种", &currency, 70.))
                .when(request_kind == InvoiceRequestKind::Credit, |this| {
                    this.child(responsive_field("红冲原票 ID", &original_invoice_id, 290.))
                })
                .child(
                    Button::new("invoice-create")
                        .label(if retry {
                            "重试原创建请求"
                        } else {
                            "创建申请"
                        })
                        .compact()
                        .primary()
                        .disabled(!can_write)
                        .on_click(cx.listener(|app, _, _, cx| {
                            create_request(app, cx);
                        })),
                ),
        );
    if request_kind == InvoiceRequestKind::Credit {
        root = root.child(
            div()
                .text_xs()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("红冲票只能以已开具的原外部票为唯一来源，来源 ID 自动使用红冲原票 ID。"),
        );
    }
    root.into_any_element()
}

fn render_request_detail(
    wb: &mut Workbench,
    detail: &InvoiceRequestDetail,
    _window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let can_write = wb.access.can(permission::FINANCE_MANAGE);
    let request = &detail.request.request;
    let request_id = request.id;
    let version = request.version;
    let status = request.status;
    let block = request_block_reason(detail, &wb.invoice_form.reconciled_handoffs, false);
    let queue_block = request_block_reason(detail, &wb.invoice_form.reconciled_handoffs, true);
    let reason = wb.invoice_form.reason.clone().unwrap();
    let provider = wb.invoice_form.provider.clone().unwrap();
    let handoff_amount = wb.invoice_form.handoff_amount.clone().unwrap();

    let mut root = div().w_full().min_w_0().flex().flex_col().gap_2().p_2();
    root = root.child(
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
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_baseline()
                    .gap_2()
                    .child(
                        div()
                            .min_w_0()
                            .whitespace_normal()
                            .child(section_title(request.document_no.clone())),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(color(theme::ACCENT))
                            .child(request_status_label(status)),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .whitespace_normal()
                            .text_xs()
                            .text_color(color(theme::TEXT_SECONDARY))
                            .child(format!(
                                "{} · {} {} · 已开 {} · v{}",
                                kind_label(request.kind),
                                request.amount,
                                request.currency,
                                request.issued_amount,
                                version
                            )),
                    ),
            )
            .when(status == InvoiceRequestStatus::Draft, |this| {
                this.child(
                    Button::new(format!("invoice-submit-{request_id}"))
                        .label(if wb.invoice_form.pending_submit.has_request() {
                            "重试原提交请求"
                        } else {
                            "提交"
                        })
                        .compact()
                        .primary()
                        .disabled(!can_write)
                        .on_click(cx.listener(move |app, _, _, cx| {
                            submit_request(app, request_id, version, cx)
                        })),
                )
            })
            .when(status == InvoiceRequestStatus::Submitted, |this| {
                this.child(
                    Button::new(format!("invoice-approve-{request_id}"))
                        .label(if wb.invoice_form.pending_approve.has_request() {
                            "重试原审批请求"
                        } else {
                            "审批"
                        })
                        .compact()
                        .primary()
                        .disabled(!can_write)
                        .on_click(cx.listener(move |app, _, _, cx| {
                            approve_request(app, request_id, version, cx)
                        })),
                )
                .child(
                    Button::new(format!("invoice-reject-{request_id}"))
                        .label("驳回")
                        .compact()
                        .disabled(!can_write)
                        .on_click(cx.listener(move |app, _, _, cx| {
                            reject_request(app, request_id, version, cx)
                        })),
                )
            })
            .when(!status.is_terminal(), |this| {
                this.child(
                    Button::new(format!("invoice-cancel-{request_id}"))
                        .label(if wb.invoice_form.pending_cancel.has_request() {
                            "重试原取消请求"
                        } else {
                            "取消"
                        })
                        .compact()
                        .disabled(!can_write || block.is_some())
                        .on_click(cx.listener(move |app, _, _, cx| {
                            cancel_request(app, request_id, version, cx)
                        })),
                )
            }),
    );
    if let Some(reason) = block {
        root = root.child(
            div()
                .min_w_0()
                .text_xs()
                .text_color(color(theme::WARNING))
                .whitespace_normal()
                .child(reason),
        );
    } else if detail.handoffs.iter().any(|handoff| {
        handoff.handoff.status == InvoiceHandoffStatus::Unknown
            && (wb
                .invoice_form
                .reconciled_handoffs
                .contains(&handoff.handoff.id)
                || handoff.reconciled)
    }) {
        root = root.child(
            div()
                .min_w_0()
                .text_xs()
                .text_color(color(theme::ACCENT))
                .whitespace_normal()
                .child("未知交接已对账为供应商未建票，可取消或继续开票；历史结果不会被改写。"),
        );
    }

    let source_rows = detail
        .request
        .sources
        .iter()
        .map(|source| {
            vec![
                source_type_label(source.source_type).into(),
                source.source_document_id.to_string(),
                source.amount.to_string(),
                source.currency.clone(),
            ]
        })
        .collect();
    root = root.child(compact_table(
        &["来源类型", "来源单据", "承诺金额", "币种"],
        source_rows,
    ));
    if let Some(decision) = request.decision_reason.as_ref() {
        root = root.child(
            div()
                .text_xs()
                .text_color(color(theme::TEXT_SECONDARY))
                .child(format!("审批说明：{decision}")),
        );
    }
    if let Some(cancellation) = request.cancellation_reason.as_ref() {
        root = root.child(
            div()
                .text_xs()
                .text_color(color(theme::TEXT_SECONDARY))
                .child(format!("取消原因：{cancellation}")),
        );
    }

    root = root.child(section_title("供应商交接"));
    let handoff_rows = detail
        .handoffs
        .iter()
        .map(|state| {
            vec![
                state.handoff.provider.clone(),
                format!("{} {}", state.handoff.amount, state.handoff.currency),
                handoff_status_label(state.handoff.status).into(),
                state.handoff.attempts.len().to_string(),
                format!("v{}", state.handoff.version),
            ]
        })
        .collect();
    root = root.child(compact_table(
        &["供应商", "交接金额", "状态", "尝试", "版本"],
        handoff_rows,
    ));
    let mut handoff_picker = div().flex().flex_row().flex_wrap().gap_1();
    for state in &detail.handoffs {
        let id = state.handoff.id;
        handoff_picker = handoff_picker.child(picker_row(
            SharedString::from(format!("invoice-handoff-select-{id}")),
            format!(
                "{} / {}",
                state.handoff.provider,
                handoff_status_label(state.handoff.status)
            ),
            state.handoff.id.to_string(),
            wb.invoice_form.selected_handoff == Some(id),
            cx,
            move |app, cx| {
                let wb = app.workbench.as_mut().unwrap();
                wb.invoice_form.selected_handoff = Some(id);
                wb.invoice_form.pending_complete.clear();
                wb.invoice_form.pending_start.clear();
                wb.invoice_form.pending_reconcile.clear();
                wb.invoice_form.pending_external.clear();
                cx.notify();
            },
        ));
    }
    root = root.child(handoff_picker);
    if let Some(handoff) = detail
        .handoffs
        .iter()
        .find(|state| Some(state.handoff.id) == wb.invoice_form.selected_handoff)
    {
        root = root.child(render_handoff_actions(wb, detail, handoff, cx));
    }

    if matches!(
        status,
        InvoiceRequestStatus::Approved
            | InvoiceRequestStatus::HandoffPending
            | InvoiceRequestStatus::PartiallyIssued
    ) {
        root = root.child(section_title("排队新交接"));
        root = root.child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .w_full()
                .min_w_0()
                .items_center()
                .gap_3()
                .child(responsive_field("供应商", &provider, 170.))
                .child(responsive_field("交接金额", &handoff_amount, 120.))
                .child(
                    Button::new(format!("invoice-queue-{request_id}"))
                        .label(if wb.invoice_form.pending_queue.has_request() {
                            "重试原排队请求"
                        } else {
                            "排队交接"
                        })
                        .compact()
                        .primary()
                        .disabled(!can_write || queue_block.is_some())
                        .on_click(cx.listener(move |app, _, _, cx| {
                            queue_handoff(app, request_id, version, cx)
                        })),
                ),
        );
        if let Some(reason) = queue_block {
            root = root.child(
                div()
                    .text_xs()
                    .text_color(color(theme::WARNING))
                    .whitespace_normal()
                    .child(reason),
            );
        }
    }
    if matches!(
        status,
        InvoiceRequestStatus::Submitted | InvoiceRequestStatus::Draft
    ) || !status.is_terminal()
    {
        root = root.child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_3()
                .child(responsive_field("驳回/取消原因", &reason, 330.)),
        );
    }
    root.into_any_element()
}

fn render_handoff_actions(
    wb: &mut Workbench,
    detail: &InvoiceRequestDetail,
    state: &InvoiceHandoffState,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let can_write = wb.access.can(permission::FINANCE_MANAGE);
    let handoff = &state.handoff;
    let handoff_id = handoff.id;
    let version = handoff.version;
    let mut root = div().w_full().min_w_0().flex().flex_col().gap_2().p_1();
    let attempt_rows = state
        .attempts
        .iter()
        .map(|attempt| {
            vec![
                attempt.attempt_no.to_string(),
                attempt.id.to_string(),
                attempt.status.as_code().into(),
                attempt
                    .provider_reference
                    .clone()
                    .unwrap_or_else(|| "—".into()),
                attempt
                    .external_invoice_id
                    .map(|id| id.to_string())
                    .unwrap_or_else(|| "—".into()),
                attempt.failure_code.clone().unwrap_or_else(|| "—".into()),
            ]
        })
        .collect();
    root = root.child(compact_table(
        &["次", "尝试 ID", "结果", "受理号", "外部票 ID", "失败码"],
        attempt_rows,
    ));
    root = root.child(
        Button::new(format!("invoice-handoff-start-{handoff_id}"))
            .label(if wb.invoice_form.pending_start.has_request() {
                "重试原开始请求"
            } else {
                "开始发送"
            })
            .compact()
            .primary()
            .disabled(!can_write || handoff.status != InvoiceHandoffStatus::Queued)
            .on_click(
                cx.listener(move |app, _, _, cx| start_handoff(app, handoff_id, version, cx)),
            ),
    );
    if handoff.status == InvoiceHandoffStatus::Sending {
        let provider_reference = wb.invoice_form.provider_reference.clone().unwrap();
        let external_id = wb.invoice_form.handoff_external_id.clone().unwrap();
        let failure_code = wb.invoice_form.failure_code.clone().unwrap();
        root = root
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap_1()
                    .child(
                        Button::new("invoice-outcome-accepted")
                            .label("受理")
                            .compact()
                            .when(
                                wb.invoice_form.handoff_outcome == InvoiceHandoffOutcome::Accepted,
                                |b| b.primary(),
                            )
                            .on_click(cx.listener(|app, _, _, cx| {
                                app.workbench.as_mut().unwrap().invoice_form.handoff_outcome =
                                    InvoiceHandoffOutcome::Accepted;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("invoice-outcome-rejected")
                            .label("拒绝")
                            .compact()
                            .when(
                                wb.invoice_form.handoff_outcome == InvoiceHandoffOutcome::Rejected,
                                |b| b.primary(),
                            )
                            .on_click(cx.listener(|app, _, _, cx| {
                                app.workbench.as_mut().unwrap().invoice_form.handoff_outcome =
                                    InvoiceHandoffOutcome::Rejected;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("invoice-outcome-unknown")
                            .label("结果未知")
                            .compact()
                            .when(
                                wb.invoice_form.handoff_outcome == InvoiceHandoffOutcome::Unknown,
                                |b| b.primary(),
                            )
                            .on_click(cx.listener(|app, _, _, cx| {
                                app.workbench.as_mut().unwrap().invoice_form.handoff_outcome =
                                    InvoiceHandoffOutcome::Unknown;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap_3()
                    .child(responsive_field("供应商受理号", &provider_reference, 170.))
                    .child(responsive_field("外部票 ID", &external_id, 290.))
                    .child(responsive_field("失败码", &failure_code, 130.))
                    .child(
                        Button::new(format!("invoice-handoff-complete-{handoff_id}"))
                            .label(if wb.invoice_form.pending_complete.has_request() {
                                "重试原完成请求"
                            } else {
                                "完成本次尝试"
                            })
                            .compact()
                            .primary()
                            .disabled(!can_write)
                            .on_click(cx.listener(move |app, _, _, cx| {
                                complete_handoff(app, handoff_id, version, cx)
                            })),
                    ),
            );
        if let Some(attempt_id) = handoff.current_attempt_id {
            root = root.child(
                div()
                    .min_w_0()
                    .text_xs()
                    .text_color(color(theme::TEXT_SECONDARY))
                    .whitespace_normal()
                    .child(format!("当前尝试：{attempt_id}")),
            );
        }
    }
    if handoff.status == InvoiceHandoffStatus::Unknown {
        let reconciled = wb.invoice_form.reconciled_handoffs.contains(&handoff_id)
            || detail
                .handoffs
                .iter()
                .any(|state| state.handoff.id == handoff_id && state.reconciled);
        let evidence = wb.invoice_form.evidence.clone().unwrap();
        root = root.child(
            div()
                .w_full()
                .min_w_0()
                .text_xs()
                .text_color(if reconciled {
                    color(theme::ACCENT)
                } else {
                    color(theme::WARNING)
                })
                .whitespace_normal()
                .child(if reconciled {
                    "已对账为供应商未建票；未知历史保留，现可取消或重新排队。"
                } else {
                    "结果未知：不能取消或重试。请先核实供应商未建票，填写证据并执行对账。"
                }),
        );
        root = root.child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_3()
                .child(responsive_field("对账证据", &evidence, 430.))
                .child(
                    Button::new(format!("invoice-handoff-reconcile-{handoff_id}"))
                        .label(if wb.invoice_form.pending_reconcile.has_request() {
                            "重试原对账请求"
                        } else {
                            "确认未建票并对账"
                        })
                        .compact()
                        .primary()
                        .disabled(!can_write)
                        .on_click(cx.listener(move |app, _, _, cx| {
                            reconcile_handoff(app, handoff_id, version, cx)
                        })),
                ),
        );
    }
    if handoff.status == InvoiceHandoffStatus::Accepted
        && !detail
            .external_invoices
            .iter()
            .any(|invoice| invoice.handoff_id == handoff_id)
    {
        let external_id = wb.invoice_form.external_invoice_id.clone().unwrap();
        let invoice_no = wb.invoice_form.invoice_no.clone().unwrap();
        let accepted = accepted_external_id(state);
        root = root.child(section_title("登记已受理外部票"));
        if let Some(id) = accepted {
            root = root.child(
                div()
                    .min_w_0()
                    .text_xs()
                    .text_color(color(theme::TEXT_SECONDARY))
                    .whitespace_normal()
                    .child(format!("受理结果外部票 ID：{id}")),
            );
        }
        root = root.child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .w_full()
                .min_w_0()
                .items_center()
                .gap_3()
                .child(responsive_field("外部票 ID", &external_id, 290.))
                .child(responsive_field("供应商发票号", &invoice_no, 170.))
                .child(
                    Button::new(format!("invoice-external-create-{handoff_id}"))
                        .label(if wb.invoice_form.pending_external.has_request() {
                            "重试原登记请求"
                        } else {
                            "登记外部票"
                        })
                        .compact()
                        .primary()
                        .disabled(!can_write)
                        .on_click(cx.listener(move |app, _, _, cx| {
                            create_external_invoice(app, handoff_id, version, cx)
                        })),
                ),
        );
    }
    root.into_any_element()
}

fn render_external_detail(
    wb: &mut Workbench,
    invoice: &ExternalInvoice,
    _window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let can_write = wb.access.can(permission::FINANCE_MANAGE);
    let invoice_id = invoice.id;
    let request_id = invoice.request_id;
    let event_id = wb.invoice_form.event_id.clone().unwrap();
    let event_sequence = wb.invoice_form.event_sequence.clone().unwrap();
    let event_amount = wb.invoice_form.event_amount.clone().unwrap();
    let event_currency = wb.invoice_form.event_currency.clone().unwrap();
    let event_occurred_at = wb.invoice_form.event_occurred_at.clone().unwrap();
    let mut root = div().w_full().min_w_0().flex().flex_col().gap_2().p_2();
    root = root.child(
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
                    .child(section_title(invoice.invoice_no.clone())),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(color(theme::ACCENT))
                    .child(external_status_label(invoice.status)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .whitespace_normal()
                    .text_xs()
                    .text_color(color(theme::TEXT_SECONDARY))
                    .child(format!(
                        "{} · {} {} · 已红冲 {} · 序号 {} · v{}",
                        invoice.provider,
                        invoice.amount,
                        invoice.currency,
                        invoice.red_invoiced_amount,
                        invoice.last_sequence,
                        invoice.version
                    )),
            )
            .child(
                Button::new(format!("invoice-open-request-{request_id}"))
                    .label("查看申请")
                    .compact()
                    .ghost()
                    .on_click(cx.listener(move |app, _, _, cx| {
                        let wb = app.workbench.as_mut().unwrap();
                        wb.invoice_form.focus = InvoiceFocus::Request;
                        wb.invoice_form.selected_request = Some(request_id);
                        wb.invoice_form.detail_source = None;
                        cx.notify();
                    })),
            ),
    );
    let rows = wb
        .invoice_form
        .events
        .iter()
        .map(|event| {
            vec![
                event.sequence.to_string(),
                event.event_id.clone(),
                event_kind_label(event.kind).into(),
                format!("{} {}", event.amount, event.currency),
                event.occurred_at.to_string(),
            ]
        })
        .collect();
    root = root.child(compact_table(
        &["序号", "事件 ID", "类型", "金额", "发生时间"],
        rows,
    ));
    root = root.child(section_title("追加供应商事件"));
    root = root.child(
        div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap_1()
            .child(
                Button::new("invoice-event-issued")
                    .label("开具")
                    .compact()
                    .when(
                        wb.invoice_form.event_kind == ExternalInvoiceEventKind::Issued,
                        |b| b.primary(),
                    )
                    .on_click(cx.listener(|app, _, _, cx| {
                        app.workbench.as_mut().unwrap().invoice_form.event_kind =
                            ExternalInvoiceEventKind::Issued;
                        cx.notify();
                    })),
            )
            .child(
                Button::new("invoice-event-voided")
                    .label("作废")
                    .compact()
                    .when(
                        wb.invoice_form.event_kind == ExternalInvoiceEventKind::Voided,
                        |b| b.primary(),
                    )
                    .on_click(cx.listener(|app, _, _, cx| {
                        app.workbench.as_mut().unwrap().invoice_form.event_kind =
                            ExternalInvoiceEventKind::Voided;
                        cx.notify();
                    })),
            )
            .child(
                Button::new("invoice-event-red")
                    .label("红冲")
                    .compact()
                    .when(
                        wb.invoice_form.event_kind == ExternalInvoiceEventKind::RedInvoiced,
                        |b| b.primary(),
                    )
                    .on_click(cx.listener(|app, _, _, cx| {
                        app.workbench.as_mut().unwrap().invoice_form.event_kind =
                            ExternalInvoiceEventKind::RedInvoiced;
                        cx.notify();
                    })),
            ),
    );
    root = root.child(
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .w_full()
            .min_w_0()
            .items_center()
            .gap_3()
            .child(responsive_field("事件 ID", &event_id, 180.))
            .child(responsive_field("序号", &event_sequence, 65.))
            .child(responsive_field("事件金额", &event_amount, 110.))
            .child(responsive_field("币种", &event_currency, 70.))
            .child(responsive_field("发生时间", &event_occurred_at, 220.))
            .child(
                Button::new(format!("invoice-event-record-{invoice_id}"))
                    .label(if wb.invoice_form.pending_event.has_request() {
                        "重试原事件请求"
                    } else {
                        "追加事件"
                    })
                    .compact()
                    .primary()
                    .disabled(!can_write)
                    .on_click(cx.listener(move |app, _, _, cx| record_event(app, invoice_id, cx))),
            ),
    );
    root = root.child(
        div()
            .min_w_0()
            .text_xs()
            .text_color(color(theme::TEXT_SECONDARY))
            .whitespace_normal()
            .child(format!(
                "下一事件序号必须为 {}；同一供应商事件 ID 内容一致时返回去重结果。",
                invoice.last_sequence + 1
            )),
    );
    root.into_any_element()
}

fn create_request(app: &mut CablePilotApp, cx: &mut Context<CablePilotApp>) {
    let wb = app.workbench.as_mut().unwrap();
    if !wb.access.can(permission::FINANCE_MANAGE) {
        wb.set_error("创建开票申请需要财务管理权限");
        cx.notify();
        return;
    }
    let request = if let Some(saved) = wb.invoice_form.pending_create.request() {
        saved
    } else {
        let document_no = text_of(&wb.invoice_form.document_no, cx);
        let currency = text_of(&wb.invoice_form.currency, cx).trim().to_uppercase();
        let source_amount_text = text_of(&wb.invoice_form.source_amount, cx);
        let Some(source_amount) = parse_money(wb, source_amount_text, "来源金额") else {
            cx.notify();
            return;
        };
        let amount_text = text_of(&wb.invoice_form.amount, cx);
        let Some(amount) = parse_money(wb, amount_text, "申请金额") else {
            cx.notify();
            return;
        };
        let kind = wb.invoice_form.request_kind;
        let (source_type, source_document_id, original_invoice_id) = match kind {
            InvoiceRequestKind::Normal => {
                let source_type = wb.invoice_form.source_type;
                let source_document_id = if source_type == InvoiceRequestSourceType::SalesOrder {
                    let Some(order_id) = wb.invoice_form.selected_sales_order else {
                        wb.set_error("请选择已确认且审批通过的销售订单");
                        cx.notify();
                        return;
                    };
                    let Some((order, lines)) = wb
                        .sales_orders
                        .iter()
                        .find(|(order, _)| order.id == order_id)
                    else {
                        wb.set_error("所选销售订单已不可用，请刷新");
                        cx.notify();
                        return;
                    };
                    if !eligible_sales_order(order, lines) {
                        wb.set_error("所选销售订单状态或审批不符合开票来源要求");
                        cx.notify();
                        return;
                    }
                    if sales_order_total(lines) != source_amount {
                        wb.set_error("销售订单来源金额必须等于订单行金额合计");
                        cx.notify();
                        return;
                    }
                    order.id
                } else {
                    let source_document_text = text_of(&wb.invoice_form.source_document_id, cx);
                    let Some(id) = parse_uuid(wb, source_document_text, "来源单据 ID") else {
                        cx.notify();
                        return;
                    };
                    id
                };
                (source_type, source_document_id, None)
            }
            InvoiceRequestKind::Credit => {
                let original_invoice_text = text_of(&wb.invoice_form.original_invoice_id, cx);
                let Some(original_id) = parse_uuid(wb, original_invoice_text, "红冲原票 ID")
                else {
                    cx.notify();
                    return;
                };
                (
                    InvoiceRequestSourceType::ExternalInvoice,
                    original_id,
                    Some(original_id),
                )
            }
        };
        if document_no.trim().is_empty() || currency.is_empty() {
            wb.set_error("申请单号和币种不能为空");
            cx.notify();
            return;
        }
        wb.invoice_form
            .pending_create
            .prepare(CreateInvoiceRequestInput {
                document_no: document_no.trim().into(),
                kind,
                sources: vec![CreateInvoiceRequestSourceInput {
                    source_type,
                    source_document_id,
                    amount: source_amount,
                    currency: currency.clone(),
                }],
                amount,
                currency,
                original_invoice_id,
                idempotency_key: String::new(),
            })
    };
    let backend = wb.backend.clone();
    let result = wb
        .runtime
        .block_on(async move { backend.create_invoice_request(request).await });
    match result {
        Ok(state) => {
            wb.invoice_form.pending_create.clear();
            wb.invoice_form.selected_request = Some(state.request.id);
            wb.invoice_form.focus = InvoiceFocus::Request;
            wb.invoice_form.show_create = false;
            report_success(wb, "创建开票申请");
        }
        Err(error) => {
            if !matches!(error, AppError::Storage(_)) {
                wb.invoice_form.pending_create.clear();
            }
            report_error(wb, "创建开票申请", error);
        }
    }
    cx.notify();
}

fn saved_or_prepare<T: crate::backend::RetryableRequest>(
    pending: &mut PendingWrite<T>,
    request: T,
) -> T {
    if let Some(saved) = pending.request() {
        saved
    } else {
        pending.prepare(request)
    }
}

fn submit_request(
    app: &mut CablePilotApp,
    request_id: DocumentId,
    version: i64,
    cx: &mut Context<CablePilotApp>,
) {
    let wb = app.workbench.as_mut().unwrap();
    let request = saved_or_prepare(
        &mut wb.invoice_form.pending_submit,
        InvoiceRequestActionInput {
            request_id,
            expected_version: version,
            idempotency_key: String::new(),
        },
    );
    let backend = wb.backend.clone();
    let result = wb
        .runtime
        .block_on(async move { backend.submit_invoice_request(request).await });
    match result {
        Ok(_) => {
            wb.invoice_form.pending_submit.clear();
            report_success(wb, "提交开票申请");
        }
        Err(error) => {
            if !matches!(error, AppError::Storage(_)) {
                wb.invoice_form.pending_submit.clear();
            }
            report_error(wb, "提交开票申请", error);
        }
    }
    cx.notify();
}

fn approve_request(
    app: &mut CablePilotApp,
    request_id: DocumentId,
    version: i64,
    cx: &mut Context<CablePilotApp>,
) {
    let wb = app.workbench.as_mut().unwrap();
    let request = saved_or_prepare(
        &mut wb.invoice_form.pending_approve,
        InvoiceRequestActionInput {
            request_id,
            expected_version: version,
            idempotency_key: String::new(),
        },
    );
    let backend = wb.backend.clone();
    let result = wb
        .runtime
        .block_on(async move { backend.approve_invoice_request(request).await });
    match result {
        Ok(_) => {
            wb.invoice_form.pending_approve.clear();
            report_success(wb, "审批开票申请");
        }
        Err(error) => {
            if !matches!(error, AppError::Storage(_)) {
                wb.invoice_form.pending_approve.clear();
            }
            report_error(wb, "审批开票申请", error);
        }
    }
    cx.notify();
}

fn reason_request(
    app: &mut CablePilotApp,
    request_id: DocumentId,
    version: i64,
    reject: bool,
    cx: &mut Context<CablePilotApp>,
) {
    let wb = app.workbench.as_mut().unwrap();
    let action = if reject {
        "驳回开票申请"
    } else {
        "取消开票申请"
    };
    let saved = if reject {
        wb.invoice_form.pending_reject.request()
    } else {
        wb.invoice_form.pending_cancel.request()
    };
    let request = if let Some(saved) = saved {
        saved
    } else {
        let reason = text_of(&wb.invoice_form.reason, cx);
        if reason.trim().is_empty() {
            wb.set_error("请填写驳回或取消原因");
            cx.notify();
            return;
        }
        if !reject {
            let Some(detail) = wb.invoice_form.detail.as_ref() else {
                wb.set_error("申请详情已变化，请刷新");
                cx.notify();
                return;
            };
            if request_block_reason(detail, &wb.invoice_form.reconciled_handoffs, false).is_some() {
                wb.set_error("当前交接状态不允许取消；未知结果请先对账");
                cx.notify();
                return;
            }
        }
        let input = InvoiceRequestReasonInput {
            request_id,
            expected_version: version,
            reason: reason.trim().into(),
            idempotency_key: String::new(),
        };
        if reject {
            saved_or_prepare(&mut wb.invoice_form.pending_reject, input)
        } else {
            saved_or_prepare(&mut wb.invoice_form.pending_cancel, input)
        }
    };
    let backend = wb.backend.clone();
    let result = if reject {
        wb.runtime
            .block_on(async move { backend.reject_invoice_request(request).await })
    } else {
        wb.runtime
            .block_on(async move { backend.cancel_invoice_request(request).await })
    };
    match result {
        Ok(_) => {
            if reject {
                wb.invoice_form.pending_reject.clear();
            } else {
                wb.invoice_form.pending_cancel.clear();
            }
            report_success(wb, action);
        }
        Err(error) => {
            if !matches!(error, AppError::Storage(_)) {
                if reject {
                    wb.invoice_form.pending_reject.clear();
                } else {
                    wb.invoice_form.pending_cancel.clear();
                }
            }
            report_error(wb, action, error);
        }
    }
    cx.notify();
}

fn reject_request(
    app: &mut CablePilotApp,
    request_id: DocumentId,
    version: i64,
    cx: &mut Context<CablePilotApp>,
) {
    reason_request(app, request_id, version, true, cx);
}

fn cancel_request(
    app: &mut CablePilotApp,
    request_id: DocumentId,
    version: i64,
    cx: &mut Context<CablePilotApp>,
) {
    reason_request(app, request_id, version, false, cx);
}

fn queue_handoff(
    app: &mut CablePilotApp,
    request_id: DocumentId,
    version: i64,
    cx: &mut Context<CablePilotApp>,
) {
    let wb = app.workbench.as_mut().unwrap();
    let request = if let Some(saved) = wb.invoice_form.pending_queue.request() {
        saved
    } else {
        if let Some(detail) = wb.invoice_form.detail.as_ref() {
            if let Some(reason) =
                request_block_reason(detail, &wb.invoice_form.reconciled_handoffs, true)
            {
                wb.set_error(format!("暂不能排队交接：{reason}"));
                cx.notify();
                return;
            }
        }
        let provider = text_of(&wb.invoice_form.provider, cx);
        let handoff_amount_text = text_of(&wb.invoice_form.handoff_amount, cx);
        let Some(amount) = parse_money(wb, handoff_amount_text, "交接金额") else {
            cx.notify();
            return;
        };
        if provider.trim().is_empty() {
            wb.set_error("供应商不能为空");
            cx.notify();
            return;
        }
        saved_or_prepare(
            &mut wb.invoice_form.pending_queue,
            QueueInvoiceHandoffInput {
                request_id,
                expected_version: version,
                provider: provider.trim().into(),
                amount,
                idempotency_key: String::new(),
            },
        )
    };
    let backend = wb.backend.clone();
    let result = wb
        .runtime
        .block_on(async move { backend.queue_invoice_handoff(request).await });
    match result {
        Ok(state) => {
            wb.invoice_form.pending_queue.clear();
            wb.invoice_form.selected_handoff = Some(state.handoff.id);
            report_success(wb, "排队开票交接");
        }
        Err(error) => {
            if !matches!(error, AppError::Storage(_)) {
                wb.invoice_form.pending_queue.clear();
            }
            report_error(wb, "排队开票交接", error);
        }
    }
    cx.notify();
}

fn start_handoff(
    app: &mut CablePilotApp,
    handoff_id: DocumentId,
    version: i64,
    cx: &mut Context<CablePilotApp>,
) {
    let wb = app.workbench.as_mut().unwrap();
    let request = saved_or_prepare(
        &mut wb.invoice_form.pending_start,
        InvoiceHandoffActionInput {
            handoff_id,
            expected_version: version,
            idempotency_key: String::new(),
        },
    );
    let backend = wb.backend.clone();
    let result = wb
        .runtime
        .block_on(async move { backend.start_invoice_handoff(request).await });
    match result {
        Ok(_) => {
            wb.invoice_form.pending_start.clear();
            report_success(wb, "开始开票交接");
        }
        Err(error) => {
            if !matches!(error, AppError::Storage(_)) {
                wb.invoice_form.pending_start.clear();
            }
            report_error(wb, "开始开票交接", error);
        }
    }
    cx.notify();
}

fn complete_handoff(
    app: &mut CablePilotApp,
    handoff_id: DocumentId,
    version: i64,
    cx: &mut Context<CablePilotApp>,
) {
    let wb = app.workbench.as_mut().unwrap();
    let request = if let Some(saved) = wb.invoice_form.pending_complete.request() {
        saved
    } else {
        let Some(detail) = wb.invoice_form.detail.as_ref() else {
            wb.set_error("申请详情已变化，请刷新");
            cx.notify();
            return;
        };
        let Some(state) = detail
            .handoffs
            .iter()
            .find(|state| state.handoff.id == handoff_id)
        else {
            wb.set_error("交接已不存在，请刷新");
            cx.notify();
            return;
        };
        let Some(attempt_id) = state.handoff.current_attempt_id else {
            wb.set_error("当前交接没有可完成的发送尝试");
            cx.notify();
            return;
        };
        let outcome = wb.invoice_form.handoff_outcome;
        let provider_reference = optional_text(text_of(&wb.invoice_form.provider_reference, cx));
        let failure_code = optional_text(text_of(&wb.invoice_form.failure_code, cx));
        let external_invoice_id = match outcome {
            InvoiceHandoffOutcome::Accepted => {
                let external_id_text = text_of(&wb.invoice_form.handoff_external_id, cx);
                let Some(id) = parse_uuid(wb, external_id_text, "外部票 ID") else {
                    cx.notify();
                    return;
                };
                Some(id)
            }
            InvoiceHandoffOutcome::Rejected | InvoiceHandoffOutcome::Unknown => None,
        };
        if matches!(
            outcome,
            InvoiceHandoffOutcome::Rejected | InvoiceHandoffOutcome::Unknown
        ) && failure_code.is_none()
        {
            wb.set_error("拒绝或未知结果必须填写失败码");
            cx.notify();
            return;
        }
        saved_or_prepare(
            &mut wb.invoice_form.pending_complete,
            CompleteInvoiceHandoffInput {
                handoff_id,
                expected_version: version,
                attempt_id,
                outcome,
                provider_reference,
                external_invoice_id,
                failure_code,
                idempotency_key: String::new(),
            },
        )
    };
    let backend = wb.backend.clone();
    let result = wb
        .runtime
        .block_on(async move { backend.complete_invoice_handoff(request).await });
    match result {
        Ok(_) => {
            wb.invoice_form.pending_complete.clear();
            report_success(wb, "完成开票交接尝试");
        }
        Err(error) => {
            if !matches!(error, AppError::Storage(_)) {
                wb.invoice_form.pending_complete.clear();
            }
            report_error(wb, "完成开票交接尝试", error);
        }
    }
    cx.notify();
}

fn reconcile_handoff(
    app: &mut CablePilotApp,
    handoff_id: DocumentId,
    version: i64,
    cx: &mut Context<CablePilotApp>,
) {
    let wb = app.workbench.as_mut().unwrap();
    let request = if let Some(saved) = wb.invoice_form.pending_reconcile.request() {
        saved
    } else {
        let evidence = text_of(&wb.invoice_form.evidence, cx);
        if evidence.trim().is_empty() {
            wb.set_error("未知交接对账必须填写供应商未建票证据");
            cx.notify();
            return;
        }
        saved_or_prepare(
            &mut wb.invoice_form.pending_reconcile,
            ReconcileInvoiceHandoffInput {
                handoff_id,
                expected_version: version,
                outcome: InvoiceHandoffReconciliationOutcome::NotCreated,
                evidence: evidence.trim().into(),
                idempotency_key: String::new(),
            },
        )
    };
    let backend = wb.backend.clone();
    let result = wb
        .runtime
        .block_on(async move { backend.reconcile_invoice_handoff(request).await });
    match result {
        Ok(_) => {
            wb.invoice_form.pending_reconcile.clear();
            wb.invoice_form.reconciled_handoffs.insert(handoff_id);
            report_success(wb, "对账未知开票交接");
        }
        Err(error) => {
            if !matches!(error, AppError::Storage(_)) {
                wb.invoice_form.pending_reconcile.clear();
            }
            report_error(wb, "对账未知开票交接", error);
        }
    }
    cx.notify();
}

fn create_external_invoice(
    app: &mut CablePilotApp,
    handoff_id: DocumentId,
    version: i64,
    cx: &mut Context<CablePilotApp>,
) {
    let wb = app.workbench.as_mut().unwrap();
    let request = if let Some(saved) = wb.invoice_form.pending_external.request() {
        saved
    } else {
        let invoice_no = text_of(&wb.invoice_form.invoice_no, cx);
        let external_id_text = text_of(&wb.invoice_form.external_invoice_id, cx);
        let Some(external_invoice_id) = parse_uuid(wb, external_id_text, "外部票 ID") else {
            cx.notify();
            return;
        };
        if invoice_no.trim().is_empty() {
            wb.set_error("供应商发票号不能为空");
            cx.notify();
            return;
        }
        saved_or_prepare(
            &mut wb.invoice_form.pending_external,
            CreateExternalInvoiceInput {
                handoff_id,
                expected_version: version,
                external_invoice_id,
                invoice_no: invoice_no.trim().into(),
                idempotency_key: String::new(),
            },
        )
    };
    let backend = wb.backend.clone();
    let result = wb
        .runtime
        .block_on(async move { backend.create_external_invoice(request).await });
    match result {
        Ok(invoice) => {
            wb.invoice_form.pending_external.clear();
            wb.invoice_form.selected_external = Some(invoice.id);
            wb.invoice_form.focus = InvoiceFocus::External;
            wb.invoice_form.event_source = None;
            report_success(wb, "登记外部发票");
        }
        Err(error) => {
            if !matches!(error, AppError::Storage(_)) {
                wb.invoice_form.pending_external.clear();
            }
            report_error(wb, "登记外部发票", error);
        }
    }
    cx.notify();
}

fn record_event(app: &mut CablePilotApp, invoice_id: DocumentId, cx: &mut Context<CablePilotApp>) {
    let wb = app.workbench.as_mut().unwrap();
    let request = if let Some(saved) = wb.invoice_form.pending_event.request() {
        saved
    } else {
        let event_id = text_of(&wb.invoice_form.event_id, cx);
        let Some(sequence) = text_of(&wb.invoice_form.event_sequence, cx)
            .trim()
            .parse::<u64>()
            .ok()
        else {
            wb.set_error("事件序号必须是非负整数");
            cx.notify();
            return;
        };
        let event_amount_text = text_of(&wb.invoice_form.event_amount, cx);
        let Some(amount) = parse_money(wb, event_amount_text, "事件金额") else {
            cx.notify();
            return;
        };
        let currency = text_of(&wb.invoice_form.event_currency, cx)
            .trim()
            .to_uppercase();
        let occurred_at = text_of(&wb.invoice_form.event_occurred_at, cx);
        if event_id.trim().is_empty() || occurred_at.trim().is_empty() {
            wb.set_error("事件 ID 和发生时间不能为空");
            cx.notify();
            return;
        }
        saved_or_prepare(
            &mut wb.invoice_form.pending_event,
            RecordExternalInvoiceEventInput {
                external_invoice_id: invoice_id,
                event_id: event_id.trim().into(),
                sequence,
                kind: wb.invoice_form.event_kind,
                amount,
                currency,
                occurred_at: occurred_at.trim().into(),
                idempotency_key: String::new(),
            },
        )
    };
    let backend = wb.backend.clone();
    let result = wb
        .runtime
        .block_on(async move { backend.record_external_invoice_event(request).await });
    match result {
        Ok(_) => {
            wb.invoice_form.pending_event.clear();
            report_success(wb, "追加外部票事件");
        }
        Err(error) => {
            if !matches!(error, AppError::Storage(_)) {
                wb.invoice_form.pending_event.clear();
            }
            report_error(wb, "追加外部票事件", error);
        }
    }
    cx.notify();
}
