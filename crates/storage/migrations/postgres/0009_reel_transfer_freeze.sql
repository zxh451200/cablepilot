-- 盘号即时移库与冻结/解冻（规格 3.8、23.9、24.1～24.5）。
-- 冻结桶独立于预留桶；移库在来源/目的仓分别记录 blocked 搬迁。

ALTER TABLE reel_events
    ADD COLUMN from_warehouse_id UUID NULL REFERENCES warehouses(id),
    ADD COLUMN to_warehouse_id UUID NULL REFERENCES warehouses(id),
    ADD COLUMN reason TEXT NULL,
    ADD COLUMN blocked_delta_m NUMERIC(24,6) NOT NULL DEFAULT 0;

ALTER TABLE stock_ledger
    ADD COLUMN blocked_delta NUMERIC(24,6) NOT NULL DEFAULT 0;

CREATE FUNCTION reel_events_append_only() RETURNS trigger AS $$
BEGIN
    RAISE EXCEPTION 'reel_events is append-only';
END;
$$ LANGUAGE plpgsql;

CREATE TRIGGER reel_events_no_update_delete
    BEFORE UPDATE OR DELETE ON reel_events
    FOR EACH ROW EXECUTE FUNCTION reel_events_append_only();
