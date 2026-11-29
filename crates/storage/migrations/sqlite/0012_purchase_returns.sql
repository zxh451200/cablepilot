-- 采购退货：草稿 -> 批准 -> 过账；只有草稿可取消。
-- 原收货行累计退货量与累计冲减成本在同一事务更新，部分退货按累计比例分配尾差。

ALTER TABLE goods_receipt_lines
    ADD COLUMN returned_qty_e6 INTEGER NOT NULL DEFAULT 0
        CHECK (returned_qty_e6 >= 0 AND returned_qty_e6 <= received_length_m_e6);
ALTER TABLE goods_receipt_lines
    ADD COLUMN returned_cost_e6 INTEGER NOT NULL DEFAULT 0
        CHECK (returned_cost_e6 >= 0 AND returned_cost_e6 <= cost_value_e6);

CREATE TABLE purchase_returns (
    id              BLOB PRIMARY KEY,
    tenant_id       BLOB NOT NULL REFERENCES tenants(id),
    organization_id BLOB NOT NULL REFERENCES organizations(id),
    document_no     TEXT NOT NULL,
    supplier_id     BLOB NULL REFERENCES business_partners(id),
    warehouse_id    BLOB NOT NULL REFERENCES warehouses(id),
    document_date   TEXT NOT NULL,
    status          TEXT NOT NULL DEFAULT 'draft'
        CHECK (status IN ('draft','approved','posted','cancelled')),
    note            TEXT NULL,
    version         INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1),
    approved_at     TEXT NULL,
    posted_at       TEXT NULL,
    cancelled_at    TEXT NULL,
    created_at      TEXT NOT NULL,
    updated_at      TEXT NOT NULL,
    UNIQUE (tenant_id, document_no),
    CHECK (status != 'approved' OR approved_at IS NOT NULL),
    CHECK (status != 'posted' OR (approved_at IS NOT NULL AND posted_at IS NOT NULL)),
    CHECK (status != 'cancelled' OR cancelled_at IS NOT NULL)
);
CREATE INDEX idx_purchase_returns_status ON purchase_returns (tenant_id, status);

CREATE TABLE purchase_return_lines (
    id                      BLOB PRIMARY KEY,
    tenant_id               BLOB NOT NULL REFERENCES tenants(id),
    purchase_return_id      BLOB NOT NULL REFERENCES purchase_returns(id),
    line_no                 INTEGER NOT NULL,
    receipt_line_id         BLOB NOT NULL REFERENCES goods_receipt_lines(id),
    sku_id                  BLOB NOT NULL REFERENCES product_skus(id),
    warehouse_id            BLOB NOT NULL REFERENCES warehouses(id),
    reel_id                 BLOB NULL REFERENCES cable_reels(id),
    reel_code_snapshot      TEXT NULL,
    lot_code                TEXT NULL,
    return_qty_e6           INTEGER NOT NULL CHECK (return_qty_e6 > 0),
    unit_cost_e6            INTEGER NOT NULL DEFAULT 0 CHECK (unit_cost_e6 >= 0),
    cost_value_e6           INTEGER NOT NULL DEFAULT 0 CHECK (cost_value_e6 >= 0),
    quality_status          TEXT NOT NULL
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
PRAGMA defer_foreign_keys = ON;
CREATE TABLE finance_documents_0010_new (
    id              BLOB PRIMARY KEY,
    tenant_id       BLOB NOT NULL REFERENCES tenants(id),
    organization_id BLOB NOT NULL REFERENCES organizations(id),
    document_no     TEXT NOT NULL,
    direction       TEXT NOT NULL CHECK (direction IN ('receivable','payable')),
    partner_id      BLOB NULL REFERENCES business_partners(id),
    source_document_type TEXT NOT NULL,
    source_document_id   BLOB NOT NULL,
    amount_e6       INTEGER NOT NULL CHECK (amount_e6 <> 0),
    settled_amount_e6 INTEGER NOT NULL DEFAULT 0 CHECK (settled_amount_e6 >= 0),
    status          TEXT NOT NULL DEFAULT 'open' CHECK (status IN ('open','partially_settled','settled','void')),
    due_date        TEXT NULL,
    version         INTEGER NOT NULL DEFAULT 1,
    created_at      TEXT NOT NULL,
    CHECK (amount_e6 > 0 OR source_document_type = 'purchase_return'),
    CHECK (source_document_type != 'purchase_return' OR amount_e6 < 0),
    CHECK ((amount_e6 > 0 AND settled_amount_e6 <= amount_e6)
        OR (amount_e6 < 0 AND settled_amount_e6 = 0))
);
INSERT INTO finance_documents_0010_new (
    id, tenant_id, organization_id, document_no, direction, partner_id,
    source_document_type, source_document_id, amount_e6, settled_amount_e6,
    status, due_date, version, created_at
)
SELECT id, tenant_id, organization_id, document_no, direction, partner_id,
       source_document_type, source_document_id, amount_e6, settled_amount_e6,
       status, due_date, version, created_at
FROM finance_documents;
DROP TABLE finance_documents;
ALTER TABLE finance_documents_0010_new RENAME TO finance_documents;
CREATE INDEX idx_finance_partner
    ON finance_documents (tenant_id, direction, partner_id, status);
CREATE UNIQUE INDEX uq_finance_receipt_payable
    ON finance_documents (tenant_id, source_document_id)
    WHERE direction = 'payable' AND source_document_type = 'goods_receipt';
CREATE UNIQUE INDEX uq_finance_return_payable
    ON finance_documents (tenant_id, source_document_id)
    WHERE direction = 'payable' AND source_document_type = 'purchase_return';
