-- 修正 reel_events 库位范围校验：NULL 侧放行，非空侧分别校验租户/组织/仓库。
-- 事件没有组织列，因此组织边界由盘号所属仓库派生。

CREATE OR REPLACE FUNCTION reel_event_locations_in_scope() RETURNS trigger AS $$
BEGIN
    IF (NEW.from_location_id IS NOT NULL OR NEW.to_location_id IS NOT NULL)
        AND NOT EXISTS (
            SELECT 1
            FROM cable_reels reel
            JOIN warehouses warehouse
              ON warehouse.id = reel.warehouse_id
             AND warehouse.tenant_id = reel.tenant_id
            LEFT JOIN warehouse_locations from_location
              ON from_location.id = NEW.from_location_id
             AND from_location.tenant_id = reel.tenant_id
             AND from_location.organization_id = warehouse.organization_id
             AND from_location.warehouse_id = reel.warehouse_id
            LEFT JOIN warehouse_locations to_location
              ON to_location.id = NEW.to_location_id
             AND to_location.tenant_id = reel.tenant_id
             AND to_location.organization_id = warehouse.organization_id
             AND to_location.warehouse_id = reel.warehouse_id
            WHERE reel.id = NEW.reel_id
              AND reel.tenant_id = NEW.tenant_id
              AND (NEW.from_location_id IS NULL OR from_location.id IS NOT NULL)
              AND (NEW.to_location_id IS NULL OR to_location.id IS NOT NULL)
        ) THEN
        RAISE EXCEPTION 'reel event locations must belong to reel tenant, organization and warehouse';
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
