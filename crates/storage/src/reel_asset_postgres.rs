//! P0 盘具借还与押金的 PostgreSQL 持久化。
//!
//! 资产行使用 `FOR UPDATE` 后再加载事件；状态、内嵌押金投影与只追加事件
//! 全部通过调用方事务连接写入， PostgreSQL 行锁保证借还转换串行化。

use super::postgres::{to_money, PostgresDatabase, PostgresTransaction};
use super::{db_err, invalid_data};
use async_trait::async_trait;
use cablepilot_core::domain::ids::{DocumentId, OrganizationId, PartnerId, TenantId};
use cablepilot_core::domain::quantity::Money;
use cablepilot_core::domain::reel_asset::{
    CompanySettings, ReelAsset, ReelAssetDeposit, ReelAssetEvent, ReelAssetEventKind,
    ReelAssetState, ReelAssetStatus,
};
use cablepilot_core::repository::{ReelAssetDatabase, ReelAssetTransaction};
use cablepilot_core::AppError;
use rust_decimal::Decimal;
use sqlx::postgres::PgConnection;
use time::OffsetDateTime;
use uuid::Uuid;

const SELECT_REEL_ASSET: &str = "SELECT id, tenant_id, organization_id, asset_code, specification, \
    owner_partner_id, deposit_amount, status, open_loan_id, deposit_balance, deposit_received_total, \
    deposit_refunded_total, deposit_forfeited_total, version, created_at, updated_at FROM reel_assets";
const SELECT_REEL_ASSET_EVENT: &str = "SELECT id, asset_id, tenant_id, organization_id, loan_id, \
    kind, partner_id, amount, reason, actor_user_id, occurred_at FROM reel_asset_events";

fn parse_timestamp(value: String) -> Result<OffsetDateTime, AppError> {
    OffsetDateTime::parse(&value, &time::format_description::well_known::Rfc3339)
        .map_err(|e| invalid_data(e.to_string()))
}

fn timestamp_text(value: OffsetDateTime) -> Result<String, AppError> {
    value
        .format(&time::format_description::well_known::Rfc3339)
        .map_err(|e| invalid_data(e.to_string()))
}

#[derive(sqlx::FromRow)]
struct CompanySettingsRow {
    tenant_id: Uuid,
    reel_asset_lending: bool,
    version: i64,
}

impl CompanySettingsRow {
    fn into_settings(self) -> CompanySettings {
        CompanySettings {
            tenant_id: self.tenant_id,
            reel_asset_lending: self.reel_asset_lending,
            version: self.version,
        }
    }
}

#[derive(sqlx::FromRow)]
struct ReelAssetRow {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    asset_code: String,
    specification: Option<String>,
    owner_partner_id: Option<Uuid>,
    deposit_amount: Decimal,
    status: String,
    open_loan_id: Option<Uuid>,
    deposit_balance: Decimal,
    deposit_received_total: Decimal,
    deposit_refunded_total: Decimal,
    deposit_forfeited_total: Decimal,
    version: i64,
    created_at: String,
    updated_at: String,
}

impl ReelAssetRow {
    fn into_asset(self) -> Result<ReelAsset, AppError> {
        Ok(ReelAsset {
            id: self.id,
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            asset_code: self.asset_code,
            specification: self.specification,
            owner_partner_id: self.owner_partner_id,
            deposit_amount: to_money(self.deposit_amount)?,
            status: ReelAssetStatus::parse(&self.status)
                .ok_or_else(|| invalid_data(self.status.as_str()))?,
            open_loan_id: self.open_loan_id,
            version: self.version,
            created_at: parse_timestamp(self.created_at)?,
            updated_at: parse_timestamp(self.updated_at)?,
        })
    }
}

#[derive(sqlx::FromRow)]
struct ReelAssetEventRow {
    id: Uuid,
    asset_id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    loan_id: Option<Uuid>,
    kind: String,
    partner_id: Option<Uuid>,
    amount: Decimal,
    reason: Option<String>,
    actor_user_id: Uuid,
    occurred_at: String,
}

impl ReelAssetEventRow {
    fn into_event(self) -> Result<ReelAssetEvent, AppError> {
        Ok(ReelAssetEvent {
            id: self.id,
            asset_id: self.asset_id,
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            loan_id: self.loan_id,
            kind: ReelAssetEventKind::parse(&self.kind)
                .ok_or_else(|| invalid_data(self.kind.as_str()))?,
            partner_id: self.partner_id,
            amount: to_money(self.amount)?,
            reason: self.reason,
            actor_user_id: self.actor_user_id,
            occurred_at: parse_timestamp(self.occurred_at)?,
        })
    }
}

fn appended_event_number(existing: usize, offset: usize) -> Result<i64, AppError> {
    existing
        .checked_add(offset)
        .and_then(|value| value.checked_add(1))
        .and_then(|value| i64::try_from(value).ok())
        .ok_or_else(|| invalid_data("盘具事件序号超出可存储范围"))
}

async fn load_reel_asset_events_on(
    conn: &mut PgConnection,
    tenant_id: TenantId,
    organization_id: OrganizationId,
    asset_id: DocumentId,
) -> Result<Vec<ReelAssetEvent>, AppError> {
    let rows: Vec<ReelAssetEventRow> = sqlx::query_as(&format!(
        "{SELECT_REEL_ASSET_EVENT} WHERE tenant_id = $1 AND organization_id = $2 AND asset_id = $3 \
         ORDER BY event_no"
    ))
    .bind(tenant_id)
    .bind(organization_id)
    .bind(asset_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(db_err)?;
    rows.into_iter()
        .map(ReelAssetEventRow::into_event)
        .collect()
}

async fn load_reel_asset_row_on(
    conn: &mut PgConnection,
    tenant_id: TenantId,
    organization_id: OrganizationId,
    asset_id: DocumentId,
    for_update: bool,
) -> Result<Option<ReelAssetState>, AppError> {
    let lock = if for_update { " FOR UPDATE" } else { "" };
    let row: Option<ReelAssetRow> = sqlx::query_as(&format!(
        "{SELECT_REEL_ASSET} WHERE tenant_id = $1 AND organization_id = $2 AND id = $3{lock}"
    ))
    .bind(tenant_id)
    .bind(organization_id)
    .bind(asset_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_err)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let deposit = ReelAssetDeposit {
        asset_id,
        balance: to_money(row.deposit_balance)?,
        received_total: to_money(row.deposit_received_total)?,
        refunded_total: to_money(row.deposit_refunded_total)?,
        forfeited_total: to_money(row.deposit_forfeited_total)?,
    };
    let asset = row.into_asset()?;
    let events = load_reel_asset_events_on(conn, tenant_id, organization_id, asset_id).await?;
    Ok(Some(ReelAssetState {
        deposit,
        asset,
        events,
    }))
}

fn same_asset_identity(current: &ReelAsset, next: &ReelAsset) -> bool {
    current.id == next.id
        && current.tenant_id == next.tenant_id
        && current.organization_id == next.organization_id
        && current.asset_code == next.asset_code
        && current.specification == next.specification
        && current.owner_partner_id == next.owner_partner_id
        && current.deposit_amount == next.deposit_amount
        && current.created_at == next.created_at
}

fn require_nonnegative(value: Money, field: &str) -> Result<(), AppError> {
    if value.value() < Decimal::ZERO {
        return Err(AppError::Validation(format!("{field} 不能为负数")));
    }
    Ok(())
}

fn validate_deposit(asset: &ReelAsset, deposit: &ReelAssetDeposit) -> Result<(), AppError> {
    if deposit.asset_id != asset.id {
        return Err(AppError::Validation("押金投影不属于该盘具".into()));
    }
    require_nonnegative(deposit.balance, "押金余额")?;
    require_nonnegative(deposit.received_total, "累计收押")?;
    require_nonnegative(deposit.refunded_total, "累计退押")?;
    require_nonnegative(deposit.forfeited_total, "累计没收")?;
    if deposit.received_total.value()
        != deposit.balance.value()
            + deposit.refunded_total.value()
            + deposit.forfeited_total.value()
    {
        return Err(AppError::Validation("押金总额不守恒".into()));
    }
    if (asset.status == ReelAssetStatus::Lent
        && deposit.balance.value() != asset.deposit_amount.value())
        || (asset.status != ReelAssetStatus::Lent && !deposit.balance.is_zero())
    {
        return Err(AppError::Validation("押金余额与盘具状态不一致".into()));
    }
    Ok(())
}

fn validate_event_scope(asset: &ReelAsset, event: &ReelAssetEvent) -> Result<(), AppError> {
    if event.asset_id != asset.id
        || event.tenant_id != asset.tenant_id
        || event.organization_id != asset.organization_id
        || event.occurred_at < asset.created_at
    {
        return Err(AppError::Validation("盘具事件归属或时间不合法".into()));
    }
    require_nonnegative(event.amount, "事件金额")?;
    if matches!(
        event.kind,
        ReelAssetEventKind::Lent
            | ReelAssetEventKind::Returned
            | ReelAssetEventKind::Lost
            | ReelAssetEventKind::DepositReceived
            | ReelAssetEventKind::DepositRefunded
            | ReelAssetEventKind::DepositForfeited
    ) && event.loan_id.is_none()
    {
        return Err(AppError::Validation("借还或押金事件缺少借次".into()));
    }
    Ok(())
}

fn validate_new_state(state: &ReelAssetState) -> Result<(), AppError> {
    if state.asset.version != 1
        || state.asset.status != ReelAssetStatus::Available
        || state.asset.open_loan_id.is_some()
        || state.asset.updated_at < state.asset.created_at
    {
        return Err(AppError::Validation("新盘具必须是版本 1 的可用资产".into()));
    }
    validate_deposit(&state.asset, &state.deposit)?;
    if !state.deposit.balance.is_zero()
        || !state.deposit.received_total.is_zero()
        || !state.deposit.refunded_total.is_zero()
        || !state.deposit.forfeited_total.is_zero()
        || state.events.len() != 1
    {
        return Err(AppError::Validation(
            "新盘具只能有空的押金投影和一个创建事件".into(),
        ));
    }
    let event = &state.events[0];
    validate_event_scope(&state.asset, event)?;
    if event.kind != ReelAssetEventKind::Created
        || event.loan_id.is_some()
        || !event.amount.is_zero()
        || event.partner_id != state.asset.owner_partner_id
    {
        return Err(AppError::Validation("新盘具创建事件不合法".into()));
    }
    Ok(())
}

fn validate_transition(current: &ReelAssetState, next: &ReelAssetState) -> Result<(), AppError> {
    if current.asset.version != next.asset.version.checked_sub(1).unwrap_or(0)
        || next.asset.updated_at < current.asset.updated_at
    {
        return Err(AppError::Conflict("盘具版本或更新时间必须严格递增".into()));
    }
    if next.deposit.received_total.value() < current.deposit.received_total.value()
        || next.deposit.refunded_total.value() < current.deposit.refunded_total.value()
        || next.deposit.forfeited_total.value() < current.deposit.forfeited_total.value()
    {
        return Err(AppError::Conflict("押金累计额不能回退".into()));
    }
    let valid = match (current.asset.status, next.asset.status) {
        (ReelAssetStatus::Available, ReelAssetStatus::Lent) => {
            current.asset.open_loan_id.is_none()
                && next.asset.open_loan_id.is_some()
                && next.deposit.received_total.value()
                    == current.deposit.received_total.value() + next.asset.deposit_amount.value()
                && next.deposit.refunded_total == current.deposit.refunded_total
                && next.deposit.forfeited_total == current.deposit.forfeited_total
        }
        (ReelAssetStatus::Available, ReelAssetStatus::Scrapped) => {
            next.asset.open_loan_id.is_none()
                && next.deposit.received_total == current.deposit.received_total
                && next.deposit.refunded_total == current.deposit.refunded_total
                && next.deposit.forfeited_total == current.deposit.forfeited_total
        }
        (ReelAssetStatus::Lent, ReelAssetStatus::Available) => {
            current.asset.open_loan_id.is_some()
                && next.asset.open_loan_id.is_none()
                && next.deposit.received_total == current.deposit.received_total
                && next.deposit.refunded_total.value()
                    == current.deposit.refunded_total.value() + current.deposit.balance.value()
                && next.deposit.forfeited_total == current.deposit.forfeited_total
        }
        (ReelAssetStatus::Lent, ReelAssetStatus::Lost | ReelAssetStatus::Scrapped) => {
            current.asset.open_loan_id.is_some()
                && next.asset.open_loan_id.is_none()
                && next.deposit.received_total == current.deposit.received_total
                && next.deposit.refunded_total == current.deposit.refunded_total
                && next.deposit.forfeited_total.value()
                    == current.deposit.forfeited_total.value() + current.deposit.balance.value()
        }
        _ => false,
    };
    if !valid {
        return Err(AppError::Conflict("盘具状态、借次或押金转换不合法".into()));
    }
    Ok(())
}

fn validate_saved_state(current: &ReelAssetState, next: &ReelAssetState) -> Result<(), AppError> {
    if !same_asset_identity(&current.asset, &next.asset) {
        return Err(AppError::Conflict(
            "盘具身份、配置金额或创建审计不可修改".into(),
        ));
    }
    validate_deposit(&next.asset, &next.deposit)?;
    validate_transition(current, next)?;
    if next.events.len() <= current.events.len()
        || &next.events[..current.events.len()] != current.events.as_slice()
    {
        return Err(AppError::Conflict(
            "盘具历史只能原样保留并追加新事件".into(),
        ));
    }
    let mut ids = std::collections::HashSet::new();
    for event in &next.events {
        validate_event_scope(&next.asset, event)?;
        if !ids.insert(event.id) {
            return Err(AppError::Conflict("盘具事件 ID 重复".into()));
        }
    }
    next.validate_appended_events(current)
        .map_err(AppError::from)?;
    Ok(())
}

#[async_trait]
impl ReelAssetDatabase for PostgresDatabase {
    async fn get_company_settings(&self, tenant_id: TenantId) -> Result<CompanySettings, AppError> {
        let row: Option<CompanySettingsRow> = sqlx::query_as(
            "SELECT tenant_id, reel_asset_lending, version FROM company_settings WHERE tenant_id = $1",
        )
        .bind(tenant_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row
            .map(CompanySettingsRow::into_settings)
            .unwrap_or_else(|| CompanySettings::disabled(tenant_id)))
    }

    async fn list_reel_assets(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
    ) -> Result<Vec<ReelAssetState>, AppError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .await
            .map_err(db_err)?;
        let result = async {
            let rows: Vec<ReelAssetRow> = sqlx::query_as(&format!(
                "{SELECT_REEL_ASSET} WHERE tenant_id = $1 AND organization_id = $2 ORDER BY created_at, id"
            ))
            .bind(tenant_id)
            .bind(organization_id)
            .fetch_all(&mut *tx)
            .await
            .map_err(db_err)?;
            let mut states = Vec::with_capacity(rows.len());
            for row in rows {
                let state = load_reel_asset_row_on(
                    &mut *tx,
                    tenant_id,
                    organization_id,
                    row.id,
                    false,
                )
                .await?
                .ok_or_else(|| invalid_data("盘具列表中的聚合在读取期间消失"))?;
                states.push(state);
            }
            Ok::<_, AppError>(states)
        }
        .await;
        tx.rollback().await.map_err(db_err)?;
        result
    }

    async fn get_reel_asset(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        asset_id: DocumentId,
    ) -> Result<Option<ReelAssetState>, AppError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .await
            .map_err(db_err)?;
        let result =
            load_reel_asset_row_on(&mut *tx, tenant_id, organization_id, asset_id, false).await;
        tx.rollback().await.map_err(db_err)?;
        result
    }

    async fn partner_exists(
        &self,
        tenant_id: TenantId,
        partner_id: PartnerId,
    ) -> Result<bool, AppError> {
        let exists: Option<(Uuid,)> =
            sqlx::query_as("SELECT id FROM business_partners WHERE tenant_id = $1 AND id = $2")
                .bind(tenant_id)
                .bind(partner_id)
                .fetch_optional(&self.pool)
                .await
                .map_err(db_err)?;
        Ok(exists.is_some())
    }
}

#[async_trait]
impl ReelAssetTransaction for PostgresTransaction {
    async fn insert_reel_asset(
        &mut self,
        asset: &ReelAsset,
        deposit: &ReelAssetDeposit,
        events: &[ReelAssetEvent],
    ) -> Result<(), AppError> {
        let state = ReelAssetState {
            asset: asset.clone(),
            deposit: deposit.clone(),
            events: events.to_vec(),
        };
        validate_new_state(&state)?;
        sqlx::query(
            "INSERT INTO reel_assets (id, tenant_id, organization_id, asset_code, specification, \
             owner_partner_id, deposit_amount, status, open_loan_id, deposit_balance, \
             deposit_received_total, deposit_refunded_total, deposit_forfeited_total, version, \
             created_at, updated_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16)",
        )
        .bind(asset.id)
        .bind(asset.tenant_id)
        .bind(asset.organization_id)
        .bind(&asset.asset_code)
        .bind(&asset.specification)
        .bind(asset.owner_partner_id)
        .bind(asset.deposit_amount.value())
        .bind(asset.status.as_code())
        .bind(asset.open_loan_id)
        .bind(deposit.balance.value())
        .bind(deposit.received_total.value())
        .bind(deposit.refunded_total.value())
        .bind(deposit.forfeited_total.value())
        .bind(asset.version)
        .bind(timestamp_text(asset.created_at)?)
        .bind(timestamp_text(asset.updated_at)?)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        for (offset, event) in events.iter().enumerate() {
            insert_reel_asset_event(self, event, appended_event_number(0, offset)?).await?;
        }
        Ok(())
    }

    async fn save_reel_asset(
        &mut self,
        state: &ReelAssetState,
        expected_version: i64,
    ) -> Result<(), AppError> {
        let current = self
            .lock_reel_asset(
                state.asset.tenant_id,
                state.asset.organization_id,
                state.asset.id,
            )
            .await?
            .ok_or_else(|| AppError::Conflict("盘具不存在或已越界".into()))?;
        if expected_version != current.asset.version
            || expected_version.checked_add(1) != Some(state.asset.version)
        {
            return Err(AppError::Conflict(format!(
                "盘具 {} 已被其他操作修改（期望版本 {expected_version}）",
                state.asset.id
            )));
        }
        validate_saved_state(&current, state)?;
        let result = sqlx::query(
            "UPDATE reel_assets SET status = $1, open_loan_id = $2, deposit_balance = $3, \
             deposit_received_total = $4, deposit_refunded_total = $5, deposit_forfeited_total = $6, \
             version = $7, updated_at = $8 WHERE tenant_id = $9 AND organization_id = $10 AND id = $11 AND version = $12",
        )
        .bind(state.asset.status.as_code())
        .bind(state.asset.open_loan_id)
        .bind(state.deposit.balance.value())
        .bind(state.deposit.received_total.value())
        .bind(state.deposit.refunded_total.value())
        .bind(state.deposit.forfeited_total.value())
        .bind(state.asset.version)
        .bind(timestamp_text(state.asset.updated_at)?)
        .bind(state.asset.tenant_id)
        .bind(state.asset.organization_id)
        .bind(state.asset.id)
        .bind(expected_version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() != 1 {
            return Err(AppError::Conflict(format!(
                "盘具 {} 已被其他操作修改（期望版本 {expected_version}）",
                state.asset.id
            )));
        }
        for (offset, event) in state.events[current.events.len()..].iter().enumerate() {
            insert_reel_asset_event(
                self,
                event,
                appended_event_number(current.events.len(), offset)?,
            )
            .await?;
        }
        Ok(())
    }

    async fn lock_reel_asset(
        &mut self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        asset_id: DocumentId,
    ) -> Result<Option<ReelAssetState>, AppError> {
        load_reel_asset_row_on(&mut self.tx, tenant_id, organization_id, asset_id, true).await
    }

    async fn lock_company_settings(
        &mut self,
        tenant_id: TenantId,
    ) -> Result<Option<CompanySettings>, AppError> {
        // 即使设置行尚不存在，也先锁租户行，避免两个启用事务都按默认版本 1 插入。
        let tenant: Option<(Uuid,)> =
            sqlx::query_as("SELECT id FROM tenants WHERE id = $1 FOR UPDATE")
                .bind(tenant_id)
                .fetch_optional(&mut *self.tx)
                .await
                .map_err(db_err)?;
        if tenant.is_none() {
            return Ok(None);
        }
        let row: Option<CompanySettingsRow> = sqlx::query_as(
            "SELECT tenant_id, reel_asset_lending, version FROM company_settings WHERE tenant_id = $1 FOR UPDATE",
        )
        .bind(tenant_id)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_err)?;
        Ok(row.map(CompanySettingsRow::into_settings))
    }

    async fn update_company_settings(
        &mut self,
        settings: &CompanySettings,
        expected_version: i64,
    ) -> Result<(), AppError> {
        if expected_version.checked_add(1) != Some(settings.version) {
            return Err(AppError::Conflict("企业设置版本必须严格递增".into()));
        }
        let result = sqlx::query(
            "INSERT INTO company_settings (tenant_id, reel_asset_lending, version) VALUES ($1, $2, $3) \
             ON CONFLICT (tenant_id) DO UPDATE SET reel_asset_lending = excluded.reel_asset_lending, \
             version = excluded.version WHERE company_settings.version = $4",
        )
        .bind(settings.tenant_id)
        .bind(settings.reel_asset_lending)
        .bind(settings.version)
        .bind(expected_version)
        .execute(&mut *self.tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() != 1 {
            return Err(AppError::Conflict("企业设置已被其他操作修改".into()));
        }
        Ok(())
    }

    async fn partner_exists(
        &mut self,
        tenant_id: TenantId,
        partner_id: PartnerId,
    ) -> Result<bool, AppError> {
        let exists: Option<(Uuid,)> =
            sqlx::query_as("SELECT id FROM business_partners WHERE tenant_id = $1 AND id = $2")
                .bind(tenant_id)
                .bind(partner_id)
                .fetch_optional(&mut *self.tx)
                .await
                .map_err(db_err)?;
        Ok(exists.is_some())
    }
}

async fn insert_reel_asset_event(
    tx: &mut PostgresTransaction,
    event: &ReelAssetEvent,
    event_no: i64,
) -> Result<(), AppError> {
    sqlx::query(
        "INSERT INTO reel_asset_events (id, event_no, asset_id, tenant_id, organization_id, loan_id, kind, \
         partner_id, amount, reason, actor_user_id, occurred_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
    )
    .bind(event.id)
    .bind(event_no)
    .bind(event.asset_id)
    .bind(event.tenant_id)
    .bind(event.organization_id)
    .bind(event.loan_id)
    .bind(event.kind.as_code())
    .bind(event.partner_id)
    .bind(event.amount.value())
    .bind(&event.reason)
    .bind(event.actor_user_id)
    .bind(timestamp_text(event.occurred_at)?)
    .execute(&mut *tx.tx)
    .await
    .map_err(db_err)?;
    Ok(())
}
