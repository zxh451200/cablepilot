-- 订单预留归属与销售订单预留状态（规格 23.4、23.5）。
-- 数量使用 NUMERIC(24,6)，时间字符串原样保存，与领域对象的 RFC3339 文本一致。

CREATE TABLE stock_reservations (
    id                   UUID PRIMARY KEY,
    tenant_id            UUID NOT NULL REFERENCES tenants(id),
    organization_id      UUID NOT NULL REFERENCES organizations(id),
    source_document_id   UUID NOT NULL REFERENCES sales_orders(id),
    source_line_id       UUID NOT NULL REFERENCES sales_order_lines(id),
    sku_id               UUID NOT NULL REFERENCES product_skus(id),
    warehouse_id         UUID NOT NULL REFERENCES warehouses(id),
    reel_id              UUID NULL REFERENCES cable_reels(id),
    reserved_qty         NUMERIC(24,6) NOT NULL CHECK (reserved_qty >= 0),
    fulfilled_qty        NUMERIC(24,6) NOT NULL DEFAULT 0 CHECK (fulfilled_qty >= 0),
    released_qty         NUMERIC(24,6) NOT NULL DEFAULT 0 CHECK (released_qty >= 0),
    status               VARCHAR(16) NOT NULL DEFAULT 'active'
        CHECK (status IN ('active','fulfilled','released')),
    version              BIGINT NOT NULL DEFAULT 1 CHECK (version >= 1),
    allocation_rule      TEXT NOT NULL,
    algorithm_version    TEXT NOT NULL,
    expires_at           TEXT NULL,
    created_at           TEXT NOT NULL,
    released_at          TEXT NULL,
    CHECK (fulfilled_qty + released_qty <= reserved_qty),
    CHECK (status != 'fulfilled' OR (fulfilled_qty > 0 AND fulfilled_qty + released_qty = reserved_qty)),
    CHECK (status != 'released' OR (released_qty > 0 AND fulfilled_qty + released_qty = reserved_qty))
);
CREATE INDEX idx_stock_reservations_tenant ON stock_reservations (tenant_id);
CREATE INDEX idx_stock_reservations_order ON stock_reservations (tenant_id, source_document_id);
CREATE INDEX idx_stock_reservations_line ON stock_reservations (tenant_id, source_line_id);
CREATE INDEX idx_stock_reservations_reel ON stock_reservations (tenant_id, reel_id);

ALTER TABLE reel_events
    ADD COLUMN reservation_id UUID NULL REFERENCES stock_reservations(id),
    ADD COLUMN reservation_delta_m NUMERIC(24,6) NOT NULL DEFAULT 0;
CREATE INDEX idx_reel_events_reservation ON reel_events (tenant_id, reservation_id);

ALTER TABLE sales_orders DROP CONSTRAINT sales_orders_status_check;
ALTER TABLE sales_orders ADD CONSTRAINT sales_orders_status_check
    CHECK (status IN ('draft','confirmed','partially_allocated','allocated','partially_delivered','delivered','closed','cancelled'));
