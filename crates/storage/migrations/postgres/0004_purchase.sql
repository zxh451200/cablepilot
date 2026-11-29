-- 采购订单、收货单、单据编号序列、财务往来单据（规格 3.6、22.6、23.1、23.2、3.12）。
-- 与 migrations/sqlite/0004_purchase.sql 保持同一套逻辑结构；金额用 NUMERIC 精确存储。

-- 单据编号序列：按 类型 + 期间 发号（规格 22.6）。
CREATE TABLE document_sequences (
    tenant_id    UUID NOT NULL,
    document_type TEXT NOT NULL,
    period_key   TEXT NOT NULL,
    prefix       TEXT NOT NULL DEFAULT '',
    next_number  BIGINT NOT NULL DEFAULT 1 CHECK (next_number > 0),
    PRIMARY KEY (tenant_id, document_type, period_key)
);

-- 采购订单头。
CREATE TABLE purchase_orders (
    id              UUID PRIMARY KEY,
    tenant_id       UUID NOT NULL REFERENCES tenants(id),
    organization_id UUID NOT NULL REFERENCES organizations(id),
    document_no     TEXT NOT NULL,
    supplier_id     UUID NOT NULL REFERENCES business_partners(id),
    warehouse_id    UUID NOT NULL REFERENCES warehouses(id),
    document_date   TEXT NOT NULL,
    status          TEXT NOT NULL DEFAULT 'draft'
        CHECK (status IN ('draft','confirmed','partially_received','completed','closed','cancelled')),
    note            TEXT NULL,
    version         BIGINT NOT NULL DEFAULT 1,
    created_at      TEXT NOT NULL,
    updated_at      TEXT NOT NULL,
    UNIQUE (tenant_id, document_no)
);
CREATE INDEX idx_po_status ON purchase_orders (tenant_id, status);

-- 采购订单行（首版面向盘号管理商品：盘数 × 每盘预计长度 × 每盘成本）。
CREATE TABLE purchase_order_lines (
    id                  UUID PRIMARY KEY,
    tenant_id           UUID NOT NULL REFERENCES tenants(id),
    purchase_order_id   UUID NOT NULL REFERENCES purchase_orders(id),
    line_no             INTEGER NOT NULL,
    sku_id              UUID NOT NULL REFERENCES product_skus(id),
    sku_code_snapshot   TEXT NOT NULL,
    name_snapshot       TEXT NOT NULL,
    base_unit_code      TEXT NOT NULL,
    reel_count          INTEGER NOT NULL CHECK (reel_count > 0),
    expected_length_m NUMERIC(24,6) NOT NULL CHECK (expected_length_m > 0),
    unit_cost           NUMERIC(20,6) NOT NULL DEFAULT 0 CHECK (unit_cost >= 0),
    received_reels      INTEGER NOT NULL DEFAULT 0 CHECK (received_reels >= 0),
    UNIQUE (tenant_id, purchase_order_id, line_no)
);

-- 收货单头。允许不关联采购订单直接收货（兼容先收货后补单的现货场景）。
CREATE TABLE goods_receipts (
    id              UUID PRIMARY KEY,
    tenant_id       UUID NOT NULL REFERENCES tenants(id),
    organization_id UUID NOT NULL REFERENCES organizations(id),
    document_no     TEXT NOT NULL,
    purchase_order_id UUID NULL REFERENCES purchase_orders(id),
    supplier_id     UUID NULL REFERENCES business_partners(id),
    warehouse_id    UUID NOT NULL REFERENCES warehouses(id),
    status          TEXT NOT NULL DEFAULT 'draft' CHECK (status IN ('draft','posted')),
    note            TEXT NULL,
    version         BIGINT NOT NULL DEFAULT 1,
    created_at      TEXT NOT NULL,
    posted_at       TEXT NULL,
    UNIQUE (tenant_id, document_no)
);

-- 收货行：一行 = 一盘（盘号管理商品）。
CREATE TABLE goods_receipt_lines (
    id                      UUID PRIMARY KEY,
    tenant_id               UUID NOT NULL REFERENCES tenants(id),
    goods_receipt_id        UUID NOT NULL REFERENCES goods_receipts(id),
    line_no                 INTEGER NOT NULL,
    purchase_order_line_id  UUID NULL REFERENCES purchase_order_lines(id),
    sku_id                  UUID NOT NULL REFERENCES product_skus(id),
    reel_code               TEXT NOT NULL,
    lot_code                TEXT NULL,
    received_length_m       NUMERIC(24,6) NOT NULL CHECK (received_length_m > 0),
    cost_value              NUMERIC(20,6) NOT NULL DEFAULT 0 CHECK (cost_value >= 0),
    quality_status          TEXT NOT NULL CHECK (quality_status IN ('pending','released','quarantined','rejected')),
    UNIQUE (tenant_id, goods_receipt_id, reel_code)
);

-- 财务往来单据：应收（receivable）/ 应付（payable）（规格 3.12、22.7）。
CREATE TABLE finance_documents (
    id              UUID PRIMARY KEY,
    tenant_id       UUID NOT NULL REFERENCES tenants(id),
    organization_id UUID NOT NULL REFERENCES organizations(id),
    document_no     TEXT NOT NULL,
    direction       TEXT NOT NULL CHECK (direction IN ('receivable','payable')),
    partner_id      UUID NULL REFERENCES business_partners(id),
    source_document_type TEXT NOT NULL,
    source_document_id   UUID NOT NULL,
    amount          NUMERIC(20,6) NOT NULL CHECK (amount > 0),
    settled_amount  NUMERIC(20,6) NOT NULL DEFAULT 0 CHECK (settled_amount >= 0),
    status          TEXT NOT NULL DEFAULT 'open' CHECK (status IN ('open','partially_settled','settled','void')),
    due_date        TEXT NULL,
    version         BIGINT NOT NULL DEFAULT 1,
    created_at      TEXT NOT NULL,
    CHECK (settled_amount <= amount)
);
CREATE INDEX idx_finance_partner ON finance_documents (tenant_id, direction, partner_id, status);

-- 收付款流水（规格 3.12）。
CREATE TABLE finance_payments (
    id                  UUID PRIMARY KEY,
    tenant_id           UUID NOT NULL REFERENCES tenants(id),
    organization_id     UUID NOT NULL REFERENCES organizations(id),
    finance_document_id UUID NOT NULL REFERENCES finance_documents(id),
    direction           VARCHAR(20) NOT NULL CHECK (direction IN ('receivable','payable')),
    partner_id          UUID NULL REFERENCES business_partners(id),
    amount              NUMERIC(20,6) NOT NULL CHECK (amount > 0),
    method              VARCHAR(40) NOT NULL,
    note                TEXT NULL,
    paid_at             TIMESTAMPTZ NOT NULL,
    correlation_id      UUID NOT NULL
);
CREATE INDEX idx_payments_document ON finance_payments (tenant_id, finance_document_id, paid_at);
