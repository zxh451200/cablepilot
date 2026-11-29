//! 报表页：筛选、经营汇总、四类明细与 CSV 导出。
//!
//! 数据来自工作台缓存。销售/采购按单据日期，财务按到期日，库存是当前时点快照。

use crate::app::CablePilotApp;
use crate::theme::{self, color};
use crate::workbench::{field, section_title, Workbench};
use cablepilot_core::domain::ids::{PartnerId, SkuId, WarehouseId};
use cablepilot_core::domain::master::Sku;
use cablepilot_core::domain::partner::{BusinessPartner, PartnerType};
use cablepilot_core::domain::purchase::{
    FinanceDirection, FinanceDocument, FinanceStatus, GoodsReceipt, GoodsReceiptLine,
    GoodsReceiptStatus, PurchaseOrder, PurchaseOrderLine, PurchaseOrderStatus,
};
use cablepilot_core::domain::reel::{CableReel, QualityStatus, ReelStatus};
use cablepilot_core::domain::sales::{SalesOrder, SalesOrderLine, SalesOrderStatus};
use gpui_kit::component::button::*;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_decimal::Decimal;
use time::{Date, Month};
use uuid::Uuid;

/// 报表筛选状态。输入框 Entity 在首次渲染时创建。
#[derive(Default)]
pub struct ReportForm {
    date_from: Option<Entity<InputState>>,
    date_to: Option<Entity<InputState>>,
    sku_query: Option<Entity<InputState>>,
    _date_from_subscription: Option<Subscription>,
    _date_to_subscription: Option<Subscription>,
    _sku_query_subscription: Option<Subscription>,
    warehouse_id: Option<WarehouseId>,
    customer_id: Option<PartnerId>,
    supplier_id: Option<PartnerId>,
    sku_id: Option<SkuId>,
}

impl ReportForm {
    pub fn ensure(&mut self, window: &mut Window, cx: &mut Context<CablePilotApp>) {
        if self.date_from.is_none() {
            let state = cx.new(|cx| InputState::new(window, cx).placeholder("YYYY-MM-DD，可留空"));
            self._date_from_subscription = Some(subscribe_filter(cx, &state));
            self.date_from = Some(state);
        }
        if self.date_to.is_none() {
            let state = cx.new(|cx| InputState::new(window, cx).placeholder("YYYY-MM-DD，可留空"));
            self._date_to_subscription = Some(subscribe_filter(cx, &state));
            self.date_to = Some(state);
        }
        if self.sku_query.is_none() {
            let state = cx.new(|cx| InputState::new(window, cx).placeholder("筛选商品编码或名称"));
            self._sku_query_subscription = Some(subscribe_filter(cx, &state));
            self.sku_query = Some(state);
        }
    }
}

fn subscribe_filter(cx: &mut Context<CablePilotApp>, state: &Entity<InputState>) -> Subscription {
    cx.subscribe(state, move |_, _, event: &InputEvent, cx| {
        if matches!(event, InputEvent::Change) {
            cx.notify();
        }
    })
}

#[derive(Debug, Clone, Copy, Default)]
struct DateRange {
    start: Option<Date>,
    end: Option<Date>,
}

impl DateRange {
    fn is_active(self) -> bool {
        self.start.is_some() || self.end.is_some()
    }
}

#[derive(Clone, Default)]
struct ReportFilters {
    dates: DateRange,
    warehouse_id: Option<WarehouseId>,
    customer_id: Option<PartnerId>,
    supplier_id: Option<PartnerId>,
    sku_id: Option<SkuId>,
    sku_query: String,
}

impl ReportFilters {
    fn has_sku_filter(&self) -> bool {
        self.sku_id.is_some() || !self.sku_query.trim().is_empty()
    }
}

#[derive(Default)]
struct SalesSummary {
    order_count: usize,
    delivered_amount: Decimal,
    open_amount: Decimal,
}

#[derive(Default)]
struct PurchaseSummary {
    order_count: usize,
    received_amount: Decimal,
    in_transit_amount: Decimal,
}

#[derive(Default)]
struct InventorySummary {
    reel_count: usize,
    remaining_length: Decimal,
    remaining_cost: Decimal,
}

#[derive(Default)]
struct FinanceSummary {
    receivable_open: Decimal,
    payable_open: Decimal,
}

struct SummaryRow {
    group: &'static str,
    label: &'static str,
    value: String,
}

#[derive(Default)]
struct DetailTable {
    title: &'static str,
    headers: &'static [&'static str],
    /// `None` 表示占用剩余宽度；其余为固定像素宽度。
    widths: &'static [Option<f32>],
    rows: Vec<Vec<String>>,
}

#[derive(Default)]
struct ReportData {
    filter_rows: Vec<Vec<String>>,
    summary: Vec<SummaryRow>,
    sales: DetailTable,
    purchase: DetailTable,
    inventory: DetailTable,
    finance: DetailTable,
}

const REPORT_NOTES: &[&str] = &[
    "销售和采购按单据日期筛选；财务按到期日筛选。取消销售/采购订单不纳入汇总与明细。",
    "库存为当前时点快照，不按单据日期过滤；在库盘数不含已空盘和已报废盘。",
    "财务到期日为空的单据仅在日期范围为全部时显示；设置日期范围后会被排除。",
    "已交付金额按已交付数量乘行单价；已收货金额取已过账收货行实际成本，不作估算。",
    "已收货金额按关联采购单日期归集；无关联采购单的现货直收没有单据日期，设置日期范围后排除。",
    "财务商品筛选按来源行精确匹配；跨商品收货单无法可靠拆分金额时整单排除。",
];

pub fn render(
    app: &mut CablePilotApp,
    window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let Some(wb) = app.workbench.as_mut() else {
        return div().into_any_element();
    };
    wb.report_form.ensure(window, cx);

    let filters = filters_from_form(&wb.report_form, cx);
    let data = filters
        .as_ref()
        .ok()
        .map(|filters| build_report(wb, filters));
    let date_error = filters.as_ref().err().cloned();

    let mut page = div()
        .flex()
        .flex_col()
        .gap_2()
        .text_size(px(13.))
        .child(section_title("报表筛选"))
        .child(render_filters(wb, window, cx));

    if let Some(error) = date_error {
        page = page.child(
            div()
                .px_2()
                .py_1()
                .text_color(color(theme::WARNING))
                .child(error),
        );
    }

    let Some(data) = data else {
        return page.into_any_element();
    };

    let mut summary = div()
        .flex()
        .flex_col()
        .border_1()
        .border_color(color(theme::BORDER))
        .child(summary_row("类别", "指标", "数值".to_string(), true));
    for row in &data.summary {
        summary = summary.child(summary_row(row.group, row.label, row.value.clone(), false));
    }

    page = page
        .child(section_title("经营汇总"))
        .child(summary)
        .child(report_notes());

    for table in [&data.sales, &data.purchase, &data.inventory, &data.finance] {
        page = page
            .child(detail_heading(table.title, table.rows.len()))
            .child(detail_table(table));
    }
    page.into_any_element()
}

fn render_filters(
    wb: &Workbench,
    _window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let form = &wb.report_form;
    let date_from = form.date_from.clone();
    let date_to = form.date_to.clone();
    let sku_query = form.sku_query.clone();
    let warehouse_id = form.warehouse_id;
    let customer_id = form.customer_id;
    let supplier_id = form.supplier_id;
    let sku_id = form.sku_id;

    let customers: Vec<(PartnerId, String)> = wb
        .partners
        .iter()
        .filter(|partner| {
            matches!(
                partner.partner_type,
                PartnerType::Customer | PartnerType::Both
            )
        })
        .map(|partner| {
            (
                partner.id,
                format!("{} ({})", partner.display_name, partner.partner_code),
            )
        })
        .collect();
    let suppliers: Vec<(PartnerId, String)> = wb
        .partners
        .iter()
        .filter(|partner| {
            matches!(
                partner.partner_type,
                PartnerType::Supplier | PartnerType::Both
            )
        })
        .map(|partner| {
            (
                partner.id,
                format!("{} ({})", partner.display_name, partner.partner_code),
            )
        })
        .collect();
    let skus: Vec<(SkuId, String)> = wb
        .skus
        .iter()
        .map(|sku| (sku.id, format!("{} · {}", sku.code, sku.name)))
        .collect();
    let warehouses = vec![(
        wb.warehouse.id,
        format!("{} ({})", wb.warehouse.name, wb.warehouse.code),
    )];

    let export = Button::new("reports-export-csv")
        .primary()
        .compact()
        .label("导出 CSV")
        .on_click(cx.listener(move |app, _, _, cx| {
            let export_data = app.workbench.as_ref().and_then(|wb| {
                let filters = filters_from_form(&wb.report_form, cx).ok()?;
                Some(build_report(wb, &filters))
            });
            let Some(data) = export_data else {
                if let Some(wb) = app.workbench.as_mut() {
                    let message = filters_from_form(&wb.report_form, cx)
                        .err()
                        .unwrap_or_else(|| "无法生成报表数据".to_string());
                    wb.set_error(format!("导出失败：{message}"));
                }
                cx.notify();
                return;
            };

            // 原生保存对话框只在此按钮回调中同步调用。
            let Some(path) = rfd::FileDialog::new()
                .add_filter("CSV 表格", &["csv"])
                .set_file_name("cablepilot-report.csv")
                .save_file()
            else {
                return;
            };
            let result = std::fs::write(&path, csv_document(&data));
            if let Some(wb) = app.workbench.as_mut() {
                match result {
                    Ok(()) => wb.set_notice(format!("报表已导出：{}", path.display())),
                    Err(error) => {
                        wb.set_error(format!("报表写入失败：{}（{}）", error, path.display()))
                    }
                }
            }
            cx.notify();
        }));

    let reset_states = [date_from.clone(), date_to.clone(), sku_query.clone()];
    let reset = Button::new("reports-reset-filters")
        .ghost()
        .compact()
        .label("清空筛选")
        .on_click(cx.listener(move |app, _, window, cx| {
            for state in reset_states.iter().flatten() {
                state.update(cx, |state, state_cx| state.set_value("", window, state_cx));
            }
            if let Some(wb) = app.workbench.as_mut() {
                wb.report_form.warehouse_id = None;
                wb.report_form.customer_id = None;
                wb.report_form.supplier_id = None;
                wb.report_form.sku_id = None;
            }
            cx.notify();
        }));

    let mut date_row = div().flex().flex_row().items_center().gap_2().flex_wrap();
    if let Some(state) = &date_from {
        date_row = date_row.child(field("起始日期", state, 150.));
    }
    if let Some(state) = &date_to {
        date_row = date_row.child(field("结束日期", state, 150.));
    }
    date_row = date_row.child(export).child(reset);

    let mut sku_row = div().flex().flex_row().items_center().gap_2().flex_wrap();
    if let Some(state) = &sku_query {
        sku_row = sku_row.child(field("编码/名称", state, 250.));
    }
    sku_row = sku_row.child(
        div()
            .text_size(px(12.))
            .text_color(color(theme::TEXT_SECONDARY))
            .child("模糊筛选与下方指定商品同时生效"),
    );

    div()
        .flex()
        .flex_col()
        .gap_1()
        .p_2()
        .border_1()
        .border_color(color(theme::BORDER))
        .bg(color(theme::SURFACE))
        .child(date_row)
        .child(choice_list(
            "仓库",
            warehouses,
            warehouse_id,
            "reports-warehouse",
            cx,
            set_warehouse,
        ))
        .child(choice_list(
            "客户",
            customers,
            customer_id,
            "reports-customer",
            cx,
            set_customer,
        ))
        .child(choice_list(
            "供应商",
            suppliers,
            supplier_id,
            "reports-supplier",
            cx,
            set_supplier,
        ))
        .child(sku_row)
        .child(choice_list(
            "指定商品",
            skus,
            sku_id,
            "reports-sku",
            cx,
            set_sku,
        ))
        .child(
            div()
                .text_size(px(12.))
                .text_color(color(theme::TEXT_SECONDARY))
                .child(format!(
                    "组织：{}（当前账套，无组织清单，不提供组织筛选）",
                    wb.company.name
                )),
        )
        .into_any_element()
}

fn set_warehouse(form: &mut ReportForm, value: Option<WarehouseId>) {
    form.warehouse_id = value;
}

fn set_customer(form: &mut ReportForm, value: Option<PartnerId>) {
    form.customer_id = value;
}

fn set_supplier(form: &mut ReportForm, value: Option<PartnerId>) {
    form.supplier_id = value;
}

fn set_sku(form: &mut ReportForm, value: Option<SkuId>) {
    form.sku_id = value;
}

fn choice_list(
    label: &'static str,
    options: Vec<(Uuid, String)>,
    selected: Option<Uuid>,
    id_prefix: &'static str,
    cx: &mut Context<CablePilotApp>,
    set_value: fn(&mut ReportForm, Option<Uuid>),
) -> AnyElement {
    let mut buttons = div()
        .flex()
        .flex_1()
        .flex_row()
        .flex_wrap()
        .gap_1()
        .max_h(px(88.))
        .child(
            Button::new(SharedString::from(format!("{id_prefix}-all")))
                .label("全部")
                .compact()
                .when(selected.is_none(), |button| button.primary())
                .when(selected.is_some(), |button| button.ghost())
                .on_click(cx.listener(move |app, _, _, cx| {
                    if let Some(wb) = app.workbench.as_mut() {
                        set_value(&mut wb.report_form, None);
                    }
                    cx.notify();
                })),
        );
    for (id, text) in options {
        buttons = buttons.child(
            Button::new(SharedString::from(format!("{id_prefix}-{id}")))
                .label(text)
                .compact()
                .when(selected == Some(id), |button| button.primary())
                .when(selected != Some(id), |button| button.ghost())
                .on_click(cx.listener(move |app, _, _, cx| {
                    if let Some(wb) = app.workbench.as_mut() {
                        set_value(&mut wb.report_form, Some(id));
                    }
                    cx.notify();
                })),
        );
    }
    div()
        .flex()
        .flex_row()
        .items_start()
        .gap_2()
        .child(
            div()
                .w(px(110.))
                .flex_shrink_0()
                .pt_0p5()
                .text_size(px(12.5))
                .text_right()
                .text_color(color(theme::TEXT_SECONDARY))
                .child(label),
        )
        .child(
            buttons
                .overflow_y_scrollbar()
                .id(SharedString::from(format!("{id_prefix}-scroll"))),
        )
        .into_any_element()
}

fn input_text(state: &Option<Entity<InputState>>, cx: &Context<CablePilotApp>) -> String {
    state
        .as_ref()
        .map(|state| state.read(cx).value().to_string())
        .unwrap_or_default()
}

fn filters_from_form(
    form: &ReportForm,
    cx: &Context<CablePilotApp>,
) -> Result<ReportFilters, String> {
    Ok(ReportFilters {
        dates: parse_date_range(
            input_text(&form.date_from, cx).trim(),
            input_text(&form.date_to, cx).trim(),
        )?,
        warehouse_id: form.warehouse_id,
        customer_id: form.customer_id,
        supplier_id: form.supplier_id,
        sku_id: form.sku_id,
        sku_query: input_text(&form.sku_query, cx).trim().to_string(),
    })
}

fn parse_date_range(start: &str, end: &str) -> Result<DateRange, String> {
    let parse_field = |text: &str, label: &str| -> Result<Option<Date>, String> {
        if text.is_empty() {
            return Ok(None);
        }
        parse_date(text).map(Some).ok_or_else(|| {
            format!("{label}“{text}”不是有效日期，请使用 YYYY-MM-DD（如 2026-11-25）")
        })
    };
    let range = DateRange {
        start: parse_field(start, "起始日期")?,
        end: parse_field(end, "结束日期")?,
    };
    if let (Some(start), Some(end)) = (range.start, range.end) {
        if start > end {
            return Err("起始日期不能晚于结束日期".to_string());
        }
    }
    Ok(range)
}

/// 严格接受十位 ASCII 日期，避免把 2026-2-1 这类输入静默当作合法日期。
fn parse_date(value: &str) -> Option<Date> {
    let bytes = value.as_bytes();
    if bytes.len() != 10
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| index == 4 || index == 7 || byte.is_ascii_digit())
    {
        return None;
    }
    let year = value[0..4].parse::<i32>().ok()?;
    let month = value[5..7].parse::<u8>().ok()?;
    let day = value[8..10].parse::<u8>().ok()?;
    Date::from_calendar_date(year, Month::try_from(month).ok()?, day).ok()
}

fn date_matches(value: Option<&str>, range: DateRange) -> bool {
    let Some(range) = (range.is_active()).then_some(range) else {
        return true;
    };
    let Some(value) = value.and_then(parse_date) else {
        return false;
    };
    range.start.is_none_or(|start| value >= start) && range.end.is_none_or(|end| value <= end)
}

fn build_report(wb: &Workbench, filters: &ReportFilters) -> ReportData {
    let (sales_summary, sales) = collect_sales(&wb.sales_orders, &wb.partners, &wb.skus, filters);
    let (purchase_summary, purchase) = collect_purchase(
        &wb.purchase_orders,
        &wb.goods_receipts,
        &wb.partners,
        &wb.skus,
        filters,
    );
    let (inventory_summary, inventory) = collect_inventory(&wb.reels, &wb.skus, filters);
    let (finance_summary, finance) = collect_finance(wb, filters);

    let summary = vec![
        SummaryRow {
            group: "销售",
            label: "销售订单",
            value: format!("{} 张", sales_summary.order_count),
        },
        SummaryRow {
            group: "销售",
            label: "已交付金额",
            value: format!("{} 元", sales_summary.delivered_amount.normalize()),
        },
        SummaryRow {
            group: "销售",
            label: "未交付金额",
            value: format!("{} 元", sales_summary.open_amount.normalize()),
        },
        SummaryRow {
            group: "采购",
            label: "采购订单",
            value: format!("{} 张", purchase_summary.order_count),
        },
        SummaryRow {
            group: "采购",
            label: "已收货金额",
            value: format!("{} 元", purchase_summary.received_amount.normalize()),
        },
        SummaryRow {
            group: "采购",
            label: "在途金额",
            value: format!("{} 元", purchase_summary.in_transit_amount.normalize()),
        },
        SummaryRow {
            group: "库存",
            label: "在库盘数",
            value: format!("{} 盘", inventory_summary.reel_count),
        },
        SummaryRow {
            group: "库存",
            label: "剩余长度",
            value: format!("{} 米", inventory_summary.remaining_length.normalize()),
        },
        SummaryRow {
            group: "库存",
            label: "库存成本",
            value: format!("{} 元", inventory_summary.remaining_cost.normalize()),
        },
        SummaryRow {
            group: "财务往来",
            label: "应收未收",
            value: format!("{} 元", finance_summary.receivable_open.normalize()),
        },
        SummaryRow {
            group: "财务往来",
            label: "应付未付",
            value: format!("{} 元", finance_summary.payable_open.normalize()),
        },
    ];

    ReportData {
        filter_rows: filter_rows(wb, filters),
        summary,
        sales,
        purchase,
        inventory,
        finance,
    }
}

fn filter_rows(wb: &Workbench, filters: &ReportFilters) -> Vec<Vec<String>> {
    let range_text = |bound: Option<Date>, all: &str| {
        bound
            .map(|date| date.to_string())
            .unwrap_or_else(|| all.to_string())
    };
    vec![
        vec!["企业".into(), wb.company.name.clone()],
        vec![
            "组织".into(),
            "当前账套（无组织清单，不提供组织筛选）".into(),
        ],
        vec!["起始日期".into(), range_text(filters.dates.start, "不限")],
        vec!["结束日期".into(), range_text(filters.dates.end, "不限")],
        vec![
            "仓库".into(),
            filters
                .warehouse_id
                .map(|id| warehouse_name(wb, id))
                .unwrap_or_else(|| "全部".into()),
        ],
        vec![
            "客户".into(),
            filters
                .customer_id
                .map(|id| partner_name(wb, id))
                .unwrap_or_else(|| "全部".into()),
        ],
        vec![
            "供应商".into(),
            filters
                .supplier_id
                .map(|id| partner_name(wb, id))
                .unwrap_or_else(|| "全部".into()),
        ],
        vec![
            "商品编码/名称".into(),
            if filters.sku_query.is_empty() {
                "全部".into()
            } else {
                filters.sku_query.clone()
            },
        ],
        vec![
            "指定商品".into(),
            filters
                .sku_id
                .map(|id| sku_name(wb, id))
                .unwrap_or_else(|| "全部".into()),
        ],
    ]
}

fn sales_order_matches(order: &SalesOrder, filters: &ReportFilters) -> bool {
    order.status != SalesOrderStatus::Cancelled
        && filters
            .warehouse_id
            .is_none_or(|warehouse_id| order.warehouse_id == warehouse_id)
        && filters
            .customer_id
            .is_none_or(|customer_id| order.customer_id == customer_id)
        && date_matches(Some(&order.document_date), filters.dates)
}

fn purchase_order_matches(order: &PurchaseOrder, filters: &ReportFilters) -> bool {
    order.status != PurchaseOrderStatus::Cancelled
        && filters
            .warehouse_id
            .is_none_or(|warehouse_id| order.warehouse_id == warehouse_id)
        && filters
            .supplier_id
            .is_none_or(|supplier_id| order.supplier_id == supplier_id)
        && date_matches(Some(&order.document_date), filters.dates)
}

fn sku_matches(
    skus: &[Sku],
    sku_id: SkuId,
    snapshot_code: &str,
    snapshot_name: &str,
    filters: &ReportFilters,
) -> bool {
    if filters
        .sku_id
        .is_some_and(|selected_id| selected_id != sku_id)
    {
        return false;
    }
    let query = filters.sku_query.trim();
    if query.is_empty() {
        return true;
    }
    let master = skus.iter().find(|sku| sku.id == sku_id);
    let haystack = format!(
        "{} {} {} {}",
        snapshot_code,
        snapshot_name,
        master.map(|sku| sku.code.as_str()).unwrap_or_default(),
        master.map(|sku| sku.name.as_str()).unwrap_or_default(),
    )
    .to_lowercase();
    haystack.contains(&query.to_lowercase())
}

fn collect_sales(
    orders: &[(SalesOrder, Vec<SalesOrderLine>)],
    partners: &[BusinessPartner],
    skus: &[Sku],
    filters: &ReportFilters,
) -> (SalesSummary, DetailTable) {
    let mut summary = SalesSummary::default();
    let mut rows = Vec::new();
    for (order, lines) in orders {
        if !sales_order_matches(order, filters) {
            continue;
        }
        let customer = partner_name_from(partners, order.customer_id);
        let mut has_matching_line = false;
        for line in lines {
            if !sku_matches(
                skus,
                line.sku_id,
                &line.sku_code_snapshot,
                &line.name_snapshot,
                filters,
            ) {
                continue;
            }
            has_matching_line = true;
            let delivered_amount = line.delivered_qty.value() * line.unit_price.value();
            let open_amount =
                (line.ordered_qty.value() - line.delivered_qty.value()) * line.unit_price.value();
            summary.delivered_amount += delivered_amount;
            summary.open_amount += open_amount;
            rows.push(vec![
                order.document_no.clone(),
                order.document_date.clone(),
                customer.clone(),
                line.sku_code_snapshot.clone(),
                line.name_snapshot.clone(),
                format!("{} {}", line.ordered_qty, line.base_unit_code),
                format!("{} {}", line.delivered_qty, line.base_unit_code),
                line.unit_price.to_string(),
                delivered_amount.normalize().to_string(),
                sales_status_text(order.status).into(),
            ]);
        }
        if has_matching_line || !filters.has_sku_filter() {
            summary.order_count += 1;
        }
    }
    (
        summary,
        DetailTable {
            title: "销售订单行明细",
            headers: &[
                "单号",
                "单据日期",
                "客户",
                "商品编码",
                "商品名称",
                "订购数量",
                "已交付数量",
                "单价（元）",
                "已交付金额（元）",
                "状态",
            ],
            widths: &[
                Some(150.),
                Some(105.),
                Some(150.),
                Some(140.),
                None,
                Some(90.),
                Some(100.),
                Some(85.),
                Some(110.),
                Some(90.),
            ],
            rows,
        },
    )
}

fn posted_receipt_matches(
    receipt: &GoodsReceipt,
    linked_order: Option<&PurchaseOrder>,
    filters: &ReportFilters,
) -> bool {
    if receipt.status != GoodsReceiptStatus::Posted
        || receipt.purchase_order_id.is_some() && linked_order.is_none()
        || linked_order.is_some_and(|order| order.status == PurchaseOrderStatus::Cancelled)
    {
        return false;
    }
    if filters
        .warehouse_id
        .is_some_and(|warehouse_id| receipt.warehouse_id != warehouse_id)
    {
        return false;
    }
    if filters.supplier_id.is_some_and(|supplier_id| {
        receipt
            .supplier_id
            .or_else(|| linked_order.map(|order| order.supplier_id))
            != Some(supplier_id)
    }) {
        return false;
    }
    date_matches(
        linked_order.map(|order| order.document_date.as_str()),
        filters.dates,
    )
}

fn collect_purchase(
    orders: &[(PurchaseOrder, Vec<PurchaseOrderLine>)],
    receipts: &[(GoodsReceipt, Vec<GoodsReceiptLine>)],
    partners: &[BusinessPartner],
    skus: &[Sku],
    filters: &ReportFilters,
) -> (PurchaseSummary, DetailTable) {
    let mut summary = PurchaseSummary::default();
    let mut rows = Vec::new();
    for (order, lines) in orders {
        if !purchase_order_matches(order, filters) {
            continue;
        }
        let supplier = partner_name_from(partners, order.supplier_id);
        let mut has_matching_line = false;
        for line in lines {
            if !sku_matches(
                skus,
                line.sku_id,
                &line.sku_code_snapshot,
                &line.name_snapshot,
                filters,
            ) {
                continue;
            }
            has_matching_line = true;
            let ordered_amount = line.unit_cost.value() * Decimal::from(line.reel_count);
            let remaining_reels = line.reel_count.saturating_sub(line.received_reels);
            summary.in_transit_amount += line.unit_cost.value() * Decimal::from(remaining_reels);
            rows.push(vec![
                order.document_no.clone(),
                order.document_date.clone(),
                supplier.clone(),
                line.sku_code_snapshot.clone(),
                line.name_snapshot.clone(),
                line.reel_count.to_string(),
                line.expected_length.to_string(),
                line.received_reels.to_string(),
                line.unit_cost.to_string(),
                ordered_amount.normalize().to_string(),
                purchase_status_text(order.status).into(),
            ]);
        }
        if has_matching_line || !filters.has_sku_filter() {
            summary.order_count += 1;
        }
    }

    // 收货单没有单据日期；有订单关联时使用采购订单日期，现货直收仅在日期为全部时纳入。
    for (receipt, lines) in receipts {
        let linked_order = receipt
            .purchase_order_id
            .and_then(|order_id| orders.iter().find(|(order, _)| order.id == order_id))
            .map(|(order, _)| order);
        if !posted_receipt_matches(receipt, linked_order, filters) {
            continue;
        }
        for line in lines {
            if sku_matches(skus, line.sku_id, "", "", filters) {
                summary.received_amount += line.cost_value.value();
            }
        }
    }

    (
        summary,
        DetailTable {
            title: "采购订单行明细",
            headers: &[
                "单号",
                "单据日期",
                "供应商",
                "商品编码",
                "商品名称",
                "订购盘数",
                "每盘预计米数",
                "已收盘数",
                "每盘成本（元）",
                "订购金额（元）",
                "状态",
            ],
            widths: &[
                Some(150.),
                Some(105.),
                Some(150.),
                Some(140.),
                None,
                Some(90.),
                Some(115.),
                Some(90.),
                Some(95.),
                Some(110.),
                Some(90.),
            ],
            rows,
        },
    )
}

fn collect_inventory(
    reels: &[CableReel],
    skus: &[Sku],
    filters: &ReportFilters,
) -> (InventorySummary, DetailTable) {
    let mut summary = InventorySummary::default();
    let mut rows = Vec::new();
    for reel in reels {
        if matches!(reel.status, ReelStatus::Empty | ReelStatus::Scrapped)
            || filters
                .warehouse_id
                .is_some_and(|warehouse_id| reel.warehouse_id != warehouse_id)
        {
            continue;
        }
        let sku = skus.iter().find(|sku| sku.id == reel.sku_id);
        let code = sku.map(|sku| sku.code.as_str()).unwrap_or_default();
        let name = sku.map(|sku| sku.name.as_str()).unwrap_or_default();
        if !sku_matches(skus, reel.sku_id, code, name, filters) {
            continue;
        }
        summary.reel_count += 1;
        summary.remaining_length += reel.remaining_length.value();
        summary.remaining_cost += reel.remaining_cost_value.value();
        rows.push(vec![
            reel.reel_code.clone(),
            code.into(),
            name.into(),
            reel.lot_code.clone().unwrap_or_default(),
            reel.remaining_length.to_string(),
            reel.reserved_length.to_string(),
            reel.available_length().to_string(),
            reel.remaining_cost_value.to_string(),
            reel_status_text(reel.status).into(),
            quality_status_text(reel.quality_status).into(),
        ]);
    }
    (
        summary,
        DetailTable {
            title: "当前库存盘号明细（时点快照，不按日期过滤）",
            headers: &[
                "盘号",
                "商品编码",
                "商品名称",
                "批次",
                "剩余米数",
                "预留米数",
                "可用米数",
                "剩余成本（元）",
                "状态",
                "质检",
            ],
            widths: &[
                Some(155.),
                Some(140.),
                None,
                Some(125.),
                Some(95.),
                Some(95.),
                Some(95.),
                Some(110.),
                Some(90.),
                Some(80.),
            ],
            rows,
        },
    )
}

fn finance_document_matches(
    document: &FinanceDocument,
    wb: &Workbench,
    filters: &ReportFilters,
) -> bool {
    if !date_matches(document.due_date.as_deref(), filters.dates) {
        return false;
    }
    let selected_partner = match document.direction {
        FinanceDirection::Receivable => filters.customer_id,
        FinanceDirection::Payable => filters.supplier_id,
    };
    if selected_partner.is_some_and(|partner_id| document.partner_id != Some(partner_id)) {
        return false;
    }

    let source_warehouse = match document.source_document_type.as_str() {
        "sales_order" => wb
            .sales_orders
            .iter()
            .find(|(order, _)| order.id == document.source_document_id)
            .map(|(order, _)| order.warehouse_id),
        "goods_receipt" => wb
            .goods_receipts
            .iter()
            .find(|(receipt, _)| receipt.id == document.source_document_id)
            .map(|(receipt, _)| receipt.warehouse_id),
        _ => None,
    };
    if filters
        .warehouse_id
        .is_some_and(|warehouse_id| source_warehouse != Some(warehouse_id))
    {
        return false;
    }

    if filters.has_sku_filter() {
        let source_has_sku = match document.source_document_type.as_str() {
            "sales_order" => wb
                .sales_orders
                .iter()
                .find(|(order, _)| order.id == document.source_document_id)
                .is_some_and(|(order, lines)| {
                    sales_finance_sku_matches(document, order, lines, &wb.skus, filters)
                }),
            "goods_receipt" => wb
                .goods_receipts
                .iter()
                .find(|(receipt, _)| receipt.id == document.source_document_id)
                .is_some_and(|(_, lines)| {
                    // 应收/应付不保存收货行金额拆分；只有整单商品都匹配时才纳入，避免带入其他商品金额。
                    !lines.is_empty()
                        && lines
                            .iter()
                            .all(|line| sku_matches(&wb.skus, line.sku_id, "", "", filters))
                }),
            _ => false,
        };
        if !source_has_sku {
            return false;
        }
    }
    true
}

fn sales_finance_sku_matches(
    document: &FinanceDocument,
    order: &SalesOrder,
    lines: &[SalesOrderLine],
    skus: &[Sku],
    filters: &ReportFilters,
) -> bool {
    // 销售每次交付按行生成 AR-{订单号}-{行号}-{流水号}，可可靠定位来源商品行。
    let prefix = format!("AR-{}-", order.document_no.trim_start_matches("SO-"));
    let source_line = document
        .document_no
        .strip_prefix(&prefix)
        .and_then(|rest| rest.split('-').next())
        .and_then(|line_no| line_no.parse::<i32>().ok())
        .and_then(|line_no| lines.iter().find(|line| line.line_no == line_no));
    if let Some(line) = source_line {
        return sku_matches(
            skus,
            line.sku_id,
            &line.sku_code_snapshot,
            &line.name_snapshot,
            filters,
        );
    }

    // 历史单号无法解析时，只有全部来源行都匹配才保证金额不含其他商品。
    !lines.is_empty()
        && lines.iter().all(|line| {
            sku_matches(
                skus,
                line.sku_id,
                &line.sku_code_snapshot,
                &line.name_snapshot,
                filters,
            )
        })
}

fn collect_finance(wb: &Workbench, filters: &ReportFilters) -> (FinanceSummary, DetailTable) {
    let mut summary = FinanceSummary::default();
    let mut rows = Vec::new();
    for document in &wb.finance_documents {
        if !finance_document_matches(document, wb, filters) {
            continue;
        }
        let open = document.amount.value() - document.settled_amount.value();
        if matches!(
            document.status,
            FinanceStatus::Open | FinanceStatus::PartiallySettled
        ) {
            match document.direction {
                FinanceDirection::Receivable => summary.receivable_open += open,
                FinanceDirection::Payable => summary.payable_open += open,
            }
        }
        rows.push(vec![
            document.document_no.clone(),
            document.due_date.clone().unwrap_or_else(|| "未设置".into()),
            finance_direction_text(document.direction).into(),
            document
                .partner_id
                .map(|id| partner_name(wb, id))
                .unwrap_or_else(|| "未指定".into()),
            finance_source_text(&document.source_document_type),
            document.amount.to_string(),
            document.settled_amount.to_string(),
            open.normalize().to_string(),
            finance_status_text(document.status).into(),
        ]);
    }
    (
        summary,
        DetailTable {
            title: "财务往来明细（按到期日筛选）",
            headers: &[
                "单号",
                "到期日",
                "方向",
                "伙伴",
                "来源",
                "金额（元）",
                "已结算（元）",
                "未结算（元）",
                "状态",
            ],
            widths: &[
                Some(185.),
                Some(105.),
                Some(70.),
                Some(150.),
                Some(110.),
                Some(100.),
                Some(100.),
                Some(100.),
                Some(90.),
            ],
            rows,
        },
    )
}

fn partner_name(wb: &Workbench, id: PartnerId) -> String {
    partner_name_from(&wb.partners, id)
}

fn partner_name_from(partners: &[BusinessPartner], id: PartnerId) -> String {
    partners
        .iter()
        .find(|partner| partner.id == id)
        .map(|partner| partner.display_name.clone())
        .unwrap_or_else(|| id.to_string())
}

fn warehouse_name(wb: &Workbench, id: WarehouseId) -> String {
    if wb.warehouse.id == id {
        format!("{} ({})", wb.warehouse.name, wb.warehouse.code)
    } else {
        id.to_string()
    }
}

fn sku_name(wb: &Workbench, id: SkuId) -> String {
    wb.skus
        .iter()
        .find(|sku| sku.id == id)
        .map(|sku| format!("{} · {}", sku.code, sku.name))
        .unwrap_or_else(|| id.to_string())
}

fn sales_status_text(status: SalesOrderStatus) -> &'static str {
    match status {
        SalesOrderStatus::Draft => "草稿",
        SalesOrderStatus::Confirmed => "已确认",
        SalesOrderStatus::PartiallyAllocated => "部分预留",
        SalesOrderStatus::Allocated => "已预留",
        SalesOrderStatus::PartiallyDelivered => "部分交付",
        SalesOrderStatus::Delivered => "已交付",
        SalesOrderStatus::Closed => "已关闭",
        SalesOrderStatus::Cancelled => "已取消",
    }
}

fn purchase_status_text(status: PurchaseOrderStatus) -> &'static str {
    match status {
        PurchaseOrderStatus::Draft => "草稿",
        PurchaseOrderStatus::Confirmed => "已确认",
        PurchaseOrderStatus::PartiallyReceived => "部分到货",
        PurchaseOrderStatus::Completed => "已收齐",
        PurchaseOrderStatus::Closed => "已关闭",
        PurchaseOrderStatus::Cancelled => "已取消",
    }
}

fn reel_status_text(status: ReelStatus) -> &'static str {
    match status {
        ReelStatus::Available => "可用",
        ReelStatus::Reserved => "已预留",
        ReelStatus::Picking => "拣货中",
        ReelStatus::Empty => "已空盘",
        ReelStatus::Frozen => "已冻结",
        ReelStatus::Scrapped => "已报废",
        ReelStatus::Quarantined => "隔离中",
        ReelStatus::InTransit => "调拨在途",
    }
}

fn quality_status_text(status: QualityStatus) -> &'static str {
    match status {
        QualityStatus::Pending => "待检",
        QualityStatus::Released => "已放行",
        QualityStatus::Quarantined => "隔离",
        QualityStatus::Rejected => "拒收",
    }
}

fn finance_direction_text(direction: FinanceDirection) -> &'static str {
    match direction {
        FinanceDirection::Receivable => "应收",
        FinanceDirection::Payable => "应付",
    }
}

fn finance_status_text(status: FinanceStatus) -> &'static str {
    match status {
        FinanceStatus::Open => "未结",
        FinanceStatus::PartiallySettled => "部分结清",
        FinanceStatus::Settled => "已结清",
        FinanceStatus::Void => "已作废",
    }
}

fn finance_source_text(source: &str) -> String {
    match source {
        "sales_order" => "销售订单".into(),
        "goods_receipt" => "收货单".into(),
        other => other.to_string(),
    }
}

fn detail_heading(title: &'static str, count: usize) -> AnyElement {
    div()
        .flex()
        .flex_row()
        .items_baseline()
        .gap_2()
        .child(section_title(title))
        .child(
            div()
                .text_size(px(12.))
                .text_color(color(theme::TEXT_SECONDARY))
                .child(format!("{count} 行")),
        )
        .into_any_element()
}

fn detail_table(table: &DetailTable) -> AnyElement {
    let mut content = div().flex().flex_col().min_w(px(900.));
    let header = table_row(table.headers.iter().copied(), table.widths, true);
    content = content.child(header);
    if table.rows.is_empty() {
        content = content.child(
            div()
                .p_2()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("当前筛选下没有明细。"),
        );
    } else {
        for row in &table.rows {
            content = content.child(table_row(
                row.iter().map(String::as_str),
                table.widths,
                false,
            ));
        }
    }
    div()
        .w_full()
        .max_h(px(260.))
        .border_1()
        .border_color(color(theme::BORDER))
        .child(content)
        .overflow_scrollbar()
        .id(SharedString::from(format!("report-detail-{}", table.title)))
        .into_any_element()
}

fn table_row<'a>(
    cells: impl IntoIterator<Item = &'a str>,
    widths: &[Option<f32>],
    header: bool,
) -> AnyElement {
    let mut row = div()
        .flex()
        .flex_row()
        .bg(color(if header {
            theme::BACKGROUND
        } else {
            theme::SURFACE
        }))
        .when(header, |div| div.font_weight(FontWeight::BOLD));
    for (index, text) in cells.into_iter().enumerate() {
        row = row.child(table_cell(text, widths.get(index).copied().flatten()));
    }
    row.into_any_element()
}

fn table_cell(text: &str, width: Option<f32>) -> AnyElement {
    div()
        .when_some(width, |div, width| div.w(px(width)).flex_shrink_0())
        .when(width.is_none(), |div| div.flex_1().min_w(px(180.)))
        .px_2()
        .py_0p5()
        .border_r_1()
        .border_b_1()
        .border_color(color(theme::BORDER))
        .child(text.to_string())
        .into_any_element()
}

fn report_notes() -> AnyElement {
    let mut notes = div().flex().flex_col().gap_0p5();
    for note in REPORT_NOTES {
        notes = notes.child(
            div()
                .text_size(px(12.))
                .text_color(color(theme::TEXT_SECONDARY))
                .child(*note),
        );
    }
    notes.into_any_element()
}

fn summary_row(
    group: &'static str,
    label: &'static str,
    value: String,
    header: bool,
) -> AnyElement {
    let cell = |text: String, width: Option<f32>, align_right: bool| {
        div()
            .when_some(width, |div, width| div.w(px(width)).flex_shrink_0())
            .when(width.is_none(), |div| div.flex_1())
            .px_2()
            .py_1()
            .border_r_1()
            .border_b_1()
            .border_color(color(theme::BORDER))
            .when(align_right, |div| div.text_right())
            .child(text)
    };
    div()
        .flex()
        .flex_row()
        .bg(color(if header {
            theme::BACKGROUND
        } else {
            theme::SURFACE
        }))
        .when(header, |div| div.font_weight(FontWeight::BOLD))
        .child(cell(group.into(), Some(112.), false))
        .child(cell(label.into(), None, false))
        .child(cell(value, Some(240.), true))
        .into_any_element()
}

fn csv_escape(value: &str) -> String {
    if value.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

fn append_csv_row(output: &mut String, cells: &[String]) {
    let mut first = true;
    for cell in cells {
        if !first {
            output.push(',');
        }
        first = false;
        output.push_str(&csv_escape(cell));
    }
    output.push('\n');
}

fn csv_document(data: &ReportData) -> Vec<u8> {
    let mut output = String::from("\u{feff}");
    append_csv_row(&mut output, &["CablePilot 报表".into()]);
    append_csv_row(&mut output, &["报表筛选".into(), "值".into()]);
    for row in &data.filter_rows {
        append_csv_row(&mut output, row);
    }
    output.push('\n');
    append_csv_row(&mut output, &["经营汇总".into()]);
    append_csv_row(&mut output, &["类别".into(), "指标".into(), "数值".into()]);
    for row in &data.summary {
        append_csv_row(
            &mut output,
            &[row.group.into(), row.label.into(), row.value.clone()],
        );
    }
    output.push('\n');
    append_csv_row(&mut output, &["口径说明".into()]);
    for note in REPORT_NOTES {
        append_csv_row(&mut output, &[(*note).into()]);
    }
    for table in [&data.sales, &data.purchase, &data.inventory, &data.finance] {
        output.push('\n');
        append_csv_row(&mut output, &[table.title.into()]);
        if table.headers.is_empty() {
            continue;
        }
        append_csv_row(
            &mut output,
            &table
                .headers
                .iter()
                .map(|header| (*header).to_string())
                .collect::<Vec<_>>(),
        );
        for row in &table.rows {
            append_csv_row(&mut output, row);
        }
    }
    output.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::{
        collect_purchase, collect_sales, csv_document, csv_escape, date_matches, parse_date_range,
        sales_finance_sku_matches, PurchaseOrderStatus, ReportData, ReportFilters,
        SalesOrderStatus,
    };
    use cablepilot_core::domain::ids::new_id;
    use cablepilot_core::domain::purchase::{
        FinanceDirection, FinanceDocument, FinanceStatus, GoodsReceipt, GoodsReceiptLine,
        GoodsReceiptStatus, PurchaseOrder, PurchaseOrderLine,
    };
    use cablepilot_core::domain::quantity::{Meters, Money};
    use cablepilot_core::domain::reel::QualityStatus;
    use cablepilot_core::domain::sales::{ApprovalStatus, SalesOrder, SalesOrderLine};
    use rust_decimal::Decimal;

    fn meters(value: i64) -> Meters {
        Meters::new(Decimal::from(value), "test").unwrap()
    }

    fn money(value: i64) -> Money {
        Money::new(Decimal::from(value), "test").unwrap()
    }

    fn sales_order(status: SalesOrderStatus, date: &str) -> SalesOrder {
        SalesOrder {
            id: new_id(),
            tenant_id: new_id(),
            organization_id: new_id(),
            document_no: "SO-TEST".into(),
            customer_id: new_id(),
            warehouse_id: new_id(),
            document_date: date.into(),
            status,
            approval_status: ApprovalStatus::NotRequired,
            note: None,
            version: 1,
        }
    }

    fn sales_line(order: &SalesOrder) -> SalesOrderLine {
        SalesOrderLine {
            id: new_id(),
            tenant_id: order.tenant_id,
            sales_order_id: order.id,
            line_no: 1,
            sku_id: new_id(),
            sku_code_snapshot: "YJV".into(),
            name_snapshot: "电缆".into(),
            base_unit_code: "m".into(),
            ordered_qty: meters(10),
            unit_price: money(2),
            delivered_qty: meters(10),
        }
    }

    fn purchase_order(status: PurchaseOrderStatus) -> PurchaseOrder {
        PurchaseOrder {
            id: new_id(),
            tenant_id: new_id(),
            organization_id: new_id(),
            document_no: "PO-TEST".into(),
            supplier_id: new_id(),
            warehouse_id: new_id(),
            document_date: "2026-11-25".into(),
            status,
            note: None,
            version: 1,
        }
    }

    fn purchase_line(order: &PurchaseOrder) -> PurchaseOrderLine {
        PurchaseOrderLine {
            id: new_id(),
            tenant_id: order.tenant_id,
            purchase_order_id: order.id,
            line_no: 1,
            sku_id: new_id(),
            sku_code_snapshot: "YJV".into(),
            name_snapshot: "电缆".into(),
            base_unit_code: "m".into(),
            reel_count: 2,
            expected_length: meters(300),
            unit_cost: money(5),
            received_reels: 1,
        }
    }

    #[test]
    fn csv_escape_handles_commas_quotes_and_newlines() {
        assert_eq!(csv_escape("普通中文"), "普通中文");
        assert_eq!(csv_escape("A,B"), "\"A,B\"");
        assert_eq!(csv_escape("A\"B"), "\"A\"\"B\"");
        assert_eq!(csv_escape("A\r\nB"), "\"A\r\nB\"");
        assert_eq!(csv_escape("A\nB"), "\"A\nB\"");
    }

    #[test]
    fn csv_document_has_utf8_bom() {
        let bytes = csv_document(&ReportData::default());
        assert!(bytes.starts_with(&[0xEF, 0xBB, 0xBF]));
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.starts_with('\u{feff}'));
        assert!(text.contains("经营汇总"));
    }

    #[test]
    fn date_filter_is_inclusive_and_allows_open_bounds() {
        let range = parse_date_range("2026-11-01", "2026-11-30").unwrap();
        assert!(date_matches(Some("2026-11-01"), range));
        assert!(date_matches(Some("2026-11-30"), range));
        assert!(!date_matches(Some("2026-10-31"), range));
        assert!(!date_matches(Some("2026-12-01"), range));
        assert!(!date_matches(None, range));
        assert!(!date_matches(Some("not-a-date"), range));

        let all = parse_date_range("", "").unwrap();
        assert!(date_matches(None, all));
        assert!(date_matches(Some("2020-01-01"), all));
        let from_only = parse_date_range("2026-11-25", "").unwrap();
        assert!(date_matches(Some("2027-01-01"), from_only));
        assert!(!date_matches(Some("2026-11-24"), from_only));
    }

    #[test]
    fn invalid_or_reversed_dates_return_clear_errors() {
        for invalid in ["2026-02-30", "2026-2-01", "2026/11/25", "abc"] {
            let error = parse_date_range(invalid, "").unwrap_err();
            assert!(error.contains("不是有效日期"));
            assert!(error.contains("YYYY-MM-DD"));
        }
        assert_eq!(
            parse_date_range("2026-11-26", "2026-11-25").unwrap_err(),
            "起始日期不能晚于结束日期"
        );
    }

    #[test]
    fn sales_finance_sku_filter_uses_the_source_line_not_the_whole_order() {
        let mut order = sales_order(SalesOrderStatus::Delivered, "2026-11-25");
        order.document_no = "SO-2026-001".into();
        let mut first = sales_line(&order);
        first.line_no = 1;
        let mut second = sales_line(&order);
        second.line_no = 2;
        let document = FinanceDocument {
            id: new_id(),
            tenant_id: order.tenant_id,
            organization_id: order.organization_id,
            document_no: "AR-2026-001-2-1".into(),
            direction: FinanceDirection::Receivable,
            partner_id: Some(order.customer_id),
            source_document_type: "sales_order".into(),
            source_document_id: order.id,
            amount: money(20),
            settled_amount: Money::ZERO,
            status: FinanceStatus::Open,
            due_date: Some("2026-12-25".into()),
            version: 1,
        };
        let lines = vec![first, second];
        let second_sku = lines[1].sku_id;
        let filters = ReportFilters {
            sku_id: Some(second_sku),
            ..ReportFilters::default()
        };
        assert!(sales_finance_sku_matches(
            &document,
            &order,
            &lines,
            &[],
            &filters
        ));
        let other_filters = ReportFilters {
            sku_id: Some(lines[0].sku_id),
            ..ReportFilters::default()
        };
        assert!(!sales_finance_sku_matches(
            &document,
            &order,
            &lines,
            &[],
            &other_filters
        ));
    }

    #[test]
    fn received_amount_uses_posted_actual_cost_and_purchase_document_date() {
        let order = purchase_order(PurchaseOrderStatus::Closed);
        let receipt = GoodsReceipt {
            id: new_id(),
            tenant_id: order.tenant_id,
            organization_id: order.organization_id,
            document_no: "GR-TEST".into(),
            purchase_order_id: Some(order.id),
            supplier_id: Some(order.supplier_id),
            warehouse_id: order.warehouse_id,
            status: GoodsReceiptStatus::Posted,
            note: None,
            document_date: "2026-01-15".into(),
            version: 1,
        };
        let line = GoodsReceiptLine {
            id: new_id(),
            tenant_id: order.tenant_id,
            goods_receipt_id: receipt.id,
            line_no: 1,
            purchase_order_line_id: None,
            sku_id: new_id(),
            reel_code: "R-TEST".into(),
            lot_code: None,
            received_length: meters(300),
            cost_value: money(123),
            quality_status: QualityStatus::Released,
        };
        let order_line = purchase_line(&order);
        let orders = vec![(order, vec![order_line])];
        let receipts = vec![(receipt, vec![line])];

        let (all, _) = collect_purchase(&orders, &receipts, &[], &[], &ReportFilters::default());
        assert_eq!(all.received_amount, Decimal::from(123));

        let outside = ReportFilters {
            dates: parse_date_range("2026-11-26", "").unwrap(),
            ..ReportFilters::default()
        };
        let (filtered, _) = collect_purchase(&orders, &receipts, &[], &[], &outside);
        assert_eq!(filtered.received_amount, Decimal::ZERO);
    }

    #[test]
    fn cancelled_sales_orders_are_excluded_from_summary_and_details() {
        let cancelled = sales_order(SalesOrderStatus::Cancelled, "2026-11-25");
        let closed = sales_order(SalesOrderStatus::Closed, "2026-11-25");
        let orders = vec![
            (cancelled.clone(), vec![sales_line(&cancelled)]),
            (closed.clone(), vec![sales_line(&closed)]),
        ];
        let (summary, details) = collect_sales(&orders, &[], &[], &ReportFilters::default());
        assert_eq!(summary.order_count, 1);
        assert_eq!(summary.delivered_amount, Decimal::from(20));
        assert_eq!(summary.open_amount, Decimal::ZERO);
        assert_eq!(details.rows.len(), 1);
        assert_eq!(details.rows[0][0], "SO-TEST");
        assert_eq!(details.rows[0][9], "已关闭");
    }

    #[test]
    fn cancelled_purchase_orders_are_excluded_from_summary_and_details() {
        let cancelled = purchase_order(PurchaseOrderStatus::Cancelled);
        let closed = purchase_order(PurchaseOrderStatus::Closed);
        let orders = vec![
            (cancelled.clone(), vec![purchase_line(&cancelled)]),
            (closed.clone(), vec![purchase_line(&closed)]),
        ];
        let (summary, details) =
            collect_purchase(&orders, &[], &[], &[], &ReportFilters::default());
        assert_eq!(summary.order_count, 1);
        assert_eq!(summary.in_transit_amount, Decimal::from(5));
        assert_eq!(details.rows.len(), 1);
        assert_eq!(details.rows[0][10], "已关闭");
    }
}
