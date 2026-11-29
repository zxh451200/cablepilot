use cablepilot_core::ai::AiToolRegistry;
use cablepilot_core::domain::identity::AuthContext;
use cablepilot_core::domain::master::Company;
use cablepilot_core::export::ExportService;
use cablepilot_core::services::{
    AttachmentService, FinanceService, FulfillmentService, IdentityService, InventoryService,
    InvoiceService, PartnerService, PurchaseService, QualityService, SalesService, SetupService,
    ShipmentService,
};
use std::sync::Arc;

/// 所有请求处理函数共享的状态。
#[derive(Clone)]
pub struct AppState {
    pub company: Company,
    pub setup: SetupService,
    pub inventory: InventoryService,
    pub partners: PartnerService,
    pub purchase: PurchaseService,
    pub sales: SalesService,
    pub finance: FinanceService,
    pub quality: QualityService,
    pub fulfillment: FulfillmentService,
    pub shipments: ShipmentService,
    pub attachments: AttachmentService,
    pub upload_slots: Arc<tokio::sync::Semaphore>,
    pub ai_tools: AiToolRegistry,
    pub export: ExportService,
    /// CSV 导出目录（serve 时由 CABLEPILOT_EXPORT_DIR 或 ./exports 决定）。
    pub export_dir: String,
    pub identity: IdentityService,
    /// 部署时配置的引导令牌（可选）：等同 admin，用于首次配对和建用户。
    pub bootstrap_token: Option<Arc<String>>,
    /// 引导令牌对应的认证上下文（serve 时确保了对应的“引导管理员”账号存在）。
    pub bootstrap_context: AuthContext,
}

impl AppState {
    pub fn invoices(&self) -> InvoiceService {
        self.finance.invoice_service()
    }
}
