-- P0 盘具借还与押金：企业开关、资产聚合与只追加事件。
-- 押金负债投影内嵌在 reel_assets，与资产状态在同一行更新，避免父子投影漂移。

CREATE UNIQUE INDEX business_partners_tenant_id_id ON business_partners (tenant_id, id);

CREATE TABLE company_settings (
    tenant_id           UUID PRIMARY KEY REFERENCES tenants(id),
    reel_asset_lending  BOOLEAN NOT NULL DEFAULT FALSE,
    version             BIGINT NOT NULL DEFAULT 1 CHECK (version >= 1)
);

CREATE TABLE reel_assets (
    id                        UUID PRIMARY KEY,
    tenant_id                 UUID NOT NULL REFERENCES tenants(id),
    organization_id           UUID NOT NULL,
    asset_code                VARCHAR(80) NOT NULL CHECK (length(btrim(asset_code)) > 0 AND asset_code = btrim(asset_code)),
    specification             TEXT NULL CHECK (specification IS NULL OR (specification = btrim(specification) AND length(btrim(specification)) > 0)),
    owner_partner_id          UUID NULL,
    deposit_amount            NUMERIC(24,6) NOT NULL CHECK (deposit_amount >= 0),
    status                    VARCHAR(16) NOT NULL CHECK (status IN ('available','lent','lost','scrapped')),
    open_loan_id              UUID NULL,
    deposit_balance           NUMERIC(24,6) NOT NULL DEFAULT 0 CHECK (deposit_balance >= 0),
    deposit_received_total    NUMERIC(24,6) NOT NULL DEFAULT 0 CHECK (deposit_received_total >= 0),
    deposit_refunded_total    NUMERIC(24,6) NOT NULL DEFAULT 0 CHECK (deposit_refunded_total >= 0),
    deposit_forfeited_total   NUMERIC(24,6) NOT NULL DEFAULT 0 CHECK (deposit_forfeited_total >= 0),
    version                   BIGINT NOT NULL DEFAULT 1 CHECK (version >= 1),
    created_at                TEXT NOT NULL,
    updated_at                TEXT NOT NULL CHECK (updated_at >= created_at),
    UNIQUE (tenant_id, organization_id, asset_code),
    UNIQUE (tenant_id, organization_id, id),
    CHECK ((status = 'lent' AND open_loan_id IS NOT NULL)
        OR (status IN ('available','lost','scrapped') AND open_loan_id IS NULL)),
    CHECK ((status = 'lent' AND deposit_balance = deposit_amount)
        OR (status <> 'lent' AND deposit_balance = 0)),
    CHECK (deposit_received_total = deposit_balance + deposit_refunded_total + deposit_forfeited_total),
    FOREIGN KEY (tenant_id, organization_id) REFERENCES organizations(tenant_id, id),
    FOREIGN KEY (tenant_id, owner_partner_id) REFERENCES business_partners(tenant_id, id)
);
CREATE INDEX idx_reel_assets_list ON reel_assets (tenant_id, organization_id, created_at, id);

CREATE TABLE reel_asset_events (
    id              UUID PRIMARY KEY,
    event_no        BIGINT NOT NULL CHECK (event_no >= 1),
    asset_id        UUID NOT NULL,
    tenant_id       UUID NOT NULL,
    organization_id UUID NOT NULL,
    loan_id         UUID NULL,
    kind            VARCHAR(24) NOT NULL CHECK (kind IN ('created','lent','returned','lost','scrapped','deposit_received','deposit_refunded','deposit_forfeited')),
    partner_id      UUID NULL,
    amount          NUMERIC(24,6) NOT NULL DEFAULT 0 CHECK (amount >= 0),
    reason          TEXT NULL CHECK (reason IS NULL OR length(btrim(reason)) > 0),
    actor_user_id   UUID NOT NULL,
    occurred_at     TEXT NOT NULL,
    CHECK (kind NOT IN ('lent','returned','lost','deposit_received','deposit_refunded','deposit_forfeited') OR loan_id IS NOT NULL),
    CHECK (kind NOT IN ('lost','scrapped') OR (reason IS NOT NULL AND length(btrim(reason)) > 0)),
    UNIQUE (tenant_id, organization_id, asset_id, event_no),
    FOREIGN KEY (tenant_id, organization_id, asset_id)
        REFERENCES reel_assets(tenant_id, organization_id, id)
);
CREATE INDEX idx_reel_asset_events_asset ON reel_asset_events (tenant_id, organization_id, asset_id, event_no);

CREATE FUNCTION company_settings_identity_immutable() RETURNS trigger AS $$
BEGIN
    IF NEW.tenant_id IS DISTINCT FROM OLD.tenant_id THEN
        RAISE EXCEPTION 'company settings tenant is immutable';
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER company_settings_identity_immutable
BEFORE UPDATE ON company_settings FOR EACH ROW EXECUTE FUNCTION company_settings_identity_immutable();

CREATE FUNCTION reel_asset_transition_guard() RETURNS trigger AS $$
BEGIN
    IF NEW.id IS DISTINCT FROM OLD.id
        OR NEW.tenant_id IS DISTINCT FROM OLD.tenant_id
        OR NEW.organization_id IS DISTINCT FROM OLD.organization_id
        OR NEW.asset_code IS DISTINCT FROM OLD.asset_code
        OR NEW.specification IS DISTINCT FROM OLD.specification
        OR NEW.owner_partner_id IS DISTINCT FROM OLD.owner_partner_id
        OR NEW.deposit_amount IS DISTINCT FROM OLD.deposit_amount
        OR NEW.created_at IS DISTINCT FROM OLD.created_at
    THEN
        RAISE EXCEPTION 'reel asset identity and audit fields are immutable';
    END IF;
    IF NEW.version <> OLD.version + 1 OR NEW.updated_at < OLD.updated_at OR NOT (
        (OLD.status = 'available' AND NEW.status = 'lent'
            AND OLD.open_loan_id IS NULL AND NEW.open_loan_id IS NOT NULL
            AND OLD.deposit_balance = 0 AND NEW.deposit_balance = NEW.deposit_amount
            AND NEW.deposit_received_total = OLD.deposit_received_total + NEW.deposit_amount
            AND NEW.deposit_refunded_total = OLD.deposit_refunded_total
            AND NEW.deposit_forfeited_total = OLD.deposit_forfeited_total)
        OR
        (OLD.status = 'available' AND NEW.status = 'scrapped'
            AND OLD.open_loan_id IS NULL AND NEW.open_loan_id IS NULL
            AND OLD.deposit_balance = 0 AND NEW.deposit_balance = 0
            AND NEW.deposit_received_total = OLD.deposit_received_total
            AND NEW.deposit_refunded_total = OLD.deposit_refunded_total
            AND NEW.deposit_forfeited_total = OLD.deposit_forfeited_total)
        OR
        (OLD.status = 'lent' AND NEW.status = 'available'
            AND OLD.open_loan_id IS NOT NULL AND NEW.open_loan_id IS NULL
            AND NEW.deposit_balance = 0
            AND NEW.deposit_received_total = OLD.deposit_received_total
            AND NEW.deposit_refunded_total = OLD.deposit_refunded_total + OLD.deposit_balance
            AND NEW.deposit_forfeited_total = OLD.deposit_forfeited_total)
        OR
        (OLD.status = 'lent' AND NEW.status = 'lost'
            AND OLD.open_loan_id IS NOT NULL AND NEW.open_loan_id IS NULL
            AND NEW.deposit_balance = 0
            AND NEW.deposit_received_total = OLD.deposit_received_total
            AND NEW.deposit_refunded_total = OLD.deposit_refunded_total
            AND NEW.deposit_forfeited_total = OLD.deposit_forfeited_total + OLD.deposit_balance)
        OR
        (OLD.status = 'lent' AND NEW.status = 'scrapped'
            AND OLD.open_loan_id IS NOT NULL AND NEW.open_loan_id IS NULL
            AND NEW.deposit_balance = 0
            AND NEW.deposit_received_total = OLD.deposit_received_total
            AND NEW.deposit_refunded_total = OLD.deposit_refunded_total
            AND NEW.deposit_forfeited_total = OLD.deposit_forfeited_total + OLD.deposit_balance)
    ) THEN
        RAISE EXCEPTION 'invalid reel asset status, loan or deposit transition';
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER reel_assets_transition_guard
BEFORE UPDATE ON reel_assets FOR EACH ROW EXECUTE FUNCTION reel_asset_transition_guard();

CREATE FUNCTION reel_asset_events_append_only() RETURNS trigger AS $$
BEGIN
    RAISE EXCEPTION 'reel asset events are append-only';
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER reel_asset_events_append_only_update
BEFORE UPDATE ON reel_asset_events FOR EACH ROW EXECUTE FUNCTION reel_asset_events_append_only();
CREATE TRIGGER reel_asset_events_append_only_delete
BEFORE DELETE ON reel_asset_events FOR EACH ROW EXECUTE FUNCTION reel_asset_events_append_only();

-- 事件必须与当前资产状态、借还闭环和押金金额一致；同一借次不能重复收款/退款/没收。
CREATE FUNCTION reel_asset_event_insert_guard() RETURNS trigger AS $$
DECLARE
    asset reel_assets%ROWTYPE;
BEGIN
    SELECT * INTO asset FROM reel_assets
    WHERE tenant_id = NEW.tenant_id AND organization_id = NEW.organization_id AND id = NEW.asset_id;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'reel asset event parent is missing or out of scope';
    END IF;
    IF NEW.event_no <> (SELECT COALESCE(MAX(event.event_no), 0) + 1 FROM reel_asset_events event
        WHERE event.tenant_id = NEW.tenant_id AND event.organization_id = NEW.organization_id
            AND event.asset_id = NEW.asset_id) THEN
        RAISE EXCEPTION 'reel asset event sequence must be append-only';
    END IF;
    IF NEW.occurred_at < asset.created_at THEN
        RAISE EXCEPTION 'reel asset event predates asset creation';
    END IF;

    CASE NEW.kind
        WHEN 'created' THEN
            IF NEW.loan_id IS NOT NULL OR NEW.amount <> 0 OR asset.version <> 1 OR asset.status <> 'available'
                OR EXISTS (SELECT 1 FROM reel_asset_events event WHERE event.tenant_id = NEW.tenant_id
                    AND event.organization_id = NEW.organization_id AND event.asset_id = NEW.asset_id)
            THEN RAISE EXCEPTION 'invalid reel asset created event'; END IF;
        WHEN 'lent' THEN
            IF NEW.amount <> 0 OR NEW.partner_id IS NULL OR asset.status <> 'lent'
                OR NEW.loan_id IS DISTINCT FROM asset.open_loan_id
                OR EXISTS (SELECT 1 FROM reel_asset_events event WHERE event.tenant_id = NEW.tenant_id
                    AND event.organization_id = NEW.organization_id AND event.asset_id = NEW.asset_id
                    AND event.loan_id = NEW.loan_id AND event.kind = 'lent')
            THEN RAISE EXCEPTION 'invalid reel asset lent event'; END IF;
        WHEN 'deposit_received' THEN
            IF NEW.amount <= 0 OR NEW.amount IS DISTINCT FROM asset.deposit_amount OR asset.status <> 'lent'
                OR NEW.loan_id IS DISTINCT FROM asset.open_loan_id
                OR NOT EXISTS (SELECT 1 FROM reel_asset_events event WHERE event.tenant_id = NEW.tenant_id
                    AND event.organization_id = NEW.organization_id AND event.asset_id = NEW.asset_id
                    AND event.loan_id = NEW.loan_id AND event.kind = 'lent')
                OR EXISTS (SELECT 1 FROM reel_asset_events event WHERE event.tenant_id = NEW.tenant_id
                    AND event.organization_id = NEW.organization_id AND event.asset_id = NEW.asset_id
                    AND event.loan_id = NEW.loan_id AND event.kind = 'deposit_received')
            THEN RAISE EXCEPTION 'invalid reel asset deposit receipt'; END IF;
        WHEN 'returned' THEN
            IF NEW.amount <> 0 OR asset.status <> 'available'
                OR NOT EXISTS (SELECT 1 FROM reel_asset_events event WHERE event.tenant_id = NEW.tenant_id
                    AND event.organization_id = NEW.organization_id AND event.asset_id = NEW.asset_id
                    AND event.loan_id = NEW.loan_id AND event.kind = 'lent')
                OR EXISTS (SELECT 1 FROM reel_asset_events event WHERE event.tenant_id = NEW.tenant_id
                    AND event.organization_id = NEW.organization_id AND event.asset_id = NEW.asset_id
                    AND event.loan_id = NEW.loan_id AND event.kind = 'returned')
            THEN RAISE EXCEPTION 'invalid reel asset returned event'; END IF;
        WHEN 'deposit_refunded' THEN
            IF NEW.amount <= 0 OR NEW.amount IS DISTINCT FROM asset.deposit_amount OR asset.status <> 'available'
                OR NOT EXISTS (SELECT 1 FROM reel_asset_events event WHERE event.tenant_id = NEW.tenant_id
                    AND event.organization_id = NEW.organization_id AND event.asset_id = NEW.asset_id
                    AND event.loan_id = NEW.loan_id AND event.kind = 'lent')
                OR NOT EXISTS (SELECT 1 FROM reel_asset_events event WHERE event.tenant_id = NEW.tenant_id
                    AND event.organization_id = NEW.organization_id AND event.asset_id = NEW.asset_id
                    AND event.loan_id = NEW.loan_id AND event.kind = 'returned')
                OR EXISTS (SELECT 1 FROM reel_asset_events event WHERE event.tenant_id = NEW.tenant_id
                    AND event.organization_id = NEW.organization_id AND event.asset_id = NEW.asset_id
                    AND event.loan_id = NEW.loan_id AND event.kind IN ('deposit_refunded','deposit_forfeited'))
            THEN RAISE EXCEPTION 'invalid reel asset deposit refund'; END IF;
        WHEN 'lost' THEN
            IF NEW.amount <> 0 OR asset.status <> 'lost'
                OR NOT EXISTS (SELECT 1 FROM reel_asset_events event WHERE event.tenant_id = NEW.tenant_id
                    AND event.organization_id = NEW.organization_id AND event.asset_id = NEW.asset_id
                    AND event.loan_id = NEW.loan_id AND event.kind = 'lent')
                OR EXISTS (SELECT 1 FROM reel_asset_events event WHERE event.tenant_id = NEW.tenant_id
                    AND event.organization_id = NEW.organization_id AND event.asset_id = NEW.asset_id
                    AND event.loan_id = NEW.loan_id AND event.kind = 'lost')
            THEN RAISE EXCEPTION 'invalid reel asset lost event'; END IF;
        WHEN 'deposit_forfeited' THEN
            IF NEW.amount <= 0 OR NEW.amount IS DISTINCT FROM asset.deposit_amount OR asset.status NOT IN ('lost','scrapped')
                OR NEW.loan_id IS NULL
                OR NOT EXISTS (SELECT 1 FROM reel_asset_events event WHERE event.tenant_id = NEW.tenant_id
                    AND event.organization_id = NEW.organization_id AND event.asset_id = NEW.asset_id
                    AND event.loan_id = NEW.loan_id AND event.kind IN ('lost','scrapped'))
                OR EXISTS (SELECT 1 FROM reel_asset_events event WHERE event.tenant_id = NEW.tenant_id
                    AND event.organization_id = NEW.organization_id AND event.asset_id = NEW.asset_id
                    AND event.loan_id IS NOT DISTINCT FROM NEW.loan_id AND event.kind IN ('deposit_refunded','deposit_forfeited'))
            THEN RAISE EXCEPTION 'invalid reel asset deposit forfeiture'; END IF;
        WHEN 'scrapped' THEN
            IF NEW.amount <> 0 OR asset.status <> 'scrapped'
                OR (NEW.loan_id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM reel_asset_events event WHERE event.tenant_id = NEW.tenant_id
                    AND event.organization_id = NEW.organization_id AND event.asset_id = NEW.asset_id
                    AND event.loan_id = NEW.loan_id AND event.kind = 'lent'))
                OR EXISTS (SELECT 1 FROM reel_asset_events event WHERE event.tenant_id = NEW.tenant_id
                    AND event.organization_id = NEW.organization_id AND event.asset_id = NEW.asset_id
                    AND event.kind = 'scrapped')
            THEN RAISE EXCEPTION 'invalid reel asset scrapped event'; END IF;
    END CASE;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER reel_asset_events_insert_guard
BEFORE INSERT ON reel_asset_events FOR EACH ROW EXECUTE FUNCTION reel_asset_event_insert_guard();
