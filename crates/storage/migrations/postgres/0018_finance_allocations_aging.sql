-- 跨单收付款分配与整笔冲销。NUMERIC 金额沿用现有精度。
ALTER TABLE finance_payments ALTER COLUMN finance_document_id DROP NOT NULL;
ALTER TABLE finance_payments
    ADD COLUMN status VARCHAR(20) NOT NULL DEFAULT 'posted'
        CHECK (status IN ('posted','reversed')),
    ADD COLUMN reversal_of_id UUID NULL REFERENCES finance_payments(id),
    ADD COLUMN reversed_at TIMESTAMPTZ NULL,
    ADD CONSTRAINT finance_payments_reversed_at_check
        CHECK ((status = 'posted' AND reversed_at IS NULL)
            OR (status = 'reversed' AND reversed_at IS NOT NULL));
CREATE INDEX idx_payments_partner
    ON finance_payments (tenant_id, organization_id, direction, paid_at);
CREATE UNIQUE INDEX uq_finance_payment_reversal
    ON finance_payments (tenant_id, reversal_of_id)
    WHERE reversal_of_id IS NOT NULL;

CREATE TABLE finance_payment_allocations (
    id                  UUID PRIMARY KEY,
    tenant_id           UUID NOT NULL REFERENCES tenants(id),
    organization_id     UUID NOT NULL REFERENCES organizations(id),
    payment_id          UUID NOT NULL REFERENCES finance_payments(id),
    finance_document_id UUID NOT NULL REFERENCES finance_documents(id),
    amount              NUMERIC(20,6) NOT NULL CHECK (amount <> 0),
    created_at          TIMESTAMPTZ NOT NULL,
    UNIQUE (tenant_id, payment_id, finance_document_id)
);
CREATE INDEX idx_finance_allocations_document
    ON finance_payment_allocations (tenant_id, finance_document_id, created_at);
CREATE INDEX idx_finance_allocations_payment
    ON finance_payment_allocations (tenant_id, payment_id);

INSERT INTO finance_payment_allocations (
    id, tenant_id, organization_id, payment_id, finance_document_id, amount, created_at
)
SELECT id, tenant_id, organization_id, id, finance_document_id, amount, paid_at
FROM finance_payments;

CREATE INDEX idx_finance_aging_due
    ON finance_documents (tenant_id, organization_id, direction, due_date, status);
