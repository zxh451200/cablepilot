//! Solo → Business 账套迁移。
//!
//! 源库通过 SQLite `SQLITE_OPEN_READONLY` 读取，不执行建表迁移。目标账套、主数据、
//! 联系人、盘号、附件元数据、期初流水/事件/余额和默认角色在同一个目标事务中写入。
//! 附件对象在目标事务提交前完成哈希校验和免覆盖复制；失败时删除本次复制的对象。
//!
//! Solo 当前只有一个公司/组织模型。本模块保留源 tenant、organization 和所有主数据 ID，
//! 只把目标公司名称替换为命令行传入的名称；盘号期初是源库的剩余长度、剩余成本和预留，
//! 不是原始入库长度/成本。这样迁移后对账等式为：
//! `盘号剩余长度 = 期初流水净和 = 期初事件净和 = 余额在库`。

use anyhow::{bail, Context};
use cablepilot_core::domain::attachment::{
    validate_attachment_file, Attachment, AttachmentObjectKey,
};
use cablepilot_core::domain::identity::{DefaultRole, Role, DEFAULT_ROLES};
use cablepilot_core::domain::ids::{new_id, OrganizationId, ReelId, TenantId};
use cablepilot_core::domain::inventory::{
    BalanceKey, InventoryBalance, LedgerEntry, MovementKind, SourceDocumentType, SourceRef,
};
use cablepilot_core::domain::master::{Company, Sku, Warehouse};
use cablepilot_core::domain::partner::{BusinessPartner, PartnerContact};
use cablepilot_core::domain::quantity::{Meters, Money};
use cablepilot_core::domain::reel::{CableReel, QualityStatus, ReelStatus};
use cablepilot_core::repository::{Database, ReelEvent};
use cablepilot_core::AppError;
use rust_decimal::Decimal;
use sha2::{Digest, Sha256};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::FromRow;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use time::OffsetDateTime;
use tokio::fs::{self, OpenOptions};
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

/// 迁移完成后的计数和期初汇总。所有保留 ID 均与源库相同。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationReport {
    pub company: Company,
    pub warehouses: usize,
    pub skus: usize,
    pub partners: usize,
    pub partner_contacts: usize,
    pub attachments: usize,
    pub attachment_bytes: u64,
    pub reels: usize,
    /// 有剩余长度的盘号数；每个非空盘号恰有一条期初流水和一个期初事件。
    pub opening_reels: usize,
    pub ledger_entries: usize,
    pub opening_length_m: Decimal,
    pub opening_cost: Decimal,
}

/// 先从只读源库取出完整快照，再开始目标事务，避免目标事务持有期间读取源库。
#[derive(Debug, Clone)]
pub struct SoloSnapshot {
    company: Company,
    warehouses: Vec<Warehouse>,
    skus: Vec<Sku>,
    partners: Vec<BusinessPartner>,
    contacts: Vec<PartnerContact>,
    attachments: Vec<Attachment>,
    attachment_source_root: Option<PathBuf>,
    reels: Vec<CableReel>,
    /// 源余额中的预留/冻结量。缺少余额时按盘号预留、冻结 0 处理。
    allocations: HashMap<ReelId, (Decimal, Decimal)>,
}

impl SoloSnapshot {
    /// 真正只读打开已有 SQLite 文件；路径不存在或不是文件时直接失败。
    /// 不调用 `SqliteDatabase::open`，因此不会创建目录/文件或运行 schema migration。
    pub async fn open_readonly(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        let path = path.as_ref();
        if !path.is_file() {
            bail!("源 SQLite 文件不存在或不是普通文件：{}", path.display());
        }
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(path)
                    .create_if_missing(false)
                    .read_only(true)
                    .foreign_keys(true)
                    .busy_timeout(std::time::Duration::from_secs(5)),
            )
            .await
            .with_context(|| format!("无法以只读方式打开源 SQLite：{}", path.display()))?;

        // SQLite 的读事务保证各张表来自同一快照；pool 只开一个连接。
        let mut tx = pool
            .begin()
            .await
            .context("无法开始源 SQLite 只读快照事务")?;
        let attachment_table_exists: Option<(String,)> = sqlx::query_as(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'attachments'",
        )
        .fetch_optional(&mut *tx)
        .await?;
        let mut snapshot = read_sqlite_snapshot(&mut tx, attachment_table_exists.is_some()).await?;
        snapshot.attachment_source_root = Some(path.with_extension("attachments"));
        tx.commit()
            .await
            .context("无法完成源 SQLite 只读快照事务")?;
        Ok(snapshot)
    }

    /// 从已打开的测试源库取快照。生产路径必须使用 [`Self::open_readonly`]。
    /// 附件测试通过磁盘 SQLite 的 [`Self::open_readonly`] 路径注入源对象目录。
    pub async fn from_database(db: &dyn Database) -> anyhow::Result<Self> {
        let company = db
            .find_company()
            .await?
            .context("源 SQLite 里没有企业账套，请先在桌面端完成首次启动")?;
        let warehouses = db.list_warehouses(company.tenant_id).await?;
        let skus = db.list_skus(company.tenant_id).await?;
        let partners = db.list_partners(company.tenant_id, None).await?;
        let reels = db.list_reels(company.tenant_id).await?;
        let mut contacts = Vec::new();
        let mut allocations = HashMap::new();
        for partner in &partners {
            contacts.extend(
                db.list_partner_contacts(company.tenant_id, partner.id)
                    .await?,
            );
        }
        for reel in &reels {
            let key = balance_key(reel, company.organization_id);
            if let Some(balance) = db.get_balance(&key).await? {
                allocations.insert(reel.id, (balance.reserved, balance.blocked));
            }
        }
        Ok(Self {
            company,
            warehouses,
            skus,
            partners,
            contacts,
            attachments: Vec::new(),
            attachment_source_root: None,
            reels,
            allocations,
        })
    }

    /// 使用已校验的快照迁移。便于测试注错，也避免把源库读取耦合到目标数据库实现。
    pub async fn migrate(
        self,
        target: Arc<dyn Database>,
        company_name: &str,
    ) -> anyhow::Result<MigrationReport> {
        self.migrate_with_attachment_root(target, company_name, None)
            .await
    }

    pub async fn migrate_with_attachment_root(
        self,
        target: Arc<dyn Database>,
        company_name: &str,
        attachment_root: Option<&Path>,
    ) -> anyhow::Result<MigrationReport> {
        let company_name = company_name.trim();
        if company_name.is_empty() {
            bail!("企业名称不能为空");
        }
        if target.find_company().await?.is_some() {
            bail!("目标 PostgreSQL 已有企业账套。迁移必须使用全新库，防止覆盖正式数据。");
        }

        // 所有引用和领域不变量先校验；父盘按拓扑顺序插入，保留 parent_reel_id。
        let ordered_reels = self.validate()?;
        let company = Company {
            name: company_name.to_string(),
            ..self.company.clone()
        };
        let mut opening_reels = 0usize;
        let mut opening_length_m = Decimal::ZERO;
        let mut opening_cost = Decimal::ZERO;
        for reel in &ordered_reels {
            if !reel.remaining_length.is_zero() {
                opening_reels += 1;
                opening_length_m += reel.remaining_length.value();
                opening_cost += reel.remaining_cost_value.value();
            }
        }

        let attachment_bytes = self
            .attachments
            .iter()
            .try_fold(0u64, |total, attachment| {
                total
                    .checked_add(attachment.size_bytes)
                    .context("附件总大小溢出")
            })?;
        let mut copied_objects = Vec::with_capacity(self.attachments.len());
        let migration_result = async {
            if !self.attachments.is_empty() {
                let source_root = self
                    .attachment_source_root
                    .as_deref()
                    .context("附件迁移缺少源对象目录")?;
                let target_root = attachment_root.context("附件迁移必须指定目标对象目录")?;
                for attachment in &self.attachments {
                    copied_objects
                        .push(copy_attachment_object(source_root, target_root, attachment).await?);
                }
            }

            // 唯一一次目标提交。任何 INSERT/约束错误都会由 Transaction::drop 回滚。
            let mut tx = target.begin().await?;
            tx.insert_company(&company).await?;
            for warehouse in &self.warehouses {
                tx.insert_warehouse(warehouse).await?;
            }
            for sku in &self.skus {
                tx.insert_sku(sku).await?;
            }
            for default in DEFAULT_ROLES {
                tx.upsert_role(&default_role(default, company.tenant_id))
                    .await?;
            }
            for partner in &self.partners {
                tx.insert_partner(partner).await?;
            }
            for contact in &self.contacts {
                tx.insert_partner_contact(contact).await?;
            }
            for attachment in &self.attachments {
                tx.insert_attachment(attachment).await?;
            }

            let migration_id = new_id();
            let now = OffsetDateTime::now_utc();
            for reel in ordered_reels {
                tx.insert_reel_at(
                    reel,
                    reel.remaining_length.value(),
                    reel.remaining_cost_value,
                    reel.version,
                )
                .await?;
                if reel.remaining_length.is_zero() {
                    // 空盘没有库存，空事件/空流水的重算结果也正好是 0。
                    continue;
                }

                let key = balance_key(reel, company.organization_id);
                let (reserved, blocked) = self
                    .allocations
                    .get(&reel.id)
                    .copied()
                    .unwrap_or((reel.reserved_length.value(), Decimal::ZERO));
                let mut balance = InventoryBalance::empty(key.clone());
                balance.on_hand = reel.remaining_length.value();
                balance.reserved = reserved;
                balance.blocked = blocked;
                balance.check()?;
                tx.save_balance(&balance).await?;

                // 现有公开 API 没有独立的“迁移期初”来源类型；用盘点调整表示账套切换点，
                // 事件/流水仍采用现有领域可识别的 code。数量与成本均为源盘当前剩余量。
                let source = SourceRef {
                    doc_type: SourceDocumentType::StockAdjustment,
                    // 每盘一个期初单据号，避免多条期初流水撞到
                    // (tenant, source_type, source_id, line_no, event_type) 唯一键。
                    doc_id: reel.id,
                };
                let sku = self
                    .skus
                    .iter()
                    .find(|sku| sku.id == reel.sku_id)
                    .context("内部错误：期初流水找不到 SKU")?;
                tx.append_ledger(&LedgerEntry {
                    id: new_id(),
                    key: key.clone(),
                    source,
                    line_no: 1,
                    kind: MovementKind::StockAdjustment,
                    quantity_delta: reel.remaining_length.value(),
                    base_unit_code: sku.base_unit_code.clone(),
                    cost_delta: reel.remaining_cost_value,
                    blocked_delta: blocked,
                    correlation_id: migration_id,
                    effective_at: now,
                })
                .await?;
                tx.append_reel_event(&ReelEvent {
                    id: new_id(),
                    tenant_id: company.tenant_id,
                    reel_id: reel.id,
                    event_type: "opening_balance".into(),
                    source_document_type: source.doc_type.as_code().into(),
                    source_document_id: source.doc_id,
                    length_delta_m: reel.remaining_length.value(),
                    loss_length_m: Decimal::ZERO,
                    reservation_id: None,
                    reservation_delta_m: reserved,
                    blocked_delta_m: blocked,
                    from_warehouse_id: None,
                    to_warehouse_id: None,
                    from_location_id: None,
                    to_location_id: None,
                    reason: Some("账套迁移期初".into()),
                    actor_user_id: None,
                    occurred_at: now,
                })
                .await?;
            }
            tx.commit().await?;

            Ok(MigrationReport {
                company,
                warehouses: self.warehouses.len(),
                skus: self.skus.len(),
                partners: self.partners.len(),
                partner_contacts: self.contacts.len(),
                attachments: self.attachments.len(),
                attachment_bytes,
                reels: self.reels.len(),
                opening_reels,
                ledger_entries: opening_reels,
                opening_length_m,
                opening_cost,
            })
        }
        .await;

        if migration_result.is_err() {
            for path in copied_objects.into_iter().rev() {
                let _ = fs::remove_file(path).await;
            }
        }
        migration_result
    }

    fn validate(&self) -> anyhow::Result<Vec<&CableReel>> {
        ensure_unique("仓库", self.warehouses.iter().map(|item| item.id))?;
        ensure_unique("SKU", self.skus.iter().map(|item| item.id))?;
        ensure_unique("伙伴", self.partners.iter().map(|item| item.id))?;
        ensure_unique("联系人", self.contacts.iter().map(|item| item.id))?;
        ensure_unique("附件", self.attachments.iter().map(|item| item.id))?;
        ensure_unique(
            "附件对象",
            self.attachments.iter().map(|item| item.object_key.as_str()),
        )?;
        ensure_unique("盘号", self.reels.iter().map(|item| item.id))?;

        let warehouses: HashMap<_, _> =
            self.warehouses.iter().map(|item| (item.id, item)).collect();
        let skus: HashMap<_, _> = self.skus.iter().map(|item| (item.id, item)).collect();
        let partners: HashMap<_, _> = self.partners.iter().map(|item| (item.id, item)).collect();
        let reels: HashMap<_, _> = self.reels.iter().map(|item| (item.id, item)).collect();
        for warehouse in &self.warehouses {
            if warehouse.tenant_id != self.company.tenant_id
                || warehouse.organization_id != self.company.organization_id
            {
                bail!(
                    "仓库 {} 不属于源公司/组织 {}；当前 Solo 仅支持单组织账套",
                    warehouse.code,
                    self.company.organization_id
                );
            }
        }
        for sku in &self.skus {
            if sku.tenant_id != self.company.tenant_id {
                bail!("SKU {} 的 tenant_id 与源公司不一致", sku.code);
            }
        }
        for partner in &self.partners {
            if partner.tenant_id != self.company.tenant_id {
                bail!("伙伴 {} 的 tenant_id 与源公司不一致", partner.partner_code);
            }
        }
        for contact in &self.contacts {
            if contact.tenant_id != self.company.tenant_id
                || !partners.contains_key(&contact.partner_id)
            {
                bail!("联系人 {} 的租户或伙伴引用无效", contact.id);
            }
        }
        for attachment in &self.attachments {
            if attachment.tenant_id != self.company.tenant_id
                || attachment.organization_id != self.company.organization_id
                || !attachment.object_key.is_object()
                || attachment.acl.read_permission != attachment.source_type.read_permission()
            {
                bail!("附件 {} 的租户、组织、对象键或 ACL 无效", attachment.id);
            }
        }
        for reel in &self.reels {
            if reel.tenant_id != self.company.tenant_id
                || !skus.contains_key(&reel.sku_id)
                || !warehouses.contains_key(&reel.warehouse_id)
            {
                bail!("盘号 {} 的租户、SKU 或仓库引用无效", reel.reel_code);
            }
            reel.check_invariants()?;
            if reel.remaining_cost_value.value() < Decimal::ZERO {
                bail!("盘号 {} 的剩余成本不能为负", reel.reel_code);
            }
            if let Some(parent) = reel.parent_reel_id {
                if parent == reel.id || !reels.contains_key(&parent) {
                    bail!("盘号 {} 的父盘引用无效或形成自引用", reel.reel_code);
                }
            }
            if let Some((reserved, blocked)) = self.allocations.get(&reel.id) {
                if *reserved != reel.reserved_length.value() {
                    bail!("盘号 {} 的源余额预留与盘号预留不一致", reel.reel_code);
                }
                let balance = InventoryBalance {
                    key: balance_key(reel, self.company.organization_id),
                    on_hand: reel.remaining_length.value(),
                    reserved: *reserved,
                    blocked: *blocked,
                    version: 0,
                };
                balance.check()?;
            }
        }

        // parent_reel_id 是即时外键，必须先写父盘；循环依赖明确报错而不是静默丢字段。
        let mut ordered = Vec::with_capacity(self.reels.len());
        let mut inserted = HashSet::new();
        while ordered.len() < self.reels.len() {
            let before = ordered.len();
            for reel in &self.reels {
                if inserted.contains(&reel.id)
                    || reel
                        .parent_reel_id
                        .is_some_and(|parent| !inserted.contains(&parent))
                {
                    continue;
                }
                ordered.push(reel);
                inserted.insert(reel.id);
            }
            if ordered.len() == before {
                bail!("盘号父盘引用存在循环依赖，无法确定插入顺序");
            }
        }
        Ok(ordered)
    }
}

/// 生产入口：只读源 SQLite → 原子导入目标 Business 数据库。
pub async fn migrate_sqlite(
    target: Arc<dyn Database>,
    sqlite_path: &str,
    company_name: &str,
) -> anyhow::Result<MigrationReport> {
    migrate_sqlite_with_attachment_root(target, sqlite_path, company_name, None).await
}

pub async fn migrate_sqlite_with_attachment_root(
    target: Arc<dyn Database>,
    sqlite_path: &str,
    company_name: &str,
    attachment_root: Option<&Path>,
) -> anyhow::Result<MigrationReport> {
    let source = SoloSnapshot::open_readonly(sqlite_path).await?;
    source
        .migrate_with_attachment_root(target, company_name, attachment_root)
        .await
}

fn source_object_path(root: &Path, key: &AttachmentObjectKey) -> anyhow::Result<PathBuf> {
    let parsed = AttachmentObjectKey::from_stored(key.as_str())?;
    if !parsed.is_object() {
        bail!("源附件键不是已发布对象：{}", parsed.as_str());
    }
    let (kind, id) = parsed
        .as_str()
        .split_once('/')
        .context("附件对象键缺少层级")?;
    Ok(root.join(kind).join(id))
}

async fn copy_attachment_object(
    source_root: &Path,
    target_root: &Path,
    attachment: &Attachment,
) -> anyhow::Result<PathBuf> {
    let key = AttachmentObjectKey::from_stored(attachment.object_key.as_str())?;
    if !key.is_object() {
        bail!("附件 {} 不是已发布对象", attachment.id);
    }
    let source = source_object_path(source_root, &key)?;
    let bytes = fs::read(&source)
        .await
        .with_context(|| format!("无法读取源附件对象：{}", source.display()))?;
    validate_attachment_file(&attachment.original_name, &attachment.mime_type, &bytes)
        .with_context(|| format!("附件 {} 的源对象校验失败", attachment.id))?;
    if hex::encode(Sha256::digest(&bytes)) != attachment.sha256
        || bytes.len() as u64 != attachment.size_bytes
    {
        bail!("附件 {} 的对象大小或 SHA-256 与源账套不一致", attachment.id);
    }
    fs::create_dir_all(target_root.join("objects"))
        .await
        .with_context(|| format!("无法创建附件目标目录：{}", target_root.display()))?;
    let target = target_root.join("objects").join(
        key.as_str()
            .strip_prefix("objects/")
            .context("附件对象键缺少 objects 层级")?,
    );
    let mut created = false;
    let result = async {
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
            .await
            .with_context(|| format!("无法创建附件对象，可能已存在：{}", target.display()))?;
        created = true;
        output.write_all(&bytes).await?;
        output.sync_all().await?;
        Ok::<(), anyhow::Error>(())
    }
    .await;
    if created && result.is_err() {
        let _ = fs::remove_file(&target).await;
    }
    result?;
    Ok(target)
}

fn default_role(default: &DefaultRole, tenant_id: TenantId) -> Role {
    Role {
        id: new_id(),
        tenant_id,
        role_code: default.code.into(),
        role_name: default.name.into(),
        permissions: default
            .permissions
            .iter()
            .map(|value| value.to_string())
            .collect(),
        version: 1,
        deleted_at: None,
    }
}

fn balance_key(reel: &CableReel, organization_id: OrganizationId) -> BalanceKey {
    BalanceKey {
        tenant_id: reel.tenant_id,
        organization_id,
        warehouse_id: reel.warehouse_id,
        location_id: None,
        sku_id: reel.sku_id,
        reel_id: Some(reel.id),
        lot_code: reel.lot_code.clone(),
        quality_status: reel.quality_status.as_code().into(),
    }
}

fn ensure_unique<T: Eq + std::hash::Hash + std::fmt::Display + Copy>(
    kind: &str,
    ids: impl IntoIterator<Item = T>,
) -> anyhow::Result<()> {
    let mut seen = HashSet::new();
    for id in ids {
        if !seen.insert(id) {
            bail!("源快照存在重复{kind} ID：{id}");
        }
    }
    Ok(())
}

// ---------- 只读 SQLite 快照查询（不经过会执行迁移的 SqliteDatabase） ----------

#[derive(FromRow)]
struct CompanyRow {
    tenant_id: Uuid,
    organization_id: Uuid,
    name: String,
}

#[derive(FromRow)]
struct WarehouseRow {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    code: String,
    name: String,
}

#[derive(FromRow)]
struct SkuRow {
    id: Uuid,
    tenant_id: Uuid,
    code: String,
    name: String,
    base_unit_code: String,
    reel_tracked: bool,
    specification: Option<String>,
    status: String,
    version: i64,
}

#[derive(FromRow)]
struct PartnerRow {
    id: Uuid,
    tenant_id: Uuid,
    partner_code: String,
    partner_type: String,
    legal_name: String,
    display_name: String,
    tax_identifier: Option<String>,
    phone: Option<String>,
    email: Option<String>,
    payment_term_days: i64,
    credit_limit_e6: i64,
    status: String,
    version: i64,
}

#[derive(FromRow)]
struct ContactRow {
    id: Uuid,
    tenant_id: Uuid,
    partner_id: Uuid,
    name: String,
    phone: Option<String>,
    email: Option<String>,
    role_title: Option<String>,
    is_primary: bool,
}

#[derive(FromRow)]
struct ReelRow {
    id: Uuid,
    tenant_id: Uuid,
    sku_id: Uuid,
    warehouse_id: Uuid,
    reel_code: String,
    lot_code: Option<String>,
    parent_reel_id: Option<Uuid>,
    original_length_e6: i64,
    remaining_length_e6: i64,
    reserved_length_e6: i64,
    remaining_cost_value_e6: i64,
    quality_status: String,
    reel_status: String,
    version: i64,
}

#[derive(FromRow)]
struct AllocationRow {
    reel_id: Uuid,
    reserved_e6: i64,
    blocked_e6: i64,
}

#[derive(FromRow)]
struct AttachmentRow {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    source_type: String,
    source_id: Uuid,
    original_name: String,
    object_key: String,
    sha256: String,
    size_bytes: i64,
    mime_type: String,
    acl_visibility: String,
    acl_read_permission: String,
    created_by: Uuid,
    created_at: OffsetDateTime,
}

impl AttachmentRow {
    fn into_attachment(self) -> anyhow::Result<Attachment> {
        Ok(Attachment {
            id: self.id,
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            source_type: cablepilot_core::domain::attachment::AttachmentSourceType::from_code(
                &self.source_type,
            )
            .ok_or_else(|| AppError::Storage(format!("无效附件来源类型：{}", self.source_type)))?,
            source_id: self.source_id,
            original_name: self.original_name,
            object_key: AttachmentObjectKey::from_stored(&self.object_key)?,
            sha256: self.sha256,
            size_bytes: u64::try_from(self.size_bytes).context("源附件大小为负数")?,
            mime_type: self.mime_type,
            acl: cablepilot_core::domain::attachment::AttachmentAcl {
                visibility: cablepilot_core::domain::attachment::AttachmentVisibility::from_code(
                    &self.acl_visibility,
                )
                .ok_or_else(|| {
                    AppError::Storage(format!("无效附件可见性：{}", self.acl_visibility))
                })?,
                read_permission: self.acl_read_permission,
            },
            created_by: self.created_by,
            created_at: self.created_at,
        })
    }
}

async fn read_sqlite_snapshot(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    has_attachments: bool,
) -> anyhow::Result<SoloSnapshot> {
    let company_row: CompanyRow = sqlx::query_as(
        "SELECT t.id AS tenant_id, o.id AS organization_id, t.name \
         FROM tenants t JOIN organizations o ON o.tenant_id = t.id ORDER BY t.created_at LIMIT 1",
    )
    .fetch_optional(&mut **tx)
    .await?
    .context("源 SQLite 里没有企业账套，请先在桌面端完成首次启动")?;
    let company = Company {
        tenant_id: company_row.tenant_id,
        organization_id: company_row.organization_id,
        name: company_row.name,
    };
    let warehouse_rows: Vec<WarehouseRow> = sqlx::query_as(
        "SELECT id, tenant_id, organization_id, code, name FROM warehouses WHERE tenant_id = ? ORDER BY code",
    )
    .bind(company.tenant_id)
    .fetch_all(&mut **tx)
    .await?;
    let sku_rows: Vec<SkuRow> = sqlx::query_as(
        "SELECT id, tenant_id, code, name, base_unit_code, reel_tracked, specification, status, version FROM product_skus WHERE tenant_id = ? ORDER BY code",
    )
    .bind(company.tenant_id)
    .fetch_all(&mut **tx)
    .await?;
    let partner_rows: Vec<PartnerRow> = sqlx::query_as(
        "SELECT id, tenant_id, partner_code, partner_type, legal_name, display_name, tax_identifier, phone, email, payment_term_days, credit_limit_e6, status, version FROM business_partners WHERE tenant_id = ? ORDER BY partner_code",
    )
    .bind(company.tenant_id)
    .fetch_all(&mut **tx)
    .await?;
    let contact_rows: Vec<ContactRow> = sqlx::query_as(
        "SELECT id, tenant_id, partner_id, name, phone, email, role_title, is_primary FROM partner_contacts WHERE tenant_id = ? ORDER BY partner_id, id",
    )
    .bind(company.tenant_id)
    .fetch_all(&mut **tx)
    .await?;
    let reel_rows: Vec<ReelRow> = sqlx::query_as(
        "SELECT id, tenant_id, sku_id, warehouse_id, reel_code, lot_code, parent_reel_id, original_length_e6, remaining_length_e6, reserved_length_e6, remaining_cost_value_e6, quality_status, reel_status, version FROM cable_reels WHERE tenant_id = ? ORDER BY reel_code",
    )
    .bind(company.tenant_id)
    .fetch_all(&mut **tx)
    .await?;
    let allocation_rows: Vec<AllocationRow> = sqlx::query_as(
        "SELECT reel_id, reserved_e6, blocked_e6 FROM inventory_balances WHERE tenant_id = ? AND reel_id IS NOT NULL",
    )
    .bind(company.tenant_id)
    .fetch_all(&mut **tx)
    .await?;
    let attachment_rows = if has_attachments {
        sqlx::query_as::<_, AttachmentRow>(
            "SELECT id, tenant_id, organization_id, source_type, source_id, original_name, object_key, \
             sha256, size_bytes, mime_type, acl_visibility, acl_read_permission, created_by, created_at \
             FROM attachments WHERE tenant_id = ? AND organization_id = ? ORDER BY created_at, id",
        )
        .bind(company.tenant_id)
        .bind(company.organization_id)
        .fetch_all(&mut **tx)
        .await?
    } else {
        Vec::new()
    };

    let warehouses = warehouse_rows
        .into_iter()
        .map(|row| Warehouse {
            id: row.id,
            tenant_id: row.tenant_id,
            organization_id: row.organization_id,
            code: row.code,
            name: row.name,
        })
        .collect();
    let skus = sku_rows
        .into_iter()
        .map(|row| {
            Ok(Sku {
                id: row.id,
                tenant_id: row.tenant_id,
                code: row.code,
                name: row.name,
                base_unit_code: row.base_unit_code,
                reel_tracked: row.reel_tracked,
                specification: row.specification,
                min_stock: Decimal::ZERO,
                safety_stock: Decimal::ZERO,
                status: cablepilot_core::domain::master::SkuStatus::from_code(&row.status)
                    .ok_or_else(|| AppError::Storage(format!("无效商品状态：{}", row.status)))?,
                version: row.version,
            })
        })
        .collect::<Result<Vec<_>, AppError>>()?;
    let mut partners = Vec::with_capacity(partner_rows.len());
    for row in partner_rows {
        partners.push(BusinessPartner {
            id: row.id,
            tenant_id: row.tenant_id,
            partner_code: row.partner_code,
            partner_type: cablepilot_core::domain::partner::PartnerType::from_code(
                &row.partner_type,
            )
            .ok_or_else(|| AppError::Storage(format!("无效伙伴类型：{}", row.partner_type)))?,
            legal_name: row.legal_name,
            display_name: row.display_name,
            tax_identifier: row.tax_identifier,
            phone: row.phone,
            email: row.email,
            payment_term_days: u32::try_from(row.payment_term_days)
                .map_err(|_| AppError::Storage("付款账期不能为负".into()))?,
            credit_limit: money_from_e6(row.credit_limit_e6)?,
            status: cablepilot_core::domain::partner::PartnerStatus::from_code(&row.status)
                .ok_or_else(|| AppError::Storage(format!("无效伙伴状态：{}", row.status)))?,
            version: row.version,
        });
    }
    let contacts = contact_rows
        .into_iter()
        .map(|row| PartnerContact {
            id: row.id,
            tenant_id: row.tenant_id,
            partner_id: row.partner_id,
            name: row.name,
            phone: row.phone,
            email: row.email,
            role_title: row.role_title,
            is_primary: row.is_primary,
        })
        .collect();
    let mut reels = Vec::with_capacity(reel_rows.len());
    for row in reel_rows {
        reels.push(CableReel {
            id: row.id,
            tenant_id: row.tenant_id,
            sku_id: row.sku_id,
            warehouse_id: row.warehouse_id,
            location_id: None,
            reel_code: row.reel_code,
            lot_code: row.lot_code,
            parent_reel_id: row.parent_reel_id,
            original_length: meters_from_e6(row.original_length_e6)?,
            remaining_length: meters_from_e6(row.remaining_length_e6)?,
            reserved_length: meters_from_e6(row.reserved_length_e6)?,
            remaining_cost_value: money_from_e6(row.remaining_cost_value_e6)?,
            quality_status: QualityStatus::from_code(&row.quality_status).ok_or_else(|| {
                AppError::Storage(format!("无效质量状态：{}", row.quality_status))
            })?,
            status: ReelStatus::from_code(&row.reel_status)
                .ok_or_else(|| AppError::Storage(format!("无效盘号状态：{}", row.reel_status)))?,
            version: row.version,
        });
    }
    let allocations = allocation_rows
        .into_iter()
        .map(|row| {
            Ok((
                row.reel_id,
                (
                    decimal_from_e6(row.reserved_e6)?,
                    decimal_from_e6(row.blocked_e6)?,
                ),
            ))
        })
        .collect::<Result<HashMap<_, _>, AppError>>()?;

    let attachments = attachment_rows
        .into_iter()
        .map(AttachmentRow::into_attachment)
        .collect::<anyhow::Result<Vec<_>>>()?;

    Ok(SoloSnapshot {
        company,
        warehouses,
        skus,
        partners,
        contacts,
        attachments,
        attachment_source_root: None,
        reels,
        allocations,
    })
}

fn decimal_from_e6(value: i64) -> Result<Decimal, AppError> {
    Ok(Decimal::from(value) / Decimal::from(1_000_000))
}

fn meters_from_e6(value: i64) -> Result<Meters, AppError> {
    Meters::new(decimal_from_e6(value)?, "source_length").map_err(AppError::from)
}

fn money_from_e6(value: i64) -> Result<Money, AppError> {
    Money::new(decimal_from_e6(value)?, "source_money").map_err(AppError::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cablepilot_core::domain::identity::{permission, AuthContext, AuthorizationPolicy};
    use cablepilot_core::domain::partner::PartnerType;
    use cablepilot_core::domain::reel::QualityStatus;
    use cablepilot_core::services::inventory::{
        CutReelCommand, ReceiveReelCommand, ReserveReelCommand,
    };
    use cablepilot_core::services::{
        AttachmentService, IdentityService, InventoryService, PartnerService, SetupService,
    };
    use cablepilot_storage::SqliteDatabase;
    use sqlx::sqlite::SqlitePool;
    use std::str::FromStr;
    use tempfile::TempDir;

    fn d(value: &str) -> Decimal {
        Decimal::from_str(value).unwrap()
    }

    async fn receive(
        inventory: &InventoryService,
        company: &Company,
        sku_id: Uuid,
        warehouse_id: Uuid,
        code: &str,
        length: &str,
        cost: &str,
    ) -> CableReel {
        inventory
            .receive_reel(ReceiveReelCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                warehouse_id,
                location_id: None,
                sku_id,
                reel_code: code.into(),
                lot_code: Some("LOT-1".into()),
                length_m: d(length),
                cost_value: d(cost),
                quality_status: QualityStatus::Released,
                receipt_id: new_id(),
                line_no: 1,
                idempotency_key: new_id().to_string(),
                actor_user_id: None,
            })
            .await
            .unwrap()
            .reel
    }

    async fn source_fixture() -> (Arc<SqliteDatabase>, Company, CableReel, CableReel) {
        let db = Arc::new(SqliteDatabase::open_in_memory().await.unwrap());
        let (company, reel, empty) = populate_source(db.clone()).await;
        (db, company, reel, empty)
    }

    async fn populate_source(db: Arc<SqliteDatabase>) -> (Company, CableReel, CableReel) {
        let setup = SetupService::new(db.clone());
        let company = setup.create_company("源 Solo 公司").await.unwrap();
        let warehouse = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
        let second = Warehouse {
            id: new_id(),
            tenant_id: company.tenant_id,
            organization_id: company.organization_id,
            code: "WH02".into(),
            name: "分仓库".into(),
        };
        let mut tx = db.begin().await.unwrap();
        tx.insert_warehouse(&second).await.unwrap();
        tx.commit().await.unwrap();
        let sku = setup
            .create_sku(company.tenant_id, "CABLE-1", "电缆", true)
            .await
            .unwrap();
        let inventory = InventoryService::new(db.clone());
        let mut reel = receive(
            &inventory, &company, sku.id, second.id, "R-001", "100", "1000",
        )
        .await;
        inventory
            .cut_reel(CutReelCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                reel_id: reel.id,
                planned_length_m: d("25"),
                actual_length_m: d("25"),
                loss_length_m: Decimal::ZERO,
                tolerance_m: Decimal::ZERO,
                issue_id: new_id(),
                idempotency_key: new_id().to_string(),
                actor_user_id: None,
            })
            .await
            .unwrap();
        inventory
            .reserve_reel(ReserveReelCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                reel_id: reel.id,
                length_m: d("20"),
                order_id: new_id(),
                idempotency_key: new_id().to_string(),
                actor_user_id: None,
            })
            .await
            .unwrap();
        reel = db
            .get_reel(company.tenant_id, reel.id)
            .await
            .unwrap()
            .unwrap();
        let empty = receive(
            &inventory,
            &company,
            sku.id,
            warehouse.id,
            "R-EMPTY",
            "10",
            "100",
        )
        .await;
        inventory
            .issue_whole_reel(
                cablepilot_core::services::inventory::IssueWholeReelCommand {
                    tenant_id: company.tenant_id,
                    organization_id: company.organization_id,
                    reel_id: empty.id,
                    issue_id: new_id(),
                    idempotency_key: new_id().to_string(),
                    actor_user_id: None,
                },
            )
            .await
            .unwrap();

        let partners = PartnerService::new(db.clone());
        let partner = partners
            .create_partner(
                company.tenant_id,
                "CUST-1",
                PartnerType::Both,
                "客户有限公司",
                "客户",
                Some("税号".into()),
                Some("138".into()),
                Some("a@example.test".into()),
                30,
                d("5000"),
            )
            .await
            .unwrap();
        partners
            .add_contact(
                company.tenant_id,
                partner.id,
                "王工",
                Some("139".into()),
                Some("w@example.test".into()),
                Some("采购经理".into()),
                true,
            )
            .await
            .unwrap();
        (company, reel, empty)
    }

    async fn make_source() -> (
        Arc<SqliteDatabase>,
        SoloSnapshot,
        Company,
        CableReel,
        CableReel,
    ) {
        let (db, company, reel, empty) = source_fixture().await;
        let snapshot = SoloSnapshot::from_database(db.as_ref()).await.unwrap();
        (db, snapshot, company, reel, empty)
    }

    #[tokio::test]
    async fn migrated_books_close_and_support_cut_reserve_and_reconcile() {
        let (_source, mut snapshot, source_company, source_reel, source_empty) =
            make_source().await;
        let mut second_reel = source_reel.clone();
        second_reel.id = new_id();
        second_reel.reel_code = "R-002".into();
        second_reel.reserved_length = Meters::ZERO;
        snapshot.reels.push(second_reel);
        let target = Arc::new(SqliteDatabase::open_in_memory().await.unwrap());
        let report = snapshot
            .clone()
            .migrate(target.clone(), "目标公司")
            .await
            .unwrap();

        assert_eq!(report.company.tenant_id, source_company.tenant_id);
        assert_eq!(
            report.company.organization_id,
            source_company.organization_id
        );
        assert_eq!(report.warehouses, 2);
        assert_eq!(report.skus, 1);
        assert_eq!(report.partners, 1);
        assert_eq!(report.partner_contacts, 1);
        assert_eq!(report.opening_reels, 2);
        assert_eq!(report.opening_length_m, d("150"));
        assert_eq!(report.opening_cost, d("1500"));
        assert_eq!(report.ledger_entries, 2);

        let setup = SetupService::new(target.clone());
        let company = setup.company().await.unwrap().unwrap();
        assert_eq!(company.name, "目标公司");
        assert_eq!(setup.warehouses(company.tenant_id).await.unwrap().len(), 2);
        let sku = setup.skus(company.tenant_id).await.unwrap().remove(0);
        assert_eq!(sku.id, snapshot.skus[0].id);
        let partner = PartnerService::new(target.clone())
            .list_partners(company.tenant_id, None)
            .await
            .unwrap()
            .remove(0);
        assert_eq!(partner.id, snapshot.partners[0].id);
        let contacts = PartnerService::new(target.clone())
            .list_contacts(company.tenant_id, partner.id)
            .await
            .unwrap();
        assert_eq!(contacts.len(), 1);
        assert_eq!(contacts[0].id, snapshot.contacts[0].id);
        assert_eq!(
            IdentityService::new(target.clone())
                .roles(company.tenant_id)
                .await
                .unwrap()
                .len(),
            DEFAULT_ROLES.len()
        );

        let inventory = InventoryService::new(target.clone());
        let migrated = inventory.list_reels(company.tenant_id).await.unwrap();
        let reel = migrated
            .iter()
            .find(|item| item.id == source_reel.id)
            .unwrap();
        assert_eq!(reel.remaining_length.value(), d("75"));
        assert_eq!(reel.remaining_cost_value.value(), d("750"));
        assert_eq!(reel.reserved_length.value(), d("20"));
        assert_eq!(reel.warehouse_id, source_reel.warehouse_id);
        let key = balance_key(reel, company.organization_id);
        let balance = target.get_balance(&key).await.unwrap().unwrap();
        assert_eq!(balance.on_hand, d("75"));
        assert_eq!(balance.reserved, d("20"));
        let ledger = target
            .list_ledger_for_reel(company.tenant_id, reel.id)
            .await
            .unwrap();
        assert_eq!(ledger.len(), 1);
        assert_eq!(ledger[0].quantity_delta, d("75"));
        assert_eq!(ledger[0].cost_delta.value(), d("750"));
        let reconciliation = inventory
            .reconcile_reel(company.tenant_id, company.organization_id, reel.id)
            .await
            .unwrap();
        assert!(reconciliation.consistent, "{reconciliation:?}");
        let empty = migrated
            .iter()
            .find(|item| item.id == source_empty.id)
            .unwrap();
        assert!(target
            .list_ledger_for_reel(company.tenant_id, empty.id)
            .await
            .unwrap()
            .is_empty());
        assert!(
            inventory
                .reconcile_reel(company.tenant_id, company.organization_id, empty.id)
                .await
                .unwrap()
                .consistent
        );
        let second = migrated
            .iter()
            .find(|item| item.reel_code == "R-002")
            .unwrap();
        assert!(
            inventory
                .reconcile_reel(company.tenant_id, company.organization_id, second.id)
                .await
                .unwrap()
                .consistent
        );

        inventory
            .cut_reel(CutReelCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                reel_id: reel.id,
                planned_length_m: d("10"),
                actual_length_m: d("10"),
                loss_length_m: Decimal::ZERO,
                tolerance_m: Decimal::ZERO,
                issue_id: new_id(),
                idempotency_key: new_id().to_string(),
                actor_user_id: None,
            })
            .await
            .unwrap();
        inventory
            .reserve_reel(ReserveReelCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                reel_id: reel.id,
                length_m: d("5"),
                order_id: new_id(),
                idempotency_key: new_id().to_string(),
                actor_user_id: None,
            })
            .await
            .unwrap();
        let reconciliation = inventory
            .reconcile_reel(company.tenant_id, company.organization_id, reel.id)
            .await
            .unwrap();
        assert!(reconciliation.consistent, "{reconciliation:?}");
        let ledger = target
            .list_ledger_for_reel(company.tenant_id, reel.id)
            .await
            .unwrap();
        let net_length: Decimal = ledger.iter().map(|entry| entry.quantity_delta).sum();
        let net_cost: Decimal = ledger.iter().map(|entry| entry.cost_delta.value()).sum();
        let balance = target.get_balance(&key).await.unwrap().unwrap();
        assert_eq!(net_length, d("65"));
        assert_eq!(net_length, balance.on_hand);
        assert_eq!(net_cost, d("650"));
        assert_eq!(balance.reserved, d("25"));
    }

    #[tokio::test]
    async fn failure_rolls_back_the_entire_target_books() {
        let (_source, mut snapshot, source_company, _, _) = make_source().await;
        let mut duplicate = snapshot.partners[0].clone();
        duplicate.id = new_id();
        snapshot.partners.push(duplicate); // 第二个伙伴编码触发唯一约束，前面已写入公司和 SKU。
        let target = Arc::new(SqliteDatabase::open_in_memory().await.unwrap());
        assert!(snapshot.migrate(target.clone(), "失败目标").await.is_err());
        assert!(target.find_company().await.unwrap().is_none());
        assert!(target
            .list_warehouses(source_company.tenant_id)
            .await
            .unwrap()
            .is_empty());
        assert!(target
            .list_skus(source_company.tenant_id)
            .await
            .unwrap()
            .is_empty());
        assert!(target
            .list_reels(source_company.tenant_id)
            .await
            .unwrap()
            .is_empty());
        assert!(target
            .list_partners(source_company.tenant_id, None)
            .await
            .unwrap()
            .is_empty());
        assert!(target
            .list_roles(source_company.tenant_id)
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn refuses_existing_target_and_missing_source_without_creating_files() {
        let (_source, snapshot, _, _, _) = make_source().await;
        let target = Arc::new(SqliteDatabase::open_in_memory().await.unwrap());
        SetupService::new(target.clone())
            .create_company("已有账套")
            .await
            .unwrap();
        assert!(snapshot.migrate(target, "覆盖").await.is_err());

        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing").join("source.db");
        let error = SoloSnapshot::open_readonly(&missing).await.unwrap_err();
        assert!(error.to_string().contains("不存在"));
        assert!(!missing.exists());
        assert!(!missing.parent().unwrap().exists());
    }

    #[tokio::test]
    async fn readonly_snapshot_migrates_full_disk_source() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.db");
        let source = Arc::new(SqliteDatabase::open(&path).await.unwrap());
        let (company, reel, _) = populate_source(source.clone()).await;
        let snapshot = SoloSnapshot::open_readonly(&path).await.unwrap();
        let target = Arc::new(SqliteDatabase::open_in_memory().await.unwrap());
        let report = snapshot.migrate(target.clone(), "磁盘迁移").await.unwrap();
        assert_eq!(report.warehouses, 2);
        assert_eq!(report.partners, 1);
        assert_eq!(report.partner_contacts, 1);
        assert_eq!(report.opening_cost, d("750"));
        let inventory = InventoryService::new(target);
        let reconciliation = inventory
            .reconcile_reel(company.tenant_id, company.organization_id, reel.id)
            .await
            .unwrap();
        assert!(reconciliation.consistent, "{reconciliation:?}");
    }

    async fn disk_source_with_attachment() -> (
        TempDir,
        Arc<SqliteDatabase>,
        Company,
        Uuid,
        Attachment,
        PathBuf,
        PathBuf,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.db");
        let root = path.with_extension("attachments");
        let db = Arc::new(SqliteDatabase::open(&path).await.unwrap());
        let (company, _, _) = populate_source(db.clone()).await;
        let sku = SetupService::new(db.clone())
            .skus(company.tenant_id)
            .await
            .unwrap()
            .remove(0);
        let identity = IdentityService::new(db.clone());
        identity
            .seed_default_roles(company.tenant_id)
            .await
            .unwrap();
        let actor = identity
            .create_user(
                company.tenant_id,
                cablepilot_core::domain::identity::NewUser {
                    login_name: "attachment-migration-actor".into(),
                    display_name: "附件迁移测试用户".into(),
                    password: None,
                },
                &["admin"],
            )
            .await
            .unwrap();
        let content = b"\x89PNG\r\n\x1a\nmigration-object";
        let attachment = AttachmentService::new(
            db.clone(),
            Arc::new(
                cablepilot_storage::FileSystemAttachmentStore::new(&root)
                    .await
                    .unwrap(),
            ),
        )
        .upload(
            cablepilot_core::services::attachment::UploadAttachmentCommand {
                tenant_id: company.tenant_id,
                organization_id: company.organization_id,
                source_type: cablepilot_core::domain::attachment::AttachmentSourceType::ProductSku,
                source_id: sku.id,
                original_name: "迁移附件.png".into(),
                declared_mime: "image/png".into(),
                visibility: cablepilot_core::domain::attachment::AttachmentVisibility::Organization,
                idempotency_key: "migration-attachment".into(),
                actor: AuthContext {
                    tenant_id: company.tenant_id,
                    user_id: actor.id,
                    display_name: actor.display_name,
                    permissions: permission::ALL
                        .iter()
                        .map(|item| item.to_string())
                        .collect(),
                    authorization: AuthorizationPolicy::unrestricted(),
                    team_ids: Vec::new(),
                },
                content: content.to_vec(),
            },
        )
        .await
        .unwrap();
        let source_object = root.join("objects").join(
            attachment
                .object_key
                .as_str()
                .strip_prefix("objects/")
                .unwrap(),
        );
        (dir, db, company, sku.id, attachment, root, source_object)
    }

    #[tokio::test]
    async fn attachment_objects_and_metadata_migrate_together_and_source_stays_readonly() {
        let (dir, source, company, sku_id, attachment, source_root, source_object) =
            disk_source_with_attachment().await;
        let target_root = dir.path().join("target-attachments");
        let target = Arc::new(SqliteDatabase::open_in_memory().await.unwrap());
        let path = dir.path().join("source.db");
        let before = std::fs::read(&path).unwrap();
        let report = migrate_sqlite_with_attachment_root(
            target.clone(),
            path.to_str().unwrap(),
            "附件迁移目标",
            Some(&target_root),
        )
        .await
        .unwrap();

        assert_eq!(report.attachments, 1);
        assert_eq!(report.attachment_bytes, attachment.size_bytes);
        let migrated = target
            .list_attachments(
                company.tenant_id,
                company.organization_id,
                attachment.source_type,
                sku_id,
            )
            .await
            .unwrap();
        assert_eq!(migrated, vec![attachment.clone()]);
        let target_object = target_root.join("objects").join(
            attachment
                .object_key
                .as_str()
                .strip_prefix("objects/")
                .unwrap(),
        );
        assert_eq!(
            std::fs::read(&target_object).unwrap(),
            std::fs::read(&source_object).unwrap()
        );
        assert_eq!(
            hex::encode(Sha256::digest(std::fs::read(&target_object).unwrap())),
            attachment.sha256
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert!(!std::fs::read(&source_object).unwrap().is_empty());
        assert!(source_root.exists());
        drop(source);
    }

    #[tokio::test]
    async fn attachment_migration_rejects_missing_corrupt_and_existing_objects() {
        let (dir, source, _, _, attachment, _, source_object) = disk_source_with_attachment().await;
        let original = std::fs::read(&source_object).unwrap();
        std::fs::remove_file(&source_object).unwrap();
        let path = dir.path().join("source.db");
        let target = Arc::new(SqliteDatabase::open_in_memory().await.unwrap());
        let target_root = dir.path().join("missing-target");
        let error = migrate_sqlite_with_attachment_root(
            target.clone(),
            path.to_str().unwrap(),
            "缺对象",
            Some(&target_root),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("无法读取源附件对象"), "{error}");
        assert!(target.find_company().await.unwrap().is_none());
        assert!(!target_root.exists());

        std::fs::write(&source_object, b"corrupt").unwrap();
        let corrupt_root = dir.path().join("corrupt-target");
        let error = migrate_sqlite_with_attachment_root(
            target.clone(),
            path.to_str().unwrap(),
            "坏对象",
            Some(&corrupt_root),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("校验失败"), "{error}");
        assert!(target.find_company().await.unwrap().is_none());
        assert!(!corrupt_root.exists());

        std::fs::write(&source_object, &original).unwrap();
        let existing_root = dir.path().join("existing-target");
        let existing_object = existing_root.join("objects").join(
            attachment
                .object_key
                .as_str()
                .strip_prefix("objects/")
                .unwrap(),
        );
        std::fs::create_dir_all(existing_root.join("objects")).unwrap();
        std::fs::write(&existing_object, b"do not overwrite").unwrap();
        let before = std::fs::read(&existing_object).unwrap();
        assert!(migrate_sqlite_with_attachment_root(
            target.clone(),
            path.to_str().unwrap(),
            "对象已存在",
            Some(&existing_root),
        )
        .await
        .is_err());
        assert_eq!(std::fs::read(&existing_object).unwrap(), before);
        drop(source);
        assert!(target.find_company().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn attachment_migration_cleans_objects_copied_before_a_later_failure() {
        let (dir, source, _, _, attachment, source_root, source_object) =
            disk_source_with_attachment().await;
        let original = std::fs::read(&source_object).unwrap();
        let second_key = format!("objects/{}", new_id().simple());
        let second_object = source_root.join(&second_key);
        std::fs::write(&second_object, &original).unwrap();
        let path = dir.path().join("source.db");
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(SqliteConnectOptions::new().filename(&path))
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO attachments (id, tenant_id, organization_id, source_type, source_id, \
             original_name, object_key, sha256, size_bytes, mime_type, acl_visibility, \
             acl_read_permission, created_by, created_at) \
             SELECT ?, tenant_id, organization_id, source_type, source_id, original_name, ?, \
             sha256, size_bytes, mime_type, acl_visibility, acl_read_permission, created_by, \
             '2027-01-01T00:00:00Z' FROM attachments WHERE id = ?",
        )
        .bind(new_id())
        .bind(&second_key)
        .bind(attachment.id)
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;
        std::fs::remove_file(&second_object).unwrap();

        let target = Arc::new(SqliteDatabase::open_in_memory().await.unwrap());
        let target_root = dir.path().join("partial-target");
        let error = migrate_sqlite_with_attachment_root(
            target.clone(),
            path.to_str().unwrap(),
            "部分复制失败",
            Some(&target_root),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("无法读取源附件对象"), "{error}");
        assert!(target.find_company().await.unwrap().is_none());
        assert!(!target_root.join(attachment.object_key.as_str()).exists());
        assert!(!target_root.join(&second_key).exists());
        assert!(std::fs::read(&source_object).unwrap() == original);
        drop(source);
    }

    #[tokio::test]
    async fn readonly_file_source_does_not_change_database_or_run_migrations() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.db");
        {
            let pool = SqlitePool::connect_with(
                SqliteConnectOptions::new()
                    .filename(&path)
                    .create_if_missing(true),
            )
            .await
            .unwrap();
            sqlx::migrate!("../storage/migrations/sqlite")
                .run(&pool)
                .await
                .unwrap();
            let tenant_id = new_id();
            let organization_id = new_id();
            sqlx::query("INSERT INTO tenants (id, name, created_at) VALUES (?, ?, ?)")
                .bind(tenant_id)
                .bind("磁盘源库")
                .bind(OffsetDateTime::now_utc())
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("INSERT INTO organizations (id, tenant_id, name) VALUES (?, ?, ?)")
                .bind(organization_id)
                .bind(tenant_id)
                .bind("磁盘源库")
                .execute(&pool)
                .await
                .unwrap();
            // 删掉一张与迁移无关的表；只读打开不能偷偷执行 schema migration 把它建回来。
            sqlx::query("DROP TABLE sales_quotes")
                .execute(&pool)
                .await
                .unwrap();
            pool.close().await;
        }
        let before = std::fs::read(&path).unwrap();
        let snapshot = SoloSnapshot::open_readonly(&path).await.unwrap();
        assert_eq!(snapshot.company.name, "磁盘源库");
        assert_eq!(std::fs::read(&path).unwrap(), before);

        let pool = SqlitePool::connect_with(
            SqliteConnectOptions::new()
                .filename(&path)
                .create_if_missing(false)
                .read_only(true),
        )
        .await
        .unwrap();
        let recreated: Option<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'sales_quotes'",
        )
        .fetch_optional(&pool)
        .await
        .unwrap();
        assert_eq!(recreated, None);
        assert!(
            sqlx::query("INSERT INTO tenants (id, name, created_at) VALUES (?, ?, ?)")
                .bind(new_id())
                .bind("不应写入")
                .bind(OffsetDateTime::now_utc())
                .execute(&pool)
                .await
                .is_err()
        );
        pool.close().await;
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
}
