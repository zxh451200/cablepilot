use crate::domain::ids::{new_id, DocumentId, OrganizationId, PartnerId, TenantId, UserId};
use crate::domain::quantity::Money;
use crate::domain::reel_asset::{
    CompanySettings, ReelAsset, ReelAssetAction, ReelAssetDeposit, ReelAssetEvent,
    ReelAssetEventKind, ReelAssetState, ReelAssetStatus,
};
use crate::repository::{AuditEvent, Database, IdempotencyClaim, OutboxEvent, Transaction};
use crate::AppError;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use time::OffsetDateTime;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateReelAssetCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub actor_user_id: UserId,
    pub asset_code: String,
    pub specification: Option<String>,
    pub owner_partner_id: Option<PartnerId>,
    pub deposit_amount: Decimal,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReelAssetTransitionCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub actor_user_id: UserId,
    pub asset_id: DocumentId,
    pub action: ReelAssetAction,
    pub partner_id: Option<PartnerId>,
    pub reason: Option<String>,
    pub expected_version: i64,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateCompanySettingsCommand {
    pub tenant_id: TenantId,
    pub actor_user_id: UserId,
    pub reel_asset_lending: bool,
    pub expected_version: i64,
    pub idempotency_key: String,
}

#[derive(Clone)]
pub struct ReelAssetService {
    db: Arc<dyn Database>,
}

impl ReelAssetService {
    pub fn new(db: Arc<dyn Database>) -> Self {
        Self { db }
    }

    pub async fn settings(&self, tenant_id: TenantId) -> Result<CompanySettings, AppError> {
        self.db.get_company_settings(tenant_id).await
    }

    pub async fn update_settings(
        &self,
        command: UpdateCompanySettingsCommand,
    ) -> Result<CompanySettings, AppError> {
        validate_key(&command.idempotency_key)?;
        let mut tx = self.db.begin().await?;
        if let Some(settings) = replay::<UpdateCompanySettingsCommand, CompanySettings>(
            &mut tx,
            &command,
            command.tenant_id,
            &command.idempotency_key,
        )
        .await?
        {
            return Ok(settings);
        }
        let mut settings = tx
            .lock_company_settings(command.tenant_id)
            .await?
            .unwrap_or_else(|| CompanySettings::disabled(command.tenant_id));
        if settings.version != command.expected_version {
            return Err(AppError::Conflict(
                "企业设置版本已变化，请刷新后重试".into(),
            ));
        }
        settings.reel_asset_lending = command.reel_asset_lending;
        settings.version += 1;
        tx.update_company_settings(&settings, command.expected_version)
            .await?;
        audit(
            &mut tx,
            command.tenant_id,
            command.actor_user_id,
            settings.tenant_id,
            "company_settings.updated",
            &settings,
        )
        .await?;
        save_replay(
            &mut tx,
            command.tenant_id,
            &command.idempotency_key,
            &settings,
        )
        .await?;
        tx.commit().await?;
        Ok(settings)
    }

    pub async fn create(
        &self,
        command: CreateReelAssetCommand,
    ) -> Result<ReelAssetState, AppError> {
        validate_key(&command.idempotency_key)?;
        let mut tx = self.db.begin().await?;
        if let Some(state) = replay::<CreateReelAssetCommand, ReelAssetState>(
            &mut tx,
            &command,
            command.tenant_id,
            &command.idempotency_key,
        )
        .await?
        {
            return Ok(state);
        }
        require_enabled(&mut tx, command.tenant_id).await?;
        if let Some(partner_id) = command.owner_partner_id {
            require_partner(&mut tx, command.tenant_id, partner_id).await?;
        }
        let asset = ReelAsset::new(
            command.tenant_id,
            command.organization_id,
            &command.asset_code,
            command.specification,
            command.owner_partner_id,
            Money::new(command.deposit_amount, "deposit_amount")?,
        )?;
        // created 事件复用资产创建时间：存储层把时间戳写成 TEXT，SQLite 触发器用
        // 字符串比较 occurred_at < created_at；两次独立 now_utc() 的精度差异会让
        // 字符串比较与服务层的 OffsetDateTime 比较不一致，偶发拒绝合法创建事件。
        let mut created_event = ReelAssetEvent::new(
            &asset,
            ReelAssetEventKind::Created,
            None,
            asset.owner_partner_id,
            Money::ZERO,
            None,
            command.actor_user_id,
        );
        created_event.occurred_at = asset.created_at;
        let state = ReelAssetState {
            asset: asset.clone(),
            deposit: ReelAssetDeposit::empty(asset.id),
            events: vec![created_event],
        };
        tx.insert_reel_asset(&state.asset, &state.deposit, &state.events)
            .await?;
        audit(
            &mut tx,
            command.tenant_id,
            command.actor_user_id,
            asset.id,
            "reel_asset.created",
            &asset,
        )
        .await?;
        save_replay(&mut tx, command.tenant_id, &command.idempotency_key, &state).await?;
        tx.commit().await?;
        Ok(state)
    }

    pub async fn transition(
        &self,
        command: ReelAssetTransitionCommand,
    ) -> Result<ReelAssetState, AppError> {
        validate_key(&command.idempotency_key)?;
        let mut tx = self.db.begin().await?;
        if let Some(state) = replay::<ReelAssetTransitionCommand, ReelAssetState>(
            &mut tx,
            &command,
            command.tenant_id,
            &command.idempotency_key,
        )
        .await?
        {
            return Ok(state);
        }
        // 停用企业只禁止"新增占用"（借出）；归还/遗失/报废是存量结清动作，
        // 必须继续放行，否则已收押金无法退还、盘具状态与押金台账永久失衡。
        if command.action == ReelAssetAction::Lend {
            require_enabled(&mut tx, command.tenant_id).await?;
        }
        let mut state = tx
            .lock_reel_asset(command.tenant_id, command.organization_id, command.asset_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("盘具 {}", command.asset_id)))?;
        if state.asset.version != command.expected_version {
            return Err(AppError::Conflict("盘具版本已变化，请刷新后重试".into()));
        }
        let reason = command
            .reason
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let loan_id = state.asset.open_loan_id;
        match command.action {
            ReelAssetAction::Lend => {
                let partner_id = command
                    .partner_id
                    .ok_or_else(|| AppError::Validation("借出盘具必须指定往来单位".into()))?;
                require_partner(&mut tx, command.tenant_id, partner_id).await?;
                if state.asset.status != ReelAssetStatus::Available
                    || state.asset.open_loan_id.is_some()
                    || !state.deposit.balance.is_zero()
                {
                    return Err(AppError::Conflict("盘具当前不可借出".into()));
                }
                state.asset.status = ReelAssetStatus::Lent;
                state.asset.open_loan_id = Some(new_id());
                state.deposit.receive(state.asset.deposit_amount)?;
                let open_loan_id = state.asset.open_loan_id;
                let deposit_amount = state.asset.deposit_amount;
                push_event(
                    &mut state,
                    ReelAssetEventKind::Lent,
                    open_loan_id,
                    Some(partner_id),
                    Money::ZERO,
                    reason,
                    command.actor_user_id,
                );
                if !state.asset.deposit_amount.is_zero() {
                    push_event(
                        &mut state,
                        ReelAssetEventKind::DepositReceived,
                        open_loan_id,
                        Some(partner_id),
                        deposit_amount,
                        None,
                        command.actor_user_id,
                    );
                }
                Some(partner_id)
            }
            ReelAssetAction::Return => {
                if state.asset.status != ReelAssetStatus::Lent {
                    return Err(AppError::Conflict("只有借出的盘具可以归还".into()));
                }
                let partner_id = state
                    .events
                    .iter()
                    .rev()
                    .find(|event| event.kind == ReelAssetEventKind::Lent)
                    .and_then(|event| event.partner_id)
                    .ok_or_else(|| AppError::Storage("借出盘具缺少原借入单位".into()))?;
                let refund = state.deposit.refund()?;
                state.asset.status = ReelAssetStatus::Available;
                push_event(
                    &mut state,
                    ReelAssetEventKind::Returned,
                    loan_id,
                    Some(partner_id),
                    Money::ZERO,
                    reason,
                    command.actor_user_id,
                );
                if !refund.is_zero() {
                    push_event(
                        &mut state,
                        ReelAssetEventKind::DepositRefunded,
                        loan_id,
                        Some(partner_id),
                        refund,
                        None,
                        command.actor_user_id,
                    );
                }
                state.asset.open_loan_id = None;
                Some(partner_id)
            }
            ReelAssetAction::Lose => {
                if state.asset.status != ReelAssetStatus::Lent || reason.is_none() {
                    return Err(AppError::Validation("遗失借出盘具必须填写原因".into()));
                }
                let partner_id = require_open_partner(&state)?;
                let forfeited = state.deposit.forfeit()?;
                state.asset.status = ReelAssetStatus::Lost;
                push_event(
                    &mut state,
                    ReelAssetEventKind::Lost,
                    loan_id,
                    Some(partner_id),
                    Money::ZERO,
                    reason,
                    command.actor_user_id,
                );
                if !forfeited.is_zero() {
                    push_event(
                        &mut state,
                        ReelAssetEventKind::DepositForfeited,
                        loan_id,
                        Some(partner_id),
                        forfeited,
                        None,
                        command.actor_user_id,
                    );
                }
                state.asset.open_loan_id = None;
                Some(partner_id)
            }
            ReelAssetAction::Scrap => {
                if !matches!(
                    state.asset.status,
                    ReelAssetStatus::Available | ReelAssetStatus::Lent
                ) || reason.is_none()
                {
                    return Err(AppError::Validation("报废盘具必须可报废且填写原因".into()));
                }
                let partner_id = if state.asset.status == ReelAssetStatus::Lent {
                    Some(require_open_partner(&state)?)
                } else {
                    None
                };
                let forfeited = state.deposit.forfeit()?;
                state.asset.status = ReelAssetStatus::Scrapped;
                let event_partner_id = partner_id.or(state.asset.owner_partner_id);
                push_event(
                    &mut state,
                    ReelAssetEventKind::Scrapped,
                    loan_id,
                    event_partner_id,
                    Money::ZERO,
                    reason,
                    command.actor_user_id,
                );
                if !forfeited.is_zero() {
                    push_event(
                        &mut state,
                        ReelAssetEventKind::DepositForfeited,
                        loan_id,
                        event_partner_id,
                        forfeited,
                        None,
                        command.actor_user_id,
                    );
                }
                state.asset.open_loan_id = None;
                event_partner_id
            }
        };
        state.asset.version += 1;
        state.asset.updated_at = OffsetDateTime::now_utc();
        tx.save_reel_asset(&state, command.expected_version).await?;
        audit(
            &mut tx,
            command.tenant_id,
            command.actor_user_id,
            state.asset.id,
            &format!("reel_asset.{}", command.action.event_kind().as_code()),
            &state.asset,
        )
        .await?;
        save_replay(&mut tx, command.tenant_id, &command.idempotency_key, &state).await?;
        tx.commit().await?;
        Ok(state)
    }

    pub async fn get(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        asset_id: DocumentId,
    ) -> Result<ReelAssetState, AppError> {
        self.db
            .get_reel_asset(tenant_id, organization_id, asset_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("盘具 {asset_id}")))
    }

    pub async fn list(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
    ) -> Result<Vec<ReelAssetState>, AppError> {
        self.db.list_reel_assets(tenant_id, organization_id).await
    }
}

fn require_open_partner(state: &ReelAssetState) -> Result<PartnerId, AppError> {
    state
        .events
        .iter()
        .rev()
        .find(|event| event.kind == ReelAssetEventKind::Lent)
        .and_then(|event| event.partner_id)
        .ok_or_else(|| AppError::Storage("借出盘具缺少原借入单位".into()))
}

fn push_event(
    state: &mut ReelAssetState,
    kind: ReelAssetEventKind,
    loan_id: Option<DocumentId>,
    partner_id: Option<PartnerId>,
    amount: Money,
    reason: Option<String>,
    actor_user_id: UserId,
) {
    state.events.push(ReelAssetEvent::new(
        &state.asset,
        kind,
        loan_id,
        partner_id,
        amount,
        reason,
        actor_user_id,
    ));
}

async fn require_enabled(
    tx: &mut Box<dyn Transaction>,
    tenant_id: TenantId,
) -> Result<(), AppError> {
    let settings = tx
        .lock_company_settings(tenant_id)
        .await?
        .unwrap_or_else(|| CompanySettings::disabled(tenant_id));
    if !settings.reel_asset_lending {
        return Err(AppError::Forbidden("企业尚未启用盘具借还与押金".into()));
    }
    Ok(())
}

async fn require_partner(
    tx: &mut Box<dyn Transaction>,
    tenant_id: TenantId,
    partner_id: PartnerId,
) -> Result<(), AppError> {
    if tx.partner_exists(tenant_id, partner_id).await? {
        Ok(())
    } else {
        Err(AppError::Validation(
            "往来单位不存在或不属于当前企业".into(),
        ))
    }
}

fn validate_key(key: &str) -> Result<(), AppError> {
    let key = key.trim();
    if key.is_empty() || key.chars().count() > 200 {
        return Err(AppError::Validation(
            "幂等键不能为空且不能超过 200 字符".into(),
        ));
    }
    Ok(())
}

async fn replay<T: Serialize, R: for<'de> Deserialize<'de>>(
    tx: &mut Box<dyn Transaction>,
    command: &T,
    tenant_id: TenantId,
    key: &str,
) -> Result<Option<R>, AppError> {
    match tx
        .claim_idempotency(tenant_id, key, &request_hash(command)?)
        .await?
    {
        IdempotencyClaim::New => Ok(None),
        IdempotencyClaim::Replay(json) => serde_json::from_str(&json)
            .map(Some)
            .map_err(|error| AppError::Storage(format!("盘具幂等响应无法解析：{error}"))),
    }
}

async fn save_replay<T: Serialize>(
    tx: &mut Box<dyn Transaction>,
    tenant_id: TenantId,
    key: &str,
    response: &T,
) -> Result<(), AppError> {
    let response = serde_json::to_string(response)
        .map_err(|error| AppError::Storage(format!("盘具响应序列化失败：{error}")))?;
    tx.save_idempotency_response(tenant_id, key, &response)
        .await
}

async fn audit<T: Serialize>(
    tx: &mut Box<dyn Transaction>,
    tenant_id: TenantId,
    actor_user_id: UserId,
    target_id: DocumentId,
    action: &str,
    payload: &T,
) -> Result<(), AppError> {
    let detail =
        serde_json::to_value(payload).map_err(|error| AppError::Storage(error.to_string()))?;
    let now = OffsetDateTime::now_utc();
    tx.append_audit(&AuditEvent {
        id: new_id(),
        tenant_id,
        actor_user_id: Some(actor_user_id),
        action: action.into(),
        target_type: if action.starts_with("company_settings") {
            "company_settings"
        } else {
            "reel_asset"
        }
        .into(),
        target_id,
        detail: detail.clone(),
        occurred_at: now,
    })
    .await?;
    tx.append_outbox(&OutboxEvent {
        id: new_id(),
        tenant_id,
        event_type: action.into(),
        payload: detail,
        created_at: now,
    })
    .await
}

fn request_hash<T: Serialize>(command: &T) -> Result<String, AppError> {
    let bytes = serde_json::to_vec(command)
        .map_err(|error| AppError::Storage(format!("盘具请求序列化失败：{error}")))?;
    Ok(hex::encode(Sha256::digest(bytes)))
}
