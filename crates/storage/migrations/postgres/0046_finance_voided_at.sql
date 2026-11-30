-- Persist when a finance document became void so aging can reconstruct status at
-- an exclusive snapshot boundary. Existing void rows keep NULL: their void time
-- is unknown, and aging conservatively continues to exclude them at every as_of
-- date rather than inventing history. New void transitions must write voided_at.

ALTER TABLE finance_documents ADD COLUMN voided_at TIMESTAMPTZ NULL;

CREATE INDEX idx_finance_documents_voided_at
    ON finance_documents (tenant_id, organization_id, voided_at)
    WHERE status = 'void';
