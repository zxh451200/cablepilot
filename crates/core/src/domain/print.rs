//! 原生打印的纯领域模型。
//!
//! [`prepare`] 只冻结已授权、已脱敏的单据 DTO 和打印参数，不访问数据库，也不渲染或
//! 提交打印机。后续 PrintService 负责加载/校验来源、渲染、持久化和调用设备；本文件
//! 不实现这些基础设施。快照及嵌入快照的命令没有更新入口，重试只追加执行尝试。
//!
//! `spooled` 仅表示输出已进入打印后台，不代表纸张已经物理打印成功。

use crate::domain::ids::{new_id, DocumentId, OrganizationId, TenantId, UserId};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use time::OffsetDateTime;
use uuid::Uuid;

/// 打印领域规则失败。独立错误类型避免为尚未接线的模块改动既有 DomainError。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PrintError {
    #[error("打印任务状态 {from:?} 不允许 {action}")]
    InvalidTransition {
        from: PrintJobStatus,
        action: &'static str,
    },
    #[error("打印字段 {field} 不合法：{message}")]
    Validation {
        field: &'static str,
        message: String,
    },
    #[error("打印时间不能早于任务或尝试的最后时间")]
    NonMonotonicTime,
    #[error("打印尝试序号不连续：期望 {expected}，实际 {actual}")]
    AttemptSequence { expected: u32, actual: u32 },
    #[error("打印快照内容与 canonical_sha256 不一致")]
    SnapshotHashMismatch,
    #[error("打印规范 JSON 序列化失败：{0}")]
    Canonicalization(String),
}

impl PrintError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidTransition { .. } => "PRINT_INVALID_TRANSITION",
            Self::Validation { .. } => "PRINT_VALIDATION_FAILED",
            Self::NonMonotonicTime => "PRINT_TIME_OUT_OF_ORDER",
            Self::AttemptSequence { .. } => "PRINT_ATTEMPT_SEQUENCE_INVALID",
            Self::SnapshotHashMismatch => "PRINT_SNAPSHOT_HASH_MISMATCH",
            Self::Canonicalization(_) => "PRINT_CANONICALIZATION_FAILED",
        }
    }
}

/// 明确支持原生打印的业务来源；来源存在性和读取权限由 PrintService 校验。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum PrintSourceType {
    SalesQuote,
    SalesOrder,
    PurchaseOrder,
    GoodsReceipt,
    SalesDelivery,
    QualityInspection,
    Reel,
    TransferOrder,
    StockCount,
    PartnerStatement,
}

impl PrintSourceType {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::SalesQuote => "sales_quote",
            Self::SalesOrder => "sales_order",
            Self::PurchaseOrder => "purchase_order",
            Self::GoodsReceipt => "goods_receipt",
            Self::SalesDelivery => "sales_delivery",
            Self::QualityInspection => "quality_inspection",
            Self::Reel => "reel",
            Self::TransferOrder => "transfer_order",
            Self::StockCount => "stock_count",
            Self::PartnerStatement => "partner_statement",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "sales_quote" => Some(Self::SalesQuote),
            "sales_order" => Some(Self::SalesOrder),
            "purchase_order" => Some(Self::PurchaseOrder),
            "goods_receipt" => Some(Self::GoodsReceipt),
            "sales_delivery" => Some(Self::SalesDelivery),
            "quality_inspection" => Some(Self::QualityInspection),
            "reel" => Some(Self::Reel),
            "transfer_order" => Some(Self::TransferOrder),
            "stock_count" => Some(Self::StockCount),
            "partner_statement" => Some(Self::PartnerStatement),
            _ => None,
        }
    }
}

/// 打印时冻结的来源单版本，而不是打印任务创建后的当前来源版本。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrintDocumentRef {
    pub source_type: PrintSourceType,
    pub source_id: DocumentId,
    pub source_version: i64,
}

/// 模板版本与来源版本一样，必须来自 prepare 时读取的已授权版本。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrintTemplateRef {
    pub template_id: Uuid,
    pub template_version: i64,
}

/// 纸张尺寸以纵向毫米计；横向打印由 orientation 表达。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrintPaper {
    pub name: String,
    pub width_mm: u32,
    pub height_mm: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum PrintOrientation {
    Portrait,
    Landscape,
}

/// 四边距距纸张边缘的毫米数。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrintMargins {
    pub top_mm: u32,
    pub right_mm: u32,
    pub bottom_mm: u32,
    pub left_mm: u32,
}

/// 不可变打印命令。字体和 Logo 均固定内容哈希，避免重试时静默换用新资源。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrintCommand {
    pub paper: PrintPaper,
    pub orientation: PrintOrientation,
    pub margins: PrintMargins,
    pub copies: u16,
    pub font_family: String,
    pub font_sha256: String,
    pub logo_sha256: Option<String>,
}

/// prepare 的组织、操作人和终端上下文。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrintContext {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub actor_user_id: UserId,
    pub terminal_id: String,
    pub prepared_at: OffsetDateTime,
}

/// 冻结的打印证据。`redacted_dto` 只能由调用方传入已授权且已脱敏的 DTO。
///
/// `canonical_sha256` 是除自身外全部快照字段的 SHA256。规范 JSON 使用紧凑 UTF-8、
/// 对象键递归字典序、数组原顺序、serde_json 的标量转义/数字表示；时间统一转换为
/// UTC 后以 Unix 纳秒参与哈希。没有更新快照的领域方法。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrintSnapshot {
    pub document: PrintDocumentRef,
    pub redacted_dto: serde_json::Value,
    pub template: PrintTemplateRef,
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub actor_user_id: UserId,
    pub terminal_id: String,
    #[serde(with = "time::serde::rfc3339")]
    pub prepared_at: OffsetDateTime,
    pub command: PrintCommand,
    pub canonical_sha256: String,
}

impl PrintSnapshot {
    /// 重新计算并校验快照哈希；存储恢复及重试前必须拒绝被改写的快照。
    pub fn verify_hash(&self) -> Result<(), PrintError> {
        let actual = snapshot_hash(self)?;
        if actual != self.canonical_sha256 {
            return Err(PrintError::SnapshotHashMismatch);
        }
        Ok(())
    }

    fn hash_input(&self) -> serde_json::Value {
        serde_json::json!({
            "schema_version": 1,
            "document": self.document,
            "redacted_dto": self.redacted_dto,
            "template": self.template,
            "tenant_id": self.tenant_id,
            "organization_id": self.organization_id,
            "actor_user_id": self.actor_user_id,
            "terminal_id": self.terminal_id,
            "prepared_at_ns": self.prepared_at.unix_timestamp_nanos(),
            "command": self.command,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum PrintJobStatus {
    Prepared,
    Rendering,
    Spooled,
    Failed,
    Cancelled,
}

impl PrintJobStatus {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::Prepared => "prepared",
            Self::Rendering => "rendering",
            Self::Spooled => "spooled",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "prepared" => Some(Self::Prepared),
            "rendering" => Some(Self::Rendering),
            "spooled" => Some(Self::Spooled),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }

    /// spooled 是任务终态，但不是物理打印成功；failed 仍可重试。
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Spooled | Self::Cancelled)
    }
}

/// 设备路由信息。重试可以换打印机/驱动，但不能换快照、模板或命令。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrintPrinter {
    pub printer_id: String,
    pub driver_name: String,
}

/// 渲染/后台提交失败；部分输出可供诊断，但不改变失败结论。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrintFailure {
    pub code: String,
    pub message: String,
    pub pages: Option<u32>,
    pub output_sha256: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum PrintAttemptStatus {
    Rendering,
    Spooled,
    Failed,
    Cancelled,
}

impl PrintAttemptStatus {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::Rendering => "rendering",
            Self::Spooled => "spooled",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// 一次不可变序号的后台执行记录；仅当前尝试可补写结束证据。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrintAttempt {
    pub sequence: u32,
    pub printer: PrintPrinter,
    pub status: PrintAttemptStatus,
    #[serde(with = "time::serde::rfc3339")]
    pub started_at: OffsetDateTime,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub finished_at: Option<OffsetDateTime>,
    pub error: Option<PrintFailure>,
    pub pages: Option<u32>,
    pub output_sha256: Option<String>,
}

/// 打印任务聚合。快照、模板和命令只能读取，不能更新；历史尝试只能追加。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrintJob {
    pub id: DocumentId,
    snapshot: PrintSnapshot,
    pub status: PrintJobStatus,
    attempts: Vec<PrintAttempt>,
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
    /// 乐观锁版本；每次任务状态变更递增，不表示来源单版本。
    pub version: i64,
}

/// 冻结输入并创建 prepared 任务。调用方须先完成授权和 DTO 脱敏。
#[allow(clippy::too_many_arguments)]
pub fn prepare(
    document: PrintDocumentRef,
    redacted_dto: serde_json::Value,
    template: PrintTemplateRef,
    command: PrintCommand,
    context: PrintContext,
) -> Result<PrintJob, PrintError> {
    validate_document(&document)?;
    validate_template(&template)?;
    validate_command(&command)?;
    if !redacted_dto.is_object() {
        return Err(validation("redacted_dto", "必须是已脱敏的 JSON 对象"));
    }
    require_text("terminal_id", &context.terminal_id)?;

    let mut snapshot = PrintSnapshot {
        document,
        redacted_dto,
        template,
        tenant_id: context.tenant_id,
        organization_id: context.organization_id,
        actor_user_id: context.actor_user_id,
        terminal_id: context.terminal_id,
        prepared_at: context.prepared_at.to_offset(time::UtcOffset::UTC),
        command,
        canonical_sha256: String::new(),
    };
    snapshot.canonical_sha256 = snapshot_hash(&snapshot)?;
    Ok(PrintJob {
        id: new_id(),
        snapshot,
        status: PrintJobStatus::Prepared,
        attempts: Vec::new(),
        updated_at: context.prepared_at.to_offset(time::UtcOffset::UTC),
        version: 1,
    })
}

impl PrintJob {
    pub fn snapshot(&self) -> &PrintSnapshot {
        &self.snapshot
    }

    pub fn template(&self) -> &PrintTemplateRef {
        &self.snapshot.template
    }

    pub fn command(&self) -> &PrintCommand {
        &self.snapshot.command
    }

    pub fn attempts(&self) -> &[PrintAttempt] {
        &self.attempts
    }

    /// prepared → rendering，并追加一个从 1 开始、连续且唯一的尝试序号。
    pub fn begin_render(
        &mut self,
        printer: PrintPrinter,
        started_at: OffsetDateTime,
    ) -> Result<(), PrintError> {
        self.require_status(PrintJobStatus::Prepared, "begin_render")?;
        validate_printer(&printer)?;
        self.validate_for_write(started_at)?;
        let sequence = self.next_sequence()?;
        self.attempts.push(PrintAttempt {
            sequence,
            printer,
            status: PrintAttemptStatus::Rendering,
            started_at,
            finished_at: None,
            error: None,
            pages: None,
            output_sha256: None,
        });
        self.transition(PrintJobStatus::Rendering, started_at)
    }

    /// rendering → spooled。仅证明已提交打印后台，绝不证明物理打印成功。
    pub fn mark_spooled(
        &mut self,
        pages: u32,
        output_sha256: String,
        finished_at: OffsetDateTime,
    ) -> Result<(), PrintError> {
        self.require_status(PrintJobStatus::Rendering, "mark_spooled")?;
        validate_pages(pages)?;
        validate_sha256("output_sha256", &output_sha256)?;
        self.validate_for_write(finished_at)?;
        let attempt = self.current_attempt_mut()?;
        attempt.status = PrintAttemptStatus::Spooled;
        attempt.pages = Some(pages);
        attempt.output_sha256 = Some(output_sha256);
        attempt.finished_at = Some(finished_at);
        self.transition(PrintJobStatus::Spooled, finished_at)
    }

    /// rendering → failed；失败后允许 retry，取消后不允许。
    pub fn fail(
        &mut self,
        error: PrintFailure,
        finished_at: OffsetDateTime,
    ) -> Result<(), PrintError> {
        self.require_status(PrintJobStatus::Rendering, "fail")?;
        validate_failure(&error)?;
        self.validate_for_write(finished_at)?;
        let attempt = self.current_attempt_mut()?;
        attempt.status = PrintAttemptStatus::Failed;
        attempt.error = Some(error);
        attempt.finished_at = Some(finished_at);
        self.transition(PrintJobStatus::Failed, finished_at)
    }

    /// prepared/rendering/failed → cancelled。取消是终态，不能重试。
    pub fn cancel(&mut self, cancelled_at: OffsetDateTime) -> Result<(), PrintError> {
        if !matches!(
            self.status,
            PrintJobStatus::Prepared | PrintJobStatus::Rendering | PrintJobStatus::Failed
        ) {
            return Err(PrintError::InvalidTransition {
                from: self.status,
                action: "cancel",
            });
        }
        self.validate_for_write(cancelled_at)?;
        if self.status == PrintJobStatus::Rendering {
            let attempt = self.current_attempt_mut()?;
            attempt.status = PrintAttemptStatus::Cancelled;
            attempt.finished_at = Some(cancelled_at);
        }
        self.transition(PrintJobStatus::Cancelled, cancelled_at)
    }

    /// failed → rendering。只允许传设备信息，快照/模板/命令不变，只追加 attempt。
    pub fn retry(
        &mut self,
        printer: PrintPrinter,
        started_at: OffsetDateTime,
    ) -> Result<(), PrintError> {
        self.require_status(PrintJobStatus::Failed, "retry")?;
        validate_printer(&printer)?;
        self.validate_for_write(started_at)?;
        let sequence = self.next_sequence()?;
        self.attempts.push(PrintAttempt {
            sequence,
            printer,
            status: PrintAttemptStatus::Rendering,
            started_at,
            finished_at: None,
            error: None,
            pages: None,
            output_sha256: None,
        });
        self.transition(PrintJobStatus::Rendering, started_at)
    }

    fn require_status(
        &self,
        expected: PrintJobStatus,
        action: &'static str,
    ) -> Result<(), PrintError> {
        if self.status != expected {
            return Err(PrintError::InvalidTransition {
                from: self.status,
                action,
            });
        }
        Ok(())
    }

    fn validate_for_write(&self, at: OffsetDateTime) -> Result<(), PrintError> {
        self.snapshot.verify_hash()?;
        validate_attempt_sequences(&self.attempts)?;
        let last_time = self
            .attempts
            .last()
            .map_or(self.snapshot.prepared_at, |attempt| attempt.started_at);
        if at < last_time || at < self.updated_at {
            return Err(PrintError::NonMonotonicTime);
        }
        Ok(())
    }

    fn next_sequence(&self) -> Result<u32, PrintError> {
        self.attempts.last().map_or(Ok(1), |attempt| {
            attempt
                .sequence
                .checked_add(1)
                .ok_or_else(|| validation("attempt.sequence", "序号已耗尽"))
        })
    }

    fn current_attempt_mut(&mut self) -> Result<&mut PrintAttempt, PrintError> {
        self.attempts.last_mut().ok_or(PrintError::AttemptSequence {
            expected: 1,
            actual: 0,
        })
    }

    fn transition(&mut self, status: PrintJobStatus, at: OffsetDateTime) -> Result<(), PrintError> {
        let version = self
            .version
            .checked_add(1)
            .ok_or_else(|| validation("version", "版本已耗尽"))?;
        self.status = status;
        self.updated_at = at;
        self.version = version;
        Ok(())
    }
}

fn validate_document(document: &PrintDocumentRef) -> Result<(), PrintError> {
    if document.source_version <= 0 {
        return Err(validation("source_version", "必须大于 0"));
    }
    Ok(())
}

fn validate_template(template: &PrintTemplateRef) -> Result<(), PrintError> {
    if template.template_version <= 0 {
        return Err(validation("template_version", "必须大于 0"));
    }
    Ok(())
}

fn validate_command(command: &PrintCommand) -> Result<(), PrintError> {
    require_text("paper.name", &command.paper.name)?;
    if command.paper.width_mm == 0 || command.paper.height_mm == 0 {
        return Err(validation("paper", "宽度和高度必须大于 0"));
    }
    if command.copies == 0 {
        return Err(validation("copies", "必须大于 0"));
    }
    require_text("font_family", &command.font_family)?;
    validate_sha256("font_sha256", &command.font_sha256)?;
    if let Some(hash) = &command.logo_sha256 {
        validate_sha256("logo_sha256", hash)?;
    }
    Ok(())
}

fn validate_printer(printer: &PrintPrinter) -> Result<(), PrintError> {
    require_text("printer_id", &printer.printer_id)?;
    require_text("driver_name", &printer.driver_name)
}

fn validate_failure(error: &PrintFailure) -> Result<(), PrintError> {
    require_text("error.code", &error.code)?;
    require_text("error.message", &error.message)?;
    if let Some(pages) = error.pages {
        validate_pages(pages)?;
    }
    if let Some(hash) = &error.output_sha256 {
        validate_sha256("error.output_sha256", hash)?;
    }
    Ok(())
}

fn validate_pages(pages: u32) -> Result<(), PrintError> {
    if pages == 0 {
        return Err(validation("pages", "必须大于 0"));
    }
    Ok(())
}

fn validate_sha256(field: &'static str, hash: &str) -> Result<(), PrintError> {
    if hash.len() != 64
        || !hash
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(validation(field, "必须是 64 位小写十六进制 SHA256"));
    }
    Ok(())
}

fn require_text(field: &'static str, value: &str) -> Result<(), PrintError> {
    if value.trim().is_empty() || value.trim() != value || value.chars().any(char::is_control) {
        return Err(validation(field, "必须是无首尾空白且不含控制字符的文本"));
    }
    Ok(())
}

fn validate_attempt_sequences(attempts: &[PrintAttempt]) -> Result<(), PrintError> {
    for (index, attempt) in attempts.iter().enumerate() {
        let expected = u32::try_from(index + 1)
            .map_err(|_| validation("attempt.sequence", "尝试数量超出序号范围"))?;
        if attempt.sequence != expected {
            return Err(PrintError::AttemptSequence {
                expected,
                actual: attempt.sequence,
            });
        }
    }
    Ok(())
}

fn validation(field: &'static str, message: impl Into<String>) -> PrintError {
    PrintError::Validation {
        field,
        message: message.into(),
    }
}

fn snapshot_hash(snapshot: &PrintSnapshot) -> Result<String, PrintError> {
    let canonical = canonical_json(&snapshot.hash_input())?;
    Ok(hex::encode(Sha256::digest(canonical.as_bytes())))
}

/// 紧凑 JSON；对象键递归按 Unicode 字典序排列，数组顺序和标量语义保持不变。
fn canonical_json(value: &serde_json::Value) -> Result<String, PrintError> {
    fn sort_value(value: &serde_json::Value) -> serde_json::Value {
        match value {
            serde_json::Value::Object(object) => {
                let sorted: BTreeMap<_, _> = object.iter().collect();
                serde_json::Value::Object(
                    sorted
                        .into_iter()
                        .map(|(key, value)| (key.clone(), sort_value(value)))
                        .collect(),
                )
            }
            serde_json::Value::Array(array) => {
                serde_json::Value::Array(array.iter().map(sort_value).collect())
            }
            scalar => scalar.clone(),
        }
    }

    serde_json::to_string(&sort_value(value))
        .map_err(|error| PrintError::Canonicalization(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use time::{macros::datetime, Duration};

    const HASH_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn prepared_job() -> PrintJob {
        prepare(
            PrintDocumentRef {
                source_type: PrintSourceType::SalesOrder,
                source_id: new_id(),
                source_version: 3,
            },
            json!({"z": 1, "a": {"y": "缆", "x": true}}),
            PrintTemplateRef {
                template_id: new_id(),
                template_version: 7,
            },
            PrintCommand {
                paper: PrintPaper {
                    name: "A4".into(),
                    width_mm: 210,
                    height_mm: 297,
                },
                orientation: PrintOrientation::Portrait,
                margins: PrintMargins {
                    top_mm: 10,
                    right_mm: 10,
                    bottom_mm: 10,
                    left_mm: 10,
                },
                copies: 2,
                font_family: "Noto Sans CJK SC".into(),
                font_sha256: HASH_A.into(),
                logo_sha256: Some(HASH_A.into()),
            },
            PrintContext {
                tenant_id: new_id(),
                organization_id: new_id(),
                actor_user_id: new_id(),
                terminal_id: "terminal-01".into(),
                prepared_at: datetime!(2026-11-27 10:00 UTC),
            },
        )
        .unwrap()
    }

    fn printer(name: &str) -> PrintPrinter {
        PrintPrinter {
            printer_id: name.into(),
            driver_name: "native-driver".into(),
        }
    }

    fn failure() -> PrintFailure {
        PrintFailure {
            code: "SPOOL_REJECTED".into(),
            message: "打印后台拒绝任务".into(),
            pages: None,
            output_sha256: None,
        }
    }

    #[test]
    fn canonical_json_sorts_nested_keys_and_hashes_exact_input() {
        let left = json!({"z": 1, "a": {"y": "缆", "x": true}});
        let right: serde_json::Value =
            serde_json::from_str(r#"{"a":{"x":true,"y":"缆"},"z":1}"#).unwrap();
        let canonical = canonical_json(&left).unwrap();
        assert_eq!(canonical, r#"{"a":{"x":true,"y":"缆"},"z":1}"#);
        assert_eq!(canonical, canonical_json(&right).unwrap());

        let job = prepared_job();
        let input = job.snapshot.hash_input();
        assert_eq!(
            job.snapshot.canonical_sha256,
            hex::encode(Sha256::digest(canonical_json(&input).unwrap().as_bytes()))
        );
        job.snapshot.verify_hash().unwrap();
    }

    #[test]
    fn state_transitions_append_attempts_and_spooled_is_not_physical_success() {
        let mut job = prepared_job();
        let start = datetime!(2026-11-27 10:01 UTC);
        job.begin_render(printer("printer-a"), start).unwrap();
        assert_eq!(job.status, PrintJobStatus::Rendering);
        assert_eq!(job.attempts()[0].sequence, 1);
        assert_eq!(job.attempts()[0].status, PrintAttemptStatus::Rendering);

        let end = start + Duration::minutes(1);
        job.mark_spooled(2, HASH_A.into(), end).unwrap();
        assert_eq!(job.status, PrintJobStatus::Spooled);
        assert!(job.status.is_terminal());
        assert_eq!(job.attempts()[0].pages, Some(2));
        assert_eq!(job.attempts()[0].output_sha256.as_deref(), Some(HASH_A));
        assert!(job.begin_render(printer("printer-b"), end).is_err());
        assert!(job.fail(failure(), end).is_err());
        assert!(job.retry(printer("printer-b"), end).is_err());
    }

    #[test]
    fn failed_retry_reuses_frozen_snapshot_template_and_command() {
        let mut job = prepared_job();
        let snapshot = job.snapshot.clone();
        let command = job.command().clone();
        let template = job.template().clone();
        let start = datetime!(2026-11-27 10:01 UTC);
        job.begin_render(printer("printer-a"), start).unwrap();
        job.fail(failure(), start + Duration::seconds(1)).unwrap();
        let first_attempt = job.attempts()[0].clone();

        let retry_at = start + Duration::minutes(1);
        job.retry(printer("printer-b"), retry_at).unwrap();
        assert_eq!(job.status, PrintJobStatus::Rendering);
        assert_eq!(job.snapshot, snapshot);
        assert_eq!(job.command(), &command);
        assert_eq!(job.template(), &template);
        assert_eq!(job.attempts()[0], first_attempt);
        assert_eq!(job.attempts()[1].sequence, 2);
        assert_eq!(job.attempts()[1].printer.printer_id, "printer-b");
    }

    #[test]
    fn cancelled_is_terminal_for_prepared_rendering_and_failed_jobs() {
        for initial in [0, 1, 2] {
            let mut job = prepared_job();
            let start = datetime!(2026-11-27 10:01 UTC);
            if initial >= 1 {
                job.begin_render(printer("printer-a"), start).unwrap();
            }
            if initial == 2 {
                job.fail(failure(), start + Duration::seconds(1)).unwrap();
            }
            let snapshot = job.snapshot.clone();
            let at = start + Duration::minutes(1);
            job.cancel(at).unwrap();
            assert_eq!(job.status, PrintJobStatus::Cancelled);
            assert!(job.status.is_terminal());
            assert_eq!(job.snapshot, snapshot);
            assert!(job.retry(printer("printer-b"), at).is_err());
            assert!(job.begin_render(printer("printer-b"), at).is_err());
            assert!(job.cancel(at).is_err());
        }
    }

    #[test]
    fn duplicate_attempt_sequence_is_rejected_before_retry() {
        let mut job = prepared_job();
        let start = datetime!(2026-11-27 10:01 UTC);
        job.begin_render(printer("printer-a"), start).unwrap();
        job.fail(failure(), start + Duration::seconds(1)).unwrap();
        job.retry(printer("printer-b"), start + Duration::minutes(1))
            .unwrap();
        job.fail(failure(), start + Duration::minutes(2)).unwrap();
        job.attempts.push(job.attempts()[0].clone());

        assert_eq!(
            job.retry(printer("printer-c"), start + Duration::minutes(3)),
            Err(PrintError::AttemptSequence {
                expected: 3,
                actual: 1,
            })
        );
        assert_eq!(job.attempts().len(), 3);
        assert_eq!(job.status, PrintJobStatus::Failed);
    }

    #[test]
    fn tampered_snapshot_is_rejected_and_never_updated_by_retry() {
        let mut job = prepared_job();
        let start = datetime!(2026-11-27 10:01 UTC);
        job.begin_render(printer("printer-a"), start).unwrap();
        job.fail(failure(), start + Duration::seconds(1)).unwrap();
        job.snapshot.redacted_dto["z"] = json!(2);
        assert_eq!(
            job.retry(printer("printer-b"), start + Duration::minutes(1)),
            Err(PrintError::SnapshotHashMismatch)
        );
        assert_eq!(job.attempts().len(), 1);
    }

    #[test]
    fn unknown_fields_are_rejected_for_commands_snapshots_jobs_and_enums() {
        let job = prepared_job();
        let mut command = serde_json::to_value(job.command()).unwrap();
        command["unknown"] = json!(true);
        assert!(serde_json::from_value::<PrintCommand>(command).is_err());

        let mut snapshot = serde_json::to_value(job.snapshot()).unwrap();
        snapshot["unknown"] = json!(true);
        assert!(serde_json::from_value::<PrintSnapshot>(snapshot).is_err());

        let mut value = serde_json::to_value(&job).unwrap();
        value["unknown"] = json!(true);
        assert!(serde_json::from_value::<PrintJob>(value).is_err());
        assert!(serde_json::from_value::<PrintJobStatus>(json!("printed")).is_err());
    }

    #[test]
    fn first_release_source_codes_round_trip() {
        for (source, code) in [
            (PrintSourceType::SalesOrder, "sales_order"),
            (PrintSourceType::PurchaseOrder, "purchase_order"),
            (PrintSourceType::GoodsReceipt, "goods_receipt"),
            (PrintSourceType::SalesDelivery, "sales_delivery"),
            (PrintSourceType::TransferOrder, "transfer_order"),
            (PrintSourceType::Reel, "reel"),
            (PrintSourceType::StockCount, "stock_count"),
            (PrintSourceType::PartnerStatement, "partner_statement"),
        ] {
            assert_eq!(source.as_code(), code);
            assert_eq!(PrintSourceType::from_code(code), Some(source));
            assert_eq!(
                serde_json::to_value(source).unwrap(),
                serde_json::json!(code)
            );
        }
    }

    #[test]
    fn invalid_versions_hashes_copies_and_time_are_rejected_without_mutation() {
        let mut command = prepared_job().command().clone();
        command.copies = 0;
        let context = PrintContext {
            tenant_id: new_id(),
            organization_id: new_id(),
            actor_user_id: new_id(),
            terminal_id: "terminal-01".into(),
            prepared_at: datetime!(2026-11-27 10:00 UTC),
        };
        let mut document = PrintDocumentRef {
            source_type: PrintSourceType::Reel,
            source_id: new_id(),
            source_version: 0,
        };
        let template = PrintTemplateRef {
            template_id: new_id(),
            template_version: 1,
        };
        assert!(prepare(
            document.clone(),
            json!({}),
            template.clone(),
            command.clone(),
            context.clone()
        )
        .is_err());

        command.copies = 2;
        document.source_version = 1;
        assert!(prepare(
            document.clone(),
            json!({}),
            template.clone(),
            command.clone(),
            context.clone()
        )
        .is_ok());
        command.font_sha256 = "not-a-sha256".into();
        assert!(prepare(document, json!({}), template, command, context).is_err());

        let mut job = prepared_job();
        let before = job.clone();
        assert!(job
            .begin_render(printer("printer-a"), datetime!(2026-11-27 09:59 UTC))
            .is_err());
        assert_eq!(job, before);
    }
}
