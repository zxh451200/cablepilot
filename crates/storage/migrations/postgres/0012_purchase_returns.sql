-- 采购退货：草稿 -> 批准 -> 过账；只有草稿可取消。
-- 原收货行累计退货量与累计冲减成本在同一事务更新，部分退货按累计比例分配尾差。

ALTER TABLE goods_receipt_lines
    ADD COLUMN returned_qty NUMERIC(24,6) NOT NULL DEFAULT 0
        CHECK (returned_qty >= 0 AND returned_qty <= received_length_m),
    ADD COLUMN returned_cost NUMERIC(20,6) NOT NULL DEFAULT 0
        CHECK (returned_cost >= 0 AND returned_cost <= cost_value);

CREATE TABLE purchase_returns (
    id              UUID PRIMARY KEY,
    tenant_id       UUID NOT NULL REFERENCES tenants(id),
    organization_id UUID NOT NULL REFERENCES organizations(id),
    document_no     TEXT NOT NULL,
    supplier_id     UUID NULL REFERENCES business_partners(id),
    warehouse_id    UUID NOT NULL REFERENCES warehouses(id),
    document_date   TEXT NOT NULL,
    status          VARCHAR(16) NOT NULL DEFAULT 'draft'
        CHECK (status IN ('draft','approved','posted','cancelled')),
    note            TEXT NULL,
    version         BIGINT NOT NULL DEFAULT 1 CHECK (version >= 1),
    approved_at     TIMESTAMPTZ NULL,
    posted_at       TIMESTAMPTZ NULL,
    cancelled_at    TIMESTAMPTZ NULL,
    created_at      TIMESTAMPTZ NOT NULL,
    updated_at      TIMESTAMPTZ NOT NULL,
    UNIQUE (tenant_id, document_no),
    CHECK (status != 'approved' OR approved_at IS NOT NULL),
    CHECK (status != 'posted' OR (approved_at IS NOT NULL AND posted_at IS NOT NULL)),
    CHECK (status != 'cancelled' OR cancelled_at IS NOT NULL)
);
CREATE INDEX idx_purchase_returns_status ON purchase_returns (tenant_id, status);

CREATE TABLE purchase_return_lines (
    id                      UUID PRIMARY KEY,
    tenant_id               UUID NOT NULL REFERENCES tenants(id),
    purchase_return_id      UUID NOT NULL REFERENCES purchase_returns(id),
    line_no                 INTEGER NOT NULL,
    receipt_line_id         UUID NOT NULL REFERENCES goods_receipt_lines(id),
    sku_id                  UUID NOT NULL REFERENCES product_skus(id),
    warehouse_id            UUID NOT NULL REFERENCES warehouses(id),
    reel_id                 UUID NULL REFERENCES cable_reels(id),
    reel_code_snapshot      VARCHAR(100) NULL,
    lot_code                VARCHAR(100) NULL,
    return_qty              NUMERIC(24,6) NOT NULL CHECK (return_qty > 0),
    unit_cost               NUMERIC(20,6) NOT NULL DEFAULT 0 CHECK (unit_cost >= 0),
    cost_value              NUMERIC(20,6) NOT NULL DEFAULT 0 CHECK (cost_value >= 0),
    quality_status          VARCHAR(20) NOT NULL
        CHECK (quality_status IN ('pending','released','quarantined','rejected')),
    reason                  TEXT NOT NULL CHECK (length(trim(reason)) > 0),
    UNIQUE (tenant_id, purchase_return_id, line_no),
    UNIQUE (tenant_id, purchase_return_id, receipt_line_id),
    CHECK ((reel_id IS NULL AND reel_code_snapshot IS NULL)
        OR (reel_id IS NOT NULL AND reel_code_snapshot IS NOT NULL))
);
CREATE INDEX idx_purchase_return_lines_source
    ON purchase_return_lines (tenant_id, receipt_line_id);

-- 退货形成负应付贷项。既有应收/收货应付仍必须为正且不可超额结算；
-- 负应付不进入收付款核销，避免把贷项误当成可支付单据。
ALTER TABLE finance_documents DROP CONSTRAINT finance_documents_amount_check;
ALTER TABLE finance_documents DROP CONSTRAINT finance_documents_settled_amount_check;
ALTER TABLE finance_documents DROP CONSTRAINT finance_documents_check;
ALTER TABLE finance_documents
    ADD CONSTRAINT finance_documents_amount_check CHECK (amount <> 0),
    ADD CONSTRAINT finance_documents_settled_amount_check CHECK (settled_amount >= 0),
    ADD CONSTRAINT finance_documents_check
        CHECK ((amount > 0 AND settled_amount <= amount)
            OR (amount < 0 AND settled_amount = 0)),
    ADD CONSTRAINT finance_documents_return_credit_check
        CHECK ((source_document_type = 'purchase_return' AND amount < 0)
            OR (source_document_type <> 'purchase_return' AND amount > 0));
CREATE UNIQUE INDEX uq_finance_return_payable
    ON finance_documents (tenant_id, source_document_id)
    WHERE direction = 'payable' AND source_document_type = 'purchase_return';
