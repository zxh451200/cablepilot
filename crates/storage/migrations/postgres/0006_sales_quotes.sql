-- 销售报价与销售订单审批状态（规格 3.5、23.3、23.10）。
-- 与 migrations/sqlite/0006_sales_quotes.sql 保持同一套逻辑结构；数量/金额用 NUMERIC 精确存储。

ALTER TABLE sales_orders
    ADD COLUMN approval_status VARCHAR(24) NOT NULL DEFAULT 'not_required'
        CHECK (approval_status IN ('not_required','pending','approved','rejected'));

CREATE TABLE sales_quotes (
    id              UUID PRIMARY KEY,
    tenant_id       UUID NOT NULL REFERENCES tenants(id),
    organization_id UUID NOT NULL REFERENCES organizations(id),
    document_no     VARCHAR(64) NOT NULL,
    customer_id     UUID NOT NULL REFERENCES business_partners(id),
    warehouse_id    UUID NOT NULL REFERENCES warehouses(id),
    document_date   TEXT NOT NULL,
    valid_until     TEXT NULL,
    status          VARCHAR(20) NOT NULL DEFAULT 'draft'
        CHECK (status IN ('draft','pending_approval','approved','sent','accepted','rejected','expired')),
    note            TEXT NULL,
    version         BIGINT NOT NULL DEFAULT 1,
    created_at      TIMESTAMPTZ NOT NULL,
    updated_at      TIMESTAMPTZ NOT NULL,
    UNIQUE (tenant_id, document_no)
);
CREATE INDEX idx_sq_status ON sales_quotes (tenant_id, status);

CREATE TABLE sales_quote_lines (
    id                 UUID PRIMARY KEY,
    tenant_id          UUID NOT NULL REFERENCES tenants(id),
    sales_quote_id     UUID NOT NULL REFERENCES sales_quotes(id),
    line_no            INTEGER NOT NULL,
    sku_id             UUID NOT NULL REFERENCES product_skus(id),
    sku_code_snapshot  VARCHAR(100) NOT NULL,
    name_snapshot      TEXT NOT NULL,
    base_unit_code     VARCHAR(24) NOT NULL,
    quoted_qty         NUMERIC(24,6) NOT NULL CHECK (quoted_qty > 0),
    unit_price         NUMERIC(24,6) NOT NULL DEFAULT 0 CHECK (unit_price >= 0),
    UNIQUE (tenant_id, sales_quote_id, line_no)
);
