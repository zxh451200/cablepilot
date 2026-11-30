#[path = "import_parser.rs"]
pub(crate) mod import_parser;

use crate::services::import::import_parser::parse_with;

use crate::domain::identity::AuthContext;
use crate::domain::ids::{new_id, OrganizationId, TenantId};
use crate::domain::import::{
    ImportJob, ImportMapping, ImportRow, ImportRowError, ImportRowStatus, ImportStatus,
    ImportTarget,
};
use crate::domain::master::Sku;
use crate::repository::{AuditEvent, Database, IdempotencyClaim, OutboxEvent, Transaction};
use crate::AppError;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

const COMMIT_BATCH_SIZE: usize = 500;
const SCAN_BATCH_SIZE: usize = 500;
const SCAN_CHANNEL_CAPACITY: usize = SCAN_BATCH_SIZE * 2;

#[derive(Clone)]
pub struct ImportService {
    db: Arc<dyn Database>,
}

impl ImportService {
    pub fn new(db: Arc<dyn Database>) -> Self {
        Self { db }
    }

    pub async fn upload(
        &self,
        actor: &AuthContext,
        organization_id: OrganizationId,
        target_type: ImportTarget,
        file_name: String,
        declared_mime: String,
        file_content: Vec<u8>,
        idempotency_key: &str,
    ) -> Result<ImportJob, AppError> {
        authorize(actor, organization_id)?;
        require_key(idempotency_key)?;
        if file_name.trim().is_empty() || file_name.chars().count() > 255 {
            return Err(AppError::Validation("导入文件名需为 1–255 个字符".into()));
        }
        let file_sha256 = hex::encode(Sha256::digest(&file_content));
        let job = ImportJob::uploaded(
            actor.tenant_id,
            organization_id,
            actor.user_id,
            target_type,
            file_name,
            declared_mime,
            file_content,
            file_sha256.clone(),
        )?;
        let request_hash = hash_request(&(
            "import.upload",
            actor.user_id,
            target_type,
            &job.file_name,
            &job.declared_mime,
            &file_sha256,
        ))?;
        let mut tx = self.db.begin().await?;
        match tx
            .claim_idempotency(actor.tenant_id, idempotency_key, &request_hash)
            .await?
        {
            IdempotencyClaim::Replay(json) => {
                return serde_json::from_str(&json)
                    .map_err(|error| AppError::Storage(format!("导入幂等响应无法解析：{error}")));
            }
            IdempotencyClaim::New => {}
        }
        tx.insert_import_job(&job).await?;
        audit(
            &mut tx,
            actor,
            &job,
            "import.uploaded",
            serde_json::json!({"file_name": job.file_name, "file_sha256": file_sha256}),
        )
        .await?;
        save_replay(&mut tx, actor.tenant_id, idempotency_key, &job).await?;
        tx.commit().await?;
        Ok(job)
    }

    pub async fn list(
        &self,
        actor: &AuthContext,
        organization_id: OrganizationId,
        status: Option<ImportStatus>,
        target_type: Option<ImportTarget>,
        limit: i64,
    ) -> Result<Vec<ImportJob>, AppError> {
        authorize(actor, organization_id)?;
        let limit = limit.clamp(1, 100);
        let jobs = self
            .db
            .list_import_jobs(actor.tenant_id, organization_id, status, target_type, limit)
            .await?;
        Ok(jobs
            .into_iter()
            .filter(|job| {
                actor.allows_object(
                    "import_job",
                    organization_id,
                    None,
                    Some(job.created_by),
                    &[],
                    job.id,
                )
            })
            .collect())
    }

    pub async fn get(
        &self,
        actor: &AuthContext,
        organization_id: OrganizationId,
        import_job_id: crate::domain::ids::DocumentId,
    ) -> Result<ImportJob, AppError> {
        authorize(actor, organization_id)?;
        let job = load_job(&*self.db, actor.tenant_id, organization_id, import_job_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("导入作业 {import_job_id}")))?;
        require_job_scope(actor, organization_id, &job)?;
        Ok(job)
    }

    pub async fn rows(
        &self,
        actor: &AuthContext,
        organization_id: OrganizationId,
        import_job_id: crate::domain::ids::DocumentId,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<ImportRow>, AppError> {
        authorize(actor, organization_id)?;
        self.get(actor, organization_id, import_job_id).await?;
        self.db
            .list_import_rows(
                actor.tenant_id,
                organization_id,
                import_job_id,
                limit.clamp(1, 200),
                offset.max(0),
            )
            .await
    }

    pub async fn scan(
        &self,
        actor: &AuthContext,
        organization_id: OrganizationId,
        import_job_id: crate::domain::ids::DocumentId,
    ) -> Result<ImportJob, AppError> {
        let result = self.scan_inner(actor, organization_id, import_job_id).await;
        if let Err(error) = &result {
            let _ = self
                .fail_active(
                    actor,
                    organization_id,
                    import_job_id,
                    ImportStatus::Scanning,
                    "IMPORT_SCAN_FAILED",
                    &error.to_string(),
                    true,
                )
                .await;
        }
        result
    }

    async fn scan_inner(
        &self,
        actor: &AuthContext,
        organization_id: OrganizationId,
        import_job_id: crate::domain::ids::DocumentId,
    ) -> Result<ImportJob, AppError> {
        authorize(actor, organization_id)?;
        self.get(actor, organization_id, import_job_id).await?;
        let job = {
            let mut tx = self.db.begin().await?;
            let mut job = lock_job(&mut tx, actor.tenant_id, organization_id, import_job_id)
                .await?
                .ok_or_else(|| AppError::NotFound(format!("导入作业 {import_job_id}")))?;
            if job.status == ImportStatus::Failed {
                job.begin_retry()?;
            } else {
                job.begin_scanning()?;
            }
            tx.update_import_job(&job, job.version - 1).await?;
            tx.commit().await?;
            job
        };
        let mut tx = self.db.begin().await?;
        let mut current = lock_job(&mut tx, actor.tenant_id, organization_id, import_job_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("导入作业 {import_job_id}")))?;
        if current.status != ImportStatus::Scanning {
            return Err(AppError::Conflict("导入作业扫描状态已变化".into()));
        }
        if current.version != job.version {
            return Err(AppError::Conflict("导入作业版本已变化".into()));
        }
        tx.replace_import_rows(import_job_id, &[]).await?;

        let file_name = job.file_name.clone();
        let file_content = job.file_content;
        let (row_tx, mut row_rx) =
            tokio::sync::mpsc::channel::<(usize, serde_json::Value)>(SCAN_CHANNEL_CAPACITY);
        let parser = tokio::task::spawn_blocking(move || {
            parse_with(&file_name, &file_content, |row_no, raw| {
                row_tx
                    .blocking_send((row_no, raw))
                    .map_err(|_| AppError::Storage("导入解析结果接收已关闭".into()))
            })
        });

        let mut rows = Vec::with_capacity(SCAN_BATCH_SIZE);
        let mut total_rows = 0_usize;
        while let Some((row_no, raw)) = row_rx.recv().await {
            rows.push(ImportRow {
                import_job_id,
                row_no,
                business_key: String::new(),
                status: ImportRowStatus::Pending,
                values: serde_json::json!({"raw": raw, "mapped": {}}),
                errors: Vec::new(),
                warnings: Vec::new(),
                entity_id: None,
            });
            total_rows += 1;
            if rows.len() == SCAN_BATCH_SIZE {
                tx.insert_import_rows(&rows).await?;
                rows.clear();
            }
        }
        let headers = match parser.await {
            Ok(Ok(headers)) => headers,
            Ok(Err(error)) => {
                drop(tx);
                return self
                    .fail(
                        actor,
                        organization_id,
                        import_job_id,
                        "IMPORT_PARSE_FAILED",
                        &error.to_string(),
                        false,
                    )
                    .await;
            }
            Err(error) => {
                return Err(AppError::Storage(format!("导入文件解析任务异常：{error}")));
            }
        };
        if !rows.is_empty() {
            tx.insert_import_rows(&rows).await?;
        }
        current.finish_scanning(headers, total_rows)?;
        tx.update_import_job(&current, job.version).await?;
        tx.commit().await?;
        Ok(current)
    }

    pub async fn map(
        &self,
        actor: &AuthContext,
        organization_id: OrganizationId,
        import_job_id: crate::domain::ids::DocumentId,
        mapping: ImportMapping,
    ) -> Result<ImportJob, AppError> {
        authorize(actor, organization_id)?;
        self.get(actor, organization_id, import_job_id).await?;
        let mut tx = self.db.begin().await?;
        let mut job = lock_job(&mut tx, actor.tenant_id, organization_id, import_job_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("导入作业 {import_job_id}")))?;
        if !mapping
            .columns
            .values()
            .all(|header| job.source_headers.contains(header))
        {
            return Err(AppError::Validation("映射引用了文件中不存在的源列".into()));
        }
        let expected_version = job.version;
        job.begin_mapping(mapping)?;
        tx.update_import_job(&job, expected_version).await?;
        tx.commit().await?;
        Ok(job)
    }

    pub async fn validate(
        &self,
        actor: &AuthContext,
        organization_id: OrganizationId,
        import_job_id: crate::domain::ids::DocumentId,
    ) -> Result<ImportJob, AppError> {
        let result = self
            .validate_inner(actor, organization_id, import_job_id)
            .await;
        if let Err(error) = &result {
            let _ = self
                .fail_active(
                    actor,
                    organization_id,
                    import_job_id,
                    ImportStatus::Validating,
                    "IMPORT_VALIDATION_FAILED",
                    &error.to_string(),
                    true,
                )
                .await;
        }
        result
    }

    async fn validate_inner(
        &self,
        actor: &AuthContext,
        organization_id: OrganizationId,
        import_job_id: crate::domain::ids::DocumentId,
    ) -> Result<ImportJob, AppError> {
        authorize(actor, organization_id)?;
        self.get(actor, organization_id, import_job_id).await?;
        let mut rows = self
            .db
            .list_import_rows(actor.tenant_id, organization_id, import_job_id, 10_001, 0)
            .await?;
        let mut job = {
            let mut tx = self.db.begin().await?;
            let mut job = lock_job(&mut tx, actor.tenant_id, organization_id, import_job_id)
                .await?
                .ok_or_else(|| AppError::NotFound(format!("导入作业 {import_job_id}")))?;
            let expected_version = job.version;
            if job.status == ImportStatus::Failed {
                job.begin_retry()?;
            } else {
                job.begin_validation()?;
            }
            tx.update_import_job(&job, expected_version).await?;
            tx.commit().await?;
            job
        };
        validate_sku_rows(&mut job, &mut rows, &*self.db).await?;
        job.recount(&rows);
        let expected_version = job.version;
        if let Err(error) = job.finish_validation() {
            self.fail(
                actor,
                organization_id,
                import_job_id,
                "IMPORT_NO_VALID_ROWS",
                &error.to_string(),
                false,
            )
            .await?;
            return Err(error);
        }
        let mut tx = self.db.begin().await?;
        let current = lock_job(&mut tx, actor.tenant_id, organization_id, import_job_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("导入作业 {import_job_id}")))?;
        if current.status != ImportStatus::Validating || current.version != expected_version {
            return Err(AppError::Conflict("导入作业校验状态已变化".into()));
        }
        tx.update_import_rows(import_job_id, &rows).await?;
        tx.update_import_job(&job, current.version).await?;
        tx.commit().await?;
        Ok(job)
    }

    pub async fn commit(
        &self,
        actor: &AuthContext,
        organization_id: OrganizationId,
        import_job_id: crate::domain::ids::DocumentId,
    ) -> Result<ImportJob, AppError> {
        let result = self
            .commit_inner(actor, organization_id, import_job_id)
            .await;
        if let Err(error) = &result {
            let _ = self
                .fail_active(
                    actor,
                    organization_id,
                    import_job_id,
                    ImportStatus::Committing,
                    "IMPORT_COMMIT_FAILED",
                    &error.to_string(),
                    true,
                )
                .await;
        }
        result
    }

    async fn commit_inner(
        &self,
        actor: &AuthContext,
        organization_id: OrganizationId,
        import_job_id: crate::domain::ids::DocumentId,
    ) -> Result<ImportJob, AppError> {
        authorize(actor, organization_id)?;
        self.get(actor, organization_id, import_job_id).await?;
        let mut job = {
            let mut tx = self.db.begin().await?;
            let mut job = lock_job(&mut tx, actor.tenant_id, organization_id, import_job_id)
                .await?
                .ok_or_else(|| AppError::NotFound(format!("导入作业 {import_job_id}")))?;
            let expected_version = job.version;
            if job.status == ImportStatus::Failed {
                job.begin_retry()?;
            } else {
                job.begin_committing()?;
            }
            tx.update_import_job(&job, expected_version).await?;
            tx.commit().await?;
            job
        };
        let rows = self
            .db
            .list_import_rows(actor.tenant_id, organization_id, import_job_id, 10_001, 0)
            .await?;
        for batch in rows.chunks(COMMIT_BATCH_SIZE) {
            let mut tx = self.db.begin().await?;
            let current = lock_job(&mut tx, actor.tenant_id, organization_id, import_job_id)
                .await?
                .ok_or_else(|| AppError::NotFound(format!("导入作业 {import_job_id}")))?;
            if current.status != ImportStatus::Committing || current.version != job.version {
                return Err(AppError::Conflict("导入作业提交状态已变化".into()));
            }
            let mut batch = batch.to_vec();
            let mut batch_committed = 0;
            let mut batch_rejected = 0;
            for row in &mut batch {
                if row.status != ImportRowStatus::Valid {
                    continue;
                }
                let mapped = mapped_values(&row.values)?;
                let sku = Sku::new(
                    actor.tenant_id,
                    string_field(mapped, "code")?,
                    string_field(mapped, "name")?,
                    bool_field(mapped, "reel_tracked")?,
                )
                .map_err(AppError::Domain)?;
                if tx.insert_sku_if_absent(&sku).await? {
                    row.status = ImportRowStatus::Committed;
                    row.entity_id = Some(sku.id);
                    batch_committed += 1;
                    let now = time::OffsetDateTime::now_utc();
                    let detail = serde_json::json!({
                        "import_job_id": import_job_id,
                        "batch_id": job.batch_id,
                        "row_no": row.row_no,
                        "sku": sku,
                    });
                    tx.append_outbox(&OutboxEvent {
                        id: new_id(),
                        tenant_id: actor.tenant_id,
                        event_type: "sku.created".into(),
                        payload: detail,
                        created_at: now,
                    })
                    .await?;
                } else {
                    row.status = ImportRowStatus::Rejected;
                    batch_rejected += 1;
                    row.errors.push(ImportRowError {
                        row_no: row.row_no,
                        column: job.mapping.columns["code"].clone(),
                        code: "DUPLICATE_CODE".into(),
                        message: "商品编码已存在".into(),
                        suggestion: "保留现有商品，或修改编码后重新导入".into(),
                    });
                }
            }
            job.committed_rows += batch_committed;
            job.rejected_rows += batch_rejected;
            job.version += 1;
            job.updated_at = time::OffsetDateTime::now_utc();
            tx.update_import_rows(import_job_id, &batch).await?;
            tx.update_import_job(&job, current.version).await?;
            audit(
                &mut tx,
                actor,
                &job,
                "import.batch_committed",
                serde_json::json!({
                    "batch_id": job.batch_id,
                    "rows": batch.iter().map(|row| row.row_no).collect::<Vec<_>>(),
                    "committed": batch_committed,
                    "rejected": batch_rejected,
                }),
            )
            .await?;
            tx.commit().await?;
        }
        let mut tx = self.db.begin().await?;
        let current = lock_job(&mut tx, actor.tenant_id, organization_id, import_job_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("导入作业 {import_job_id}")))?;
        if current.status != ImportStatus::Committing || current.version != job.version {
            return Err(AppError::Conflict("导入作业提交状态已变化".into()));
        }
        job.finish_committing()?;
        audit(
            &mut tx,
            actor,
            &job,
            "import.completed",
            serde_json::json!({
                "committed_rows": job.committed_rows,
                "rejected_rows": job.rejected_rows,
            }),
        )
        .await?;
        tx.update_import_job(&job, current.version).await?;
        tx.commit().await?;
        Ok(job)
    }

    pub async fn cancel(
        &self,
        actor: &AuthContext,
        organization_id: OrganizationId,
        import_job_id: crate::domain::ids::DocumentId,
    ) -> Result<ImportJob, AppError> {
        authorize(actor, organization_id)?;
        self.get(actor, organization_id, import_job_id).await?;
        let mut tx = self.db.begin().await?;
        let mut job = lock_job(&mut tx, actor.tenant_id, organization_id, import_job_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("导入作业 {import_job_id}")))?;
        let expected_version = job.version;
        job.cancel()?;
        tx.update_import_job(&job, expected_version).await?;
        audit(
            &mut tx,
            actor,
            &job,
            "import.cancelled",
            serde_json::json!({}),
        )
        .await?;
        tx.commit().await?;
        Ok(job)
    }

    pub async fn retry(
        &self,
        actor: &AuthContext,
        organization_id: OrganizationId,
        import_job_id: crate::domain::ids::DocumentId,
    ) -> Result<ImportJob, AppError> {
        authorize(actor, organization_id)?;
        self.get(actor, organization_id, import_job_id).await?;
        let job = self.get(actor, organization_id, import_job_id).await?;
        if !job.retryable {
            return Err(AppError::Conflict("该导入作业不能重试".into()));
        }
        if job.committed_rows > 0 {
            self.commit(actor, organization_id, import_job_id).await
        } else if job.source_headers.is_empty() {
            self.scan(actor, organization_id, import_job_id).await
        } else {
            self.validate(actor, organization_id, import_job_id).await
        }
    }

    async fn fail_active(
        &self,
        actor: &AuthContext,
        organization_id: OrganizationId,
        import_job_id: crate::domain::ids::DocumentId,
        expected_status: ImportStatus,
        code: &str,
        message: &str,
        retryable: bool,
    ) -> Result<(), AppError> {
        authorize(actor, organization_id)?;
        let mut tx = self.db.begin().await?;
        let Some(mut job) =
            lock_job(&mut tx, actor.tenant_id, organization_id, import_job_id).await?
        else {
            return Ok(());
        };
        require_job_scope(actor, organization_id, &job)?;
        if job.status != expected_status {
            return Ok(());
        }
        let expected_version = job.version;
        job.fail(code, message, retryable);
        tx.update_import_job(&job, expected_version).await?;
        audit(
            &mut tx,
            actor,
            &job,
            "import.failed",
            serde_json::json!({"error_code": code, "error_message": message, "retryable": retryable}),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn fail(
        &self,
        actor: &AuthContext,
        organization_id: OrganizationId,
        import_job_id: crate::domain::ids::DocumentId,
        code: &str,
        message: &str,
        retryable: bool,
    ) -> Result<ImportJob, AppError> {
        let mut tx = self.db.begin().await?;
        let mut job = lock_job(&mut tx, actor.tenant_id, organization_id, import_job_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("导入作业 {import_job_id}")))?;
        let expected_version = job.version;
        job.fail(code, message, retryable);
        tx.update_import_job(&job, expected_version).await?;
        tx.commit().await?;
        Ok(job)
    }
}

fn authorize(actor: &AuthContext, organization_id: OrganizationId) -> Result<(), AppError> {
    actor.require("master.sku.manage")?;
    actor
        .allows_organization("sku", organization_id)
        .then_some(())
        .ok_or_else(|| AppError::Forbidden("当前账号不能管理该组织的商品".into()))
}

fn require_job_scope(
    actor: &AuthContext,
    organization_id: OrganizationId,
    job: &ImportJob,
) -> Result<(), AppError> {
    actor
        .allows_object(
            "import_job",
            organization_id,
            None,
            Some(job.created_by),
            &[],
            job.id,
        )
        .then_some(())
        .ok_or_else(|| AppError::Forbidden("当前账号不能访问该导入作业".into()))
}

async fn load_job(
    db: &dyn Database,
    tenant_id: TenantId,
    organization_id: OrganizationId,
    job_id: crate::domain::ids::DocumentId,
) -> Result<Option<ImportJob>, AppError> {
    db.get_import_job(tenant_id, organization_id, job_id).await
}

async fn lock_job(
    tx: &mut Box<dyn Transaction>,
    tenant_id: TenantId,
    organization_id: OrganizationId,
    job_id: crate::domain::ids::DocumentId,
) -> Result<Option<ImportJob>, AppError> {
    tx.lock_import_job(tenant_id, organization_id, job_id).await
}

async fn validate_sku_rows(
    job: &mut ImportJob,
    rows: &mut [ImportRow],
    db: &dyn Database,
) -> Result<(), AppError> {
    let skus = db.list_skus(job.tenant_id).await?;
    let existing: HashMap<_, _> = skus.iter().map(|sku| (sku.code.clone(), sku.id)).collect();
    let mut occurrences = HashMap::new();
    for row in rows.iter() {
        let code = row
            .values
            .get("raw")
            .and_then(|raw| raw.get(&job.mapping.columns["code"]))
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .trim();
        if !code.is_empty() {
            *occurrences.entry(code.to_string()).or_insert(0_usize) += 1;
        }
    }
    for row in rows {
        row.errors.clear();
        row.warnings.clear();
        row.entity_id = None;
        row.business_key.clear();
        let raw = row
            .values
            .get("raw")
            .cloned()
            .unwrap_or_else(|| serde_json::json!({}));
        let mut mapped = BTreeMap::new();
        for (field, header) in &job.mapping.columns {
            mapped.insert(
                field.clone(),
                raw.get(header)
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!("")),
            );
        }
        row.values = serde_json::json!({"raw": raw, "mapped": mapped});
        let code_header = &job.mapping.columns["code"];
        let name_header = &job.mapping.columns["name"];
        let tracked_header = &job.mapping.columns["reel_tracked"];
        let code = cell_string(mapped.get("code"));
        let name = cell_string(mapped.get("name"));
        let tracked = cell_string(mapped.get("reel_tracked")).to_ascii_lowercase();
        if code.is_empty() {
            row_error(
                row,
                code_header,
                "REQUIRED",
                "商品编码不能为空",
                "填写商品编码",
            );
        } else if code.chars().count() > 120 {
            row_error(
                row,
                code_header,
                "TOO_LONG",
                "商品编码不能超过 120 个字符",
                "缩短商品编码",
            );
        }
        if name.is_empty() {
            row_error(
                row,
                name_header,
                "REQUIRED",
                "商品名称不能为空",
                "填写商品名称",
            );
        } else if name.chars().count() > 200 {
            row_error(
                row,
                name_header,
                "TOO_LONG",
                "商品名称不能超过 200 个字符",
                "缩短商品名称",
            );
        }
        if !matches!(
            tracked.as_str(),
            "true" | "false" | "1" | "0" | "是" | "否" | "y" | "n"
        ) {
            row_error(
                row,
                tracked_header,
                "INVALID_BOOLEAN",
                "盘号管理必须是布尔值",
                "填写 true/false、1/0、是/否",
            );
        }
        if !code.is_empty() {
            row.business_key = code.clone();
            if occurrences.get(&code).copied().unwrap_or_default() > 1 {
                row_error(
                    row,
                    code_header,
                    "DUPLICATE_IN_FILE",
                    "文件内商品编码重复",
                    "每个商品编码只保留一行",
                );
            } else if existing.contains_key(&code) {
                row_error(
                    row,
                    code_header,
                    "ALREADY_EXISTS",
                    "商品编码已存在",
                    "保留现有商品，或修改编码后导入",
                );
            }
        }
        row.status = if row.errors.is_empty() {
            ImportRowStatus::Valid
        } else {
            ImportRowStatus::Invalid
        };
    }
    Ok(())
}

fn row_error(row: &mut ImportRow, column: &str, code: &str, message: &str, suggestion: &str) {
    row.errors.push(ImportRowError {
        row_no: row.row_no,
        column: column.to_string(),
        code: code.to_string(),
        message: message.to_string(),
        suggestion: suggestion.to_string(),
    });
}

fn cell_string(value: Option<&serde_json::Value>) -> String {
    value
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string()
}

fn mapped_values(
    values: &serde_json::Value,
) -> Result<&serde_json::Map<String, serde_json::Value>, AppError> {
    values
        .get("mapped")
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| AppError::Storage("导入行缺少映射值".into()))
}

fn string_field<'a>(
    mapped: &'a serde_json::Map<String, serde_json::Value>,
    field: &str,
) -> Result<&'a str, AppError> {
    mapped
        .get(field)
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| AppError::Storage(format!("导入行缺少 {field}")))
}

fn bool_field(
    mapped: &serde_json::Map<String, serde_json::Value>,
    field: &str,
) -> Result<bool, AppError> {
    let value = string_field(mapped, field)?.to_ascii_lowercase();
    match value.as_str() {
        "true" | "1" | "是" | "y" => Ok(true),
        "false" | "0" | "否" | "n" => Ok(false),
        _ => Err(AppError::Storage("导入行盘号管理值无效".into())),
    }
}

async fn audit(
    tx: &mut Box<dyn Transaction>,
    actor: &AuthContext,
    job: &ImportJob,
    action: &str,
    detail: serde_json::Value,
) -> Result<(), AppError> {
    tx.append_audit(&AuditEvent {
        id: new_id(),
        tenant_id: job.tenant_id,
        actor_user_id: Some(actor.user_id),
        action: action.into(),
        target_type: "import_job".into(),
        target_id: job.id,
        detail,
        occurred_at: time::OffsetDateTime::now_utc(),
    })
    .await
}

fn require_key(key: &str) -> Result<(), AppError> {
    if key.trim().is_empty() || key.len() > 200 {
        return Err(AppError::Validation("导入幂等键需为 1–200 个字符".into()));
    }
    Ok(())
}

fn hash_request(request: &impl serde::Serialize) -> Result<String, AppError> {
    let bytes = serde_json::to_vec(request)
        .map_err(|error| AppError::Validation(format!("导入请求无法序列化：{error}")))?;
    Ok(hex::encode(Sha256::digest(bytes)))
}

async fn save_replay(
    tx: &mut Box<dyn Transaction>,
    tenant_id: TenantId,
    key: &str,
    job: &ImportJob,
) -> Result<(), AppError> {
    let response = serde_json::to_string(job)
        .map_err(|error| AppError::Storage(format!("导入幂等响应无法序列化：{error}")))?;
    tx.save_idempotency_response(tenant_id, key, &response)
        .await
}
