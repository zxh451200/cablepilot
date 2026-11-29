use super::{
    db_err, from_e6, invalid_data, optional_timestamp, to_e6, SqliteDatabase, SqliteTransaction,
};
use cablepilot_core::domain::ids::{DocumentId, OrganizationId, TenantId};
use cablepilot_core::domain::opening_stock::{
    OpeningStockBatch, OpeningStockLine, OpeningStockLineStatus, OpeningStockStatus,
};
use cablepilot_core::domain::quantity::Money;
use cablepilot_core::domain::reel::QualityStatus;
use cablepilot_core::AppError;
use sqlx::FromRow;
use uuid::Uuid;

const BATCH_COLUMNS: &str = "id, tenant_id, organization_id, file_name, file_sha256, idempotency_key, status, reason, created_by, approved_by, version, total_rows, valid_rows, invalid_rows, total_reels, total_length_e6, total_quantity_e6, total_cost_e6, created_at, updated_at, posted_at";

#[derive(FromRow)]
struct OpeningStockBatchRow {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    file_name: String,
    file_sha256: String,
    idempotency_key: String,
    status: String,
    reason: String,
    created_by: Uuid,
    approved_by: Option<Uuid>,
    version: i64,
    total_rows: i64,
    valid_rows: i64,
    invalid_rows: i64,
    total_reels: i64,
    total_length_e6: i64,
    total_quantity_e6: i64,
    total_cost_e6: i64,
    created_at: String,
    updated_at: String,
    posted_at: Option<String>,
}

impl OpeningStockBatchRow {
    fn into_batch(self) -> Result<OpeningStockBatch, AppError> {
        Ok(OpeningStockBatch {
            id: self.id,
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            file_name: self.file_name,
            file_sha256: self.file_sha256,
            idempotency_key: self.idempotency_key,
            status: OpeningStockStatus::parse(&self.status)
                .ok_or_else(|| invalid_data("opening_stock_status"))?,
            reason: self.reason,
            created_by: self.created_by,
            approved_by: self.approved_by,
            version: self.version,
            total_rows: usize::try_from(self.total_rows).map_err(|_| invalid_data("total_rows"))?,
            valid_rows: usize::try_from(self.valid_rows).map_err(|_| invalid_data("valid_rows"))?,
            invalid_rows: usize::try_from(self.invalid_rows)
                .map_err(|_| invalid_data("invalid_rows"))?,
            total_reels: usize::try_from(self.total_reels)
                .map_err(|_| invalid_data("total_reels"))?,
            total_length: from_e6(self.total_length_e6),
            total_quantity: from_e6(self.total_quantity_e6),
            total_cost: Money::rounded(from_e6(self.total_cost_e6)),
            created_at: optional_timestamp(Some(self.created_at))?
                .ok_or_else(|| invalid_data("created_at"))?,
            updated_at: optional_timestamp(Some(self.updated_at))?
                .ok_or_else(|| invalid_data("updated_at"))?,
            posted_at: optional_timestamp(self.posted_at)?,
        })
    }
}

#[derive(FromRow)]
struct OpeningStockLineRow {
    batch_id: Uuid,
    row_no: i64,
    sku_id: Option<Uuid>,
    warehouse_id: Option<Uuid>,
    location_id: Option<Uuid>,
    reel_id: Option<Uuid>,
    reel_code: Option<String>,
    lot_code: Option<String>,
    quantity_e6: i64,
    cost_value_e6: i64,
    quality_status: String,
    status: String,
    errors_json: String,
}

impl OpeningStockLineRow {
    fn into_line(self) -> Result<OpeningStockLine, AppError> {
        Ok(OpeningStockLine {
            batch_id: self.batch_id,
            row_no: usize::try_from(self.row_no).map_err(|_| invalid_data("row_no"))?,
            sku_id: self.sku_id,
            warehouse_id: self.warehouse_id,
            location_id: self.location_id,
            reel_id: self.reel_id,
            reel_code: self.reel_code,
            lot_code: self.lot_code,
            quantity: from_e6(self.quantity_e6),
            cost_value: Money::rounded(from_e6(self.cost_value_e6)),
            quality_status: QualityStatus::from_code(&self.quality_status)
                .ok_or_else(|| invalid_data("quality_status"))?,
            status: OpeningStockLineStatus::parse(&self.status)
                .ok_or_else(|| invalid_data("opening_stock_line_status"))?,
            errors: serde_json::from_str(&self.errors_json).map_err(invalid_data)?,
        })
    }
}

impl SqliteDatabase {
    pub(crate) async fn get_opening_stock_batch(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        batch_id: DocumentId,
    ) -> Result<Option<OpeningStockBatch>, AppError> {
        let row: Option<OpeningStockBatchRow> = sqlx::query_as(&format!(
            "SELECT {BATCH_COLUMNS} FROM opening_stock_batches WHERE tenant_id = ? AND organization_id = ? AND id = ?"
        ))
        .bind(tenant_id)
        .bind(organization_id)
        .bind(batch_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        row.map(OpeningStockBatchRow::into_batch).transpose()
    }

    pub(crate) async fn find_opening_stock_batch_by_idempotency(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        idempotency_key: &str,
    ) -> Result<Option<OpeningStockBatch>, AppError> {
        let row: Option<OpeningStockBatchRow> = sqlx::query_as(&format!(
            "SELECT {BATCH_COLUMNS} FROM opening_stock_batches WHERE tenant_id = ? AND organization_id = ? AND idempotency_key = ?"
        ))
        .bind(tenant_id)
        .bind(organization_id)
        .bind(idempotency_key)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        row.map(OpeningStockBatchRow::into_batch).transpose()
    }

    pub(crate) async fn list_opening_stock_batches(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        limit: i64,
    ) -> Result<Vec<OpeningStockBatch>, AppError> {
        let rows: Vec<OpeningStockBatchRow> = sqlx::query_as(&format!(
            "SELECT {BATCH_COLUMNS} FROM opening_stock_batches WHERE tenant_id = ? AND organization_id = ? ORDER BY created_at DESC, id DESC LIMIT ?"
        ))
        .bind(tenant_id)
        .bind(organization_id)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        rows.into_iter()
            .map(OpeningStockBatchRow::into_batch)
            .collect()
    }

    pub(crate) async fn list_opening_stock_lines(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        batch_id: DocumentId,
    ) -> Result<Vec<OpeningStockLine>, AppError> {
        let rows: Vec<OpeningStockLineRow> = sqlx::query_as(
            "SELECT l.batch_id, l.row_no, l.sku_id, l.warehouse_id, l.location_id, l.reel_id, l.reel_code, l.lot_code, l.quantity_e6, l.cost_value_e6, l.quality_status, l.status, l.errors_json \
             FROM opening_stock_lines l JOIN opening_stock_batches b ON b.id = l.batch_id \
             WHERE b.tenant_id = ? AND b.organization_id = ? AND l.batch_id = ? ORDER BY l.row_no",
        )
        .bind(tenant_id)
        .bind(organization_id)
        .bind(batch_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        rows.into_iter()
            .map(OpeningStockLineRow::into_line)
            .collect()
    }

    pub(crate) async fn list_reel_codes(
        &self,
        tenant_id: TenantId,
    ) -> Result<Vec<String>, AppError> {
        let rows: Vec<(String,)> =
            sqlx::query_as("SELECT reel_code FROM cable_reels WHERE tenant_id = ?")
                .bind(tenant_id)
                .fetch_all(&self.pool)
                .await
                .map_err(db_err)?;
        Ok(rows.into_iter().map(|row| row.0).collect())
    }
}

impl SqliteTransaction {
    pub(crate) async fn lock_opening_stock_batch(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        batch_id: DocumentId,
    ) -> Result<Option<OpeningStockBatch>, AppError> {
        let row: Option<OpeningStockBatchRow> = sqlx::query_as(&format!(
            "SELECT {BATCH_COLUMNS} FROM opening_stock_batches WHERE tenant_id = ? AND organization_id = ? AND id = ?"
        ))
        .bind(tenant_id)
        .bind(organization_id)
        .bind(batch_id)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        row.map(OpeningStockBatchRow::into_batch).transpose()
    }

    pub(crate) async fn insert_opening_stock_batch(
        &mut self,
        batch: &OpeningStockBatch,
    ) -> Result<(), AppError> {
        sqlx::query(
            "INSERT INTO opening_stock_batches \
             (id, tenant_id, organization_id, file_name, file_sha256, idempotency_key, status, reason, created_by, approved_by, version, total_rows, valid_rows, invalid_rows, total_reels, total_length_e6, total_quantity_e6, total_cost_e6, created_at, updated_at, posted_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(batch.id)
        .bind(batch.tenant_id)
        .bind(batch.organization_id)
        .bind(&batch.file_name)
        .bind(&batch.file_sha256)
        .bind(&batch.idempotency_key)
        .bind(batch.status.as_code())
        .bind(&batch.reason)
        .bind(batch.created_by)
        .bind(batch.approved_by)
        .bind(batch.version)
        .bind(i64::try_from(batch.total_rows).map_err(|_| invalid_data("total_rows"))?)
        .bind(i64::try_from(batch.valid_rows).map_err(|_| invalid_data("valid_rows"))?)
        .bind(i64::try_from(batch.invalid_rows).map_err(|_| invalid_data("invalid_rows"))?)
        .bind(i64::try_from(batch.total_reels).map_err(|_| invalid_data("total_reels"))?)
        .bind(to_e6(batch.total_length)?)
        .bind(to_e6(batch.total_quantity)?)
        .bind(to_e6(batch.total_cost.value())?)
        .bind(batch.created_at)
        .bind(batch.updated_at)
        .bind(batch.posted_at)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub(crate) async fn update_opening_stock_batch(
        &mut self,
        batch: &OpeningStockBatch,
        expected_version: i64,
    ) -> Result<(), AppError> {
        let result = sqlx::query(
            "UPDATE opening_stock_batches SET status = ?, approved_by = ?, version = ?, total_rows = ?, valid_rows = ?, invalid_rows = ?, total_reels = ?, total_length_e6 = ?, total_quantity_e6 = ?, total_cost_e6 = ?, updated_at = ?, posted_at = ? \
             WHERE id = ? AND tenant_id = ? AND organization_id = ? AND version = ?",
        )
        .bind(batch.status.as_code())
        .bind(batch.approved_by)
        .bind(batch.version)
        .bind(i64::try_from(batch.total_rows).map_err(|_| invalid_data("total_rows"))?)
        .bind(i64::try_from(batch.valid_rows).map_err(|_| invalid_data("valid_rows"))?)
        .bind(i64::try_from(batch.invalid_rows).map_err(|_| invalid_data("invalid_rows"))?)
        .bind(i64::try_from(batch.total_reels).map_err(|_| invalid_data("total_reels"))?)
        .bind(to_e6(batch.total_length)?)
        .bind(to_e6(batch.total_quantity)?)
        .bind(to_e6(batch.total_cost.value())?)
        .bind(batch.updated_at)
        .bind(batch.posted_at)
        .bind(batch.id)
        .bind(batch.tenant_id)
        .bind(batch.organization_id)
        .bind(expected_version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() != 1 {
            return Err(AppError::Conflict("期初单已被其他用户修改".into()));
        }
        Ok(())
    }

    pub(crate) async fn insert_opening_stock_lines(
        &mut self,
        lines: &[OpeningStockLine],
    ) -> Result<(), AppError> {
        for line in lines {
            sqlx::query(
                "INSERT INTO opening_stock_lines \
                 (batch_id, row_no, sku_id, warehouse_id, location_id, reel_id, reel_code, lot_code, quantity_e6, cost_value_e6, quality_status, status, errors_json) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(line.batch_id)
            .bind(i64::try_from(line.row_no).map_err(|_| invalid_data("row_no"))?)
            .bind(line.sku_id)
            .bind(line.warehouse_id)
            .bind(line.location_id)
            .bind(line.reel_id)
            .bind(&line.reel_code)
            .bind(&line.lot_code)
            .bind(to_e6(line.quantity)?)
            .bind(to_e6(line.cost_value.value())?)
            .bind(line.quality_status.as_code())
            .bind(line.status.as_code())
            .bind(serde_json::to_string(&line.errors).map_err(invalid_data)?)
            .execute(&mut *self.tx)
            .await
            .map_err(db_err)?;
        }
        Ok(())
    }

    pub(crate) async fn update_opening_stock_lines(
        &mut self,
        lines: &[OpeningStockLine],
    ) -> Result<(), AppError> {
        for line in lines {
            sqlx::query(
                "UPDATE opening_stock_lines SET reel_id = ?, status = ?, errors_json = ? WHERE batch_id = ? AND row_no = ?",
            )
            .bind(line.reel_id)
            .bind(line.status.as_code())
            .bind(serde_json::to_string(&line.errors).map_err(invalid_data)?)
            .bind(line.batch_id)
            .bind(i64::try_from(line.row_no).map_err(|_| invalid_data("row_no"))?)
            .execute(&mut *self.tx)
            .await
            .map_err(db_err)?;
        }
        Ok(())
    }

    pub(crate) async fn list_opening_stock_lines_in_transaction(
        &mut self,
        batch_id: DocumentId,
    ) -> Result<Vec<OpeningStockLine>, AppError> {
        let rows: Vec<OpeningStockLineRow> = sqlx::query_as(
            "SELECT batch_id, row_no, sku_id, warehouse_id, location_id, reel_id, reel_code, lot_code, quantity_e6, cost_value_e6, quality_status, status, errors_json \
             FROM opening_stock_lines WHERE batch_id = ? ORDER BY row_no",
        )
        .bind(batch_id)
        .fetch_all(&mut *self.tx)
        .await
        .map_err(db_err)?;
        rows.into_iter()
            .map(OpeningStockLineRow::into_line)
            .collect()
    }

    pub(crate) async fn opening_stock_file_posted(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        file_sha256: &str,
    ) -> Result<bool, AppError> {
        let exists: Option<(Uuid,)> = sqlx::query_as(
            "SELECT id FROM opening_stock_batches WHERE tenant_id = ? AND organization_id = ? AND file_sha256 = ? AND status = 'posted' LIMIT 1",
        )
        .bind(tenant_id)
        .bind(organization_id)
        .bind(file_sha256)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(exists.is_some())
    }

    pub(crate) async fn opening_stock_reel_code_exists(
        &mut self,
        tenant_id: TenantId,
        reel_code: &str,
    ) -> Result<bool, AppError> {
        let exists: Option<(Uuid,)> = sqlx::query_as(
            "SELECT id FROM cable_reels WHERE tenant_id = ? AND reel_code = ? LIMIT 1",
        )
        .bind(tenant_id)
        .bind(reel_code)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(exists.is_some())
    }
}
