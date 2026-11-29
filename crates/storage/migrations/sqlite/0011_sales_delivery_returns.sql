-- 真实销售交付明细与销售退货闭环。
-- 旧版本只有 order_line.delivered_qty，无法可靠还原每次交付的盘号、成本和来源行；
-- 因此只写兼容审计，绝不伪造 delivery/reel。新交付从本迁移起具备完整可退货快照。

CREATE TABLE sales_deliveries (
    id               BLOB PRIMARY KEY,
    tenant_id        BLOB NOT NULL REFERENCES tenants(id),
    organization_id  BLOB NOT NULL REFERENCES organizations(id),
    sales_order_id   BLOB NOT NULL REFERENCES sales_orders(id),
    document_no      TEXT NOT NULL,
    customer_id      BLOB NOT NULL REFERENCES business_partners(id),
    warehouse_id     BLOB NOT NULL REFERENCES warehouses(id),
    delivered_at     TEXT NOT NULL,
    idempotency_key  TEXT NOT NULL,
    UNIQUE (tenant_id, document_no),
    UNIQUE (tenant_id, idempotency_key)
);
CREATE INDEX idx_sales_deliveries_order ON sales_deliveries (tenant_id, sales_order_id);

CREATE TABLE sales_delivery_lines (
    id                       BLOB PRIMARY KEY,
    tenant_id                BLOB NOT NULL REFERENCES tenants(id),
    delivery_id              BLOB NOT NULL REFERENCES sales_deliveries(id),
    sales_order_id           BLOB NOT NULL REFERENCES sales_orders(id),
    sales_order_line_id      BLOB NOT NULL REFERENCES sales_order_lines(id),
    line_no                  INTEGER NOT NULL,
    sku_id                   BLOB NOT NULL REFERENCES product_skus(id),
    warehouse_id             BLOB NOT NULL REFERENCES warehouses(id),
    reel_id                  BLOB NULL REFERENCES cable_reels(id),
    lot_code                 TEXT NULL,
    delivered_qty_e6         INTEGER NOT NULL CHECK (delivered_qty_e6 > 0),
    loss_qty_e6              INTEGER NOT NULL DEFAULT 0 CHECK (loss_qty_e6 >= 0),
    unit_cost_e6             INTEGER NOT NULL DEFAULT 0 CHECK (unit_cost_e6 >= 0),
    cost_amount_e6           INTEGER NOT NULL DEFAULT 0 CHECK (cost_amount_e6 >= 0),
    unit_price_e6            INTEGER NOT NULL DEFAULT 0 CHECK (unit_price_e6 >= 0),
    sales_amount_e6          INTEGER NOT NULL DEFAULT 0 CHECK (sales_amount_e6 >= 0),
    quality_status           TEXT NOT NULL
        CHECK (quality_status IN ('pending','released','quarantined','rejected')),
    source_ledger_line_no    INTEGER NOT NULL,
    receivable_document_id   BLOB NULL REFERENCES finance_documents(id),
    returned_qty_e6          INTEGER NOT NULL DEFAULT 0 CHECK (returned_qty_e6 >= 0),
    returned_cost_e6         INTEGER NOT NULL DEFAULT 0 CHECK (returned_cost_e6 >= 0),
    returned_credit_e6       INTEGER NOT NULL DEFAULT 0 CHECK (returned_credit_e6 >= 0),
    UNIQUE (tenant_id, delivery_id, line_no),
    CHECK (returned_qty_e6 <= delivered_qty_e6),
    CHECK (returned_cost_e6 <= cost_amount_e6),
    CHECK (returned_credit_e6 <= sales_amount_e6)
);
CREATE INDEX idx_sales_delivery_lines_source ON sales_delivery_lines (tenant_id, sales_order_line_id);
CREATE INDEX idx_sales_delivery_lines_reel ON sales_delivery_lines (tenant_id, reel_id);

CREATE TABLE legacy_sales_delivery_audit (
    id                    BLOB PRIMARY KEY,
    tenant_id             BLOB NOT NULL REFERENCES tenants(id),
    sales_order_id        BLOB NOT NULL REFERENCES sales_orders(id),
    sales_order_line_id   BLOB NOT NULL REFERENCES sales_order_lines(id),
    delivered_qty_e6      INTEGER NOT NULL CHECK (delivered_qty_e6 > 0),
    reason                TEXT NOT NULL,
    migrated_at           TEXT NOT NULL,
    UNIQUE (tenant_id, sales_order_line_id)
);
INSERT INTO legacy_sales_delivery_audit (
    id, tenant_id, sales_order_id, sales_order_line_id, delivered_qty_e6, reason, migrated_at
)
SELECT l.id, l.tenant_id, l.sales_order_id, l.id, l.delivered_qty_e6,
       'pre_0011_delivery_detail_unavailable', CURRENT_TIMESTAMP
FROM sales_order_lines l
WHERE l.delivered_qty_e6 > 0;

CREATE TABLE sales_returns (
    id              BLOB PRIMARY KEY,
    tenant_id       BLOB NOT NULL REFERENCES tenants(id),
    organization_id BLOB NOT NULL REFERENCES organizations(id),
    document_no     TEXT NOT NULL,
    customer_id     BLOB NOT NULL REFERENCES business_partners(id),
    warehouse_id    BLOB NOT NULL REFERENCES warehouses(id),
    document_date   TEXT NOT NULL,
    status          TEXT NOT NULL DEFAULT 'draft'
        CHECK (status IN ('draft','approved','posted','released','restocked','rejected','scrapped','returned_to_customer','cancelled')),
    note            TEXT NULL,
    version         INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1),
    posted_at       TEXT NULL,
    rejected_at     TEXT NULL,
    cancelled_at    TEXT NULL,
    created_at      TEXT NOT NULL,
    updated_at      TEXT NOT NULL,
    UNIQUE (tenant_id, document_no)
);
CREATE INDEX idx_sales_returns_status ON sales_returns (tenant_id, status);

CREATE TABLE sales_return_lines (
    id                       BLOB PRIMARY KEY,
    tenant_id                BLOB NOT NULL REFERENCES tenants(id),
    sales_return_id          BLOB NOT NULL REFERENCES sales_returns(id),
    line_no                  INTEGER NOT NULL,
    delivery_line_id         BLOB NOT NULL REFERENCES sales_delivery_lines(id),
    sales_order_id           BLOB NOT NULL REFERENCES sales_orders(id),
    sales_order_line_id      BLOB NOT NULL REFERENCES sales_order_lines(id),
    sku_id                   BLOB NOT NULL REFERENCES product_skus(id),
    warehouse_id             BLOB NOT NULL REFERENCES warehouses(id),
    reel_id                  BLOB NULL REFERENCES cable_reels(id),
    return_qty_e6            INTEGER NOT NULL CHECK (return_qty_e6 > 0),
    original_unit_cost_e6    INTEGER NOT NULL DEFAULT 0 CHECK (original_unit_cost_e6 >= 0),
    cost_amount_e6           INTEGER NOT NULL DEFAULT 0 CHECK (cost_amount_e6 >= 0),
    original_unit_price_e6   INTEGER NOT NULL DEFAULT 0 CHECK (original_unit_price_e6 >= 0),
    credit_amount_e6         INTEGER NOT NULL DEFAULT 0 CHECK (credit_amount_e6 >= 0),
    reason                   TEXT NOT NULL,
    returned_reel_id         BLOB NULL REFERENCES cable_reels(id),
    ledger_entry_id          BLOB NULL REFERENCES stock_ledger(id),
    UNIQUE (tenant_id, sales_return_id, line_no),
    UNIQUE (tenant_id, sales_return_id, delivery_line_id)
);
CREATE INDEX idx_sales_return_lines_delivery ON sales_return_lines (tenant_id, delivery_line_id);

-- 专用 AR 贷项，不把贷项伪装成应收/应付，也不修改原应收已结算金额。
CREATE TABLE sales_return_credits (
    id                       BLOB PRIMARY KEY,
    tenant_id                BLOB NOT NULL REFERENCES tenants(id),
    organization_id          BLOB NOT NULL REFERENCES organizations(id),
    sales_return_id          BLOB NOT NULL REFERENCES sales_returns(id),
    sales_return_line_id     BLOB NOT NULL REFERENCES sales_return_lines(id),
    original_receivable_id   BLOB NOT NULL REFERENCES finance_documents(id),
    customer_id              BLOB NOT NULL REFERENCES business_partners(id),
    document_no              TEXT NOT NULL,
    amount_e6                INTEGER NOT NULL CHECK (amount_e6 > 0),
    original_unit_price_e6   INTEGER NOT NULL DEFAULT 0 CHECK (original_unit_price_e6 >= 0),
    status                   TEXT NOT NULL DEFAULT 'issued' CHECK (status = 'issued'),
    created_at               TEXT NOT NULL,
    UNIQUE (tenant_id, document_no),
    UNIQUE (sales_return_line_id)
);
CREATE INDEX idx_sales_return_credits_receivable ON sales_return_credits (tenant_id, original_receivable_id);

CREATE TRIGGER sales_return_credits_no_update BEFORE UPDATE ON sales_return_credits
BEGIN SELECT RAISE(ABORT, 'sales return credits are append-only'); END;
CREATE TRIGGER sales_return_credits_no_delete BEFORE DELETE ON sales_return_credits
BEGIN SELECT RAISE(ABORT, 'sales return credits are append-only'); END;
