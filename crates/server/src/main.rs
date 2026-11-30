//! CablePilot Server（Business 企业共享模式）。
//!
//! 用法：
//!   cablepilot-server init "某某电缆有限公司"   # 首次部署：执行迁移并创建企业账套
//!   cablepilot-server serve                      # 启动 API 服务
//!
//! 环境变量：
//!   DATABASE_URL          PostgreSQL 连接串（必填，只在服务器上配置，客户端永远拿不到）
//!   CABLEPILOT_API_TOKEN  客户端访问令牌（serve 时必填，至少 32 个字符）
//!   CABLEPILOT_LISTEN     监听地址，默认 127.0.0.1:8080；对外请放在 HTTPS 反向代理后面
//!   CABLEPILOT_ATTACHMENT_DIR  附件对象根目录；默认取 CABLEPILOT_DATA_DIR/attachments 或 ./data/attachments
//!   import-solo 从 SQLite 同名的 .attachments 目录读取源附件，并复制到上述目标目录

use cablepilot_server::{migration, routes, state};

use anyhow::{bail, Context};
use cablepilot_core::ai::AiToolRegistry;
use cablepilot_core::export::ExportService;
use cablepilot_core::services::{
    AttachmentService, AuditOutboxHandler, BackgroundJobHandler, BackgroundService,
    BackgroundWorker, FinanceService, FulfillmentService, IdentityService, InventoryService,
    OutboxWorker, PartnerService, PurchaseService, QualityService, SalesService, SetupService,
    ShipmentService,
};
use cablepilot_storage::{FileSystemAttachmentStore, PostgresDatabase};
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::sync::Arc;

/// 缆擎 CablePilot 企业服务器。
#[derive(Parser)]
#[command(
    name = "cablepilot-server",
    version,
    about = "缆擎 CablePilot 企业服务器"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// 首次部署：创建数据库表并建立企业账套。
    Init {
        /// 企业名称。
        company_name: String,
    },
    /// 启动 HTTP API 服务。
    Serve,
    /// Solo → Business 迁移：把本机 SQLite 账套的主数据和盘号导入当前 PostgreSQL。
    ///
    /// 安全规则（规格 7.1.1 F / 33.1.3）：
    /// 1. 先在本机用桌面端“备份”或直接复制 cablepilot.db 完成备份；
    /// 2. 目标 PostgreSQL 必须是尚未建账套的新库（拒绝覆盖已有账套）；
    /// 3. 迁移主数据 + 盘号当前账面，并为非空盘号写入等量期初流水、事件和余额；
    /// 4. 完成后打印行数校验报告；原 SQLite 文件保持只读（不删除、不修改）。
    ImportSolo {
        /// 本机 SQLite 文件路径（如 %LOCALAPPDATA%\CablePilot\data\cablepilot.db）。
        sqlite_path: String,
        /// 企业名称（新账套）。
        company_name: String,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let cli = Cli::parse();
    let database_url = std::env::var("DATABASE_URL").context("请设置 DATABASE_URL")?;
    let db = Arc::new(PostgresDatabase::connect(&database_url).await?);
    let setup = SetupService::new(db.clone());

    match cli.command {
        Command::Init { company_name } => {
            let company = setup.create_company(&company_name).await?;
            println!(
                "企业账套已就绪：{}（tenant_id = {}）",
                company.name, company.tenant_id
            );
            Ok(())
        }
        Command::Serve => {
            let token =
                std::env::var("CABLEPILOT_API_TOKEN").context("请设置 CABLEPILOT_API_TOKEN")?;
            if token.chars().count() < 32 {
                bail!("CABLEPILOT_API_TOKEN 至少需要 32 个字符");
            }
            let company = match setup.company().await? {
                Some(company) => company,
                None => bail!("还没有企业账套，请先运行 cablepilot-server init \"企业名称\""),
            };

            // 种入默认角色 + 确保“引导管理员”账号存在（引导令牌署名到这个账号）。
            let identity = IdentityService::new(db.clone());
            identity.seed_default_roles(company.tenant_id).await?;
            let bootstrap_user = ensure_bootstrap_admin(&identity, company.tenant_id).await?;
            let attachment_root = std::env::var_os("CABLEPILOT_ATTACHMENT_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    std::env::var_os("CABLEPILOT_DATA_DIR")
                        .map(|dir| PathBuf::from(dir).join("attachments"))
                        .unwrap_or_else(|| PathBuf::from("./data/attachments"))
                });
            let attachment_objects = Arc::new(
                FileSystemAttachmentStore::new(attachment_root)
                    .await
                    .context("无法创建附件对象存储目录")?,
            );

            let inventory = InventoryService::new(db.clone());
            let export_dir =
                std::env::var("CABLEPILOT_EXPORT_DIR").unwrap_or_else(|_| "./exports".into());
            let background = BackgroundService::new(db.clone());
            let background_worker = BackgroundWorker::new(background, 30);
            let export_handler: Arc<dyn BackgroundJobHandler> =
                Arc::new(routes::ExportJobHandler::new(
                    ExportService::new(db.clone()),
                    export_dir.clone().into(),
                ));
            let worker_tenant = company.tenant_id;
            tokio::spawn(async move {
                loop {
                    if let Err(error) = background_worker.recover(worker_tenant, 100).await {
                        tracing::error!(%error, "background job recovery failed");
                    }
                    if let Err(error) = background_worker
                        .run_once(worker_tenant, "export.csv", 4, export_handler.clone())
                        .await
                    {
                        tracing::error!(%error, "background job worker iteration failed");
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                }
            });
            let outbox_worker = OutboxWorker::new(db.clone(), 30, 50);
            let outbox_handler: Arc<dyn cablepilot_core::services::OutboxHandler> =
                Arc::new(AuditOutboxHandler::new(db.clone()));
            let outbox_tenant = company.tenant_id;
            tokio::spawn(async move {
                loop {
                    if let Err(error) = outbox_worker
                        .run_once(outbox_tenant, outbox_handler.clone())
                        .await
                    {
                        tracing::error!(%error, "outbox worker iteration failed");
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                }
            });
            let state = state::AppState {
                company: company.clone(),
                setup,
                inventory: inventory.clone(),
                partners: PartnerService::new(db.clone()),
                purchase: PurchaseService::new(db.clone(), InventoryService::new(db.clone())),
                sales: SalesService::new(db.clone(), InventoryService::new(db.clone())),
                finance: FinanceService::new(db.clone()),
                quality: QualityService::new(db.clone()),
                fulfillment: FulfillmentService::new(db.clone(), inventory),
                shipments: ShipmentService::new(db.clone()),
                attachments: AttachmentService::new(db.clone(), attachment_objects),
                upload_slots: Arc::new(tokio::sync::Semaphore::new(2)),
                ai_tools: AiToolRegistry::new(db.clone()),
                export: ExportService::new(db.clone()),
                export_dir,
                identity,
                bootstrap_token: Some(Arc::new(token)),
                bootstrap_context: cablepilot_core::domain::identity::AuthContext {
                    tenant_id: company.tenant_id,
                    user_id: bootstrap_user,
                    display_name: "引导管理员".into(),
                    permissions: cablepilot_core::domain::identity::permission::ALL
                        .iter()
                        .map(|p| p.to_string())
                        .collect(),
                    authorization:
                        cablepilot_core::domain::identity::AuthorizationPolicy::unrestricted(),
                    team_ids: Vec::new(),
                },
            };
            let listen =
                std::env::var("CABLEPILOT_LISTEN").unwrap_or_else(|_| "127.0.0.1:8080".into());
            let listener = tokio::net::TcpListener::bind(&listen).await?;
            tracing::info!("CablePilot Server 已启动：http://{listen}/api/v1/health");
            axum::serve(listener, routes::router_with_database(state, db.clone())).await?;
            Ok(())
        }
        Command::ImportSolo {
            sqlite_path,
            company_name,
        } => {
            let attachment_root = std::env::var_os("CABLEPILOT_ATTACHMENT_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    std::env::var_os("CABLEPILOT_DATA_DIR")
                        .map(|dir| PathBuf::from(dir).join("attachments"))
                        .unwrap_or_else(|| PathBuf::from("./data/attachments"))
                });
            let report = migration::migrate_sqlite_with_attachment_root(
                db.clone(),
                &sqlite_path,
                &company_name,
                Some(&attachment_root),
            )
            .await?;
            print_migration_report(&report, &sqlite_path);
            Ok(())
        }
    }
}

fn print_migration_report(report: &migration::MigrationReport, sqlite_path: &str) {
    println!("迁移完成（整个目标账套已原子提交）：");
    println!(
        "  企业/组织   1 套（tenant_id = {}）",
        report.company.tenant_id
    );
    println!(
        "  仓库        {} 个（ID 与来源一一对应）",
        report.warehouses
    );
    println!("  商品        {} 项（ID 与来源一一对应）", report.skus);
    println!("  伙伴        {} 家（ID 与来源一一对应）", report.partners);
    println!("  联系人      {} 位", report.partner_contacts);
    println!(
        "  附件        {} 个，共 {} 字节（逐项校验 SHA-256）",
        report.attachments, report.attachment_bytes
    );
    println!("  盘号        {} 盘（ID 与来源一一对应）", report.reels);
    println!(
        "  期初        {} 条流水/事件，共 {} m / {} 成本",
        report.ledger_entries, report.opening_length_m, report.opening_cost
    );
    println!("  历史单据   不迁移；附件从同名 .attachments 目录迁移；原 SQLite 保持只读归档：{sqlite_path}");
}

/// 确保“引导管理员”（免密本地账号 + admin 角色）存在，返回其用户 id。
async fn ensure_bootstrap_admin(
    identity: &IdentityService,
    tenant_id: uuid::Uuid,
) -> anyhow::Result<uuid::Uuid> {
    use cablepilot_core::domain::identity::NewUser;
    if let Some(existing) = identity.find_user_by_login("bootstrap-admin").await? {
        return Ok(existing.id);
    }
    let user = identity
        .create_user(
            tenant_id,
            NewUser {
                login_name: "bootstrap-admin".into(),
                display_name: "引导管理员".into(),
                password: None,
            },
            &["admin"],
        )
        .await?;
    Ok(user.id)
}
