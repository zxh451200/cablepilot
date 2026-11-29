-- 盘号即时移库与冻结/解冻（规格 3.8、23.9、24.1～24.5）。
-- 冻结桶独立于预留桶；移库在来源/目的仓分别记录 blocked 搬迁。

ALTER TABLE reel_events ADD COLUMN from_warehouse_id BLOB NULL REFERENCES warehouses(id);
ALTER TABLE reel_events ADD COLUMN to_warehouse_id BLOB NULL REFERENCES warehouses(id);
ALTER TABLE reel_events ADD COLUMN reason TEXT NULL;
ALTER TABLE reel_events ADD COLUMN blocked_delta_e6 INTEGER NOT NULL DEFAULT 0;

ALTER TABLE stock_ledger ADD COLUMN blocked_delta_e6 INTEGER NOT NULL DEFAULT 0;

-- 盘号时间线同样只追加，历史原因和仓库轨迹不可被覆盖。
CREATE TRIGGER reel_events_no_update BEFORE UPDATE ON reel_events
BEGIN SELECT RAISE(ABORT, 'reel_events is append-only'); END;
CREATE TRIGGER reel_events_no_delete BEFORE DELETE ON reel_events
BEGIN SELECT RAISE(ABORT, 'reel_events is append-only'); END;
