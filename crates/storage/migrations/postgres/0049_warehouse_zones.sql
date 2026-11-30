-- #57 仓库区域：旧货架/库位保持 NULL，新行必须归属启用且同作用域的区域。

CREATE TABLE warehouse_zones (
    id              UUID PRIMARY KEY,
    tenant_id       UUID NOT NULL REFERENCES tenants(id),
    organization_id UUID NOT NULL,
    warehouse_id    UUID NOT NULL,
    code            VARCHAR(64) NOT NULL CHECK (code = btrim(code) AND length(code) > 0),
    name            TEXT NOT NULL CHECK (length(btrim(name)) > 0 AND length(name) <= 128),
    zone_type       VARCHAR(16) NOT NULL CHECK (zone_type IN ('normal','staging','quarantine','returns','in_transit')),
    is_active       BOOLEAN NOT NULL DEFAULT TRUE,
    created_at      TEXT NOT NULL,
    updated_at      TEXT NOT NULL CHECK (updated_at >= created_at),
    version         BIGINT NOT NULL DEFAULT 1 CHECK (version >= 1),
    UNIQUE (tenant_id, organization_id, warehouse_id, id),
    UNIQUE (tenant_id, organization_id, warehouse_id, code),
    FOREIGN KEY (tenant_id, organization_id, warehouse_id)
        REFERENCES warehouses(tenant_id, organization_id, id)
);

ALTER TABLE warehouse_racks ADD COLUMN zone_id UUID NULL;
ALTER TABLE warehouse_racks ADD CONSTRAINT warehouse_racks_zone_scope
    FOREIGN KEY (tenant_id, organization_id, warehouse_id, zone_id)
    REFERENCES warehouse_zones(tenant_id, organization_id, warehouse_id, id);
ALTER TABLE warehouse_locations ADD COLUMN zone_id UUID NULL;
ALTER TABLE warehouse_locations ADD CONSTRAINT warehouse_locations_zone_scope
    FOREIGN KEY (tenant_id, organization_id, warehouse_id, zone_id)
    REFERENCES warehouse_zones(tenant_id, organization_id, warehouse_id, id);
CREATE INDEX idx_warehouse_racks_zone ON warehouse_racks(tenant_id, organization_id, warehouse_id, zone_id, code);
CREATE INDEX idx_warehouse_locations_zone ON warehouse_locations(tenant_id, organization_id, warehouse_id, zone_id, rack_id, picking_sequence);

CREATE FUNCTION warehouse_zone_rack_location_guard() RETURNS trigger AS $$
BEGIN
    IF TG_OP = 'INSERT' AND TG_TABLE_NAME = 'warehouse_racks' THEN
        IF NEW.zone_id IS NULL OR NOT EXISTS (
            SELECT 1 FROM warehouse_zones zone WHERE zone.id = NEW.zone_id
              AND zone.tenant_id = NEW.tenant_id AND zone.organization_id = NEW.organization_id
              AND zone.warehouse_id = NEW.warehouse_id AND zone.is_active
        ) THEN RAISE EXCEPTION 'new rack requires an active same-scope zone'; END IF;
    ELSIF TG_TABLE_NAME = 'warehouse_racks' THEN
        IF NEW.zone_id IS NULL OR NOT EXISTS (
            SELECT 1 FROM warehouse_zones zone WHERE zone.id = NEW.zone_id
              AND zone.tenant_id = NEW.tenant_id AND zone.organization_id = NEW.organization_id
              AND zone.warehouse_id = NEW.warehouse_id AND zone.is_active
        ) THEN RAISE EXCEPTION 'rack zone must be active and in scope'; END IF;
    ELSE
        IF NEW.zone_id IS NULL OR NOT EXISTS (
            SELECT 1 FROM warehouse_racks rack JOIN warehouse_zones zone ON zone.id = rack.zone_id
            WHERE rack.id = NEW.rack_id AND rack.zone_id = NEW.zone_id
              AND rack.tenant_id = NEW.tenant_id AND rack.organization_id = NEW.organization_id
              AND rack.warehouse_id = NEW.warehouse_id AND zone.is_active
        ) OR (NEW.parent_id IS NOT NULL AND NOT EXISTS (
            SELECT 1 FROM warehouse_locations parent WHERE parent.id = NEW.parent_id
              AND parent.rack_id = NEW.rack_id AND parent.zone_id = NEW.zone_id
              AND parent.tenant_id = NEW.tenant_id AND parent.organization_id = NEW.organization_id
              AND parent.warehouse_id = NEW.warehouse_id
        )) THEN RAISE EXCEPTION 'location zone must match active rack and parent'; END IF;
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER warehouse_racks_zone_insert BEFORE INSERT ON warehouse_racks
    FOR EACH ROW EXECUTE FUNCTION warehouse_zone_rack_location_guard();
CREATE TRIGGER warehouse_racks_zone_update BEFORE UPDATE OF zone_id, tenant_id, organization_id, warehouse_id ON warehouse_racks
    FOR EACH ROW EXECUTE FUNCTION warehouse_zone_rack_location_guard();
CREATE TRIGGER warehouse_locations_zone_insert BEFORE INSERT ON warehouse_locations
    FOR EACH ROW EXECUTE FUNCTION warehouse_zone_rack_location_guard();
CREATE TRIGGER warehouse_locations_zone_update BEFORE UPDATE OF zone_id, rack_id, parent_id, tenant_id, organization_id, warehouse_id ON warehouse_locations
    FOR EACH ROW EXECUTE FUNCTION warehouse_zone_rack_location_guard();

CREATE FUNCTION warehouse_zones_guard_assigned_reels() RETURNS trigger AS $$
BEGIN
    IF NEW.is_active = FALSE AND EXISTS (
        SELECT 1 FROM warehouse_locations location JOIN cable_reels reel ON reel.location_id = location.id
        WHERE location.zone_id = NEW.id AND location.tenant_id = NEW.tenant_id
          AND location.organization_id = NEW.organization_id AND location.warehouse_id = NEW.warehouse_id
    ) THEN RAISE EXCEPTION 'cannot deactivate zone with assigned reels'; END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER warehouse_zones_reel_deactivation BEFORE UPDATE OF is_active ON warehouse_zones
    FOR EACH ROW EXECUTE FUNCTION warehouse_zones_guard_assigned_reels();

CREATE FUNCTION cable_reels_guard_active_zone() RETURNS trigger AS $$
BEGIN
    IF NEW.location_id IS NOT NULL AND EXISTS (
        SELECT 1 FROM warehouse_locations location
        WHERE location.id = NEW.location_id AND location.tenant_id = NEW.tenant_id
          AND location.warehouse_id = NEW.warehouse_id AND location.zone_id IS NOT NULL
    ) AND NOT EXISTS (
        SELECT 1 FROM warehouse_locations location JOIN warehouse_zones zone ON zone.id = location.zone_id
        WHERE location.id = NEW.location_id AND location.tenant_id = NEW.tenant_id
          AND location.warehouse_id = NEW.warehouse_id AND zone.is_active
    ) THEN RAISE EXCEPTION 'reel cannot be assigned to an inactive zone'; END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER cable_reels_active_zone_insert BEFORE INSERT ON cable_reels
    FOR EACH ROW EXECUTE FUNCTION cable_reels_guard_active_zone();
CREATE TRIGGER cable_reels_active_zone_update BEFORE UPDATE OF location_id, tenant_id, warehouse_id ON cable_reels
    FOR EACH ROW EXECUTE FUNCTION cable_reels_guard_active_zone();
