//! 盘号质量检查与处置（规格 3.8、3.11）。
//!
//! 提交检查与审批处置是两个独立动作。检查记录保留提交人、审批人、原因、
//! 时间和版本；只有待审批记录能被审批，终态记录不能再变更。

use crate::domain::ids::{new_id, OrganizationId, ReelId, TenantId, UserId};
use crate::domain::DomainError;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

/// 质量检查/处置状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QualityInspectionStatus {
    PendingApproval,
    Released,
    Scrapped,
    Rejected,
}

impl QualityInspectionStatus {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::PendingApproval => "pending_approval",
            Self::Released => "released",
            Self::Scrapped => "scrapped",
            Self::Rejected => "rejected",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "pending_approval" => Some(Self::PendingApproval),
            "released" => Some(Self::Released),
            "scrapped" => Some(Self::Scrapped),
            "rejected" => Some(Self::Rejected),
            _ => None,
        }
    }

    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::PendingApproval)
    }
}

/// 审批处置结论。拒绝只改变质量状态，不冲减库存；报废会结清长度和成本。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QualityDecision {
    Release,
    Scrap,
    Reject,
}

impl QualityDecision {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::Release => "release",
            Self::Scrap => "scrap",
            Self::Reject => "reject",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "release" => Some(Self::Release),
            "scrap" => Some(Self::Scrap),
            "reject" => Some(Self::Reject),
            _ => None,
        }
    }
}

/// 报废后的实物处理方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScrapDisposition {
    CutAndDestroyed,
    ReturnedToSupplier,
    Recycled,
    Other,
}

impl ScrapDisposition {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::CutAndDestroyed => "cut_and_destroyed",
            Self::ReturnedToSupplier => "returned_to_supplier",
            Self::Recycled => "recycled",
            Self::Other => "other",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "cut_and_destroyed" => Some(Self::CutAndDestroyed),
            "returned_to_supplier" => Some(Self::ReturnedToSupplier),
            "recycled" => Some(Self::Recycled),
            "other" => Some(Self::Other),
            _ => None,
        }
    }
}

/// 一盘电缆的一次质量检查。驳回后可重新提交，形成新的检查记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QualityInspection {
    pub id: crate::domain::ids::DocumentId,
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub reel_id: ReelId,
    pub status: QualityInspectionStatus,
    /// 提交检查/申请处置的原因。
    pub reason: String,
    pub submitted_by: UserId,
    #[serde(with = "time::serde::rfc3339")]
    pub submitted_at: OffsetDateTime,
    /// 审批结论原因；待审批时为空。
    pub decision_reason: Option<String>,
    /// 报废审批必须记录实物处理方式；其他结论为空。
    pub scrap_disposition: Option<ScrapDisposition>,
    pub approved_by: Option<UserId>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub decided_at: Option<OffsetDateTime>,
    pub version: i64,
}

impl QualityInspection {
    pub fn submit(
        tenant_id: TenantId,
        organization_id: OrganizationId,
        reel_id: ReelId,
        reason: String,
        submitted_by: UserId,
        submitted_at: OffsetDateTime,
    ) -> Result<Self, DomainError> {
        let reason = require_reason(reason)?;
        Ok(Self {
            id: new_id(),
            tenant_id,
            organization_id,
            reel_id,
            status: QualityInspectionStatus::PendingApproval,
            reason,
            submitted_by,
            submitted_at,
            decision_reason: None,
            scrap_disposition: None,
            approved_by: None,
            decided_at: None,
            version: 1,
        })
    }

    /// 落审批章。提交人不能审批自己的检查，审批原因不能为空。
    pub fn decide(
        &mut self,
        decision: QualityDecision,
        approved_by: UserId,
        reason: String,
        scrap_disposition: Option<ScrapDisposition>,
        decided_at: OffsetDateTime,
    ) -> Result<(), DomainError> {
        if self.status != QualityInspectionStatus::PendingApproval {
            return Err(DomainError::ReelNotUsable {
                reel_code: self.reel_id.to_string(),
                status: self.status.as_code().into(),
            });
        }
        if approved_by == self.submitted_by {
            return Err(DomainError::ReelNotUsable {
                reel_code: self.reel_id.to_string(),
                status: "self_approval_forbidden".into(),
            });
        }
        // 先验证审批证据，再改变终态；失败调用不能留下“已审批但无原因”的内存对象。
        let reason = require_reason(reason)?;
        match (decision, scrap_disposition) {
            (QualityDecision::Scrap, None) => {
                return Err(DomainError::NotPositive {
                    field: "scrap_disposition",
                });
            }
            (QualityDecision::Scrap, Some(_))
            | (QualityDecision::Release | QualityDecision::Reject, None) => {}
            (QualityDecision::Release | QualityDecision::Reject, Some(_)) => {
                return Err(DomainError::NotPositive {
                    field: "scrap_disposition",
                });
            }
        }
        self.status = match decision {
            QualityDecision::Release => QualityInspectionStatus::Released,
            QualityDecision::Scrap => QualityInspectionStatus::Scrapped,
            QualityDecision::Reject => QualityInspectionStatus::Rejected,
        };
        self.decision_reason = Some(reason);
        self.scrap_disposition = scrap_disposition;
        self.approved_by = Some(approved_by);
        self.decided_at = Some(decided_at);
        self.version += 1;
        Ok(())
    }
}

fn require_reason(reason: String) -> Result<String, DomainError> {
    let reason = reason.trim().to_string();
    if reason.is_empty() {
        return Err(DomainError::NotPositive { field: "reason" });
    }
    Ok(reason)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn submission_and_approval_keep_separate_actors_and_terminal_state() {
        let submitter = new_id();
        let approver = new_id();
        let now = OffsetDateTime::now_utc();
        let mut inspection = QualityInspection::submit(
            new_id(),
            new_id(),
            new_id(),
            " 来料外观检查 ".into(),
            submitter,
            now,
        )
        .unwrap();
        assert_eq!(inspection.reason, "来料外观检查");
        assert!(inspection
            .decide(
                QualityDecision::Release,
                submitter,
                "合格".into(),
                None,
                now
            )
            .is_err());
        inspection
            .decide(
                QualityDecision::Release,
                approver,
                " 合格 ".into(),
                None,
                now,
            )
            .unwrap();
        assert_eq!(inspection.status, QualityInspectionStatus::Released);
        assert_eq!(inspection.version, 2);
        assert_eq!(inspection.approved_by, Some(approver));
        assert_eq!(inspection.decision_reason.as_deref(), Some("合格"));
        let serialized = serde_json::to_value(&inspection).unwrap();
        assert!(serialized["decided_at"].is_string());
        assert!(inspection
            .decide(
                QualityDecision::Scrap,
                approver,
                "报废".into(),
                Some(ScrapDisposition::CutAndDestroyed),
                now,
            )
            .is_err());
    }

    #[test]
    fn scrap_requires_physical_disposition_without_mutating_inspection() {
        let submitter = new_id();
        let approver = new_id();
        let now = OffsetDateTime::now_utc();
        let mut inspection = QualityInspection::submit(
            new_id(),
            new_id(),
            new_id(),
            "待复核".into(),
            submitter,
            now,
        )
        .unwrap();
        let before = inspection.clone();

        assert!(inspection
            .decide(QualityDecision::Scrap, approver, "报废".into(), None, now)
            .is_err());
        assert_eq!(inspection, before);
        assert!(inspection
            .decide(
                QualityDecision::Release,
                approver,
                "放行".into(),
                Some(ScrapDisposition::Recycled),
                now,
            )
            .is_err());
        assert_eq!(inspection, before);
        inspection
            .decide(
                QualityDecision::Scrap,
                approver,
                "报废".into(),
                Some(ScrapDisposition::CutAndDestroyed),
                now,
            )
            .unwrap();
        assert_eq!(
            inspection.scrap_disposition,
            Some(ScrapDisposition::CutAndDestroyed)
        );
    }

    #[test]
    fn invalid_decision_reason_does_not_mutate_pending_inspection() {
        let submitter = new_id();
        let approver = new_id();
        let now = OffsetDateTime::now_utc();
        let mut inspection = QualityInspection::submit(
            new_id(),
            new_id(),
            new_id(),
            "待复核".into(),
            submitter,
            now,
        )
        .unwrap();
        let before = inspection.clone();

        assert!(inspection
            .decide(
                QualityDecision::Scrap,
                approver,
                "   ".into(),
                Some(ScrapDisposition::Recycled),
                now,
            )
            .is_err());
        assert_eq!(inspection, before);
    }
}
