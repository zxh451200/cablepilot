//! 物流签收：轨迹、冻结明细签收、异常与来源凭证均走真实 WorkspaceBackend。

use crate::app::CablePilotApp;
use crate::backend::{
    ConfirmShipmentSignoffInput, CreateShipmentInput, CreateShipmentSignoffInput,
    LinkShipmentEvidenceInput, OpenShipmentExceptionInput, PendingWrite,
    RecordShipmentTrackingInput, ResolveShipmentExceptionInput, ShipmentSignoffLineInput,
    UploadAttachmentInput,
};
use crate::theme::{self, color};
use crate::workbench::{finish_action, picker_row, section_title, text_of, Workbench};
use cablepilot_core::domain::attachment::{
    validate_attachment_file, Attachment, AttachmentSourceType, AttachmentVisibility,
};
use cablepilot_core::domain::identity::permission;
use cablepilot_core::domain::ids::new_id;
use cablepilot_core::domain::sales::SalesDelivery;
use cablepilot_core::domain::shipment::{
    DeliveryExceptionStatus, DeliveryExceptionType, ShipmentStatus, SignoffStatus,
};
use cablepilot_core::repository::ShipmentState;
use cablepilot_core::AppError;
use gpui_kit::assets::IconName;
use gpui_kit::base::Disableable;
use gpui_kit::component::button::*;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::table::{
    Column, DataTable, TableDelegate, TableEvent, TableSelection, TableState,
};
use gpui_kit::component::Sizable as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_decimal::Decimal;
use std::str::FromStr;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;
use uuid::Uuid;

#[derive(Clone, Copy, PartialEq, Eq)]
enum EvidenceTarget {
    Signoff,
    Exception(Uuid),
}

#[derive(Clone)]
struct SignoffDraft {
    shipment_line_id: Uuid,
    signed: Entity<InputState>,
    refused: Entity<InputState>,
    unresolved: Entity<InputState>,
}

pub struct ShipmentsForm {
    selected_shipment: Option<Uuid>,
    show_create: bool,
    deliveries: Vec<(
        SalesDelivery,
        Vec<cablepilot_core::domain::sales::SalesDeliveryLine>,
    )>,
    deliveries_loaded: bool,
    selected_delivery: Option<Uuid>,
    document_no: Option<Entity<InputState>>,
    carrier: Option<Entity<InputState>>,
    tracking_no: Option<Entity<InputState>>,
    pending_create: PendingWrite<CreateShipmentInput>,

    event_type: Option<Entity<InputState>>,
    event_description: Option<Entity<InputState>>,
    event_location: Option<Entity<InputState>>,
    event_occurred_at: Option<Entity<InputState>>,

    signoff_source: Option<Uuid>,
    signoff_drafts: Vec<SignoffDraft>,
    signoff_receiver: Option<Entity<InputState>>,
    signoff_note: Option<Entity<InputState>>,
    signoff_signed_at: Option<Entity<InputState>>,

    exception_type: DeliveryExceptionType,
    exception_signoff_line: Option<Uuid>,
    exception_description: Option<Entity<InputState>>,
    selected_exception: Option<Uuid>,
    resolution_note: Option<Entity<InputState>>,

    evidence_source: Option<Uuid>,
    evidence_generation: u64,
    evidence_items: Vec<Attachment>,
    evidence_loading: bool,
    evidence_busy: bool,
    evidence_pending: PendingWrite<UploadAttachmentInput>,
    evidence_target: Option<EvidenceTarget>,
}

impl Default for ShipmentsForm {
    fn default() -> Self {
        Self {
            selected_shipment: None,
            show_create: false,
            deliveries: Vec::new(),
            deliveries_loaded: false,
            selected_delivery: None,
            document_no: None,
            carrier: None,
            tracking_no: None,
            pending_create: PendingWrite::default(),
            event_type: None,
            event_description: None,
            event_location: None,
            event_occurred_at: None,
            signoff_source: None,
            signoff_drafts: Vec::new(),
            signoff_receiver: None,
            signoff_note: None,
            signoff_signed_at: None,
            exception_type: DeliveryExceptionType::Shortage,
            exception_signoff_line: None,
            exception_description: None,
            selected_exception: None,
            resolution_note: None,
            evidence_source: None,
            evidence_generation: 0,
            evidence_items: Vec::new(),
            evidence_loading: false,
            evidence_busy: false,
            evidence_pending: PendingWrite::default(),
            evidence_target: None,
        }
    }
}

impl ShipmentsForm {
    pub fn ensure(&mut self, window: &mut Window, cx: &mut Context<CablePilotApp>) {
        if self.document_no.is_none() {
            let prefix = format!("SH-{}", &new_id().simple().to_string()[..8]);
            self.document_no = Some(cx.new(|cx| {
                InputState::new(window, cx)
                    .default_value(prefix)
                    .placeholder("物流单号")
            }));
        }
        if self.carrier.is_none() {
            self.carrier =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("承运商（可选）")));
        }
        if self.tracking_no.is_none() {
            self.tracking_no =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("运单号（可选）")));
        }
        if self.event_type.is_none() {
            self.event_type = Some(cx.new(|cx| {
                InputState::new(window, cx)
                    .default_value("transport_update")
                    .placeholder("事件类型，如 picked_up / delivered")
            }));
        }
        if self.event_description.is_none() {
            self.event_description =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("事件说明（可选）")));
        }
        if self.event_location.is_none() {
            self.event_location =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("地点（可选）")));
        }
        if self.event_occurred_at.is_none() {
            self.event_occurred_at = Some(cx.new(|cx| {
                InputState::new(window, cx)
                    .default_value(now_text())
                    .placeholder("发生时间（RFC3339）")
            }));
        }
        if self.signoff_receiver.is_none() {
            self.signoff_receiver =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("签收人（必填）")));
        }
        if self.signoff_note.is_none() {
            self.signoff_note =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("签收备注（可选）")));
        }
        if self.signoff_signed_at.is_none() {
            self.signoff_signed_at = Some(cx.new(|cx| {
                InputState::new(window, cx)
                    .default_value(now_text())
                    .placeholder("签收时间（RFC3339）")
            }));
        }
        if self.exception_description.is_none() {
            self.exception_description =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("异常说明（必填）")));
        }
        if self.resolution_note.is_none() {
            self.resolution_note =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("解决说明（必填）")));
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

fn status_label(status: ShipmentStatus) -> &'static str {
    match status {
        ShipmentStatus::Draft => "草稿",
        ShipmentStatus::InTransit => "在途",
        ShipmentStatus::Signed => "已签收",
        ShipmentStatus::Exception => "异常",
        ShipmentStatus::Closed => "已关闭",
    }
}

fn exception_type_label(kind: DeliveryExceptionType) -> &'static str {
    match kind {
        DeliveryExceptionType::Shortage => "短缺",
        DeliveryExceptionType::Damage => "破损",
        DeliveryExceptionType::Refusal => "拒收",
        DeliveryExceptionType::Other => "其他",
    }
}

fn selected_state(wb: &Workbench) -> Option<ShipmentState> {
    let id = wb.shipment_form.selected_shipment?;
    wb.shipments
        .iter()
        .find(|state| state.shipment.id == id)
        .cloned()
}

fn ensure_signoff_drafts(
    wb: &mut Workbench,
    state: &ShipmentState,
    window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) {
    if wb.shipment_form.signoff_source != Some(state.shipment.id) {
        wb.shipment_form.signoff_source = Some(state.shipment.id);
        wb.shipment_form.signoff_drafts.clear();
    }
    let matches = wb.shipment_form.signoff_drafts.len() == state.lines.len()
        && wb
            .shipment_form
            .signoff_drafts
            .iter()
            .zip(&state.lines)
            .all(|(draft, line)| draft.shipment_line_id == line.id);
    if matches {
        return;
    }
    wb.shipment_form.signoff_drafts = state
        .lines
        .iter()
        .map(|line| SignoffDraft {
            shipment_line_id: line.id,
            signed: cx.new(|cx| {
                InputState::new(window, cx).default_value(line.shipped_qty.normalize().to_string())
            }),
            refused: cx.new(|cx| InputState::new(window, cx).default_value("0")),
            unresolved: cx.new(|cx| InputState::new(window, cx).default_value("0")),
        })
        .collect();
}

fn compact_table(headers: &[&str], rows: Vec<Vec<String>>) -> AnyElement {
    let min_width = (headers.len() as f32 * 110.).max(240.);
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
                div()
                    .flex_1()
                    .min_w_0()
                    .whitespace_normal()
                    .px_2()
                    .py_1()
                    .text_xs()
                    .text_color(color(theme::TEXT_SECONDARY))
                    .child(header.to_string())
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

pub struct ShipmentTableState {
    pub table: Entity<TableState<ShipmentTableDelegate>>,
    pub filter: Entity<InputState>,
    _filter_subscription: Subscription,
    _selection_subscription: Subscription,
}

impl ShipmentTableState {
    pub fn new(
        shipments: &[ShipmentState],
        window: &mut Window,
        cx: &mut Context<CablePilotApp>,
    ) -> Self {
        let filter =
            cx.new(|cx| InputState::new(window, cx).placeholder("筛选物流单、运单号或状态"));
        let table = cx.new(|cx| {
            TableState::new(ShipmentTableDelegate::new(shipments), window, cx)
                .row_selectable(true)
                .col_selectable(false)
                .col_movable(false)
        });
        if table.read(cx).delegate().rows_count(cx) > 0 {
            table.update(cx, |table, cx| table.set_selected_row(0, cx));
        }

        let subscription_filter = filter.clone();
        let subscription_table = table.clone();
        let filter_subscription = cx.subscribe(&filter, move |_, _, event: &InputEvent, cx| {
            if !matches!(event, InputEvent::Change) {
                return;
            }
            let query = subscription_filter.read(cx).value().to_string();
            subscription_table.update(cx, |table, cx| {
                table.delegate_mut().set_filter(query);
                table.clear_selection(cx);
                cx.notify();
            });
            cx.notify();
        });

        let selection_root = cx.weak_entity();
        let selection_subscription = cx.subscribe(
            &table,
            move |_, table, event: &TableEvent, cx| match event {
                TableEvent::SelectRow(row_ix) => {
                    let table = table.clone();
                    let selection_root = selection_root.clone();
                    let row_ix = *row_ix;
                    cx.defer(move |cx| {
                        let id = table
                            .read(cx)
                            .delegate()
                            .shipment(row_ix)
                            .map(|s| s.shipment.id);
                        let _ = selection_root.update(cx, |app, cx| {
                            if let Some(wb) = app.workbench.as_mut() {
                                wb.shipment_form.selected_shipment = id;
                                wb.shipment_form.selected_exception = None;
                                wb.shipment_form.exception_signoff_line = None;
                            }
                            cx.notify();
                        });
                    });
                }
                TableEvent::ClearSelection => {
                    let selection_root = selection_root.clone();
                    cx.defer(move |cx| {
                        let _ = selection_root.update(cx, |app, cx| {
                            if let Some(wb) = app.workbench.as_mut() {
                                wb.shipment_form.selected_shipment = None;
                            }
                            cx.notify();
                        });
                    });
                }
                _ => {}
            },
        );

        Self {
            table,
            filter,
            _filter_subscription: filter_subscription,
            _selection_subscription: selection_subscription,
        }
    }

    pub fn sync(
        &self,
        shipments: &[ShipmentState],
        selected_shipment: Option<Uuid>,
        cx: &mut Context<CablePilotApp>,
    ) {
        let query = self.filter.read(cx).value().to_string();
        if self
            .table
            .read(cx)
            .delegate()
            .matches_data(shipments, &query)
        {
            return;
        }
        self.table.update(cx, |table, cx| {
            let selected = selected_shipment.or_else(|| {
                table.selected_row().and_then(|row| {
                    table
                        .delegate()
                        .shipment(row)
                        .map(|state| state.shipment.id)
                })
            });
            table.delegate_mut().replace_data(shipments, query);
            if let Some(id) = selected {
                if let Some(row) = table
                    .delegate()
                    .rows
                    .iter()
                    .position(|&index| table.delegate().shipments[index].shipment.id == id)
                {
                    if table.selected_row() != Some(row) {
                        table.set_selected_row(row, cx);
                    }
                    return;
                }
            }
            if table.selection() != TableSelection::None {
                table.clear_selection(cx);
            }
        });
    }
}

pub struct ShipmentTableDelegate {
    shipments: Vec<ShipmentState>,
    rows: Vec<usize>,
    filter: String,
}

impl ShipmentTableDelegate {
    fn new(shipments: &[ShipmentState]) -> Self {
        let mut this = Self {
            shipments: Vec::new(),
            rows: Vec::new(),
            filter: String::new(),
        };
        this.replace_data(shipments, String::new());
        this
    }

    fn shipment(&self, row_ix: usize) -> Option<&ShipmentState> {
        self.rows.get(row_ix).map(|&index| &self.shipments[index])
    }

    fn replace_data(&mut self, shipments: &[ShipmentState], filter: String) {
        self.shipments = shipments.to_vec();
        self.filter = filter;
        self.rebuild_rows();
    }

    fn set_filter(&mut self, filter: String) {
        if self.filter != filter {
            self.filter = filter;
            self.rebuild_rows();
        }
    }

    fn matches_data(&self, shipments: &[ShipmentState], filter: &str) -> bool {
        self.shipments.as_slice() == shipments && self.filter == filter
    }

    fn rebuild_rows(&mut self) {
        let needle = self.filter.trim().to_lowercase();
        self.rows = self
            .shipments
            .iter()
            .enumerate()
            .filter(|(_, state)| {
                needle.is_empty()
                    || state.shipment.document_no.to_lowercase().contains(&needle)
                    || state
                        .shipment
                        .carrier
                        .as_deref()
                        .unwrap_or_default()
                        .to_lowercase()
                        .contains(&needle)
                    || state
                        .shipment
                        .tracking_no
                        .as_deref()
                        .unwrap_or_default()
                        .to_lowercase()
                        .contains(&needle)
                    || state.shipment.status.as_code().contains(&needle)
                    || status_label(state.shipment.status).contains(&needle)
            })
            .map(|(index, _)| index)
            .collect();
    }

    fn cell_text(&self, state: &ShipmentState, column: usize) -> String {
        match column {
            0 => state.shipment.document_no.clone(),
            1 => format!(
                "{} / {}",
                state.shipment.carrier.as_deref().unwrap_or("—"),
                state.shipment.tracking_no.as_deref().unwrap_or("—")
            ),
            2 => status_label(state.shipment.status).into(),
            3 => format!(
                "{} · {} 异常 · {} 凭证",
                state
                    .signoff
                    .as_ref()
                    .map(|(signoff, _)| match signoff.status {
                        SignoffStatus::Draft => "签收草稿",
                        SignoffStatus::Confirmed => "已确认",
                    })
                    .unwrap_or("未签收"),
                state.exceptions.len(),
                state.evidence_links.len()
            ),
            _ => String::new(),
        }
    }
}

impl TableDelegate for ShipmentTableDelegate {
    fn columns_count(&self, _: &App) -> usize {
        4
    }

    fn rows_count(&self, _: &App) -> usize {
        self.rows.len()
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        let (name, width) = match col_ix {
            0 => ("物流单", 140.),
            1 => ("承运商 / 运单", 160.),
            2 => ("状态", 80.),
            _ => ("签收 / 异常 / 凭证", 150.),
        };
        let column = Column::new(name, name).width(px(width)).resizable(false);
        if col_ix == 0 {
            column.fixed_left()
        } else {
            column
        }
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _: &mut Window,
        _: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let text = self
            .shipment(row_ix)
            .map(|state| self.cell_text(state, col_ix))
            .unwrap_or_default();
        div().w_full().child(text).into_any_element()
    }

    fn render_empty(
        &mut self,
        _: &mut Window,
        _: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .text_color(color(theme::TEXT_SECONDARY))
            .child(if self.shipments.is_empty() {
                "暂无物流单，可从真实销售交付创建。"
            } else {
                "没有符合筛选条件的物流单。"
            })
    }

    fn cell_text(&self, row_ix: usize, col_ix: usize, _: &App) -> String {
        self.shipment(row_ix)
            .map(|state| self.cell_text(state, col_ix))
            .unwrap_or_default()
    }
}

pub fn render(
    app: &mut CablePilotApp,
    window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let wb = app.workbench.as_mut().expect("工作台未初始化");
    wb.shipment_form.ensure(window, cx);
    if wb.shipment_table.is_none() {
        wb.shipment_table = Some(ShipmentTableState::new(&wb.shipments, window, cx));
    }
    let table = wb.shipment_table.as_ref().unwrap();
    table.sync(&wb.shipments, wb.shipment_form.selected_shipment, cx);
    if wb.shipment_form.selected_shipment.is_none() {
        wb.shipment_form.selected_shipment = table
            .table
            .read(cx)
            .selected_row()
            .and_then(|row| table.table.read(cx).delegate().shipment(row))
            .map(|state| state.shipment.id);
    }

    let mut state = selected_state(wb);
    if state.as_ref().is_some_and(|state| {
        !wb.shipments
            .iter()
            .any(|item| item.shipment.id == state.shipment.id)
    }) {
        wb.shipment_form.selected_shipment = None;
        state = None;
    }
    if let Some(state) = state.as_ref() {
        ensure_signoff_drafts(wb, state, window, cx);
        if wb
            .shipment_form
            .selected_exception
            .is_some_and(|id| !state.exceptions.iter().any(|exception| exception.id == id))
        {
            wb.shipment_form.selected_exception = None;
        }
        let default_target = state
            .signoff
            .as_ref()
            .map(|_| EvidenceTarget::Signoff)
            .or_else(|| {
                state
                    .exceptions
                    .first()
                    .map(|item| EvidenceTarget::Exception(item.id))
            });
        let target_valid = wb
            .shipment_form
            .evidence_target
            .is_some_and(|target| match target {
                EvidenceTarget::Signoff => state.signoff.is_some(),
                EvidenceTarget::Exception(id) => state.exceptions.iter().any(|item| item.id == id),
            });
        if !target_valid {
            wb.shipment_form.evidence_target = default_target;
        }
        if wb.shipment_form.evidence_source != Some(state.shipment.sales_delivery_id) {
            wb.shipment_form.evidence_source = Some(state.shipment.sales_delivery_id);
            wb.shipment_form.evidence_generation =
                wb.shipment_form.evidence_generation.wrapping_add(1);
            wb.shipment_form.evidence_items.clear();
            wb.shipment_form.evidence_loading = true;
            wb.shipment_form.evidence_busy = true;
            wb.shipment_form.evidence_pending.clear();
            start_evidence_load(wb, state.shipment.sales_delivery_id, cx);
        }
    }

    let can_write = wb.access.can(permission::INVENTORY_ISSUE);
    let can_create = can_write && wb.access.can(permission::SALES_MANAGE);
    let count = wb.shipments.len();
    let filter = wb.shipment_table.as_ref().unwrap().filter.clone();
    let table_entity = wb.shipment_table.as_ref().unwrap().table.clone();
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
                .child(format!("{count} 张物流单 · 数量以冻结物流行为准")),
        )
        .child(
            Button::new("shipments-refresh")
                .label("刷新")
                .icon(IconName::RefreshCw)
                .compact()
                .ghost()
                .on_click(cx.listener(|app, _, _, cx| {
                    app.refresh_workspace();
                    cx.notify();
                })),
        )
        .child(
            Button::new("shipments-new")
                .label("新建物流单")
                .icon(IconName::Plus)
                .compact()
                .primary()
                .disabled(!can_create)
                .on_click(cx.listener(move |app, _, _, cx| {
                    let wb = app.workbench.as_mut().unwrap();
                    if !wb.access.can(permission::INVENTORY_ISSUE)
                        || !wb.access.can(permission::SALES_MANAGE)
                    {
                        wb.set_error("新建物流单需要出库与销售管理权限");
                        cx.notify();
                        return;
                    }
                    wb.shipment_form.show_create = !wb.shipment_form.show_create;
                    if wb.shipment_form.show_create && !wb.shipment_form.deliveries_loaded {
                        load_deliveries(wb, cx);
                    }
                    cx.notify();
                })),
        );

    let create_panel = if wb.shipment_form.show_create {
        render_create_panel(wb, window, cx)
    } else {
        div().into_any_element()
    };
    if wb.shipment_form.show_create {
        toolbar = toolbar.child(
            div()
                .text_xs()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("来源：已过账销售交付"),
        );
    }

    let list = div()
        .w(px(450.))
        .max_w(relative(0.45))
        .min_w(px(260.))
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
                        .aria_label("筛选物流单"),
                ),
        )
        .child(
            div().w_full().min_w_0().flex_1().min_h_0().child(
                DataTable::new(&table_entity)
                    .small()
                    .stripe(false)
                    .bordered(true)
                    .scrollbar_visible(true, true)
                    .header_row_height(px(28.)),
            ),
        );

    let detail = if let Some(state) = state.as_ref() {
        render_detail(wb, state, window, cx)
    } else {
        div()
            .flex_1()
            .flex()
            .items_center()
            .justify_center()
            .text_color(color(theme::TEXT_SECONDARY))
            .child("选择左侧物流单查看轨迹、签收、异常与凭证。")
            .into_any_element()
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
                .child(list)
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

fn load_deliveries(wb: &mut Workbench, cx: &mut Context<CablePilotApp>) {
    let backend = wb.backend.clone();
    match wb
        .runtime
        .block_on(async move { backend.list_sales_deliveries(None).await })
    {
        Ok(deliveries) => {
            let existing: Vec<_> = wb
                .shipments
                .iter()
                .map(|state| state.shipment.sales_delivery_id)
                .collect();
            wb.shipment_form.deliveries = deliveries
                .into_iter()
                .filter(|(delivery, lines)| {
                    !delivery.delivered_at.trim().is_empty()
                        && !lines.is_empty()
                        && !existing.contains(&delivery.id)
                })
                .collect();
            wb.shipment_form.deliveries_loaded = true;
            let selected = wb.shipment_form.selected_delivery;
            let selected_valid = selected.is_some_and(|id| {
                wb.shipment_form
                    .deliveries
                    .iter()
                    .any(|(delivery, _)| delivery.id == id)
            });
            if selected.is_some() && !selected_valid {
                wb.shipment_form.selected_delivery = None;
            }
        }
        Err(error) => wb.set_error(format!("加载销售交付失败：{error}")),
    }
    cx.notify();
}

fn render_create_panel(
    wb: &mut Workbench,
    _window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let mut deliveries = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_1()
        .max_h(px(110.))
        .overflow_y_scrollbar();
    if wb.shipment_form.deliveries.is_empty() {
        deliveries = deliveries.child(
            div()
                .py_1()
                .text_xs()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("没有可建物流单的已过账销售交付。"),
        );
    }
    for (delivery, lines) in &wb.shipment_form.deliveries {
        let id = delivery.id;
        deliveries = deliveries.child(picker_row(
            SharedString::from(format!("shipment-delivery-{id}")),
            delivery.document_no.clone(),
            format!("{} · {} 行", delivery.delivered_at, lines.len()),
            wb.shipment_form.selected_delivery == Some(id),
            cx,
            move |app, cx| {
                let wb = app.workbench.as_mut().unwrap();
                wb.shipment_form.selected_delivery = Some(id);
                wb.shipment_form.pending_create.clear();
                cx.notify();
            },
        ));
    }
    let document_no = wb.shipment_form.document_no.clone().unwrap();
    let carrier = wb.shipment_form.carrier.clone().unwrap();
    let tracking_no = wb.shipment_form.tracking_no.clone().unwrap();
    let retry = wb.shipment_form.pending_create.has_request();
    div()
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
        .child(section_title("新建物流单"))
        .child(deliveries)
        .child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap_3()
                .child(responsive_field("物流单号", &document_no, 160.))
                .child(responsive_field("承运商", &carrier, 140.))
                .child(responsive_field("运单号", &tracking_no, 160.))
                .child(
                    Button::new("shipment-create")
                        .label(if retry {
                            "重试原创建请求"
                        } else {
                            "创建物流单"
                        })
                        .compact()
                        .primary()
                        .disabled(wb.shipment_form.selected_delivery.is_none())
                        .on_click(cx.listener(|app, _, window, cx| {
                            create_shipment(app, window, cx);
                        })),
                ),
        )
        .into_any_element()
}

fn create_shipment(app: &mut CablePilotApp, _: &mut Window, cx: &mut Context<CablePilotApp>) {
    let wb = app.workbench.as_mut().unwrap();
    let Some(delivery_id) = wb.shipment_form.selected_delivery else {
        wb.set_error("请先选择销售交付");
        cx.notify();
        return;
    };
    let document_no = text_of(&wb.shipment_form.document_no, cx);
    if document_no.trim().is_empty() {
        wb.set_error("物流单号不能为空");
        cx.notify();
        return;
    }
    let request = wb
        .shipment_form
        .pending_create
        .prepare(CreateShipmentInput {
            sales_delivery_id: delivery_id,
            document_no: document_no.trim().to_string(),
            carrier: optional_text(text_of(&wb.shipment_form.carrier, cx)),
            tracking_no: optional_text(text_of(&wb.shipment_form.tracking_no, cx)),
            idempotency_key: String::new(),
        });
    let backend = wb.backend.clone();
    let result = wb
        .runtime
        .block_on(async move { backend.create_shipment(request).await });
    match result {
        Ok(state) => {
            wb.shipment_form.pending_create.clear();
            wb.shipment_form.selected_shipment = Some(state.shipment.id);
            wb.shipment_form.show_create = false;
            wb.refresh();
            if wb.error.is_none() {
                wb.set_notice(format!("物流单 {} 已创建", state.shipment.document_no));
            }
        }
        Err(AppError::Storage(error)) => {
            wb.set_error(format!("创建结果未确认（{error}），请重试原创建请求"))
        }
        Err(error) => {
            wb.shipment_form.pending_create.clear();
            wb.set_error(format!("创建物流单失败：{error}"));
        }
    }
    cx.notify();
}

fn render_detail(
    wb: &mut Workbench,
    state: &ShipmentState,
    _window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let can_write = wb.access.can(permission::INVENTORY_ISSUE);
    let can_upload_evidence = can_write && wb.access.can(permission::SALES_MANAGE);
    let shipment_id = state.shipment.id;
    let version = state.shipment.version;
    let status = state.shipment.status;
    let close_reason = close_block_reason(state);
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
                            .child(section_title(state.shipment.document_no.clone())),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(color(theme::ACCENT))
                            .child(status_label(status)),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .whitespace_normal()
                            .text_xs()
                            .text_color(color(theme::TEXT_SECONDARY))
                            .child(format!(
                                "v{} · {} / {}",
                                version,
                                state.shipment.carrier.as_deref().unwrap_or("—"),
                                state.shipment.tracking_no.as_deref().unwrap_or("—")
                            )),
                    ),
            )
            .when(status == ShipmentStatus::Draft, |this| {
                this.child(
                    Button::new(format!("shipment-dispatch-{shipment_id}"))
                        .label("发出")
                        .compact()
                        .primary()
                        .disabled(!can_write)
                        .on_click(cx.listener(move |app, _, _, cx| {
                            dispatch_shipment(app, shipment_id, version, cx);
                        })),
                )
            })
            .when(status != ShipmentStatus::Closed, |this| {
                this.child(
                    Button::new(format!("shipment-close-{shipment_id}"))
                        .label("关闭物流单")
                        .compact()
                        .disabled(!can_write || close_reason.is_some())
                        .on_click(cx.listener(move |app, _, _, cx| {
                            close_shipment(app, shipment_id, version, cx);
                        })),
                )
            }),
    );
    if let Some(reason) = close_reason {
        root = root.child(
            div()
                .min_w_0()
                .text_xs()
                .text_color(color(theme::WARNING))
                .whitespace_normal()
                .child(format!("关闭条件：{reason}")),
        );
    }

    root = root.child(section_title("运输轨迹"));
    let tracking_rows = state
        .tracking_events
        .iter()
        .rev()
        .map(|event| {
            vec![
                event.occurred_at.clone(),
                event.event_type.clone(),
                status_label(event.status).into(),
                event.location.clone().unwrap_or_else(|| "—".into()),
                event.description.clone().unwrap_or_else(|| "—".into()),
            ]
        })
        .collect();
    root = root.child(compact_table(
        &["时间", "事件", "状态", "地点", "说明"],
        tracking_rows,
    ));
    if status != ShipmentStatus::Closed {
        let event_type = wb.shipment_form.event_type.clone().unwrap();
        let description = wb.shipment_form.event_description.clone().unwrap();
        let location = wb.shipment_form.event_location.clone().unwrap();
        let occurred_at = wb.shipment_form.event_occurred_at.clone().unwrap();
        root = root.child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_2()
                .child(responsive_field("事件类型", &event_type, 140.))
                .child(responsive_field("发生时间", &occurred_at, 185.))
                .child(responsive_field("地点", &location, 110.))
                .child(responsive_field("说明", &description, 180.))
                .child(
                    Button::new(format!("shipment-track-{shipment_id}"))
                        .label("记录事件")
                        .compact()
                        .disabled(!can_write)
                        .on_click(cx.listener(move |app, _, _, cx| {
                            record_tracking(app, shipment_id, version, cx);
                        })),
                ),
        );
    }

    root = root.child(section_title("签收"));
    if let Some((signoff, signoff_lines)) = state.signoff.as_ref() {
        let rows = signoff_lines
            .iter()
            .map(|line| {
                let source = state
                    .lines
                    .iter()
                    .find(|item| item.id == line.shipment_line_id);
                vec![
                    source
                        .map(|item| item.line_no.to_string())
                        .unwrap_or_else(|| "—".into()),
                    source
                        .map(|item| item.shipped_qty.normalize().to_string())
                        .unwrap_or_else(|| "—".into()),
                    source
                        .map(|item| item.unit_code.clone())
                        .unwrap_or_else(|| "—".into()),
                    line.signed_qty.normalize().to_string(),
                    line.refused_qty.normalize().to_string(),
                    line.unresolved_qty.normalize().to_string(),
                ]
            })
            .collect();
        root = root.child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap_4()
                .text_sm()
                .child(
                    div()
                        .min_w_0()
                        .whitespace_normal()
                        .child(format!("签收人：{}", signoff.receiver_name)),
                )
                .child(div().min_w_0().whitespace_normal().child(format!(
                    "状态：{}",
                    match signoff.status {
                        SignoffStatus::Draft => "草稿",
                        SignoffStatus::Confirmed => "已确认",
                    }
                )))
                .child(div().min_w_0().whitespace_normal().child(format!(
                    "签收时间：{}",
                    signoff.signed_at.as_deref().unwrap_or("—")
                )))
                .child(
                    div()
                        .min_w_0()
                        .whitespace_normal()
                        .child(format!("备注：{}", signoff.note.as_deref().unwrap_or("—"))),
                ),
        );
        root = root.child(compact_table(
            &["行", "发货", "单位", "签收", "拒收", "未定"],
            rows,
        ));
        if signoff.status == SignoffStatus::Draft {
            let signed_at = wb.shipment_form.signoff_signed_at.clone().unwrap();
            root = root.child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap_3()
                    .child(responsive_field("签收时间", &signed_at, 210.))
                    .child(
                        Button::new(format!("shipment-confirm-signoff-{shipment_id}"))
                            .label("确认签收")
                            .compact()
                            .primary()
                            .disabled(!can_write)
                            .on_click(cx.listener(move |app, _, _, cx| {
                                confirm_signoff(app, shipment_id, version, cx);
                            })),
                    ),
            );
        }
    } else if matches!(
        status,
        ShipmentStatus::InTransit | ShipmentStatus::Exception
    ) {
        let receiver = wb.shipment_form.signoff_receiver.clone().unwrap();
        let note = wb.shipment_form.signoff_note.clone().unwrap();
        let mut quantities = div()
            .w(px(420.))
            .min_w(px(420.))
            .flex()
            .flex_col()
            .border_1()
            .border_color(color(theme::BORDER))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .bg(color(theme::SURFACE_MUTED))
                    .children(["行 / 单位", "发货", "签收", "拒收", "未定"].map(|label| {
                        div()
                            .flex_1()
                            .min_w_0()
                            .px_2()
                            .py_1()
                            .text_xs()
                            .text_color(color(theme::TEXT_SECONDARY))
                            .child(label)
                    })),
            );
        for (draft, line) in wb.shipment_form.signoff_drafts.iter().zip(&state.lines) {
            quantities = quantities.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .border_b_1()
                    .border_color(color(theme::BORDER))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .px_2()
                            .text_sm()
                            .child(format!("{} / {}", line.line_no, line.unit_code)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .px_2()
                            .text_sm()
                            .child(line.shipped_qty.normalize().to_string()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .px_1()
                            .child(Input::new(&draft.signed).w(px(72.)).h(px(24.)).text_sm()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .px_1()
                            .child(Input::new(&draft.refused).w(px(72.)).h(px(24.)).text_sm()),
                    )
                    .child(
                        div().flex_1().min_w_0().px_1().child(
                            Input::new(&draft.unresolved)
                                .w(px(72.))
                                .h(px(24.))
                                .text_sm(),
                        ),
                    ),
            );
        }
        root = root.child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_3()
                .child(responsive_field("签收人", &receiver, 150.))
                .child(responsive_field("备注", &note, 220.)),
        );
        root = root.child(
            div()
                .w_full()
                .min_w_0()
                .overflow_x_scrollbar()
                .child(quantities),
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
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .whitespace_normal()
                        .text_xs()
                        .text_color(color(theme::TEXT_SECONDARY))
                        .child("每行：签收 + 拒收 + 未定 = 冻结发货量"),
                )
                .child(
                    Button::new(format!("shipment-create-signoff-{shipment_id}"))
                        .label("创建签收")
                        .compact()
                        .primary()
                        .disabled(!can_write)
                        .on_click(cx.listener(move |app, _, _, cx| {
                            create_signoff(app, shipment_id, cx);
                        })),
                ),
        );
    } else {
        root = root.child(
            div()
                .py_1()
                .text_xs()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("物流单发出后可创建签收。"),
        );
    }

    root = root.child(section_title("异常"));
    let exception_rows = state
        .exceptions
        .iter()
        .map(|exception| {
            vec![
                exception_type_label(exception.exception_type).into(),
                match exception.status {
                    DeliveryExceptionStatus::Open => "未解决",
                    DeliveryExceptionStatus::Resolved => "已解决",
                }
                .into(),
                exception.description.clone(),
                exception
                    .signoff_line_id
                    .map(|id| id.to_string()[..8].to_string())
                    .unwrap_or_else(|| "—".into()),
                exception
                    .resolution_note
                    .clone()
                    .unwrap_or_else(|| "—".into()),
            ]
        })
        .collect();
    root = root.child(compact_table(
        &["类型", "状态", "说明", "签收行", "解决说明"],
        exception_rows,
    ));
    if status != ShipmentStatus::Closed {
        let mut type_buttons = div().flex().flex_row().flex_wrap().gap_1();
        for kind in [
            DeliveryExceptionType::Shortage,
            DeliveryExceptionType::Damage,
            DeliveryExceptionType::Refusal,
            DeliveryExceptionType::Other,
        ] {
            let mut button = Button::new(format!(
                "shipment-exception-type-{shipment_id}-{}",
                kind.as_code()
            ))
            .label(exception_type_label(kind))
            .compact();
            button = if wb.shipment_form.exception_type == kind {
                button.primary()
            } else {
                button.ghost()
            };
            type_buttons =
                type_buttons.child(button.on_click(cx.listener(move |app, _, _, cx| {
                    app.workbench.as_mut().unwrap().shipment_form.exception_type = kind;
                    cx.notify();
                })));
        }
        let mut line_buttons = div().flex().flex_row().flex_wrap().gap_1();
        let mut no_line = Button::new(format!("shipment-exception-no-line-{shipment_id}"))
            .label("不关联签收行")
            .compact();
        no_line = if wb.shipment_form.exception_signoff_line.is_none() {
            no_line.primary()
        } else {
            no_line.ghost()
        };
        line_buttons = line_buttons.child(no_line.on_click(cx.listener(move |app, _, _, cx| {
            app.workbench
                .as_mut()
                .unwrap()
                .shipment_form
                .exception_signoff_line = None;
            cx.notify();
        })));
        if let Some((_, lines)) = state.signoff.as_ref() {
            for line in lines {
                let line_id = line.id;
                let label = state
                    .lines
                    .iter()
                    .find(|item| item.id == line.shipment_line_id)
                    .map(|item| format!("物流行 {}", item.line_no))
                    .unwrap_or_else(|| "签收行".into());
                let mut button =
                    Button::new(format!("shipment-exception-line-{shipment_id}-{line_id}"))
                        .label(label)
                        .compact();
                button = if wb.shipment_form.exception_signoff_line == Some(line_id) {
                    button.primary()
                } else {
                    button.ghost()
                };
                line_buttons =
                    line_buttons.child(button.on_click(cx.listener(move |app, _, _, cx| {
                        app.workbench
                            .as_mut()
                            .unwrap()
                            .shipment_form
                            .exception_signoff_line = Some(line_id);
                        cx.notify();
                    })));
            }
        }
        let description = wb.shipment_form.exception_description.clone().unwrap();
        root = root.child(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .w_full()
                .min_w_0()
                .child(type_buttons)
                .child(line_buttons)
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap_3()
                        .child(responsive_field("异常说明", &description, 300.))
                        .child(
                            Button::new(format!("shipment-open-exception-{shipment_id}"))
                                .label("开启异常")
                                .compact()
                                .primary()
                                .disabled(!can_write)
                                .on_click(cx.listener(move |app, _, _, cx| {
                                    open_exception(app, shipment_id, cx);
                                })),
                        ),
                ),
        );
    }
    let open_exception = state
        .exceptions
        .iter()
        .find(|exception| {
            exception.status == DeliveryExceptionStatus::Open
                && wb.shipment_form.selected_exception == Some(exception.id)
        })
        .cloned();
    if open_exception.is_none() && status != ShipmentStatus::Closed {
        if let Some(exception) = state
            .exceptions
            .iter()
            .find(|item| item.status == DeliveryExceptionStatus::Open)
        {
            wb.shipment_form.selected_exception = Some(exception.id);
        }
    }
    if let Some(exception) = open_exception.or_else(|| {
        state
            .exceptions
            .iter()
            .find(|item| item.status == DeliveryExceptionStatus::Open)
            .cloned()
    }) {
        let resolution = wb.shipment_form.resolution_note.clone().unwrap();
        root = root.child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_3()
                .child(responsive_field("解决说明", &resolution, 280.))
                .child(
                    Button::new(format!(
                        "shipment-resolve-exception-{shipment_id}-{}",
                        exception.id
                    ))
                    .label("解决异常")
                    .compact()
                    .primary()
                    .disabled(!can_write)
                    .on_click(cx.listener(move |app, _, _, cx| {
                        resolve_exception(app, shipment_id, exception.id, exception.version, cx);
                    })),
                ),
        );
    }

    root = root.child(section_title("异常凭证"));
    let mut targets = div().flex().flex_row().flex_wrap().gap_1();
    if let Some((_signoff, _)) = state.signoff.as_ref() {
        let mut button = Button::new(format!("shipment-evidence-signoff-{shipment_id}"))
            .label("关联到签收")
            .compact();
        button = if wb.shipment_form.evidence_target == Some(EvidenceTarget::Signoff) {
            button.primary()
        } else {
            button.ghost()
        };
        targets = targets.child(button.on_click(cx.listener(move |app, _, _, cx| {
            app.workbench
                .as_mut()
                .unwrap()
                .shipment_form
                .evidence_target = Some(EvidenceTarget::Signoff);
            cx.notify();
        })));
    }
    for exception in &state.exceptions {
        let id = exception.id;
        let mut button = Button::new(format!("shipment-evidence-exception-{shipment_id}-{id}"))
            .label(format!(
                "关联到{}异常",
                exception_type_label(exception.exception_type)
            ))
            .compact();
        button = if wb.shipment_form.evidence_target == Some(EvidenceTarget::Exception(id)) {
            button.primary()
        } else {
            button.ghost()
        };
        targets = targets.child(button.on_click(cx.listener(move |app, _, _, cx| {
            app.workbench
                .as_mut()
                .unwrap()
                .shipment_form
                .evidence_target = Some(EvidenceTarget::Exception(id));
            cx.notify();
        })));
    }
    root = root.child(targets);
    let source_id = state.shipment.sales_delivery_id;
    let upload_retry = wb.shipment_form.evidence_pending.has_request();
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
                    .whitespace_normal()
                    .text_xs()
                    .text_color(color(theme::TEXT_SECONDARY))
                    .child(if wb.shipment_form.evidence_loading {
                        "正在加载销售交付附件…"
                    } else {
                        "仅可关联来源于本销售交付的附件"
                    }),
            )
            .child(
                Button::new(format!("shipment-evidence-upload-{shipment_id}"))
                    .label(if wb.shipment_form.evidence_busy {
                        "处理中"
                    } else if upload_retry {
                        "重试原上传"
                    } else {
                        "上传凭证"
                    })
                    .compact()
                    .disabled(
                        !can_upload_evidence
                            || wb.shipment_form.evidence_busy
                            || status == ShipmentStatus::Closed,
                    )
                    .on_click(cx.listener(move |app, _, _, cx| {
                        upload_evidence(app, source_id, cx);
                    })),
            ),
    );
    let target = wb.shipment_form.evidence_target;
    let attachment_rows = wb
        .shipment_form
        .evidence_items
        .iter()
        .map(|attachment| {
            let linked = state.evidence_links.iter().any(|link| {
                link.attachment_id == attachment.id
                    && match target {
                        Some(EvidenceTarget::Signoff) => {
                            link.signoff_id == state.signoff.as_ref().map(|(signoff, _)| signoff.id)
                        }
                        Some(EvidenceTarget::Exception(id)) => link.exception_id == Some(id),
                        None => false,
                    }
            });
            vec![
                attachment.original_name.clone(),
                format!("{} B", attachment.size_bytes),
                attachment.sha256[..12.min(attachment.sha256.len())].to_string(),
                if linked {
                    "已关联".into()
                } else {
                    "可关联".into()
                },
            ]
        })
        .collect();
    root = root.child(compact_table(
        &["附件", "大小", "SHA-256", "状态"],
        attachment_rows,
    ));
    for attachment in &wb.shipment_form.evidence_items {
        let attachment_id = attachment.id;
        let linked = state.evidence_links.iter().any(|link| {
            link.attachment_id == attachment_id
                && match target {
                    Some(EvidenceTarget::Signoff) => {
                        link.signoff_id == state.signoff.as_ref().map(|(signoff, _)| signoff.id)
                    }
                    Some(EvidenceTarget::Exception(id)) => link.exception_id == Some(id),
                    None => false,
                }
        });
        root = root.child(
            Button::new(format!(
                "shipment-link-evidence-{shipment_id}-{attachment_id}"
            ))
            .label(format!("关联凭证：{}", attachment.original_name))
            .compact()
            .ghost()
            .disabled(!can_write || linked || target.is_none() || status == ShipmentStatus::Closed)
            .on_click(cx.listener(move |app, _, _, cx| {
                link_evidence(app, shipment_id, attachment_id, cx);
            })),
        );
    }
    if !state.evidence_links.is_empty() {
        let links = state
            .evidence_links
            .iter()
            .map(|link| {
                let name = wb
                    .shipment_form
                    .evidence_items
                    .iter()
                    .find(|attachment| attachment.id == link.attachment_id)
                    .map(|attachment| attachment.original_name.clone())
                    .unwrap_or_else(|| link.attachment_id.to_string()[..8].to_string());
                format!(
                    "{} → {}",
                    name,
                    if link.signoff_id.is_some() {
                        "签收"
                    } else {
                        "异常"
                    }
                )
            })
            .collect::<Vec<_>>()
            .join("；");
        root = root.child(
            div()
                .text_xs()
                .text_color(color(theme::TEXT_SECONDARY))
                .child(format!("已关联：{links}")),
        );
    }

    root.into_any_element()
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

fn close_block_reason(state: &ShipmentState) -> Option<String> {
    match state.shipment.status {
        ShipmentStatus::Closed => return Some("物流单已关闭".into()),
        ShipmentStatus::Draft | ShipmentStatus::InTransit => return Some("需先确认签收".into()),
        ShipmentStatus::Signed | ShipmentStatus::Exception => {}
    }
    let Some((signoff, lines)) = state.signoff.as_ref() else {
        return Some("需先创建并确认签收".into());
    };
    if signoff.status != SignoffStatus::Confirmed {
        return Some("需先确认签收".into());
    }
    if state
        .exceptions
        .iter()
        .any(|item| item.status == DeliveryExceptionStatus::Open)
    {
        return Some("仍有未解决异常".into());
    }
    for line in lines {
        if (line.refused_qty > Decimal::ZERO || line.unresolved_qty > Decimal::ZERO)
            && !state.exceptions.iter().any(|exception| {
                exception.signoff_line_id == Some(line.id)
                    && exception.status == DeliveryExceptionStatus::Resolved
            })
        {
            return Some("拒收/未定行缺少已解决异常".into());
        }
    }
    for exception in &state.exceptions {
        if matches!(
            exception.exception_type,
            DeliveryExceptionType::Shortage
                | DeliveryExceptionType::Damage
                | DeliveryExceptionType::Refusal
        ) && !state
            .evidence_links
            .iter()
            .any(|link| link.exception_id == Some(exception.id))
        {
            return Some("短缺/破损/拒收异常缺少凭证".into());
        }
    }
    None
}

fn parse_quantity(wb: &mut Workbench, text: String, field: &str) -> Option<Decimal> {
    match Decimal::from_str(text.trim()) {
        Ok(value) => Some(value),
        Err(_) => {
            wb.set_error(format!("{field}不是合法数量"));
            None
        }
    }
}

fn record_tracking(
    app: &mut CablePilotApp,
    shipment_id: Uuid,
    version: i64,
    cx: &mut Context<CablePilotApp>,
) {
    let wb = app.workbench.as_mut().unwrap();
    let event_type = text_of(&wb.shipment_form.event_type, cx);
    let occurred_at = text_of(&wb.shipment_form.event_occurred_at, cx);
    let description = optional_text(text_of(&wb.shipment_form.event_description, cx));
    let location = optional_text(text_of(&wb.shipment_form.event_location, cx));
    if event_type.trim().is_empty() || occurred_at.trim().is_empty() {
        wb.set_error("事件类型和发生时间不能为空");
        cx.notify();
        return;
    }
    let backend = wb.backend.clone();
    let result = wb.runtime.block_on(async move {
        backend
            .record_shipment_tracking_event(RecordShipmentTrackingInput {
                shipment_id,
                expected_version: version,
                event_type: event_type.trim().into(),
                description,
                location,
                occurred_at: occurred_at.trim().into(),
                new_status: None,
                idempotency_key: new_id().to_string(),
            })
            .await
            .map(|_| ())
    });
    finish_action(wb, "记录运输事件", result, true);
    cx.notify();
}

fn dispatch_shipment(
    app: &mut CablePilotApp,
    shipment_id: Uuid,
    version: i64,
    cx: &mut Context<CablePilotApp>,
) {
    let wb = app.workbench.as_mut().unwrap();
    let backend = wb.backend.clone();
    let occurred_at = now_text();
    let result = wb.runtime.block_on(async move {
        backend
            .record_shipment_tracking_event(RecordShipmentTrackingInput {
                shipment_id,
                expected_version: version,
                event_type: "in_transit".into(),
                description: Some("物流单已发出".into()),
                location: None,
                occurred_at,
                new_status: Some(ShipmentStatus::InTransit),
                idempotency_key: new_id().to_string(),
            })
            .await
            .map(|_| ())
    });
    finish_action(wb, "发出物流单", result, true);
    cx.notify();
}

fn close_shipment(
    app: &mut CablePilotApp,
    shipment_id: Uuid,
    version: i64,
    cx: &mut Context<CablePilotApp>,
) {
    let wb = app.workbench.as_mut().unwrap();
    let Some(state) = selected_state(wb) else {
        wb.set_error("物流单状态已变化，请刷新");
        cx.notify();
        return;
    };
    if let Some(reason) = close_block_reason(&state) {
        wb.set_error(format!("暂不能关闭：{reason}"));
        cx.notify();
        return;
    }
    let backend = wb.backend.clone();
    let occurred_at = now_text();
    let result = wb.runtime.block_on(async move {
        backend
            .record_shipment_tracking_event(RecordShipmentTrackingInput {
                shipment_id,
                expected_version: version,
                event_type: "closed".into(),
                description: Some("物流单已关闭".into()),
                location: None,
                occurred_at,
                new_status: Some(ShipmentStatus::Closed),
                idempotency_key: new_id().to_string(),
            })
            .await
            .map(|_| ())
    });
    finish_action(wb, "关闭物流单", result, true);
    cx.notify();
}

fn create_signoff(app: &mut CablePilotApp, shipment_id: Uuid, cx: &mut Context<CablePilotApp>) {
    let wb = app.workbench.as_mut().unwrap();
    let Some(state) = selected_state(wb) else {
        wb.set_error("物流单状态已变化，请刷新");
        cx.notify();
        return;
    };
    let receiver = text_of(&wb.shipment_form.signoff_receiver, cx);
    if receiver.trim().is_empty() {
        wb.set_error("签收人不能为空");
        cx.notify();
        return;
    }
    if wb.shipment_form.signoff_drafts.len() != state.lines.len() {
        wb.set_error("签收行与冻结物流行不一致，请刷新");
        cx.notify();
        return;
    }
    let drafts = wb.shipment_form.signoff_drafts.clone();
    let mut lines = Vec::with_capacity(state.lines.len());
    for (draft, source) in drafts.iter().zip(&state.lines) {
        let Some(signed) =
            parse_quantity(wb, draft.signed.read(cx).value().to_string(), "签收数量")
        else {
            cx.notify();
            return;
        };
        let Some(refused) =
            parse_quantity(wb, draft.refused.read(cx).value().to_string(), "拒收数量")
        else {
            cx.notify();
            return;
        };
        let Some(unresolved) = parse_quantity(
            wb,
            draft.unresolved.read(cx).value().to_string(),
            "未定数量",
        ) else {
            cx.notify();
            return;
        };
        if signed + refused + unresolved != source.shipped_qty {
            wb.set_error(format!(
                "第{}行签收/拒收/未定合计必须等于发货量",
                source.line_no
            ));
            cx.notify();
            return;
        }
        lines.push(ShipmentSignoffLineInput {
            shipment_line_id: source.id,
            signed_qty: signed,
            refused_qty: refused,
            unresolved_qty: unresolved,
        });
    }
    let backend = wb.backend.clone();
    let note = optional_text(text_of(&wb.shipment_form.signoff_note, cx));
    let result = wb.runtime.block_on(async move {
        backend
            .create_shipment_signoff(CreateShipmentSignoffInput {
                shipment_id,
                receiver_name: receiver.trim().into(),
                note,
                lines,
                idempotency_key: new_id().to_string(),
            })
            .await
            .map(|_| ())
    });
    finish_action(wb, "创建签收", result, true);
    cx.notify();
}

fn confirm_signoff(
    app: &mut CablePilotApp,
    shipment_id: Uuid,
    version: i64,
    cx: &mut Context<CablePilotApp>,
) {
    let wb = app.workbench.as_mut().unwrap();
    let signed_at = text_of(&wb.shipment_form.signoff_signed_at, cx);
    if signed_at.trim().is_empty() {
        wb.set_error("签收时间不能为空");
        cx.notify();
        return;
    }
    let backend = wb.backend.clone();
    let result = wb.runtime.block_on(async move {
        backend
            .confirm_shipment_signoff(ConfirmShipmentSignoffInput {
                shipment_id,
                expected_version: version,
                signed_at: signed_at.trim().into(),
                idempotency_key: new_id().to_string(),
            })
            .await
            .map(|_| ())
    });
    finish_action(wb, "确认签收", result, true);
    cx.notify();
}

fn open_exception(app: &mut CablePilotApp, shipment_id: Uuid, cx: &mut Context<CablePilotApp>) {
    let wb = app.workbench.as_mut().unwrap();
    let description = text_of(&wb.shipment_form.exception_description, cx);
    if description.trim().is_empty() {
        wb.set_error("异常说明不能为空");
        cx.notify();
        return;
    }
    let backend = wb.backend.clone();
    let kind = wb.shipment_form.exception_type;
    let signoff_line_id = wb.shipment_form.exception_signoff_line;
    let result = wb.runtime.block_on(async move {
        backend
            .open_shipment_exception(OpenShipmentExceptionInput {
                shipment_id,
                signoff_line_id,
                exception_type: kind,
                description: description.trim().into(),
                idempotency_key: new_id().to_string(),
            })
            .await
            .map(|_| ())
    });
    finish_action(wb, "开启异常", result, true);
    cx.notify();
}

fn resolve_exception(
    app: &mut CablePilotApp,
    shipment_id: Uuid,
    exception_id: Uuid,
    version: i64,
    cx: &mut Context<CablePilotApp>,
) {
    let wb = app.workbench.as_mut().unwrap();
    let note = text_of(&wb.shipment_form.resolution_note, cx);
    if note.trim().is_empty() {
        wb.set_error("解决说明不能为空");
        cx.notify();
        return;
    }
    let backend = wb.backend.clone();
    let result = wb.runtime.block_on(async move {
        backend
            .resolve_shipment_exception(ResolveShipmentExceptionInput {
                shipment_id,
                exception_id,
                expected_version: version,
                resolution_note: note.trim().into(),
                idempotency_key: new_id().to_string(),
            })
            .await
            .map(|_| ())
    });
    finish_action(wb, "解决异常", result, true);
    cx.notify();
}

fn link_evidence(
    app: &mut CablePilotApp,
    shipment_id: Uuid,
    attachment_id: Uuid,
    cx: &mut Context<CablePilotApp>,
) {
    let wb = app.workbench.as_mut().unwrap();
    let Some(state) = selected_state(wb) else {
        wb.set_error("物流单状态已变化，请刷新");
        cx.notify();
        return;
    };
    let Some(target) = wb.shipment_form.evidence_target else {
        wb.set_error("请选择签收或异常作为凭证关联目标");
        cx.notify();
        return;
    };
    let (signoff_id, exception_id) = match target {
        EvidenceTarget::Signoff => (state.signoff.as_ref().map(|(signoff, _)| signoff.id), None),
        EvidenceTarget::Exception(id) => (None, Some(id)),
    };
    if signoff_id.is_none() && exception_id.is_none() {
        wb.set_error("凭证关联目标不存在，请刷新");
        cx.notify();
        return;
    }
    let backend = wb.backend.clone();
    let result = wb.runtime.block_on(async move {
        backend
            .link_shipment_evidence(LinkShipmentEvidenceInput {
                shipment_id,
                attachment_id,
                signoff_id,
                exception_id,
                idempotency_key: new_id().to_string(),
            })
            .await
            .map(|_| ())
    });
    finish_action(wb, "关联凭证", result, true);
    cx.notify();
}

fn evidence_current(form: &ShipmentsForm, source_id: Uuid, generation: u64) -> bool {
    form.evidence_source == Some(source_id) && form.evidence_generation == generation
}

fn start_evidence_load(wb: &mut Workbench, source_id: Uuid, cx: &mut Context<CablePilotApp>) {
    let generation = wb.shipment_form.evidence_generation;
    let backend = wb.backend.clone();
    let runtime = wb.runtime.clone();
    cx.spawn(async move |view, cx| {
        let result = cx
            .background_spawn(runtime.spawn(async move {
                backend
                    .list_attachments(AttachmentSourceType::SalesDelivery, source_id)
                    .await
            }))
            .await
            .unwrap_or_else(|error| Err(AppError::Storage(format!("附件任务异常：{error}"))));
        let _ = view.update(cx, |app, cx| {
            if let Some(wb) = app.workbench.as_mut() {
                let form = &mut wb.shipment_form;
                if evidence_current(form, source_id, generation) {
                    form.evidence_loading = false;
                    form.evidence_busy = false;
                    match result {
                        Ok(items) => form.evidence_items = items,
                        Err(error) => wb.set_error(format!("加载交付附件失败：{error}")),
                    }
                }
            }
            cx.notify();
            true
        });
    })
    .detach();
}

fn upload_evidence(app: &mut CablePilotApp, source_id: Uuid, cx: &mut Context<CablePilotApp>) {
    let wb = app.workbench.as_mut().unwrap();
    if !wb.access.can(permission::INVENTORY_ISSUE) || !wb.access.can(permission::SALES_MANAGE) {
        wb.set_error("上传交付凭证需要出库与销售管理权限");
        cx.notify();
        return;
    }
    if let Some(request) = wb.shipment_form.evidence_pending.request() {
        start_evidence_upload(app, request, source_id, cx);
        return;
    }
    let generation = wb.shipment_form.evidence_generation;
    wb.shipment_form.evidence_busy = true;
    let backend = wb.backend.clone();
    let runtime = wb.runtime.clone();
    cx.notify();
    cx.spawn(async move |view, cx| {
        let picked = rfd::AsyncFileDialog::new()
            .set_title("选择物流异常凭证")
            .add_filter(
                "支持的附件",
                &["pdf", "png", "jpg", "jpeg", "webp", "xlsx", "csv", "txt"],
            )
            .pick_file()
            .await;
        let Some(picked) = picked else {
            let _ = view.update(cx, |app, cx| {
                if let Some(wb) = app.workbench.as_mut() {
                    if evidence_current(&wb.shipment_form, source_id, generation) {
                        wb.shipment_form.evidence_busy = false;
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
                        if evidence_current(&wb.shipment_form, source_id, generation) {
                            wb.shipment_form.evidence_busy = false;
                            wb.set_error("凭证文件名不是有效 UTF-8");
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
                    .map_err(|error| AppError::Storage(format!("读取凭证失败：{error}")))
            }))
            .await
            .unwrap_or_else(|error| Err(AppError::Storage(format!("读取任务异常：{error}"))));
        let content = match read {
            Ok(content) => content,
            Err(error) => {
                let _ = view.update(cx, |app, cx| {
                    if let Some(wb) = app.workbench.as_mut() {
                        if evidence_current(&wb.shipment_form, source_id, generation) {
                            wb.shipment_form.evidence_busy = false;
                        }
                        wb.set_error(error.to_string());
                    }
                    cx.notify();
                    true
                });
                return;
            }
        };
        let Some(mime) = mime_for_name(&original_name) else {
            let _ = view.update(cx, |app, cx| {
                if let Some(wb) = app.workbench.as_mut() {
                    if evidence_current(&wb.shipment_form, source_id, generation) {
                        wb.shipment_form.evidence_busy = false;
                    }
                    wb.set_error("凭证扩展名不受支持");
                }
                cx.notify();
                true
            });
            return;
        };
        if let Err(error) = validate_attachment_file(&original_name, mime, &content) {
            let _ = view.update(cx, |app, cx| {
                if let Some(wb) = app.workbench.as_mut() {
                    if evidence_current(&wb.shipment_form, source_id, generation) {
                        wb.shipment_form.evidence_busy = false;
                    }
                    wb.set_error(format!("凭证校验失败：{error}"));
                }
                cx.notify();
                true
            });
            return;
        }
        let request = UploadAttachmentInput {
            source_type: AttachmentSourceType::SalesDelivery,
            source_id,
            original_name,
            declared_mime: mime.into(),
            visibility: AttachmentVisibility::Organization,
            idempotency_key: String::new(),
            content,
        };
        let prepared = view.update(cx, |app, cx| {
            let wb = app.workbench.as_mut().unwrap();
            let prepared = evidence_current(&wb.shipment_form, source_id, generation)
                .then(|| wb.shipment_form.evidence_pending.prepare(request));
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
            .unwrap_or_else(|error| Err(AppError::Storage(format!("上传任务异常：{error}"))));
        let _ = view.update(cx, |app, cx| {
            if let Some(wb) = app.workbench.as_mut() {
                let form = &mut wb.shipment_form;
                if evidence_current(form, source_id, generation) {
                    form.evidence_busy = false;
                    match result {
                        Ok(attachment) => {
                            form.evidence_pending.clear();
                            form.evidence_items.push(attachment);
                            wb.set_notice("凭证已上传，请选择关联目标后点击关联");
                        }
                        Err(AppError::Storage(error)) => {
                            wb.set_error(format!("上传结果未确认（{error}），请重试原上传请求"))
                        }
                        Err(error) => {
                            form.evidence_pending.clear();
                            wb.set_error(format!("上传凭证失败：{error}"));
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

fn start_evidence_upload(
    app: &mut CablePilotApp,
    request: UploadAttachmentInput,
    source_id: Uuid,
    cx: &mut Context<CablePilotApp>,
) {
    let wb = app.workbench.as_mut().unwrap();
    let generation = wb.shipment_form.evidence_generation;
    wb.shipment_form.evidence_busy = true;
    let backend = wb.backend.clone();
    let runtime = wb.runtime.clone();
    cx.notify();
    cx.spawn(async move |view, cx| {
        let result = cx
            .background_spawn(
                runtime.spawn(async move { backend.upload_attachment(request).await }),
            )
            .await
            .unwrap_or_else(|error| Err(AppError::Storage(format!("上传任务异常：{error}"))));
        let _ = view.update(cx, |app, cx| {
            if let Some(wb) = app.workbench.as_mut() {
                let form = &mut wb.shipment_form;
                if evidence_current(form, source_id, generation) {
                    form.evidence_busy = false;
                    match result {
                        Ok(attachment) => {
                            form.evidence_pending.clear();
                            form.evidence_items.push(attachment);
                            wb.set_notice("凭证已上传，请选择关联目标后点击关联");
                        }
                        Err(AppError::Storage(error)) => {
                            wb.set_error(format!("上传结果未确认（{error}），请重试原上传请求"))
                        }
                        Err(error) => {
                            form.evidence_pending.clear();
                            wb.set_error(format!("上传凭证失败：{error}"));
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
    match name.rsplit_once('.')?.1.to_ascii_lowercase().as_str() {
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
