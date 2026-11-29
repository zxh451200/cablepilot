-- 销售订单与交付（规格 3.7、23.4、23.5）。
-- 与 migrations/sqlite/0005_sales.sql 保持同一套逻辑结构；金额用 NUMERIC 精确存储。


CREATE TABLE sales_orders (
    id              UUID PRIMARY KEY,
    tenant_id       UUID NOT NULL REFERENCES tenants(id),
    organization_id UUID NOT NULL REFERENCES organizations(id),
    document_no     TEXT NOT NULL,
    customer_id     UUID NOT NULL REFERENCES business_partners(id),
    warehouse_id    UUID NOT NULL REFERENCES warehouses(id),
    document_date   TEXT NOT NULL,
    status          TEXT NOT NULL DEFAULT 'draft'
        CHECK (status IN ('draft','confirmed','partially_delivered','delivered','closed','cancelled')),
    note            TEXT NULL,
    version         BIGINT NOT NULL DEFAULT 1,
    created_at      TEXT NOT NULL,
    updated_at      TEXT NOT NULL,
    UNIQUE (tenant_id, document_no)
);
CREATE INDEX idx_so_status ON sales_orders (tenant_id, status);

-- 销售订单行：ordered_qty 为基本单位数量（盘号商品=米，其他=件）。
CREATE TABLE sales_order_lines (
    id               UUID PRIMARY KEY,
    tenant_id        UUID NOT NULL REFERENCES tenants(id),
    sales_order_id   UUID NOT NULL REFERENCES sales_orders(id),
    line_no          INTEGER NOT NULL,
    sku_id           UUID NOT NULL REFERENCES product_skus(id),
    sku_code_snapshot TEXT NOT NULL,
    name_snapshot    TEXT NOT NULL,
    base_unit_code   TEXT NOT NULL,
    ordered_qty   NUMERIC NOT NULL CHECK (ordered_qty > 0),
    unit_price    NUMERIC NOT NULL DEFAULT 0 CHECK (unit_price >= 0),
    delivered_qty NUMERIC NOT NULL DEFAULT 0 CHECK (delivered_qty >= 0),
    UNIQUE (tenant_id, sales_order_id, line_no)
);

-- 盘号事件来源补一个类型值即可（TEXT 无 CHECK），无需结构变化。
