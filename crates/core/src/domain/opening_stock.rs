use crate::domain::ids::{
    new_id, DocumentId, OrganizationId, ReelId, SkuId, TenantId, UserId, WarehouseId,
};
use crate::domain::location::WarehouseLocationId;
use crate::domain::quantity::Money;
use crate::domain::reel::QualityStatus;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpeningStockStatus {
    Draft,
    Approved,
    Posted,
    Cancelled,
}

impl OpeningStockStatus {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Approved => "approved",
            Self::Posted => "posted",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "draft" => Some(Self::Draft),
            "approved" => Some(Self::Approved),
            "posted" => Some(Self::Posted),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpeningStockLineStatus {
    Valid,
    Invalid,
}

impl OpeningStockLineStatus {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::Valid => "valid",
            Self::Invalid => "invalid",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "valid" => Some(Self::Valid),
            "invalid" => Some(Self::Invalid),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpeningStockLineError {
    pub row_no: usize,
    pub column: String,
    pub code: String,
    pub message: String,
    pub suggestion: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpeningStockLine {
    pub batch_id: DocumentId,
    pub row_no: usize,
    pub sku_id: Option<SkuId>,
    pub warehouse_id: Option<WarehouseId>,
    pub location_id: Option<WarehouseLocationId>,
    pub reel_id: Option<ReelId>,
    pub reel_code: Option<String>,
    pub lot_code: Option<String>,
    pub quantity: Decimal,
    pub cost_value: Money,
    pub quality_status: QualityStatus,
    pub status: OpeningStockLineStatus,
    pub errors: Vec<OpeningStockLineError>,
}

impl OpeningStockLine {
    pub fn validate(&mut self) -> Result<(), crate::AppError> {
        self.errors.clear();
        if self.quantity <= Decimal::ZERO {
            line_error(
                self,
                "quantity",
                "NOT_POSITIVE",
                "数量或长度必须大于 0",
                "填写大于 0 的数量或长度",
            );
        }
        if self.quantity.normalize().scale() > 6 {
            line_error(
                self,
                "quantity",
                "PRECISION_EXCEEDED",
                "数量或长度最多保留 6 位小数",
                "减少小数位数",
            );
        }
        if self.cost_value.value() < Decimal::ZERO {
            line_error(
                self,
                "cost",
                "NEGATIVE",
                "成本不能为负数",
                "填写大于或等于 0 的成本",
            );
        }
        if self
            .reel_code
            .as_deref()
            .is_some_and(|code| code.trim().is_empty())
        {
            line_error(
                self,
                "reel_code",
                "REQUIRED",
                "盘号不能为空白",
                "填写盘号或留空",
            );
        }
        self.status = if self.errors.is_empty() {
            OpeningStockLineStatus::Valid
        } else {
            OpeningStockLineStatus::Invalid
        };
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpeningStockBatch {
    pub id: DocumentId,
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub file_name: String,
    pub file_sha256: String,
    pub idempotency_key: String,
    pub status: OpeningStockStatus,
    pub reason: String,
    pub created_by: UserId,
    pub approved_by: Option<UserId>,
    pub version: i64,
    pub total_rows: usize,
    pub valid_rows: usize,
    pub invalid_rows: usize,
    pub total_reels: usize,
    pub total_length: Decimal,
    pub total_quantity: Decimal,
    pub total_cost: Money,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
    pub posted_at: Option<OffsetDateTime>,
}

impl OpeningStockBatch {
    pub fn draft(
        tenant_id: TenantId,
        organization_id: OrganizationId,
        created_by: UserId,
        file_name: String,
        file_sha256: String,
        idempotency_key: String,
        reason: String,
    ) -> Result<Self, crate::AppError> {
        let reason = reason.trim();
        if reason.is_empty() || reason.chars().count() > 500 {
            return Err(crate::AppError::Validation(
                "期初建账原因需为 1–500 个字符".into(),
            ));
        }
        if file_sha256.len() != 64 || !file_sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(crate::AppError::Validation("期初文件哈希无效".into()));
        }
        if idempotency_key.trim().is_empty() || idempotency_key.chars().count() > 200 {
            return Err(crate::AppError::Validation(
                "期初导入幂等键需为 1–200 个字符".into(),
            ));
        }
        let now = OffsetDateTime::now_utc();
        Ok(Self {
            id: new_id(),
            tenant_id,
            organization_id,
            file_name,
            file_sha256: file_sha256.to_ascii_lowercase(),
            idempotency_key,
            status: OpeningStockStatus::Draft,
            reason: reason.to_string(),
            created_by,
            approved_by: None,
            version: 1,
            total_rows: 0,
            valid_rows: 0,
            invalid_rows: 0,
            total_reels: 0,
            total_length: Decimal::ZERO,
            total_quantity: Decimal::ZERO,
            total_cost: Money::ZERO,
            created_at: now,
            updated_at: now,
            posted_at: None,
        })
    }

    pub fn recount(&mut self, lines: &[OpeningStockLine]) {
        self.total_rows = lines.len();
        self.valid_rows = 0;
        self.invalid_rows = 0;
        self.total_reels = 0;
        self.total_length = Decimal::ZERO;
        self.total_quantity = Decimal::ZERO;
        self.total_cost = Money::ZERO;
        for line in lines {
            match line.status {
                OpeningStockLineStatus::Valid => {
                    self.valid_rows += 1;
                    self.total_quantity += line.quantity;
                    self.total_cost = self.total_cost + line.cost_value;
                    if line.reel_code.is_some() {
                        self.total_reels += 1;
                        self.total_length += line.quantity;
                    }
                }
                OpeningStockLineStatus::Invalid => self.invalid_rows += 1,
            }
        }
        self.version += 1;
        self.updated_at = OffsetDateTime::now_utc();
    }

    pub fn approve(&mut self, actor: UserId) -> Result<(), crate::AppError> {
        if self.status != OpeningStockStatus::Draft {
            return Err(crate::AppError::Conflict("只有草稿期初单可以审批".into()));
        }
        if self.created_by == actor {
            return Err(crate::AppError::Forbidden(
                "期初单录入人与审批人不得为同一用户".into(),
            ));
        }
        if self.valid_rows == 0 || self.invalid_rows != 0 {
            return Err(crate::AppError::Validation(
                "期初单存在错误行，不能审批".into(),
            ));
        }
        self.status = OpeningStockStatus::Approved;
        self.approved_by = Some(actor);
        self.version += 1;
        self.updated_at = OffsetDateTime::now_utc();
        Ok(())
    }

    pub fn post(&mut self, actor: UserId) -> Result<(), crate::AppError> {
        if self.status != OpeningStockStatus::Approved {
            return Err(crate::AppError::Conflict("只有已审批期初单可以过账".into()));
        }
        if self.approved_by != Some(actor) {
            return Err(crate::AppError::Forbidden("期初单必须由审批人过账".into()));
        }
        self.status = OpeningStockStatus::Posted;
        self.posted_at = Some(OffsetDateTime::now_utc());
        self.version += 1;
        self.updated_at = OffsetDateTime::now_utc();
        Ok(())
    }

    pub fn cancel(&mut self) -> Result<(), crate::AppError> {
        if self.status != OpeningStockStatus::Draft {
            return Err(crate::AppError::Conflict("只有草稿期初单可以取消".into()));
        }
        self.status = OpeningStockStatus::Cancelled;
        self.version += 1;
        self.updated_at = OffsetDateTime::now_utc();
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpeningStockReportLine {
    pub sku_id: SkuId,
    pub warehouse_id: WarehouseId,
    pub reel_count: usize,
    pub quantity: Decimal,
    pub cost_value: Money,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpeningStockReport {
    pub batch_id: DocumentId,
    pub posted_at: Option<OffsetDateTime>,
    pub sku_count: usize,
    pub warehouse_count: usize,
    pub reel_count: usize,
    pub total_length: Decimal,
    pub total_quantity: Decimal,
    pub total_cost: Money,
    pub lines: Vec<OpeningStockReportLine>,
}

impl OpeningStockReport {
    pub fn from_lines(batch: &OpeningStockBatch, lines: &[OpeningStockLine]) -> Self {
        let mut balances: std::collections::BTreeMap<(SkuId, WarehouseId), OpeningStockReportLine> =
            std::collections::BTreeMap::new();
        for line in lines
            .iter()
            .filter(|line| line.status == OpeningStockLineStatus::Valid)
        {
            let (Some(sku_id), Some(warehouse_id)) = (line.sku_id, line.warehouse_id) else {
                continue;
            };
            let balance =
                balances
                    .entry((sku_id, warehouse_id))
                    .or_insert_with(|| OpeningStockReportLine {
                        sku_id,
                        warehouse_id,
                        reel_count: 0,
                        quantity: Decimal::ZERO,
                        cost_value: Money::ZERO,
                    });
            balance.quantity += line.quantity;
            balance.cost_value = balance.cost_value + line.cost_value;
            if line.reel_code.is_some() {
                balance.reel_count += 1;
            }
        }
        Self {
            batch_id: batch.id,
            posted_at: batch.posted_at,
            sku_count: balances
                .keys()
                .map(|(sku, _)| *sku)
                .collect::<std::collections::BTreeSet<_>>()
                .len(),
            warehouse_count: balances
                .keys()
                .map(|(_, warehouse)| *warehouse)
                .collect::<std::collections::BTreeSet<_>>()
                .len(),
            reel_count: batch.total_reels,
            total_length: batch.total_length,
            total_quantity: batch.total_quantity,
            total_cost: batch.total_cost,
            lines: balances.into_values().collect(),
        }
    }
}

fn line_error(
    line: &mut OpeningStockLine,
    column: &str,
    code: &str,
    message: &str,
    suggestion: &str,
) {
    line.errors.push(OpeningStockLineError {
        row_no: line.row_no,
        column: column.into(),
        code: code.into(),
        message: message.into(),
        suggestion: suggestion.into(),
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn batch() -> OpeningStockBatch {
        OpeningStockBatch::draft(
            new_id(),
            new_id(),
            new_id(),
            "opening.csv".into(),
            "a".repeat(64),
            "opening-1".into(),
            "系统上线期初建账".into(),
        )
        .unwrap()
    }

    #[test]
    fn approval_requires_separate_user_and_valid_lines() {
        let mut draft = batch();
        let mut line = OpeningStockLine {
            batch_id: draft.id,
            row_no: 2,
            sku_id: Some(new_id()),
            warehouse_id: Some(new_id()),
            location_id: None,
            reel_id: None,
            reel_code: Some("OPEN-001".into()),
            lot_code: None,
            quantity: Decimal::from(100),
            cost_value: Money::rounded(Decimal::from(12_345)),
            quality_status: QualityStatus::Released,
            status: OpeningStockLineStatus::Valid,
            errors: Vec::new(),
        };
        line.validate().unwrap();
        draft.recount(std::slice::from_ref(&line));
        let creator = draft.created_by;
        assert!(draft.approve(creator).is_err());
        let approver = new_id();
        draft.approve(approver).unwrap();
        assert!(draft.post(new_id()).is_err());
        draft.post(approver).unwrap();
        assert_eq!(draft.status, OpeningStockStatus::Posted);
        assert!(draft.cancel().is_err());
    }

    #[test]
    fn invalid_lines_block_approval() {
        let mut draft = batch();
        let mut line = OpeningStockLine {
            batch_id: draft.id,
            row_no: 2,
            sku_id: Some(new_id()),
            warehouse_id: Some(new_id()),
            location_id: None,
            reel_id: None,
            reel_code: None,
            lot_code: None,
            quantity: Decimal::ZERO,
            cost_value: Money::ZERO,
            quality_status: QualityStatus::Pending,
            status: OpeningStockLineStatus::Valid,
            errors: Vec::new(),
        };
        line.validate().unwrap();
        draft.recount(std::slice::from_ref(&line));
        assert!(draft.approve(new_id()).is_err());
    }
}
