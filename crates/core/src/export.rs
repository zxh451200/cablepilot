//! CSV 导出（规格 3.13、30.1 的导出侧）：商品 / 盘号 / 应收应付。
//! UTF-8 with BOM（Excel 兼容），逗号分隔，双引号转义。

use crate::domain::identity::AuthContext;
use crate::repository::{AuditEvent, Database};
use crate::AppError;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;

fn csv_escape(value: &str) -> String {
    if value.contains(',') || value.contains('"') || value.contains('\n') {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

fn write_csv(path: &Path, header: &[&str], rows: Vec<Vec<String>>) -> Result<(), AppError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| AppError::Storage(e.to_string()))?;
    }
    let mut file = std::fs::File::create(path).map_err(|e| AppError::Storage(e.to_string()))?;
    // BOM 让 Excel 正确识别 UTF-8。
    file.write_all(&[0xEF, 0xBB, 0xBF])
        .map_err(|e| AppError::Storage(e.to_string()))?;
    file.write_all(header.join(",").as_bytes())
        .map_err(|e| AppError::Storage(e.to_string()))?;
    file.write_all(b"\n")
        .map_err(|e| AppError::Storage(e.to_string()))?;
    for row in rows {
        let line: Vec<String> = row.iter().map(|c| csv_escape(c)).collect();
        file.write_all(line.join(",").as_bytes())
            .map_err(|e| AppError::Storage(e.to_string()))?;
        file.write_all(b"\n")
            .map_err(|e| AppError::Storage(e.to_string()))?;
    }
    Ok(())
}

/// 导出服务：从只读查询生成 CSV 文件。
#[derive(Clone)]
pub struct ExportService {
    db: Arc<dyn Database>,
}

impl ExportService {
    pub fn new(db: Arc<dyn Database>) -> ExportService {
        ExportService { db }
    }

    /// 导出商品列表。
    pub async fn export_skus(
        &self,
        tenant_id: crate::domain::ids::TenantId,
        organization_id: crate::domain::ids::OrganizationId,
        actor: &AuthContext,
        path: &Path,
    ) -> Result<usize, AppError> {
        if !actor.allows_organization("sku", organization_id) {
            return Err(AppError::Forbidden("当前授权范围不含商品数据".into()));
        }
        let skus = self.db.list_skus(tenant_id).await?;
        let rows: Vec<Vec<String>> = skus
            .iter()
            .filter(|sku| actor.allows_object("sku", organization_id, None, None, &[], sku.id))
            .map(|s| {
                vec![
                    s.code.clone(),
                    s.name.clone(),
                    s.base_unit_code.clone(),
                    s.reel_tracked.to_string(),
                ]
            })
            .collect();
        let count = rows.len();
        write_csv(path, &["编码", "名称", "单位", "盘号管理"], rows)?;
        self.audit_export(tenant_id, actor, "skus", count).await?;
        Ok(count)
    }

    /// 导出盘号列表。
    pub async fn export_reels(
        &self,
        tenant_id: crate::domain::ids::TenantId,
        organization_id: crate::domain::ids::OrganizationId,
        actor: &AuthContext,
        path: &Path,
    ) -> Result<usize, AppError> {
        let include_cost = actor.allows_field("inventory.cost");
        let warehouses = self.db.list_warehouses(tenant_id).await?;
        let reels = self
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
            .collect::<Vec<_>>();
        let rows: Vec<Vec<String>> = reels
            .iter()
            .map(|r| {
                let mut row = vec![
                    r.reel_code.clone(),
                    r.sku_id.to_string(),
                    r.original_length.to_string(),
                    r.remaining_length.to_string(),
                    r.reserved_length.to_string(),
                    r.available_length().to_string(),
                ];
                if include_cost {
                    row.push(r.remaining_cost_value.to_string());
                }
                row.push(r.quality_status.as_code().to_string());
                row.push(r.status.as_code().to_string());
                row
            })
            .collect();
        let count = rows.len();
        let mut header = vec!["盘号", "SKU", "原始(m)", "剩余(m)", "预留(m)", "可用(m)"];
        if include_cost {
            header.push("剩余成本");
        }
        header.extend(["质检", "状态"]);
        write_csv(path, &header, rows)?;
        self.audit_export(tenant_id, actor, "reels", count).await?;
        Ok(count)
    }

    /// 导出应收应付。
    pub async fn export_finance(
        &self,
        tenant_id: crate::domain::ids::TenantId,
        organization_id: crate::domain::ids::OrganizationId,
        actor: &AuthContext,
        path: &Path,
    ) -> Result<usize, AppError> {
        if !actor.allows_organization("finance_document", organization_id)
            || !actor.allows_field("finance.amount")
        {
            return Err(AppError::Forbidden("当前授权范围不含财务数据".into()));
        }
        let documents = self
            .db
            .list_finance_documents_for_organization(tenant_id, organization_id)
            .await?;
        let rows: Vec<Vec<String>> = documents
            .iter()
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
            .map(|d| {
                vec![
                    d.document_no.clone(),
                    d.direction.as_code().to_string(),
                    d.amount.to_string(),
                    d.settled_amount.to_string(),
                    d.status.as_code().to_string(),
                    d.due_date.clone().unwrap_or_default(),
                ]
            })
            .collect();
        let count = rows.len();
        write_csv(
            path,
            &["单号", "方向", "金额", "已结", "状态", "到期日"],
            rows,
        )?;
        self.audit_export(tenant_id, actor, "finance", count)
            .await?;
        Ok(count)
    }

    async fn audit_export(
        &self,
        tenant_id: crate::domain::ids::TenantId,
        actor: &AuthContext,
        dataset: &str,
        rows: usize,
    ) -> Result<(), AppError> {
        let mut tx = self.db.begin().await?;
        tx.append_audit(&AuditEvent {
            id: uuid::Uuid::now_v7(),
            tenant_id,
            actor_user_id: Some(actor.user_id),
            action: "export.created".into(),
            target_type: "export".into(),
            target_id: uuid::Uuid::now_v7(),
            detail: serde_json::json!({ "dataset": dataset, "rows": rows }),
            occurred_at: time::OffsetDateTime::now_utc(),
        })
        .await?;
        tx.commit().await
    }
}
