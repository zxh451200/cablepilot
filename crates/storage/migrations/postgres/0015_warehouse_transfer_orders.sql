-- 仓库调拨单与独立在途库存。普通 dimension_key 保持旧格式；在途使用 t=1| 前缀。
-- nil 领域仓库标记落为 NULL warehouse_id + in_transit=true，不创建伪可用仓。

ALTER TABLE cable_reels DROP CONSTRAINT cable_reels_reel_status_check;
ALTER TABLE cable_reels ADD CONSTRAINT cable_reels_reel_status_check
    CHECK (reel_status IN ('available','reserved','picking','empty','frozen','in_transit','scrapped','quarantined'));

ALTER TABLE stock_ledger ALTER COLUMN warehouse_id DROP NOT NULL;
ALTER TABLE stock_ledger ADD COLUMN in_transit BOOLEAN NOT NULL DEFAULT FALSE;
ALTER TABLE stock_ledger ADD CONSTRAINT stock_ledger_transit_location_check
    CHECK ((in_transit AND warehouse_id IS NULL) OR (NOT in_transit AND warehouse_id IS NOT NULL));
DO $$
DECLARE constraint_name text;
BEGIN
    SELECT conname INTO constraint_name
    FROM pg_constraint
    WHERE conrelid = 'stock_ledger'::regclass AND contype = 'u';
    EXECUTE format('ALTER TABLE stock_ledger DROP CONSTRAINT %I', constraint_name);
END;
$$;
ALTER TABLE stock_ledger ADD CONSTRAINT stock_ledger_movement_unique
    UNIQUE (tenant_id, source_document_type, source_document_id, line_no, event_type, in_transit, correlation_id);

ALTER TABLE inventory_balances ALTER COLUMN warehouse_id DROP NOT NULL;
ALTER TABLE inventory_balances ADD COLUMN in_transit BOOLEAN NOT NULL DEFAULT FALSE;
ALTER TABLE inventory_balances ADD CONSTRAINT inventory_balances_transit_location_check
    CHECK ((in_transit AND warehouse_id IS NULL) OR (NOT in_transit AND warehouse_id IS NOT NULL));
ALTER TABLE inventory_balances ADD CONSTRAINT inventory_balances_transit_reserved_check
    CHECK (NOT in_transit OR reserved_qty = 0);
DO $$
DECLARE constraint_name text;
BEGIN
    SELECT conname INTO constraint_name
    FROM pg_constraint
    WHERE conrelid = 'inventory_balances'::regclass AND contype = 'u';
    EXECUTE format('ALTER TABLE inventory_balances DROP CONSTRAINT %I', constraint_name);
END;
$$;
ALTER TABLE inventory_balances ADD CONSTRAINT inventory_balances_dimension_unique
    UNIQUE (tenant_id, dimension_key, in_transit);

CREATE TABLE transfer_orders (
    id                     UUID PRIMARY KEY,
    tenant_id              UUID NOT NULL REFERENCES tenants(id),
    organization_id        UUID NOT NULL REFERENCES organizations(id),
    document_no            VARCHAR(64) NOT NULL,
    from_warehouse_id      UUID NOT NULL REFERENCES warehouses(id),
    to_warehouse_id        UUID NOT NULL REFERENCES warehouses(id),
    status                 VARCHAR(32) NOT NULL CHECK (status IN ('draft','submitted','approved','shipped','in_transit','partially_received','received','closed','cancelled')),
    note                   TEXT NULL,
    version                BIGINT NOT NULL DEFAULT 1,
    created_at             TIMESTAMPTZ NOT NULL,
    updated_at             TIMESTAMPTZ NOT NULL,
    shipped_at             TIMESTAMPTZ NULL,
    received_at            TIMESTAMPTZ NULL,
    closed_at              TIMESTAMPTZ NULL,
    cancelled_at           TIMESTAMPTZ NULL,
    difference_reason      TEXT NULL,
    difference_approved_by UUID NULL,
    UNIQUE (tenant_id, document_no),
    CHECK (from_warehouse_id <> to_warehouse_id)
);
CREATE INDEX idx_transfer_orders_tenant_org ON transfer_orders (tenant_id, organization_id, created_at DESC);

CREATE TABLE transfer_order_lines (
    id                       UUID PRIMARY KEY,
    tenant_id                UUID NOT NULL REFERENCES tenants(id),
    transfer_order_id        UUID NOT NULL REFERENCES transfer_orders(id),
    line_no                  INTEGER NOT NULL,
    sku_id                   UUID NOT NULL REFERENCES product_skus(id),
    sku_code_snapshot        VARCHAR(100) NOT NULL,
    base_unit_code           VARCHAR(24) NOT NULL,
    reel_id                  UUID NULL REFERENCES cable_reels(id),
    lot_code                 VARCHAR(100) NULL,
    quality_status           VARCHAR(20) NOT NULL,
    planned_qty              NUMERIC(24,6) NOT NULL CHECK (planned_qty > 0),
    unit_cost_value          NUMERIC(24,6) NOT NULL DEFAULT 0 CHECK (unit_cost_value >= 0),
    shipped_qty              NUMERIC(24,6) NOT NULL DEFAULT 0 CHECK (shipped_qty >= 0),
    received_qty             NUMERIC(24,6) NOT NULL DEFAULT 0 CHECK (received_qty >= 0),
    difference_qty           NUMERIC(24,6) NOT NULL DEFAULT 0 CHECK (difference_qty >= 0),
    shipped_cost_value       NUMERIC(24,6) NOT NULL DEFAULT 0 CHECK (shipped_cost_value >= 0),
    received_cost_value      NUMERIC(24,6) NOT NULL DEFAULT 0 CHECK (received_cost_value >= 0),
    difference_cost_value    NUMERIC(24,6) NOT NULL DEFAULT 0 CHECK (difference_cost_value >= 0),
    blocked_qty              NUMERIC(24,6) NOT NULL DEFAULT 0 CHECK (blocked_qty >= 0),
    version                  BIGINT NOT NULL DEFAULT 1,
    UNIQUE (transfer_order_id, line_no),
    CHECK (received_qty + difference_qty <= shipped_qty),
    CHECK (blocked_qty <= shipped_qty)
);
CREATE INDEX idx_transfer_lines_order ON transfer_order_lines (transfer_order_id, line_no);
CREATE INDEX idx_transfer_lines_reel ON transfer_order_lines (tenant_id, reel_id) WHERE reel_id IS NOT NULL;
