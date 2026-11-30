-- P0 盘具借还与押金：企业开关、资产聚合与只追加事件。
-- 押金负债投影内嵌在 reel_assets，与资产状态在同一行更新，避免父子投影漂移。

CREATE UNIQUE INDEX business_partners_tenant_id_id ON business_partners (tenant_id, id);

CREATE TABLE company_settings (
    tenant_id           BLOB PRIMARY KEY REFERENCES tenants(id),
    reel_asset_lending  INTEGER NOT NULL DEFAULT 0 CHECK (reel_asset_lending IN (0, 1)),
    version             INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1)
);

CREATE TABLE reel_assets (
    id                        BLOB PRIMARY KEY,
    tenant_id                 BLOB NOT NULL REFERENCES tenants(id),
    organization_id           BLOB NOT NULL,
    asset_code                TEXT NOT NULL CHECK (length(trim(asset_code)) > 0 AND length(asset_code) <= 80 AND asset_code = trim(asset_code)),
    specification             TEXT NULL CHECK (specification IS NULL OR (specification = trim(specification) AND length(trim(specification)) > 0)),
    owner_partner_id          BLOB NULL,
    deposit_amount_e6         INTEGER NOT NULL CHECK (deposit_amount_e6 >= 0),
    status                    TEXT NOT NULL CHECK (status IN ('available','lent','lost','scrapped')),
    open_loan_id              BLOB NULL,
    deposit_balance_e6        INTEGER NOT NULL DEFAULT 0 CHECK (deposit_balance_e6 >= 0),
    deposit_received_total_e6 INTEGER NOT NULL DEFAULT 0 CHECK (deposit_received_total_e6 >= 0),
    deposit_refunded_total_e6 INTEGER NOT NULL DEFAULT 0 CHECK (deposit_refunded_total_e6 >= 0),
    deposit_forfeited_total_e6 INTEGER NOT NULL DEFAULT 0 CHECK (deposit_forfeited_total_e6 >= 0),
    version                   INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1),
    created_at                TEXT NOT NULL,
    updated_at                TEXT NOT NULL CHECK (updated_at >= created_at),
    UNIQUE (tenant_id, organization_id, asset_code),
    UNIQUE (tenant_id, organization_id, id),
    CHECK ((status = 'lent' AND open_loan_id IS NOT NULL)
        OR (status IN ('available','lost','scrapped') AND open_loan_id IS NULL)),
    CHECK ((status = 'lent' AND deposit_balance_e6 = deposit_amount_e6)
        OR (status <> 'lent' AND deposit_balance_e6 = 0)),
    CHECK (deposit_received_total_e6 = deposit_balance_e6 + deposit_refunded_total_e6 + deposit_forfeited_total_e6),
    FOREIGN KEY (tenant_id, organization_id) REFERENCES organizations(tenant_id, id),
    FOREIGN KEY (tenant_id, owner_partner_id) REFERENCES business_partners(tenant_id, id)
);
CREATE INDEX idx_reel_assets_list ON reel_assets (tenant_id, organization_id, created_at, id);

CREATE TABLE reel_asset_events (
    id              BLOB PRIMARY KEY,
    event_no        INTEGER NOT NULL CHECK (event_no >= 1),
    asset_id        BLOB NOT NULL,
    tenant_id       BLOB NOT NULL,
    organization_id BLOB NOT NULL,
    loan_id         BLOB NULL,
    kind            TEXT NOT NULL CHECK (kind IN ('created','lent','returned','lost','scrapped','deposit_received','deposit_refunded','deposit_forfeited')),
    partner_id      BLOB NULL,
    amount_e6       INTEGER NOT NULL DEFAULT 0 CHECK (amount_e6 >= 0),
    reason          TEXT NULL CHECK (reason IS NULL OR length(trim(reason)) > 0),
    actor_user_id   BLOB NOT NULL,
    occurred_at     TEXT NOT NULL,
    CHECK (kind NOT IN ('lent','returned','lost','deposit_received','deposit_refunded','deposit_forfeited') OR loan_id IS NOT NULL),
    CHECK (kind NOT IN ('lost','scrapped') OR (reason IS NOT NULL AND length(trim(reason)) > 0)),
    UNIQUE (tenant_id, organization_id, asset_id, event_no),
    FOREIGN KEY (tenant_id, organization_id, asset_id)
        REFERENCES reel_assets(tenant_id, organization_id, id)
);
CREATE INDEX idx_reel_asset_events_asset ON reel_asset_events (tenant_id, organization_id, asset_id, event_no);

-- 身份、配置金额和创建审计不可变；状态、版本、时间和押金投影只能按生命周期前进。
CREATE TRIGGER company_settings_identity_immutable
BEFORE UPDATE OF tenant_id ON company_settings
BEGIN SELECT RAISE(ABORT, 'company settings tenant is immutable'); END;

CREATE TRIGGER reel_assets_identity_immutable
BEFORE UPDATE ON reel_assets
WHEN NEW.id IS NOT OLD.id
    OR NEW.tenant_id IS NOT OLD.tenant_id
    OR NEW.organization_id IS NOT OLD.organization_id
    OR NEW.asset_code IS NOT OLD.asset_code
    OR NEW.specification IS NOT OLD.specification
    OR NEW.owner_partner_id IS NOT OLD.owner_partner_id
    OR NEW.deposit_amount_e6 IS NOT OLD.deposit_amount_e6
    OR NEW.created_at IS NOT OLD.created_at
BEGIN SELECT RAISE(ABORT, 'reel asset identity and audit fields are immutable'); END;

CREATE TRIGGER reel_assets_transition_guard
BEFORE UPDATE ON reel_assets
WHEN NEW.version <> OLD.version + 1
    OR NEW.updated_at < OLD.updated_at
    OR NOT (
        (OLD.status = 'available' AND NEW.status = 'lent'
            AND OLD.open_loan_id IS NULL AND NEW.open_loan_id IS NOT NULL
            AND OLD.deposit_balance_e6 = 0 AND NEW.deposit_balance_e6 = NEW.deposit_amount_e6
            AND NEW.deposit_received_total_e6 = OLD.deposit_received_total_e6 + NEW.deposit_amount_e6
            AND NEW.deposit_refunded_total_e6 = OLD.deposit_refunded_total_e6
            AND NEW.deposit_forfeited_total_e6 = OLD.deposit_forfeited_total_e6)
        OR
        (OLD.status = 'available' AND NEW.status = 'scrapped'
            AND OLD.open_loan_id IS NULL AND NEW.open_loan_id IS NULL
            AND OLD.deposit_balance_e6 = 0 AND NEW.deposit_balance_e6 = 0
            AND NEW.deposit_received_total_e6 = OLD.deposit_received_total_e6
            AND NEW.deposit_refunded_total_e6 = OLD.deposit_refunded_total_e6
            AND NEW.deposit_forfeited_total_e6 = OLD.deposit_forfeited_total_e6)
        OR
        (OLD.status = 'lent' AND NEW.status = 'available'
            AND OLD.open_loan_id IS NOT NULL AND NEW.open_loan_id IS NULL
            AND NEW.deposit_balance_e6 = 0
            AND NEW.deposit_received_total_e6 = OLD.deposit_received_total_e6
            AND NEW.deposit_refunded_total_e6 = OLD.deposit_refunded_total_e6 + OLD.deposit_balance_e6
            AND NEW.deposit_forfeited_total_e6 = OLD.deposit_forfeited_total_e6)
        OR
        (OLD.status = 'lent' AND NEW.status = 'lost'
            AND OLD.open_loan_id IS NOT NULL AND NEW.open_loan_id IS NULL
            AND NEW.deposit_balance_e6 = 0
            AND NEW.deposit_received_total_e6 = OLD.deposit_received_total_e6
            AND NEW.deposit_refunded_total_e6 = OLD.deposit_refunded_total_e6
            AND NEW.deposit_forfeited_total_e6 = OLD.deposit_forfeited_total_e6 + OLD.deposit_balance_e6)
        OR
        (OLD.status = 'lent' AND NEW.status = 'scrapped'
            AND OLD.open_loan_id IS NOT NULL AND NEW.open_loan_id IS NULL
            AND NEW.deposit_balance_e6 = 0
            AND NEW.deposit_received_total_e6 = OLD.deposit_received_total_e6
            AND NEW.deposit_refunded_total_e6 = OLD.deposit_refunded_total_e6
            AND NEW.deposit_forfeited_total_e6 = OLD.deposit_forfeited_total_e6 + OLD.deposit_balance_e6)
    )
BEGIN SELECT RAISE(ABORT, 'invalid reel asset status, loan or deposit transition'); END;

-- 事件审计只能新增，不能改写或物理删除。
CREATE TRIGGER reel_asset_events_append_only_update
BEFORE UPDATE ON reel_asset_events
BEGIN SELECT RAISE(ABORT, 'reel asset events are append-only'); END;
CREATE TRIGGER reel_asset_events_append_only_delete
BEFORE DELETE ON reel_asset_events
BEGIN SELECT RAISE(ABORT, 'reel asset events are append-only'); END;

-- 事件必须与当前资产状态、借还闭环和押金金额一致；同一借次不能重复收款/退款/没收。
CREATE TRIGGER reel_asset_events_insert_guard
BEFORE INSERT ON reel_asset_events
WHEN NOT EXISTS (
        SELECT 1 FROM reel_assets asset
        WHERE asset.tenant_id = NEW.tenant_id AND asset.organization_id = NEW.organization_id AND asset.id = NEW.asset_id
    )
    OR NEW.event_no <> (SELECT COALESCE(MAX(event.event_no), 0) + 1 FROM reel_asset_events event
        WHERE event.tenant_id = NEW.tenant_id AND event.organization_id = NEW.organization_id AND event.asset_id = NEW.asset_id)
    OR NEW.occurred_at < (SELECT asset.created_at FROM reel_assets asset
        WHERE asset.tenant_id = NEW.tenant_id AND asset.organization_id = NEW.organization_id AND asset.id = NEW.asset_id)
    OR (NEW.kind = 'created' AND (
        NEW.loan_id IS NOT NULL OR NEW.amount_e6 <> 0
        OR (SELECT asset.version FROM reel_assets asset WHERE asset.tenant_id = NEW.tenant_id AND asset.organization_id = NEW.organization_id AND asset.id = NEW.asset_id) <> 1
        OR (SELECT asset.status FROM reel_assets asset WHERE asset.tenant_id = NEW.tenant_id AND asset.organization_id = NEW.organization_id AND asset.id = NEW.asset_id) <> 'available'
        OR EXISTS (SELECT 1 FROM reel_asset_events event WHERE event.asset_id = NEW.asset_id AND event.tenant_id = NEW.tenant_id AND event.organization_id = NEW.organization_id)
    ))
    OR (NEW.kind = 'lent' AND (
        NEW.amount_e6 <> 0 OR NEW.partner_id IS NULL
        OR NEW.loan_id IS NOT (SELECT asset.open_loan_id FROM reel_assets asset WHERE asset.tenant_id = NEW.tenant_id AND asset.organization_id = NEW.organization_id AND asset.id = NEW.asset_id)
        OR (SELECT asset.status FROM reel_assets asset WHERE asset.tenant_id = NEW.tenant_id AND asset.organization_id = NEW.organization_id AND asset.id = NEW.asset_id) <> 'lent'
        OR EXISTS (SELECT 1 FROM reel_asset_events event WHERE event.asset_id = NEW.asset_id AND event.tenant_id = NEW.tenant_id AND event.organization_id = NEW.organization_id AND event.loan_id = NEW.loan_id AND event.kind = 'lent')
    ))
    OR (NEW.kind = 'deposit_received' AND (
        NEW.amount_e6 <= 0
        OR NEW.amount_e6 IS NOT (SELECT asset.deposit_amount_e6 FROM reel_assets asset WHERE asset.tenant_id = NEW.tenant_id AND asset.organization_id = NEW.organization_id AND asset.id = NEW.asset_id)
        OR NEW.loan_id IS NOT (SELECT asset.open_loan_id FROM reel_assets asset WHERE asset.tenant_id = NEW.tenant_id AND asset.organization_id = NEW.organization_id AND asset.id = NEW.asset_id)
        OR (SELECT asset.status FROM reel_assets asset WHERE asset.tenant_id = NEW.tenant_id AND asset.organization_id = NEW.organization_id AND asset.id = NEW.asset_id) <> 'lent'
        OR NOT EXISTS (SELECT 1 FROM reel_asset_events event WHERE event.asset_id = NEW.asset_id AND event.tenant_id = NEW.tenant_id AND event.organization_id = NEW.organization_id AND event.loan_id = NEW.loan_id AND event.kind = 'lent')
        OR EXISTS (SELECT 1 FROM reel_asset_events event WHERE event.asset_id = NEW.asset_id AND event.tenant_id = NEW.tenant_id AND event.organization_id = NEW.organization_id AND event.loan_id = NEW.loan_id AND event.kind = 'deposit_received')
    ))
    OR (NEW.kind = 'returned' AND (
        NEW.amount_e6 <> 0
        OR (SELECT asset.status FROM reel_assets asset WHERE asset.tenant_id = NEW.tenant_id AND asset.organization_id = NEW.organization_id AND asset.id = NEW.asset_id) <> 'available'
        OR NOT EXISTS (SELECT 1 FROM reel_asset_events event WHERE event.asset_id = NEW.asset_id AND event.tenant_id = NEW.tenant_id AND event.organization_id = NEW.organization_id AND event.loan_id = NEW.loan_id AND event.kind = 'lent')
        OR EXISTS (SELECT 1 FROM reel_asset_events event WHERE event.asset_id = NEW.asset_id AND event.tenant_id = NEW.tenant_id AND event.organization_id = NEW.organization_id AND event.loan_id = NEW.loan_id AND event.kind = 'returned')
    ))
    OR (NEW.kind = 'deposit_refunded' AND (
        NEW.amount_e6 <= 0
        OR NEW.amount_e6 IS NOT (SELECT asset.deposit_amount_e6 FROM reel_assets asset WHERE asset.tenant_id = NEW.tenant_id AND asset.organization_id = NEW.organization_id AND asset.id = NEW.asset_id)
        OR (SELECT asset.status FROM reel_assets asset WHERE asset.tenant_id = NEW.tenant_id AND asset.organization_id = NEW.organization_id AND asset.id = NEW.asset_id) <> 'available'
        OR NOT EXISTS (SELECT 1 FROM reel_asset_events event WHERE event.asset_id = NEW.asset_id AND event.tenant_id = NEW.tenant_id AND event.organization_id = NEW.organization_id AND event.loan_id = NEW.loan_id AND event.kind = 'lent')
        OR NOT EXISTS (SELECT 1 FROM reel_asset_events event WHERE event.asset_id = NEW.asset_id AND event.tenant_id = NEW.tenant_id AND event.organization_id = NEW.organization_id AND event.loan_id = NEW.loan_id AND event.kind = 'returned')
        OR EXISTS (SELECT 1 FROM reel_asset_events event WHERE event.asset_id = NEW.asset_id AND event.tenant_id = NEW.tenant_id AND event.organization_id = NEW.organization_id AND event.loan_id = NEW.loan_id AND event.kind IN ('deposit_refunded','deposit_forfeited'))
    ))
    OR (NEW.kind = 'lost' AND (
        NEW.amount_e6 <> 0
        OR (SELECT asset.status FROM reel_assets asset WHERE asset.tenant_id = NEW.tenant_id AND asset.organization_id = NEW.organization_id AND asset.id = NEW.asset_id) <> 'lost'
        OR NOT EXISTS (SELECT 1 FROM reel_asset_events event WHERE event.asset_id = NEW.asset_id AND event.tenant_id = NEW.tenant_id AND event.organization_id = NEW.organization_id AND event.loan_id = NEW.loan_id AND event.kind = 'lent')
        OR EXISTS (SELECT 1 FROM reel_asset_events event WHERE event.asset_id = NEW.asset_id AND event.tenant_id = NEW.tenant_id AND event.organization_id = NEW.organization_id AND event.loan_id = NEW.loan_id AND event.kind = 'lost')
    ))
    OR (NEW.kind = 'deposit_forfeited' AND (
        NEW.amount_e6 <= 0
        OR NEW.amount_e6 IS NOT (SELECT asset.deposit_amount_e6 FROM reel_assets asset WHERE asset.tenant_id = NEW.tenant_id AND asset.organization_id = NEW.organization_id AND asset.id = NEW.asset_id)
        OR (SELECT asset.status FROM reel_assets asset WHERE asset.tenant_id = NEW.tenant_id AND asset.organization_id = NEW.organization_id AND asset.id = NEW.asset_id) NOT IN ('lost','scrapped')
        OR NOT EXISTS (SELECT 1 FROM reel_asset_events event WHERE event.asset_id = NEW.asset_id AND event.tenant_id = NEW.tenant_id AND event.organization_id = NEW.organization_id AND event.loan_id = NEW.loan_id AND event.kind IN ('lost','scrapped'))
        OR EXISTS (SELECT 1 FROM reel_asset_events event WHERE event.asset_id = NEW.asset_id AND event.tenant_id = NEW.tenant_id AND event.organization_id = NEW.organization_id AND event.loan_id IS NEW.loan_id AND event.kind IN ('deposit_refunded','deposit_forfeited'))
    ))
    OR (NEW.kind = 'scrapped' AND (
        NEW.amount_e6 <> 0
        OR (SELECT asset.status FROM reel_assets asset WHERE asset.tenant_id = NEW.tenant_id AND asset.organization_id = NEW.organization_id AND asset.id = NEW.asset_id) <> 'scrapped'
        OR (NEW.loan_id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM reel_asset_events event WHERE event.asset_id = NEW.asset_id AND event.tenant_id = NEW.tenant_id AND event.organization_id = NEW.organization_id AND event.loan_id = NEW.loan_id AND event.kind = 'lent'))
        OR EXISTS (SELECT 1 FROM reel_asset_events event WHERE event.asset_id = NEW.asset_id AND event.tenant_id = NEW.tenant_id AND event.organization_id = NEW.organization_id AND event.kind = 'scrapped')
    ))
BEGIN SELECT RAISE(ABORT, 'reel asset event does not match asset state, loan or deposit'); END;
