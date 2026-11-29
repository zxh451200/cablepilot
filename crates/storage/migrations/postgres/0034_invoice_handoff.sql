-- #55 开票申请、供应商交接与外部票事件。
-- 金额使用 NUMERIC(24,6)；来源 ID 是多态引用，存在性由服务/仓储守卫，不建多态 FK。

CREATE UNIQUE INDEX organizations_tenant_id_id ON organizations(tenant_id, id);

CREATE TABLE invoice_requests (
    id                    UUID PRIMARY KEY,
    tenant_id             UUID NOT NULL REFERENCES tenants(id),
    organization_id       UUID NOT NULL,
    document_no           TEXT NOT NULL CHECK (length(btrim(document_no)) > 0 AND length(document_no) <= 128),
    kind                  TEXT NOT NULL CHECK (kind IN ('normal','credit')),
    amount                NUMERIC(24,6) NOT NULL CHECK (amount > 0),
    currency              TEXT NOT NULL CHECK (currency ~ '^[A-Z]{3}$'),
    original_invoice_id   UUID NULL,
    status                TEXT NOT NULL CHECK (status IN ('draft','submitted','approved','handoff_pending','partially_issued','issued','rejected','cancelled')),
    issued_amount         NUMERIC(24,6) NOT NULL DEFAULT 0 CHECK (issued_amount >= 0),
    released_amount       NUMERIC(24,6) NOT NULL DEFAULT 0 CHECK (released_amount >= 0),
    issued_invoice_ids    JSONB NOT NULL DEFAULT '[]'::jsonb CHECK (jsonb_typeof(issued_invoice_ids) = 'array'),
    created_by            UUID NOT NULL,
    created_at            TEXT NOT NULL,
    submitted_by          UUID NULL,
    submitted_at          TEXT NULL,
    approved_by           UUID NULL,
    approved_at           TEXT NULL,
    rejected_by           UUID NULL,
    rejected_at           TEXT NULL,
    cancelled_by          UUID NULL,
    cancelled_at          TEXT NULL,
    decision_reason       TEXT NULL,
    cancellation_reason   TEXT NULL,
    last_issued_at        TEXT NULL,
    version               BIGINT NOT NULL DEFAULT 1 CHECK (version >= 1),
    UNIQUE (tenant_id, document_no),
    UNIQUE (tenant_id, organization_id, id),
    CHECK (issued_amount + released_amount <= amount),
    CHECK ((kind = 'normal' AND original_invoice_id IS NULL)
        OR (kind = 'credit' AND original_invoice_id IS NOT NULL)),
    CHECK (status <> 'draft' OR (issued_amount = 0 AND released_amount = 0)),
    CHECK (status NOT IN ('submitted','approved') OR (submitted_at IS NOT NULL AND issued_amount = 0 AND released_amount = 0)),
    CHECK (status <> 'handoff_pending' OR (released_amount = 0 AND issued_amount < amount)),
    CHECK (status <> 'partially_issued' OR (released_amount = 0 AND issued_amount > 0 AND issued_amount < amount)),
    CHECK (status <> 'issued' OR (released_amount = 0 AND issued_amount = amount AND jsonb_array_length(issued_invoice_ids) > 0)),
    CHECK (status <> 'rejected' OR (issued_amount = 0 AND released_amount = amount AND rejected_at IS NOT NULL)),
    CHECK (status <> 'cancelled' OR cancelled_at IS NOT NULL),
    FOREIGN KEY (tenant_id, organization_id) REFERENCES organizations(tenant_id, id)
);

CREATE TABLE invoice_request_sources (
    id                  UUID PRIMARY KEY,
    tenant_id           UUID NOT NULL REFERENCES tenants(id),
    organization_id     UUID NOT NULL,
    request_id          UUID NOT NULL,
    source_type         TEXT NOT NULL CHECK (source_type IN ('sales_order','sales_delivery','sales_return','finance_document','goods_receipt','purchase_return','external_invoice')),
    source_document_id  UUID NOT NULL,
    amount              NUMERIC(24,6) NOT NULL CHECK (amount > 0),
    currency            TEXT NOT NULL CHECK (currency ~ '^[A-Z]{3}$'),
    UNIQUE (tenant_id, request_id, source_type, source_document_id),
    FOREIGN KEY (tenant_id, organization_id, request_id)
        REFERENCES invoice_requests(tenant_id, organization_id, id)
);

CREATE TABLE invoice_handoffs (
    id                  UUID PRIMARY KEY,
    tenant_id           UUID NOT NULL REFERENCES tenants(id),
    organization_id     UUID NOT NULL,
    request_id          UUID NOT NULL,
    request_kind        TEXT NOT NULL CHECK (request_kind IN ('normal','credit')),
    provider            TEXT NOT NULL CHECK (length(btrim(provider)) > 0 AND length(provider) <= 128),
    amount              NUMERIC(24,6) NOT NULL CHECK (amount > 0),
    currency            TEXT NOT NULL CHECK (currency ~ '^[A-Z]{3}$'),
    status              TEXT NOT NULL DEFAULT 'queued' CHECK (status IN ('queued','sending','accepted','rejected','unknown')),
    current_attempt_id  UUID NULL,
    created_by          UUID NOT NULL,
    created_at          TEXT NOT NULL,
    updated_at          TEXT NULL,
    version             BIGINT NOT NULL DEFAULT 1 CHECK (version >= 1),
    UNIQUE (tenant_id, organization_id, id),
    CHECK ((status = 'queued' AND current_attempt_id IS NULL)
        OR (status <> 'queued' AND current_attempt_id IS NOT NULL)),
    FOREIGN KEY (tenant_id, organization_id, request_id)
        REFERENCES invoice_requests(tenant_id, organization_id, id)
);
CREATE INDEX idx_invoice_handoffs_request ON invoice_handoffs (tenant_id, request_id, created_at, id);

CREATE TABLE invoice_handoff_attempts (
    id                    UUID PRIMARY KEY,
    tenant_id             UUID NOT NULL REFERENCES tenants(id),
    organization_id       UUID NOT NULL,
    handoff_id            UUID NOT NULL,
    attempt_no            INTEGER NOT NULL CHECK (attempt_no > 0),
    status                TEXT NOT NULL DEFAULT 'sending' CHECK (status IN ('sending','accepted','rejected','unknown')),
    started_by            UUID NOT NULL,
    started_at            TEXT NOT NULL,
    completed_at          TEXT NULL,
    provider_reference    TEXT NULL,
    external_invoice_id   UUID NULL,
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
    id                    UUID PRIMARY KEY,
    tenant_id             UUID NOT NULL REFERENCES tenants(id),
    organization_id       UUID NOT NULL,
    provider              TEXT NOT NULL CHECK (length(btrim(provider)) > 0 AND length(provider) <= 128),
    invoice_no            TEXT NOT NULL CHECK (length(btrim(invoice_no)) > 0 AND length(invoice_no) <= 128),
    request_id            UUID NOT NULL,
    handoff_id            UUID NOT NULL,
    kind                  TEXT NOT NULL CHECK (kind IN ('normal','credit')),
    amount                NUMERIC(24,6) NOT NULL CHECK (amount > 0),
    currency              TEXT NOT NULL CHECK (currency ~ '^[A-Z]{3}$'),
    red_invoiced_amount   NUMERIC(24,6) NOT NULL DEFAULT 0 CHECK (red_invoiced_amount >= 0 AND red_invoiced_amount <= amount),
    status                TEXT NOT NULL DEFAULT 'pending' CHECK (status IN ('pending','issued','voided','red_invoiced')),
    last_sequence         BIGINT NOT NULL DEFAULT 0 CHECK (last_sequence >= 0),
    issued_at             TEXT NULL,
    voided_at             TEXT NULL,
    red_invoiced_at       TEXT NULL,
    version               BIGINT NOT NULL DEFAULT 1 CHECK (version >= 1),
    UNIQUE (tenant_id, organization_id, id),
    UNIQUE (tenant_id, handoff_id),
    CHECK (status = 'pending' OR issued_at IS NOT NULL),
    CHECK (status <> 'voided' OR (voided_at IS NOT NULL AND red_invoiced_amount = 0)),
    CHECK (status <> 'red_invoiced' OR (red_invoiced_at IS NOT NULL AND red_invoiced_amount = amount)),
    FOREIGN KEY (tenant_id, organization_id, request_id)
        REFERENCES invoice_requests(tenant_id, organization_id, id),
    FOREIGN KEY (tenant_id, organization_id, handoff_id)
        REFERENCES invoice_handoffs(tenant_id, organization_id, id)
);
CREATE INDEX idx_external_invoices_request ON external_invoices (tenant_id, request_id, id);
CREATE INDEX idx_external_invoices_original ON external_invoices (tenant_id, organization_id, id, status);

CREATE TABLE external_invoice_events (
    id                    UUID PRIMARY KEY,
    tenant_id             UUID NOT NULL REFERENCES tenants(id),
    organization_id       UUID NOT NULL,
    provider              TEXT NOT NULL CHECK (length(btrim(provider)) > 0 AND length(provider) <= 128),
    event_id              TEXT NOT NULL CHECK (length(btrim(event_id)) > 0 AND length(event_id) <= 255),
    sequence              BIGINT NOT NULL CHECK (sequence > 0),
    external_invoice_id   UUID NOT NULL,
    kind                  TEXT NOT NULL CHECK (kind IN ('issued','voided','red_invoiced')),
    amount                NUMERIC(24,6) NOT NULL CHECK (amount >= 0),
    currency              TEXT NOT NULL CHECK (currency ~ '^[A-Z]{3}$'),
    occurred_at           TEXT NOT NULL,
    recorded_at           TEXT NOT NULL,
    UNIQUE (tenant_id, provider, event_id),
    UNIQUE (tenant_id, external_invoice_id, sequence),
    CHECK (kind = 'voided' OR amount > 0),
    FOREIGN KEY (tenant_id, organization_id, external_invoice_id)
        REFERENCES external_invoices(tenant_id, organization_id, id)
);
CREATE INDEX idx_external_invoice_events_invoice ON external_invoice_events (tenant_id, external_invoice_id, sequence);

CREATE FUNCTION invoice_sources_active_unique() RETURNS trigger AS $$
BEGIN
    IF EXISTS (
        SELECT 1 FROM invoice_request_sources s JOIN invoice_requests r
            ON r.tenant_id = s.tenant_id AND r.organization_id = s.organization_id AND r.id = s.request_id
        WHERE s.tenant_id = NEW.tenant_id AND s.source_type = NEW.source_type
            AND s.source_document_id = NEW.source_document_id
            AND r.status NOT IN ('rejected','cancelled')
    ) THEN
        RAISE EXCEPTION 'invoice source already has an active request';
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER invoice_request_sources_active_unique
BEFORE INSERT ON invoice_request_sources FOR EACH ROW EXECUTE FUNCTION invoice_sources_active_unique();

CREATE FUNCTION invoice_handoff_insert_guard() RETURNS trigger AS $$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM invoice_requests r WHERE r.tenant_id = NEW.tenant_id
        AND r.organization_id = NEW.organization_id AND r.id = NEW.request_id
        AND r.kind = NEW.request_kind AND r.currency = NEW.currency
    ) THEN RAISE EXCEPTION 'invoice handoff request snapshot mismatch'; END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER invoice_handoffs_insert_guard
BEFORE INSERT ON invoice_handoffs FOR EACH ROW EXECUTE FUNCTION invoice_handoff_insert_guard();

CREATE FUNCTION external_invoice_insert_guard() RETURNS trigger AS $$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM invoice_handoffs h WHERE h.tenant_id = NEW.tenant_id
        AND h.organization_id = NEW.organization_id AND h.id = NEW.handoff_id
        AND h.request_id = NEW.request_id AND h.request_kind = NEW.kind
        AND h.provider = NEW.provider AND h.amount = NEW.amount AND h.currency = NEW.currency
        AND h.status = 'accepted'
    ) THEN RAISE EXCEPTION 'external invoice handoff snapshot mismatch'; END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER external_invoices_insert_guard
BEFORE INSERT ON external_invoices FOR EACH ROW EXECUTE FUNCTION external_invoice_insert_guard();

CREATE FUNCTION invoice_request_transition_guard() RETURNS trigger AS $$
BEGIN
    IF OLD.status IN ('issued','rejected','cancelled')
        OR NEW.version <> OLD.version + 1
        OR NOT (
            (OLD.status = 'draft' AND NEW.status IN ('submitted','cancelled')) OR
            (OLD.status = 'submitted' AND NEW.status IN ('approved','rejected','cancelled')) OR
            (OLD.status = 'approved' AND NEW.status IN ('handoff_pending','cancelled')) OR
            (OLD.status = 'handoff_pending' AND NEW.status IN ('partially_issued','issued','cancelled')) OR
            (OLD.status = 'partially_issued' AND NEW.status IN ('handoff_pending','issued','cancelled'))
        ) THEN RAISE EXCEPTION 'invalid invoice request transition'; END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER invoice_requests_transition_guard
BEFORE UPDATE ON invoice_requests FOR EACH ROW EXECUTE FUNCTION invoice_request_transition_guard();

CREATE FUNCTION invoice_handoff_transition_guard() RETURNS trigger AS $$
BEGIN
    IF NOT (
        (OLD.status = 'queued' AND NEW.status = 'sending' AND NEW.current_attempt_id IS NOT NULL) OR
        (OLD.status = 'sending' AND NEW.status IN ('accepted','rejected','unknown'))
    ) OR NEW.version <> OLD.version + 1 THEN
        RAISE EXCEPTION 'invalid invoice handoff transition';
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER invoice_handoffs_transition_guard
BEFORE UPDATE ON invoice_handoffs FOR EACH ROW EXECUTE FUNCTION invoice_handoff_transition_guard();

CREATE FUNCTION invoice_append_only() RETURNS trigger AS $$
BEGIN RAISE EXCEPTION 'invoice handoff attempts and external events are append-only'; END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER invoice_handoff_attempts_no_delete
BEFORE DELETE ON invoice_handoff_attempts FOR EACH ROW EXECUTE FUNCTION invoice_append_only();
CREATE TRIGGER external_invoice_events_append_only
BEFORE UPDATE OR DELETE ON external_invoice_events FOR EACH ROW EXECUTE FUNCTION invoice_append_only();

CREATE FUNCTION invoice_attempt_identity_immutable() RETURNS trigger AS $$
BEGIN
    IF to_jsonb(OLD) - ARRAY['status','completed_at','provider_reference','external_invoice_id','failure_code']
        IS DISTINCT FROM to_jsonb(NEW) - ARRAY['status','completed_at','provider_reference','external_invoice_id','failure_code']
    THEN RAISE EXCEPTION 'invoice handoff attempt identity is immutable'; END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER invoice_attempts_content_immutable
BEFORE UPDATE ON invoice_handoff_attempts FOR EACH ROW EXECUTE FUNCTION invoice_attempt_identity_immutable();

CREATE FUNCTION invoice_attempt_completion_guard() RETURNS trigger AS $$
BEGIN
    IF OLD.status <> 'sending' OR NEW.status NOT IN ('accepted','rejected','unknown')
        OR NEW.completed_at IS NULL OR NEW.completed_at < OLD.started_at
        OR (NEW.status = 'accepted' AND (NEW.external_invoice_id IS NULL OR NEW.failure_code IS NOT NULL))
        OR (NEW.status IN ('rejected','unknown') AND (NEW.external_invoice_id IS NOT NULL OR NEW.failure_code IS NULL))
        OR NOT EXISTS (SELECT 1 FROM invoice_handoffs h WHERE h.tenant_id = NEW.tenant_id
            AND h.organization_id = NEW.organization_id AND h.id = NEW.handoff_id
            AND h.status = 'sending' AND h.current_attempt_id = NEW.id)
    THEN RAISE EXCEPTION 'invoice attempt completion is write-once and must match current sending attempt'; END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER invoice_attempts_completion_guard
BEFORE UPDATE ON invoice_handoff_attempts FOR EACH ROW EXECUTE FUNCTION invoice_attempt_completion_guard();

CREATE FUNCTION external_invoice_transition_guard() RETURNS trigger AS $$
BEGIN
    IF NEW.version <> OLD.version + 1 OR NOT (
        (OLD.status = 'pending' AND NEW.status = 'issued' AND NEW.last_sequence = OLD.last_sequence + 1) OR
        (OLD.status = 'issued' AND NEW.status = 'voided' AND NEW.last_sequence = OLD.last_sequence + 1) OR
        (OLD.status = 'issued' AND NEW.status IN ('issued','red_invoiced') AND NEW.last_sequence = OLD.last_sequence + 1)
    ) OR NOT EXISTS (SELECT 1 FROM external_invoice_events e WHERE e.tenant_id = NEW.tenant_id
        AND e.external_invoice_id = NEW.id AND e.sequence = NEW.last_sequence)
    THEN RAISE EXCEPTION 'invalid external invoice transition or missing contiguous event'; END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER external_invoices_transition_guard
BEFORE UPDATE ON external_invoices FOR EACH ROW EXECUTE FUNCTION external_invoice_transition_guard();

CREATE FUNCTION external_invoice_event_insert_guard() RETURNS trigger AS $$
DECLARE invoice external_invoices%ROWTYPE;
BEGIN
    SELECT * INTO invoice FROM external_invoices
        WHERE tenant_id = NEW.tenant_id AND organization_id = NEW.organization_id AND id = NEW.external_invoice_id;
    IF NEW.sequence <> invoice.last_sequence + 1
        OR NEW.provider <> invoice.provider OR NEW.currency <> invoice.currency
        OR (NEW.kind = 'issued' AND (NEW.amount <> invoice.amount OR invoice.status <> 'pending'))
        OR (NEW.kind = 'voided' AND (NEW.amount <> 0 OR invoice.status <> 'issued'))
        OR (NEW.kind = 'red_invoiced' AND (invoice.status <> 'issued'
            OR NEW.amount + invoice.red_invoiced_amount > invoice.amount))
    THEN RAISE EXCEPTION 'external invoice event must be the next valid provider event'; END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER external_invoice_events_insert_guard
BEFORE INSERT ON external_invoice_events FOR EACH ROW EXECUTE FUNCTION external_invoice_event_insert_guard();
