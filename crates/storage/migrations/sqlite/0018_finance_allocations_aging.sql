-- 跨单收付款分配与整笔冲销。金额继续使用 6 位定点整数。
PRAGMA defer_foreign_keys = ON;

CREATE TABLE finance_payments_0017_new (
    id                  BLOB PRIMARY KEY,
    tenant_id           BLOB NOT NULL REFERENCES tenants(id),
    organization_id     BLOB NOT NULL REFERENCES organizations(id),
    finance_document_id BLOB NULL REFERENCES finance_documents(id),
    direction           TEXT NOT NULL CHECK (direction IN ('receivable','payable')),
    partner_id          BLOB NULL REFERENCES business_partners(id),
    amount_e6           INTEGER NOT NULL CHECK (amount_e6 > 0),
    method              TEXT NOT NULL,
    note                TEXT NULL,
    paid_at             TEXT NOT NULL,
    correlation_id      BLOB NOT NULL,
    status              TEXT NOT NULL DEFAULT 'posted' CHECK (status IN ('posted','reversed')),
    reversal_of_id      BLOB NULL REFERENCES finance_payments_0017_new(id),
    reversed_at         TEXT NULL,
    CHECK ((status = 'posted' AND reversed_at IS NULL)
        OR (status = 'reversed' AND reversed_at IS NOT NULL))
);
INSERT INTO finance_payments_0017_new (
    id, tenant_id, organization_id, finance_document_id, direction, partner_id,
    amount_e6, method, note, paid_at, correlation_id, status, reversal_of_id, reversed_at
)
SELECT id, tenant_id, organization_id, finance_document_id, direction, partner_id,
       amount_e6, method, note, paid_at, correlation_id, 'posted', NULL, NULL
FROM finance_payments;
DROP TABLE finance_payments;
ALTER TABLE finance_payments_0017_new RENAME TO finance_payments;
CREATE INDEX idx_payments_document
    ON finance_payments (tenant_id, finance_document_id, paid_at);
CREATE INDEX idx_payments_partner
    ON finance_payments (tenant_id, organization_id, direction, paid_at);
CREATE UNIQUE INDEX uq_finance_payment_reversal
    ON finance_payments (tenant_id, reversal_of_id)
    WHERE reversal_of_id IS NOT NULL;

CREATE TABLE finance_payment_allocations (
    id                  BLOB PRIMARY KEY,
    tenant_id           BLOB NOT NULL REFERENCES tenants(id),
    organization_id     BLOB NOT NULL REFERENCES organizations(id),
    payment_id          BLOB NOT NULL REFERENCES finance_payments(id),
    finance_document_id BLOB NOT NULL REFERENCES finance_documents(id),
    amount_e6           INTEGER NOT NULL CHECK (amount_e6 <> 0),
    created_at          TEXT NOT NULL,
    UNIQUE (tenant_id, payment_id, finance_document_id)
);
CREATE INDEX idx_finance_allocations_document
    ON finance_payment_allocations (tenant_id, finance_document_id, created_at);
CREATE INDEX idx_finance_allocations_payment
    ON finance_payment_allocations (tenant_id, payment_id);

-- 历史单笔流水补成一条分配；ID 与流水相同，保证迁移可重复执行且不伪造新流水。
INSERT INTO finance_payment_allocations (
    id, tenant_id, organization_id, payment_id, finance_document_id, amount_e6, created_at
)
SELECT id, tenant_id, organization_id, id, finance_document_id, amount_e6, paid_at
FROM finance_payments;

CREATE INDEX idx_finance_aging_due
    ON finance_documents (tenant_id, organization_id, direction, due_date, status);
