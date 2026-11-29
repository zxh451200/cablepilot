//! #57 SQLite 补货策略、告警 episode、采购建议与采购申请草稿存储。

use super::{from_e6, to_e6, SqliteDatabase, SqliteTransaction};
use crate::{db_err, invalid_data};
use cablepilot_core::domain::ids::{DocumentId, OrganizationId, SkuId, TenantId, WarehouseId};
use cablepilot_core::domain::inventory::{BalanceKey, InventoryBalance};
use cablepilot_core::domain::stock_policy::{
    PurchaseRequestDraft, PurchaseRequestDraftStatus, PurchaseSuggestion, PurchaseSuggestionStatus,
    StockAlert, StockAlertStatus, StockAlertType, StockAssessment, StockPlanningInput, StockPolicy,
    StockSnapshot,
};
use cablepilot_core::AppError;
use rust_decimal::Decimal;
use time::OffsetDateTime;
use uuid::Uuid;

#[derive(sqlx::FromRow)]
struct StockPolicyRow {
    tenant_id: Uuid,
    organization_id: Uuid,
    warehouse_id: Uuid,
    sku_id: Uuid,
    target_stock_e6: i64,
    min_order_qty_e6: i64,
    order_multiple_e6: i64,
    lead_time_days: i64,
    enabled: bool,
    version: i64,
}

impl StockPolicyRow {
    fn into_policy(self) -> Result<StockPolicy, AppError> {
        let lead_time_days =
            u32::try_from(self.lead_time_days).map_err(|_| invalid_data("补货策略提前期为负数"))?;
        Ok(StockPolicy {
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            warehouse_id: self.warehouse_id,
            sku_id: self.sku_id,
            target_stock: from_e6(self.target_stock_e6),
            min_order_qty: from_e6(self.min_order_qty_e6),
            order_multiple: from_e6(self.order_multiple_e6),
            lead_time_days,
            enabled: self.enabled,
            version: self.version,
        })
    }
}

#[derive(sqlx::FromRow)]
struct StockAlertRow {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    warehouse_id: Uuid,
    sku_id: Uuid,
    alert_type: String,
    status: String,
    episode_no: i64,
    policy_version: i64,
    threshold_stock_e6: i64,
    first_detected_at: OffsetDateTime,
    last_detected_at: OffsetDateTime,
    resolved_at: Option<OffsetDateTime>,
    inventory_snapshot_json: String,
    acknowledged_at: Option<OffsetDateTime>,
    acknowledged_by: Option<Uuid>,
}

impl StockAlertRow {
    fn into_alert(self) -> Result<StockAlert, AppError> {
        Ok(StockAlert {
            id: self.id,
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            warehouse_id: self.warehouse_id,
            sku_id: self.sku_id,
            alert_type: StockAlertType::from_code(&self.alert_type)
                .ok_or_else(|| invalid_data(self.alert_type))?,
            status: StockAlertStatus::from_code(&self.status)
                .ok_or_else(|| invalid_data(self.status))?,
            episode_no: self.episode_no,
            policy_version: self.policy_version,
            threshold_stock: from_e6(self.threshold_stock_e6),
            first_detected_at: self.first_detected_at,
            last_detected_at: self.last_detected_at,
            resolved_at: self.resolved_at,
            inventory_snapshot: serde_json::from_str(&self.inventory_snapshot_json)
                .map_err(invalid_data)?,
            acknowledged_at: self.acknowledged_at,
            acknowledged_by: self.acknowledged_by,
        })
    }
}

#[derive(sqlx::FromRow)]
struct PurchaseSuggestionRow {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    warehouse_id: Uuid,
    sku_id: Uuid,
    assessment_json: String,
    inventory_snapshot_json: String,
    status: String,
    draft_id: Option<Uuid>,
    generated_at: OffsetDateTime,
    updated_at: OffsetDateTime,
    version: i64,
}

impl PurchaseSuggestionRow {
    fn into_suggestion(self) -> Result<PurchaseSuggestion, AppError> {
        Ok(PurchaseSuggestion {
            id: self.id,
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            warehouse_id: self.warehouse_id,
            sku_id: self.sku_id,
            assessment: serde_json::from_str(&self.assessment_json).map_err(invalid_data)?,
            inventory_snapshot: serde_json::from_str(&self.inventory_snapshot_json)
                .map_err(invalid_data)?,
            status: PurchaseSuggestionStatus::from_code(&self.status)
                .ok_or_else(|| invalid_data(self.status))?,
            draft_id: self.draft_id,
            generated_at: self.generated_at,
            updated_at: self.updated_at,
            version: self.version,
        })
    }
}

#[derive(sqlx::FromRow)]
struct PurchaseRequestDraftRow {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    document_no: String,
    source_suggestion_id: Uuid,
    line_no: i32,
    warehouse_id: Uuid,
    sku_id: Uuid,
    quantity_e6: i64,
    unit: String,
    supplier_id: Option<Uuid>,
    need_by_date: Option<String>,
    note: Option<String>,
    status: String,
    created_at: OffsetDateTime,
    updated_at: OffsetDateTime,
    version: i64,
}

impl PurchaseRequestDraftRow {
    fn into_draft(self) -> Result<PurchaseRequestDraft, AppError> {
        Ok(PurchaseRequestDraft {
            id: self.id,
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            document_no: self.document_no,
            source_suggestion_id: self.source_suggestion_id,
            line_no: self.line_no,
            warehouse_id: self.warehouse_id,
            sku_id: self.sku_id,
            quantity: from_e6(self.quantity_e6),
            unit: self.unit,
            supplier_id: self.supplier_id,
            need_by_date: self.need_by_date,
            note: self.note,
            status: PurchaseRequestDraftStatus::from_code(&self.status)
                .ok_or_else(|| invalid_data(self.status))?,
            created_at: self.created_at,
            updated_at: self.updated_at,
            version: self.version,
        })
    }
}

#[derive(sqlx::FromRow)]
struct StockBalanceRow {
    tenant_id: Uuid,
    organization_id: Uuid,
    warehouse_id: Uuid,
    location_id: Option<Uuid>,
    sku_id: Uuid,
    reel_id: Option<Uuid>,
    lot_code: Option<String>,
    quality_status: String,
    on_hand_e6: i64,
    reserved_e6: i64,
    blocked_e6: i64,
    version: i64,
}

impl StockBalanceRow {
    fn into_balance(self) -> InventoryBalance {
        InventoryBalance {
            key: BalanceKey {
                tenant_id: self.tenant_id,
                organization_id: self.organization_id,
                warehouse_id: self.warehouse_id,
                location_id: self.location_id,
                sku_id: self.sku_id,
                reel_id: self.reel_id,
                lot_code: self.lot_code,
                quality_status: self.quality_status,
            },
            on_hand: from_e6(self.on_hand_e6),
            reserved: from_e6(self.reserved_e6),
            blocked: from_e6(self.blocked_e6),
            version: self.version,
        }
    }
}

const SELECT_STOCK_POLICY: &str = "SELECT tenant_id, organization_id, warehouse_id, sku_id, \
    target_stock_e6, min_order_qty_e6, order_multiple_e6, lead_time_days, enabled, version \
    FROM warehouse_stock_policies";

const SELECT_STOCK_ALERT: &str = "SELECT id, tenant_id, organization_id, warehouse_id, sku_id, \
    alert_type, status, episode_no, policy_version, threshold_stock_e6, first_detected_at, \
    last_detected_at, resolved_at, inventory_snapshot_json, acknowledged_at, acknowledged_by \
    FROM stock_alert_episodes";

const SELECT_PURCHASE_SUGGESTION: &str = "SELECT id, tenant_id, organization_id, warehouse_id, \
    sku_id, assessment_json, inventory_snapshot_json, status, draft_id, generated_at, updated_at, \
    version FROM purchase_suggestions";

const SELECT_PURCHASE_REQUEST_DRAFT: &str = "SELECT id, tenant_id, organization_id, document_no, \
    source_suggestion_id, line_no, warehouse_id, sku_id, quantity_e6, unit, supplier_id, \
    need_by_date, note, status, created_at, updated_at, version FROM purchase_request_drafts";

fn encode_assessment(value: &StockAssessment) -> Result<String, AppError> {
    serde_json::to_string(value).map_err(invalid_data)
}

fn encode_snapshot(value: &StockSnapshot) -> Result<String, AppError> {
    serde_json::to_string(value).map_err(invalid_data)
}

impl SqliteDatabase {
    pub(crate) async fn list_stock_policies_impl(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
    ) -> Result<Vec<StockPolicy>, AppError> {
        let rows: Vec<StockPolicyRow> = sqlx::query_as(&format!(
            "{SELECT_STOCK_POLICY} WHERE tenant_id = ? AND organization_id = ? \
             ORDER BY warehouse_id, sku_id"
        ))
        .bind(tenant_id)
        .bind(organization_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        rows.into_iter().map(StockPolicyRow::into_policy).collect()
    }

    pub(crate) async fn list_stock_alerts_impl(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        status: Option<StockAlertStatus>,
    ) -> Result<Vec<StockAlert>, AppError> {
        let rows: Vec<StockAlertRow> = sqlx::query_as(&format!(
            "{SELECT_STOCK_ALERT} WHERE tenant_id = ? AND organization_id = ? \
             AND (? IS NULL OR status = ?) ORDER BY episode_no DESC, id DESC"
        ))
        .bind(tenant_id)
        .bind(organization_id)
        .bind(status.map(StockAlertStatus::as_code))
        .bind(status.map(StockAlertStatus::as_code))
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        rows.into_iter().map(StockAlertRow::into_alert).collect()
    }

    pub(crate) async fn list_purchase_suggestions_impl(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
    ) -> Result<Vec<PurchaseSuggestion>, AppError> {
        let rows: Vec<PurchaseSuggestionRow> = sqlx::query_as(&format!(
            "{SELECT_PURCHASE_SUGGESTION} WHERE tenant_id = ? AND organization_id = ? \
             ORDER BY generated_at DESC, id DESC"
        ))
        .bind(tenant_id)
        .bind(organization_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        rows.into_iter()
            .map(PurchaseSuggestionRow::into_suggestion)
            .collect()
    }

    pub(crate) async fn get_purchase_request_draft_impl(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        draft_id: DocumentId,
    ) -> Result<Option<PurchaseRequestDraft>, AppError> {
        let row: Option<PurchaseRequestDraftRow> = sqlx::query_as(&format!(
            "{SELECT_PURCHASE_REQUEST_DRAFT} \
             WHERE tenant_id = ? AND organization_id = ? AND id = ?"
        ))
        .bind(tenant_id)
        .bind(organization_id)
        .bind(draft_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        row.map(PurchaseRequestDraftRow::into_draft).transpose()
    }
}

impl SqliteTransaction {
    pub(crate) async fn get_stock_planning_input_impl(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        warehouse_id: WarehouseId,
        sku_id: SkuId,
    ) -> Result<Option<StockPlanningInput>, AppError> {
        let balance_rows: Vec<StockBalanceRow> = sqlx::query_as(
            "SELECT tenant_id, organization_id, warehouse_id, location_id, sku_id, reel_id, lot_code, \
             quality_status, on_hand_e6, reserved_e6, blocked_e6, version \
             FROM inventory_balances \
             WHERE tenant_id = ? AND organization_id = ? AND warehouse_id = ? AND sku_id = ? \
             AND in_transit = 0 ORDER BY dimension_key",
        )
        .bind(tenant_id)
        .bind(organization_id)
        .bind(warehouse_id)
        .bind(sku_id)
        .fetch_all(&mut *self.tx)
        .await
        .map_err(db_err)?;
        let balances = balance_rows
            .into_iter()
            .map(StockBalanceRow::into_balance)
            .collect();

        let transfer_rows: Vec<(i64, i64, i64)> = sqlx::query_as(
            "SELECT line.shipped_qty_e6, line.received_qty_e6, line.difference_qty_e6 \
             FROM transfer_order_lines line \
             JOIN transfer_orders head ON head.tenant_id = line.tenant_id \
             AND head.id = line.transfer_order_id \
             WHERE line.tenant_id = ? AND head.organization_id = ? \
             AND head.to_warehouse_id = ? AND line.sku_id = ? \
             AND head.status IN ('shipped', 'in_transit', 'partially_received')",
        )
        .bind(tenant_id)
        .bind(organization_id)
        .bind(warehouse_id)
        .bind(sku_id)
        .fetch_all(&mut *self.tx)
        .await
        .map_err(db_err)?;
        let mut in_transit_transfer = Decimal::ZERO;
        for (shipped, received, difference) in transfer_rows {
            let remaining = shipped
                .checked_sub(received)
                .and_then(|value| value.checked_sub(difference))
                .filter(|value| *value >= 0)
                .ok_or_else(|| invalid_data("调拨行剩余在途数量无效"))?;
            in_transit_transfer += from_e6(remaining);
        }

        let purchase_rows: Vec<(i64, i64, i64)> = sqlx::query_as(
            "SELECT line.reel_count, line.received_reels, line.expected_length_m_e6 \
             FROM purchase_order_lines line \
             JOIN purchase_orders head ON head.tenant_id = line.tenant_id \
             AND head.id = line.purchase_order_id \
             WHERE line.tenant_id = ? AND head.organization_id = ? \
             AND head.warehouse_id = ? AND line.sku_id = ? \
             AND head.status IN ('confirmed', 'partially_received')",
        )
        .bind(tenant_id)
        .bind(organization_id)
        .bind(warehouse_id)
        .bind(sku_id)
        .fetch_all(&mut *self.tx)
        .await
        .map_err(db_err)?;
        let mut purchase_open = Decimal::ZERO;
        for (reel_count, received_reels, expected_length_e6) in purchase_rows {
            let open_reels = reel_count
                .checked_sub(received_reels)
                .filter(|value| *value >= 0)
                .ok_or_else(|| invalid_data("采购订单行未收盘数无效"))?;
            purchase_open += Decimal::from(open_reels) * from_e6(expected_length_e6);
        }

        Ok(Some(StockPlanningInput {
            tenant_id,
            organization_id,
            warehouse_id,
            sku_id,
            balances,
            in_transit_transfer,
            purchase_open,
        }))
    }

    pub(crate) async fn lock_stock_policy_for_update_impl(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        warehouse_id: WarehouseId,
        sku_id: SkuId,
    ) -> Result<Option<StockPolicy>, AppError> {
        // BEGIN IMMEDIATE 已独占写事务，事务内读取即为可安全更新的当前行。
        let row: Option<StockPolicyRow> = sqlx::query_as(&format!(
            "{SELECT_STOCK_POLICY} WHERE tenant_id = ? AND organization_id = ? \
             AND warehouse_id = ? AND sku_id = ?"
        ))
        .bind(tenant_id)
        .bind(organization_id)
        .bind(warehouse_id)
        .bind(sku_id)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        row.map(StockPolicyRow::into_policy).transpose()
    }

    pub(crate) async fn insert_stock_policy_impl(
        &mut self,
        policy: &StockPolicy,
    ) -> Result<(), AppError> {
        let now = OffsetDateTime::now_utc();
        sqlx::query(
            "INSERT INTO warehouse_stock_policies (id, tenant_id, organization_id, warehouse_id, \
             sku_id, target_stock_e6, min_order_qty_e6, order_multiple_e6, lead_time_days, enabled, \
             version, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(Uuid::now_v7())
        .bind(policy.tenant_id)
        .bind(policy.organization_id)
        .bind(policy.warehouse_id)
        .bind(policy.sku_id)
        .bind(to_e6(policy.target_stock)?)
        .bind(to_e6(policy.min_order_qty)?)
        .bind(to_e6(policy.order_multiple)?)
        .bind(i64::from(policy.lead_time_days))
        .bind(policy.enabled)
        .bind(policy.version)
        .bind(now)
        .bind(now)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub(crate) async fn update_stock_policy_impl(
        &mut self,
        policy: &StockPolicy,
        expected_version: i64,
    ) -> Result<(), AppError> {
        if expected_version.checked_add(1) != Some(policy.version) {
            return Err(AppError::Conflict("补货策略更新版本必须推进 1".into()));
        }
        let result = sqlx::query(
            "UPDATE warehouse_stock_policies SET target_stock_e6 = ?, min_order_qty_e6 = ?, \
             order_multiple_e6 = ?, lead_time_days = ?, enabled = ?, version = version + 1, \
             updated_at = ? WHERE tenant_id = ? AND organization_id = ? AND warehouse_id = ? \
             AND sku_id = ? AND version = ?",
        )
        .bind(to_e6(policy.target_stock)?)
        .bind(to_e6(policy.min_order_qty)?)
        .bind(to_e6(policy.order_multiple)?)
        .bind(i64::from(policy.lead_time_days))
        .bind(policy.enabled)
        .bind(OffsetDateTime::now_utc())
        .bind(policy.tenant_id)
        .bind(policy.organization_id)
        .bind(policy.warehouse_id)
        .bind(policy.sku_id)
        .bind(expected_version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() != 1 {
            return Err(AppError::Conflict("补货策略版本冲突或不存在".into()));
        }
        Ok(())
    }

    pub(crate) async fn find_stock_alert_for_update_impl(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        warehouse_id: WarehouseId,
        sku_id: SkuId,
        episode_no: Option<i64>,
    ) -> Result<Option<StockAlert>, AppError> {
        let row: Option<StockAlertRow> = sqlx::query_as(&format!(
            "{SELECT_STOCK_ALERT} WHERE tenant_id = ? AND organization_id = ? \
             AND warehouse_id = ? AND sku_id = ? AND (? IS NULL OR episode_no = ?) \
             ORDER BY episode_no DESC LIMIT 1"
        ))
        .bind(tenant_id)
        .bind(organization_id)
        .bind(warehouse_id)
        .bind(sku_id)
        .bind(episode_no)
        .bind(episode_no)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        row.map(StockAlertRow::into_alert).transpose()
    }

    pub(crate) async fn insert_stock_alert_impl(
        &mut self,
        alert: &StockAlert,
    ) -> Result<(), AppError> {
        let now = OffsetDateTime::now_utc();
        sqlx::query(
            "INSERT INTO stock_alert_episodes (id, tenant_id, organization_id, warehouse_id, sku_id, \
             alert_type, status, episode_no, policy_version, threshold_stock_e6, first_detected_at, \
             last_detected_at, resolved_at, inventory_snapshot_json, acknowledged_at, acknowledged_by, \
             created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(alert.id)
        .bind(alert.tenant_id)
        .bind(alert.organization_id)
        .bind(alert.warehouse_id)
        .bind(alert.sku_id)
        .bind(alert.alert_type.as_code())
        .bind(alert.status.as_code())
        .bind(alert.episode_no)
        .bind(alert.policy_version)
        .bind(to_e6(alert.threshold_stock)?)
        .bind(alert.first_detected_at)
        .bind(alert.last_detected_at)
        .bind(alert.resolved_at)
        .bind(encode_snapshot(&alert.inventory_snapshot)?)
        .bind(alert.acknowledged_at)
        .bind(alert.acknowledged_by)
        .bind(now)
        .bind(now)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub(crate) async fn update_stock_alert_impl(
        &mut self,
        alert: &StockAlert,
        expected_episode_no: i64,
        expected_policy_version: i64,
    ) -> Result<(), AppError> {
        let result = sqlx::query(
            "UPDATE stock_alert_episodes SET status = ?, policy_version = ?, threshold_stock_e6 = ?, \
             last_detected_at = ?, resolved_at = ?, inventory_snapshot_json = ?, acknowledged_at = ?, \
             acknowledged_by = ?, updated_at = ? \
             WHERE tenant_id = ? AND organization_id = ? AND warehouse_id = ? AND sku_id = ? \
             AND id = ? AND episode_no = ? AND policy_version = ?",
        )
        .bind(alert.status.as_code())
        .bind(alert.policy_version)
        .bind(to_e6(alert.threshold_stock)?)
        .bind(alert.last_detected_at)
        .bind(alert.resolved_at)
        .bind(encode_snapshot(&alert.inventory_snapshot)?)
        .bind(alert.acknowledged_at)
        .bind(alert.acknowledged_by)
        .bind(OffsetDateTime::now_utc())
        .bind(alert.tenant_id)
        .bind(alert.organization_id)
        .bind(alert.warehouse_id)
        .bind(alert.sku_id)
        .bind(alert.id)
        .bind(expected_episode_no)
        .bind(expected_policy_version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() != 1 {
            return Err(AppError::Conflict("告警 episode 或策略版本已变化".into()));
        }
        Ok(())
    }

    pub(crate) async fn find_purchase_suggestion_for_update_impl(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        warehouse_id: WarehouseId,
        sku_id: SkuId,
    ) -> Result<Option<PurchaseSuggestion>, AppError> {
        let row: Option<PurchaseSuggestionRow> = sqlx::query_as(&format!(
            "{SELECT_PURCHASE_SUGGESTION} WHERE tenant_id = ? AND organization_id = ? \
             AND warehouse_id = ? AND sku_id = ? ORDER BY generated_at DESC, id DESC LIMIT 1"
        ))
        .bind(tenant_id)
        .bind(organization_id)
        .bind(warehouse_id)
        .bind(sku_id)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        row.map(PurchaseSuggestionRow::into_suggestion).transpose()
    }

    pub(crate) async fn find_purchase_suggestion_by_id_for_update_impl(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        suggestion_id: DocumentId,
    ) -> Result<Option<PurchaseSuggestion>, AppError> {
        let row: Option<PurchaseSuggestionRow> = sqlx::query_as(&format!(
            "{SELECT_PURCHASE_SUGGESTION} WHERE tenant_id = ? AND organization_id = ? AND id = ?"
        ))
        .bind(tenant_id)
        .bind(organization_id)
        .bind(suggestion_id)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        row.map(PurchaseSuggestionRow::into_suggestion).transpose()
    }

    pub(crate) async fn insert_purchase_suggestion_impl(
        &mut self,
        suggestion: &PurchaseSuggestion,
    ) -> Result<(), AppError> {
        sqlx::query(
            "INSERT INTO purchase_suggestions (id, tenant_id, organization_id, warehouse_id, sku_id, \
             policy_version, assessment_json, inventory_snapshot_json, status, draft_id, generated_at, \
             updated_at, version) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(suggestion.id)
        .bind(suggestion.tenant_id)
        .bind(suggestion.organization_id)
        .bind(suggestion.warehouse_id)
        .bind(suggestion.sku_id)
        .bind(suggestion.assessment.policy_version)
        .bind(encode_assessment(&suggestion.assessment)?)
        .bind(encode_snapshot(&suggestion.inventory_snapshot)?)
        .bind(suggestion.status.as_code())
        .bind(suggestion.draft_id)
        .bind(suggestion.generated_at)
        .bind(suggestion.updated_at)
        .bind(suggestion.version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub(crate) async fn update_purchase_suggestion_impl(
        &mut self,
        suggestion: &PurchaseSuggestion,
        expected_version: i64,
    ) -> Result<(), AppError> {
        if expected_version.checked_add(1) != Some(suggestion.version) {
            return Err(AppError::Conflict("采购建议更新版本必须推进 1".into()));
        }
        let result = sqlx::query(
            "UPDATE purchase_suggestions SET assessment_json = ?, policy_version = ?, \
             inventory_snapshot_json = ?, status = ?, draft_id = ?, updated_at = ?, \
             version = version + 1 \
             WHERE tenant_id = ? AND organization_id = ? AND warehouse_id = ? AND sku_id = ? \
             AND id = ? AND version = ?",
        )
        .bind(encode_assessment(&suggestion.assessment)?)
        .bind(suggestion.assessment.policy_version)
        .bind(encode_snapshot(&suggestion.inventory_snapshot)?)
        .bind(suggestion.status.as_code())
        .bind(suggestion.draft_id)
        .bind(suggestion.updated_at)
        .bind(suggestion.tenant_id)
        .bind(suggestion.organization_id)
        .bind(suggestion.warehouse_id)
        .bind(suggestion.sku_id)
        .bind(suggestion.id)
        .bind(expected_version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() != 1 {
            return Err(AppError::Conflict("采购建议版本冲突或不存在".into()));
        }
        Ok(())
    }

    pub(crate) async fn insert_purchase_request_draft_impl(
        &mut self,
        draft: &PurchaseRequestDraft,
    ) -> Result<(), AppError> {
        sqlx::query(
            "INSERT INTO purchase_request_drafts (id, tenant_id, organization_id, document_no, \
             source_suggestion_id, line_no, warehouse_id, sku_id, quantity_e6, unit, supplier_id, \
             need_by_date, note, status, created_at, updated_at, version) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(draft.id)
        .bind(draft.tenant_id)
        .bind(draft.organization_id)
        .bind(&draft.document_no)
        .bind(draft.source_suggestion_id)
        .bind(draft.line_no)
        .bind(draft.warehouse_id)
        .bind(draft.sku_id)
        .bind(to_e6(draft.quantity)?)
        .bind(&draft.unit)
        .bind(draft.supplier_id)
        .bind(&draft.need_by_date)
        .bind(&draft.note)
        .bind(draft.status.as_code())
        .bind(draft.created_at)
        .bind(draft.updated_at)
        .bind(draft.version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(())
    }
}
