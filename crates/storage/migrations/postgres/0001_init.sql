-- CablePilot PostgreSQL（Business 企业共享模式）初始结构。
-- 与 migrations/sqlite/0001_init.sql 保持同一套逻辑表结构；数值用 NUMERIC 精确存储。

CREATE TABLE tenants (
    id         UUID PRIMARY KEY,
    name       TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL
);

CREATE TABLE organizations (
    id        UUID PRIMARY KEY,
    tenant_id UUID NOT NULL REFERENCES tenants(id),
    name      TEXT NOT NULL
);

CREATE TABLE warehouses (
    id              UUID PRIMARY KEY,
    tenant_id       UUID NOT NULL REFERENCES tenants(id),
    organization_id UUID NOT NULL REFERENCES organizations(id),
    code            VARCHAR(64) NOT NULL,
    name            TEXT NOT NULL,
    UNIQUE (tenant_id, code)
);

CREATE TABLE product_skus (
    id             UUID PRIMARY KEY,
    tenant_id      UUID NOT NULL REFERENCES tenants(id),
    code           VARCHAR(100) NOT NULL,
    name           TEXT NOT NULL,
    base_unit_code VARCHAR(24) NOT NULL,
    reel_tracked   BOOLEAN NOT NULL,
    UNIQUE (tenant_id, code)
);

CREATE TABLE cable_reels (
    id                   UUID PRIMARY KEY,
    tenant_id            UUID NOT NULL REFERENCES tenants(id),
    sku_id               UUID NOT NULL REFERENCES product_skus(id),
    warehouse_id         UUID NOT NULL REFERENCES warehouses(id),
    reel_code            VARCHAR(100) NOT NULL,
    lot_code             VARCHAR(100) NULL,
    parent_reel_id       UUID NULL REFERENCES cable_reels(id),
    original_length_m    NUMERIC(24,6) NOT NULL CHECK (original_length_m > 0),
    remaining_length_m   NUMERIC(24,6) NOT NULL CHECK (remaining_length_m >= 0),
    reserved_length_m    NUMERIC(24,6) NOT NULL DEFAULT 0 CHECK (reserved_length_m >= 0),
    remaining_cost_value NUMERIC(24,6) NOT NULL DEFAULT 0 CHECK (remaining_cost_value >= 0),
    quality_status       VARCHAR(20) NOT NULL CHECK (quality_status IN ('pending','released','quarantined','rejected')),
    reel_status          VARCHAR(24) NOT NULL CHECK (reel_status IN ('available','reserved','picking','empty','frozen','scrapped','quarantined')),
    version              BIGINT NOT NULL DEFAULT 1,
    created_at           TIMESTAMPTZ NOT NULL,
    updated_at           TIMESTAMPTZ NOT NULL,
    UNIQUE (tenant_id, reel_code),
    CHECK (reserved_length_m <= remaining_length_m),
    CHECK (remaining_length_m <= original_length_m)
);
CREATE INDEX idx_reels_availability ON cable_reels (tenant_id, sku_id, warehouse_id, reel_status);

CREATE TABLE reel_events (
    id                   UUID PRIMARY KEY,
    tenant_id            UUID NOT NULL REFERENCES tenants(id),
    reel_id              UUID NOT NULL REFERENCES cable_reels(id),
    event_type           VARCHAR(32) NOT NULL,
    source_document_type VARCHAR(40) NOT NULL,
    source_document_id   UUID NOT NULL,
    length_delta_m       NUMERIC(24,6) NOT NULL,
    loss_length_m        NUMERIC(24,6) NOT NULL DEFAULT 0 CHECK (loss_length_m >= 0),
    actor_user_id        UUID NULL,
    occurred_at          TIMESTAMPTZ NOT NULL
);
CREATE INDEX idx_reel_events_history ON reel_events (tenant_id, reel_id, occurred_at, id);

CREATE TABLE stock_ledger (
    id                   UUID PRIMARY KEY,
    tenant_id            UUID NOT NULL REFERENCES tenants(id),
    organization_id      UUID NOT NULL REFERENCES organizations(id),
    warehouse_id         UUID NOT NULL REFERENCES warehouses(id),
    sku_id               UUID NOT NULL REFERENCES product_skus(id),
    reel_id              UUID NULL REFERENCES cable_reels(id),
    lot_code             VARCHAR(100) NULL,
    quality_status       VARCHAR(20) NOT NULL,
    source_document_type VARCHAR(40) NOT NULL,
    source_document_id   UUID NOT NULL,
    line_no              INTEGER NOT NULL,
    event_type           VARCHAR(32) NOT NULL,
    quantity_delta       NUMERIC(24,6) NOT NULL,
    base_unit_code       VARCHAR(24) NOT NULL,
    cost_delta           NUMERIC(24,6) NOT NULL DEFAULT 0,
    correlation_id       UUID NOT NULL,
    effective_at         TIMESTAMPTZ NOT NULL,
    UNIQUE (tenant_id, source_document_type, source_document_id, line_no, event_type)
);
CREATE INDEX idx_stock_ledger_reel ON stock_ledger (tenant_id, reel_id, effective_at, id);

-- 库存流水只追加：禁止修改和删除，更正必须追加反向流水。
CREATE FUNCTION stock_ledger_append_only() RETURNS trigger AS $$
BEGIN
    RAISE EXCEPTION 'stock_ledger is append-only';
END;
$$ LANGUAGE plpgsql;

CREATE TRIGGER stock_ledger_no_update_delete
    BEFORE UPDATE OR DELETE ON stock_ledger
    FOR EACH ROW EXECUTE FUNCTION stock_ledger_append_only();

CREATE TABLE inventory_balances (
    id              UUID PRIMARY KEY,
    tenant_id       UUID NOT NULL REFERENCES tenants(id),
    dimension_key   TEXT NOT NULL,
    organization_id UUID NOT NULL REFERENCES organizations(id),
    warehouse_id    UUID NOT NULL REFERENCES warehouses(id),
    sku_id          UUID NOT NULL REFERENCES product_skus(id),
    reel_id         UUID NULL REFERENCES cable_reels(id),
    lot_code        VARCHAR(100) NULL,
    quality_status  VARCHAR(20) NOT NULL,
    on_hand_qty     NUMERIC(24,6) NOT NULL DEFAULT 0 CHECK (on_hand_qty >= 0),
    reserved_qty    NUMERIC(24,6) NOT NULL DEFAULT 0 CHECK (reserved_qty >= 0),
    blocked_qty     NUMERIC(24,6) NOT NULL DEFAULT 0 CHECK (blocked_qty >= 0),
    version         BIGINT NOT NULL DEFAULT 1,
    updated_at      TIMESTAMPTZ NOT NULL,
    UNIQUE (tenant_id, dimension_key),
    CHECK (reserved_qty + blocked_qty <= on_hand_qty)
);

CREATE TABLE idempotency_keys (
    tenant_id     UUID NOT NULL,
    key           VARCHAR(200) NOT NULL,
    request_hash  CHAR(64) NOT NULL,
    response_json TEXT NULL,
    created_at    TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (tenant_id, key)
);

CREATE TABLE audit_events (
    id            UUID PRIMARY KEY,
    tenant_id     UUID NOT NULL,
    actor_user_id UUID NULL,
    action        VARCHAR(64) NOT NULL,
    target_type   VARCHAR(64) NOT NULL,
    target_id     UUID NOT NULL,
    detail_json   TEXT NOT NULL,
    occurred_at   TIMESTAMPTZ NOT NULL
);

CREATE TABLE outbox_events (
    id           UUID PRIMARY KEY,
    tenant_id    UUID NOT NULL,
    event_type   VARCHAR(64) NOT NULL,
    payload_json TEXT NOT NULL,
    created_at   TIMESTAMPTZ NOT NULL,
    published_at TIMESTAMPTZ NULL
);
