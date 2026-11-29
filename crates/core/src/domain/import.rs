use crate::domain::ids::{new_id, DocumentId, OrganizationId, TenantId, UserId};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use time::OffsetDateTime;

pub const IMPORT_TEMPLATE_VERSION: i32 = 1;
pub const MAX_IMPORT_BYTES: usize = 10 * 1024 * 1024;
pub const MAX_IMPORT_ROWS: usize = 10_000;
pub const MAX_IMPORT_COLUMNS: usize = 100;
pub const MAX_IMPORT_CELL_CHARS: usize = 4_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportTarget {
    Sku,
}

impl ImportTarget {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::Sku => "sku",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "sku" => Some(Self::Sku),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportStatus {
    Uploaded,
    Scanning,
    Mapping,
    PreviewReady,
    Validating,
    ReadyToCommit,
    Committing,
    Completed,
    Failed,
    Cancelled,
    PartiallyRejected,
}

impl ImportStatus {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::Uploaded => "uploaded",
            Self::Scanning => "scanning",
            Self::Mapping => "mapping",
            Self::PreviewReady => "preview_ready",
            Self::Validating => "validating",
            Self::ReadyToCommit => "ready_to_commit",
            Self::Committing => "committing",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::PartiallyRejected => "partially_rejected",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "uploaded" => Some(Self::Uploaded),
            "scanning" => Some(Self::Scanning),
            "mapping" => Some(Self::Mapping),
            "preview_ready" => Some(Self::PreviewReady),
            "validating" => Some(Self::Validating),
            "ready_to_commit" => Some(Self::ReadyToCommit),
            "committing" => Some(Self::Committing),
            "completed" => Some(Self::Completed),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            "partially_rejected" => Some(Self::PartiallyRejected),
            _ => None,
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::Cancelled | Self::PartiallyRejected
        )
    }

    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::Uploaded | Self::Scanning | Self::Mapping | Self::Validating | Self::Committing
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportRowStatus {
    Pending,
    Valid,
    Invalid,
    Duplicate,
    Committed,
    Rejected,
}

impl ImportRowStatus {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Valid => "valid",
            Self::Invalid => "invalid",
            Self::Duplicate => "duplicate",
            Self::Committed => "committed",
            Self::Rejected => "rejected",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "pending" => Some(Self::Pending),
            "valid" => Some(Self::Valid),
            "invalid" => Some(Self::Invalid),
            "duplicate" => Some(Self::Duplicate),
            "committed" => Some(Self::Committed),
            "rejected" => Some(Self::Rejected),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportMapping {
    pub template_version: i32,
    pub columns: BTreeMap<String, String>,
}

impl ImportMapping {
    pub fn sku_default() -> Self {
        Self {
            template_version: IMPORT_TEMPLATE_VERSION,
            columns: [
                ("code", "商品编码"),
                ("name", "商品名称"),
                ("reel_tracked", "盘号管理"),
            ]
            .into_iter()
            .map(|(field, header)| (field.to_string(), header.to_string()))
            .collect(),
        }
    }

    pub fn validate(&self) -> Result<(), crate::AppError> {
        if self.template_version != IMPORT_TEMPLATE_VERSION {
            return Err(crate::AppError::Validation(
                "导入映射模板版本不受支持".into(),
            ));
        }
        if self.columns.len() != 3
            || !["code", "name", "reel_tracked"]
                .iter()
                .all(|field| self.columns.contains_key(*field))
            || self.columns.values().any(|header| header.trim().is_empty())
        {
            return Err(crate::AppError::Validation(
                "SKU 导入必须映射商品编码、商品名称和盘号管理三个字段".into(),
            ));
        }
        let mut headers = std::collections::BTreeSet::new();
        for header in self.columns.values() {
            if !headers.insert(header.trim()) {
                return Err(crate::AppError::Validation(
                    "同一个源列不能映射到多个目标字段".into(),
                ));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportRowError {
    pub row_no: usize,
    pub column: String,
    pub code: String,
    pub message: String,
    pub suggestion: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportRow {
    pub import_job_id: DocumentId,
    pub row_no: usize,
    pub business_key: String,
    pub status: ImportRowStatus,
    pub values: serde_json::Value,
    pub errors: Vec<ImportRowError>,
    pub warnings: Vec<String>,
    pub entity_id: Option<DocumentId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportJob {
    pub id: DocumentId,
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub batch_id: DocumentId,
    pub target_type: ImportTarget,
    pub file_name: String,
    pub declared_mime: String,
    pub file_size: i64,
    pub file_sha256: String,
    pub status: ImportStatus,
    pub mapping: ImportMapping,
    pub source_headers: Vec<String>,
    pub total_rows: usize,
    pub valid_rows: usize,
    pub invalid_rows: usize,
    pub duplicate_rows: usize,
    pub warning_rows: usize,
    pub committed_rows: usize,
    pub rejected_rows: usize,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    pub retryable: bool,
    pub version: i64,
    pub created_by: UserId,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
    #[serde(skip)]
    pub file_content: Vec<u8>,
}

impl ImportJob {
    pub fn uploaded(
        tenant_id: TenantId,
        organization_id: OrganizationId,
        created_by: UserId,
        target_type: ImportTarget,
        file_name: String,
        declared_mime: String,
        file_content: Vec<u8>,
        file_sha256: String,
    ) -> Result<Self, crate::AppError> {
        validate_import_file(&file_name, &declared_mime, &file_content)?;
        let now = OffsetDateTime::now_utc();
        Ok(Self {
            id: new_id(),
            tenant_id,
            organization_id,
            batch_id: new_id(),
            target_type,
            file_name,
            declared_mime,
            file_size: file_content.len() as i64,
            file_sha256,
            status: ImportStatus::Uploaded,
            mapping: ImportMapping::sku_default(),
            source_headers: Vec::new(),
            total_rows: 0,
            valid_rows: 0,
            invalid_rows: 0,
            duplicate_rows: 0,
            warning_rows: 0,
            committed_rows: 0,
            rejected_rows: 0,
            error_code: None,
            error_message: None,
            retryable: false,
            version: 1,
            created_by,
            created_at: now,
            updated_at: now,
            file_content,
        })
    }

    fn transition(&mut self, next: ImportStatus) -> Result<(), crate::AppError> {
        let allowed = matches!(
            (self.status, next),
            (ImportStatus::Uploaded, ImportStatus::Scanning)
                | (ImportStatus::Scanning, ImportStatus::Mapping)
                | (ImportStatus::Mapping, ImportStatus::PreviewReady)
                | (ImportStatus::PreviewReady, ImportStatus::Mapping)
                | (ImportStatus::PreviewReady, ImportStatus::Validating)
                | (ImportStatus::Validating, ImportStatus::ReadyToCommit)
                | (ImportStatus::ReadyToCommit, ImportStatus::Committing)
                | (ImportStatus::Committing, ImportStatus::Completed)
                | (ImportStatus::Committing, ImportStatus::PartiallyRejected)
                | (ImportStatus::Failed, ImportStatus::Validating)
                | (ImportStatus::Failed, ImportStatus::Scanning)
                | (ImportStatus::Failed, ImportStatus::Committing)
        );
        if !allowed {
            return Err(crate::AppError::Conflict(format!(
                "导入作业不能从 {} 变更为 {}",
                self.status.as_code(),
                next.as_code()
            )));
        }
        self.status = next;
        self.version += 1;
        self.updated_at = OffsetDateTime::now_utc();
        Ok(())
    }

    pub fn begin_scanning(&mut self) -> Result<(), crate::AppError> {
        self.transition(ImportStatus::Scanning)
    }

    pub fn finish_scanning(
        &mut self,
        headers: Vec<String>,
        total_rows: usize,
    ) -> Result<(), crate::AppError> {
        self.transition(ImportStatus::Mapping)?;
        self.source_headers = headers;
        self.total_rows = total_rows;
        self.transition(ImportStatus::PreviewReady)
    }

    pub fn begin_mapping(&mut self, mapping: ImportMapping) -> Result<(), crate::AppError> {
        mapping.validate()?;
        self.transition(ImportStatus::Mapping)?;
        self.mapping = mapping;
        self.transition(ImportStatus::PreviewReady)
    }

    pub fn begin_retry(&mut self) -> Result<(), crate::AppError> {
        self.error_code = None;
        self.error_message = None;
        self.retryable = false;
        if self.committed_rows > 0 {
            self.transition(ImportStatus::Committing)
        } else if self.source_headers.is_empty() {
            self.transition(ImportStatus::Scanning)
        } else {
            self.transition(ImportStatus::Validating)
        }
    }

    pub fn begin_validation(&mut self) -> Result<(), crate::AppError> {
        self.error_code = None;
        self.error_message = None;
        self.retryable = false;
        self.transition(ImportStatus::Validating)
    }

    pub fn finish_validation(&mut self) -> Result<(), crate::AppError> {
        if self.valid_rows == 0 {
            return Err(crate::AppError::Validation(
                "导入中没有可提交的有效行".into(),
            ));
        }
        self.transition(ImportStatus::ReadyToCommit)
    }

    pub fn begin_committing(&mut self) -> Result<(), crate::AppError> {
        self.transition(ImportStatus::Committing)
    }

    pub fn finish_committing(&mut self) -> Result<(), crate::AppError> {
        let next = if self.rejected_rows > 0 {
            ImportStatus::PartiallyRejected
        } else {
            ImportStatus::Completed
        };
        self.transition(next)
    }

    pub fn cancel(&mut self) -> Result<(), crate::AppError> {
        if self.status.is_terminal() || self.status == ImportStatus::Committing {
            return Err(crate::AppError::Conflict(
                "导入作业正在提交或已经结束，不能取消".into(),
            ));
        }
        self.status = ImportStatus::Cancelled;
        self.version += 1;
        self.updated_at = OffsetDateTime::now_utc();
        Ok(())
    }

    pub fn fail(&mut self, code: &str, message: &str, retryable: bool) {
        if self.status.is_terminal() {
            return;
        }
        self.status = ImportStatus::Failed;
        self.error_code = Some(code.to_string());
        self.error_message = Some(message.to_string());
        self.retryable = retryable;
        self.version += 1;
        self.updated_at = OffsetDateTime::now_utc();
    }

    pub fn recount(&mut self, rows: &[ImportRow]) {
        self.total_rows = rows.len();
        self.valid_rows = rows
            .iter()
            .filter(|row| row.status == ImportRowStatus::Valid)
            .count();
        self.invalid_rows = rows
            .iter()
            .filter(|row| row.status == ImportRowStatus::Invalid)
            .count();
        self.duplicate_rows = rows
            .iter()
            .filter(|row| row.status == ImportRowStatus::Duplicate)
            .count();
        self.warning_rows = rows.iter().filter(|row| !row.warnings.is_empty()).count();
        self.committed_rows = rows
            .iter()
            .filter(|row| row.status == ImportRowStatus::Committed)
            .count();
        self.rejected_rows = rows
            .iter()
            .filter(|row| row.status == ImportRowStatus::Rejected)
            .count();
        self.updated_at = OffsetDateTime::now_utc();
    }
}

pub fn validate_import_file(
    file_name: &str,
    declared_mime: &str,
    content: &[u8],
) -> Result<(), crate::AppError> {
    if content.is_empty() || content.len() > MAX_IMPORT_BYTES {
        return Err(crate::AppError::Validation(format!(
            "导入文件不能为空且不能超过 {} MiB",
            MAX_IMPORT_BYTES / 1024 / 1024
        )));
    }
    let extension = std::path::Path::new(file_name)
        .extension()
        .and_then(|value| value.to_str())
        .map(str::to_ascii_lowercase);
    match extension.as_deref() {
        Some("csv") => {
            if !matches!(declared_mime, "text/csv" | "application/csv" | "text/plain") {
                return Err(crate::AppError::Validation(
                    "CSV 文件 MIME 类型不匹配".into(),
                ));
            }
            if content.starts_with(&[0xEF, 0xBB, 0xBF]) {
                std::str::from_utf8(&content[3..])
                    .map_err(|_| crate::AppError::Validation("CSV 必须是有效 UTF-8 文本".into()))?;
            } else {
                std::str::from_utf8(content)
                    .map_err(|_| crate::AppError::Validation("CSV 必须是有效 UTF-8 文本".into()))?;
            }
            if content.contains(&0) {
                return Err(crate::AppError::Validation("CSV 含有非法二进制字符".into()));
            }
        }
        Some("xlsx") => {
            if declared_mime != "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
            {
                return Err(crate::AppError::Validation(
                    "XLSX 文件 MIME 类型不匹配".into(),
                ));
            }
            if !(content.starts_with(b"PK\x03\x04") || content.starts_with(b"PK\x05\x06")) {
                return Err(crate::AppError::Validation("XLSX 文件魔数不匹配".into()));
            }
        }
        _ => {
            return Err(crate::AppError::Validation(
                "导入文件仅支持 .csv 和 .xlsx".into(),
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uploaded() -> ImportJob {
        ImportJob::uploaded(
            TenantId::new_v4(),
            OrganizationId::new_v4(),
            UserId::new_v4(),
            ImportTarget::Sku,
            "skus.csv".into(),
            "text/csv".into(),
            b"code,name\nA,B\n".to_vec(),
            "a".repeat(64),
        )
        .unwrap()
    }

    #[test]
    fn retry_resumes_from_persisted_progress() {
        let mut scanning = uploaded();
        scanning.fail("SCAN", "scan failed", true);
        scanning.begin_retry().unwrap();
        assert_eq!(scanning.status, ImportStatus::Scanning);

        let mut validating = uploaded();
        validating.begin_scanning().unwrap();
        validating
            .finish_scanning(vec!["code".into(), "name".into()], 1)
            .unwrap();
        validating.fail("VALIDATE", "validation failed", true);
        validating.begin_retry().unwrap();
        assert_eq!(validating.status, ImportStatus::Validating);

        let mut committing = uploaded();
        committing.begin_scanning().unwrap();
        committing
            .finish_scanning(vec!["code".into(), "name".into()], 2)
            .unwrap();
        committing.begin_validation().unwrap();
        committing.valid_rows = 2;
        committing.finish_validation().unwrap();
        committing.begin_committing().unwrap();
        committing.committed_rows = 1;
        committing.fail("COMMIT", "commit failed", true);
        committing.begin_retry().unwrap();
        assert_eq!(committing.status, ImportStatus::Committing);
        assert_eq!(committing.committed_rows, 1);
        assert!(committing.cancel().is_err());
    }

    #[test]
    fn file_boundaries_reject_mismatched_and_binary_content() {
        assert!(validate_import_file("skus.csv", "text/csv", b"code,name\nA,B\n").is_ok());
        assert!(validate_import_file("skus.csv", "application/json", b"code,name\nA,B\n").is_err());
        assert!(validate_import_file("skus.csv", "text/csv", b"code,name\nA,\0B\n").is_err());
        assert!(validate_import_file("skus.csv", "text/csv", b"code,name\nA,\xffB\n").is_err());
        assert!(validate_import_file("skus.xlsx", "text/csv", b"PK\x03\x04rest").is_err());
        assert!(validate_import_file(
            "skus.xlsx",
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            b"not-a-zip"
        )
        .is_err());
        assert!(validate_import_file("skus.txt", "text/plain", b"code,name\nA,B\n").is_err());
    }
}
