//! 盘具借还与押金的双数据库共用契约。

use super::{d, Database};
use cablepilot_core::domain::ids::{new_id, OrganizationId, PartnerId, TenantId, UserId};
use cablepilot_core::domain::master::Company;
use cablepilot_core::domain::partner::PartnerType;
use cablepilot_core::domain::quantity::Money;
use cablepilot_core::domain::reel_asset::{
    CompanySettings, ReelAssetAction, ReelAssetEvent, ReelAssetEventKind, ReelAssetState,
    ReelAssetStatus,
};
use cablepilot_core::services::reel_asset::{
    CreateReelAssetCommand, ReelAssetService, ReelAssetTransitionCommand,
    UpdateCompanySettingsCommand,
};
use cablepilot_core::services::{PartnerService, SetupService};
use cablepilot_core::AppError;
use rust_decimal::Decimal;
use std::sync::Arc;
use time::OffsetDateTime;
use uuid::Uuid;

struct Context {
    db: Arc<dyn Database>,
    service: ReelAssetService,
    tenant_id: TenantId,
    organization_id: OrganizationId,
    partner_id: PartnerId,
    actor_user_id: UserId,
}

async fn context(db: Arc<dyn Database>, name: &str) -> Context {
    let company = SetupService::new(db.clone())
        .create_company(name)
        .await
        .unwrap();
    let partner = PartnerService::new(db.clone())
        .create_partner(
            company.tenant_id,
            &format!("PARTNER-{}", Uuid::now_v7()),
            PartnerType::Customer,
            "盘具借入单位",
            "盘具借入单位",
            None,
            None,
            None,
            0,
            Decimal::ZERO,
        )
        .await
        .unwrap();
    let db_service = db.clone();
    Context {
        db,
        service: ReelAssetService::new(db_service),
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        partner_id: partner.id,
        actor_user_id: Uuid::now_v7(),
    }
}

fn create_command(ctx: &Context, code: &str, deposit: &str) -> CreateReelAssetCommand {
    CreateReelAssetCommand {
        tenant_id: ctx.tenant_id,
        organization_id: ctx.organization_id,
        actor_user_id: ctx.actor_user_id,
        asset_code: code.into(),
        specification: Some("标准木盘".into()),
        owner_partner_id: Some(ctx.partner_id),
        deposit_amount: d(deposit),
        idempotency_key: format!("create-{}-{}", code, Uuid::now_v7()),
    }
}

fn transition_command(
    ctx: &Context,
    state: &ReelAssetState,
    action: ReelAssetAction,
    reason: Option<&str>,
) -> ReelAssetTransitionCommand {
    ReelAssetTransitionCommand {
        tenant_id: ctx.tenant_id,
        organization_id: ctx.organization_id,
        actor_user_id: ctx.actor_user_id,
        asset_id: state.asset.id,
        action,
        partner_id: (action == ReelAssetAction::Lend).then_some(ctx.partner_id),
        reason: reason.map(str::to_string),
        expected_version: state.asset.version,
        idempotency_key: format!("transition-{}-{}", state.asset.id, Uuid::now_v7()),
    }
}

async fn enable(ctx: &Context) -> CompanySettings {
    let current = ctx.service.settings(ctx.tenant_id).await.unwrap();
    let command = UpdateCompanySettingsCommand {
        tenant_id: ctx.tenant_id,
        actor_user_id: ctx.actor_user_id,
        reel_asset_lending: true,
        expected_version: current.version,
        idempotency_key: format!("enable-{}", Uuid::now_v7()),
    };
    let enabled = ctx.service.update_settings(command.clone()).await.unwrap();
    assert!(enabled.reel_asset_lending);
    assert_eq!(enabled.version, current.version + 1);
    assert_eq!(ctx.service.update_settings(command).await.unwrap(), enabled);
    enabled
}

fn assert_conserved(state: &ReelAssetState) {
    let deposit = &state.deposit;
    assert_eq!(deposit.asset_id, state.asset.id);
    assert_eq!(
        deposit.received_total.value(),
        deposit.balance.value() + deposit.refunded_total.value() + deposit.forfeited_total.value()
    );
    if state.asset.status == ReelAssetStatus::Lent {
        assert!(state.asset.open_loan_id.is_some());
        assert_eq!(deposit.balance.value(), state.asset.deposit_amount.value());
    } else {
        assert!(state.asset.open_loan_id.is_none());
        assert!(deposit.balance.is_zero());
    }
    for (kind, total) in [
        (ReelAssetEventKind::DepositReceived, deposit.received_total),
        (ReelAssetEventKind::DepositRefunded, deposit.refunded_total),
        (
            ReelAssetEventKind::DepositForfeited,
            deposit.forfeited_total,
        ),
    ] {
        assert_eq!(
            state
                .events
                .iter()
                .filter(|event| event.kind == kind)
                .fold(Money::ZERO, |sum, event| sum + event.amount),
            total
        );
    }
}

fn assert_appended(previous: &ReelAssetState, next: &ReelAssetState) {
    assert!(next.events.starts_with(&previous.events));
    assert!(next.events.len() > previous.events.len());
    assert_conserved(next);
}

fn assert_migration_guards() {
    for migration in [
        include_str!("../../migrations/sqlite/0047_reel_asset_lending.sql"),
        include_str!("../../migrations/postgres/0047_reel_asset_lending.sql"),
    ] {
        assert!(migration.contains("CREATE TABLE company_settings"));
        assert!(migration.contains("CREATE TABLE reel_assets"));
        assert!(migration.contains("CREATE TABLE reel_asset_events"));
        assert!(migration.contains("UNIQUE (tenant_id, organization_id, asset_code)"));
        assert!(migration.contains("deposit_received_total"));
        assert!(migration.contains("event_no"));
        assert!(migration.contains("MAX(event.event_no), 0) + 1"));
        assert!(migration.contains("identity and audit fields are immutable"));
        assert!(migration.contains("invalid reel asset status, loan or deposit transition"));
        assert!(migration.contains("reel_asset_events_append_only_update"));
        assert!(migration.contains("reel_asset_events_append_only_delete"));
        assert!(migration.contains("reel asset events are append-only"));
        assert!(migration.contains("deposit_forfeited"));
        assert!(migration.contains("event.kind IN ('lost','scrapped')"));
        assert!(migration.contains("event.kind = 'returned'"));
        assert!(migration.contains("event.kind = 'lent'"));
    }
    let sqlite = include_str!("../../src/sqlite.rs");
    assert!(sqlite.contains("begin_with(\"BEGIN IMMEDIATE\")"));
    let sqlite_repository = include_str!("../../src/reel_asset_sqlite.rs");
    assert!(sqlite_repository.contains("begin_with(\"BEGIN\")"));
    assert!(sqlite_repository.contains("validate_appended_events(current)"));
    let postgres = include_str!("../../src/reel_asset_postgres.rs");
    let asset_lock = postgres
        .split_once("async fn lock_reel_asset(")
        .unwrap()
        .1
        .split_once("async fn lock_company_settings(")
        .unwrap()
        .0;
    // 行锁 SQL 已提取到共享加载函数，lock_reel_asset 通过 for_update=true 启用它。
    assert!(asset_lock.contains("load_reel_asset_row_on("));
    assert!(asset_lock.contains("asset_id, true)"));
    let row_loader = postgres
        .split_once("async fn load_reel_asset_row_on(")
        .unwrap()
        .1
        .split_once("fn same_asset_identity(")
        .unwrap()
        .0;
    assert!(row_loader.contains("FOR UPDATE"));
    assert!(row_loader.contains("fetch_optional(&mut *conn)"));
    assert!(postgres.contains("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY"));
    assert!(postgres.contains("validate_appended_events(current)"));
    let settings_lock = postgres
        .split_once("async fn lock_company_settings(")
        .unwrap()
        .1
        .split_once("async fn update_company_settings(")
        .unwrap()
        .0;
    assert!(settings_lock.contains("FOR UPDATE"));
    assert!(settings_lock.contains("fetch_optional(&mut *self.tx)"));
}

/// SQLite 与 PostgreSQL 必须表现出相同的开关、幂等、借还、押金和隔离语义。
pub async fn reel_asset_storage_contract(db: Arc<dyn Database>) {
    // 迁移文本契约确保两库都声明了数据库级只追加、不可变审计和守恒约束。
    assert_migration_guards();
    let ctx = context(db, "盘具借还契约测试公司").await;

    // 默认关闭：创建和借出都被拒绝，启用后设置幂等重放且版本冲突可见。
    let disabled = ctx.service.settings(ctx.tenant_id).await.unwrap();
    assert_eq!(disabled, CompanySettings::disabled(ctx.tenant_id));
    let blocked_create = create_command(&ctx, "DISABLED-001", "100");
    assert!(matches!(
        ctx.service.create(blocked_create).await,
        Err(AppError::Forbidden(_))
    ));
    let enabled = enable(&ctx).await;
    let stale_settings = UpdateCompanySettingsCommand {
        tenant_id: ctx.tenant_id,
        actor_user_id: ctx.actor_user_id,
        reel_asset_lending: false,
        expected_version: disabled.version,
        idempotency_key: format!("stale-settings-{}", Uuid::now_v7()),
    };
    assert!(matches!(
        ctx.service.update_settings(stale_settings).await,
        Err(AppError::Conflict(_))
    ));
    assert_eq!(ctx.service.settings(ctx.tenant_id).await.unwrap(), enabled);

    // 创建、读取、列表、编码唯一与请求幂等。
    let create = create_command(&ctx, "ASSET-RETURN-001", "100.25");
    let created = ctx.service.create(create.clone()).await.unwrap();
    assert_eq!(created.asset.asset_code, "ASSET-RETURN-001");
    assert_eq!(created.asset.status, ReelAssetStatus::Available);
    assert_eq!(created.asset.version, 1);
    assert_eq!(created.asset.owner_partner_id, Some(ctx.partner_id));
    assert_eq!(created.events.len(), 1);
    assert_eq!(created.events[0].kind, ReelAssetEventKind::Created);
    assert_conserved(&created);
    assert_eq!(
        ctx.service
            .get(ctx.tenant_id, ctx.organization_id, created.asset.id)
            .await
            .unwrap(),
        created
    );
    assert_eq!(
        ctx.service
            .list(ctx.tenant_id, ctx.organization_id)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(ctx.service.create(create.clone()).await.unwrap(), created);
    let mut changed_create = create.clone();
    changed_create.asset_code = "ASSET-RETURN-CHANGED".into();
    assert!(matches!(
        ctx.service.create(changed_create).await,
        Err(AppError::Conflict(_))
    ));
    let duplicate_code = create_command(&ctx, "ASSET-RETURN-001", "200");
    assert!(matches!(
        ctx.service.create(duplicate_code).await,
        Err(AppError::Conflict(_))
    ));
    assert!(ctx
        .db
        .partner_exists(ctx.tenant_id, ctx.partner_id)
        .await
        .unwrap());
    assert!(!ctx
        .db
        .partner_exists(ctx.tenant_id, new_id())
        .await
        .unwrap());

    // 借出收取押金；幂等重放不增加事件，旧版本冲突不改变聚合。
    let lend = transition_command(&ctx, &created, ReelAssetAction::Lend, None);
    let lent = ctx.service.transition(lend.clone()).await.unwrap();
    assert_appended(&created, &lent);
    assert_eq!(lent.asset.status, ReelAssetStatus::Lent);
    assert_eq!(lent.asset.version, 2);
    assert_eq!(lent.deposit.balance.value(), d("100.25"));
    assert_eq!(lent.deposit.received_total.value(), d("100.25"));
    let loan_id = lent.asset.open_loan_id.unwrap();
    assert_eq!(lent.events[1].kind, ReelAssetEventKind::Lent);
    assert_eq!(lent.events[2].kind, ReelAssetEventKind::DepositReceived);
    assert!(lent.events[1..]
        .iter()
        .all(|event| event.loan_id == Some(loan_id)));
    assert_eq!(ctx.service.transition(lend.clone()).await.unwrap(), lent);
    let mut changed_lend = lend.clone();
    changed_lend.partner_id = Some(new_id());
    assert!(matches!(
        ctx.service.transition(changed_lend).await,
        Err(AppError::Conflict(_))
    ));
    let mut stale_lend = transition_command(&ctx, &created, ReelAssetAction::Lend, None);
    stale_lend.partner_id = Some(new_id());
    assert!(matches!(
        ctx.service.transition(stale_lend).await,
        Err(AppError::Conflict(_))
    ));
    assert_eq!(
        ctx.service
            .get(ctx.tenant_id, ctx.organization_id, created.asset.id)
            .await
            .unwrap(),
        lent
    );

    // 归还应退全部押金，借次保留在归还款事件中，累计额守恒。
    let return_command =
        transition_command(&ctx, &lent, ReelAssetAction::Return, Some("施工完毕归还"));
    let returned = ctx
        .service
        .transition(return_command.clone())
        .await
        .unwrap();
    assert_appended(&lent, &returned);
    assert_eq!(returned.asset.status, ReelAssetStatus::Available);
    assert_eq!(returned.asset.version, 3);
    assert!(returned.asset.open_loan_id.is_none());
    assert!(returned.deposit.balance.is_zero());
    assert_eq!(returned.deposit.refunded_total.value(), d("100.25"));
    assert!(returned.deposit.forfeited_total.is_zero());
    assert_eq!(returned.events[3].kind, ReelAssetEventKind::Returned);
    assert_eq!(returned.events[4].kind, ReelAssetEventKind::DepositRefunded);
    assert!(returned.events[3..]
        .iter()
        .all(|event| event.loan_id == Some(loan_id)));
    assert_eq!(
        ctx.service.transition(return_command).await.unwrap(),
        returned
    );

    // 遗失必须填写原因，随后没收全部押金并进入终态。
    let loss_created = ctx
        .service
        .create(create_command(&ctx, "ASSET-LOST-001", "50"))
        .await
        .unwrap();
    let loss_lent = ctx
        .service
        .transition(transition_command(
            &ctx,
            &loss_created,
            ReelAssetAction::Lend,
            None,
        ))
        .await
        .unwrap();
    assert!(matches!(
        ctx.service
            .transition(transition_command(
                &ctx,
                &loss_lent,
                ReelAssetAction::Lose,
                None
            ))
            .await,
        Err(AppError::Validation(_))
    ));
    let lost = ctx
        .service
        .transition(transition_command(
            &ctx,
            &loss_lent,
            ReelAssetAction::Lose,
            Some("现场确认遗失"),
        ))
        .await
        .unwrap();
    assert_appended(&loss_lent, &lost);
    assert_eq!(lost.asset.status, ReelAssetStatus::Lost);
    assert!(lost.asset.open_loan_id.is_none());
    assert!(lost.deposit.balance.is_zero());
    assert_eq!(lost.deposit.forfeited_total.value(), d("50"));
    assert_eq!(
        lost.events.last().unwrap().kind,
        ReelAssetEventKind::DepositForfeited
    );

    // 可用盘具直接报废不产生押金；借出盘具报废则没收其余押金。
    let scrap_created = ctx
        .service
        .create(create_command(&ctx, "ASSET-SCRAP-001", "75"))
        .await
        .unwrap();
    let scrapped = ctx
        .service
        .transition(transition_command(
            &ctx,
            &scrap_created,
            ReelAssetAction::Scrap,
            Some("老化报废"),
        ))
        .await
        .unwrap();
    assert_appended(&scrap_created, &scrapped);
    assert_eq!(scrapped.asset.status, ReelAssetStatus::Scrapped);
    assert!(scrapped.deposit.received_total.is_zero());
    assert!(scrapped.deposit.forfeited_total.is_zero());

    let scrap_loan_created = ctx
        .service
        .create(create_command(&ctx, "ASSET-SCRAP-LOAN-001", "80"))
        .await
        .unwrap();
    let scrap_loan_lent = ctx
        .service
        .transition(transition_command(
            &ctx,
            &scrap_loan_created,
            ReelAssetAction::Lend,
            None,
        ))
        .await
        .unwrap();
    let scrap_loan = ctx
        .service
        .transition(transition_command(
            &ctx,
            &scrap_loan_lent,
            ReelAssetAction::Scrap,
            Some("借出期间报废"),
        ))
        .await
        .unwrap();
    assert_appended(&scrap_loan_lent, &scrap_loan);
    assert_eq!(scrap_loan.asset.status, ReelAssetStatus::Scrapped);
    assert_eq!(scrap_loan.deposit.forfeited_total.value(), d("80"));
    assert!(scrap_loan.events[scrap_loan_lent.events.len()..]
        .iter()
        .all(|event| event.loan_id == scrap_loan_lent.asset.open_loan_id));

    let mut tx = ctx.db.begin().await.unwrap();
    let mut missing_deposit = scrap_loan_lent.clone();
    missing_deposit.asset.status = ReelAssetStatus::Scrapped;
    missing_deposit.asset.open_loan_id = None;
    missing_deposit.asset.version += 1;
    missing_deposit.asset.updated_at = OffsetDateTime::now_utc();
    missing_deposit.deposit.forfeit().unwrap();
    missing_deposit.events.push(ReelAssetEvent::new(
        &missing_deposit.asset,
        ReelAssetEventKind::Scrapped,
        scrap_loan_lent.asset.open_loan_id,
        Some(ctx.partner_id),
        Money::ZERO,
        Some("漏记没收押金".into()),
        ctx.actor_user_id,
    ));
    assert!(matches!(
        tx.save_reel_asset(&missing_deposit, scrap_loan_lent.asset.version)
            .await,
        Err(AppError::Conflict(_))
    ));
    drop(tx);

    let mut tx = ctx.db.begin().await.unwrap();
    let mut broken_lineage = scrap_loan_lent.clone();
    broken_lineage.asset.status = ReelAssetStatus::Scrapped;
    broken_lineage.asset.open_loan_id = None;
    broken_lineage.asset.version += 1;
    broken_lineage.asset.updated_at = OffsetDateTime::now_utc();
    let wrong_loan_id = new_id();
    broken_lineage.events.push(ReelAssetEvent::new(
        &broken_lineage.asset,
        ReelAssetEventKind::Scrapped,
        Some(wrong_loan_id),
        Some(ctx.partner_id),
        Money::ZERO,
        Some("错误借次".into()),
        ctx.actor_user_id,
    ));
    let forfeited = broken_lineage.deposit.forfeit().unwrap();
    broken_lineage.events.push(ReelAssetEvent::new(
        &broken_lineage.asset,
        ReelAssetEventKind::DepositForfeited,
        Some(wrong_loan_id),
        Some(ctx.partner_id),
        forfeited,
        None,
        ctx.actor_user_id,
    ));
    assert!(matches!(
        tx.save_reel_asset(&broken_lineage, scrap_loan_lent.asset.version)
            .await,
        Err(AppError::Conflict(_))
    ));
    drop(tx);

    // 零押金借还仍记录借次，但不伪造收款或退款事件。
    let zero_created = ctx
        .service
        .create(create_command(&ctx, "ASSET-ZERO-001", "0"))
        .await
        .unwrap();
    let zero_lent = ctx
        .service
        .transition(transition_command(
            &ctx,
            &zero_created,
            ReelAssetAction::Lend,
            None,
        ))
        .await
        .unwrap();
    let zero_returned = ctx
        .service
        .transition(transition_command(
            &ctx,
            &zero_lent,
            ReelAssetAction::Return,
            None,
        ))
        .await
        .unwrap();
    assert_appended(&zero_lent, &zero_returned);
    assert_eq!(zero_returned.events.len(), 3);
    assert_conserved(&zero_returned);

    // 跨租户、跨组织和不存在伙伴都不能读取或修改当前资产。
    let other_company = Company {
        tenant_id: new_id(),
        organization_id: new_id(),
        name: "另一盘具租户".into(),
    };
    let mut tx = ctx.db.begin().await.unwrap();
    tx.insert_company(&other_company).await.unwrap();
    tx.commit().await.unwrap();
    assert!(ctx
        .db
        .get_reel_asset(
            other_company.tenant_id,
            ctx.organization_id,
            returned.asset.id
        )
        .await
        .unwrap()
        .is_none());
    assert!(ctx
        .db
        .get_reel_asset(
            ctx.tenant_id,
            other_company.organization_id,
            returned.asset.id
        )
        .await
        .unwrap()
        .is_none());
    assert!(ctx
        .service
        .list(other_company.tenant_id, other_company.organization_id)
        .await
        .unwrap()
        .is_empty());
    assert!(matches!(
        ctx.service
            .get(
                other_company.tenant_id,
                ctx.organization_id,
                returned.asset.id
            )
            .await,
        Err(AppError::NotFound(_))
    ));
    let mut cross_tenant =
        transition_command(&ctx, &returned, ReelAssetAction::Scrap, Some("越界"));
    cross_tenant.tenant_id = other_company.tenant_id;
    assert!(matches!(
        ctx.service.transition(cross_tenant).await,
        Err(AppError::NotFound(_))
    ));
    let mut wrong_organization = create_command(&ctx, "ASSET-WRONG-ORG-001", "10");
    wrong_organization.organization_id = other_company.organization_id;
    assert!(ctx.service.create(wrong_organization).await.is_err());
    assert!(!ctx
        .db
        .partner_exists(other_company.tenant_id, ctx.partner_id)
        .await
        .unwrap());
    assert!(
        !ctx.service
            .settings(other_company.tenant_id)
            .await
            .unwrap()
            .reel_asset_lending
    );

    // 仓储拒绝改写历史、重复事件 ID 和不可变身份；失败后原聚合保持不变。
    let mut tx = ctx.db.begin().await.unwrap();
    let current = tx
        .lock_reel_asset(ctx.tenant_id, ctx.organization_id, returned.asset.id)
        .await
        .unwrap()
        .unwrap();
    let mut rewritten = current.clone();
    rewritten.events[0].reason = Some("篡改创建审计".into());
    rewritten.asset.status = ReelAssetStatus::Scrapped;
    rewritten.asset.version += 1;
    rewritten.asset.updated_at = OffsetDateTime::now_utc();
    rewritten.events.push(ReelAssetEvent::new(
        &rewritten.asset,
        ReelAssetEventKind::Scrapped,
        None,
        Some(ctx.partner_id),
        Money::ZERO,
        Some("报废".into()),
        ctx.actor_user_id,
    ));
    assert!(matches!(
        tx.save_reel_asset(&rewritten, current.asset.version).await,
        Err(AppError::Conflict(_))
    ));
    drop(tx);

    let mut tx = ctx.db.begin().await.unwrap();
    let current = tx
        .lock_reel_asset(ctx.tenant_id, ctx.organization_id, returned.asset.id)
        .await
        .unwrap()
        .unwrap();
    let mut duplicate = current.clone();
    duplicate.asset.status = ReelAssetStatus::Lent;
    duplicate.asset.open_loan_id = Some(new_id());
    duplicate.asset.version += 1;
    duplicate.asset.updated_at = OffsetDateTime::now_utc();
    duplicate
        .deposit
        .receive(duplicate.asset.deposit_amount)
        .unwrap();
    let mut duplicated_event = ReelAssetEvent::new(
        &duplicate.asset,
        ReelAssetEventKind::Lent,
        duplicate.asset.open_loan_id,
        Some(ctx.partner_id),
        Money::ZERO,
        None,
        ctx.actor_user_id,
    );
    duplicated_event.id = current.events[0].id;
    duplicate.events.push(duplicated_event);
    assert!(matches!(
        tx.save_reel_asset(&duplicate, current.asset.version).await,
        Err(AppError::Conflict(_))
    ));
    drop(tx);

    let mut tx = ctx.db.begin().await.unwrap();
    let current = tx
        .lock_reel_asset(ctx.tenant_id, ctx.organization_id, returned.asset.id)
        .await
        .unwrap()
        .unwrap();
    let mut immutable = current.clone();
    immutable.asset.asset_code = "MUTATED-CODE".into();
    immutable.asset.status = ReelAssetStatus::Scrapped;
    immutable.asset.version += 1;
    immutable.asset.updated_at = OffsetDateTime::now_utc();
    immutable.events.push(ReelAssetEvent::new(
        &immutable.asset,
        ReelAssetEventKind::Scrapped,
        None,
        Some(ctx.partner_id),
        Money::ZERO,
        Some("报废".into()),
        ctx.actor_user_id,
    ));
    assert!(matches!(
        tx.save_reel_asset(&immutable, current.asset.version).await,
        Err(AppError::Conflict(_))
    ));
    drop(tx);
    assert_eq!(
        ctx.service
            .get(ctx.tenant_id, ctx.organization_id, returned.asset.id)
            .await
            .unwrap(),
        returned
    );

    let states = ctx
        .service
        .list(ctx.tenant_id, ctx.organization_id)
        .await
        .unwrap();
    assert_eq!(states.len(), 5);
    for state in &states {
        assert_conserved(state);
    }

    // 不同幂等键并发借出同一版本时只能成功一次，不能形成双借或重复收押。
    let concurrent_created = ctx
        .service
        .create(create_command(&ctx, "ASSET-CONCURRENT-001", "12"))
        .await
        .unwrap();
    let first_lend = transition_command(&ctx, &concurrent_created, ReelAssetAction::Lend, None);
    let mut second_lend =
        transition_command(&ctx, &concurrent_created, ReelAssetAction::Lend, None);
    second_lend.idempotency_key = format!("concurrent-second-{}", Uuid::now_v7());
    let (first_result, second_result) = tokio::join!(
        ctx.service.transition(first_lend),
        ctx.service.transition(second_lend)
    );
    let mut successes = 0;
    let mut conflicts = 0;
    for result in [&first_result, &second_result] {
        match result {
            Ok(_) => successes += 1,
            Err(AppError::Conflict(_)) => conflicts += 1,
            Err(other) => panic!("并发借出返回非冲突错误：{other:?}"),
        }
    }
    assert_eq!((successes, conflicts), (1, 1));
    let concurrent_lent = ctx
        .service
        .get(
            ctx.tenant_id,
            ctx.organization_id,
            concurrent_created.asset.id,
        )
        .await
        .unwrap();
    assert_appended(&concurrent_created, &concurrent_lent);
    assert_eq!(concurrent_lent.asset.version, 2);
    assert_eq!(concurrent_lent.events.len(), 3);
    assert_eq!(concurrent_lent.deposit.received_total.value(), d("12"));
    let concurrent_loan_id = concurrent_lent.asset.open_loan_id.unwrap();
    assert!(concurrent_lent.events[1..]
        .iter()
        .all(|event| event.loan_id == Some(concurrent_loan_id)));

    // 同一幂等键并发重放只能返回同一聚合，不能重复追加借次或押金事件。
    let replay_created = ctx
        .service
        .create(create_command(&ctx, "ASSET-CONCURRENT-REPLAY-001", "9"))
        .await
        .unwrap();
    let replay_command = transition_command(&ctx, &replay_created, ReelAssetAction::Lend, None);
    let (first_replay, second_replay) = tokio::join!(
        ctx.service.transition(replay_command.clone()),
        ctx.service.transition(replay_command)
    );
    let first_replay = first_replay.unwrap();
    let second_replay = second_replay.unwrap();
    assert_eq!(first_replay, second_replay);
    let replay_persisted = ctx
        .service
        .get(ctx.tenant_id, ctx.organization_id, replay_created.asset.id)
        .await
        .unwrap();
    assert_eq!(replay_persisted, first_replay);
    assert_eq!(replay_persisted.asset.version, 2);
    assert_eq!(replay_persisted.events.len(), 3);
    assert_eq!(replay_persisted.deposit.received_total.value(), d("9"));

    // 启用后创建的资产在关闭开关时也必须拒绝借出，且保持原聚合不变。
    let gated_created = ctx
        .service
        .create(create_command(&ctx, "ASSET-DISABLED-TRANSITION-001", "5"))
        .await
        .unwrap();
    let current_settings = ctx.service.settings(ctx.tenant_id).await.unwrap();
    ctx.service
        .update_settings(UpdateCompanySettingsCommand {
            tenant_id: ctx.tenant_id,
            actor_user_id: ctx.actor_user_id,
            reel_asset_lending: false,
            expected_version: current_settings.version,
            idempotency_key: format!("disable-{}", Uuid::now_v7()),
        })
        .await
        .unwrap();
    assert!(matches!(
        ctx.service
            .transition(transition_command(
                &ctx,
                &gated_created,
                ReelAssetAction::Lend,
                None
            ))
            .await,
        Err(AppError::Forbidden(_))
    ));
    assert_eq!(
        ctx.service
            .get(ctx.tenant_id, ctx.organization_id, gated_created.asset.id)
            .await
            .unwrap(),
        gated_created
    );
}
