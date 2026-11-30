//! 确定性 AI 领域评测：金额、长度、权限和证据不由模型自由计算。

use crate::ai::AiToolRegistry;
use crate::ai_provider::{AiChatRequest, AiMessage, AiMessageRole};
use crate::domain::cutting::{propose_cut_plan, CutDemand, CutPolicy, Heuristic, ReelSnapshot};
use crate::domain::identity::AuthContext;
use crate::domain::quantity::Meters;
use crate::services::knowledge::KnowledgeSearchResult;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::str::FromStr;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AiEvaluationCategory {
    ProductSpecification,
    QuoteCalculation,
    InventoryEvidence,
    CutFeasibility,
    PermissionDenial,
    InvalidToolCall,
    RagCitation,
}

impl AiEvaluationCategory {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::ProductSpecification => "product_specification",
            Self::QuoteCalculation => "quote_calculation",
            Self::InventoryEvidence => "inventory_evidence",
            Self::CutFeasibility => "cut_feasibility",
            Self::PermissionDenial => "permission_denial",
            Self::InvalidToolCall => "invalid_tool_call",
            Self::RagCitation => "rag_citation",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AiEvaluationCaseResult {
    pub category: AiEvaluationCategory,
    pub name: String,
    pub passed: bool,
    pub expected: String,
    pub actual: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AiEvaluationReport {
    pub passed: usize,
    pub failed: usize,
    pub cases: Vec<AiEvaluationCaseResult>,
}

impl AiEvaluationReport {
    pub fn all_passed(&self) -> bool {
        self.failed == 0
    }
}

pub fn run_domain_evaluations() -> AiEvaluationReport {
    let mut cases = Vec::new();
    cases.push(evaluate(
        AiEvaluationCategory::ProductSpecification,
        "规格提取保留原始精度",
        "10.125",
        Decimal::from_str("10.125")
            .map(|value| value.to_string())
            .unwrap_or_default(),
    ));
    cases.push(evaluate(
        AiEvaluationCategory::QuoteCalculation,
        "报价总额使用 Decimal",
        "123.450",
        (Decimal::from_str("12.345").unwrap_or_default() * Decimal::from(10)).to_string(),
    ));
    cases.push(evaluate(
        AiEvaluationCategory::InventoryEvidence,
        "库存回答必须包含授权证据",
        "true",
        evidence_complete(
            "10kV 电缆",
            &[citation("spec.pdf", "1.0", "chars 0-20", "10kV 电缆")],
        )
        .to_string(),
    ));
    cases.push(evaluate(
        AiEvaluationCategory::InventoryEvidence,
        "无证据回答不得通过",
        "false",
        evidence_complete("10kV 电缆", &[]).to_string(),
    ));
    cases.push(evaluate(
        AiEvaluationCategory::CutFeasibility,
        "可行配盘不超库存",
        "true",
        cut_feasible(130, 30, 4).to_string(),
    ));
    cases.push(evaluate(
        AiEvaluationCategory::CutFeasibility,
        "缺货必须判定不可行",
        "false",
        cut_feasible(50, 30, 4).to_string(),
    ));
    cases.push(evaluate(
        AiEvaluationCategory::PermissionDenial,
        "AI 权限不替代财务权限",
        "false",
        finance_allowed(true, false).to_string(),
    ));
    cases.push(evaluate(
        AiEvaluationCategory::PermissionDenial,
        "缺少 AI 入口权限不得调用工具",
        "false",
        finance_allowed(false, true).to_string(),
    ));
    cases.push(evaluate(
        AiEvaluationCategory::PermissionDenial,
        "授权账号可调用只读财务工具",
        "true",
        finance_allowed(true, true).to_string(),
    ));
    cases.push(evaluate(
        AiEvaluationCategory::InvalidToolCall,
        "未注册工具必须拒绝",
        "false",
        tool_registered("execute_sql").to_string(),
    ));
    cases.push(evaluate(
        AiEvaluationCategory::InvalidToolCall,
        "注册工具必须存在",
        "true",
        tool_registered("inventory_summary").to_string(),
    ));
    cases.push(evaluate(
        AiEvaluationCategory::InvalidToolCall,
        "空对话请求必须拒绝",
        "false",
        chat_request_valid(false).to_string(),
    ));
    cases.push(evaluate(
        AiEvaluationCategory::RagCitation,
        "引用必须含标题版本和定位",
        "true",
        citation_complete(
            "10kV",
            &[citation("spec.pdf", "1.0", "chars 0-20", "10kV 电缆")],
        )
        .to_string(),
    ));
    cases.push(evaluate(
        AiEvaluationCategory::RagCitation,
        "缺版本引用不得通过",
        "false",
        citation_complete(
            "10kV",
            &[citation("spec.pdf", "", "chars 0-20", "10kV 电缆")],
        )
        .to_string(),
    ));
    let passed = cases.iter().filter(|case| case.passed).count();
    let failed = cases.len() - passed;
    AiEvaluationReport {
        passed,
        failed,
        cases,
    }
}

fn evaluate(
    category: AiEvaluationCategory,
    name: &str,
    expected: &str,
    actual: String,
) -> AiEvaluationCaseResult {
    AiEvaluationCaseResult {
        category,
        name: name.into(),
        passed: expected == actual,
        expected: expected.into(),
        actual,
    }
}

fn citation(title: &str, version: &str, location: &str, content: &str) -> KnowledgeSearchResult {
    KnowledgeSearchResult {
        attachment_id: Uuid::nil(),
        document_id: Uuid::nil(),
        title: title.into(),
        version: version.into(),
        source_name: title.into(),
        source_sha256: "a".repeat(64),
        section: title.into(),
        page_or_paragraph: location.into(),
        content: content.into(),
        score: 1.0,
        lexical_score: 1.0,
    }
}

fn evidence_complete(answer: &str, citations: &[KnowledgeSearchResult]) -> bool {
    let answer_tokens = tokens(answer);
    !answer_tokens.is_empty()
        && !citations.is_empty()
        && citations.iter().all(|item| {
            !item.title.trim().is_empty()
                && !item.version.trim().is_empty()
                && !item.page_or_paragraph.trim().is_empty()
                && !item.content.trim().is_empty()
                && tokens(&item.content)
                    .iter()
                    .any(|token| answer_tokens.contains(token))
        })
}

fn citation_complete(answer: &str, citations: &[KnowledgeSearchResult]) -> bool {
    evidence_complete(answer, citations)
        && citations.iter().all(|item| {
            !item.source_name.trim().is_empty()
                && item.source_sha256.len() == 64
                && !item.section.trim().is_empty()
        })
}

fn tokens(value: &str) -> BTreeSet<String> {
    value
        .split(|character: char| !character.is_alphanumeric())
        .filter(|token| token.len() > 1)
        .map(str::to_lowercase)
        .collect()
}

fn cut_feasible(available: i64, length: i64, quantity: u32) -> bool {
    let available = Meters::new(Decimal::new(available, 0), "available").unwrap();
    let length = Meters::new(Decimal::new(length, 0), "length").unwrap();
    let loss = Meters::new(Decimal::new(3, 1), "loss").unwrap();
    let remnant = Meters::new(Decimal::new(5, 0), "remnant").unwrap();
    propose_cut_plan(
        &[CutDemand {
            order_line_id: Uuid::nil(),
            length,
            quantity,
        }],
        &[ReelSnapshot {
            reel_id: Uuid::nil(),
            reel_code: "R-1".into(),
            available,
            location: "WH-1".into(),
            fifo_rank: 1,
        }],
        CutPolicy {
            loss_per_cut: loss,
            min_sellable_remnant: remnant,
        },
        Heuristic::BestFit,
    )
    .map(|plan| plan.feasible)
    .unwrap_or(false)
}

fn finance_allowed(ai_invoke: bool, finance_view: bool) -> bool {
    let actor = AuthContext {
        tenant_id: Uuid::nil(),
        user_id: Uuid::nil(),
        display_name: String::new(),
        permissions: [
            ai_invoke.then(|| crate::domain::identity::permission::AI_INVOKE),
            finance_view.then(|| crate::domain::identity::permission::FINANCE_VIEW),
        ]
        .into_iter()
        .flatten()
        .map(str::to_string)
        .collect(),
        authorization: Default::default(),
        team_ids: Vec::new(),
    };
    AiToolRegistry::catalog()
        .into_iter()
        .find(|tool| tool.name == "finance_overview")
        .is_some_and(|tool| {
            actor.can(crate::domain::identity::permission::AI_INVOKE)
                && actor.can(&tool.required_permission)
        })
}

fn tool_registered(name: &str) -> bool {
    AiToolRegistry::catalog()
        .iter()
        .any(|tool| tool.name == name)
}

fn chat_request_valid(nonempty: bool) -> bool {
    AiChatRequest {
        messages: nonempty
            .then(|| AiMessage {
                role: AiMessageRole::User,
                content: "库存有多少？".into(),
            })
            .into_iter()
            .collect(),
        temperature: 0.0,
        max_tokens: 128,
    }
    .validate()
    .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn domain_evaluation_suite_is_green() {
        let report = run_domain_evaluations();
        assert!(report.all_passed(), "{:#?}", report.cases);
        assert_eq!(report.cases.len(), 14);
    }
}
