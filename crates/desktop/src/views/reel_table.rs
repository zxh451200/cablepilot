//! 盘号库存页：虚拟化表格展示全部盘号，每行带常用操作入口。

use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::rc::Rc;

use crate::app::CablePilotApp;
use crate::theme::{self, color};
use crate::workbench::{Tab, Workbench};
use cablepilot_core::domain::ids::{ReelId, SkuId};
use cablepilot_core::domain::location::WarehouseLocation;
use cablepilot_core::domain::master::Sku;
use cablepilot_core::domain::reel::{CableReel, QualityStatus, ReelStatus};
use gpui_kit::component::button::*;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::table::{
    Column, ColumnSort, DataTable, TableDelegate, TableEvent, TableSelection, TableState,
};
use gpui_kit::component::Sizable as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_decimal::Decimal;

const DATA_COLUMNS: usize = 10;
const ACTIONS_COLUMN: usize = DATA_COLUMNS;
const COLUMN_NAMES: [&str; 11] = [
    "盘号",
    "商品",
    "批次",
    "原始(m)",
    "剩余(m)",
    "可用(m)",
    "预留(m)",
    "剩余成本",
    "状态",
    "当前库位",
    "操作",
];

pub(crate) fn reel_location_label(reel: &CableReel, locations: &[WarehouseLocation]) -> String {
    reel.location_id
        .and_then(|id| locations.iter().find(|location| location.id == id))
        .map(|location| format!("{} · {}", location.code, location.name))
        .unwrap_or_else(|| "未分配".into())
}

/// 可出库的可用长度：只有已放行且未被冻结、隔离或作废的盘才计入。
fn available_stock_length(reel: &CableReel) -> Decimal {
    if reel.quality_status == QualityStatus::Released
        && matches!(
            reel.status,
            ReelStatus::Available | ReelStatus::Reserved | ReelStatus::Picking
        )
    {
        reel.available_length().value()
    } else {
        Decimal::ZERO
    }
}

/// Workbench 持有的盘号表格状态。
///
/// `table` 与 `filter` 公开给工作台布局；输入变化通过订阅直接刷新 delegate，
/// 不经过额外事件总线。
pub struct ReelTableState {
    pub table: Entity<TableState<ReelTableDelegate>>,
    pub filter: Entity<InputState>,
    _filter_subscription: Subscription,
    _selection_subscription: Subscription,
}

impl ReelTableState {
    pub fn new(
        reels: &[CableReel],
        skus: &[Sku],
        locations: &[WarehouseLocation],
        window: &mut Window,
        cx: &mut Context<CablePilotApp>,
    ) -> Self {
        let filter =
            cx.new(|cx| InputState::new(window, cx).placeholder("筛选盘号、商品、批次或状态"));
        let root = cx.weak_entity();
        let selected_reel = Rc::new(RefCell::new(None));
        let table = cx.new(|cx| {
            TableState::new(
                ReelTableDelegate::new(reels, skus, locations, root.clone(), selected_reel.clone()),
                window,
                cx,
            )
            .row_selectable(true)
            .col_selectable(false)
            .col_movable(false)
        });

        let subscription_filter = filter.clone();
        let subscription_table = table.clone();
        let subscription = cx.subscribe(&filter, move |_, _, event: &InputEvent, cx| {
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

        let selection_reel = selected_reel.clone();
        let subscription_selection = cx.subscribe(
            &table,
            move |_, table, event: &TableEvent, cx| match event {
                TableEvent::SelectRow(row_ix) => {
                    let table = table.clone();
                    let selection_reel = selection_reel.clone();
                    let row_ix = *row_ix;
                    cx.defer(move |cx| {
                        *selection_reel.borrow_mut() =
                            table.read(cx).delegate().reel(row_ix).map(|reel| reel.id);
                    });
                }
                TableEvent::ClearSelection => *selection_reel.borrow_mut() = None,
                _ => {}
            },
        );

        Self {
            table,
            filter,
            _filter_subscription: subscription,
            _selection_subscription: subscription_selection,
        }
    }

    /// 用工作台最新数据更新 delegate，并保留筛选和排序设置。
    pub fn sync(
        &self,
        reels: &[CableReel],
        skus: &[Sku],
        locations: &[WarehouseLocation],
        cx: &mut Context<CablePilotApp>,
    ) {
        let query = self.filter.read(cx).value().to_string();
        if self
            .table
            .read(cx)
            .delegate()
            .matches_data(reels, skus, locations, &query)
        {
            return;
        }

        self.table.update(cx, |table, cx| {
            let selected_reel = table
                .selected_row()
                .and_then(|row_ix| table.delegate().reel(row_ix).map(|reel| reel.id));

            table
                .delegate_mut()
                .replace_data(reels, skus, locations, query);
            if let Some(selected_reel) = selected_reel {
                if let Some(row_ix) = table
                    .delegate()
                    .rows
                    .iter()
                    .position(|&reel_ix| table.delegate().reels[reel_ix].id == selected_reel)
                {
                    if table.selected_row() != Some(row_ix) {
                        table.set_selected_row(row_ix, cx);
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

pub fn render_reels_tab(
    app: &mut CablePilotApp,
    window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let wb = app.workbench.as_mut().expect("工作台未初始化");
    let Workbench {
        reels,
        skus,
        warehouse_locations,
        reel_table,
        ..
    } = wb;

    if reel_table.is_none() {
        *reel_table = Some(ReelTableState::new(
            reels,
            skus,
            warehouse_locations,
            window,
            cx,
        ));
    }
    let reel_table = reel_table.as_ref().unwrap();
    reel_table.sync(reels, skus, warehouse_locations, cx);

    let total_remaining: Decimal = reels.iter().map(|r| r.remaining_length.value()).sum();
    let total_available: Decimal = reels.iter().map(available_stock_length).sum();
    let shown_rows = reel_table.table.read(cx).delegate().rows_count(cx);

    div()
        .size_full()
        .flex()
        .flex_col()
        .bg(color(theme::SURFACE))
        .child(
            div()
                .w_full()
                .h(px(34.))
                .flex_shrink_0()
                .flex()
                .flex_row()
                .items_center()
                .gap_3()
                .px_2()
                .border_b_1()
                .border_color(color(theme::BORDER))
                .child(
                    div()
                        .flex_shrink_0()
                        .text_xs()
                        .text_color(color(theme::TEXT_SECONDARY))
                        .child(format!(
                            "显示 {shown_rows} / 共 {} 盘 · 剩余 {} 米 · 可用 {} 米",
                            reels.len(),
                            total_remaining.normalize(),
                            total_available.normalize(),
                        )),
                )
                .child(
                    div().flex_1().min_w_0().flex().justify_end().child(
                        Input::new(&reel_table.filter)
                            .w_full()
                            .max_w(px(280.))
                            .h(px(26.))
                            .text_sm()
                            .cleanable(true)
                            .aria_label("筛选盘号库存"),
                    ),
                ),
        )
        // DataTable 需要有界高度，内部 uniform_list 才会按可见范围虚拟渲染。
        .child(
            div().w_full().flex_1().min_h_0().child(
                DataTable::new(&reel_table.table)
                    .small()
                    .stripe(false)
                    .bordered(true)
                    .header_row_height(px(28.)),
            ),
        )
        .into_any_element()
}

pub struct ReelTableDelegate {
    reels: Vec<CableReel>,
    /// 当前显示行在 `reels` 中的索引；筛选和排序只重排这个轻量索引表。
    rows: Vec<usize>,
    sku_codes: HashMap<SkuId, String>,
    sku_names: HashMap<SkuId, String>,
    locations: Vec<WarehouseLocation>,
    filter: String,
    sort_column: Option<usize>,
    sort: ColumnSort,
    root: WeakEntity<CablePilotApp>,
    selected_reel: Rc<RefCell<Option<ReelId>>>,
}

impl ReelTableDelegate {
    fn new(
        reels: &[CableReel],
        skus: &[Sku],
        locations: &[WarehouseLocation],
        root: WeakEntity<CablePilotApp>,
        selected_reel: Rc<RefCell<Option<ReelId>>>,
    ) -> Self {
        let mut this = Self {
            reels: Vec::new(),
            rows: Vec::new(),
            sku_codes: HashMap::new(),
            sku_names: HashMap::new(),
            locations: locations.to_vec(),
            filter: String::new(),
            sort_column: None,
            sort: ColumnSort::Default,
            root,
            selected_reel,
        };
        this.replace_data(reels, skus, locations, String::new());
        this
    }

    fn reel(&self, row_ix: usize) -> Option<&CableReel> {
        self.rows.get(row_ix).map(|&reel_ix| &self.reels[reel_ix])
    }

    fn replace_data(
        &mut self,
        reels: &[CableReel],
        skus: &[Sku],
        locations: &[WarehouseLocation],
        filter: String,
    ) {
        self.reels = reels.to_vec();
        self.locations = locations.to_vec();
        self.sku_codes = skus.iter().map(|sku| (sku.id, sku.code.clone())).collect();
        self.sku_names = skus.iter().map(|sku| (sku.id, sku.name.clone())).collect();
        self.filter = filter;
        self.rebuild_rows();
    }

    fn set_filter(&mut self, filter: String) {
        if self.filter != filter {
            self.filter = filter;
            self.rebuild_rows();
        }
    }

    fn matches_data(
        &self,
        reels: &[CableReel],
        skus: &[Sku],
        locations: &[WarehouseLocation],
        filter: &str,
    ) -> bool {
        self.reels.as_slice() == reels
            && self.locations.as_slice() == locations
            && self.filter == filter
            && self.sku_codes.len() == skus.len()
            && self.sku_names.len() == skus.len()
            && skus.iter().all(|sku| {
                self.sku_codes.get(&sku.id) == Some(&sku.code)
                    && self.sku_names.get(&sku.id) == Some(&sku.name)
            })
    }

    fn rebuild_rows(&mut self) {
        let needle = self.filter.trim().to_lowercase();
        self.rows = self
            .reels
            .iter()
            .enumerate()
            .filter(|(_, reel)| {
                if needle.is_empty() {
                    return true;
                }
                let matches = |text: &str| text.to_lowercase().contains(&needle);
                matches(&reel.reel_code)
                    || matches(
                        self.sku_codes
                            .get(&reel.sku_id)
                            .map(String::as_str)
                            .unwrap_or_default(),
                    )
                    || matches(
                        self.sku_names
                            .get(&reel.sku_id)
                            .map(String::as_str)
                            .unwrap_or_default(),
                    )
                    || matches(reel.lot_code.as_deref().unwrap_or_default())
                    || matches(&reel.original_length.to_string())
                    || matches(&reel.remaining_length.to_string())
                    || matches(&available_stock_length(reel).to_string())
                    || matches(&reel.reserved_length.to_string())
                    || matches(&reel.remaining_cost_value.to_string())
                    || matches(reel.status.as_code())
                    || matches(&reel_location_label(reel, &self.locations))
            })
            .map(|(reel_ix, _)| reel_ix)
            .collect();

        if let (Some(column), sort) = (self.sort_column, self.sort) {
            if sort != ColumnSort::Default {
                let reels = &self.reels;
                let sku_codes = &self.sku_codes;
                self.rows.sort_by(|&left, &right| {
                    let ordering = compare_reels(
                        &reels[left],
                        &reels[right],
                        sku_codes,
                        &self.locations,
                        column,
                    );
                    if sort == ColumnSort::Descending {
                        ordering.reverse()
                    } else {
                        ordering
                    }
                    .then_with(|| reels[left].reel_code.cmp(&reels[right].reel_code))
                    .then_with(|| reels[left].id.cmp(&reels[right].id))
                });
            }
        }
    }

    fn cell_text(&self, reel: &CableReel, col_ix: usize) -> String {
        match col_ix {
            0 => reel.reel_code.clone(),
            1 => self
                .sku_codes
                .get(&reel.sku_id)
                .cloned()
                .unwrap_or_default(),
            2 => reel.lot_code.clone().unwrap_or_default(),
            3 => reel.original_length.to_string(),
            4 => reel.remaining_length.to_string(),
            5 => available_stock_length(reel).to_string(),
            6 => reel.reserved_length.to_string(),
            7 => reel.remaining_cost_value.to_string(),
            8 => reel.status.as_code().to_string(),
            9 => reel_location_label(reel, &self.locations),
            _ => String::new(),
        }
    }
}

impl TableDelegate for ReelTableDelegate {
    fn columns_count(&self, _: &App) -> usize {
        COLUMN_NAMES.len()
    }

    fn rows_count(&self, _: &App) -> usize {
        self.rows.len()
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        let Some(&name) = COLUMN_NAMES.get(col_ix) else {
            return Column::new("", "");
        };

        if col_ix == ACTIONS_COLUMN {
            return Column::new("actions", name)
                .width(px(440.))
                .resizable(false)
                .movable(false)
                .selectable(false);
        }

        let column = Column::new(name, name).sortable();
        match col_ix {
            0 => column.width(px(150.)).fixed_left(),
            1 => column.width(px(150.)),
            2 => column.width(px(130.)),
            3..=7 => column.width(px(105.)).text_right(),
            8 => column.width(px(110.)),
            9 => column.width(px(170.)),
            _ => column,
        }
    }

    fn perform_sort(
        &mut self,
        col_ix: usize,
        sort: ColumnSort,
        window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) {
        if col_ix >= DATA_COLUMNS {
            return;
        }
        let table = cx.entity();
        let selected_reel = *self.selected_reel.borrow();
        self.sort_column = Some(col_ix);
        self.sort = sort;
        self.rebuild_rows();

        let Some(reel_id) = selected_reel else {
            return;
        };
        let row_ix = self
            .rows
            .iter()
            .position(|&reel_ix| self.reels[reel_ix].id == reel_id);
        window.defer(cx, move |_, cx| {
            table.update(cx, |table, cx| {
                if let Some(row_ix) = row_ix {
                    if table.selected_row() != Some(row_ix) {
                        table.set_selected_row(row_ix, cx);
                    }
                } else if table.selection() != TableSelection::None {
                    table.clear_selection(cx);
                }
            });
        });
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let Some(reel) = self.reel(row_ix) else {
            return div().into_any_element();
        };

        if col_ix == ACTIONS_COLUMN {
            return reel_actions(reel, &self.root, cx).into_any_element();
        }

        div()
            .w_full()
            .when((3..=7).contains(&col_ix), |this| this.text_right())
            .child(self.cell_text(reel, col_ix))
            .into_any_element()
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
            .child(if self.reels.is_empty() {
                "还没有盘号。去“商品资料”建商品，再到“采购入库”登记盘号。"
            } else {
                "没有符合筛选条件的盘号。"
            })
    }

    fn cell_text(&self, row_ix: usize, col_ix: usize, _: &App) -> String {
        self.reel(row_ix)
            .map(|reel| self.cell_text(reel, col_ix))
            .unwrap_or_default()
    }
}

fn compare_reels(
    left: &CableReel,
    right: &CableReel,
    sku_codes: &HashMap<SkuId, String>,
    locations: &[WarehouseLocation],
    col_ix: usize,
) -> Ordering {
    match col_ix {
        0 => left.reel_code.cmp(&right.reel_code),
        1 => sku_codes
            .get(&left.sku_id)
            .cmp(&sku_codes.get(&right.sku_id)),
        2 => left.lot_code.cmp(&right.lot_code),
        3 => left.original_length.cmp(&right.original_length),
        4 => left.remaining_length.cmp(&right.remaining_length),
        5 => available_stock_length(left).cmp(&available_stock_length(right)),
        6 => left.reserved_length.cmp(&right.reserved_length),
        7 => left.remaining_cost_value.cmp(&right.remaining_cost_value),
        8 => left.status.as_code().cmp(right.status.as_code()),
        9 => reel_location_label(left, locations).cmp(&reel_location_label(right, locations)),
        _ => Ordering::Equal,
    }
}

#[derive(Clone, Copy)]
enum ReelAction {
    Cut,
    IssueWhole,
    Adjust,
    Trace,
    Reserve,
    Transfer,
    Freeze,
}

fn reel_actions(
    reel: &CableReel,
    root: &WeakEntity<CablePilotApp>,
    cx: &mut Context<TableState<ReelTableDelegate>>,
) -> impl IntoElement {
    let reel_id = reel.id;
    let freeze_label = if reel.status == ReelStatus::Frozen {
        "解冻"
    } else {
        "冻结"
    };
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap_1()
        .child(reel_action_button(
            reel_id,
            root,
            cx,
            ReelAction::Cut,
            "零切",
        ))
        .child(reel_action_button(
            reel_id,
            root,
            cx,
            ReelAction::IssueWhole,
            "整盘出库",
        ))
        .child(reel_action_button(
            reel_id,
            root,
            cx,
            ReelAction::Adjust,
            "盘点",
        ))
        .child(reel_action_button(
            reel_id,
            root,
            cx,
            ReelAction::Trace,
            "追溯",
        ))
        .child(reel_action_button(
            reel_id,
            root,
            cx,
            ReelAction::Reserve,
            "预留",
        ))
        .child(reel_action_button(
            reel_id,
            root,
            cx,
            ReelAction::Transfer,
            "移库",
        ))
        .child(reel_action_button(
            reel_id,
            root,
            cx,
            ReelAction::Freeze,
            freeze_label,
        ))
}

fn reel_action_button(
    reel_id: ReelId,
    root: &WeakEntity<CablePilotApp>,
    cx: &mut Context<TableState<ReelTableDelegate>>,
    kind: ReelAction,
    label: &'static str,
) -> Button {
    let root = root.clone();
    Button::new(SharedString::from(format!("row-{label}-{reel_id}")))
        .ghost()
        .compact()
        .label(label)
        .on_click(cx.listener(move |_, _, _, cx| {
            cx.stop_propagation();
            let _ = root.update(cx, |app, cx| open_reel_action(app, reel_id, kind, cx));
        }))
}

fn open_reel_action(
    app: &mut CablePilotApp,
    reel_id: ReelId,
    action: ReelAction,
    cx: &mut Context<CablePilotApp>,
) {
    let tab = {
        let wb = app.workbench.as_mut().unwrap();
        if matches!(action, ReelAction::Transfer)
            && !wb
                .access
                .can(cablepilot_core::domain::identity::permission::INVENTORY_VIEW)
        {
            wb.set_error("当前账号无权查看库位");
            return;
        }
        if wb.reserve.has_pending_inventory() {
            wb.set_error("上次库存操作结果尚未确认，请先刷新并重试原操作");
            cx.notify();
            return;
        }
        let tab = match action {
            ReelAction::Cut => {
                wb.cut.selected_reel = Some(reel_id);
                Tab::Cut
            }
            ReelAction::IssueWhole => {
                wb.issue.selected_reel = Some(reel_id);
                Tab::IssueWhole
            }
            ReelAction::Adjust | ReelAction::Trace => {
                wb.trace.selected_reel = Some(reel_id);
                wb.trace.events = None;
                wb.trace.reconciliation = None;
                Tab::Trace
            }
            ReelAction::Reserve => {
                wb.reserve.selected_reel = Some(reel_id);
                wb.reserve.inventory_action = None;
                Tab::Reserve
            }
            ReelAction::Transfer => {
                let reel = wb.reels.iter().find(|reel| reel.id == reel_id).cloned();
                wb.locations_form.selected_reel = Some(reel_id);
                wb.locations_form.warehouse_id = reel.as_ref().map(|reel| reel.warehouse_id);
                Tab::Locations
            }
            ReelAction::Freeze => {
                wb.reserve.selected_reel = Some(reel_id);
                wb.reserve.inventory_action =
                    Some(crate::views::reserve::ReelInventoryAction::Freeze);
                Tab::Reserve
            }
        };
        wb.error = None;
        wb.notice = None;
        tab
    };
    app.open_tab(tab);
    cx.notify();
}

#[cfg(test)]
mod tests {
    use super::{
        available_stock_length, reel_location_label, CableReel, QualityStatus, ReelStatus,
    };
    use cablepilot_core::domain::ids::new_id;
    use cablepilot_core::domain::location::{WarehouseLocation, WarehouseRack};
    use cablepilot_core::domain::quantity::{Meters, Money};
    use cablepilot_core::domain::reel::NewReel;
    use rust_decimal::Decimal;

    fn test_reel() -> CableReel {
        CableReel::receive(NewReel {
            tenant_id: new_id(),
            sku_id: new_id(),
            warehouse_id: new_id(),
            location_id: None,
            reel_code: "R-AVAILABLE".into(),
            lot_code: None,
            length: Meters::new(Decimal::from(100), "m").unwrap(),
            cost_value: Money::new(Decimal::from(1000), "CNY").unwrap(),
            quality_status: QualityStatus::Released,
        })
        .unwrap()
    }

    #[::core::prelude::v1::test]
    fn location_column_resolves_current_location_and_legacy_none() {
        let mut reel = test_reel();
        assert_eq!(reel_location_label(&reel, &[]), "未分配");
        let rack = WarehouseRack::new(reel.tenant_id, new_id(), reel.warehouse_id, "A").unwrap();
        let location = WarehouseLocation::new(
            rack.tenant_id,
            rack.organization_id,
            rack.warehouse_id,
            &rack,
            "A-01",
        )
        .unwrap();
        reel.location_id = Some(location.id);
        assert_eq!(
            reel_location_label(&reel, std::slice::from_ref(&location)),
            "A-01 · A-01"
        );
    }

    #[::core::prelude::v1::test]
    fn available_stock_excludes_frozen_quarantined_and_terminal_reels() {
        let mut reel = test_reel();
        reel.reserved_length = Meters::new(Decimal::from(25), "m").unwrap();
        for status in [
            ReelStatus::Available,
            ReelStatus::Reserved,
            ReelStatus::Picking,
        ] {
            reel.status = status;
            assert_eq!(available_stock_length(&reel), Decimal::from(75));
        }
        for status in [
            ReelStatus::Frozen,
            ReelStatus::Quarantined,
            ReelStatus::Empty,
            ReelStatus::Scrapped,
            ReelStatus::InTransit,
        ] {
            reel.status = status;
            assert_eq!(available_stock_length(&reel), Decimal::ZERO);
        }
    }

    #[::core::prelude::v1::test]
    fn available_stock_requires_released_quality() {
        let mut reel = test_reel();
        for quality in [
            QualityStatus::Pending,
            QualityStatus::Quarantined,
            QualityStatus::Rejected,
        ] {
            reel.quality_status = quality;
            assert_eq!(available_stock_length(&reel), Decimal::ZERO);
        }
        reel.quality_status = QualityStatus::Released;
        assert_eq!(available_stock_length(&reel), Decimal::from(100));
    }

    #[::core::prelude::v1::test]
    fn available_stock_never_returns_a_negative_balance() {
        let mut reel = test_reel();
        reel.reserved_length = Meters::new(Decimal::from(120), "m").unwrap();
        assert_eq!(available_stock_length(&reel), Decimal::ZERO);
    }
}
