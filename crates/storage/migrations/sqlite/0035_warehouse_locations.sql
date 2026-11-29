-- #56 货架、库位与同仓盘号移库；库位成为库存流水和余额维度。

CREATE UNIQUE INDEX warehouses_tenant_org_id ON warehouses(tenant_id, organization_id, id);
CREATE UNIQUE INDEX cable_reels_tenant_warehouse_id ON cable_reels(tenant_id, warehouse_id, id);

CREATE TABLE warehouse_racks (
    id              BLOB PRIMARY KEY,
    tenant_id       BLOB NOT NULL REFERENCES tenants(id),
    organization_id BLOB NOT NULL,
    warehouse_id    BLOB NOT NULL,
    code            TEXT NOT NULL CHECK (code = trim(code) AND length(code) > 0 AND length(code) <= 64),
    name            TEXT NOT NULL CHECK (length(trim(name)) > 0 AND length(name) <= 128),
    is_active       INTEGER NOT NULL DEFAULT 1 CHECK (is_active IN (0,1)),
    UNIQUE (tenant_id, organization_id, warehouse_id, id),
    UNIQUE (tenant_id, organization_id, warehouse_id, code),
    FOREIGN KEY (tenant_id, organization_id, warehouse_id)
        REFERENCES warehouses(tenant_id, organization_id, id)
);

CREATE TABLE warehouse_locations (
    id               BLOB PRIMARY KEY,
    tenant_id        BLOB NOT NULL REFERENCES tenants(id),
    organization_id  BLOB NOT NULL,
    warehouse_id     BLOB NOT NULL,
    rack_id          BLOB NOT NULL,
    parent_id        BLOB NULL,
    code             TEXT NOT NULL CHECK (code = trim(code) AND length(code) > 0 AND length(code) <= 64),
    name             TEXT NOT NULL CHECK (length(trim(name)) > 0 AND length(name) <= 128),
    location_type    TEXT NOT NULL CHECK (location_type = trim(location_type) AND length(location_type) > 0 AND length(location_type) <= 64),
    picking_sequence INTEGER NOT NULL DEFAULT 100 CHECK (picking_sequence >= 0),
    is_active        INTEGER NOT NULL DEFAULT 1 CHECK (is_active IN (0,1)),
    UNIQUE (tenant_id, organization_id, warehouse_id, id),
    UNIQUE (tenant_id, warehouse_id, id),
    UNIQUE (tenant_id, organization_id, warehouse_id, code),
    CHECK (parent_id IS NULL OR parent_id <> id),
    FOREIGN KEY (tenant_id, organization_id, warehouse_id)
        REFERENCES warehouses(tenant_id, organization_id, id),
    FOREIGN KEY (tenant_id, organization_id, warehouse_id, rack_id)
        REFERENCES warehouse_racks(tenant_id, organization_id, warehouse_id, id),
    FOREIGN KEY (tenant_id, organization_id, warehouse_id, parent_id)
        REFERENCES warehouse_locations(tenant_id, organization_id, warehouse_id, id)
);
CREATE INDEX idx_warehouse_locations_rack ON warehouse_locations(tenant_id, organization_id, warehouse_id, rack_id, picking_sequence, id);
CREATE INDEX idx_warehouse_locations_parent ON warehouse_locations(tenant_id, organization_id, warehouse_id, parent_id);

CREATE TRIGGER warehouse_locations_no_cycle_insert BEFORE INSERT ON warehouse_locations
WHEN NEW.parent_id IS NOT NULL AND EXISTS (
    WITH RECURSIVE ancestors(id, parent_id) AS (
        SELECT id, parent_id FROM warehouse_locations WHERE id = NEW.parent_id
        UNION ALL
        SELECT location.id, location.parent_id FROM warehouse_locations location
        JOIN ancestors ancestor ON location.id = ancestor.parent_id
    )
    SELECT 1 FROM ancestors WHERE id = NEW.id
)
BEGIN SELECT RAISE(ABORT, 'warehouse location hierarchy contains a cycle'); END;
CREATE TRIGGER warehouse_locations_no_cycle_update BEFORE UPDATE OF parent_id, id ON warehouse_locations
WHEN NEW.parent_id IS NOT NULL AND EXISTS (
    WITH RECURSIVE ancestors(id, parent_id) AS (
        SELECT id, parent_id FROM warehouse_locations WHERE id = NEW.parent_id
        UNION ALL
        SELECT location.id, location.parent_id FROM warehouse_locations location
        JOIN ancestors ancestor ON location.id = ancestor.parent_id
    )
    SELECT 1 FROM ancestors WHERE id = NEW.id
)
BEGIN SELECT RAISE(ABORT, 'warehouse location hierarchy contains a cycle'); END;

ALTER TABLE cable_reels ADD COLUMN location_id BLOB NULL;
CREATE INDEX idx_reels_location ON cable_reels(tenant_id, warehouse_id, location_id);

CREATE TABLE reel_location_moves (
    id                    BLOB PRIMARY KEY,
    tenant_id             BLOB NOT NULL REFERENCES tenants(id),
    organization_id       BLOB NOT NULL,
    warehouse_id          BLOB NOT NULL,
    document_no           TEXT NOT NULL CHECK (document_no = trim(document_no) AND length(document_no) > 0 AND length(document_no) <= 128),
    reel_id               BLOB NOT NULL,
    from_location_id      BLOB NOT NULL,
    to_location_id        BLOB NOT NULL,
    reason                TEXT NOT NULL CHECK (length(trim(reason)) > 0 AND length(reason) <= 500),
    created_by            BLOB NOT NULL,
    created_at            TEXT NOT NULL,
    updated_at            TEXT NOT NULL,
    status                TEXT NOT NULL DEFAULT 'draft' CHECK (status IN ('draft','posted')),
    posted_by             BLOB NULL,
    posted_at             TEXT NULL,
    version               INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1),
    UNIQUE (tenant_id, organization_id, document_no),
    UNIQUE (tenant_id, organization_id, id),
    CHECK (from_location_id <> to_location_id),
    CHECK (updated_at >= created_at),
    CHECK ((status = 'draft' AND posted_by IS NULL AND posted_at IS NULL)
        OR (status = 'posted' AND posted_by IS NOT NULL AND posted_at IS NOT NULL
            AND posted_at >= created_at AND updated_at = posted_at)),
    FOREIGN KEY (tenant_id, organization_id, warehouse_id)
        REFERENCES warehouses(tenant_id, organization_id, id),
    FOREIGN KEY (tenant_id, warehouse_id, reel_id)
        REFERENCES cable_reels(tenant_id, warehouse_id, id),
    FOREIGN KEY (tenant_id, organization_id, warehouse_id, from_location_id)
        REFERENCES warehouse_locations(tenant_id, organization_id, warehouse_id, id),
    FOREIGN KEY (tenant_id, organization_id, warehouse_id, to_location_id)
        REFERENCES warehouse_locations(tenant_id, organization_id, warehouse_id, id)
);
CREATE INDEX idx_reel_location_moves_reel ON reel_location_moves(tenant_id, organization_id, reel_id, created_at DESC, id);
CREATE INDEX idx_reel_location_moves_locations ON reel_location_moves(tenant_id, organization_id, warehouse_id, from_location_id, to_location_id);

ALTER TABLE reel_events ADD COLUMN from_location_id BLOB NULL REFERENCES warehouse_locations(id);
ALTER TABLE reel_events ADD COLUMN to_location_id BLOB NULL REFERENCES warehouse_locations(id);
CREATE INDEX idx_reel_events_locations ON reel_events(tenant_id, reel_id, from_location_id, to_location_id);

ALTER TABLE stock_ledger ADD COLUMN location_id BLOB NULL REFERENCES warehouse_locations(id);
ALTER TABLE inventory_balances ADD COLUMN location_id BLOB NULL REFERENCES warehouse_locations(id);
UPDATE inventory_balances
SET dimension_key = dimension_key || '|p='
WHERE instr(dimension_key, '|p=') = 0;

CREATE TRIGGER cable_reels_location_scope_insert BEFORE INSERT ON cable_reels
WHEN NEW.location_id IS NOT NULL AND NOT EXISTS (
    SELECT 1 FROM warehouse_locations location
    JOIN warehouses warehouse ON warehouse.id = NEW.warehouse_id
    WHERE location.id = NEW.location_id
      AND location.tenant_id = NEW.tenant_id
      AND location.warehouse_id = NEW.warehouse_id
      AND warehouse.tenant_id = NEW.tenant_id
) OR (NEW.reel_status = 'in_transit' AND NEW.location_id IS NOT NULL)
BEGIN SELECT RAISE(ABORT, 'reel location must belong to reel tenant and warehouse'); END;
CREATE TRIGGER cable_reels_location_scope_update BEFORE UPDATE OF location_id, warehouse_id, tenant_id, reel_status ON cable_reels
WHEN NEW.location_id IS NOT NULL AND NOT EXISTS (
    SELECT 1 FROM warehouse_locations location
    JOIN warehouses warehouse ON warehouse.id = NEW.warehouse_id
    WHERE location.id = NEW.location_id
      AND location.tenant_id = NEW.tenant_id
      AND location.warehouse_id = NEW.warehouse_id
      AND warehouse.tenant_id = NEW.tenant_id
) OR (NEW.reel_status = 'in_transit' AND NEW.location_id IS NOT NULL)
BEGIN SELECT RAISE(ABORT, 'reel location must belong to reel tenant and warehouse'); END;

CREATE TRIGGER stock_ledger_location_scope BEFORE INSERT ON stock_ledger
WHEN (NEW.in_transit = 1 AND NEW.location_id IS NOT NULL)
  OR (NEW.location_id IS NOT NULL AND NOT EXISTS (
      SELECT 1 FROM warehouse_locations location
      WHERE location.id = NEW.location_id
        AND location.tenant_id = NEW.tenant_id
        AND location.organization_id = NEW.organization_id
        AND location.warehouse_id = NEW.warehouse_id
  ))
BEGIN SELECT RAISE(ABORT, 'ledger location dimension is out of scope'); END;
CREATE INDEX idx_stock_ledger_location ON stock_ledger(tenant_id, organization_id, warehouse_id, location_id, effective_at, id);

CREATE TRIGGER inventory_balances_location_scope_insert BEFORE INSERT ON inventory_balances
WHEN (NEW.in_transit = 1 AND NEW.location_id IS NOT NULL)
  OR (NEW.location_id IS NOT NULL AND NOT EXISTS (
      SELECT 1 FROM warehouse_locations location
      WHERE location.id = NEW.location_id
        AND location.tenant_id = NEW.tenant_id
        AND location.organization_id = NEW.organization_id
        AND location.warehouse_id = NEW.warehouse_id
  ))
BEGIN SELECT RAISE(ABORT, 'balance location dimension is out of scope'); END;
CREATE TRIGGER inventory_balances_location_scope_update BEFORE UPDATE OF location_id, tenant_id, organization_id, warehouse_id, in_transit ON inventory_balances
WHEN (NEW.in_transit = 1 AND NEW.location_id IS NOT NULL)
  OR (NEW.location_id IS NOT NULL AND NOT EXISTS (
      SELECT 1 FROM warehouse_locations location
      WHERE location.id = NEW.location_id
        AND location.tenant_id = NEW.tenant_id
        AND location.organization_id = NEW.organization_id
        AND location.warehouse_id = NEW.warehouse_id
  ))
BEGIN SELECT RAISE(ABORT, 'balance location dimension is out of scope'); END;
CREATE INDEX idx_inventory_balances_location ON inventory_balances(tenant_id, organization_id, warehouse_id, location_id);

CREATE TRIGGER reel_events_location_scope BEFORE INSERT ON reel_events
WHEN (NEW.from_location_id IS NOT NULL OR NEW.to_location_id IS NOT NULL) AND NOT EXISTS (
    SELECT 1 FROM cable_reels reel
    JOIN warehouse_locations from_location ON from_location.id = NEW.from_location_id
    JOIN warehouse_locations to_location ON to_location.id = NEW.to_location_id
    WHERE reel.id = NEW.reel_id
      AND reel.tenant_id = NEW.tenant_id
      AND from_location.tenant_id = reel.tenant_id
      AND from_location.warehouse_id = reel.warehouse_id
      AND to_location.tenant_id = reel.tenant_id
      AND to_location.warehouse_id = reel.warehouse_id
)
BEGIN SELECT RAISE(ABORT, 'reel event locations must belong to reel warehouse'); END;
