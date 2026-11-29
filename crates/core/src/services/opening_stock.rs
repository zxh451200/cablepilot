use crate::domain::ids::{new_id, DocumentId, OrganizationId, TenantId, UserId};
use crate::domain::inventory::{
    BalanceKey, InventoryBalance, LedgerEntry, MovementKind, SourceDocumentType, SourceRef,
};
use crate::domain::location::WarehouseLocation;
use crate::domain::master::{Sku, Warehouse};
use crate::domain::opening_stock::{
    OpeningStockBatch, OpeningStockLine, OpeningStockLineError, OpeningStockLineStatus,
    OpeningStockReport, OpeningStockStatus,
};
use crate::domain::quantity::{Meters, Money};
use crate::domain::reel::{CableReel, NewReel, QualityStatus};
use crate::repository::Database;
use crate::repository::{AuditEvent, OutboxEvent, ReelEvent, Transaction};
use crate::services::import::import_parser::{parse, ParsedImport};
use crate::AppError;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use time::OffsetDateTime;

pub const OPENING_STOCK_HEADERS: [&str; 8] = [
    "sku_code",
    "warehouse_code",
    "location_code",
    "reel_code",
    "lot_code",
    "quantity",
    "cost_value",
    "quality_status",
];

#[derive(Debug, Clone, Deserialize)]
pub struct CreateOpeningStockCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub actor_user_id: UserId,
    pub file_name: String,
    pub declared_mime: String,
    pub content: Vec<u8>,
    pub idempotency_key: String,
    pub reason: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct OpeningStockTransitionCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub actor_user_id: UserId,
    pub batch_id: DocumentId,
    pub expected_version: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpeningStockState {
    pub batch: OpeningStockBatch,
    pub lines: Vec<OpeningStockLine>,
}

#[derive(Clone)]
pub struct OpeningStockService {
    db: Arc<dyn Database>,
}

impl OpeningStockService {
    pub fn new(db: Arc<dyn Database>) -> Self {
        Self { db }
    }

    pub async fn create(
        &self,
        command: CreateOpeningStockCommand,
    ) -> Result<OpeningStockState, AppError> {
        crate::domain::import::validate_import_file(
            &command.file_name,
            &command.declared_mime,
            &command.content,
        )?;
        let file_sha256 = hex::encode(Sha256::digest(&command.content));
        if let Some(existing) = self
            .db
            .find_opening_stock_batch_by_idempotency(
                command.tenant_id,
                command.organization_id,
                &command.idempotency_key,
            )
            .await?
        {
            if existing.file_sha256 != file_sha256
                || existing.file_name != command.file_name
                || existing.reason != command.reason.trim()
            {
                return Err(AppError::Conflict(
                    "期初导入幂等键已用于另一个不同的请求".into(),
                ));
            }
            return self.get_state(existing).await;
        }
        let file_name = command.file_name.clone();
        let content = command.content;
        let parsed = tokio::task::spawn_blocking(move || parse(&file_name, &content))
            .await
            .map_err(|error| AppError::Storage(format!("期初文件解析任务异常：{error}")))??;
        validate_headers(&parsed)?;

        let mut batch = OpeningStockBatch::draft(
            command.tenant_id,
            command.organization_id,
            command.actor_user_id,
            command.file_name,
            file_sha256,
            command.idempotency_key,
            command.reason,
        )?;
        let skus = self.db.list_skus(command.tenant_id).await?;
        let warehouses = self.db.list_warehouses(command.tenant_id).await?;
        let locations = self.load_locations(&warehouses).await?;
        let reel_codes = self
            .db
            .list_reel_codes(command.tenant_id)
            .await?
            .into_iter()
            .collect();
        let lines = build_lines(&batch, &parsed, &skus, &warehouses, &locations, &reel_codes);
        batch.recount(&lines);

        let mut tx = self.db.begin().await?;
        if tx
            .opening_stock_file_posted(
                command.tenant_id,
                command.organization_id,
                &batch.file_sha256,
            )
            .await?
        {
            return Err(AppError::Conflict(
                "该文件已完成期初过账，不能重复导入".into(),
            ));
        }
        tx.insert_opening_stock_batch(&batch).await?;
        tx.insert_opening_stock_lines(&lines).await?;
        append_event(&mut tx, &batch, "opening_stock.created", &batch).await?;
        tx.commit().await?;
        Ok(OpeningStockState { batch, lines })
    }

    pub async fn get_state(&self, batch: OpeningStockBatch) -> Result<OpeningStockState, AppError> {
        let lines = self
            .db
            .list_opening_stock_lines(batch.tenant_id, batch.organization_id, batch.id)
            .await?;
        Ok(OpeningStockState { batch, lines })
    }

    pub async fn get(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        batch_id: DocumentId,
    ) -> Result<OpeningStockState, AppError> {
        let batch = self
            .db
            .get_opening_stock_batch(tenant_id, organization_id, batch_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("期初单 {batch_id}")))?;
        self.get_state(batch).await
    }

    pub async fn list(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        limit: i64,
    ) -> Result<Vec<OpeningStockBatch>, AppError> {
        self.db
            .list_opening_stock_batches(tenant_id, organization_id, limit)
            .await
    }

    pub async fn approve(
        &self,
        command: OpeningStockTransitionCommand,
    ) -> Result<OpeningStockState, AppError> {
        let mut tx = self.db.begin().await?;
        let mut batch = require_batch(&mut tx, &command).await?;
        if batch.status != OpeningStockStatus::Draft {
            return Err(AppError::Conflict("只有草稿期初单可以审批".into()));
        }
        if batch.created_by == command.actor_user_id {
            return Err(AppError::Forbidden(
                "期初单录入人与审批人不得为同一用户".into(),
            ));
        }
        let mut lines = tx.list_opening_stock_lines_in_transaction(batch.id).await?;
        for line in &mut lines {
            revalidate_line(&mut tx, command.tenant_id, command.organization_id, line).await?;
        }
        mark_duplicate_reels(&mut lines);
        let invalid_rows = lines
            .iter()
            .filter(|line| line.status == OpeningStockLineStatus::Invalid)
            .count();
        if invalid_rows > 0 {
            batch.recount(&lines);
            tx.update_opening_stock_lines(&lines).await?;
            tx.update_opening_stock_batch(&batch, command.expected_version)
                .await?;
            append_event(&mut tx, &batch, "opening_stock.validation_failed", &batch).await?;
            tx.commit().await?;
            return Err(AppError::Validation(format!(
                "期初单有 {invalid_rows} 行数据已失效，请修正后重新审批"
            )));
        }
        batch.approve(command.actor_user_id)?;
        tx.update_opening_stock_batch(&batch, command.expected_version)
            .await?;
        append_event(&mut tx, &batch, "opening_stock.approved", &batch).await?;
        tx.commit().await?;
        Ok(OpeningStockState { batch, lines })
    }

    pub async fn post(
        &self,
        command: OpeningStockTransitionCommand,
    ) -> Result<OpeningStockReport, AppError> {
        let mut tx = self.db.begin().await?;
        let mut batch = require_batch(&mut tx, &command).await?;
        let mut lines = tx.list_opening_stock_lines_in_transaction(batch.id).await?;
        if batch.status == OpeningStockStatus::Posted {
            let report = OpeningStockReport::from_lines(&batch, &lines);
            tx.commit().await?;
            return Ok(report);
        }
        if batch.status != OpeningStockStatus::Approved {
            return Err(AppError::Conflict("只有已审批期初单可以过账".into()));
        }
        if command.expected_version != batch.version {
            return Err(AppError::Conflict("期初单版本已过期".into()));
        }
        if tx
            .opening_stock_file_posted(
                command.tenant_id,
                command.organization_id,
                &batch.file_sha256,
            )
            .await?
        {
            return Err(AppError::Conflict("该文件已完成期初过账".into()));
        }
        for line in &mut lines {
            revalidate_line(&mut tx, command.tenant_id, command.organization_id, line).await?;
        }
        mark_duplicate_reels(&mut lines);
        for line in &lines {
            if line.status == OpeningStockLineStatus::Invalid {
                return Err(AppError::Validation(format!(
                    "第 {} 行数据已失效：{}",
                    line.row_no,
                    line.errors
                        .iter()
                        .map(|error| error.message.as_str())
                        .collect::<Vec<_>>()
                        .join("；")
                )));
            }
        }

        let source = SourceRef {
            doc_type: SourceDocumentType::OpeningBalance,
            doc_id: batch.id,
        };
        let now = OffsetDateTime::now_utc();
        for line in &mut lines {
            let sku_id = line
                .sku_id
                .ok_or_else(|| invalid_line(line.row_no, "商品"))?;
            let warehouse_id = line
                .warehouse_id
                .ok_or_else(|| invalid_line(line.row_no, "仓库"))?;
            let sku = tx
                .get_sku(command.tenant_id, sku_id)
                .await?
                .ok_or_else(|| invalid_line(line.row_no, "商品已停用或不存在"))?;
            if sku.reel_tracked {
                let reel_code = line
                    .reel_code
                    .clone()
                    .ok_or_else(|| invalid_line(line.row_no, "盘号"))?;
                let reel = CableReel::receive(NewReel {
                    tenant_id: command.tenant_id,
                    sku_id,
                    warehouse_id,
                    location_id: line.location_id,
                    reel_code,
                    lot_code: line.lot_code.clone(),
                    length: Meters::positive(line.quantity, "quantity")
                        .map_err(|error| invalid_line(line.row_no, &error.to_string()))?,
                    cost_value: line.cost_value,
                    quality_status: line.quality_status,
                })
                .map_err(|error| invalid_line(line.row_no, &error.to_string()))?;
                tx.insert_reel(&reel).await?;
                line.reel_id = Some(reel.id);
            }
            let key = BalanceKey {
                tenant_id: command.tenant_id,
                organization_id: command.organization_id,
                warehouse_id,
                location_id: line.location_id,
                sku_id,
                reel_id: line.reel_id,
                lot_code: line.lot_code.clone(),
                quality_status: line.quality_status.as_code().to_string(),
            };
            let mut balance = match tx.lock_balance(&key).await? {
                Some(balance) => balance,
                None => InventoryBalance::empty(key.clone()),
            };
            balance.apply(line.quantity)?;
            tx.save_balance(&balance).await?;
            let line_no = i32::try_from(line.row_no)
                .map_err(|_| AppError::Validation("期初行号超出库存流水范围".into()))?;
            tx.append_ledger(&LedgerEntry {
                id: new_id(),
                key,
                source,
                line_no,
                kind: MovementKind::OpeningBalance,
                quantity_delta: line.quantity,
                base_unit_code: sku.base_unit_code,
                cost_delta: line.cost_value,
                blocked_delta: Decimal::ZERO,
                correlation_id: new_id(),
                effective_at: now,
            })
            .await?;
            if let Some(reel_id) = line.reel_id {
                tx.append_reel_event(&ReelEvent {
                    id: new_id(),
                    tenant_id: command.tenant_id,
                    reel_id,
                    event_type: "opening_balance".into(),
                    source_document_type: source.doc_type.as_code().into(),
                    source_document_id: source.doc_id,
                    length_delta_m: line.quantity,
                    loss_length_m: Decimal::ZERO,
                    reservation_id: None,
                    reservation_delta_m: Decimal::ZERO,
                    blocked_delta_m: Decimal::ZERO,
                    from_warehouse_id: None,
                    to_warehouse_id: None,
                    from_location_id: None,
                    to_location_id: None,
                    reason: Some(batch.reason.clone()),
                    actor_user_id: Some(command.actor_user_id),
                    occurred_at: now,
                })
                .await?;
            }
        }
        tx.update_opening_stock_lines(&lines).await?;
        batch.post(command.actor_user_id)?;
        tx.update_opening_stock_batch(&batch, command.expected_version)
            .await?;
        let report = OpeningStockReport::from_lines(&batch, &lines);
        append_event(&mut tx, &batch, "opening_stock.posted", &report).await?;
        tx.commit().await?;
        Ok(report)
    }

    pub async fn cancel(
        &self,
        command: OpeningStockTransitionCommand,
    ) -> Result<OpeningStockState, AppError> {
        let mut tx = self.db.begin().await?;
        let mut batch = require_batch(&mut tx, &command).await?;
        let lines = tx.list_opening_stock_lines_in_transaction(batch.id).await?;
        batch.cancel()?;
        tx.update_opening_stock_batch(&batch, command.expected_version)
            .await?;
        append_event(&mut tx, &batch, "opening_stock.cancelled", &batch).await?;
        tx.commit().await?;
        Ok(OpeningStockState { batch, lines })
    }

    pub async fn report(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        batch_id: DocumentId,
    ) -> Result<OpeningStockReport, AppError> {
        let state = self.get(tenant_id, organization_id, batch_id).await?;
        Ok(OpeningStockReport::from_lines(&state.batch, &state.lines))
    }

    async fn load_locations(
        &self,
        warehouses: &[Warehouse],
    ) -> Result<Vec<WarehouseLocation>, AppError> {
        let mut locations = Vec::new();
        for warehouse in warehouses {
            locations.extend(
                self.db
                    .list_warehouse_locations(
                        warehouse.tenant_id,
                        warehouse.organization_id,
                        warehouse.id,
                    )
                    .await?,
            );
        }
        Ok(locations)
    }
}

async fn require_batch(
    tx: &mut Box<dyn Transaction>,
    command: &OpeningStockTransitionCommand,
) -> Result<OpeningStockBatch, AppError> {
    tx.lock_opening_stock_batch(command.tenant_id, command.organization_id, command.batch_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("期初单 {}", command.batch_id)))
}

fn validate_headers(parsed: &ParsedImport) -> Result<(), AppError> {
    for header in ["sku_code", "warehouse_code", "quantity", "cost_value"] {
        if !parsed.headers.iter().any(|value| value == header) {
            return Err(AppError::Validation(format!(
                "期初文件缺少必需列：{header}"
            )));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn build_lines(
    batch: &OpeningStockBatch,
    parsed: &ParsedImport,
    skus: &[Sku],
    warehouses: &[Warehouse],
    locations: &[WarehouseLocation],
    existing_reels: &BTreeSet<String>,
) -> Vec<OpeningStockLine> {
    let skus: BTreeMap<_, _> = skus.iter().map(|sku| (sku.code.as_str(), sku)).collect();
    let warehouses: BTreeMap<_, _> = warehouses
        .iter()
        .filter(|warehouse| warehouse.organization_id == batch.organization_id)
        .map(|warehouse| (warehouse.code.as_str(), warehouse))
        .collect();
    let locations: BTreeMap<_, _> = locations
        .iter()
        .map(|location| ((location.warehouse_id, location.code.as_str()), location))
        .collect();
    let mut batch_reels = BTreeSet::new();
    parsed
        .rows
        .iter()
        .map(|(row_no, values)| {
            let sku_code = cell(values, "sku_code");
            let warehouse_code = cell(values, "warehouse_code");
            let sku = skus.get(sku_code.as_str()).copied();
            let warehouse = warehouses.get(warehouse_code.as_str()).copied();
            let reel_code = optional_cell(values, "reel_code");
            let quantity = values
                .get("quantity")
                .and_then(Value::as_str)
                .and_then(|value| value.trim().parse::<Decimal>().ok())
                .unwrap_or_default();
            let mut cost_value = Money::ZERO;
            let quality_status = parse_quality(cell(values, "quality_status"));
            let mut line = OpeningStockLine {
                batch_id: batch.id,
                row_no: *row_no,
                sku_id: sku.map(|sku| sku.id),
                warehouse_id: warehouse.map(|warehouse| warehouse.id),
                location_id: None,
                reel_id: None,
                reel_code: reel_code.clone(),
                lot_code: optional_cell(values, "lot_code"),
                quantity,
                cost_value,
                quality_status: quality_status.unwrap_or(QualityStatus::Released),
                status: OpeningStockLineStatus::Valid,
                errors: Vec::new(),
            };
            if let Some(value) = values.get("cost_value").and_then(Value::as_str) {
                match value.trim().parse::<Decimal>() {
                    Ok(value) => match Money::new(value, "cost_value") {
                        Ok(value) => cost_value = value,
                        Err(_) => add_error(
                            &mut line,
                            "cost_value",
                            "PRECISION_EXCEEDED",
                            "成本最多保留 6 位小数",
                        ),
                    },
                    Err(_) => add_error(
                        &mut line,
                        "cost_value",
                        "INVALID_NUMBER",
                        "成本不是有效数字",
                    ),
                }
            } else {
                add_error(&mut line, "cost_value", "REQUIRED", "成本不能为空");
            }
            line.cost_value = cost_value;
            line.validate().ok();
            if quality_status.is_none() {
                add_error(&mut line, "quality_status", "INVALID", "质量状态无效");
            }
            if sku_code.is_empty() {
                add_error(&mut line, "sku_code", "REQUIRED", "商品编码不能为空");
            } else if sku.is_none() {
                add_error(&mut line, "sku_code", "NOT_FOUND", "商品编码不存在");
            }
            if warehouse_code.is_empty() {
                add_error(&mut line, "warehouse_code", "REQUIRED", "仓库编码不能为空");
            } else if warehouse.is_none() {
                add_error(
                    &mut line,
                    "warehouse_code",
                    "NOT_FOUND",
                    "仓库不存在或不属于当前组织",
                );
            }
            if let Some(sku) = sku {
                if sku.status != crate::domain::master::SkuStatus::Active {
                    add_error(&mut line, "sku_code", "INACTIVE", "商品已停用");
                }
                if sku.reel_tracked != reel_code.is_some() {
                    add_error(
                        &mut line,
                        "reel_code",
                        "REEL_MODE_MISMATCH",
                        if sku.reel_tracked {
                            "盘号管理商品必须填写盘号"
                        } else {
                            "非盘号管理商品不能填写盘号"
                        },
                    );
                }
            }
            if let Some(code) = &reel_code {
                if !batch_reels.insert(code.clone()) {
                    add_error(
                        &mut line,
                        "reel_code",
                        "DUPLICATE_IN_FILE",
                        "盘号在文件内重复",
                    );
                } else if existing_reels.contains(code) {
                    add_error(&mut line, "reel_code", "ALREADY_EXISTS", "盘号已存在");
                }
            }
            let location_code = optional_cell(values, "location_code");
            if let Some(code) = location_code {
                match warehouse.and_then(|warehouse| locations.get(&(warehouse.id, code.as_str())))
                {
                    Some(location) if location.is_active => line.location_id = Some(location.id),
                    Some(_) => add_error(&mut line, "location_code", "INACTIVE", "库位已停用"),
                    None => add_error(
                        &mut line,
                        "location_code",
                        "NOT_FOUND",
                        "库位不存在或不属于该仓库",
                    ),
                }
            }
            line
        })
        .collect()
}

async fn revalidate_line(
    tx: &mut Box<dyn Transaction>,
    tenant_id: TenantId,
    organization_id: OrganizationId,
    line: &mut OpeningStockLine,
) -> Result<(), AppError> {
    line.errors.clear();
    line.status = OpeningStockLineStatus::Valid;
    line.validate()?;
    let Some(sku_id) = line.sku_id else {
        add_error(line, "sku_code", "NOT_FOUND", "商品不存在");
        return Ok(());
    };
    let Some(warehouse_id) = line.warehouse_id else {
        add_error(line, "warehouse_code", "NOT_FOUND", "仓库不存在");
        return Ok(());
    };
    match tx.get_sku(tenant_id, sku_id).await? {
        Some(sku) if sku.reel_tracked == line.reel_code.is_some() => {}
        Some(_) => add_error(
            line,
            "reel_code",
            "REEL_MODE_MISMATCH",
            "商品盘号管理模式已变化",
        ),
        None => add_error(line, "sku_code", "INACTIVE", "商品已停用或不存在"),
    }
    if tx
        .get_warehouse(tenant_id, organization_id, warehouse_id)
        .await?
        .is_none()
    {
        add_error(
            line,
            "warehouse_code",
            "NOT_FOUND",
            "仓库不存在或不属于当前组织",
        );
    }
    if let Some(location_id) = line.location_id {
        match tx
            .get_warehouse_location(tenant_id, organization_id, warehouse_id, location_id)
            .await?
        {
            Some(location) if location.is_active => {}
            Some(_) => add_error(line, "location_code", "INACTIVE", "库位已停用"),
            None => add_error(
                line,
                "location_code",
                "NOT_FOUND",
                "库位不存在或不属于该仓库",
            ),
        }
    }
    if let Some(code) = &line.reel_code {
        if tx.opening_stock_reel_code_exists(tenant_id, code).await? {
            add_error(line, "reel_code", "ALREADY_EXISTS", "盘号已存在");
        }
    }
    Ok(())
}

fn parse_quality(value: String) -> Option<QualityStatus> {
    match value.trim().to_ascii_lowercase().as_str() {
        "" | "released" | "已放行" | "放行" => Some(QualityStatus::Released),
        "pending" | "待检" => Some(QualityStatus::Pending),
        "quarantined" | "隔离" => Some(QualityStatus::Quarantined),
        "rejected" | "拒收" => Some(QualityStatus::Rejected),
        _ => None,
    }
}

fn cell(values: &serde_json::Value, key: &str) -> String {
    values
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string()
}

fn optional_cell(values: &serde_json::Value, key: &str) -> Option<String> {
    let value = cell(values, key);
    (!value.is_empty()).then_some(value)
}

fn mark_duplicate_reels(lines: &mut [OpeningStockLine]) {
    let mut seen = BTreeSet::new();
    for line in lines {
        if let Some(code) = &line.reel_code {
            if !seen.insert(code.clone()) {
                add_error(line, "reel_code", "DUPLICATE_IN_FILE", "盘号在文件内重复");
            }
        }
    }
}

fn add_error(line: &mut OpeningStockLine, column: &str, code: &str, message: &str) {
    line.errors.push(OpeningStockLineError {
        row_no: line.row_no,
        column: column.into(),
        code: code.into(),
        message: message.into(),
        suggestion: "请修正源文件后重新导入".into(),
    });
    line.status = OpeningStockLineStatus::Invalid;
}

fn invalid_line(row_no: usize, message: &str) -> AppError {
    AppError::Validation(format!("期初第 {row_no} 行：{message}"))
}

async fn append_event<T: Serialize>(
    tx: &mut Box<dyn Transaction>,
    batch: &OpeningStockBatch,
    action: &str,
    payload: &T,
) -> Result<(), AppError> {
    let detail =
        serde_json::to_value(payload).map_err(|error| AppError::Storage(error.to_string()))?;
    let now = OffsetDateTime::now_utc();
    tx.append_audit(&AuditEvent {
        id: new_id(),
        tenant_id: batch.tenant_id,
        actor_user_id: Some(batch.approved_by.unwrap_or(batch.created_by)),
        action: action.into(),
        target_type: "opening_stock_batch".into(),
        target_id: batch.id,
        detail: detail.clone(),
        occurred_at: now,
    })
    .await?;
    tx.append_outbox(&OutboxEvent {
        id: new_id(),
        tenant_id: batch.tenant_id,
        event_type: action.into(),
        payload: detail,
        created_at: now,
    })
    .await
}
