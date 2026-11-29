-- CablePilot SQLite（Solo 单机模式）初始结构。
-- 与 migrations/postgres/0001_init.sql 保持同一套逻辑表结构；
-- 差异：长度/数量/金额存成“乘以 1,000,000 后的整数”（*_e6 列），避免浮点误差。

CREATE TABLE tenants (
    id         BLOB PRIMARY KEY,
    name       TEXT NOT NULL,
    created_at TEXT NOT NULL
);

CREATE TABLE organizations (
    id         BLOB PRIMARY KEY,
    tenant_id  BLOB NOT NULL REFERENCES tenants(id),
    name       TEXT NOT NULL
);

CREATE TABLE warehouses (
    id              BLOB PRIMARY KEY,
    tenant_id       BLOB NOT NULL REFERENCES tenants(id),
    organization_id BLOB NOT NULL REFERENCES organizations(id),
    code            TEXT NOT NULL,
    name            TEXT NOT NULL,
    UNIQUE (tenant_id, code)
);

CREATE TABLE product_skus (
    id             BLOB PRIMARY KEY,
    tenant_id      BLOB NOT NULL REFERENCES tenants(id),
    code           TEXT NOT NULL,
    name           TEXT NOT NULL,
    base_unit_code TEXT NOT NULL,
    reel_tracked   INTEGER NOT NULL CHECK (reel_tracked IN (0, 1)),
    UNIQUE (tenant_id, code)
);

CREATE TABLE cable_reels (
    id                      BLOB PRIMARY KEY,
    tenant_id               BLOB NOT NULL REFERENCES tenants(id),
    sku_id                  BLOB NOT NULL REFERENCES product_skus(id),
    warehouse_id            BLOB NOT NULL REFERENCES warehouses(id),
    reel_code               TEXT NOT NULL,
    lot_code                TEXT NULL,
    parent_reel_id          BLOB NULL REFERENCES cable_reels(id),
    original_length_e6      INTEGER NOT NULL CHECK (original_length_e6 > 0),
    remaining_length_e6     INTEGER NOT NULL CHECK (remaining_length_e6 >= 0),
    reserved_length_e6      INTEGER NOT NULL DEFAULT 0 CHECK (reserved_length_e6 >= 0),
    remaining_cost_value_e6 INTEGER NOT NULL DEFAULT 0 CHECK (remaining_cost_value_e6 >= 0),
    quality_status          TEXT NOT NULL CHECK (quality_status IN ('pending','released','quarantined','rejected')),
    reel_status             TEXT NOT NULL CHECK (reel_status IN ('available','reserved','picking','empty','frozen','scrapped','quarantined')),
    version                 INTEGER NOT NULL DEFAULT 1,
    created_at              TEXT NOT NULL,
    updated_at              TEXT NOT NULL,
    UNIQUE (tenant_id, reel_code),
    CHECK (reserved_length_e6 <= remaining_length_e6),
    CHECK (remaining_length_e6 <= original_length_e6)
);
CREATE INDEX idx_reels_availability ON cable_reels (tenant_id, sku_id, warehouse_id, reel_status);

CREATE TABLE reel_events (
    id                   BLOB PRIMARY KEY,
    tenant_id            BLOB NOT NULL REFERENCES tenants(id),
    reel_id              BLOB NOT NULL REFERENCES cable_reels(id),
    event_type           TEXT NOT NULL,
    source_document_type TEXT NOT NULL,
    source_document_id   BLOB NOT NULL,
    length_delta_e6      INTEGER NOT NULL,
    loss_length_e6       INTEGER NOT NULL DEFAULT 0 CHECK (loss_length_e6 >= 0),
    actor_user_id        BLOB NULL,
    occurred_at          TEXT NOT NULL
);
CREATE INDEX idx_reel_events_history ON reel_events (tenant_id, reel_id, occurred_at, id);

CREATE TABLE stock_ledger (
    id                   BLOB PRIMARY KEY,
    tenant_id            BLOB NOT NULL REFERENCES tenants(id),
    organization_id      BLOB NOT NULL REFERENCES organizations(id),
    warehouse_id         BLOB NOT NULL REFERENCES warehouses(id),
    sku_id               BLOB NOT NULL REFERENCES product_skus(id),
    reel_id              BLOB NULL REFERENCES cable_reels(id),
    lot_code             TEXT NULL,
    quality_status       TEXT NOT NULL,
    source_document_type TEXT NOT NULL,
    source_document_id   BLOB NOT NULL,
    line_no              INTEGER NOT NULL,
    event_type           TEXT NOT NULL,
    quantity_delta_e6    INTEGER NOT NULL,
    base_unit_code       TEXT NOT NULL,
    cost_delta_e6        INTEGER NOT NULL DEFAULT 0,
    correlation_id       BLOB NOT NULL,
    effective_at         TEXT NOT NULL,
    UNIQUE (tenant_id, source_document_type, source_document_id, line_no, event_type)
);
CREATE INDEX idx_stock_ledger_reel ON stock_ledger (tenant_id, reel_id, effective_at, id);

-- 库存流水只追加：禁止修改和删除，更正必须追加反向流水。
CREATE TRIGGER stock_ledger_no_update BEFORE UPDATE ON stock_ledger
BEGIN SELECT RAISE(ABORT, 'stock_ledger is append-only'); END;
CREATE TRIGGER stock_ledger_no_delete BEFORE DELETE ON stock_ledger
BEGIN SELECT RAISE(ABORT, 'stock_ledger is append-only'); END;

-- dimension_key 是规范化后的维度字符串，用它做唯一键，避免 NULL 列导致重复余额行。
CREATE TABLE inventory_balances (
    id              BLOB PRIMARY KEY,
    tenant_id       BLOB NOT NULL REFERENCES tenants(id),
    dimension_key   TEXT NOT NULL,
    organization_id BLOB NOT NULL REFERENCES organizations(id),
    warehouse_id    BLOB NOT NULL REFERENCES warehouses(id),
    sku_id          BLOB NOT NULL REFERENCES product_skus(id),
    reel_id         BLOB NULL REFERENCES cable_reels(id),
    lot_code        TEXT NULL,
    quality_status  TEXT NOT NULL,
    on_hand_e6      INTEGER NOT NULL DEFAULT 0 CHECK (on_hand_e6 >= 0),
    reserved_e6     INTEGER NOT NULL DEFAULT 0 CHECK (reserved_e6 >= 0),
    blocked_e6      INTEGER NOT NULL DEFAULT 0 CHECK (blocked_e6 >= 0),
    version         INTEGER NOT NULL DEFAULT 1,
    updated_at      TEXT NOT NULL,
    UNIQUE (tenant_id, dimension_key),
    CHECK (reserved_e6 + blocked_e6 <= on_hand_e6)
);

CREATE TABLE idempotency_keys (
    tenant_id     BLOB NOT NULL,
    key           TEXT NOT NULL,
    request_hash  TEXT NOT NULL,
    response_json TEXT NULL,
    created_at    TEXT NOT NULL,
    PRIMARY KEY (tenant_id, key)
);

CREATE TABLE audit_events (
    id            BLOB PRIMARY KEY,
    tenant_id     BLOB NOT NULL,
    actor_user_id BLOB NULL,
    action        TEXT NOT NULL,
    target_type   TEXT NOT NULL,
    target_id     BLOB NOT NULL,
    detail_json   TEXT NOT NULL,
    occurred_at   TEXT NOT NULL
);

CREATE TABLE outbox_events (
    id           BLOB PRIMARY KEY,
    tenant_id    BLOB NOT NULL,
    event_type   TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    created_at   TEXT NOT NULL,
    published_at TEXT NULL
);
