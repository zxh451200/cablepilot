-- 物流签收：真实销售出库锚点、冻结快照、追加式轨迹/证据。
-- 与 SQLite 0025 保持同一契约；NUMERIC(24,6)，时间保留 RFC3339 TEXT。

CREATE TABLE shipments (
    id                   UUID PRIMARY KEY,
    tenant_id            UUID NOT NULL,
    organization_id      UUID NOT NULL,
    sales_delivery_id    UUID NOT NULL REFERENCES sales_deliveries(id),
    warehouse_id         UUID NOT NULL REFERENCES warehouses(id),
    document_no          TEXT NOT NULL CHECK (length(btrim(document_no)) > 0),
    carrier              TEXT NULL,
    tracking_no          TEXT NULL,
    status               TEXT NOT NULL DEFAULT 'draft'
        CHECK (status IN ('draft','in_transit','signed','exception','closed')),
    version              BIGINT NOT NULL DEFAULT 1 CHECK (version >= 1),
    created_by           UUID NOT NULL,
    created_at           TEXT NOT NULL,
    updated_at           TEXT NOT NULL,
    UNIQUE (tenant_id, organization_id, sales_delivery_id),
    UNIQUE (tenant_id, document_no),
    FOREIGN KEY (tenant_id, organization_id) REFERENCES organizations(tenant_id, id)
);
CREATE INDEX idx_shipments_delivery ON shipments (tenant_id, sales_delivery_id);
CREATE INDEX idx_shipments_created ON shipments (tenant_id, organization_id, created_at DESC, id);

CREATE TABLE shipment_lines (
    id                       UUID PRIMARY KEY,
    tenant_id                UUID NOT NULL,
    organization_id          UUID NOT NULL,
    shipment_id              UUID NOT NULL REFERENCES shipments(id),
    sales_delivery_line_id   UUID NOT NULL REFERENCES sales_delivery_lines(id),
    line_no                  INTEGER NOT NULL CHECK (line_no > 0),
    sku_id                   UUID NOT NULL REFERENCES product_skus(id),
    reel_id                  UUID NULL REFERENCES cable_reels(id),
    lot_code                 VARCHAR(100) NULL,
    shipped_qty              NUMERIC(24,6) NOT NULL CHECK (shipped_qty > 0),
    unit_code                TEXT NOT NULL CHECK (length(btrim(unit_code)) > 0),
    version                  BIGINT NOT NULL DEFAULT 1 CHECK (version >= 1),
    UNIQUE (tenant_id, shipment_id, line_no),
    UNIQUE (sales_delivery_line_id),
    FOREIGN KEY (tenant_id, organization_id) REFERENCES organizations(tenant_id, id)
);
CREATE INDEX idx_shipment_lines_order ON shipment_lines (tenant_id, shipment_id, line_no);

CREATE TABLE tracking_events (
    id               UUID PRIMARY KEY,
    tenant_id        UUID NOT NULL,
    organization_id  UUID NOT NULL,
    shipment_id      UUID NOT NULL REFERENCES shipments(id),
    sequence         BIGINT NOT NULL CHECK (sequence > 0),
    event_type       TEXT NOT NULL CHECK (length(btrim(event_type)) > 0),
    status           TEXT NOT NULL
        CHECK (status IN ('draft','in_transit','signed','exception','closed')),
    description      TEXT NULL,
    location         TEXT NULL,
    occurred_at      TEXT NOT NULL,
    recorded_by      UUID NOT NULL,
    recorded_at      TEXT NOT NULL,
    UNIQUE (tenant_id, shipment_id, sequence),
    FOREIGN KEY (tenant_id, organization_id) REFERENCES organizations(tenant_id, id)
);
CREATE INDEX idx_tracking_events_shipment ON tracking_events (tenant_id, shipment_id, sequence);

CREATE TABLE delivery_signoffs (
    id               UUID PRIMARY KEY,
    tenant_id        UUID NOT NULL,
    organization_id  UUID NOT NULL,
    shipment_id      UUID NOT NULL REFERENCES shipments(id),
    receiver_name    TEXT NOT NULL DEFAULT '',
    signed_at        TEXT NULL,
    note             TEXT NULL,
    status           TEXT NOT NULL DEFAULT 'draft' CHECK (status IN ('draft','confirmed')),
    version          BIGINT NOT NULL DEFAULT 1 CHECK (version >= 1),
    UNIQUE (tenant_id, shipment_id),
    FOREIGN KEY (tenant_id, organization_id) REFERENCES organizations(tenant_id, id),
    CHECK (status <> 'confirmed' OR (length(btrim(receiver_name)) > 0
        AND signed_at IS NOT NULL AND length(btrim(signed_at)) > 0))
);

CREATE TABLE signoff_lines (
    id                   UUID PRIMARY KEY,
    tenant_id            UUID NOT NULL,
    organization_id      UUID NOT NULL,
    signoff_id           UUID NOT NULL REFERENCES delivery_signoffs(id),
    shipment_line_id     UUID NOT NULL REFERENCES shipment_lines(id),
    signed_qty           NUMERIC(24,6) NOT NULL CHECK (signed_qty >= 0),
    refused_qty          NUMERIC(24,6) NOT NULL CHECK (refused_qty >= 0),
    unresolved_qty       NUMERIC(24,6) NOT NULL CHECK (unresolved_qty >= 0),
    version              BIGINT NOT NULL DEFAULT 1 CHECK (version >= 1),
    UNIQUE (tenant_id, signoff_id, shipment_line_id),
    FOREIGN KEY (tenant_id, organization_id) REFERENCES organizations(tenant_id, id)
);
CREATE INDEX idx_signoff_lines_signoff ON signoff_lines (tenant_id, signoff_id);

CREATE TABLE delivery_exceptions (
    id                   UUID PRIMARY KEY,
    tenant_id            UUID NOT NULL,
    organization_id      UUID NOT NULL,
    shipment_id          UUID NOT NULL REFERENCES shipments(id),
    signoff_line_id      UUID NULL REFERENCES signoff_lines(id),
    exception_type       TEXT NOT NULL CHECK (exception_type IN ('shortage','damage','refusal','other')),
    description          TEXT NOT NULL CHECK (length(btrim(description)) > 0),
    status               TEXT NOT NULL DEFAULT 'open' CHECK (status IN ('open','resolved')),
    resolution_note      TEXT NULL,
    version              BIGINT NOT NULL DEFAULT 1 CHECK (version >= 1),
    created_by           UUID NOT NULL,
    created_at           TEXT NOT NULL,
    resolved_by          UUID NULL,
    resolved_at          TEXT NULL,
    FOREIGN KEY (tenant_id, organization_id) REFERENCES organizations(tenant_id, id),
    CHECK (status <> 'resolved' OR (resolution_note IS NOT NULL
        AND length(btrim(resolution_note)) > 0 AND resolved_by IS NOT NULL
        AND resolved_at IS NOT NULL AND length(btrim(resolved_at)) > 0))
);
CREATE INDEX idx_delivery_exceptions_shipment ON delivery_exceptions (tenant_id, shipment_id, id);

CREATE TABLE evidence_links (
    id               UUID PRIMARY KEY,
    tenant_id        UUID NOT NULL,
    organization_id  UUID NOT NULL,
    shipment_id      UUID NOT NULL REFERENCES shipments(id),
    signoff_id       UUID NULL REFERENCES delivery_signoffs(id),
    exception_id     UUID NULL REFERENCES delivery_exceptions(id),
    attachment_id    UUID NOT NULL REFERENCES attachments(id),
    created_by       UUID NOT NULL,
    created_at       TEXT NOT NULL,
    UNIQUE (tenant_id, signoff_id, attachment_id),
    UNIQUE (tenant_id, exception_id, attachment_id),
    CHECK ((signoff_id IS NOT NULL AND exception_id IS NULL)
        OR (signoff_id IS NULL AND exception_id IS NOT NULL)),
    FOREIGN KEY (tenant_id, organization_id) REFERENCES organizations(tenant_id, id)
);
CREATE INDEX idx_evidence_links_shipment ON evidence_links (tenant_id, shipment_id, created_at, id);

CREATE FUNCTION logistics_validate_shipment_anchor() RETURNS trigger AS $$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM sales_deliveries d
        WHERE d.id = NEW.sales_delivery_id AND d.tenant_id = NEW.tenant_id
          AND d.organization_id = NEW.organization_id AND d.warehouse_id = NEW.warehouse_id
    ) THEN
        RAISE EXCEPTION 'shipment anchor does not match sales delivery';
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER shipments_validate_anchor
    BEFORE INSERT ON shipments FOR EACH ROW EXECUTE FUNCTION logistics_validate_shipment_anchor();

CREATE FUNCTION logistics_shipment_content_immutable() RETURNS trigger AS $$
BEGIN
    IF (NEW.id, NEW.tenant_id, NEW.organization_id, NEW.sales_delivery_id, NEW.warehouse_id,
        NEW.document_no, NEW.created_by, NEW.created_at)
        IS DISTINCT FROM
       (OLD.id, OLD.tenant_id, OLD.organization_id, OLD.sales_delivery_id, OLD.warehouse_id,
        OLD.document_no, OLD.created_by, OLD.created_at) THEN
        RAISE EXCEPTION 'shipment anchor and audit fields are immutable';
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER shipments_content_immutable
    BEFORE UPDATE ON shipments FOR EACH ROW EXECUTE FUNCTION logistics_shipment_content_immutable();

CREATE FUNCTION logistics_shipment_transition_valid() RETURNS trigger AS $$
BEGIN
    IF NOT ((OLD.status = 'draft' AND NEW.status = 'in_transit') OR
        (OLD.status = 'in_transit' AND NEW.status IN ('signed','exception')) OR
        (OLD.status IN ('signed','exception') AND NEW.status = 'closed')) THEN
        RAISE EXCEPTION 'invalid shipment status transition';
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER shipments_transition_valid
    BEFORE UPDATE OF status ON shipments FOR EACH ROW EXECUTE FUNCTION logistics_shipment_transition_valid();

CREATE FUNCTION logistics_closed_shipment_immutable() RETURNS trigger AS $$
BEGIN
    RAISE EXCEPTION 'closed shipment is immutable';
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER shipments_closed_immutable
    BEFORE UPDATE ON shipments FOR EACH ROW EXECUTE FUNCTION logistics_closed_shipment_immutable();

CREATE FUNCTION logistics_validate_shipment_line() RETURNS trigger AS $$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM shipments s JOIN sales_delivery_lines d ON d.id = NEW.sales_delivery_line_id
        WHERE s.id = NEW.shipment_id AND s.tenant_id = NEW.tenant_id
          AND s.organization_id = NEW.organization_id AND s.sales_delivery_id = d.delivery_id
          AND d.tenant_id = NEW.tenant_id AND d.line_no = NEW.line_no AND d.sku_id = NEW.sku_id
          AND d.reel_id IS NOT DISTINCT FROM NEW.reel_id
          AND d.lot_code IS NOT DISTINCT FROM NEW.lot_code
          AND d.delivered_qty = NEW.shipped_qty
    ) THEN
        RAISE EXCEPTION 'shipment line does not freeze its sales delivery line';
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER shipment_lines_validate_source
    BEFORE INSERT ON shipment_lines FOR EACH ROW EXECUTE FUNCTION logistics_validate_shipment_line();

CREATE FUNCTION logistics_shipment_lines_append_only() RETURNS trigger AS $$
BEGIN
    RAISE EXCEPTION 'shipment lines are immutable snapshots';
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER shipment_lines_append_only
    BEFORE UPDATE OR DELETE ON shipment_lines FOR EACH ROW EXECUTE FUNCTION logistics_shipment_lines_append_only();

CREATE FUNCTION logistics_validate_tracking_event() RETURNS trigger AS $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM shipments s WHERE s.id = NEW.shipment_id
        AND s.tenant_id = NEW.tenant_id AND s.organization_id = NEW.organization_id) THEN
        RAISE EXCEPTION 'tracking event shipment scope mismatch';
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER tracking_events_validate_shipment
    BEFORE INSERT ON tracking_events FOR EACH ROW EXECUTE FUNCTION logistics_validate_tracking_event();

CREATE FUNCTION logistics_tracking_events_append_only() RETURNS trigger AS $$
BEGIN
    RAISE EXCEPTION 'tracking events are append-only';
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER tracking_events_append_only
    BEFORE UPDATE OR DELETE ON tracking_events FOR EACH ROW EXECUTE FUNCTION logistics_tracking_events_append_only();

CREATE FUNCTION logistics_validate_signoff() RETURNS trigger AS $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM shipments s WHERE s.id = NEW.shipment_id
        AND s.tenant_id = NEW.tenant_id AND s.organization_id = NEW.organization_id) THEN
        RAISE EXCEPTION 'signoff shipment scope mismatch';
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER delivery_signoffs_validate_shipment
    BEFORE INSERT ON delivery_signoffs FOR EACH ROW EXECUTE FUNCTION logistics_validate_signoff();

CREATE FUNCTION logistics_signoff_identity_immutable() RETURNS trigger AS $$
BEGIN
    IF (NEW.id, NEW.tenant_id, NEW.organization_id, NEW.shipment_id)
        IS DISTINCT FROM (OLD.id, OLD.tenant_id, OLD.organization_id, OLD.shipment_id) THEN
        RAISE EXCEPTION 'signoff identity is immutable';
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER delivery_signoffs_identity_immutable
    BEFORE UPDATE ON delivery_signoffs FOR EACH ROW EXECUTE FUNCTION logistics_signoff_identity_immutable();

CREATE FUNCTION logistics_confirmed_signoff_immutable() RETURNS trigger AS $$
BEGIN
    IF OLD.status = 'confirmed' THEN
        RAISE EXCEPTION 'confirmed signoff is immutable';
    END IF;
    IF NEW.status = 'confirmed' AND (
        (SELECT COUNT(*) FROM signoff_lines WHERE signoff_id = NEW.id)
        <> (SELECT COUNT(*) FROM shipment_lines WHERE shipment_id = NEW.shipment_id)
        OR EXISTS (
            SELECT 1 FROM shipment_lines l WHERE l.shipment_id = NEW.shipment_id
              AND NOT EXISTS (SELECT 1 FROM signoff_lines s
                  WHERE s.signoff_id = NEW.id AND s.shipment_line_id = l.id)
        )
    ) THEN
        RAISE EXCEPTION 'confirmed signoff must cover every shipment line';
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER delivery_signoffs_confirmed_immutable
    BEFORE UPDATE ON delivery_signoffs FOR EACH ROW EXECUTE FUNCTION logistics_confirmed_signoff_immutable();

CREATE FUNCTION logistics_validate_signoff_line() RETURNS trigger AS $$
BEGIN
    IF TG_OP = 'UPDATE' THEN
        IF (NEW.id, NEW.tenant_id, NEW.organization_id, NEW.signoff_id, NEW.shipment_line_id)
            IS DISTINCT FROM
           (OLD.id, OLD.tenant_id, OLD.organization_id, OLD.signoff_id, OLD.shipment_line_id) THEN
            RAISE EXCEPTION 'signoff line identity is immutable';
        END IF;
        IF EXISTS (SELECT 1 FROM delivery_signoffs s
            WHERE s.id = OLD.signoff_id AND s.status = 'confirmed') THEN
            RAISE EXCEPTION 'confirmed signoff line is immutable';
        END IF;
    END IF;
    IF NOT EXISTS (
        SELECT 1 FROM delivery_signoffs s JOIN shipment_lines l ON l.id = NEW.shipment_line_id
        WHERE s.id = NEW.signoff_id AND s.tenant_id = NEW.tenant_id
          AND s.organization_id = NEW.organization_id AND l.shipment_id = s.shipment_id
          AND NEW.signed_qty + NEW.refused_qty + NEW.unresolved_qty = l.shipped_qty
    ) THEN
        RAISE EXCEPTION 'signoff quantities must exactly equal shipped quantity';
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER signoff_lines_validate_quantity
    BEFORE INSERT OR UPDATE ON signoff_lines FOR EACH ROW EXECUTE FUNCTION logistics_validate_signoff_line();

CREATE FUNCTION logistics_validate_exception() RETURNS trigger AS $$
BEGIN
    IF TG_OP = 'UPDATE' THEN
        IF (NEW.id, NEW.tenant_id, NEW.organization_id, NEW.shipment_id, NEW.signoff_line_id,
            NEW.exception_type, NEW.description, NEW.created_by, NEW.created_at)
            IS DISTINCT FROM
           (OLD.id, OLD.tenant_id, OLD.organization_id, OLD.shipment_id, OLD.signoff_line_id,
            OLD.exception_type, OLD.description, OLD.created_by, OLD.created_at) THEN
            RAISE EXCEPTION 'exception content is immutable';
        END IF;
        IF NOT (OLD.status = 'open' AND NEW.status = 'resolved') THEN
            RAISE EXCEPTION 'exception can only transition from open to resolved';
        END IF;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM shipments s WHERE s.id = NEW.shipment_id
        AND s.tenant_id = NEW.tenant_id AND s.organization_id = NEW.organization_id) OR
       (NEW.signoff_line_id IS NOT NULL AND NOT EXISTS (
        SELECT 1 FROM delivery_signoffs s JOIN signoff_lines l ON l.id = NEW.signoff_line_id
        WHERE s.id = l.signoff_id AND s.shipment_id = NEW.shipment_id
          AND s.tenant_id = NEW.tenant_id AND s.organization_id = NEW.organization_id
    )) THEN
        RAISE EXCEPTION 'exception shipment or signoff line scope mismatch';
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER delivery_exceptions_validate_scope
    BEFORE INSERT OR UPDATE ON delivery_exceptions FOR EACH ROW EXECUTE FUNCTION logistics_validate_exception();

CREATE FUNCTION logistics_validate_evidence_link() RETURNS trigger AS $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM attachments a WHERE a.id = NEW.attachment_id
        AND a.tenant_id = NEW.tenant_id AND a.organization_id = NEW.organization_id) OR
       NOT EXISTS (SELECT 1 FROM shipments s WHERE s.id = NEW.shipment_id
        AND s.tenant_id = NEW.tenant_id AND s.organization_id = NEW.organization_id) OR
       (NEW.signoff_id IS NOT NULL AND NOT EXISTS (
        SELECT 1 FROM delivery_signoffs s WHERE s.id = NEW.signoff_id
          AND s.shipment_id = NEW.shipment_id AND s.tenant_id = NEW.tenant_id
          AND s.organization_id = NEW.organization_id)) OR
       (NEW.exception_id IS NOT NULL AND NOT EXISTS (
        SELECT 1 FROM delivery_exceptions e WHERE e.id = NEW.exception_id
          AND e.shipment_id = NEW.shipment_id AND e.tenant_id = NEW.tenant_id
          AND e.organization_id = NEW.organization_id)) THEN
        RAISE EXCEPTION 'evidence link scope mismatch';
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER evidence_links_validate_scope
    BEFORE INSERT ON evidence_links FOR EACH ROW EXECUTE FUNCTION logistics_validate_evidence_link();

CREATE FUNCTION logistics_evidence_links_append_only() RETURNS trigger AS $$
BEGIN
    RAISE EXCEPTION 'evidence links are append-only';
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER evidence_links_append_only
    BEFORE UPDATE OR DELETE ON evidence_links FOR EACH ROW EXECUTE FUNCTION logistics_evidence_links_append_only();
