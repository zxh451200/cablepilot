-- 销售报价与销售订单审批状态（规格 3.5、23.3、23.10）。
-- 金额/数量继续使用 *_e6 整数存储。

ALTER TABLE sales_orders
    ADD COLUMN approval_status TEXT NOT NULL DEFAULT 'not_required'
        CHECK (approval_status IN ('not_required','pending','approved','rejected'));

CREATE TABLE sales_quotes (
    id              BLOB PRIMARY KEY,
    tenant_id       BLOB NOT NULL REFERENCES tenants(id),
    organization_id BLOB NOT NULL REFERENCES organizations(id),
    document_no     TEXT NOT NULL,
    customer_id     BLOB NOT NULL REFERENCES business_partners(id),
    warehouse_id    BLOB NOT NULL REFERENCES warehouses(id),
    document_date   TEXT NOT NULL,
    valid_until     TEXT NULL,
    status          TEXT NOT NULL DEFAULT 'draft'
        CHECK (status IN ('draft','pending_approval','approved','sent','accepted','rejected','expired')),
    note            TEXT NULL,
    version         INTEGER NOT NULL DEFAULT 1,
    created_at      TEXT NOT NULL,
    updated_at      TEXT NOT NULL,
    UNIQUE (tenant_id, document_no)
);
CREATE INDEX idx_sq_status ON sales_quotes (tenant_id, status);

CREATE TABLE sales_quote_lines (
    id                 BLOB PRIMARY KEY,
    tenant_id          BLOB NOT NULL REFERENCES tenants(id),
    sales_quote_id     BLOB NOT NULL REFERENCES sales_quotes(id),
    line_no            INTEGER NOT NULL,
    sku_id             BLOB NOT NULL REFERENCES product_skus(id),
    sku_code_snapshot  TEXT NOT NULL,
    name_snapshot      TEXT NOT NULL,
    base_unit_code     TEXT NOT NULL,
    quoted_qty_e6      INTEGER NOT NULL CHECK (quoted_qty_e6 > 0),
    unit_price_e6      INTEGER NOT NULL DEFAULT 0 CHECK (unit_price_e6 >= 0),
    UNIQUE (tenant_id, sales_quote_id, line_no)
);
