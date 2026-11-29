-- 订单预留归属与销售订单预留状态（规格 23.4、23.5）。
-- 数量沿用 *_e6 六位整数；时间字符串原样保存，避免改变领域对象的 RFC3339 文本。

CREATE TABLE stock_reservations (
    id                   BLOB PRIMARY KEY,
    tenant_id            BLOB NOT NULL REFERENCES tenants(id),
    organization_id      BLOB NOT NULL REFERENCES organizations(id),
    source_document_id   BLOB NOT NULL REFERENCES sales_orders(id),
    source_line_id       BLOB NOT NULL REFERENCES sales_order_lines(id),
    sku_id               BLOB NOT NULL REFERENCES product_skus(id),
    warehouse_id         BLOB NOT NULL REFERENCES warehouses(id),
    reel_id              BLOB NULL REFERENCES cable_reels(id),
    reserved_qty_e6      INTEGER NOT NULL CHECK (reserved_qty_e6 >= 0),
    fulfilled_qty_e6     INTEGER NOT NULL DEFAULT 0 CHECK (fulfilled_qty_e6 >= 0),
    released_qty_e6      INTEGER NOT NULL DEFAULT 0 CHECK (released_qty_e6 >= 0),
    status               TEXT NOT NULL DEFAULT 'active'
        CHECK (status IN ('active','fulfilled','released')),
    version              INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1),
    allocation_rule      TEXT NOT NULL,
    algorithm_version    TEXT NOT NULL,
    expires_at           TEXT NULL,
    created_at           TEXT NOT NULL,
    released_at          TEXT NULL,
    CHECK (fulfilled_qty_e6 + released_qty_e6 <= reserved_qty_e6),
    CHECK (status != 'fulfilled' OR (fulfilled_qty_e6 > 0 AND fulfilled_qty_e6 + released_qty_e6 = reserved_qty_e6)),
    CHECK (status != 'released' OR (released_qty_e6 > 0 AND fulfilled_qty_e6 + released_qty_e6 = reserved_qty_e6))
);
CREATE INDEX idx_stock_reservations_tenant ON stock_reservations (tenant_id);
CREATE INDEX idx_stock_reservations_order ON stock_reservations (tenant_id, source_document_id);
CREATE INDEX idx_stock_reservations_line ON stock_reservations (tenant_id, source_line_id);
CREATE INDEX idx_stock_reservations_reel ON stock_reservations (tenant_id, reel_id);

-- SqliteDatabase 在迁移事务前于专用连接关闭外键，迁移后统一检查完整性。
-- 先建临时表再换回原名，避免重命名旧父表时把 sales_order_lines /
-- stock_reservations 的引用一起改到临时表；业务连接始终启用外键。
PRAGMA defer_foreign_keys = ON;

CREATE TABLE sales_orders_0008_new (
    id              BLOB PRIMARY KEY,
    tenant_id       BLOB NOT NULL REFERENCES tenants(id),
    organization_id BLOB NOT NULL REFERENCES organizations(id),
    document_no     TEXT NOT NULL,
    customer_id     BLOB NOT NULL REFERENCES business_partners(id),
    warehouse_id    BLOB NOT NULL REFERENCES warehouses(id),
    document_date   TEXT NOT NULL,
    status          TEXT NOT NULL DEFAULT 'draft'
        CHECK (status IN ('draft','confirmed','partially_allocated','allocated','partially_delivered','delivered','closed','cancelled')),
    approval_status TEXT NOT NULL DEFAULT 'not_required'
        CHECK (approval_status IN ('not_required','pending','approved','rejected')),
    note            TEXT NULL,
    version         INTEGER NOT NULL DEFAULT 1,
    created_at      TEXT NOT NULL,
    updated_at      TEXT NOT NULL,
    UNIQUE (tenant_id, document_no)
);
INSERT INTO sales_orders_0008_new (
    id, tenant_id, organization_id, document_no, customer_id, warehouse_id,
    document_date, status, approval_status, note, version, created_at, updated_at
)
SELECT id, tenant_id, organization_id, document_no, customer_id, warehouse_id,
       document_date, status, approval_status, note, version, created_at, updated_at
FROM sales_orders;
DROP TABLE sales_orders;
ALTER TABLE sales_orders_0008_new RENAME TO sales_orders;
CREATE INDEX idx_so_status ON sales_orders (tenant_id, status);

-- 重建事件表以加入预留归属。旧事件的新列为 NULL / 0，其余内容保持不变。
CREATE TABLE reel_events_0008_new (
    id                   BLOB PRIMARY KEY,
    tenant_id            BLOB NOT NULL REFERENCES tenants(id),
    reel_id              BLOB NOT NULL REFERENCES cable_reels(id),
    event_type           TEXT NOT NULL,
    source_document_type TEXT NOT NULL,
    source_document_id   BLOB NOT NULL,
    length_delta_e6      INTEGER NOT NULL,
    loss_length_e6       INTEGER NOT NULL DEFAULT 0 CHECK (loss_length_e6 >= 0),
    actor_user_id        BLOB NULL,
    occurred_at          TEXT NOT NULL,
    reservation_id       BLOB NULL REFERENCES stock_reservations(id),
    reservation_delta_e6 INTEGER NOT NULL DEFAULT 0
);
INSERT INTO reel_events_0008_new (
    id, tenant_id, reel_id, event_type, source_document_type, source_document_id,
    length_delta_e6, loss_length_e6, actor_user_id, occurred_at
)
SELECT id, tenant_id, reel_id, event_type, source_document_type, source_document_id,
       length_delta_e6, loss_length_e6, actor_user_id, occurred_at
FROM reel_events;
DROP TABLE reel_events;
ALTER TABLE reel_events_0008_new RENAME TO reel_events;
CREATE INDEX idx_reel_events_history ON reel_events (tenant_id, reel_id, occurred_at, id);
CREATE INDEX idx_reel_events_reservation ON reel_events (tenant_id, reservation_id);
