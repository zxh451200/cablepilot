-- #55 开票申请、供应商交接与外部票事件。
-- 金额使用 *_e6；来源 ID 是多态引用，存在性由服务/仓储守卫，不建多态 FK。

CREATE UNIQUE INDEX organizations_tenant_id_id ON organizations(tenant_id, id);

CREATE TABLE invoice_requests (
    id                    BLOB PRIMARY KEY,
    tenant_id             BLOB NOT NULL REFERENCES tenants(id),
    organization_id       BLOB NOT NULL,
    document_no           TEXT NOT NULL CHECK (length(trim(document_no)) > 0 AND length(document_no) <= 128),
    kind                  TEXT NOT NULL CHECK (kind IN ('normal','credit')),
    amount_e6             INTEGER NOT NULL CHECK (amount_e6 > 0),
    currency              TEXT NOT NULL CHECK (length(currency) = 3 AND currency GLOB '[A-Z][A-Z][A-Z]'),
    original_invoice_id   BLOB NULL,
    status                TEXT NOT NULL CHECK (status IN ('draft','submitted','approved','handoff_pending','partially_issued','issued','rejected','cancelled')),
    issued_amount_e6      INTEGER NOT NULL DEFAULT 0 CHECK (issued_amount_e6 >= 0),
    released_amount_e6    INTEGER NOT NULL DEFAULT 0 CHECK (released_amount_e6 >= 0),
    issued_invoice_ids    TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(issued_invoice_ids) AND json_type(issued_invoice_ids) = 'array'),
    created_by            BLOB NOT NULL,
    created_at            TEXT NOT NULL,
    submitted_by          BLOB NULL,
    submitted_at          TEXT NULL,
    approved_by           BLOB NULL,
    approved_at           TEXT NULL,
    rejected_by           BLOB NULL,
    rejected_at           TEXT NULL,
    cancelled_by          BLOB NULL,
    cancelled_at          TEXT NULL,
    decision_reason       TEXT NULL,
    cancellation_reason   TEXT NULL,
    last_issued_at        TEXT NULL,
    version               INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1),
    UNIQUE (tenant_id, document_no),
    UNIQUE (tenant_id, organization_id, id),
    CHECK (issued_amount_e6 + released_amount_e6 <= amount_e6),
    CHECK ((kind = 'normal' AND original_invoice_id IS NULL)
        OR (kind = 'credit' AND original_invoice_id IS NOT NULL)),
    CHECK (status <> 'draft' OR (issued_amount_e6 = 0 AND released_amount_e6 = 0)),
    CHECK (status NOT IN ('submitted','approved') OR (submitted_at IS NOT NULL AND issued_amount_e6 = 0 AND released_amount_e6 = 0)),
    CHECK (status <> 'handoff_pending' OR (released_amount_e6 = 0 AND issued_amount_e6 < amount_e6)),
    CHECK (status <> 'partially_issued' OR (released_amount_e6 = 0 AND issued_amount_e6 > 0 AND issued_amount_e6 < amount_e6)),
    CHECK (status <> 'issued' OR (released_amount_e6 = 0 AND issued_amount_e6 = amount_e6 AND json_array_length(issued_invoice_ids) > 0)),
    CHECK (status <> 'rejected' OR (issued_amount_e6 = 0 AND released_amount_e6 = amount_e6 AND rejected_at IS NOT NULL)),
    CHECK (status <> 'cancelled' OR cancelled_at IS NOT NULL),
    FOREIGN KEY (tenant_id, organization_id) REFERENCES organizations(tenant_id, id)
);

CREATE TABLE invoice_request_sources (
    id                  BLOB PRIMARY KEY,
    tenant_id           BLOB NOT NULL REFERENCES tenants(id),
    organization_id     BLOB NOT NULL,
    request_id          BLOB NOT NULL,
    source_type         TEXT NOT NULL CHECK (source_type IN ('sales_order','sales_delivery','sales_return','finance_document','goods_receipt','purchase_return','external_invoice')),
    source_document_id  BLOB NOT NULL,
    amount_e6           INTEGER NOT NULL CHECK (amount_e6 > 0),
    currency            TEXT NOT NULL CHECK (length(currency) = 3 AND currency GLOB '[A-Z][A-Z][A-Z]'),
    UNIQUE (tenant_id, request_id, source_type, source_document_id),
    FOREIGN KEY (tenant_id, organization_id, request_id)
        REFERENCES invoice_requests(tenant_id, organization_id, id)
);

CREATE TABLE invoice_handoffs (
    id                  BLOB PRIMARY KEY,
    tenant_id           BLOB NOT NULL REFERENCES tenants(id),
    organization_id     BLOB NOT NULL,
    request_id          BLOB NOT NULL,
    request_kind        TEXT NOT NULL CHECK (request_kind IN ('normal','credit')),
    provider            TEXT NOT NULL CHECK (length(trim(provider)) > 0 AND length(provider) <= 128),
    amount_e6           INTEGER NOT NULL CHECK (amount_e6 > 0),
    currency            TEXT NOT NULL CHECK (length(currency) = 3 AND currency GLOB '[A-Z][A-Z][A-Z]'),
    status              TEXT NOT NULL DEFAULT 'queued' CHECK (status IN ('queued','sending','accepted','rejected','unknown')),
    current_attempt_id  BLOB NULL,
    created_by          BLOB NOT NULL,
    created_at          TEXT NOT NULL,
    updated_at          TEXT NULL,
    version             INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1),
    UNIQUE (tenant_id, organization_id, id),
    CHECK ((status = 'queued' AND current_attempt_id IS NULL)
        OR (status <> 'queued' AND current_attempt_id IS NOT NULL)),
    FOREIGN KEY (tenant_id, organization_id, request_id)
        REFERENCES invoice_requests(tenant_id, organization_id, id)
);
CREATE INDEX idx_invoice_handoffs_request ON invoice_handoffs (tenant_id, request_id, created_at, id);

CREATE TABLE invoice_handoff_attempts (
    id                    BLOB PRIMARY KEY,
    tenant_id             BLOB NOT NULL REFERENCES tenants(id),
    organization_id       BLOB NOT NULL,
    handoff_id            BLOB NOT NULL,
    attempt_no            INTEGER NOT NULL CHECK (attempt_no > 0),
    status                TEXT NOT NULL DEFAULT 'sending' CHECK (status IN ('sending','accepted','rejected','unknown')),
    started_by            BLOB NOT NULL,
    started_at            TEXT NOT NULL,
    completed_at          TEXT NULL,
    provider_reference    TEXT NULL,
    external_invoice_id   BLOB NULL,
    failure_code          TEXT NULL,
    UNIQUE (tenant_id, handoff_id, attempt_no),
    CHECK ((status = 'sending' AND completed_at IS NULL AND provider_reference IS NULL AND external_invoice_id IS NULL AND failure_code IS NULL)
        OR (status = 'accepted' AND completed_at IS NOT NULL AND external_invoice_id IS NOT NULL AND failure_code IS NULL)
        OR (status IN ('rejected','unknown') AND completed_at IS NOT NULL AND external_invoice_id IS NULL AND failure_code IS NOT NULL)),
    FOREIGN KEY (tenant_id, organization_id, handoff_id)
        REFERENCES invoice_handoffs(tenant_id, organization_id, id)
);
CREATE INDEX idx_invoice_attempts_handoff ON invoice_handoff_attempts (tenant_id, handoff_id, attempt_no);

CREATE TABLE external_invoices (
    id                    BLOB PRIMARY KEY,
    tenant_id             BLOB NOT NULL REFERENCES tenants(id),
    organization_id       BLOB NOT NULL,
    provider              TEXT NOT NULL CHECK (length(trim(provider)) > 0 AND length(provider) <= 128),
    invoice_no            TEXT NOT NULL CHECK (length(trim(invoice_no)) > 0 AND length(invoice_no) <= 128),
    request_id            BLOB NOT NULL,
    handoff_id            BLOB NOT NULL,
    kind                  TEXT NOT NULL CHECK (kind IN ('normal','credit')),
    amount_e6             INTEGER NOT NULL CHECK (amount_e6 > 0),
    currency              TEXT NOT NULL CHECK (length(currency) = 3 AND currency GLOB '[A-Z][A-Z][A-Z]'),
    red_invoiced_amount_e6 INTEGER NOT NULL DEFAULT 0 CHECK (red_invoiced_amount_e6 >= 0 AND red_invoiced_amount_e6 <= amount_e6),
    status                TEXT NOT NULL DEFAULT 'pending' CHECK (status IN ('pending','issued','voided','red_invoiced')),
    last_sequence         INTEGER NOT NULL DEFAULT 0 CHECK (last_sequence >= 0),
    issued_at             TEXT NULL,
    voided_at             TEXT NULL,
    red_invoiced_at       TEXT NULL,
    version               INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1),
    UNIQUE (tenant_id, organization_id, id),
    UNIQUE (tenant_id, handoff_id),
    CHECK (status = 'pending' OR issued_at IS NOT NULL),
    CHECK (status <> 'voided' OR (voided_at IS NOT NULL AND red_invoiced_amount_e6 = 0)),
    CHECK (status <> 'red_invoiced' OR (red_invoiced_at IS NOT NULL AND red_invoiced_amount_e6 = amount_e6)),
    FOREIGN KEY (tenant_id, organization_id, request_id)
        REFERENCES invoice_requests(tenant_id, organization_id, id),
    FOREIGN KEY (tenant_id, organization_id, handoff_id)
        REFERENCES invoice_handoffs(tenant_id, organization_id, id)
);
CREATE INDEX idx_external_invoices_request ON external_invoices (tenant_id, request_id, id);
CREATE INDEX idx_external_invoices_original ON external_invoices (tenant_id, organization_id, id, status);

CREATE TABLE external_invoice_events (
    id                    BLOB PRIMARY KEY,
    tenant_id             BLOB NOT NULL REFERENCES tenants(id),
    organization_id       BLOB NOT NULL,
    provider              TEXT NOT NULL CHECK (length(trim(provider)) > 0 AND length(provider) <= 128),
    event_id              TEXT NOT NULL CHECK (length(trim(event_id)) > 0 AND length(event_id) <= 255),
    sequence              INTEGER NOT NULL CHECK (sequence > 0),
    external_invoice_id   BLOB NOT NULL,
    kind                  TEXT NOT NULL CHECK (kind IN ('issued','voided','red_invoiced')),
    amount_e6             INTEGER NOT NULL CHECK (amount_e6 >= 0),
    currency              TEXT NOT NULL CHECK (length(currency) = 3 AND currency GLOB '[A-Z][A-Z][A-Z]'),
    occurred_at           TEXT NOT NULL,
    recorded_at           TEXT NOT NULL,
    UNIQUE (tenant_id, provider, event_id),
    UNIQUE (tenant_id, external_invoice_id, sequence),
    CHECK (kind = 'voided' OR amount_e6 > 0),
    FOREIGN KEY (tenant_id, organization_id, external_invoice_id)
        REFERENCES external_invoices(tenant_id, organization_id, id)
);
CREATE INDEX idx_external_invoice_events_invoice ON external_invoice_events (tenant_id, external_invoice_id, sequence);

-- 父子组织归属和业务快照一致性。
CREATE TRIGGER invoice_request_sources_active_unique
BEFORE INSERT ON invoice_request_sources
WHEN EXISTS (
    SELECT 1 FROM invoice_request_sources s JOIN invoice_requests r
        ON r.tenant_id = s.tenant_id AND r.organization_id = s.organization_id AND r.id = s.request_id
    WHERE s.tenant_id = NEW.tenant_id AND s.source_type = NEW.source_type
        AND s.source_document_id = NEW.source_document_id
        AND r.status NOT IN ('rejected','cancelled')
)
BEGIN SELECT RAISE(ABORT, 'invoice source already has an active request'); END;

CREATE TRIGGER invoice_handoffs_insert_guard
BEFORE INSERT ON invoice_handoffs
BEGIN
    SELECT CASE WHEN NOT EXISTS (
        SELECT 1 FROM invoice_requests r WHERE r.tenant_id = NEW.tenant_id
        AND r.organization_id = NEW.organization_id AND r.id = NEW.request_id
        AND r.kind = NEW.request_kind AND r.currency = NEW.currency
    ) THEN RAISE(ABORT, 'invoice handoff request snapshot mismatch') END;
END;

CREATE TRIGGER external_invoices_insert_guard
BEFORE INSERT ON external_invoices
BEGIN
    SELECT CASE WHEN NOT EXISTS (
        SELECT 1 FROM invoice_handoffs h WHERE h.tenant_id = NEW.tenant_id
        AND h.organization_id = NEW.organization_id AND h.id = NEW.handoff_id
        AND h.request_id = NEW.request_id AND h.request_kind = NEW.kind
        AND h.provider = NEW.provider AND h.amount_e6 = NEW.amount_e6 AND h.currency = NEW.currency
        AND h.status = 'accepted'
    ) THEN RAISE(ABORT, 'external invoice handoff snapshot mismatch') END;
END;

-- 申请状态只能前进；终态不可更新，版本必须严格递增。
CREATE TRIGGER invoice_requests_transition_guard
BEFORE UPDATE ON invoice_requests
WHEN OLD.status IN ('issued','rejected','cancelled')
    OR NEW.version <> OLD.version + 1
    OR NOT (
        (OLD.status = 'draft' AND NEW.status IN ('submitted','cancelled')) OR
        (OLD.status = 'submitted' AND NEW.status IN ('approved','rejected','cancelled')) OR
        (OLD.status = 'approved' AND NEW.status IN ('handoff_pending','cancelled')) OR
        (OLD.status = 'handoff_pending' AND NEW.status IN ('partially_issued','issued','cancelled')) OR
        (OLD.status = 'partially_issued' AND NEW.status IN ('handoff_pending','issued','cancelled'))
    )
BEGIN SELECT RAISE(ABORT, 'invalid invoice request transition'); END;

CREATE TRIGGER invoice_handoffs_transition_guard
BEFORE UPDATE ON invoice_handoffs
WHEN NOT (
    (OLD.status = 'queued' AND NEW.status = 'sending' AND NEW.current_attempt_id IS NOT NULL) OR
    (OLD.status = 'sending' AND NEW.status IN ('accepted','rejected','unknown'))
) OR NEW.version <> OLD.version + 1
BEGIN SELECT RAISE(ABORT, 'invalid invoice handoff transition'); END;

CREATE TRIGGER invoice_attempts_no_delete
BEFORE DELETE ON invoice_handoff_attempts
BEGIN SELECT RAISE(ABORT, 'invoice handoff attempts are append-only'); END;

CREATE TRIGGER invoice_attempts_content_immutable
BEFORE UPDATE OF id, tenant_id, organization_id, handoff_id, attempt_no, started_by, started_at
ON invoice_handoff_attempts
BEGIN SELECT RAISE(ABORT, 'invoice handoff attempt identity is immutable'); END;

CREATE TRIGGER invoice_attempts_completion_guard
BEFORE UPDATE ON invoice_handoff_attempts
WHEN OLD.status <> 'sending'
    OR NEW.status NOT IN ('accepted','rejected','unknown')
    OR NEW.completed_at IS NULL OR NEW.completed_at < OLD.started_at
    OR (NEW.status = 'accepted' AND (NEW.external_invoice_id IS NULL OR NEW.failure_code IS NOT NULL))
    OR (NEW.status IN ('rejected','unknown') AND (NEW.external_invoice_id IS NOT NULL OR NEW.failure_code IS NULL))
    OR NOT EXISTS (SELECT 1 FROM invoice_handoffs h WHERE h.tenant_id = NEW.tenant_id
        AND h.organization_id = NEW.organization_id AND h.id = NEW.handoff_id
        AND h.status = 'sending' AND h.current_attempt_id = NEW.id)
BEGIN SELECT RAISE(ABORT, 'invoice attempt completion is write-once and must match current sending attempt'); END;

CREATE TRIGGER external_invoices_transition_guard
BEFORE UPDATE ON external_invoices
WHEN NEW.version <> OLD.version + 1
    OR NOT (
        (OLD.status = 'pending' AND NEW.status = 'issued' AND NEW.last_sequence = OLD.last_sequence + 1) OR
        (OLD.status = 'issued' AND NEW.status = 'voided' AND NEW.last_sequence = OLD.last_sequence + 1) OR
        (OLD.status = 'issued' AND NEW.status IN ('issued','red_invoiced') AND NEW.last_sequence = OLD.last_sequence + 1)
    )
    OR NOT EXISTS (SELECT 1 FROM external_invoice_events e WHERE e.tenant_id = NEW.tenant_id
        AND e.external_invoice_id = NEW.id AND e.sequence = NEW.last_sequence)
BEGIN SELECT RAISE(ABORT, 'invalid external invoice transition or missing contiguous event'); END;

CREATE TRIGGER external_invoice_events_no_update
BEFORE UPDATE ON external_invoice_events
BEGIN SELECT RAISE(ABORT, 'external invoice events are append-only'); END;
CREATE TRIGGER external_invoice_events_no_delete
BEFORE DELETE ON external_invoice_events
BEGIN SELECT RAISE(ABORT, 'external invoice events are append-only'); END;

CREATE TRIGGER external_invoice_events_insert_guard
BEFORE INSERT ON external_invoice_events
WHEN NEW.sequence <> (SELECT last_sequence + 1 FROM external_invoices
        WHERE tenant_id = NEW.tenant_id AND organization_id = NEW.organization_id AND id = NEW.external_invoice_id)
    OR NEW.provider <> (SELECT provider FROM external_invoices
        WHERE tenant_id = NEW.tenant_id AND organization_id = NEW.organization_id AND id = NEW.external_invoice_id)
    OR NEW.currency <> (SELECT currency FROM external_invoices
        WHERE tenant_id = NEW.tenant_id AND organization_id = NEW.organization_id AND id = NEW.external_invoice_id)
    OR (NEW.kind = 'issued' AND (NEW.amount_e6 <> (SELECT amount_e6 FROM external_invoices
        WHERE tenant_id = NEW.tenant_id AND id = NEW.external_invoice_id)
        OR (SELECT status FROM external_invoices WHERE tenant_id = NEW.tenant_id AND id = NEW.external_invoice_id) <> 'pending'))
    OR (NEW.kind = 'voided' AND (NEW.amount_e6 <> 0 OR (SELECT status FROM external_invoices
        WHERE tenant_id = NEW.tenant_id AND id = NEW.external_invoice_id) <> 'issued'))
    OR (NEW.kind = 'red_invoiced' AND ((SELECT status FROM external_invoices
        WHERE tenant_id = NEW.tenant_id AND id = NEW.external_invoice_id) <> 'issued'
        OR NEW.amount_e6 + (SELECT red_invoiced_amount_e6 FROM external_invoices
        WHERE tenant_id = NEW.tenant_id AND id = NEW.external_invoice_id) > (SELECT amount_e6 FROM external_invoices
        WHERE tenant_id = NEW.tenant_id AND id = NEW.external_invoice_id)))
BEGIN SELECT RAISE(ABORT, 'external invoice event must be the next valid provider event'); END;
