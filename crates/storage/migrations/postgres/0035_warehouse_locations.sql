-- #56 货架、库位与同仓盘号移库；库位成为库存流水和余额维度。

CREATE UNIQUE INDEX warehouses_tenant_org_id ON warehouses(tenant_id, organization_id, id);
CREATE UNIQUE INDEX cable_reels_tenant_warehouse_id ON cable_reels(tenant_id, warehouse_id, id);

CREATE TABLE warehouse_racks (
    id              UUID PRIMARY KEY,
    tenant_id       UUID NOT NULL REFERENCES tenants(id),
    organization_id UUID NOT NULL,
    warehouse_id    UUID NOT NULL,
    code            VARCHAR(64) NOT NULL CHECK (code = btrim(code) AND length(code) > 0),
    name            TEXT NOT NULL CHECK (length(btrim(name)) > 0 AND length(name) <= 128),
    is_active       BOOLEAN NOT NULL DEFAULT TRUE,
    UNIQUE (tenant_id, organization_id, warehouse_id, id),
    UNIQUE (tenant_id, organization_id, warehouse_id, code),
    FOREIGN KEY (tenant_id, organization_id, warehouse_id)
        REFERENCES warehouses(tenant_id, organization_id, id)
);

CREATE TABLE warehouse_locations (
    id               UUID PRIMARY KEY,
    tenant_id        UUID NOT NULL REFERENCES tenants(id),
    organization_id  UUID NOT NULL,
    warehouse_id     UUID NOT NULL,
    rack_id          UUID NOT NULL,
    parent_id        UUID NULL,
    code             VARCHAR(64) NOT NULL CHECK (code = btrim(code) AND length(code) > 0),
    name             TEXT NOT NULL CHECK (length(btrim(name)) > 0 AND length(name) <= 128),
    location_type    VARCHAR(64) NOT NULL CHECK (location_type = btrim(location_type) AND length(location_type) > 0),
    picking_sequence INTEGER NOT NULL DEFAULT 100 CHECK (picking_sequence >= 0),
    is_active        BOOLEAN NOT NULL DEFAULT TRUE,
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

CREATE FUNCTION warehouse_locations_reject_cycle() RETURNS trigger AS $$
BEGIN
    IF NEW.parent_id = NEW.id OR EXISTS (
        WITH RECURSIVE ancestors(id, parent_id) AS (
            SELECT id, parent_id FROM warehouse_locations WHERE id = NEW.parent_id
            UNION ALL
            SELECT location.id, location.parent_id
            FROM warehouse_locations location
            JOIN ancestors ancestor ON location.id = ancestor.parent_id
        )
        SELECT 1 FROM ancestors WHERE id = NEW.id
    ) THEN
        RAISE EXCEPTION 'warehouse location hierarchy contains a cycle';
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER warehouse_locations_no_cycle_insert
    BEFORE INSERT ON warehouse_locations
    FOR EACH ROW EXECUTE FUNCTION warehouse_locations_reject_cycle();
CREATE TRIGGER warehouse_locations_no_cycle_update
    BEFORE UPDATE OF parent_id, id ON warehouse_locations
    FOR EACH ROW EXECUTE FUNCTION warehouse_locations_reject_cycle();

ALTER TABLE cable_reels ADD COLUMN location_id UUID NULL;
ALTER TABLE cable_reels ADD CONSTRAINT cable_reels_location_scope
    FOREIGN KEY (tenant_id, warehouse_id, location_id)
    REFERENCES warehouse_locations(tenant_id, warehouse_id, id);
ALTER TABLE cable_reels ADD CONSTRAINT cable_reels_transit_location_check
    CHECK (reel_status <> 'in_transit' OR location_id IS NULL);
CREATE INDEX idx_reels_location ON cable_reels(tenant_id, warehouse_id, location_id);

CREATE TABLE reel_location_moves (
    id                    UUID PRIMARY KEY,
    tenant_id             UUID NOT NULL REFERENCES tenants(id),
    organization_id       UUID NOT NULL,
    warehouse_id          UUID NOT NULL,
    document_no           VARCHAR(128) NOT NULL CHECK (document_no = btrim(document_no) AND length(document_no) > 0),
    reel_id               UUID NOT NULL,
    from_location_id      UUID NOT NULL,
    to_location_id        UUID NOT NULL,
    reason                TEXT NOT NULL CHECK (length(btrim(reason)) > 0 AND length(reason) <= 500),
    created_by            UUID NOT NULL,
    created_at            TEXT NOT NULL,
    updated_at            TEXT NOT NULL,
    status                VARCHAR(16) NOT NULL DEFAULT 'draft' CHECK (status IN ('draft','posted')),
    posted_by             UUID NULL,
    posted_at             TEXT NULL,
    version               BIGINT NOT NULL DEFAULT 1 CHECK (version >= 1),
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

ALTER TABLE reel_events
    ADD COLUMN from_location_id UUID NULL REFERENCES warehouse_locations(id),
    ADD COLUMN to_location_id UUID NULL REFERENCES warehouse_locations(id);
CREATE INDEX idx_reel_events_locations ON reel_events(tenant_id, reel_id, from_location_id, to_location_id);

ALTER TABLE stock_ledger ADD COLUMN location_id UUID NULL;
ALTER TABLE stock_ledger ADD CONSTRAINT stock_ledger_location_scope
    FOREIGN KEY (tenant_id, organization_id, warehouse_id, location_id)
    REFERENCES warehouse_locations(tenant_id, organization_id, warehouse_id, id);
ALTER TABLE stock_ledger ADD CONSTRAINT stock_ledger_transit_location_check
    CHECK (NOT in_transit OR location_id IS NULL);
CREATE INDEX idx_stock_ledger_location ON stock_ledger(tenant_id, organization_id, warehouse_id, location_id, effective_at, id);

ALTER TABLE inventory_balances ADD COLUMN location_id UUID NULL;
ALTER TABLE inventory_balances ADD CONSTRAINT inventory_balances_location_scope
    FOREIGN KEY (tenant_id, organization_id, warehouse_id, location_id)
    REFERENCES warehouse_locations(tenant_id, organization_id, warehouse_id, id);
ALTER TABLE inventory_balances ADD CONSTRAINT inventory_balances_transit_location_check
    CHECK (NOT in_transit OR location_id IS NULL);
UPDATE inventory_balances
SET dimension_key = dimension_key || '|p='
WHERE strpos(dimension_key, '|p=') = 0;
CREATE INDEX idx_inventory_balances_location ON inventory_balances(tenant_id, organization_id, warehouse_id, location_id);

CREATE FUNCTION reel_event_locations_in_scope() RETURNS trigger AS $$
BEGIN
    IF (NEW.from_location_id IS NOT NULL OR NEW.to_location_id IS NOT NULL)
        AND NOT EXISTS (
            SELECT 1 FROM cable_reels reel
            JOIN warehouse_locations from_location ON from_location.id = NEW.from_location_id
            JOIN warehouse_locations to_location ON to_location.id = NEW.to_location_id
            WHERE reel.id = NEW.reel_id
              AND reel.tenant_id = NEW.tenant_id
              AND from_location.tenant_id = reel.tenant_id
              AND from_location.warehouse_id = reel.warehouse_id
              AND to_location.tenant_id = reel.tenant_id
              AND to_location.warehouse_id = reel.warehouse_id
        ) THEN
        RAISE EXCEPTION 'reel event locations must belong to reel warehouse';
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER reel_events_location_scope
    BEFORE INSERT ON reel_events
    FOR EACH ROW EXECUTE FUNCTION reel_event_locations_in_scope();
