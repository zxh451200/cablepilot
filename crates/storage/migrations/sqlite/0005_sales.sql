-- 销售订单与交付（规格 3.7、23.4、23.5）。
-- 金额/数量存 *_e6 整数（乘以 1,000,000）。

CREATE TABLE sales_orders (
    id              BLOB PRIMARY KEY,
    tenant_id       BLOB NOT NULL REFERENCES tenants(id),
    organization_id BLOB NOT NULL REFERENCES organizations(id),
    document_no     TEXT NOT NULL,
    customer_id     BLOB NOT NULL REFERENCES business_partners(id),
    warehouse_id    BLOB NOT NULL REFERENCES warehouses(id),
    document_date   TEXT NOT NULL,
    status          TEXT NOT NULL DEFAULT 'draft'
        CHECK (status IN ('draft','confirmed','partially_delivered','delivered','closed','cancelled')),
    note            TEXT NULL,
    version         INTEGER NOT NULL DEFAULT 1,
    created_at      TEXT NOT NULL,
    updated_at      TEXT NOT NULL,
    UNIQUE (tenant_id, document_no)
);
CREATE INDEX idx_so_status ON sales_orders (tenant_id, status);

-- 销售订单行：ordered_qty 为基本单位数量（盘号商品=米，其他=件）。
CREATE TABLE sales_order_lines (
    id               BLOB PRIMARY KEY,
    tenant_id        BLOB NOT NULL REFERENCES tenants(id),
    sales_order_id   BLOB NOT NULL REFERENCES sales_orders(id),
    line_no          INTEGER NOT NULL,
    sku_id           BLOB NOT NULL REFERENCES product_skus(id),
    sku_code_snapshot TEXT NOT NULL,
    name_snapshot    TEXT NOT NULL,
    base_unit_code   TEXT NOT NULL,
    ordered_qty_e6   INTEGER NOT NULL CHECK (ordered_qty_e6 > 0),
    unit_price_e6    INTEGER NOT NULL DEFAULT 0 CHECK (unit_price_e6 >= 0),
    delivered_qty_e6 INTEGER NOT NULL DEFAULT 0 CHECK (delivered_qty_e6 >= 0),
    UNIQUE (tenant_id, sales_order_id, line_no)
);

-- 盘号事件来源补一个类型值即可（TEXT 无 CHECK），无需结构变化。
