//! AI Typed Tool Registry（规格 28.1、28.2）。
//!
//! AI 只能调用这里注册的工具；每个工具有明确的参数 schema、所需权限和结果格式。
//! 工具执行走业务服务（不是任意 SQL），每次调用写审计（28.4）。
//! AI 生成的方案都是“草稿/建议”，过账必须由人工确认（规格 0.1 第 8 条）。

use crate::domain::cutting::{propose_cut_plan, CutDemand, CutPolicy, Heuristic, ReelSnapshot};
use crate::domain::identity::AuthContext;
use crate::domain::ids::{OrganizationId, TenantId};
use crate::domain::reel::{CableReel, QualityStatus};
use crate::repository::{AuditEvent, Database};
use crate::AppError;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::str::FromStr;
use std::sync::Arc;

/// 一个工具的元数据（给 LLM / 客户端看的 schema）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiTool {
    pub name: String,
    pub description: String,
    /// JSON Schema 形式的参数说明。
    pub parameters: serde_json::Value,
    /// 调用需要的权限点。
    pub required_permission: String,
    /// 是否只读（只读工具不需要人工确认；草稿工具返回建议）。
    pub read_only: bool,
}

#[derive(Clone)]
pub struct AiToolRegistry {
    db: Arc<dyn Database>,
}

/// 工具调用结果。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiToolResult {
    pub tool: String,
    pub summary: String,
    pub data: serde_json::Value,
}

impl AiToolRegistry {
    pub fn new(db: Arc<dyn Database>) -> AiToolRegistry {
        AiToolRegistry { db }
    }

    /// 工具目录（28.2 首批：库存问答、盘号查询、订单查询、财务问答、配盘建议草稿）。
    pub fn catalog() -> Vec<AiTool> {
        vec![
            AiTool {
                name: "inventory_summary".into(),
                description: "按商品汇总当前库存：盘数、剩余长度、成本。".into(),
                parameters: serde_json::json!({ "type": "object", "properties": {} }),
                required_permission: crate::domain::identity::permission::INVENTORY_VIEW.into(),
                read_only: true,
            },
            AiTool {
                name: "reel_lookup".into(),
                description: "按盘号（支持前缀模糊）查询一盘的长度、状态、可用长度。".into(),
                parameters: serde_json::json!({ "type": "object", "properties": { "reel_code_prefix": { "type": "string" } }, "required": ["reel_code_prefix"] }),
                required_permission: crate::domain::identity::permission::INVENTORY_VIEW.into(),
                read_only: true,
            },
            AiTool {
                name: "orders_overview".into(),
                description: "采购 / 销售订单状态汇总（各状态张数）。".into(),
                parameters: serde_json::json!({ "type": "object", "properties": {} }),
                required_permission: crate::domain::identity::permission::INVENTORY_VIEW.into(),
                read_only: true,
            },
            AiTool {
                name: "finance_overview".into(),
                description: "应收应付汇总：未收、未付金额。".into(),
                parameters: serde_json::json!({ "type": "object", "properties": {} }),
                required_permission: crate::domain::identity::permission::FINANCE_VIEW.into(),
                read_only: true,
            },
            AiTool {
                name: "cut_plan_draft".into(),
                description: "切割配盘建议（草稿）：给定需求和参数，返回方案供人工确认，不扣库存。"
                    .into(),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "length_m": { "type": "string", "description": "每根长度（米）" },
                        "quantity": { "type": "integer", "description": "根数" },
                        "loss_per_cut_m": { "type": "string" },
                        "min_sellable_remnant_m": { "type": "string" },
                        "heuristic": { "type": "string", "enum": ["best_fit", "first_fit"] }
                    },
                    "required": ["length_m", "quantity"]
                }),
                required_permission: crate::domain::identity::permission::INVENTORY_VIEW.into(),
                read_only: true,
            },
        ]
    }

    /// 执行工具。`permission_check` 由调用方（server）传入：先检查权限再执行。
    pub async fn invoke(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        actor: &AuthContext,
        tool_name: &str,
        params: &serde_json::Value,
    ) -> Result<AiToolResult, AppError> {
        let result = self
            .invoke_authorized(tenant_id, organization_id, actor, tool_name, params)
            .await;
        self.audit_invocation(tenant_id, actor, tool_name, &result)
            .await?;
        result
    }

    async fn invoke_authorized(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        actor: &AuthContext,
        tool_name: &str,
        params: &serde_json::Value,
    ) -> Result<AiToolResult, AppError> {
        let catalog = Self::catalog();
        let tool = catalog
            .iter()
            .find(|t| t.name == tool_name)
            .ok_or_else(|| AppError::NotFound(format!("AI 工具 {tool_name}")))?;
        if !actor.can(&tool.required_permission) {
            return Err(AppError::Forbidden(tool.required_permission.clone()));
        }

        match tool_name {
            "inventory_summary" => {
                self.inventory_summary(tenant_id, organization_id, actor)
                    .await
            }
            "reel_lookup" => {
                let prefix = params
                    .get("reel_code_prefix")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| AppError::Validation("缺少 reel_code_prefix".into()))?;
                self.reel_lookup(tenant_id, organization_id, actor, prefix)
                    .await
            }
            "orders_overview" => {
                self.orders_overview(tenant_id, organization_id, actor)
                    .await
            }
            "finance_overview" => {
                self.finance_overview(tenant_id, organization_id, actor)
                    .await
            }
            "cut_plan_draft" => {
                self.cut_plan_draft(tenant_id, organization_id, actor, params)
                    .await
            }
            other => Err(AppError::NotFound(format!("AI 工具 {other}"))),
        }
    }

    async fn audit_invocation(
        &self,
        tenant_id: TenantId,
        actor: &AuthContext,
        tool_name: &str,
        result: &Result<AiToolResult, AppError>,
    ) -> Result<(), AppError> {
        let mut tx = self.db.begin().await?;
        tx.append_audit(&AuditEvent {
            id: uuid::Uuid::now_v7(),
            tenant_id,
            actor_user_id: Some(actor.user_id),
            action: "ai.tool.invoked".into(),
            target_type: "ai_tool".into(),
            target_id: uuid::Uuid::now_v7(),
            detail: serde_json::json!({
                "tool": tool_name,
                "success": result.is_ok(),
                "summary": result.as_ref().ok().map(|value| &value.summary),
            }),
            occurred_at: time::OffsetDateTime::now_utc(),
        })
        .await?;
        tx.commit().await
    }

    async fn authorized_reels(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        actor: &AuthContext,
    ) -> Result<Vec<CableReel>, AppError> {
        let warehouses = self.db.list_warehouses(tenant_id).await?;
        Ok(self
            .db
            .list_reels(tenant_id)
            .await?
            .into_iter()
            .filter(|reel| {
                warehouses
                    .iter()
                    .find(|warehouse| warehouse.id == reel.warehouse_id)
                    .is_some_and(|warehouse| {
                        warehouse.organization_id == organization_id
                            && actor.allows_object(
                                "reel",
                                warehouse.organization_id,
                                Some(reel.warehouse_id),
                                None,
                                &[],
                                reel.id,
                            )
                    })
            })
            .collect())
    }

    async fn inventory_summary(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        actor: &AuthContext,
    ) -> Result<AiToolResult, AppError> {
        let reels = self
            .authorized_reels(tenant_id, organization_id, actor)
            .await?;
        let include_cost = actor.allows_field("inventory.cost");
        let mut by_sku: std::collections::BTreeMap<String, (usize, Decimal, Decimal)> =
            std::collections::BTreeMap::new();
        for reel in &reels {
            let entry = by_sku.entry(reel.sku_id.to_string()).or_default();
            entry.0 += 1;
            entry.1 += reel.remaining_length.value();
            entry.2 += reel.remaining_cost_value.value();
        }
        let data = serde_json::json!(by_sku
            .iter()
            .map(|(sku, (count, length, cost))| {
                let mut row = serde_json::json!({
                    "sku_id": sku, "reels": count, "total_length_m": length.to_string(),
                });
                if include_cost {
                    row["total_cost"] = serde_json::json!(cost.to_string());
                }
                row
            })
            .collect::<Vec<_>>());
        Ok(AiToolResult {
            tool: "inventory_summary".into(),
            summary: format!("共 {} 盘在授权范围", reels.len()),
            data,
        })
    }

    async fn reel_lookup(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        actor: &AuthContext,
        prefix: &str,
    ) -> Result<AiToolResult, AppError> {
        let reels = self
            .authorized_reels(tenant_id, organization_id, actor)
            .await?;
        let mut matches: Vec<_> = reels
            .iter()
            .filter(|r| r.reel_code.starts_with(prefix))
            .take(100)
            .map(|r| {
                serde_json::json!({
                    "reel_code": r.reel_code,
                    "remaining_m": r.remaining_length.to_string(),
                    "available_m": r.available_length().to_string(),
                    "status": r.status.as_code(),
                    "quality": r.quality_status.as_code(),
                })
            })
            .collect();
        matches.sort_by(|left, right| left["reel_code"].as_str().cmp(&right["reel_code"].as_str()));
        Ok(AiToolResult {
            tool: "reel_lookup".into(),
            summary: format!("匹配 {} 盘（最多返回 100 盘）", matches.len()),
            data: serde_json::json!(matches),
        })
    }

    async fn orders_overview(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        actor: &AuthContext,
    ) -> Result<AiToolResult, AppError> {
        let purchase_orders = self
            .db
            .list_purchase_orders(tenant_id)
            .await?
            .into_iter()
            .filter(|(order, _)| {
                order.organization_id == organization_id
                    && actor.allows_object(
                        "purchase_order",
                        organization_id,
                        Some(order.warehouse_id),
                        None,
                        &[],
                        order.id,
                    )
            })
            .collect::<Vec<_>>();
        let sales_orders = self
            .db
            .list_sales_orders(tenant_id)
            .await?
            .into_iter()
            .filter(|(order, _)| {
                order.organization_id == organization_id
                    && actor.allows_object(
                        "sales_order",
                        organization_id,
                        Some(order.warehouse_id),
                        None,
                        &[],
                        order.id,
                    )
            })
            .collect::<Vec<_>>();
        let count_by_status = |orders: &[String]| -> serde_json::Value {
            let mut map = std::collections::BTreeMap::new();
            for status in orders {
                *map.entry(status.clone()).or_insert(0usize) += 1;
            }
            serde_json::json!(map)
        };
        let data = serde_json::json!({
            "purchase": count_by_status(&purchase_orders.iter().map(|(o, _)| o.status.as_code().to_string()).collect::<Vec<_>>()),
            "sales": count_by_status(&sales_orders.iter().map(|(o, _)| o.status.as_code().to_string()).collect::<Vec<_>>()),
        });
        Ok(AiToolResult {
            tool: "orders_overview".into(),
            summary: format!(
                "授权范围采购 {} 张 / 销售 {} 张",
                purchase_orders.len(),
                sales_orders.len()
            ),
            data,
        })
    }

    async fn finance_overview(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        actor: &AuthContext,
    ) -> Result<AiToolResult, AppError> {
        if !actor.allows_organization("finance_document", organization_id)
            || !actor.allows_field("finance.amount")
        {
            return Err(AppError::Forbidden("当前授权范围不含财务数据".into()));
        }
        let documents = self
            .db
            .list_finance_documents_for_organization(tenant_id, organization_id)
            .await?
            .into_iter()
            .filter(|document| {
                actor.allows_object(
                    "finance_document",
                    organization_id,
                    None,
                    None,
                    &[],
                    document.id,
                )
            })
            .collect::<Vec<_>>();
        let open = |direction: &str| -> Decimal {
            documents
                .iter()
                .filter(|d| {
                    d.direction.as_code() == direction
                        && d.status.as_code() != "settled"
                        && d.status.as_code() != "void"
                })
                .map(|d| d.amount.value() - d.settled_amount.value())
                .sum()
        };
        let data = serde_json::json!({
            "receivable_open": open("receivable").to_string(),
            "payable_open": open("payable").to_string(),
            "document_count": documents.len(),
        });
        Ok(AiToolResult {
            tool: "finance_overview".into(),
            summary: format!("未收 {} / 未付 {}", open("receivable"), open("payable")),
            data,
        })
    }

    /// 配盘建议草稿：确定性算法算出方案返回给 AI / 用户，不扣库存（28.4）。
    async fn cut_plan_draft(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        actor: &AuthContext,
        params: &serde_json::Value,
    ) -> Result<AiToolResult, AppError> {
        let length = Decimal::from_str(
            params
                .get("length_m")
                .and_then(|v| v.as_str())
                .ok_or_else(|| AppError::Validation("缺少 length_m".into()))?,
        )
        .map_err(|_| AppError::Validation("length_m 不是合法数字".into()))?;
        let quantity = params
            .get("quantity")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| AppError::Validation("缺少 quantity".into()))?;
        let quantity = u32::try_from(quantity)
            .map_err(|_| AppError::Validation("quantity 超出允许范围".into()))?;
        if quantity == 0 {
            return Err(AppError::Validation("quantity 必须大于 0".into()));
        }
        let loss = params
            .get("loss_per_cut_m")
            .and_then(|v| v.as_str())
            .and_then(|s| Decimal::from_str(s).ok())
            .unwrap_or(Decimal::from_str("0.3").unwrap_or_default());
        let remnant = params
            .get("min_sellable_remnant_m")
            .and_then(|v| v.as_str())
            .and_then(|s| Decimal::from_str(s).ok())
            .unwrap_or(Decimal::from_str("5").unwrap_or_default());
        let heuristic = match params
            .get("heuristic")
            .and_then(|v| v.as_str())
            .unwrap_or("best_fit")
        {
            "first_fit" => Heuristic::FirstFit,
            "best_fit" => Heuristic::BestFit,
            other => return Err(AppError::Validation(format!("未知 heuristic：{other}"))),
        };

        let reels = self
            .authorized_reels(tenant_id, organization_id, actor)
            .await?;
        let mut snapshots: Vec<ReelSnapshot> = reels
            .iter()
            .filter(|r| r.quality_status == QualityStatus::Released)
            .map(|r| ReelSnapshot {
                reel_id: r.id,
                reel_code: r.reel_code.clone(),
                available: r.available_length(),
                location: r.warehouse_id.to_string(),
                fifo_rank: 0,
            })
            .collect();
        snapshots.sort_by_key(|s| s.reel_id);
        for (index, snapshot) in snapshots.iter_mut().enumerate() {
            snapshot.fifo_rank = (index + 1) as u32;
        }

        let demands = vec![CutDemand {
            order_line_id: uuid::Uuid::now_v7(),
            length: crate::domain::quantity::Meters::positive(length, "length_m")?,
            quantity,
        }];
        let plan = propose_cut_plan(
            &demands,
            &snapshots,
            CutPolicy {
                loss_per_cut: crate::domain::quantity::Meters::new(loss, "loss_per_cut_m")?,
                min_sellable_remnant: crate::domain::quantity::Meters::new(
                    remnant,
                    "min_sellable_remnant_m",
                )?,
            },
            heuristic,
        )?;
        let summary = if plan.feasible {
            format!(
                "可行：{} 刀，废料 {} 米",
                plan.allocations.len(),
                plan.waste_length
            )
        } else {
            format!("不可行：缺 {} 处库存", plan.shortages.len())
        };
        Ok(AiToolResult {
            tool: "cut_plan_draft".into(),
            summary: format!("{summary}（草稿，请人工确认后执行）"),
            data: serde_json::to_value(&plan).map_err(|e| AppError::Storage(e.to_string()))?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finance_tool_requires_independent_finance_view_permission() {
        let tool = AiToolRegistry::catalog()
            .into_iter()
            .find(|tool| tool.name == "finance_overview")
            .unwrap();
        assert_eq!(
            tool.required_permission,
            crate::domain::identity::permission::FINANCE_VIEW
        );
        assert!(tool.read_only);
    }
}
