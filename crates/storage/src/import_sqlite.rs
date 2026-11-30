use super::{db_err, invalid_data, optional_timestamp, SqliteDatabase, SqliteTransaction};
use cablepilot_core::domain::ids::{DocumentId, OrganizationId, TenantId};
use cablepilot_core::domain::import::{
    ImportJob, ImportRow, ImportRowStatus, ImportStatus, ImportTarget,
};
use cablepilot_core::AppError;
use sqlx::FromRow;
use uuid::Uuid;

const JOB_COLUMNS: &str = "id, tenant_id, organization_id, batch_id, target_type, file_name, declared_mime, file_size, file_sha256, status, mapping_json, source_headers_json, total_rows, valid_rows, invalid_rows, duplicate_rows, warning_rows, committed_rows, rejected_rows, error_code, error_message, retryable, version, created_by, created_at, updated_at";

#[derive(FromRow)]
struct ImportJobRow {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    batch_id: Uuid,
    target_type: String,
    file_name: String,
    declared_mime: String,
    file_size: i64,
    file_sha256: String,
    status: String,
    mapping_json: String,
    source_headers_json: String,
    total_rows: i64,
    valid_rows: i64,
    invalid_rows: i64,
    duplicate_rows: i64,
    warning_rows: i64,
    committed_rows: i64,
    rejected_rows: i64,
    error_code: Option<String>,
    error_message: Option<String>,
    retryable: bool,
    version: i64,
    created_by: Uuid,
    created_at: String,
    updated_at: String,
    file_content: Option<Vec<u8>>,
}

impl ImportJobRow {
    fn into_job(self) -> Result<ImportJob, AppError> {
        Ok(ImportJob {
            id: self.id,
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            batch_id: self.batch_id,
            target_type: ImportTarget::parse(&self.target_type)
                .ok_or_else(|| invalid_data("import_target"))?,
            file_name: self.file_name,
            declared_mime: self.declared_mime,
            file_size: self.file_size,
            file_sha256: self.file_sha256,
            status: ImportStatus::parse(&self.status)
                .ok_or_else(|| invalid_data("import_status"))?,
            mapping: serde_json::from_str(&self.mapping_json).map_err(invalid_data)?,
            source_headers: serde_json::from_str(&self.source_headers_json)
                .map_err(invalid_data)?,
            total_rows: usize::try_from(self.total_rows).map_err(|_| invalid_data("total_rows"))?,
            valid_rows: usize::try_from(self.valid_rows).map_err(|_| invalid_data("valid_rows"))?,
            invalid_rows: usize::try_from(self.invalid_rows)
                .map_err(|_| invalid_data("invalid_rows"))?,
            duplicate_rows: usize::try_from(self.duplicate_rows)
                .map_err(|_| invalid_data("duplicate_rows"))?,
            warning_rows: usize::try_from(self.warning_rows)
                .map_err(|_| invalid_data("warning_rows"))?,
            committed_rows: usize::try_from(self.committed_rows)
                .map_err(|_| invalid_data("committed_rows"))?,
            rejected_rows: usize::try_from(self.rejected_rows)
                .map_err(|_| invalid_data("rejected_rows"))?,
            error_code: self.error_code,
            error_message: self.error_message,
            retryable: self.retryable,
            version: self.version,
            created_by: self.created_by,
            created_at: optional_timestamp(Some(self.created_at))?
                .ok_or_else(|| invalid_data("created_at"))?,
            updated_at: optional_timestamp(Some(self.updated_at))?
                .ok_or_else(|| invalid_data("updated_at"))?,
            file_content: self.file_content.unwrap_or_default(),
        })
    }
}

#[derive(FromRow)]
struct ImportRowDbRow {
    import_job_id: Uuid,
    row_no: i64,
    business_key: String,
    status: String,
    values_json: String,
    errors_json: String,
    warnings_json: String,
    entity_id: Option<Uuid>,
}

impl ImportRowDbRow {
    fn into_row(self) -> Result<ImportRow, AppError> {
        Ok(ImportRow {
            import_job_id: self.import_job_id,
            row_no: usize::try_from(self.row_no).map_err(|_| invalid_data("row_no"))?,
            business_key: self.business_key,
            status: ImportRowStatus::parse(&self.status)
                .ok_or_else(|| invalid_data("import_row_status"))?,
            values: serde_json::from_str(&self.values_json).map_err(invalid_data)?,
            errors: serde_json::from_str(&self.errors_json).map_err(invalid_data)?,
            warnings: serde_json::from_str(&self.warnings_json).map_err(invalid_data)?,
            entity_id: self.entity_id,
        })
    }
}

impl SqliteDatabase {
    pub(crate) async fn get_import_job(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        import_job_id: DocumentId,
    ) -> Result<Option<ImportJob>, AppError> {
        let sql = format!("SELECT {JOB_COLUMNS}, file_content FROM import_jobs WHERE tenant_id = ? AND organization_id = ? AND id = ?");
        let row: Option<ImportJobRow> = sqlx::query_as(&sql)
            .bind(tenant_id)
            .bind(organization_id)
            .bind(import_job_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)?;
        row.map(ImportJobRow::into_job).transpose()
    }

    pub(crate) async fn list_import_jobs(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        status: Option<ImportStatus>,
        target_type: Option<ImportTarget>,
        limit: i64,
    ) -> Result<Vec<ImportJob>, AppError> {
        let mut sql = format!(
            "SELECT {JOB_COLUMNS}, CAST(NULL AS BLOB) AS file_content FROM import_jobs WHERE tenant_id = ? AND organization_id = ?"
        );
        if status.is_some() {
            sql.push_str(" AND status = ?");
        }
        if target_type.is_some() {
            sql.push_str(" AND target_type = ?");
        }
        sql.push_str(" ORDER BY created_at DESC, id LIMIT ?");
        let mut query = sqlx::query_as::<_, ImportJobRow>(&sql)
            .bind(tenant_id)
            .bind(organization_id);
        if let Some(status) = status {
            query = query.bind(status.as_code());
        }
        if let Some(target_type) = target_type {
            query = query.bind(target_type.as_code());
        }
        let rows: Vec<ImportJobRow> = query
            .bind(limit)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;
        rows.into_iter().map(ImportJobRow::into_job).collect()
    }

    pub(crate) async fn list_import_rows(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        import_job_id: DocumentId,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<ImportRow>, AppError> {
        let rows: Vec<ImportRowDbRow> = sqlx::query_as(
            "SELECT r.import_job_id, r.row_no, r.business_key, r.status, r.values_json, r.errors_json, r.warnings_json, r.entity_id \
             FROM import_rows r JOIN import_jobs j ON j.id = r.import_job_id \
             WHERE j.tenant_id = ? AND j.organization_id = ? AND r.import_job_id = ? \
             ORDER BY r.row_no LIMIT ? OFFSET ?",
        )
        .bind(tenant_id)
        .bind(organization_id)
        .bind(import_job_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        rows.into_iter().map(ImportRowDbRow::into_row).collect()
    }
}

impl SqliteTransaction {
    pub(crate) async fn insert_import_job(&mut self, job: &ImportJob) -> Result<(), AppError> {
        sqlx::query(
            "INSERT INTO import_jobs (id, tenant_id, organization_id, batch_id, target_type, file_name, declared_mime, file_size, file_sha256, status, mapping_json, source_headers_json, total_rows, valid_rows, invalid_rows, duplicate_rows, warning_rows, committed_rows, rejected_rows, error_code, error_message, retryable, version, created_by, created_at, updated_at, file_content) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(job.id)
        .bind(job.tenant_id)
        .bind(job.organization_id)
        .bind(job.batch_id)
        .bind(job.target_type.as_code())
        .bind(&job.file_name)
        .bind(&job.declared_mime)
        .bind(job.file_size)
        .bind(&job.file_sha256)
        .bind(job.status.as_code())
        .bind(serde_json::to_string(&job.mapping).map_err(invalid_data)?)
        .bind(serde_json::to_string(&job.source_headers).map_err(invalid_data)?)
        .bind(job.total_rows as i64)
        .bind(job.valid_rows as i64)
        .bind(job.invalid_rows as i64)
        .bind(job.duplicate_rows as i64)
        .bind(job.warning_rows as i64)
        .bind(job.committed_rows as i64)
        .bind(job.rejected_rows as i64)
        .bind(&job.error_code)
        .bind(&job.error_message)
        .bind(job.retryable)
        .bind(job.version)
        .bind(job.created_by)
        .bind(job.created_at)
        .bind(job.updated_at)
        .bind(&job.file_content)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub(crate) async fn lock_import_job(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        import_job_id: DocumentId,
    ) -> Result<Option<ImportJob>, AppError> {
        let sql = format!("SELECT {JOB_COLUMNS}, file_content FROM import_jobs WHERE tenant_id = ? AND organization_id = ? AND id = ?");
        let row: Option<ImportJobRow> = sqlx::query_as(&sql)
            .bind(tenant_id)
            .bind(organization_id)
            .bind(import_job_id)
            .fetch_optional(&mut *self.tx)
            .await
            .map_err(db_err)?;
        row.map(ImportJobRow::into_job).transpose()
    }

    pub(crate) async fn update_import_job(
        &mut self,
        job: &ImportJob,
        expected_version: i64,
    ) -> Result<(), AppError> {
        let result = sqlx::query(
            "UPDATE import_jobs SET status = ?, mapping_json = ?, source_headers_json = ?, total_rows = ?, valid_rows = ?, invalid_rows = ?, duplicate_rows = ?, warning_rows = ?, committed_rows = ?, rejected_rows = ?, error_code = ?, error_message = ?, retryable = ?, version = ?, updated_at = ? \
             WHERE id = ? AND tenant_id = ? AND organization_id = ? AND version = ?",
        )
        .bind(job.status.as_code())
        .bind(serde_json::to_string(&job.mapping).map_err(invalid_data)?)
        .bind(serde_json::to_string(&job.source_headers).map_err(invalid_data)?)
        .bind(job.total_rows as i64)
        .bind(job.valid_rows as i64)
        .bind(job.invalid_rows as i64)
        .bind(job.duplicate_rows as i64)
        .bind(job.warning_rows as i64)
        .bind(job.committed_rows as i64)
        .bind(job.rejected_rows as i64)
        .bind(&job.error_code)
        .bind(&job.error_message)
        .bind(job.retryable)
        .bind(job.version)
        .bind(job.updated_at)
        .bind(job.id)
        .bind(job.tenant_id)
        .bind(job.organization_id)
        .bind(expected_version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() != 1 {
            return Err(AppError::Conflict("导入作业已被其他任务修改".into()));
        }
        Ok(())
    }

    pub(crate) async fn replace_import_rows(
        &mut self,
        import_job_id: DocumentId,
        rows: &[ImportRow],
    ) -> Result<(), AppError> {
        sqlx::query("DELETE FROM import_rows WHERE import_job_id = ?")
            .bind(import_job_id)
            .execute(&mut *self.tx)
            .await
            .map_err(db_err)?;
        for row in rows {
            self.insert_import_row(row).await?;
        }
        Ok(())
    }

    pub(crate) async fn insert_import_rows(&mut self, rows: &[ImportRow]) -> Result<(), AppError> {
        for row in rows {
            self.insert_import_row(row).await?;
        }
        Ok(())
    }

    pub(crate) async fn update_import_rows(
        &mut self,
        import_job_id: DocumentId,
        rows: &[ImportRow],
    ) -> Result<(), AppError> {
        for row in rows {
            let result = sqlx::query(
                "UPDATE import_rows SET business_key = ?, status = ?, values_json = ?, errors_json = ?, warnings_json = ?, entity_id = ? WHERE import_job_id = ? AND row_no = ?",
            )
            .bind(&row.business_key)
            .bind(row.status.as_code())
            .bind(serde_json::to_string(&row.values).map_err(invalid_data)?)
            .bind(serde_json::to_string(&row.errors).map_err(invalid_data)?)
            .bind(serde_json::to_string(&row.warnings).map_err(invalid_data)?)
            .bind(row.entity_id)
            .bind(import_job_id)
            .bind(row.row_no as i64)
            .execute(&mut *self.tx)
            .await
            .map_err(db_err)?;
            if result.rows_affected() != 1 {
                return Err(AppError::Conflict("导入行已被其他任务修改".into()));
            }
        }
        Ok(())
    }
}

impl SqliteTransaction {
    pub(crate) async fn insert_sku_if_absent(
        &mut self,
        sku: &cablepilot_core::domain::master::Sku,
    ) -> Result<bool, AppError> {
        let result = sqlx::query(
            "INSERT OR IGNORE INTO product_skus (id, tenant_id, code, name, base_unit_code, reel_tracked, specification, status, min_stock_e6, safety_stock_e6, version) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(sku.id)
        .bind(sku.tenant_id)
        .bind(&sku.code)
        .bind(&sku.name)
        .bind(&sku.base_unit_code)
        .bind(sku.reel_tracked)
        .bind(&sku.specification)
        .bind(sku.status.as_code())
        .bind(super::to_e6(sku.min_stock)?)
        .bind(super::to_e6(sku.safety_stock)?)
        .bind(sku.version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(result.rows_affected() == 1)
    }

    pub(crate) async fn insert_import_row(&mut self, row: &ImportRow) -> Result<(), AppError> {
        sqlx::query(
            "INSERT INTO import_rows (import_job_id, row_no, business_key, status, values_json, errors_json, warnings_json, entity_id) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(row.import_job_id)
        .bind(row.row_no as i64)
        .bind(&row.business_key)
        .bind(row.status.as_code())
        .bind(serde_json::to_string(&row.values).map_err(invalid_data)?)
        .bind(serde_json::to_string(&row.errors).map_err(invalid_data)?)
        .bind(serde_json::to_string(&row.warnings).map_err(invalid_data)?)
        .bind(row.entity_id)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(())
    }
}
