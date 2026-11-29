-- 真实销售交付明细与销售退货闭环；与 SQLite 0011 保持同一业务契约。
-- 旧累计交付只写兼容审计，不生成无法证明原盘号/成本的交付明细。

CREATE TABLE sales_deliveries (
    id               UUID PRIMARY KEY,
    tenant_id        UUID NOT NULL REFERENCES tenants(id),
    organization_id  UUID NOT NULL REFERENCES organizations(id),
    sales_order_id   UUID NOT NULL REFERENCES sales_orders(id),
    document_no      TEXT NOT NULL,
    customer_id      UUID NOT NULL REFERENCES business_partners(id),
    warehouse_id     UUID NOT NULL REFERENCES warehouses(id),
    delivered_at     TIMESTAMPTZ NOT NULL,
    idempotency_key  VARCHAR(200) NOT NULL,
    UNIQUE (tenant_id, document_no),
    UNIQUE (tenant_id, idempotency_key)
);
CREATE INDEX idx_sales_deliveries_order ON sales_deliveries (tenant_id, sales_order_id);

CREATE TABLE sales_delivery_lines (
    id                       UUID PRIMARY KEY,
    tenant_id                UUID NOT NULL REFERENCES tenants(id),
    delivery_id              UUID NOT NULL REFERENCES sales_deliveries(id),
    sales_order_id           UUID NOT NULL REFERENCES sales_orders(id),
    sales_order_line_id      UUID NOT NULL REFERENCES sales_order_lines(id),
    line_no                  INTEGER NOT NULL,
    sku_id                   UUID NOT NULL REFERENCES product_skus(id),
    warehouse_id             UUID NOT NULL REFERENCES warehouses(id),
    reel_id                  UUID NULL REFERENCES cable_reels(id),
    lot_code                 VARCHAR(100) NULL,
    delivered_qty            NUMERIC(24,6) NOT NULL CHECK (delivered_qty > 0),
    loss_qty                 NUMERIC(24,6) NOT NULL DEFAULT 0 CHECK (loss_qty >= 0),
    unit_cost                NUMERIC(24,6) NOT NULL DEFAULT 0 CHECK (unit_cost >= 0),
    cost_amount              NUMERIC(24,6) NOT NULL DEFAULT 0 CHECK (cost_amount >= 0),
    unit_price               NUMERIC(24,6) NOT NULL DEFAULT 0 CHECK (unit_price >= 0),
    sales_amount             NUMERIC(24,6) NOT NULL DEFAULT 0 CHECK (sales_amount >= 0),
    quality_status           VARCHAR(20) NOT NULL
        CHECK (quality_status IN ('pending','released','quarantined','rejected')),
    source_ledger_line_no    INTEGER NOT NULL,
    receivable_document_id   UUID NULL REFERENCES finance_documents(id),
    returned_qty             NUMERIC(24,6) NOT NULL DEFAULT 0 CHECK (returned_qty >= 0),
    returned_cost            NUMERIC(24,6) NOT NULL DEFAULT 0 CHECK (returned_cost >= 0),
    returned_credit          NUMERIC(24,6) NOT NULL DEFAULT 0 CHECK (returned_credit >= 0),
    UNIQUE (tenant_id, delivery_id, line_no),
    CHECK (returned_qty <= delivered_qty),
    CHECK (returned_cost <= cost_amount),
    CHECK (returned_credit <= sales_amount)
);
CREATE INDEX idx_sales_delivery_lines_source ON sales_delivery_lines (tenant_id, sales_order_line_id);
CREATE INDEX idx_sales_delivery_lines_reel ON sales_delivery_lines (tenant_id, reel_id);

CREATE TABLE legacy_sales_delivery_audit (
    id                    UUID PRIMARY KEY,
    tenant_id             UUID NOT NULL REFERENCES tenants(id),
    sales_order_id        UUID NOT NULL REFERENCES sales_orders(id),
    sales_order_line_id   UUID NOT NULL REFERENCES sales_order_lines(id),
    delivered_qty         NUMERIC(24,6) NOT NULL CHECK (delivered_qty > 0),
    reason                TEXT NOT NULL,
    migrated_at           TIMESTAMPTZ NOT NULL,
    UNIQUE (tenant_id, sales_order_line_id)
);
INSERT INTO legacy_sales_delivery_audit (
    id, tenant_id, sales_order_id, sales_order_line_id, delivered_qty, reason, migrated_at
)
SELECT l.id, l.tenant_id, l.sales_order_id, l.id, l.delivered_qty,
       'pre_0011_delivery_detail_unavailable', CURRENT_TIMESTAMP
FROM sales_order_lines l
WHERE l.delivered_qty > 0;

CREATE TABLE sales_returns (
    id              UUID PRIMARY KEY,
    tenant_id       UUID NOT NULL REFERENCES tenants(id),
    organization_id UUID NOT NULL REFERENCES organizations(id),
    document_no     TEXT NOT NULL,
    customer_id     UUID NOT NULL REFERENCES business_partners(id),
    warehouse_id    UUID NOT NULL REFERENCES warehouses(id),
    document_date   TEXT NOT NULL,
    status          TEXT NOT NULL DEFAULT 'draft'
        CHECK (status IN ('draft','approved','posted','released','restocked','rejected','scrapped','returned_to_customer','cancelled')),
    note            TEXT NULL,
    version         BIGINT NOT NULL DEFAULT 1 CHECK (version >= 1),
    posted_at       TIMESTAMPTZ NULL,
    rejected_at     TIMESTAMPTZ NULL,
    cancelled_at    TIMESTAMPTZ NULL,
    created_at      TIMESTAMPTZ NOT NULL,
    updated_at      TIMESTAMPTZ NOT NULL,
    UNIQUE (tenant_id, document_no)
);
CREATE INDEX idx_sales_returns_status ON sales_returns (tenant_id, status);

CREATE TABLE sales_return_lines (
    id                       UUID PRIMARY KEY,
    tenant_id                UUID NOT NULL REFERENCES tenants(id),
    sales_return_id          UUID NOT NULL REFERENCES sales_returns(id),
    line_no                  INTEGER NOT NULL,
    delivery_line_id         UUID NOT NULL REFERENCES sales_delivery_lines(id),
    sales_order_id           UUID NOT NULL REFERENCES sales_orders(id),
    sales_order_line_id      UUID NOT NULL REFERENCES sales_order_lines(id),
    sku_id                   UUID NOT NULL REFERENCES product_skus(id),
    warehouse_id             UUID NOT NULL REFERENCES warehouses(id),
    reel_id                  UUID NULL REFERENCES cable_reels(id),
    return_qty               NUMERIC(24,6) NOT NULL CHECK (return_qty > 0),
    original_unit_cost       NUMERIC(24,6) NOT NULL DEFAULT 0 CHECK (original_unit_cost >= 0),
    cost_amount              NUMERIC(24,6) NOT NULL DEFAULT 0 CHECK (cost_amount >= 0),
    original_unit_price      NUMERIC(24,6) NOT NULL DEFAULT 0 CHECK (original_unit_price >= 0),
    credit_amount            NUMERIC(24,6) NOT NULL DEFAULT 0 CHECK (credit_amount >= 0),
    reason                   TEXT NOT NULL,
    returned_reel_id         UUID NULL REFERENCES cable_reels(id),
    ledger_entry_id          UUID NULL REFERENCES stock_ledger(id),
    UNIQUE (tenant_id, sales_return_id, line_no),
    UNIQUE (tenant_id, sales_return_id, delivery_line_id)
);
CREATE INDEX idx_sales_return_lines_delivery ON sales_return_lines (tenant_id, delivery_line_id);

CREATE TABLE sales_return_credits (
    id                       UUID PRIMARY KEY,
    tenant_id                UUID NOT NULL REFERENCES tenants(id),
    organization_id          UUID NOT NULL REFERENCES organizations(id),
    sales_return_id          UUID NOT NULL REFERENCES sales_returns(id),
    sales_return_line_id     UUID NOT NULL REFERENCES sales_return_lines(id),
    original_receivable_id   UUID NOT NULL REFERENCES finance_documents(id),
    customer_id              UUID NOT NULL REFERENCES business_partners(id),
    document_no              TEXT NOT NULL,
    amount                   NUMERIC(24,6) NOT NULL CHECK (amount > 0),
    original_unit_price      NUMERIC(24,6) NOT NULL DEFAULT 0 CHECK (original_unit_price >= 0),
    status                   TEXT NOT NULL DEFAULT 'issued' CHECK (status = 'issued'),
    created_at               TIMESTAMPTZ NOT NULL,
    UNIQUE (tenant_id, document_no),
    UNIQUE (sales_return_line_id)
);
CREATE INDEX idx_sales_return_credits_receivable ON sales_return_credits (tenant_id, original_receivable_id);

CREATE FUNCTION sales_return_credits_append_only() RETURNS trigger AS $$
BEGIN
    RAISE EXCEPTION 'sales return credits are append-only';
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER sales_return_credits_no_update_delete
    BEFORE UPDATE OR DELETE ON sales_return_credits
    FOR EACH ROW EXECUTE FUNCTION sales_return_credits_append_only();
