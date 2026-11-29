-- 仓库调拨单与独立在途库存。
-- 普通 BalanceKey 的 dimension_key 保持旧格式；在途键使用 t=1| 前缀。
-- nil 领域仓库标记在存储层落为 NULL warehouse_id + in_transit=1，不创建伪可用仓。

CREATE TABLE cable_reels_0015_new (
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
    reel_status             TEXT NOT NULL CHECK (reel_status IN ('available','reserved','picking','empty','frozen','in_transit','scrapped','quarantined')),
    version                 INTEGER NOT NULL DEFAULT 1,
    created_at              TEXT NOT NULL,
    updated_at              TEXT NOT NULL,
    UNIQUE (tenant_id, reel_code),
    CHECK (reserved_length_e6 <= remaining_length_e6),
    CHECK (remaining_length_e6 <= original_length_e6)
);
INSERT INTO cable_reels_0015_new (
    id, tenant_id, sku_id, warehouse_id, reel_code, lot_code, parent_reel_id,
    original_length_e6, remaining_length_e6, reserved_length_e6,
    remaining_cost_value_e6, quality_status, reel_status, version, created_at, updated_at
)
SELECT id, tenant_id, sku_id, warehouse_id, reel_code, lot_code, parent_reel_id,
       original_length_e6, remaining_length_e6, reserved_length_e6,
       remaining_cost_value_e6, quality_status, reel_status, version, created_at, updated_at
FROM cable_reels;
DROP TABLE cable_reels;
ALTER TABLE cable_reels_0015_new RENAME TO cable_reels;
CREATE INDEX idx_reels_availability ON cable_reels (tenant_id, sku_id, warehouse_id, reel_status);

CREATE TABLE stock_ledger_0015_new (
    id                   BLOB PRIMARY KEY,
    tenant_id            BLOB NOT NULL REFERENCES tenants(id),
    organization_id      BLOB NOT NULL REFERENCES organizations(id),
    warehouse_id         BLOB NULL REFERENCES warehouses(id),
    in_transit           INTEGER NOT NULL DEFAULT 0 CHECK (in_transit IN (0,1)),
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
    blocked_delta_e6     INTEGER NOT NULL DEFAULT 0,
    correlation_id       BLOB NOT NULL,
    effective_at         TEXT NOT NULL,
    UNIQUE (tenant_id, source_document_type, source_document_id, line_no, event_type, in_transit, correlation_id),
    CHECK ((in_transit = 1 AND warehouse_id IS NULL) OR (in_transit = 0 AND warehouse_id IS NOT NULL))
);
INSERT INTO stock_ledger_0015_new (
    id, tenant_id, organization_id, warehouse_id, in_transit, sku_id, reel_id,
    lot_code, quality_status, source_document_type, source_document_id, line_no,
    event_type, quantity_delta_e6, base_unit_code, cost_delta_e6,
    blocked_delta_e6, correlation_id, effective_at
)
SELECT id, tenant_id, organization_id, warehouse_id, 0, sku_id, reel_id,
       lot_code, quality_status, source_document_type, source_document_id, line_no,
       event_type, quantity_delta_e6, base_unit_code, cost_delta_e6,
       blocked_delta_e6, correlation_id, effective_at
FROM stock_ledger;
DROP TABLE stock_ledger;
ALTER TABLE stock_ledger_0015_new RENAME TO stock_ledger;
CREATE INDEX idx_stock_ledger_reel ON stock_ledger (tenant_id, reel_id, effective_at, id);
CREATE TRIGGER stock_ledger_no_update BEFORE UPDATE ON stock_ledger
BEGIN SELECT RAISE(ABORT, 'stock_ledger is append-only'); END;
CREATE TRIGGER stock_ledger_no_delete BEFORE DELETE ON stock_ledger
BEGIN SELECT RAISE(ABORT, 'stock_ledger is append-only'); END;

CREATE TABLE inventory_balances_0015_new (
    id              BLOB PRIMARY KEY,
    tenant_id       BLOB NOT NULL REFERENCES tenants(id),
    dimension_key   TEXT NOT NULL,
    organization_id BLOB NOT NULL REFERENCES organizations(id),
    warehouse_id    BLOB NULL REFERENCES warehouses(id),
    in_transit     INTEGER NOT NULL DEFAULT 0 CHECK (in_transit IN (0,1)),
    sku_id          BLOB NOT NULL REFERENCES product_skus(id),
    reel_id         BLOB NULL REFERENCES cable_reels(id),
    lot_code        TEXT NULL,
    quality_status  TEXT NOT NULL,
    on_hand_e6      INTEGER NOT NULL DEFAULT 0 CHECK (on_hand_e6 >= 0),
    reserved_e6     INTEGER NOT NULL DEFAULT 0 CHECK (reserved_e6 >= 0),
    blocked_e6      INTEGER NOT NULL DEFAULT 0 CHECK (blocked_e6 >= 0),
    version         INTEGER NOT NULL DEFAULT 1,
    updated_at      TEXT NOT NULL,
    UNIQUE (tenant_id, dimension_key, in_transit),
    CHECK (reserved_e6 + blocked_e6 <= on_hand_e6),
    CHECK (in_transit = 0 OR reserved_e6 = 0),
    CHECK ((in_transit = 1 AND warehouse_id IS NULL) OR (in_transit = 0 AND warehouse_id IS NOT NULL))
);
INSERT INTO inventory_balances_0015_new (
    id, tenant_id, dimension_key, organization_id, warehouse_id, in_transit,
    sku_id, reel_id, lot_code, quality_status, on_hand_e6, reserved_e6,
    blocked_e6, version, updated_at
)
SELECT id, tenant_id, dimension_key, organization_id, warehouse_id, 0,
       sku_id, reel_id, lot_code, quality_status, on_hand_e6, reserved_e6,
       blocked_e6, version, updated_at
FROM inventory_balances;
DROP TABLE inventory_balances;
ALTER TABLE inventory_balances_0015_new RENAME TO inventory_balances;

CREATE TABLE transfer_orders (
    id                       BLOB PRIMARY KEY,
    tenant_id                BLOB NOT NULL REFERENCES tenants(id),
    organization_id          BLOB NOT NULL REFERENCES organizations(id),
    document_no              TEXT NOT NULL,
    from_warehouse_id        BLOB NOT NULL REFERENCES warehouses(id),
    to_warehouse_id          BLOB NOT NULL REFERENCES warehouses(id),
    status                   TEXT NOT NULL CHECK (status IN ('draft','submitted','approved','shipped','in_transit','partially_received','received','closed','cancelled')),
    note                     TEXT NULL,
    version                  INTEGER NOT NULL DEFAULT 1,
    created_at               TEXT NOT NULL,
    updated_at               TEXT NOT NULL,
    shipped_at               TEXT NULL,
    received_at              TEXT NULL,
    closed_at                TEXT NULL,
    cancelled_at             TEXT NULL,
    difference_reason        TEXT NULL,
    difference_approved_by   BLOB NULL,
    UNIQUE (tenant_id, document_no),
    CHECK (from_warehouse_id <> to_warehouse_id)
);
CREATE INDEX idx_transfer_orders_tenant_org ON transfer_orders (tenant_id, organization_id, created_at DESC);

CREATE TABLE transfer_order_lines (
    id                       BLOB PRIMARY KEY,
    tenant_id                BLOB NOT NULL REFERENCES tenants(id),
    transfer_order_id        BLOB NOT NULL REFERENCES transfer_orders(id),
    line_no                  INTEGER NOT NULL,
    sku_id                   BLOB NOT NULL REFERENCES product_skus(id),
    sku_code_snapshot        TEXT NOT NULL,
    base_unit_code           TEXT NOT NULL,
    reel_id                  BLOB NULL REFERENCES cable_reels(id),
    lot_code                 TEXT NULL,
    quality_status           TEXT NOT NULL,
    planned_qty_e6           INTEGER NOT NULL CHECK (planned_qty_e6 > 0),
    unit_cost_value_e6       INTEGER NOT NULL DEFAULT 0 CHECK (unit_cost_value_e6 >= 0),
    shipped_qty_e6           INTEGER NOT NULL DEFAULT 0 CHECK (shipped_qty_e6 >= 0),
    received_qty_e6          INTEGER NOT NULL DEFAULT 0 CHECK (received_qty_e6 >= 0),
    difference_qty_e6        INTEGER NOT NULL DEFAULT 0 CHECK (difference_qty_e6 >= 0),
    shipped_cost_value_e6    INTEGER NOT NULL DEFAULT 0 CHECK (shipped_cost_value_e6 >= 0),
    received_cost_value_e6   INTEGER NOT NULL DEFAULT 0 CHECK (received_cost_value_e6 >= 0),
    difference_cost_value_e6 INTEGER NOT NULL DEFAULT 0 CHECK (difference_cost_value_e6 >= 0),
    blocked_qty_e6           INTEGER NOT NULL DEFAULT 0 CHECK (blocked_qty_e6 >= 0),
    version                  INTEGER NOT NULL DEFAULT 1,
    UNIQUE (transfer_order_id, line_no),
    CHECK (received_qty_e6 + difference_qty_e6 <= shipped_qty_e6),
    CHECK (blocked_qty_e6 <= shipped_qty_e6)
);
CREATE INDEX idx_transfer_lines_order ON transfer_order_lines (transfer_order_id, line_no);
CREATE INDEX idx_transfer_lines_reel ON transfer_order_lines (tenant_id, reel_id) WHERE reel_id IS NOT NULL;
