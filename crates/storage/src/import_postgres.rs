use super::{db_err, invalid_data, PostgresDatabase, PostgresTransaction};
use cablepilot_core::domain::ids::{DocumentId, OrganizationId, TenantId};
use cablepilot_core::domain::import::{
    ImportJob, ImportRow, ImportRowStatus, ImportStatus, ImportTarget,
};
use cablepilot_core::AppError;
use serde_json::Value;
use sqlx::FromRow;
use time::OffsetDateTime;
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
    mapping_json: Value,
    source_headers_json: Value,
    total_rows: i32,
    valid_rows: i32,
    invalid_rows: i32,
    duplicate_rows: i32,
    warning_rows: i32,
    committed_rows: i32,
    rejected_rows: i32,
    error_code: Option<String>,
    error_message: Option<String>,
    retryable: bool,
    version: i64,
    created_by: Uuid,
    created_at: OffsetDateTime,
    updated_at: OffsetDateTime,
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
            mapping: serde_json::from_value(self.mapping_json).map_err(invalid_data)?,
            source_headers: serde_json::from_value(self.source_headers_json)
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
            created_at: self.created_at,
            updated_at: self.updated_at,
            file_content: self.file_content.unwrap_or_default(),
        })
    }
}

#[derive(FromRow)]
struct ImportRowDbRow {
    import_job_id: Uuid,
    row_no: i32,
    business_key: String,
    status: String,
    values_json: Value,
    errors_json: Value,
    warnings_json: Value,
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
            values: self.values_json,
            errors: serde_json::from_value(self.errors_json).map_err(invalid_data)?,
            warnings: serde_json::from_value(self.warnings_json).map_err(invalid_data)?,
            entity_id: self.entity_id,
        })
    }
}

impl PostgresDatabase {
    pub(crate) async fn get_import_job(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        import_job_id: DocumentId,
    ) -> Result<Option<ImportJob>, AppError> {
        let sql = format!("SELECT {JOB_COLUMNS}, file_content FROM import_jobs WHERE tenant_id = $1 AND organization_id = $2 AND id = $3");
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
            "SELECT {JOB_COLUMNS}, CAST(NULL AS BYTEA) AS file_content FROM import_jobs WHERE tenant_id = $1 AND organization_id = $2"
        );
        let mut index = 3;
        if status.is_some() {
            sql.push_str(&format!(" AND status = ${index}"));
            index += 1;
        }
        if target_type.is_some() {
            sql.push_str(&format!(" AND target_type = ${index}"));
            index += 1;
        }
        sql.push_str(&format!(" ORDER BY created_at DESC, id LIMIT ${index}"));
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
             WHERE j.tenant_id = $1 AND j.organization_id = $2 AND r.import_job_id = $3 \
             ORDER BY r.row_no LIMIT $4 OFFSET $5",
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

impl PostgresTransaction {
    pub(crate) async fn insert_import_job(&mut self, job: &ImportJob) -> Result<(), AppError> {
        sqlx::query(
            "INSERT INTO import_jobs (id, tenant_id, organization_id, batch_id, target_type, file_name, declared_mime, file_size, file_sha256, status, mapping_json, source_headers_json, total_rows, valid_rows, invalid_rows, duplicate_rows, warning_rows, committed_rows, rejected_rows, error_code, error_message, retryable, version, created_by, created_at, updated_at, file_content) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, $22, $23, $24, $25, $26, $27)",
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
        .bind(sqlx::types::Json(&job.mapping))
        .bind(sqlx::types::Json(&job.source_headers))
        .bind(job.total_rows as i32)
        .bind(job.valid_rows as i32)
        .bind(job.invalid_rows as i32)
        .bind(job.duplicate_rows as i32)
        .bind(job.warning_rows as i32)
        .bind(job.committed_rows as i32)
        .bind(job.rejected_rows as i32)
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
        let sql = format!("SELECT {JOB_COLUMNS}, file_content FROM import_jobs WHERE tenant_id = $1 AND organization_id = $2 AND id = $3 FOR UPDATE");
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
            "UPDATE import_jobs SET status = $1, mapping_json = $2, source_headers_json = $3, total_rows = $4, valid_rows = $5, invalid_rows = $6, duplicate_rows = $7, warning_rows = $8, committed_rows = $9, rejected_rows = $10, error_code = $11, error_message = $12, retryable = $13, version = $14, updated_at = $15 \
             WHERE id = $16 AND tenant_id = $17 AND organization_id = $18 AND version = $19",
        )
        .bind(job.status.as_code())
        .bind(sqlx::types::Json(&job.mapping))
        .bind(sqlx::types::Json(&job.source_headers))
        .bind(job.total_rows as i32)
        .bind(job.valid_rows as i32)
        .bind(job.invalid_rows as i32)
        .bind(job.duplicate_rows as i32)
        .bind(job.warning_rows as i32)
        .bind(job.committed_rows as i32)
        .bind(job.rejected_rows as i32)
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
        sqlx::query("DELETE FROM import_rows WHERE import_job_id = $1")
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
                "UPDATE import_rows SET business_key = $1, status = $2, values_json = $3, errors_json = $4, warnings_json = $5, entity_id = $6 WHERE import_job_id = $7 AND row_no = $8",
            )
            .bind(&row.business_key)
            .bind(row.status.as_code())
            .bind(sqlx::types::Json(&row.values))
            .bind(sqlx::types::Json(&row.errors))
            .bind(sqlx::types::Json(&row.warnings))
            .bind(row.entity_id)
            .bind(import_job_id)
            .bind(row.row_no as i32)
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

impl PostgresTransaction {
    pub(crate) async fn insert_sku_if_absent(
        &mut self,
        sku: &cablepilot_core::domain::master::Sku,
    ) -> Result<bool, AppError> {
        let result = sqlx::query(
            "INSERT INTO product_skus (id, tenant_id, code, name, base_unit_code, reel_tracked, specification, status, min_stock_e6, safety_stock_e6, version) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) ON CONFLICT (tenant_id, code) DO NOTHING",
        )
        .bind(sku.id)
        .bind(sku.tenant_id)
        .bind(&sku.code)
        .bind(&sku.name)
        .bind(&sku.base_unit_code)
        .bind(sku.reel_tracked)
        .bind(&sku.specification)
        .bind(sku.status.as_code())
        .bind(sku.min_stock)
        .bind(sku.safety_stock)
        .bind(sku.version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(result.rows_affected() == 1)
    }

    pub(crate) async fn insert_import_row(&mut self, row: &ImportRow) -> Result<(), AppError> {
        sqlx::query(
            "INSERT INTO import_rows (import_job_id, row_no, business_key, status, values_json, errors_json, warnings_json, entity_id) VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(row.import_job_id)
        .bind(row.row_no as i32)
        .bind(&row.business_key)
        .bind(row.status.as_code())
        .bind(sqlx::types::Json(&row.values))
        .bind(sqlx::types::Json(&row.errors))
        .bind(sqlx::types::Json(&row.warnings))
        .bind(row.entity_id)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(())
    }
}
