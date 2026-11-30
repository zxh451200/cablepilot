//! Solo 工作台：紧凑工具栏 + 分组导航栏 + 多标签工作区 + 状态栏。
//!
//! 这里只做页面切换和公用小部件；每个功能页的表单和结果展示在 `views/` 里。
//! 所有业务动作都走 `cablepilot-core` 的服务，本机 SQLite 查询快，直接同步等待。

use crate::app::CablePilotApp;
use crate::backend::{MobilePairingInfo, WorkspaceAccess, WorkspaceBackend, WorkspaceData};
use crate::theme::{self, color};
use crate::views::{
    ai, attachments, cut, cut_plan, finance, fulfillment, import, invoices, issue_whole, locations,
    opening_stock, partners, printing, purchase, quality, quotes, receive, reel_asset, reel_trace,
    reports, reserve, returns, sales, settings, shipments, skus, stock_policy, task_center,
    transfers, users,
};
use cablepilot_core::domain::attachment::AttachmentSourceType;
use cablepilot_core::domain::identity::permission;
use cablepilot_core::domain::master::{Company, Sku, Warehouse};
use cablepilot_core::domain::partner::BusinessPartner;
use cablepilot_core::domain::purchase::{
    GoodsReceipt, GoodsReceiptLine, PurchaseOrder, PurchaseOrderLine,
};
use cablepilot_core::domain::quality::QualityInspection;
use cablepilot_core::domain::quote::{SalesQuote, SalesQuoteLine};
use cablepilot_core::domain::reel::CableReel;
use cablepilot_core::domain::reservation::StockReservation;
use cablepilot_core::domain::sales::{SalesOrder, SalesOrderLine};
use cablepilot_core::repository::ShipmentState;
use cablepilot_core::services::inventory::TransferOrderResult;
use cablepilot_core::AppError;
use gpui_kit::assets::IconName;
use gpui_kit::base::Disableable;
use gpui_kit::component::button::*;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::status_bar::StatusBar;
use gpui_kit::component::tab::{Tab as WorkspaceTab, TabBar};
use gpui_kit::component::toolbar::Toolbar;
use gpui_kit::component::Icon;
use gpui_kit::component::Sizable as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_decimal::Decimal;
use std::str::FromStr;
use std::sync::Arc;
use tokio::runtime::Handle;

/// 左侧导航的功能页。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    /// 盘号库存列表。
    Reels,
    /// 采购入库。
    Receive,
    /// 零切出库。
    Cut,
    /// 整盘出库。
    IssueWhole,
    /// 出库履约：按预留建计划、拣货扫码、独立复核与过账。
    Fulfillment,
    /// 切割配盘。
    CutPlan,
    /// 预留管理。
    Reserve,
    /// 盘号追溯与对账。
    Trace,
    /// 盘号质量检查与审批。
    Quality,
    /// 仓库调拨单。
    Transfers,
    /// 货架、库位与同仓盘号移库。
    Locations,
    /// 可复用盘具资产、借还与押金。
    ReelAssets,
    /// 安全库存、补货策略、告警与采购申请草稿。
    StockPolicy,
    /// 商品资料。
    Skus,
    /// 客户与供应商。
    Partners,
    /// 采购管理。
    Purchase,
    /// 销售报价与报价审批。
    Quotes,
    /// 销售管理。
    Sales,
    /// 物流轨迹、签收、异常与凭证。
    Shipments,
    /// 原生打印与 PDF。
    Printing,
    /// 采购与销售退货。
    Returns,
    /// 报表。
    Reports,
    /// 财务往来。
    Finance,
    /// 开票申请、交接、外部票与事件。
    Invoices,
    /// 只读 AI 工具。
    Ai,
    /// 用户与角色。
    Users,
    /// 系统设置。
    Settings,
}

impl Tab {
    pub fn label(self) -> &'static str {
        match self {
            Tab::Reels => "盘号库存",
            Tab::Receive => "采购入库",
            Tab::Cut => "零切出库",
            Tab::IssueWhole => "整盘出库",
            Tab::Fulfillment => "出库履约",
            Tab::CutPlan => "切割配盘",
            Tab::Reserve => "预留管理",
            Tab::Trace => "盘号追溯",
            Tab::Quality => "质量检查",
            Tab::Transfers => "仓库调拨",
            Tab::Locations => "库位移库",
            Tab::ReelAssets => "盘具借还",
            Tab::StockPolicy => "安全库存",
            Tab::Skus => "商品资料",
            Tab::Partners => "客户供应商",
            Tab::Purchase => "采购管理",
            Tab::Quotes => "销售报价",
            Tab::Sales => "销售管理",
            Tab::Shipments => "物流签收",
            Tab::Printing => "打印中心",
            Tab::Returns => "退货管理",
            Tab::Reports => "报表分析",
            Tab::Finance => "财务往来",
            Tab::Invoices => "开票管理",
            Tab::Ai => "AI 只读助手",
            Tab::Users => "用户管理",
            Tab::Settings => "系统设置",
        }
    }

    pub fn all() -> [Tab; 27] {
        [
            Tab::Reels,
            Tab::Receive,
            Tab::Cut,
            Tab::IssueWhole,
            Tab::Fulfillment,
            Tab::CutPlan,
            Tab::Reserve,
            Tab::Trace,
            Tab::Quality,
            Tab::Transfers,
            Tab::Locations,
            Tab::ReelAssets,
            Tab::StockPolicy,
            Tab::Skus,
            Tab::Partners,
            Tab::Purchase,
            Tab::Quotes,
            Tab::Sales,
            Tab::Shipments,
            Tab::Printing,
            Tab::Returns,
            Tab::Reports,
            Tab::Finance,
            Tab::Invoices,
            Tab::Ai,
            Tab::Users,
            Tab::Settings,
        ]
    }

    fn required_permission(self) -> Option<&'static str> {
        match self {
            Tab::Reels
            | Tab::Trace
            | Tab::Quality
            | Tab::Locations
            | Tab::ReelAssets
            | Tab::StockPolicy
            | Tab::Skus
            | Tab::Shipments => Some(permission::INVENTORY_VIEW),
            Tab::Receive | Tab::Transfers => Some(permission::INVENTORY_RECEIVE),
            Tab::Cut | Tab::IssueWhole | Tab::Fulfillment | Tab::CutPlan => {
                Some(permission::INVENTORY_ISSUE)
            }
            Tab::Reserve | Tab::Quotes | Tab::Sales => Some(permission::SALES_MANAGE),
            Tab::Partners => Some(permission::PARTNER_MANAGE),
            Tab::Returns => None,
            Tab::Purchase => Some(permission::PURCHASE_MANAGE),
            Tab::Reports => Some(permission::REPORT_VIEW),
            Tab::Finance => Some(permission::FINANCE_VIEW),
            Tab::Invoices => Some(permission::FINANCE_VIEW),
            Tab::Printing => Some(permission::PRINT_DOCUMENT),
            Tab::Ai => Some(permission::AI_INVOKE),
            Tab::Users => Some(permission::ADMIN_MANAGE),
            Tab::Settings => None,
        }
    }

    fn data_module(self) -> &'static str {
        match self {
            Tab::Reels | Tab::Trace | Tab::Quality | Tab::Locations | Tab::StockPolicy => "reels",
            Tab::ReelAssets => "reel_assets",
            Tab::Receive | Tab::Cut | Tab::IssueWhole | Tab::Fulfillment | Tab::CutPlan => "reels",
            Tab::Reserve => "reservations",
            Tab::Transfers => "transfers",
            Tab::Skus => "skus",
            Tab::Partners => "partners",
            Tab::Purchase => "purchase",
            Tab::Quotes => "quotes",
            Tab::Sales => "sales",
            Tab::Shipments => "shipments",
            Tab::Printing => "",
            Tab::Returns => "returns",
            Tab::Finance => "finance",
            Tab::Invoices => "finance",
            Tab::Reports | Tab::Ai | Tab::Users | Tab::Settings => "",
        }
    }

    pub fn is_available(self, access: &WorkspaceAccess) -> bool {
        if self == Tab::Returns {
            return (access.can(permission::PURCHASE_MANAGE)
                && !access
                    .unavailable_modules
                    .iter()
                    .any(|module| module == "purchase"))
                || (access.can(permission::SALES_MANAGE)
                    && !access
                        .unavailable_modules
                        .iter()
                        .any(|module| module == "sales"));
        }
        if self == Tab::Reserve {
            let module_available = |module: &str| {
                !access
                    .unavailable_modules
                    .iter()
                    .any(|unavailable| unavailable == module)
            };
            return (access.can(permission::SALES_MANAGE) && module_available("reservations"))
                || (access.can(permission::INVENTORY_ADJUST) && module_available("reels"));
        }
        if self == Tab::Receive {
            // 收货附件只依赖入库权限；不能因为该账号无权查看盘号/库位模块而隐藏入口。
            return access.can(permission::INVENTORY_RECEIVE);
        }
        self.required_permission()
            .is_none_or(|required| access.can(required))
            && (self.data_module().is_empty()
                || !access
                    .unavailable_modules
                    .iter()
                    .any(|module| module == self.data_module()))
    }

    pub fn icon(self) -> IconName {
        match self {
            Tab::Reels => IconName::HardDrive,
            Tab::Receive => IconName::Inbox,
            Tab::Cut => IconName::Scissors,
            Tab::IssueWhole => IconName::Package,
            Tab::Fulfillment => IconName::Truck,
            Tab::CutPlan => IconName::Frame,
            Tab::Reserve => IconName::BookOpen,
            Tab::Trace => IconName::Search,
            Tab::Quality => IconName::ShieldCheck,
            Tab::Transfers => IconName::Package,
            Tab::Locations => IconName::HardDrive,
            Tab::ReelAssets => IconName::Package,
            Tab::StockPolicy => IconName::ShieldCheck,
            Tab::Skus => IconName::FileText,
            Tab::Partners => IconName::Users,
            Tab::Purchase => IconName::ShoppingCart,
            Tab::Quotes => IconName::FileText,
            Tab::Sales => IconName::ReceiptText,
            Tab::Shipments => IconName::Truck,
            Tab::Printing => IconName::Printer,
            Tab::Returns => IconName::RotateCcw,
            Tab::Reports => IconName::ChartPie,
            Tab::Finance => IconName::Wallet,
            Tab::Invoices => IconName::ReceiptText,
            Tab::Ai => IconName::Network,
            Tab::Users => IconName::Users,
            Tab::Settings => IconName::Settings,
        }
    }
}

pub struct Workbench {
    pub workspace_id: uuid::Uuid,
    pub runtime: Handle,
    /// 数据后端：Solo 是本机 SQLite 直调服务，Business 是企业服务器 HTTP 客户端。
    pub backend: Arc<dyn WorkspaceBackend>,
    /// 界面文案里的使用方式（“仅此电脑使用” / “已连接企业服务器”）。
    pub mode_label: &'static str,
    pub access: WorkspaceAccess,
    pub company: Company,
    /// 默认仓库（入库和配盘的库位说明用）。
    pub warehouse: Warehouse,
    /// 同组织仓库列表（盘号移库目的仓选择用）。
    pub warehouses: Vec<Warehouse>,
    pub skus: Vec<Sku>,
    pub reels: Vec<CableReel>,
    pub partners: Vec<BusinessPartner>,
    pub purchase_orders: Vec<(PurchaseOrder, Vec<PurchaseOrderLine>)>,
    pub goods_receipts: Vec<(GoodsReceipt, Vec<GoodsReceiptLine>)>,
    pub sales_quotes: Vec<(SalesQuote, Vec<SalesQuoteLine>)>,
    pub quality_inspections: Vec<QualityInspection>,
    pub sales_orders: Vec<(SalesOrder, Vec<SalesOrderLine>)>,
    pub shipments: Vec<ShipmentState>,
    pub order_reservations: Vec<StockReservation>,
    pub finance_documents: Vec<cablepilot_core::domain::purchase::FinanceDocument>,
    pub finance_payments: Vec<(
        cablepilot_core::domain::finance::FinancePayment,
        Vec<cablepilot_core::domain::finance::PaymentAllocation>,
    )>,
    pub finance_aging: cablepilot_core::domain::finance::FinanceAgingReport,
    pub invoice_form: invoices::InvoicesForm,
    pub transfer_orders: Vec<TransferOrderResult>,
    pub warehouse_zones: Vec<cablepilot_core::domain::location::WarehouseZoneTree>,
    pub warehouse_racks: Vec<cablepilot_core::domain::location::WarehouseRack>,
    pub warehouse_locations: Vec<cablepilot_core::domain::location::WarehouseLocation>,
    pub reel_location_moves: Vec<cablepilot_core::domain::location::ReelLocationMove>,
    pub reel_asset_settings: cablepilot_core::domain::reel_asset::CompanySettings,
    pub reel_assets: Vec<cablepilot_core::domain::reel_asset::ReelAssetState>,
    pub settle_form: finance::SettleDraft,
    pub tab: Tab,
    pub open_tabs: Vec<Tab>,
    pub sidebar_collapsed: bool,
    pub reel_table: Option<crate::views::reel_table::ReelTableState>,
    /// 全局错误提示（警示条）。
    pub error: Option<SharedString>,
    /// 上一次成功操作的说明（成功条）。
    pub notice: Option<SharedString>,
    pub receive: receive::ReceiveForm,
    pub cut: cut::CutForm,
    pub issue: issue_whole::IssueForm,
    pub plan: cut_plan::PlanForm,
    pub reserve: reserve::ReserveForm,
    pub trace: reel_trace::TraceForm,
    pub sku_form: skus::SkuForm,
    pub import_panel: import::ImportPanel,
    pub opening_stock: opening_stock::OpeningStockPanel,
    pub task_center: task_center::TaskCenter,
    pub partner_form: partners::PartnerForm,
    pub purchase_form: purchase::PurchaseForm,
    pub quote_form: quotes::QuotesForm,
    pub sales_form: sales::SalesForm,
    pub shipment_form: shipments::ShipmentsForm,
    pub shipment_table: Option<shipments::ShipmentTableState>,
    pub returns_form: returns::ReturnsForm,
    pub report_form: reports::ReportForm,
    pub users_form: users::UsersForm,
    pub transfers_form: transfers::TransfersForm,
    pub locations_form: locations::LocationsForm,
    pub reel_asset_form: reel_asset::ReelAssetsForm,
    pub stock_form: stock_policy::StockPolicyForm,
    pub quality_form: quality::QualityForm,
    pub fulfillment_form: fulfillment::FulfillmentForm,
    pub ai_form: ai::AiForm,
    pub printing_form: printing::PrintingForm,
    pub mobile_pairing: Option<MobilePairingInfo>,
    pub mobile_devices: Vec<cablepilot_core::domain::identity::SessionInfo>,
    pub mobile_busy: bool,
}

impl Workbench {
    /// 通用附件面板按来源类型保留独立状态，避免不同业务复用同一份待重试请求。
    /// 销售交付附件由物流签收页的专用凭证界面负责，不进入通用面板。
    pub fn attachment_panel_mut(
        &mut self,
        source_type: AttachmentSourceType,
    ) -> Option<&mut attachments::AttachmentPanel> {
        match source_type {
            AttachmentSourceType::ProductSku => Some(&mut self.sku_form.attachments),
            AttachmentSourceType::BusinessPartner => Some(&mut self.partner_form.attachments),
            AttachmentSourceType::SalesQuote => Some(&mut self.quote_form.attachments),
            AttachmentSourceType::SalesOrder => Some(&mut self.sales_form.attachments),
            AttachmentSourceType::PurchaseOrder => Some(&mut self.purchase_form.attachments),
            AttachmentSourceType::GoodsReceipt => Some(&mut self.purchase_form.receipt_attachments),
            AttachmentSourceType::QualityInspection => Some(&mut self.quality_form.attachments),
            AttachmentSourceType::SalesDelivery => None,
        }
    }

    pub fn new(
        runtime: Handle,
        backend: Arc<dyn WorkspaceBackend>,
        data: WorkspaceData,
        mode_label: &'static str,
    ) -> Workbench {
        let initial_tab = Tab::all()
            .into_iter()
            .find(|tab| tab.is_available(&data.access))
            .unwrap_or(Tab::Settings);
        Workbench {
            workspace_id: uuid::Uuid::new_v4(),
            runtime,
            backend,
            mode_label,
            access: data.access,
            company: data.company,
            warehouse: data.warehouse,
            warehouses: data.warehouses,
            skus: data.skus,
            reels: data.reels,
            partners: data.partners,
            purchase_orders: data.purchase_orders,
            goods_receipts: data.goods_receipts,
            sales_quotes: data.sales_quotes,
            quality_inspections: data.quality_inspections,
            sales_orders: data.sales_orders,
            shipments: data.shipments,
            order_reservations: data.order_reservations,
            finance_documents: data.finance_documents,
            finance_payments: data.finance_payments,
            finance_aging: data.finance_aging,
            invoice_form: invoices::InvoicesForm::default(),
            transfer_orders: data.transfer_orders,
            warehouse_zones: data.warehouse_zones,
            warehouse_racks: data.warehouse_racks,
            warehouse_locations: data.warehouse_locations,
            reel_location_moves: data.reel_location_moves,
            reel_asset_settings: data.reel_asset_settings,
            reel_assets: data.reel_assets,
            settle_form: finance::SettleDraft::default(),
            tab: initial_tab,
            open_tabs: vec![initial_tab],
            sidebar_collapsed: false,
            reel_table: None,
            error: None,
            notice: None,
            receive: receive::ReceiveForm::default(),
            cut: cut::CutForm::default(),
            issue: issue_whole::IssueForm::default(),
            plan: cut_plan::PlanForm::default(),
            reserve: reserve::ReserveForm::default(),
            trace: reel_trace::TraceForm::default(),
            sku_form: skus::SkuForm::default(),
            import_panel: import::ImportPanel::default(),
            opening_stock: opening_stock::OpeningStockPanel::default(),
            task_center: task_center::TaskCenter::default(),
            partner_form: partners::PartnerForm::default(),
            purchase_form: purchase::PurchaseForm::default(),
            quote_form: quotes::QuotesForm::default(),
            sales_form: sales::SalesForm::default(),
            shipment_form: shipments::ShipmentsForm::default(),
            shipment_table: None,
            returns_form: returns::ReturnsForm::default(),
            report_form: reports::ReportForm::default(),
            users_form: users::UsersForm::default(),
            transfers_form: transfers::TransfersForm::default(),
            locations_form: locations::LocationsForm::default(),
            reel_asset_form: reel_asset::ReelAssetsForm::default(),
            stock_form: stock_policy::StockPolicyForm::default(),
            quality_form: quality::QualityForm::default(),
            fulfillment_form: fulfillment::FulfillmentForm::default(),
            ai_form: ai::AiForm::default(),
            printing_form: printing::PrintingForm::default(),
            mobile_pairing: None,
            mobile_devices: Vec::new(),
            mobile_busy: false,
        }
    }

    /// 重新加载基础数据（企业、仓库、商品、盘号）。
    pub fn refresh(&mut self) {
        if self.reel_asset_form.unknown_write.is_some() {
            self.set_error("请先重试结果未知的盘具写请求，再刷新数据");
            return;
        }
        let backend = self.backend.clone();
        let result = self.runtime.block_on(backend.load());
        match result {
            Ok(data) => {
                self.company = data.company;
                self.warehouse = data.warehouse;
                self.warehouses = data.warehouses;
                self.skus = data.skus;
                self.reels = data.reels;
                self.partners = data.partners;
                self.purchase_orders = data.purchase_orders;
                self.goods_receipts = data.goods_receipts;
                self.sales_quotes = data.sales_quotes;
                self.quality_inspections = data.quality_inspections;
                self.sales_orders = data.sales_orders;
                self.shipments = data.shipments;
                self.order_reservations = data.order_reservations;
                self.finance_documents = data.finance_documents;
                self.finance_payments = data.finance_payments;
                self.finance_aging = data.finance_aging;
                self.transfer_orders = data.transfer_orders;
                self.warehouse_zones = data.warehouse_zones;
                self.warehouse_racks = data.warehouse_racks;
                self.warehouse_locations = data.warehouse_locations;
                self.reel_location_moves = data.reel_location_moves;
                self.reel_asset_settings = data.reel_asset_settings;
                self.reel_assets = data.reel_assets;
                self.reel_asset_form.invalidate(&self.reel_assets);
                self.access = data.access.clone();
                self.invoice_form.invalidate();
                self.printing_form.invalidate();
                self.stock_form.invalidate();
                self.open_tabs.retain(|tab| tab.is_available(&data.access));
                if self.open_tabs.is_empty() {
                    self.open_tabs.push(Tab::Settings);
                }
                if !self.open_tabs.contains(&self.tab) {
                    self.tab = self.open_tabs[0];
                }
                self.error = None;
            }
            Err(e) => self.error = Some(format!("刷新数据失败：{e}").into()),
        }
    }

    pub fn set_notice(&mut self, text: impl Into<SharedString>) {
        self.notice = Some(text.into());
        self.error = None;
    }

    pub fn set_error(&mut self, text: impl Into<SharedString>) {
        self.error = Some(text.into());
        self.notice = None;
    }

    /// 解析用户输入的数字，出错时设置全局错误并返回 None。
    pub fn parse_decimal(&mut self, text: &str, field: &str) -> Option<Decimal> {
        let text = text.trim();
        if text.is_empty() {
            self.set_error(format!("{field} 不能为空"));
            return None;
        }
        match Decimal::from_str(text) {
            Ok(value) => Some(value),
            Err(_) => {
                self.set_error(format!("{field} 不是合法的数字：{text}"));
                None
            }
        }
    }

    /// 创建还没建过的表单输入框。输入框的 Entity 需要 Window 才能创建，
    /// 所以延迟到第一次渲染时建，建过就跳过。
    pub fn ensure_forms(&mut self, window: &mut Window, cx: &mut Context<CablePilotApp>) {
        self.receive.ensure(window, cx);
        self.cut.ensure(window, cx);
        self.plan.ensure(window, cx);
        self.reserve.ensure(window, cx);
        self.sku_form.ensure(window, cx);
        self.transfers_form.ensure(window, cx);
        self.locations_form.ensure(window, cx);
        self.reel_asset_form.ensure(window, cx);
        self.stock_form.ensure(window, cx);
        self.quality_form.ensure(window, cx);
        self.fulfillment_form.ensure(window, cx);
        self.shipment_form.ensure(window, cx);
        self.invoice_form.ensure(window, cx);
    }
}

/// 工作台整体布局：紧凑工具栏 + 分组导航栏 + 多标签内容区 + 状态栏。
pub fn render(
    app: &mut CablePilotApp,
    window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let wb = app.workbench.as_mut().expect("工作台未初始化");
    wb.ensure_forms(window, cx);
    if wb.reel_table.is_none() {
        wb.reel_table = Some(crate::views::reel_table::ReelTableState::new(
            &wb.reels,
            &wb.skus,
            &wb.warehouse_locations,
            window,
            cx,
        ));
    }
    if let Some(table) = wb.reel_table.as_ref() {
        table.sync(&wb.reels, &wb.skus, &wb.warehouse_locations, cx);
    }

    let current = wb.tab;
    let mode_label = wb.mode_label;
    let company = wb.company.name.clone();
    let warehouse = wb.warehouse.code.clone();
    let sku_count = wb.skus.len();
    let reel_count = wb.reels.len();
    let collapsed = wb.sidebar_collapsed;
    let open_tabs = wb.open_tabs.clone();
    let selected_index = open_tabs
        .iter()
        .position(|tab| *tab == current)
        .unwrap_or(0);
    let alerts: AnyElement = alert_bar(wb).into_any_element();
    let access = wb.access.clone();
    let display_name = access.display_name.clone();

    let content = if !current.is_available(&access) {
        no_permission(current)
    } else {
        match current {
            Tab::Reels => crate::views::reel_table::render_reels_tab(app, window, cx),
            Tab::Receive => receive::render(app, window, cx),
            Tab::Cut => cut::render(app, window, cx),
            Tab::IssueWhole => issue_whole::render(app, window, cx),
            Tab::Fulfillment => fulfillment::render(app, window, cx),
            Tab::CutPlan => cut_plan::render(app, window, cx),
            Tab::Reserve => reserve::render(app, window, cx),
            Tab::Trace => reel_trace::render(app, window, cx),
            Tab::Quality => quality::render(app, window, cx),
            Tab::Transfers => transfers::render(app, window, cx),
            Tab::Locations => locations::render(app, window, cx),
            Tab::ReelAssets => reel_asset::render(app, window, cx),
            Tab::StockPolicy => stock_policy::render(app, window, cx),
            Tab::Skus => skus::render(app, window, cx),
            Tab::Partners => partners::render(app, window, cx),
            Tab::Purchase => purchase::render(app, window, cx),
            Tab::Quotes => quotes::render(app, window, cx),
            Tab::Sales => sales::render(app, window, cx),
            Tab::Shipments => shipments::render(app, window, cx),
            Tab::Printing => printing::render(app, window, cx),
            Tab::Returns => returns::render(app, window, cx),
            Tab::Reports => reports::render(app, window, cx),
            Tab::Finance => finance::render(app, window, cx),
            Tab::Invoices => invoices::render(app, window, cx),
            Tab::Ai => ai::render(app, window, cx),
            Tab::Users => users::render(app, window, cx),
            Tab::Settings => settings::render(app, window, cx),
        }
    };

    let view = cx.weak_entity();
    let sidebar_view = view.clone();
    let groups = [
        sidebar_group(
            "库存仓储",
            [
                Tab::Reels,
                Tab::Receive,
                Tab::Cut,
                Tab::IssueWhole,
                Tab::Fulfillment,
                Tab::CutPlan,
                Tab::Reserve,
                Tab::Trace,
                Tab::Quality,
                Tab::Transfers,
                Tab::Locations,
                Tab::ReelAssets,
                Tab::StockPolicy,
            ],
            current,
            &access,
            collapsed,
            &sidebar_view,
        ),
        sidebar_group(
            "基础资料",
            [Tab::Skus, Tab::Partners],
            current,
            &access,
            collapsed,
            &sidebar_view,
        ),
        sidebar_group(
            "业务管理",
            [
                Tab::Purchase,
                Tab::Quotes,
                Tab::Sales,
                Tab::Shipments,
                Tab::Printing,
                Tab::Returns,
            ],
            current,
            &access,
            collapsed,
            &sidebar_view,
        ),
        sidebar_group(
            "分析财务",
            [Tab::Reports, Tab::Finance, Tab::Invoices, Tab::Ai],
            current,
            &access,
            collapsed,
            &sidebar_view,
        ),
        sidebar_group(
            "系统",
            [Tab::Users, Tab::Settings],
            current,
            &access,
            collapsed,
            &sidebar_view,
        ),
    ];
    let sidebar = div()
        .id("workspace-sidebar")
        .w(if collapsed { px(44.) } else { px(144.) })
        .h_full()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .overflow_hidden()
        .border_r_1()
        .border_color(color(theme::BORDER))
        .bg(color(theme::SIDEBAR))
        .child(
            div()
                .id("workspace-sidebar-scroll")
                .flex_1()
                .min_h_0()
                .w_full()
                .overflow_y_scroll()
                .py_1()
                .flex()
                .flex_col()
                .gap_1()
                .children(groups),
        );

    let toolbar_title = if open_tabs.len() > 1 {
        company.clone()
    } else {
        format!("{} · {}", current.label(), company)
    };
    let toolbar = Toolbar::new("workspace-toolbar")
        .w_full()
        .min_w_0()
        .h(px(32.))
        .xsmall()
        .px_1()
        .gap_0p5()
        .border_b_1()
        .border_color(color(theme::BORDER))
        .bg(color(theme::SURFACE))
        .child(
            Button::new("toggle-sidebar")
                .icon(
                    Icon::new(if collapsed {
                        IconName::PanelLeftOpen
                    } else {
                        IconName::PanelLeftClose
                    })
                    .text_color(color(theme::TEXT_SECONDARY)),
                )
                .w(px(28.))
                .h(px(26.))
                .rounded(ButtonRounded::None)
                .ghost()
                .accessibility_label("显示或隐藏导航栏")
                .tooltip("导航栏 (Ctrl+B)")
                .on_click(cx.listener(|app, _, _, cx| {
                    app.toggle_sidebar();
                    cx.notify();
                })),
        )
        .content(div().w(px(1.)).h_4().mx_1().bg(color(theme::BORDER)))
        .content(
            div()
                .flex_1()
                .min_w_0()
                .px_1()
                .text_sm()
                .font_weight(FontWeight::MEDIUM)
                .child(toolbar_title),
        )
        .content(
            div()
                .flex_shrink_0()
                .text_xs()
                .text_color(color(theme::TEXT_SECONDARY))
                .child(mode_label),
        )
        .child(
            Button::new("refresh-workspace")
                .icon(IconName::RefreshCw)
                .label("刷新")
                .rounded(ButtonRounded::None)
                .ghost()
                .tooltip("刷新数据 (F5)")
                .on_click(cx.listener(|app, _, _, cx| {
                    app.refresh_workspace();
                    cx.notify();
                })),
        )
        .child(
            Button::new("open-command-palette")
                .icon(IconName::Search)
                .label("搜索")
                .rounded(ButtonRounded::None)
                .ghost()
                .tooltip("搜索功能 (Ctrl+K)")
                .on_click(cx.listener(|app, _, window, cx| {
                    app.open_command_palette(window, cx);
                })),
        );

    let tab_view = view.clone();
    let tab_open_tabs = open_tabs.clone();
    let mut tab_bar = TabBar::new("workspace-tabs")
        .w_full()
        .min_w_0()
        .selected_index(selected_index)
        .menu(true)
        .h(px(30.))
        .px_1()
        .border_b_1()
        .border_color(color(theme::BORDER))
        .bg(color(theme::SURFACE_MUTED))
        .on_click(move |index, _, cx| {
            if let Some(tab) = tab_open_tabs.get(*index).copied() {
                let _ = tab_view.update(cx, |app, cx| {
                    app.open_tab(tab);
                    cx.notify();
                });
            }
        });
    for tab in &open_tabs {
        let close_view = view.clone();
        let close_tab = *tab;
        let close_button = Button::new(SharedString::from(format!("close-tab-{tab:?}")))
            .icon(Icon::new(IconName::Close).text_color(color(theme::TEXT_SECONDARY)))
            .w(px(20.))
            .h(px(20.))
            .xsmall()
            .ghost()
            .accessibility_label(format!("关闭{}标签", tab.label()))
            .tooltip("关闭标签 (Ctrl+W)")
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                let _ = close_view.update(cx, |app, cx| {
                    if app.workbench.as_ref().is_some_and(|wb| wb.tab == close_tab) {
                        app.close_tab();
                    } else if let Some(wb) = app.workbench.as_mut() {
                        wb.open_tabs.retain(|tab| *tab != close_tab);
                    }
                    cx.notify();
                });
            });
        tab_bar = tab_bar.child(
            WorkspaceTab::new()
                .label(tab.label())
                .max_w(px(160.))
                .suffix(close_button),
        );
    }

    let tabs = if open_tabs.len() > 1 {
        tab_bar.into_any_element()
    } else {
        div().into_any_element()
    };

    let mut content_area = div()
        .id("workbench-content")
        .w_full()
        .min_w_0()
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .bg(color(theme::BACKGROUND))
        .child(alerts);
    content_area =
        if current == Tab::Reels || current == Tab::Invoices || current == Tab::StockPolicy {
            content_area
                .overflow_hidden()
                .child(div().flex_1().min_h_0().child(content))
        } else {
            content_area
                .overflow_y_scroll()
                .px_3()
                .py_2()
                .child(content)
        };

    let task_drawer = task_center::render(app, cx);
    let wb = app.workbench.as_mut().expect("工作台未初始化");
    let can_import = access.can("master.sku.manage");
    let can_background = access.can("report.view");
    let active_tasks = wb.task_center.active_count(can_import, can_background);
    let task_center_open = wb.task_center.open && (can_import || can_background);
    let mut statusbar = StatusBar::new()
        .h(px(24.))
        .flex_shrink_0()
        .px_1()
        .gap_1()
        .left(if mode_label.contains("服务器") {
            "连接：企业服务器"
        } else {
            "连接：本机 SQLite"
        })
        .left(format!("仓库：{warehouse}"))
        .left(format!("商品 {sku_count} · 盘号 {reel_count}"))
        .left(format!("用户：{display_name}"));
    if can_import || can_background {
        statusbar = statusbar.right(
            Button::new("toggle-task-center")
                .label(if active_tasks > 0 {
                    format!("任务中心 ({active_tasks})")
                } else {
                    "任务中心".into()
                })
                .xsmall()
                .compact()
                .ghost()
                .tooltip("查看导入与后台任务")
                .on_click(cx.listener(|app, _, _, cx| {
                    let wb = app.workbench.as_mut().unwrap();
                    wb.task_center.open = !wb.task_center.open;
                    cx.notify();
                })),
        );
    }
    let statusbar = statusbar
        .right("F5 刷新 · Ctrl+K 搜索 · Ctrl+Tab 切换标签")
        .right(format!("CablePilot {}", env!("CARGO_PKG_VERSION")));

    div()
        .size_full()
        .flex()
        .flex_col()
        .child(toolbar)
        .child(
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_row()
                .overflow_hidden()
                .child(sidebar)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .min_h_0()
                        .flex()
                        .flex_col()
                        .child(tabs)
                        .child(content_area),
                ),
        )
        .when(task_center_open, |view| {
            view.bg(color(theme::SURFACE_MUTED))
        })
        .child(task_drawer)
        .child(statusbar)
        .into_any_element()
}

fn sidebar_group<const N: usize>(
    label: &'static str,
    tabs: [Tab; N],
    current: Tab,
    access: &WorkspaceAccess,
    collapsed: bool,
    view: &WeakEntity<CablePilotApp>,
) -> AnyElement {
    let items: Vec<_> = tabs
        .into_iter()
        .filter(|tab| tab.is_available(access))
        .map(|tab| sidebar_item(tab, current, access, collapsed, view))
        .collect();
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap_0p5()
        .when(!collapsed, |this| {
            this.child(
                div()
                    .flex_shrink_0()
                    .h(px(20.))
                    .px_2()
                    .flex()
                    .items_center()
                    .text_size(px(11.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(color(theme::TEXT_SECONDARY))
                    .child(label),
            )
        })
        .children(items)
        .when(collapsed, |this| {
            this.child(div().h_px().mx_2().my_1().bg(color(theme::BORDER)))
        })
        .into_any_element()
}

fn sidebar_item(
    tab: Tab,
    current: Tab,
    access: &WorkspaceAccess,
    collapsed: bool,
    view: &WeakEntity<CablePilotApp>,
) -> AnyElement {
    let selected = tab == current;
    let view = view.clone();
    div()
        .w_full()
        .h(px(25.))
        .flex_shrink_0()
        .border_l_2()
        .border_color(if selected {
            color(theme::ACCENT)
        } else {
            gpui::transparent_black()
        })
        .when(selected, |this| this.bg(color(theme::SELECTED)))
        .child(
            Button::new(SharedString::from(format!("sidebar-{tab:?}")))
                .icon(tab.icon())
                .when(!collapsed, |button| button.label(tab.label()))
                .accessibility_label(tab.label())
                .compact()
                .rounded(ButtonRounded::None)
                .ghost()
                .text_color(if selected {
                    color(theme::TEXT)
                } else {
                    color(theme::TEXT_SECONDARY)
                })
                .w_full()
                .h_full()
                .when(!collapsed, |button| button.justify_start().px_2())
                .when(collapsed, |button| {
                    button.justify_center().tooltip(tab.label())
                })
                .disabled(!tab.is_available(access))
                .on_click(move |_, _, cx| {
                    let _ = view.update(cx, |app, cx| {
                        app.open_tab(tab);
                        cx.notify();
                    });
                }),
        )
        .into_any_element()
}

fn no_permission(tab: Tab) -> AnyElement {
    div()
        .w_full()
        .p_6()
        .flex_col()
        .gap_2()
        .child(section_title(tab.label()))
        .child(
            div()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("当前账号无权使用此功能，请联系管理员分配角色。"),
        )
        .into_any_element()
}

// ---------- 各功能页共用的小部件 ----------

/// 读输入框文本（输入框还没创建时是空字符串）。
pub fn text_of(state: &Option<Entity<InputState>>, cx: &Context<CablePilotApp>) -> String {
    match state {
        Some(state) => state.read(cx).value().to_string(),
        None => String::new(),
    }
}

/// 清空输入框（提交成功后调用）。
pub fn clear(
    state: &mut Option<Entity<InputState>>,
    window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) {
    if let Some(state) = state {
        state.update(cx, |s, s_cx| s.set_value("", window, s_cx));
    }
}

/// 表单字段：标签在左、输入框在右的紧凑单行（桌面 ERP 风格，规格 9.1）。
pub fn field(label: &'static str, state: &Entity<InputState>, width: f32) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .child(
            div()
                .w(px(110.))
                .flex_shrink_0()
                .text_size(px(12.5))
                .text_right()
                .text_color(color(theme::TEXT_SECONDARY))
                .child(label),
        )
        .child(Input::new(state).w(px(width)).text_size(px(13.)))
}

/// 小节标题：紧凑、带底部分隔线（工具栏分组风格，规格 9.1 页面工具栏）。
pub fn section_title(text: impl AsRef<str>) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .items_baseline()
        .gap_2()
        .border_b_1()
        .border_color(color(theme::BORDER))
        .pb_1()
        .child(
            div()
                .font_weight(FontWeight::BOLD)
                .text_size(px(13.))
                .child(text.as_ref().to_owned()),
        )
}

/// 一个可点的“选择行”（表单里挑商品 / 盘号用）。
/// 用 Button 而不是裸 div：进辅助功能树，键盘和自动化都能操作（规格 21.3 第 6 条）。
pub fn picker_row(
    id: impl Into<ElementId>,
    label: String,
    detail: String,
    selected: bool,
    cx: &mut Context<CablePilotApp>,
    on_click: impl Fn(&mut CablePilotApp, &mut Context<CablePilotApp>) + 'static,
) -> impl IntoElement {
    let text = if detail.is_empty() {
        label
    } else {
        format!("{label}  ·  {detail}")
    };
    let mut button = Button::new(id.into()).label(text).w_full().compact();
    button = if selected {
        button.primary()
    } else {
        button.ghost()
    };
    button.on_click(cx.listener(move |app, _, _, cx| {
        on_click(app, cx);
        cx.notify();
    }))
}

/// 错误 / 成功提示条。
pub fn alert_bar(wb: &Workbench) -> impl IntoElement {
    let mut bar = div().flex().flex_col().gap_2();
    if let Some(error) = &wb.error {
        bar = bar.child(
            div()
                .px_3()
                .py_2()
                .border_l_3()
                .border_color(color(0xC73545))
                .bg(color(0xFBEAEC))
                .text_color(color(0x8F1F2D))
                .child(error.clone()),
        );
    }
    if let Some(notice) = &wb.notice {
        bar = bar.child(
            div()
                .px_3()
                .py_2()
                .border_1()
                .border_color(color(theme::BORDER))
                .bg(color(theme::SURFACE))
                .text_color(color(theme::ACCENT))
                .child(notice.clone()),
        );
    }
    bar
}

/// 解析 Result，成功提示 / 失败提示统一处理。
pub fn finish_action(
    wb: &mut Workbench,
    action: &str,
    result: Result<(), AppError>,
    refresh: bool,
) {
    match result {
        Ok(()) => {
            if refresh {
                wb.refresh();
                if wb.error.is_some() {
                    return;
                }
            }
            wb.set_notice(format!("{action} 完成"));
        }
        Err(e) => wb.set_error(format!("{action} 失败：{e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::{Tab, WorkspaceAccess};
    use cablepilot_core::domain::identity::permission;

    #[test]
    fn locations_tab_requires_inventory_view_and_reels_module() {
        let access = WorkspaceAccess {
            display_name: "库位查看员".into(),
            permissions: vec![permission::INVENTORY_VIEW.into()],
            unavailable_modules: Vec::new(),
            reel_asset_amounts_redacted: false,
        };
        assert!(Tab::Locations.is_available(&access));
        assert_eq!(Tab::Locations.label(), "库位移库");
        let mut blocked = access.clone();
        blocked.unavailable_modules.push("reels".into());
        assert!(!Tab::Locations.is_available(&blocked));
        let mut no_permission = access;
        no_permission.permissions.clear();
        assert!(!Tab::Locations.is_available(&no_permission));
    }

    #[test]
    fn reel_assets_tab_requires_inventory_view_and_enabled_module() {
        let access = WorkspaceAccess {
            display_name: "盘具查看员".into(),
            permissions: vec![permission::INVENTORY_VIEW.into()],
            unavailable_modules: Vec::new(),
            reel_asset_amounts_redacted: false,
        };
        assert!(Tab::ReelAssets.is_available(&access));
        assert_eq!(Tab::ReelAssets.label(), "盘具借还");
        assert_eq!(Tab::ReelAssets.data_module(), "reel_assets");
        let mut disabled = access.clone();
        disabled.unavailable_modules.push("reel_assets".into());
        assert!(!Tab::ReelAssets.is_available(&disabled));
        let mut no_permission = access;
        no_permission.permissions.clear();
        assert!(!Tab::ReelAssets.is_available(&no_permission));
    }

    #[test]
    fn stock_policy_tab_requires_inventory_view_and_reels_module() {
        let access = WorkspaceAccess {
            display_name: "安全库存查看员".into(),
            permissions: vec![permission::INVENTORY_VIEW.into()],
            unavailable_modules: Vec::new(),
            reel_asset_amounts_redacted: false,
        };
        assert!(Tab::StockPolicy.is_available(&access));
        assert_eq!(Tab::StockPolicy.label(), "安全库存");
        let mut blocked = access.clone();
        blocked.unavailable_modules.push("reels".into());
        assert!(!Tab::StockPolicy.is_available(&blocked));
        let mut no_permission = access;
        no_permission.permissions.clear();
        assert!(!Tab::StockPolicy.is_available(&no_permission));
    }

    #[test]
    fn invoice_tab_requires_finance_view_and_respects_module_availability() {
        let access = WorkspaceAccess {
            display_name: "财务查看员".into(),
            permissions: vec![permission::FINANCE_VIEW.into()],
            unavailable_modules: Vec::new(),
            reel_asset_amounts_redacted: false,
        };
        assert!(Tab::Invoices.is_available(&access));
        assert_eq!(Tab::Invoices.label(), "开票管理");

        let mut blocked = access.clone();
        blocked.unavailable_modules.push("finance".into());
        assert!(!Tab::Invoices.is_available(&blocked));

        let mut view_only = access;
        view_only.permissions.clear();
        assert!(!Tab::Invoices.is_available(&view_only));
    }

    #[test]
    fn print_center_remains_available_when_one_source_module_is_unavailable() {
        let access = WorkspaceAccess {
            display_name: "仓管员".into(),
            permissions: vec![permission::PRINT_DOCUMENT.into()],
            unavailable_modules: vec!["sales".into(), "purchase".into()],
            reel_asset_amounts_redacted: false,
        };
        assert!(Tab::Printing.is_available(&access));
    }
}
